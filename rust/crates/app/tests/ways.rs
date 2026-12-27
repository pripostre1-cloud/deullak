//! 접속한 기기에 이 PC의 길을 알려 주고(routes), 같은 네트워크를 허용하고(allow_net), 중계 서버 설정을 넘겨받는(give_relay) 것을
//! 진짜 호스트로 본다.
//!
//! 주소와 네트워크는 지어낸 것이고(host::nets::fake) 이 PC의 것은 읽지도 바꾸지도 않는다. 중계 서버는 이 시험이 127.0.0.1에 연 것이다.
//!
//!     cargo test -p app --features test-gpu --test ways
#![cfg(feature = "test-gpu")]

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use host::nets::{Kind, fake};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

const PW: &str = "test-only";
/// 그 해시 (multi_view.rs와 같은 것)
const PW_HASH: &str = "scrypt$bXVsdGlfdmlldy10ZXN0IQ==$yjj2UrKTn/HH4q/ZQTx4zwhSkMt0vzC84GR8sjrdgjE=";
/// 바쁜 PC에서도 이 안에는 되어야 한다
const SOON: Duration = Duration::from_secs(40);
const ID: &str = "123456789";

struct Host {
    dir: PathBuf,
    port: u16,
    token: String,
    nets: Arc<fake::Fake>,
}

impl Host {
    /// 호스트를 새로 연다. 카드 하나(192.0.2.5)가 공용 네트워크 net-a에 붙어 있다
    fn open(name: &str, tls: bool) -> Host {
        host::testgpu::set(&[]);
        log();
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ways-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        host::config::update(&dir, |m| {
            m.insert("password_hash".into(), PW_HASH.into());
            m.insert("relay_id".into(), ID.into());
            m.insert("custom".into(), "keep".into());
        })
        .unwrap();
        host::config::ensure_cert(&dir).unwrap();
        let token = host::auth::Auth::load(&dir, PW_HASH).issue("127.0.0.1");
        let port = free_port();
        let nets = fake::of(port);
        let (addr, net) = fake::card(5, "192.0.2.5", "net-a", Kind::Public);
        nets.change(|s| (s.addrs, s.nets) = (vec![addr], vec![net]));
        let args = host::server::Args { data_dir: dir.clone(), port: Some(port), bind: None, no_tls: !tls, status: None };
        std::thread::spawn(move || tokio::runtime::Runtime::new().unwrap().block_on(host::server::run(args)).unwrap());
        until("호스트가 열림", || TcpStream::connect(("127.0.0.1", port)).is_ok());
        Host { dir, port, token, nets }
    }

