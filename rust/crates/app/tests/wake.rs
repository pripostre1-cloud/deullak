//! 다른 PC 대신 깨우기(/wake)를 진짜 호스트로 본다: 보기 앱의 부탁(viewer::wake), 그리고 일부러 틀리게 붙는 접속.
//!
//! 네트워크 카드는 지어낸 것이고 신호는 127.0.0.1로만 나간다 (host::wake::net). 화면은 캡처하지 않는다.
//! 보고 있는 접속을 건드리지 않는지는 multi_view.rs의 wake_requests_do_not_disturb_the_viewer.
//!
//!     cargo test -p app --features test-gpu --test wake
#![cfg(feature = "test-gpu")]

use std::net::{Ipv4Addr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use host::addrs::{NicKind, WolAdapter};
use host::wake::net;
use host::wol::{Mac, SendTarget};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};
use viewer::store::WolEntry;
use viewer::wake::{AskError, Helper, ask};

const PW: &str = "test-only";
/// 그 해시 (multi_view.rs와 같은 것)
const PW_HASH: &str = "scrypt$bXVsdGlfdmlldy10ZXN0IQ==$yjj2UrKTn/HH4q/ZQTx4zwhSkMt0vzC84GR8sjrdgjE=";
/// 바쁜 PC에서도 이 안에는 되어야 한다
const SOON: Duration = Duration::from_secs(40);

/// 받은 깨우기 신호들
static PACKETS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

struct Host {
    dir: PathBuf,
    port: u16,
    pin: [u8; 32],
    token: String,
}

impl Host {
    /// 호스트를 새로 연다 (시험마다 따로: 모두 127.0.0.1에서 붙어서 로그인 잠금을 같이 쓰게 되므로)
    fn open(name: &str, tls: bool, more: &[(&str, &str)]) -> Host {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let mac = Mac::parse("02:00:00:00:00:20").unwrap();
            let card = WolAdapter { mac, ip: Ipv4Addr::new(192, 168, 77, 20), prefix: 24, kind: NicKind::Eth, name: String::new() };
            net::set(vec![card], udp.local_addr().unwrap().port());
            host::testgpu::set(&[]);
            std::thread::spawn(move || {
                let mut buf = [0; 2048];
                while let Ok(n) = udp.recv(&mut buf) {
                    PACKETS.lock().unwrap().push(buf[..n].to_vec());
                }
            });
        });
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("wake-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        host::config::update(&dir, |m| {
            m.insert("password_hash".into(), PW_HASH.into());
            more.iter().for_each(|(k, v)| drop(m.insert(k.to_string(), (*v).into())));
        })
        .unwrap();
        host::config::ensure_cert(&dir).unwrap();
        let mut pin = [0; 32];
        let fp = host::config::cert_fingerprint(&dir).unwrap();
        fp.split(':').zip(&mut pin).for_each(|(h, b)| *b = u8::from_str_radix(h, 16).unwrap());
        // 비밀번호로 한 번 로그인해 둔 것과 같다
        let token = host::auth::Auth::load(&dir, PW_HASH).issue("127.0.0.1");
        let port = free_port();
        let args = host::server::Args { data_dir: dir.clone(), port: Some(port), bind: Some("127.0.0.1".into()), no_tls: !tls, status: None };
        std::thread::spawn(move || tokio::runtime::Runtime::new().unwrap().block_on(host::server::run(args)).unwrap());
        until("호스트가 열림", || TcpStream::connect(("127.0.0.1", port)).is_ok());
        Host { dir, port, pin, token }
    }

    fn helper(&self) -> Helper {
        Helper { url: format!("https://127.0.0.1:{}", self.port), pin: self.pin, token: self.token.clone() }
    }

    /// 호스트의 WebSocket에 바로 붙는다 (TLS 없이 연 호스트). 거절하면 HTTP 상태
    fn raw(&self, path: &str) -> Result<Raw, u16> {
        let tcp = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        tcp.set_read_timeout(Some(SOON)).unwrap();
        match tungstenite::client(format!("ws://127.0.0.1:{}{path}", self.port), tcp) {
            Ok((ws, _)) => Ok(Raw(ws)),
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r))) => Err(r.status().as_u16()),
            Err(e) => panic!("{e}"),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Raw(WebSocket<TcpStream>);

