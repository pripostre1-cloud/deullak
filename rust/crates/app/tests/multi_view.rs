//! 이어 보는 시험: 진짜 호스트(서버·세션·영상 스레드·인코더)를 이 프로세스에서 열고, 접속 기기처럼 붙어 여러 대 보기를 확인한다.
//!
//! 화면은 캡처하지 않는다. 가짜 그래픽카드(host::testgpu)가 모니터마다 다른 밝기의 그림을 만들고, 받은 영상을 진짜 디코더로 풀어
//! 어느 모니터의 그림인지 본다. 창을 띄우지 않고 마우스와 키보드를 보내지 않는다. 그래픽카드가 없으면 건너뛴다.
//!
//!     cargo test -p app --features test-gpu --test multi_view

use std::collections::HashMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use host::testgpu::{self, Eye, Monitor};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};
use viewer::layout::{MonitorInfo, MonitorPref};

const PW: &str = "test-only";
/// 그 해시 (host::config::hash_password). 디버그 빌드에서는 만드는 데 2초쯤 걸려서 미리 적어 둔다
const PW_HASH: &str = "scrypt$bXVsdGlfdmlldy10ZXN0IQ==$yjj2UrKTn/HH4q/ZQTx4zwhSkMt0vzC84GR8sjrdgjE=";
/// 바뀐 것이 이 안에 보여야 한다
const SOON: f64 = 10.0;

/// 1번: 왼쪽, 주 모니터
fn one() -> Monitor {
    Monitor { num: 1, rect: (0, 0, 1280, 720), primary: true, on: true }
}

/// 2번: 오른쪽
fn two() -> Monitor {
    Monitor { num: 2, rect: (1280, 0, 1024, 768), primary: false, on: true }
}

/// 호스트는 하나를 같이 쓰고 시험은 차례로 한다 (한 번에 한 접속만 받으므로). None이면 이 PC에서는 할 수 없음
fn host(list: &[Monitor]) -> Option<(MutexGuard<'static, ()>, u16)> {
    static TURN: Mutex<()> = Mutex::new(());
    static PORT: OnceLock<Option<u16>> = OnceLock::new();
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    testgpu::set(list);
    let port = PORT.get_or_init(|| {
        testgpu::ready().then(|| open_host("multi_view").0)
    });
    if port.is_none() {
        eprintln!("건너뜀: 이 PC의 그래픽카드로는 할 수 없음");
    }
    port.map(|p| (turn, p))
}

/// 호스트를 새로 연다 (dir: 데이터 폴더 이름) → 포트, 상태 파일
fn open_host(dir: &str) -> (u16, PathBuf) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(dir);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    host::config::update(&dir, |m| { m.insert("password_hash".into(), PW_HASH.into()); }).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let status = dir.join("status.json");
    let args = host::server::Args {
        data_dir: dir, port: Some(port), bind: Some("127.0.0.1".into()), no_tls: true, status: Some(status.clone()),
    };
    std::thread::spawn(move || tokio::runtime::Runtime::new().unwrap().block_on(host::server::run(args)).unwrap());
    // 인코더를 확인한 다음에 열린다. 그 전에 모니터 목록을 바꾸면 안 된다
    connect(port);
    (port, status)
}