    fn config(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("config.json")).unwrap()).unwrap()
    }

    /// TLS 없이 연 호스트에 붙는다 (로그인 전)
    fn raw(&self) -> Raw {
        let tcp = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        tcp.set_read_timeout(Some(SOON)).unwrap();
        Raw(tungstenite::client(format!("ws://127.0.0.1:{}/ws", self.port), tcp).unwrap().0)
    }

    /// 로그인한 접속과 그 답
    fn login(&self) -> (Raw, Value) {
        let mut ws = self.raw();
        ws.send(json!({"t": "auth", "token": self.token, "lang": "ko"}));
        let ok = ws.next("auth_ok");
        (ws, ok)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 받은 메시지를 모두 적어 둔다
struct Raw(WebSocket<TcpStream>);

static HEARD: Mutex<String> = Mutex::new(String::new());

impl Raw {
    fn send(&mut self, v: Value) {
        self.0.send(Message::text(v.to_string())).unwrap();
    }

    /// 이 이름의 다음 메시지 (그 앞의 다른 메시지는 넘긴다)
    fn next(&mut self, t: &str) -> Value {
        self.read(t).unwrap_or_else(|| panic!("{t}이(가) 오기 전에 닫힘"))
    }

    fn read(&mut self, t: &str) -> Option<Value> {
        loop {
            match self.0.read() {
                Ok(Message::Text(s)) => {
                    HEARD.lock().unwrap().push_str(&s);
                    let v: Value = serde_json::from_str(&s).unwrap();
                    if v["t"] == t {
                        return Some(v);
                    }
                }
                Ok(Message::Close(_)) => return None,
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    panic!("{t}이(가) {SOON:?} 안에 오지 않음")
                }
                Err(_) => return None,
            }
        }
    }

    /// 지금까지 보낸 것을 호스트가 모두 처리할 때까지 온 이 이름의 메시지들
    fn until_pong(&mut self, t: &str) -> Vec<Value> {
        self.send(json!({"t": "ping", "id": 77, "ts": 77}));
        let mut out = Vec::new();
        loop {
            match self.0.read().unwrap() {
                Message::Text(s) => {
                    let v: Value = serde_json::from_str(&s).unwrap();
                    if v["t"] == "pong" {
                        return out;
                    }
                    if v["t"] == t {
                        out.push(v);
                    }
                }
                Message::Close(_) => panic!("닫힘"),
                _ => {}
            }
        }
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + SOON;
    while !ok() {
        assert!(Instant::now() < end, "{what}: {SOON:?} 안에 안 됨");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 이 시험의 호스트들이 적은 로그
fn log() -> String {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    let p = PATH.get_or_init(|| {
        let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ways-{}.log", std::process::id()));
        host::util::init_log(Some(p.clone()), false);
        p
    });
    std::fs::read_to_string(p).unwrap_or_default()
}

/// 이 PC 안에 연 시험용 중계 서버 → 연결 문자열
fn relay_server() -> String {
    let (key, port) = (relay::proto::new_key(), free_port());
    let srv = relay::server::Server::new(relay::proto::decode_key(&key).unwrap(), Arc::new(|_: &str| {}));
    std::thread::spawn(move || tokio::runtime::Runtime::new().unwrap().block_on(srv.serve("127.0.0.1", port)));
    until("중계 서버가 열림", || TcpStream::connect(("127.0.0.1", port)).is_ok());
    format!("127.0.0.1:{port}#{key}")
}

/// 열쇠가 로그에도, 접속한 기기가 받은 글에도 없다
fn nothing_told(relay: &str) {
    let key = relay.split('#').nth(1).unwrap();
    for (what, all) in [("로그", log()), ("받은 글", HEARD.lock().unwrap().clone())] {
        assert!(!all.is_empty() && !all.contains(key), "{what}에 열쇠가 있음");
    }
}

/// 와이파이를 바꾸거나 Tailscale을 켜면 접속해 있는 동안에도 목록이 다시 온다. 바뀌는 도중의 빈 목록은 오지 않는다
#[test]
fn new_ways_are_told_while_connected() {
    let h = Host::open("routes", false);
    let (mut ws, ok) = h.login();
    let url = |ip: &str| format!("http://{ip}:{}", h.port);
    assert_eq!(ok["routes"], json!([url("192.0.2.5")]));
    let a = &ok["addrs"][0];
    assert!(a["url"] == url("192.0.2.5") && a["public"] == true && a["net"] == "net-a", "{a}");
    assert_eq!(ok["relay_set"], false);
    // 바뀐 것이 없으면 다시 보내지 않는다
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(ws.until_pong("routes"), Vec::<Value>::new());

    // 와이파이가 끊겼다가 다른 주소로
    h.nets.change(|s| (s.addrs, s.nets) = (vec![], vec![]));
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(ws.until_pong("routes"), Vec::<Value>::new());
    let (addr, net) = fake::card(5, "192.0.2.77", "net-b", Kind::Private);
    h.nets.change(|s| (s.addrs, s.nets) = (vec![addr.clone()], vec![net]));
    let r = ws.next("routes");
    assert_eq!((&r["routes"], &r["addrs"][0]["public"]), (&json!([url("192.0.2.77")]), &json!(false)));
    // Tailscale을 켬
    let ts = host::addrs::Addr { ip: "100.101.102.103".parse().unwrap(), tailscale: true, mac: None, guid: "ts".into(), ..addr };
    h.nets.change(|s| {
        s.addrs.push(ts);
        s.flicker = true;
    });
    // 켜지는 도중에는 보내지 않고, 자리를 잡으면 한 번 보낸다
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(ws.until_pong("routes"), Vec::<Value>::new());
    h.nets.change(|s| s.flicker = false);
    assert_eq!(ws.next("routes")["routes"], json!([url("192.0.2.77"), url("100.101.102.103")]));
}

/// 허용은 로그인한 접속에서, 공용이라고 알린 그 네트워크만. 서비스가 없으면 못 한다고 말한다
#[test]
fn only_the_told_network_is_allowed() {
    let h = Host::open("allow", false);
    let set = || h.nets.seen().set;
    // 다른 공용 네트워크에도 붙어 있지만 주소를 알리지 않은 것 (이 PC만 쓰는 가상 네트워크 등)
    let (_, other) = fake::card(9, "198.51.100.9", "net-other", Kind::Public);
    h.nets.change(|s| {
        s.nets.push(other);
        s.service = true;
    });
    let mut ws = h.raw();
    ws.send(json!({"t": "allow_net", "net": "net-a"}));
    assert_eq!(ws.read("allow_net_result"), None, "로그인 전");
    let (mut ws, _) = h.login();
    for id in ["net-other", "nothing", ""] {
        ws.send(json!({"t": "allow_net", "net": id}));
        let r = ws.next("allow_net_result");
        assert!(r["ok"] == false && r["reason"] == "gone", "{id}: {r}");
    }
    assert!(set().is_empty());
    // 설치하지 않고 호스팅 중
    h.nets.change(|s| s.service = false);
    ws.send(json!({"t": "allow_net", "net": "net-a"}));
    let r = ws.next("allow_net_result");
    assert!(r["reason"] == "no_right" && r["msg"].as_str().unwrap().contains("Windows 설정"), "{r}");
    assert!(set().is_empty());
    // 서비스가 바꿔 주면 바뀐 것도 바로 알린다
    h.nets.change(|s| s.service = true);
    ws.send(json!({"t": "allow_net", "net": "net-a"}));
    assert_eq!(ws.next("allow_net_result")["ok"], true);
    assert_eq!(ws.next("routes")["addrs"][0]["public"], false);
    assert_eq!(set(), ["net-a"]);
    assert_eq!(h.nets.seen().nets.iter().map(|(_, n)| n.kind).collect::<Vec<_>>(), [Kind::Private, Kind::Public]);
}

/// 중계 서버 설정을 넘겨받으면 다시 시작하지 않고 등록하고, 들락 ID가 목록에 생긴다. 보고 있던 접속은 이어진다
#[test]
fn a_relay_is_handed_over_without_cutting_the_connection() {
    let h = Host::open("give", true);
    let relay = relay_server();
    let pin = host::config::cert_fingerprint(&h.dir).unwrap();
    let url = format!("https://127.0.0.1:{}", h.port);
    // 이 호스트는 TLS라 보기 앱의 길로 붙는다: 등록되기 전에는 중계로 닿지 않는다
    let stop = Default::default();
    let id = format!("relay://{ID}");
    assert_eq!(viewer::wake::relay_answers(&id, &relay, &stop), None);
    let mut bytes = [0; 32];
    pin.split(':').zip(&mut bytes).for_each(|(h, b)| *b = u8::from_str_radix(h, 16).unwrap());
    assert!(viewer::login_token(&url, viewer::Tls::Pin(bytes), PW).is_ok());

    let p = Host::open("giveplain", false);
    // 로그인 전
    let mut ws = p.raw();
    ws.send(json!({"t": "give_relay", "relay": relay}));
    assert_eq!(ws.read("give_relay_result"), None);
    let (mut ws, ok) = p.login();
    assert_eq!(ok["relay_set"], false);
    // 잘못된 글: 저장하지 않는다
    let key = relay.split('#').nth(1).unwrap();
    let before = p.config();
    for bad in ["", "127.0.0.1", key, &format!("127.0.0.1:1#{}", &key[..10])] {
        ws.send(json!({"t": "give_relay", "relay": bad}));
        let r = ws.next("give_relay_result");
        assert!(r["saved"] == false && r["reason"] == "bad", "{r}");
    }
    assert!(p.config() == before && ws.until_pong("routes").is_empty());
    // 맞는 글: 저장 → 등록 → 목록에 들락 ID
    ws.send(json!({"t": "give_relay", "relay": relay}));
    let r = ws.next("give_relay_result");
    assert_eq!((&r["saved"], &r["state"]), (&json!(true), &json!("connecting")));
    // (두 답의 순서는 정해져 있지 않다)
    let (mut routes, mut state) = (None, None);
    let end = Instant::now() + SOON;
    while routes.is_none() || state.is_none() {
        assert!(Instant::now() < end, "등록되지 않음");
        std::thread::sleep(Duration::from_millis(100));
        ws.send(json!({"t": "ping", "id": 1, "ts": 1}));
        loop {
            let Message::Text(s) = ws.0.read().unwrap() else { continue };
            HEARD.lock().unwrap().push_str(&s);
            let v: Value = serde_json::from_str(&s).unwrap();
            match v["t"].as_str().unwrap() {
                "routes" => routes = Some(v),
                "give_relay_result" => state = Some(v),
                "pong" => break,
                _ => {}
            }
        }
    }
    let (routes, state) = (routes.unwrap(), state.unwrap());
    assert_eq!((&state["saved"], &state["state"], &state["id"]), (&json!(true), &json!("connected"), &json!(ID)));
    assert!(routes["routes"].as_array().unwrap().contains(&json!(id)), "{routes}");
    // 다른 설정은 그대로
    let mut want = before.clone();
    want["relay"] = p.config()["relay"].clone();
    assert!(p.config() == want && want["relay"].as_str().is_some_and(|s| s.ends_with(key)));
    // 이미 있으면 덮어쓰지 않는다 (같은 접속, 새 접속)
    let other = format!("127.0.0.1:1#{}", relay::proto::new_key());
    ws.send(json!({"t": "give_relay", "relay": other}));
    assert_eq!(ws.next("give_relay_result")["reason"], "has_relay");
    let (mut ws2, ok) = p.login();
    assert_eq!(ok["relay_set"], true);
    assert!(ok["routes"].as_array().unwrap().contains(&json!(id)) && !ok.to_string().contains("127.0.0.1"), "주소는 알리지 않는다: {ok}");
    ws2.send(json!({"t": "give_relay", "relay": other}));
    assert_eq!(ws2.next("give_relay_result")["reason"], "has_relay");
    assert!(p.config() == want);
    nothing_told(&relay);
    nothing_told(&other);
}

/// 열쇠가 다른 중계 서버: 저장은 됐지만 등록되지 않았다고 까닭과 함께 알리고, 들락 ID는 아직 알리지 않는다
#[test]
fn saved_but_not_registered_is_told_apart() {
    let h = Host::open("wrongkey", false);
    let (mut ws, _) = h.login();
    let real = relay_server();
    let wrong = format!("{}#{}", real.split('#').next().unwrap(), relay::proto::new_key());
    ws.send(json!({"t": "give_relay", "relay": wrong}));
    assert_eq!(ws.next("give_relay_result")["state"], "connecting");
    let r = ws.next("give_relay_result");
    assert!(r["saved"] == true && r["state"] == "error" && !r["msg"].as_str().unwrap().is_empty(), "{r}");
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(ws.until_pong("routes"), Vec::<Value>::new());
    assert!(h.config()["relay"].as_str().is_some_and(|s| !s.is_empty()));
    nothing_told(&wrong);
    // 깨진 설정 파일: 저장하지 못했다고 알린다
    let b = Host::open("broken", false);
    std::fs::write(b.dir.join("config.json"), "{broken").unwrap();
    let (mut ws, _) = b.login();
    ws.send(json!({"t": "give_relay", "relay": real}));
    let r = ws.next("give_relay_result");
    assert!(r["saved"] == false && r["reason"] == "not_saved" && !r["msg"].as_str().unwrap().is_empty(), "{r}");
    assert_eq!(std::fs::read_to_string(b.dir.join("config.json")).unwrap(), "{broken");
    nothing_told(&real);
}