impl Raw {
    fn send(&mut self, v: Value) {
        self.0.send(Message::text(v.to_string())).unwrap();
    }

    /// 다음 글 메시지. 호스트가 닫으면 None
    fn read(&mut self) -> Option<Value> {
        loop {
            match self.0.read() {
                Ok(Message::Text(t)) => return Some(serde_json::from_str(&t).unwrap()),
                Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return None,
                Err(tungstenite::Error::Protocol(_)) => return None,
                Err(tungstenite::Error::Io(e)) => {
                    let late = matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut);
                    assert!(!late, "{SOON:?} 동안 답하지도 닫지도 않음");
                    return None;
                }
                r => drop(r.unwrap()),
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

/// 깨울 PC의 카드 (지어낸 것). tail: 시험마다 다른 MAC
fn card(tail: u8, ip: &str) -> WolEntry {
    WolEntry { mac: format!("02:AA:BB:CC:DD:{tail:02X}"), ip: ip.into(), prefix: 24, kind: "eth".into() }
}

fn wake(tail: u8, ip: &str) -> Value {
    let c = card(tail, ip);
    json!({"t": "wake", "mac": c.mac, "ip": c.ip, "prefix": c.prefix})
}

/// 이 MAC으로는 정해진 모양으로만 나갔다: 카드의 방송 주소, UDP 9번, 102바이트 3개
fn check_signal(tail: u8) {
    let mac = Mac::parse(&card(tail, "").mac).unwrap();
    let to = SendTarget { bind_ip: Ipv4Addr::new(192, 168, 77, 20), dest_ip: Ipv4Addr::new(192, 168, 77, 255) };
    assert_eq!(net::sent(mac), [(mac, vec![to], 9)]);
    let got = || PACKETS.lock().unwrap().iter().filter(|p| p.ends_with(&mac.octets())).cloned().collect::<Vec<_>>();
    until("신호 3개", || got().len() >= 3);
    assert_eq!(got(), vec![mac.magic_packet().to_vec(); 3]);
}

#[test]
fn asks_directly_and_over_the_relay() {
    let (key, relay_port) = (relay::proto::new_key(), free_port());
    let srv = relay::server::Server::new(relay::proto::decode_key(&key).unwrap(), Arc::new(|_: &str| {}));
    std::thread::spawn(move || tokio::runtime::Runtime::new().unwrap().block_on(srv.serve("127.0.0.1", relay_port)));
    until("중계 서버가 열림", || TcpStream::connect(("127.0.0.1", relay_port)).is_ok());
    let relay = format!("127.0.0.1:{relay_port}#{key}");
    let h = Host::open("relay", true, &[("relay", &relay), ("relay_id", "123456789")]);
    let url = "relay://123456789";
    let stop = Default::default();
    until("중계로 닿음", || viewer::wake::relay_answers(url, &relay, &stop) == Some(h.pin));

    let direct = h.helper();
    let relayed = Helper { url: url.into(), ..h.helper() };
    for (b, tail) in [(&direct, 1), (&relayed, 2)] {
        assert_eq!(ask(b, &relay, &[card(tail, "192.168.77.10")], &stop), Ok(()));
        check_signal(tail);
        // B와 다른 네트워크에 있는 카드로는 보내지 않는다
        assert_eq!(ask(b, &relay, &[card(3, "192.168.78.10")], &stop), Err(AskError::NoCard));
        // 인증서가 다르면 토큰을 보내지 않는다 (틀린 토큰인데도 잠기지 않음)
        let other = Helper { pin: [7; 32], token: "wrong".into(), ..b.clone() };
        for _ in 0..6 {
            assert_eq!(ask(&other, &relay, &[card(3, "192.168.77.10")], &stop), Err(AskError::Cert));
        }
    }
    assert_eq!(ask(&direct, &relay, &[card(3, "192.168.78.10"), card(4, "192.168.77.10")], &stop), Ok(()));
    check_signal(4);
    assert!(net::sent(Mac::parse(&card(3, "").mac).unwrap()).is_empty());
    // 부탁을 받고 신호를 보내는 것만으로는 이 PC의 화면을 켜지 않는다
    assert_eq!(host::awake::fake::of(h.port).seen(), Default::default());
    // 등록되지 않은 ID, 중계 서버를 정하지 않음
    let gone = Helper { url: "relay://987654321".into(), ..h.helper() };
    assert_eq!(ask(&gone, &relay, &[card(3, "192.168.77.10")], &stop), Err(AskError::Connect));
    assert_eq!(ask(&relayed, "", &[card(3, "192.168.77.10")], &stop), Err(AskError::Connect));
    assert_eq!(viewer::wake::relay_answers(&gone.url, &relay, &stop), None);
    // 원격 접속도 전과 같이 두 길로 된다. 인증서가 다르면 안 된다
    for b in [&direct, &relayed] {
        assert_eq!(viewer::login_token(&b.url, viewer::Tls::Pin([7; 32]), PW).is_ok(), false);
    }
    assert!(viewer::login_token(&direct.url, viewer::Tls::Pin(h.pin), PW).is_ok());
}

/// 여러 연결로 한꺼번에 해 봐도 다섯 번까지. 원격 화면 로그인과 같은 잠금이다
#[test]
fn five_wrong_tokens_lock_the_address() {
    let h = Host::open("lock", true, &[]);
    let wrong = Helper { token: "wrong".into(), ..h.helper() };
    let (tried, cards) = (AtomicUsize::new(0), [card(10, "192.168.77.10")]);
    let end = Instant::now() + SOON;
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                // (잠기지 않게 망가졌을 때 끝없이 붙어 이 PC의 포트를 다 쓰지 않게, 하나라도 넘으면 멈춘다)
                while tried.load(Ordering::Relaxed) <= 5 {
                    assert!(Instant::now() < end, "{SOON:?} 안에 잠기지 않음");
                    match ask(&wrong, "", &cards, &Default::default()) {
                        Err(AskError::Login) => drop(tried.fetch_add(1, Ordering::Relaxed)),
                        Err(AskError::Busy) => std::thread::sleep(Duration::from_millis(250)),
                        r => return assert_eq!(r, Err(AskError::Locked)),
                    }
                }
            });
        }
    });
    assert_eq!(tried.load(Ordering::Relaxed), 5);
    assert_eq!(ask(&h.helper(), "", &cards, &Default::default()), Err(AskError::Locked), "맞는 토큰도 기다려야 한다");
    assert!(viewer::login_token(&h.helper().url, viewer::Tls::Pin(h.pin), PW).is_err(), "원격 화면 로그인도 잠긴다");
    assert!(net::sent(Mac::parse(&cards[0].mac).unwrap()).is_empty());
}