/// 열릴 때까지 기다려 붙는다
fn connect(port: u16) -> TcpStream {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => return s,
            Err(e) if Instant::now() > end => panic!("호스트가 열리지 않음: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// 접속 기기. 번호가 없는 것(None)은 한 대 보기
struct Client {
    ws: WebSocket<TcpStream>,
    list: Vec<MonitorInfo>,
    /// 마지막 start에서 번호마다 부탁한 모니터의 id
    asked: HashMap<Option<u8>, String>,
    /// 받은 메시지 (영상은 빼고)
    msgs: Vec<Value>,
    /// video를 받은 뒤의 디코더와, 그때 그 번호로 부탁한 모니터 (이제 부탁하지 않는 번호면 None: 보지 않는다)
    eyes: HashMap<Option<u8>, Option<(Eye, String)>>,
    /// 번호마다 알아본 그림 수
    pics: HashMap<Option<u8>, usize>,
    /// 마지막 순번: 접속 전체, 번호마다
    seq: Option<u32>,
    lo: HashMap<u8, u8>,
}

impl Client {
    fn connect(port: u16) -> Client {
        let tcp = connect(port);
        tcp.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        tcp.set_nodelay(true).unwrap();
        let ws = handshake(tcp, port, "/ws");
        let mut c = Client {
            ws, list: vec![], asked: HashMap::new(), msgs: vec![], eyes: HashMap::new(), pics: HashMap::new(), seq: None, lo: HashMap::new(),
        };
        // 비밀번호 확인은 일부러 느리게 만든 것이라, 두 번째부터는 받은 토큰으로
        static TOKENS: Mutex<Vec<(u16, Value)>> = Mutex::new(Vec::new());
        let token = TOKENS.lock().unwrap().iter().find(|t| t.0 == port).map(|t| t.1.clone());
        c.send(json!({"t": "auth", "pw": PW, "token": token}));
        c.until("로그인", |c| c.count("auth_ok", None) == 1);
        assert_eq!(c.msgs[0]["multi"], true);
        TOKENS.lock().unwrap().push((port, c.msgs[0]["token"].clone()));
        c
    }

    fn send(&mut self, v: Value) {
        self.ws.send(Message::text(v.to_string())).unwrap();
    }

    /// 한 대 보기
    fn single(&mut self, monitor: usize) {
        let id = self.list.get(monitor).map(|m| m.id.clone()).unwrap_or(one().id());
        self.asked = HashMap::from([(None, id)]);
        self.forget();
        self.send(json!({"t": "start", "monitor": monitor, "fps": 60, "bitrate": 10, "codec": "h264", "streams": []}));
    }

    /// 지금 목록에 있는 모니터를 모두 (보기 앱처럼 번호와 id로 부탁한다)
    fn all(&mut self) {
        let s: Vec<&MonitorInfo> = MonitorPref::all_in_one().reconcile(&self.list).into_iter().map(|i| &self.list[i]).collect();
        let streams: Vec<Value> = s.iter().map(|m| json!({"m": m.index, "id": m.id})).collect();
        self.asked = s.iter().map(|m| (Some(m.index as u8), m.id.clone())).collect();
        self.forget();
        self.send(json!({"t": "start", "monitor": 0, "fps": 60, "bitrate": 10, "codec": "h264", "streams": streams}));
    }

    /// 지금부터 온 것만 센다
    fn forget(&mut self) {
        self.msgs.clear();
        self.pics.clear();
    }

    /// 받은 메시지 수 (m: 그 번호의 것만)
    fn count(&self, t: &str, m: Option<u8>) -> usize {
        self.msgs.iter().filter(|v| v["t"] == t && (m.is_none() || v["m"] == json!(m))).count()
    }

    fn pics(&self, m: Option<u8>) -> usize {
        self.pics.get(&m).copied().unwrap_or(0)
    }

    /// 이렇게 될 때까지 받는다
    fn until(&mut self, what: &str, ok: impl Fn(&Client) -> bool) {
        let end = Instant::now() + Duration::from_secs_f64(SOON);
        while !ok(self) {
            assert!(Instant::now() < end, "{what}: {SOON}초 안에 안 됨. 그림 {:?}, 받은 것 {:?}", self.pics, self.msgs);
            self.read();
        }
    }

    fn for_secs(&mut self, secs: f64) {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < end {
            self.read();
        }
    }

    fn read(&mut self) {
        match self.ws.read() {
            Ok(Message::Text(t)) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                match v["t"].as_str().unwrap_or("") {
                    "monitors" => self.list = MonitorInfo::list_from_json(&v),
                    // 새로 연 영상: 지금부터 이 번호의 그림은 마지막으로 부탁한 그 모니터의 것이어야 한다
                    "video" => {
                        let m = v["m"].as_u64().map(|m| m as u8);
                        let n = |k: &str| v[k].as_u64().unwrap() as u32;
                        let eye = self.asked.get(&m).map(|id| (Eye::new(n("w"), n("h")).unwrap(), id.clone()));
                        // 여러 대 보기에서는 어느 모니터인지 id로도 알려 준다
                        if let (Some(_), Some((_, id))) = (m, &eye) {
                            assert_eq!(v["id"], json!(id), "번호 {m:?}의 video에 다른 id");
                        }
                        self.eyes.insert(m, eye);
                    }
                    _ => {}
                }
                self.msgs.push(v);
            }
            Ok(Message::Binary(b)) => self.video(&b),
            Ok(m) => panic!("모르는 메시지 {m:?}"),
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => panic!("연결이 끊김: {e}"),
        }
    }

    /// 영상 조각: 머리 14바이트(한 대) 또는 16바이트(여러 대)
    fn video(&mut self, b: &[u8]) {
        let (key, multi) = (b[1] & 1 != 0, b[1] & 0x80 != 0);
        let seq = u32::from_le_bytes(b[2..6].try_into().unwrap());
        assert!(self.seq.is_none_or(|s| s + 1 == seq), "순번이 이어지지 않음: {:?} 다음 {seq}", self.seq);
        self.seq = Some(seq);
        self.send(json!({"t": "ack", "s": seq}));
        let m = multi.then(|| b[14]);
        if let Some(m) = m {
            let lo = self.lo.insert(m, b[15]);
            assert!(key || lo.is_some_and(|lo| lo.wrapping_add(1) == b[15]), "모니터 {m}의 순번이 이어지지 않음: {lo:?} 다음 {}", b[15]);
        }
        let Some(eye) = self.eyes.get_mut(&m) else { panic!("video보다 먼저 온 영상 (번호 {m:?})") };
        let Some((eye, id)) = eye else { return };
        if let Some(num) = eye.see(&b[if multi { 16 } else { 14 }..]).unwrap() {
            assert_eq!(format!("{num:016x}"), *id, "번호 {m:?}에 다른 모니터의 그림");
            // 보기를 바꾼 직후에는 앞서 부탁한 영상이 조금 더 온다
            if self.asked.get(&m) == Some(id) {
                *self.pics.entry(m).or_default() += 1;
            }
        }
    }
}

fn handshake(tcp: TcpStream, port: u16, path: &str) -> WebSocket<TcpStream> {
    let mut r = tungstenite::client(format!("ws://127.0.0.1:{port}{path}"), tcp);
    loop {
        match r {
            Ok((ws, _)) => return ws,
            Err(tungstenite::HandshakeError::Interrupted(h)) => r = h.handshake(),
            Err(e) => panic!("웹소켓: {e}"),
        }
    }
}

#[test]
fn switch_between_one_and_two() {
    let Some((_turn, port)) = host(&[one(), two()]) else { return };
    let mut c = Client::connect(port);
    c.single(0);
    c.until("1번의 그림", |c| c.pics(None) > 5 && c.list.len() == 2);
    for _ in 0..2 {
        c.all();
        c.until("두 대의 그림", |c| c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5);
        assert_eq!((c.count("video", Some(0)), c.count("video", Some(1))), (1, 1), "모니터마다 한 번씩만 연다");
        // 같은 것을 다시 부탁하면 이어서 온다
        c.all();
        c.until("이어서 온 그림", |c| c.pics(Some(0)) > 20 && c.pics(Some(1)) > 20);
        assert_eq!(c.count("video", None), 0, "그대로인데 다시 열었음");
        c.single(1);
        c.until("2번의 그림", |c| c.pics(None) > 5);
        assert_eq!(c.count("video", None), 1);
    }
}

#[test]
fn order_changes() {
    let Some((_turn, port)) = host(&[one(), two()]) else { return };
    let mut c = Client::connect(port);
    c.single(0);
    c.until("모니터 목록", |c| c.list.len() == 2 && c.pics(None) > 5);
    // 바뀐 것을 아직 모르고 옛 번호로 부탁해도 호스트는 id로 찾는다 (그림마다 Client::video가 본다)
    testgpu::set(&[two(), one()]);
    c.all();
    assert_eq!(c.asked[&Some(0)], one().id());
    c.until("옛 번호로 부탁한 그림", |c| c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5 && c.list[0].id == two().id());
    c.all();
    assert_eq!(c.asked, HashMap::from([(Some(0), two().id()), (Some(1), one().id())]));
    c.until("새 번호로 부탁한 그림", |c| c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5);
    // 보는 동안 바뀌면 새로 부탁할 때까지 그 번호로 같은 모니터가 이어진다
    c.forget();
    testgpu::set(&[one(), two()]);
    let again = |c: &Client, m| c.count("video", Some(m)) == 1 && c.pics(Some(m)) > 5;
    c.until("다시 연 그림", |c| again(c, 0) && again(c, 1) && c.list[0].id == one().id());
    c.all();
    c.until("바뀐 자리의 그림", |c| c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5);

    // 한 대 보기에서도 목록이 바뀌면 한 번 알린다 (예전에는 캡처를 잃은 순간 바뀐 것을 알리지 않았다)
    c.single(0);
    c.until("1번의 그림", |c| c.pics(None) > 5);
    c.forget();
    testgpu::set(&[Monitor { rect: (0, 0, 1024, 768), ..one() }, two()]);
    c.until("바뀐 크기", |c| c.count("monitors", None) == 1 && c.pics(None) > 5);
    assert_eq!((c.list[0].width, c.list[0].height), (1024, 768));
    c.for_secs(1.0);
    assert_eq!(c.count("monitors", None), 1, "같은 목록을 두 번 보냄");
}

#[test]
fn one_stops_and_comes_back() {
    let Some((_turn, port)) = host(&[one(), two()]) else { return };
    let mut c = Client::connect(port);
    c.single(0);
    c.until("모니터 목록", |c| c.list.len() == 2);
    c.all();
    c.until("두 대의 그림", |c| c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5);
    c.forget();
    testgpu::set(&[one(), Monitor { on: false, ..two() }]);
    c.until("2번이 멈췄다는 알림", |c| c.count("mon_off", Some(1)) == 1);
    c.forget();
    c.for_secs(1.0);
    assert!(c.pics(Some(0)) > 30, "2번이 멈추자 1번도 느려짐: 1초에 {}장", c.pics(Some(0)));
    assert_eq!((c.pics(Some(1)), c.count("mon_off", None), c.count("video", None)), (0, 0, 0));
    // 다시 부탁하면 아직 멈춰 있다고 다시 알린다
    c.all();
    c.until("다시 알림", |c| c.count("mon_off", Some(1)) == 1 && c.pics(Some(0)) > 5);
    c.forget();
    testgpu::set(&[one(), two()]);
    c.until("2번이 되살아남", |c| c.count("video", Some(1)) == 1 && c.pics(Some(1)) > 20 && c.pics(Some(0)) > 20);
    assert_eq!((c.count("video", Some(0)), c.count("mon_off", None)), (0, 0), "1번은 그대로여야 함");
}

/// 모니터 없이 시작한 호스트: 모니터가 생기면 다시 시작하지 않아도 코덱을 알아내 알리고, 보는 중에 모두 없어지면 한 번만 알린다
#[test]
fn no_monitor_at_start_and_while_viewing() {
    let Some((_turn, _)) = host(&[one()]) else { return };
    testgpu::set(&[]);
    let (port, status) = open_host("no_monitor");
    let h264 = |v: &Value| v["codecs"]["h264"]["encoders"].as_array().unwrap().len();
    let monitors = |status: &Path| {
        let v: Option<Value> = std::fs::read_to_string(status).ok().and_then(|s| serde_json::from_str(&s).ok());
        v.map(|v| v["monitors"].clone()).unwrap_or_default()
    };
    let mut c = Client::connect(port);
    assert_eq!(h264(&c.msgs[0]), 0, "모니터가 없는데 인코더가 있음");
    c.single(0);
    c.until("모니터가 없다는 알림", |c| c.count("no_display", None) == 1);
    c.until("상태 파일의 모니터 수", |_| monitors(&status) == 0);
    c.for_secs(1.0);
    assert_eq!((c.count("no_display", None), c.count("video", None), c.count("codecs", None)), (1, 0, 0));

    // 하나가 생긴다: 목록, 영상, 코덱
    c.forget();
    testgpu::set(&[one()]);
    c.until("생긴 모니터의 그림과 코덱", |c| c.pics(None) > 5 && c.list.len() == 1 && c.count("codecs", None) == 1);
    let codecs = c.msgs.iter().find(|v| v["t"] == "codecs").unwrap()["codecs"].clone();
    assert!(h264(&json!({"codecs": codecs})) > 0);
    c.until("상태 파일의 모니터 수", |_| monitors(&status) == 1);
    drop(c);
    // 새로 접속하면 처음부터 같은 목록을 받는다
    let mut c = Client::connect(port);
    assert_eq!(c.msgs[0]["codecs"], codecs);

    // 잠깐 빈 것은 알리지 않는다
    c.single(0);
    c.until("1번의 그림", |c| c.pics(None) > 5);
    assert_eq!(c.count("codecs", None), 0, "로그인 때 받은 목록을 다시 보냄");
    c.forget();
    testgpu::set(&[]);
    c.for_secs(1.5);
    testgpu::set(&[one(), two()]);
    c.until("다시 나온 그림", |c| c.pics(None) > 5 && c.list.len() == 2);
    c.for_secs(1.0);
    assert_eq!((c.count("no_display", None), c.count("codecs", None)), (0, 0), "잠깐 빈 것을 알림");

    // 두 대를 보는 중에 모두 없어졌다가 돌아온다
    c.all();
    c.until("두 대의 그림", |c| c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5);
    c.forget();
    testgpu::set(&[]);
    c.until("모니터가 없다는 알림", |c| c.count("no_display", None) == 1);
    c.for_secs(1.5);
    assert_eq!((c.count("no_display", None), c.count("codecs", None), c.count("video", None)), (1, 0, 0));
    c.forget();
    testgpu::set(&[one(), two()]);
    c.until("돌아온 두 대", |c| {
        c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5 && c.count("monitors", None) == 1 && c.count("codecs", None) == 1
    });
    c.for_secs(1.0);
    assert_eq!((c.count("no_display", None), c.count("codecs", None), c.count("monitors", None)), (0, 1, 1));
}

/// 보고 있는 동안 다른 기기가 깨우기를 부탁해도(맞게도 틀리게도) 그 접속은 그대로다
#[test]
fn wake_requests_do_not_disturb_the_viewer() {
    let Some((_turn, port)) = host(&[one(), two()]) else { return };
    // 지어낸 카드. 신호는 127.0.0.1의 이 포트로만 간다
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mac = host::wol::Mac::parse("02:AA:BB:CC:DD:01").unwrap();
    let card = host::addrs::WolAdapter {
        mac, ip: [192, 168, 77, 20].into(), prefix: 24, kind: host::addrs::NicKind::Eth, name: String::new(),
    };
    host::wake::net::set(vec![card], udp.local_addr().unwrap().port());
    let mut c = Client::connect(port);
    assert_eq!(c.msgs[0]["wake"], true);
    let token = c.msgs[0]["token"].clone();
    c.single(0);
    c.until("1번의 그림", |c| c.pics(None) > 5);
    c.forget();
    let asking = std::thread::spawn(move || {
        let talk = |list: &[Value]| {
            let mut ws = handshake(connect(port), port, "/wake");
            list.iter().map(|v| {
                ws.send(Message::text(v.to_string())).unwrap();
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
            }).collect::<Vec<Value>>()
        };
        let good = json!({"t": "auth", "for": "wake", "token": token});
        let wake = json!({"t": "wake", "mac": mac.to_string(), "ip": "192.168.77.10", "prefix": 24});
        assert_eq!(talk(&[good.clone(), wake.clone()]), [json!({"t": "wake_ready"}), json!({"t": "wake_sent"})]);
        for bad in [json!({"t": "auth", "for": "wake", "pw": PW}), json!({"t": "auth", "for": "wake", "token": "wrong"})] {
            assert_eq!(talk(&[bad]), [json!({"t": "auth_fail", "reason": "bad"})]);
        }
        // 원격 화면의 말은 듣지 않는다
        let start = json!({"t": "start", "monitor": 1, "fps": 30, "bitrate": 5, "codec": "h264", "streams": []});
        assert_eq!(talk(&[good, start])[1]["t"], "wake_fail");
    });
    while !asking.is_finished() {
        c.read();
    }
    asking.join().unwrap();
    let n = c.pics(None);
    c.until("이어지는 그림", |c| c.pics(None) > n + 20);
    let kinds: Vec<&str> = c.msgs.iter().map(|m| m["t"].as_str().unwrap()).filter(|t| !["hstat", "cursor"].contains(t)).collect();
    assert!(kinds.is_empty(), "보고 있는 접속에 온 것: {kinds:?}");
    // 여전히 이 접속이 조작한다
    c.single(1);
    c.until("2번의 그림", |c| c.pics(None) > 5);
}

/// 화면을 보는 동안에만 이 PC의 화면을 켜 둔다 (host::awake). 전원 요청과 빈 입력은 가짜 전원이 세기만 한다
#[test]
fn the_screen_is_kept_on_only_while_viewing() {
    let Some((_turn, port)) = host(&[one(), two()]) else { return };
    let power = host::awake::fake::of(port);
    let until = |what: &str, ok: &dyn Fn(&host::awake::fake::Seen) -> bool| {
        let end = Instant::now() + Duration::from_secs(40);
        while !ok(&power.seen()) {
            assert!(Instant::now() < end, "{what}: 안 됨 {:?}", power.seen());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until("앞 시험의 접속이 끝남", &|s| s.held == s.freed);
    // 화면이 꺼져 있고, 빈 입력을 두 번 넣어야 켜지는 PC
    power.change(|s| *s = host::awake::fake::Seen { off: Some(true), lights_after: 2, ..Default::default() });
    let counts = || (power.seen().held, power.seen().freed);

    // 로그인만 한 접속, 틀린 로그인, 소리·깨우기 접속: 아무 일도 없다
    let ask = |path: &str, first: Value| {
        let mut ws = handshake(connect(port), port, path);
        ws.send(Message::text(first.to_string())).unwrap();
        let v: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        (ws, v)
    };
    let (login, ok) = ask("/ws", json!({"t": "auth", "pw": PW, "ach": true}));
    let mut others = vec![
        ("/ws", json!({"t": "auth", "token": "wrong"}), "auth_fail"),
        ("/wake", json!({"t": "auth", "for": "wake", "token": ok["token"]}), "wake_ready"),
        ("/ach", json!({"t": "ach", "key": "wrong"}), "ach_fail"),
    ];
    if ok["ach"].is_string() {
        others.push(("/ach", json!({"t": "ach", "key": ok["ach"]}), "ach_ok")); // (소리 장치가 있는 PC에서만)
    }
    let open: Vec<_> = others.into_iter().map(|(path, first, want)| {
        let (ws, v) = ask(path, first);
        assert_eq!(v["t"], want, "{path}");
        ws
    }).collect();
    let mut c = Client::connect(port);
    c.send(json!({"t": "ping", "c": 1}));
    c.until("로그인만 한 접속의 답", |c| c.count("pong", None) == 1);
    assert_eq!((counts(), power.seen().pokes.len()), ((0, 0), 0));
    drop((login, open));

    // 화면을 부탁하면 걸고, 꺼진 화면을 켠다. 보기를 바꿔도 하나만 걸려 있다
    c.single(0);
    c.until("1번의 그림", |c| c.pics(None) > 5);
    until("화면이 켜짐", &|s| s.off == Some(false));
    c.all();
    c.until("두 대의 그림", |c| c.pics(Some(0)) > 5 && c.pics(Some(1)) > 5);
    assert_eq!((counts(), power.seen().pokes.len()), ((1, 0), 2));

    // 다른 기기가 로그인하면 먼저 보던 것은 바로 풀리고, 그 기기도 화면을 볼 때 건다
    let mut d = Client::connect(port);
    c.until("내보내짐", |c| c.count("kicked", None) == 1);
    until("먼저 보던 것이 풀림", &|s| (s.held, s.freed) == (1, 1));
    d.single(0);
    d.until("새 접속의 그림", |c| c.pics(None) > 5);
    assert_eq!(counts(), (2, 1));

    // 인사 없이 끊어져도 풀린다
    drop(d);
    until("마지막 보기가 나감", &|s| (s.held, s.freed) == (2, 2));
    assert_eq!(power.seen().pokes.len(), 2, "켜져 있는 화면에 입력을 넣음");
}