#[test]
fn anything_but_a_wake_login_gets_nothing() {
    let h = Host::open("raw", false, &[]);
    let login = json!({"t": "auth", "token": h.token, "for": "wake"});
    // 비밀번호로 온 것: 맞는 비밀번호와 토큰이어도 거절
    let mut all: Vec<Raw> = Vec::new();
    for _ in 0..2 {
        all.extend((0..3).map(|_| h.raw("/wake").unwrap()));
        for ws in &mut all {
            ws.send(json!({"t": "auth", "token": h.token, "for": "wake", "pw": PW}));
        }
        for mut ws in all.drain(..) {
            assert_eq!(ws.read(), Some(json!({"t": "auth_fail", "reason": "bad"})));
            assert_eq!(ws.read(), None);
        }
    }
    // 깨우기 로그인이 아닌 것: 답하지 않고 끊는다. 토큰은 보지 않는다
    let long = json!({"t": "auth", "token": "x".repeat(5000), "for": "wake"});
    let not = [
        json!({"t": "auth", "token": "wrong"}), json!({"t": "auth", "token": "wrong", "for": "view"}), json!({"t": "auth", "pw": "wrong"}),
        wake(20, "192.168.77.10"), json!({"for": "wake"}), json!("auth"), long,
    ];
    for v in not {
        let mut ws = h.raw("/wake").unwrap();
        ws.send(v.clone());
        assert_eq!(ws.read(), None, "{}", v.to_string().chars().take(60).collect::<String>());
    }
    let mut ws = h.raw("/wake").unwrap();
    ws.0.send(Message::binary(login.to_string().into_bytes())).unwrap();
    assert_eq!(ws.read(), None);

    // 여기까지 하나도 세지 않았고, 로그인한 연결은 부탁을 8번까지 받는다
    let mut ws = h.raw("/wake").unwrap();
    ws.send(login);
    assert_eq!(ws.read(), Some(json!({"t": "wake_ready"})));
    let no = |reason: &str| Some(json!({"t": "wake_fail", "reason": reason}));
    ws.send(wake(21, "192.168.77.10"));
    assert_eq!(ws.read(), Some(json!({"t": "wake_sent"})));
    let bad_mac = json!({"t": "wake", "mac": "FF:FF:FF:FF:FF:FF", "ip": "192.168.77.10", "prefix": 24});
    let steps = [
        (wake(22, "10.0.0.10"), "no_card"), (wake(22, "8.8.8.8"), "bad_request"), (bad_mac, "bad_mac"), (json!("?"), "bad_request"),
        (json!({"t": "start", "monitor": 0}), "bad_request"), (json!({"t": "mouse"}), "bad_request"), (json!({"t": "clip"}), "bad_request"),
    ];
    for (v, reason) in steps {
        ws.send(v);
        assert_eq!(ws.read(), no(reason));
    }
    assert_eq!(ws.read(), None);
    check_signal(21);
    assert!(net::sent(Mac::parse(&card(22, "").mac).unwrap()).is_empty());
}

/// 로그인한 연결: 모두 합쳐 8개까지이고, 하나가 끝나면 다음 사람이 들어온다
#[test]
fn the_ninth_login_waits_for_a_seat() {
    let h = Host::open("ninth", false, &[]);
    let login = || {
        let mut ws = h.raw("/wake").unwrap();
        ws.send(json!({"t": "auth", "token": h.token, "for": "wake"}));
        let answer = ws.read().unwrap();
        (ws, answer)
    };
    let ready = json!({"t": "wake_ready"});
    let mut held: Vec<Raw> = (0..8)
        .map(|i| {
            let (ws, answer) = login();
            assert_eq!(answer, ready, "{i}");
            ws
        })
        .collect();
    let (mut ninth, answer) = login();
    assert_eq!(answer, json!({"t": "auth_fail", "reason": "busy"}));
    assert_eq!(ninth.read(), None);
    // 앞의 연결들은 그대로 살아 있다
    held[0].send(wake(30, "10.0.0.10"));
    assert_eq!(held[0].read(), Some(json!({"t": "wake_fail", "reason": "no_card"})));
    held.pop();
    until("자리가 다시 남", || login().1 == ready);
}

/// 로그인한 연결도 정해진 시간(90초, 여기서는 줄임)이 지나면 끊는다. 핑을 계속 보내도 그렇다
#[test]
fn a_login_does_not_last_forever() {
    let h = Host::open("life", false, &[]);
    let life = Duration::from_secs(3);
    net::set_life(h.port, life);
    let t0 = Instant::now();
    let mut ws = h.raw("/wake").unwrap();
    ws.send(json!({"t": "auth", "token": h.token, "for": "wake"}));
    assert_eq!(ws.read(), Some(json!({"t": "wake_ready"})));
    let pings = std::iter::from_fn(|| {
        std::thread::sleep(Duration::from_millis(100));
        assert!(t0.elapsed() < SOON, "{SOON:?} 안에 끊기지 않음");
        ws.0.send(Message::Ping(Default::default())).ok()?;
        matches!(ws.0.read(), Ok(Message::Pong(_))).then_some(())
    });
    let n = pings.count();
    assert!(n > 0 && t0.elapsed() >= life, "{n}번, {:?}", t0.elapsed());
}

/// 로그인하지 않고 열어 두기만 하는 연결: 한 주소에서 몇 개까지만, 조금 뒤 끊는다
#[test]
fn idle_connections_are_few_and_short() {
    let h = Host::open("idle", false, &[]);
    let mut held = Vec::new();
    let refused = (0..50).find_map(|_| h.raw("/wake").map(|ws| held.push(ws)).err());
    assert_eq!(refused, Some(503));
    // 원격 화면은 그대로 붙을 수 있다
    assert!(h.raw("/ws").is_ok());
    for mut ws in held {
        assert_eq!(ws.read(), None);
    }
    until("자리가 다시 남", || h.raw("/wake").is_ok());
}
