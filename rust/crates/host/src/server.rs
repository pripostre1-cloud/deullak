//! HTTPS + WebSocket 서버 (한 포트). 웹 뷰어 파일은 exe 안에 들어 있다.
//!
//! - GET /            웹 뷰어 (index.html)
//! - GET /static/...  웹 뷰어 파일
//! - GET /ws          WebSocket (로그인·제어·영상)
//! - GET /ach         WebSocket (소리 전용, 로그인한 접속이 받은 열쇠로)
//! - GET /wake        WebSocket (다른 PC 대신 깨우기 — wake.rs)
//! - UDP 같은 포트     웹 뷰어의 UDP 길 (WebTransport — wt.rs)

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Extension, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tower::ServiceExt;

use crate::auth::Auth;
use crate::clipboard::{Clipboard, Echo};
use crate::config::HostConfig;
use crate::session::{self, Handle};
use crate::stream::Encoders;

#[derive(rust_embed::Embed)]
#[folder = "../../../web/"]
struct Web;

pub struct App {
    pub cfg: HostConfig,
    /// 설정 파일이 있는 폴더
    pub data_dir: PathBuf,
    pub auth: Mutex<Auth>,
    pub active: Mutex<Option<Handle>>,
    pub codecs: Arc<Encoders>,
    pub hostname: String,
    /// 인증서 지문 "AB:CD:…" (TLS를 끄면 없음) — 메인 창 호스팅 탭에 보여 줘서 뷰어의 첫 접속 확인과 대조
    pub fp: Option<String>,
    /// 소리 출력 장치가 있는지
    pub audio: bool,
    pub clipboard: Clipboard,
    /// 방금 뷰어에서 받아 넣은 클립보드 (되돌려 보내지 않게)
    pub echo_text: Echo<String>,
    pub echo_files: Echo<Vec<String>>,
    /// 파일 전송용 1분짜리 일회용 티켓
    pub tickets: Mutex<HashMap<String, Ticket>>,
    /// 호스트 시작 시각 (유닉스 초)
    pub since: u64,
    /// 접속 중인 뷰어의 마지막 영상 정보(video)와 통계(hstat) — 상태 파일용
    pub live: Mutex<serde_json::Value>,
    /// 중계 서버 등록 상태 {"id", "state": "off"|"connecting"|"connected"|"error", "error"} — 상태 파일용
    pub relay: Mutex<serde_json::Value>,
    /// 웹 뷰어의 UDP 길 (못 열었으면 없음). WebTransport 자체는 늘 암호화 — 페이지가 http면 브라우저가
    /// localhost에서만 쓰고 나머지는 알아서 안 쓴다
    pub wt: Option<Arc<crate::wt::WtServer>>,
    pub wake: crate::wake::Wake,
    /// 보는 동안 화면을 켜 두는 길
    pub power: Arc<dyn crate::awake::Power>,
    /// 이 PC의 주소와 네트워크
    pub nets: Arc<dyn crate::nets::Nets>,
    pub reader: crate::nets::Reader,
    /// 중계 서버가 정해져 있는지 (시작할 때, 또는 보기에서 넘겨받아서)
    pub relay_set: AtomicBool,
    /// 들락 ID를 알려 줄지. 넘겨받은 중계 서버는 처음 등록된 뒤부터 알린다
    relay_on: AtomicBool,
    /// 중계 서버에 등록하는 일을 시작하는 길
    relay_start: std::sync::OnceLock<Box<dyn Fn(relay::RelayCfg) + Send + Sync>>,
    /// 알려 줄 길이 바뀌었을 수 있음 → 접속이 바로 다시 읽는다
    pub routes_changed: tokio::sync::Notify,
}

/// 지금 시각 (유닉스 초)
pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 주소와 네트워크 종류를 읽는 것을 로그인 응답이 기다려 주는 시간
pub const LOGIN_WAIT: Duration = Duration::from_millis(200);
/// 접속해 있는 동안 다시 읽을 때 (로그인 때 늦어서 말하지 못한 것도 이때 알린다)
pub const WATCH_WAIT: Duration = Duration::from_secs(3);

/// 뷰어에게 알려 줄 이 PC에 닿는 길들 (로그인 응답 auth_ok의 "routes"와 "addrs"): 같은 네트워크·Tailscale 주소 + 들락 ID.
/// 뷰어는 이것으로 한 컴퓨터의 연결 방식들을 모은다 (로그인한 뷰어에게만 — 이 PC 호스팅 탭에 보이는 것과 같은 정보).
/// 네트워크 종류를 제때 읽지 못하면 주소만 알린다 (접속 중에 다시 읽어 routes로 보낸다)
pub async fn told(app: &App, wait: Duration) -> crate::nets::Told {
    app.reader.told(&app.nets, &app.cfg, app.relay_on.load(Ordering::Acquire), wait).await
}

/// 이 설정에서 알려 줄 길들. `relay`: 중계 서버가 정해져 있는지
pub fn routes_from(cfg: &HostConfig, relay: bool, ips: &[std::net::Ipv4Addr]) -> Vec<String> {
    let scheme = if cfg.tls { "https" } else { "http" };
    let mut out = Vec::new();
    let bind = cfg.bind.trim();
    match bind.parse::<std::net::IpAddr>() {
        // 모든 주소에서 받음 → 켜져 있는 어댑터 주소들
        Ok(ip) if ip.is_unspecified() => out.extend(ips.iter().map(|ip| format!("{scheme}://{ip}:{}", cfg.port))),
        // 이 PC 안에서만 받음 → 주소는 알려 주지 않음
        Ok(ip) if ip.is_loopback() => {}
        Ok(std::net::IpAddr::V4(ip)) => out.push(format!("{scheme}://{ip}:{}", cfg.port)),
        Ok(std::net::IpAddr::V6(ip)) => out.push(format!("{scheme}://[{ip}]:{}", cfg.port)),
        Err(_) if bind.is_empty() => out.extend(ips.iter().map(|ip| format!("{scheme}://{ip}:{}", cfg.port))),
        Err(_) => {}
    }
    if relay && !cfg.relay_id.is_empty() {
        out.push(format!("relay://{}", cfg.relay_id));
    }
    out
}

/// 서비스(메인 창)에 보여 줄 상태: 포트, 인코더, 모니터 수, 접속 중인 기기·영상·fps
fn status_json(app: &App, monitors: Option<usize>) -> serde_json::Value {
    let viewer = app.active.lock().unwrap().as_ref().map(|h| {
        let live = app.live.lock().unwrap().clone();
        serde_json::json!({"ip": h.ip.to_string(), "since": h.since, "video": live["video"], "stat": live["hstat"]})
    });
    let (c, _) = app.codecs.get();
    serde_json::json!({
        "pid": std::process::id(), "since": app.since, "port": app.cfg.port, "tls": app.cfg.tls,
        "system": crate::user::is_system(), "session": crate::user::session_id(),
        "codecs": {"h264": c.h264, "hevc": c.hevc, "av1": c.av1}, "audio": app.audio, "viewer": viewer, "fp": app.fp,
        "relay": app.relay.lock().unwrap().clone(),
        // 켜진 모니터 수 (아직 모르거나 알 수 없으면 null)
        "monitors": monitors,
    })
}

/// 상태 파일에 적을 모니터 수. 보통은 10초마다 세고, 하나도 없을 때는 돌아온 것을 바로 알게 2초마다 본다
#[derive(Default)]
struct Monitors {
    now: Option<usize>,
    /// 잇달아 하나도 없던 횟수
    none: u32,
}

impl Monitors {
    /// 센 것을 적는다 → 다음에 셀 때까지. 잠깐 빈 것(잠금 화면, 해상도 바꾸기)은 세 번 잇달아 없을 때까지 적지 않는다
    fn seen(&mut self, n: Option<usize>) -> Duration {
        self.none = if n == Some(0) { self.none.saturating_add(1) } else { 0 };
        if self.none == 0 || self.none >= 3 {
            self.now = n;
        }
        Duration::from_secs(if self.none > 0 { 2 } else { 10 })
    }
}

/// 상태 파일을 2초마다 새로 쓴다 (바꿔치기로 — 읽는 쪽이 반쯤 쓴 파일을 보지 않게)
async fn write_status(app: Arc<App>, path: PathBuf) {
    let tmp = path.with_extension("json.tmp");
    // 모니터는 다른 스레드에서 센다 (그래픽 드라이버가 멈춰도 상태는 계속 쓰게)
    let monitors = Arc::new(Mutex::new(Monitors::default()));
    let m = monitors.clone();
    let _ = std::thread::Builder::new().name("monitor-count".into()).spawn(move || loop {
        let n = crate::stream::monitor_count();
        let wait = m.lock().unwrap().seen(n);
        std::thread::sleep(wait);
    });
    loop {
        let n = monitors.lock().unwrap().now;
        let s = status_json(&app, n).to_string();
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub struct Ticket {
    pub kind: &'static str,
    pub path: PathBuf,
    pub session: u64,
    pub name: String,
    pub exp: Instant,
}

impl App {
    /// 중계 서버에 등록하기 시작한다 (호스트가 도는 동안 한 번만). 다시 시작하지 않아 보고 있는 접속이 끊기지 않는다
    pub fn join_relay(&self, rc: relay::RelayCfg) {
        self.relay_set.store(true, Ordering::Release);
        if let Some(start) = self.relay_start.get() {
            start(rc);
        }
    }

    /// 로그인한 세션만 받을 수 있는 1분짜리 일회용 전송 티켓
    pub fn ticket(&self, kind: &'static str, path: PathBuf, session: u64, name: String) -> String {
        let now = Instant::now();
        let mut t = self.tickets.lock().unwrap();
        t.retain(|_, v| v.exp > now);
        let tk = crate::config::token(24);
        t.insert(tk.clone(), Ticket { kind, path, session, name, exp: now + Duration::from_secs(60) });
        tk
    }

    fn take_ticket(&self, tk: &str, kind: &str) -> Option<Ticket> {
        let t = self.tickets.lock().unwrap().remove(tk)?;
        let alive = self.active.lock().unwrap().as_ref().map(|h| h.id) == Some(t.session);
        (t.kind == kind && t.exp > Instant::now() && alive).then_some(t)
    }
}

async fn download(Path(tk): Path<String>, State(app): State<Arc<App>>) -> Response {
    let Some(t) = app.take_ticket(&tk, "dl") else {
        return (StatusCode::FORBIDDEN, "다운로드 주소가 없거나 만료됐습니다. / The download link is missing or expired.").into_response();
    };
    let file = match tokio::fs::File::open(&t.path).await {
        Ok(f) => f,
        Err(e) => return (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    info!("파일 보냄: {}", t.path.display());
    let name = t.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::with_capacity(file, 1 << 20));
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename*=UTF-8''{}", crate::files::percent_encode(&name))),
        ],
        body,
    )
        .into_response()
}

async fn upload(Path(tk): Path<String>, State(app): State<Arc<App>>, body: axum::body::Body) -> Response {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let err = |code: StatusCode, msg: String| (code, axum::Json(serde_json::json!({"error": msg}))).into_response();
    let Some(t) = app.take_ticket(&tk, "ul") else {
        return err(StatusCode::FORBIDDEN, "업로드 주소가 없거나 만료됐습니다. / The upload link is missing or expired.".into());
    };
    let name = crate::files::safe_name(&t.name);
    let part = crate::files::unique_path(&t.path, &format!("{name}.part"));
    let r: Result<(PathBuf, u64), String> = async {
        let mut f = tokio::fs::File::create(&part).await.map_err(|e| e.to_string())?;
        let mut size = 0u64;
        let mut st = body.into_data_stream();
        while let Some(chunk) = st.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            f.write_all(&chunk).await.map_err(|e| e.to_string())?;
            size += chunk.len() as u64;
        }
        f.flush().await.map_err(|e| e.to_string())?;
        drop(f);
        let fin = crate::files::unique_path(&t.path, &name);
        tokio::fs::rename(&part, &fin).await.map_err(|e| e.to_string())?;
        Ok((fin, size))
    }
    .await;
    match r {
        Ok((fin, size)) => {
            info!("파일 받음: {} ({size} bytes)", fin.display());
            let n = fin.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            axum::Json(serde_json::json!({"path": fin.display().to_string(), "name": n, "size": size})).into_response()
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            warn!("파일 받기 실패 ({name}): {e}");
            err(StatusCode::INTERNAL_SERVER_ERROR, e)
        }
    }
}

/// 호스트 클립보드가 바뀌면 접속 중인 뷰어로 보낸다 (0.5초마다 확인)
async fn watch_clipboard(app: Arc<App>) {
    let mut seq = Clipboard::sequence();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let cur = Clipboard::sequence();
        if cur == seq || app.clipboard.setting() {
            continue; // (도우미가 넣는 중이면 끝난 뒤에 다시 본다 — 그때는 '우리가 바꾼 것'으로 걸러짐)
        }
        seq = cur;
        let Some(sess) = app.active.lock().unwrap().clone() else { continue };
        if app.clipboard.changed_by_us(cur) {
            continue;
        }
        // 이 PC에서 새로 복사함 → 지난번과 같은 내용이어도 보낸다 (그사이 접속 기기 클립보드가 바뀌었을 수 있고,
        // 같은 경로의 파일도 내용은 새것일 수 있다). 방금 뷰어에서 받아 넣은 것만 되돌려 보내지 않는다
        if let Some(text) = app.clipboard.get_text().await {
            if !text.is_empty() && !app.echo_text.is_echo(&text) {
                info!("클립보드: 호스트 → 뷰어 {}자", text.chars().count());
                sess.send_json(serde_json::json!({"t": "clip", "text": text}));
            }
        } else if let Some(paths) = app.clipboard.get_files().await {
            if !app.echo_files.is_echo(&paths) {
                let mut info = tokio::task::spawn_blocking(move || crate::files::expand_clip(&paths)).await.unwrap_or_default();
                info!(
                    "클립보드: 호스트 → 뷰어 파일 {}개 {:.1} MB{}",
                    info["count"],
                    info["total"].as_f64().unwrap_or(0.0) / 1e6,
                    if info["too_big"].as_bool() == Some(true) { " (너무 커서 보내지 않음)" } else { "" }
                );
                info["t"] = "clipfiles".into();
                sess.send_json(info);
            }
        } else {
            info!("클립보드: 호스트에서 바뀌었지만 글자나 파일이 아님");
        }
    }
}

#[derive(Clone, Copy)]
struct ClientIp(IpAddr);

/// 연결 하나의 손잡이 (요청 확장으로 핸들러에 넘어간다)
/// - prio: 직접 연결(QUIC) 스트림의 보내기 우선순위 — 소리 전용 연결이 높인다
/// - direct: 이 PC의 포트로 바로 들어온 연결 (같은 네트워크·Tailscale) — 웹 뷰어에게 UDP 길을 알려 준다
///   (중계로 온 연결은 TCP만 넘어오므로 알려 주지 않음)
#[derive(Clone, Default)]
struct ConnCtl {
    prio: Option<relay::p2p::StreamCtl>,
    direct: bool,
}

/// 소리 전용 스트림의 QUIC 보내기 우선순위 (영상 스트림은 0)
const AUDIO_PRIO: i32 = 10;

pub struct Args {
    pub data_dir: PathBuf,
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub no_tls: bool,
    /// 상태 파일 (서비스가 띄운 호스트: 서비스가 읽어서 메인 창에 보여 준다)
    pub status: Option<PathBuf>,
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn web_file(path: &str) -> Response {
    match Web::get(path) {
        Some(f) => (
            [(header::CONTENT_TYPE, mime(path)), (header::CACHE_CONTROL, "no-cache")],
            f.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn index() -> Response {
    web_file("index.html")
}

async fn static_file(Path(p): Path<String>) -> Response {
    web_file(&p)
}

async fn ws(
    ws: WebSocketUpgrade,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Extension(ctl): Extension<ConnCtl>,
    State(app): State<Arc<App>>,
) -> Response {
    ws.max_message_size(64 << 20).on_upgrade(move |sock| session::run(sock, ip, app, ctl.direct))
}

/// 소리 전용 연결 (로그인한 접속이 auth_ok로 받은 열쇠로 연다). 직접 연결(QUIC)이면 이 스트림을 영상보다 먼저 보내게 한다
async fn ach(
    ws: WebSocketUpgrade,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    Extension(ctl): Extension<ConnCtl>,
    State(app): State<Arc<App>>,
) -> Response {
    if let Some(p) = &ctl.prio {
        p.set_priority(AUDIO_PRIO);
        info!("소리 전용 연결: 직접 연결(QUIC)에서 영상보다 먼저 보냄");
    }
    ws.max_message_size(64 << 10).on_upgrade(move |sock| session::audio_channel(sock, ip, app))
}

/// 다른 PC 깨우기를 부탁하는 연결. 로그인하기 전에는 한 주소에서 몇 개만 열어 둘 수 있다
async fn wake(ws: WebSocketUpgrade, Extension(ClientIp(ip)): Extension<ClientIp>, State(app): State<Arc<App>>) -> Response {
    let Some(seat) = app.wake.seat(ip) else { return StatusCode::SERVICE_UNAVAILABLE.into_response() };
    let max = crate::wake::MAX_MESSAGE;
    ws.max_message_size(max).max_frame_size(max).on_upgrade(move |sock| crate::wake::run(sock, seat, ip, app))
}

/// 호스트 실행 (끝나지 않음)
pub async fn run(args: Args) -> Result<(), String> {
    let mut cfg = crate::config::load(&args.data_dir);
    if let Some(p) = args.port {
        cfg.port = p;
    }
    if let Some(b) = args.bind.clone() {
        cfg.bind = b;
    }
    if args.no_tls {
        cfg.tls = false;
    }
    if cfg.password_hash.is_none() {
        return Err(format!("접속 비밀번호가 없습니다 ({}의 password_hash)", args.data_dir.join("config.json").display()));
    }
    let tls = if cfg.tls {
        crate::config::ensure_cert(&args.data_dir)?;
        Some(crate::config::tls_config(&args.data_dir)?)
    } else {
        None
    };
    let fp = tls.as_ref().and_then(|_| crate::config::cert_fingerprint(&args.data_dir));
    if let Some(fp) = &fp {
        info!("인증서 지문 (SHA-256): {fp}");
    }
    crate::display::init(&args.data_dir);
    crate::display::restore_leftovers();
    info!("인코더 확인 중…");
    let codecs = tokio::task::spawn_blocking(Encoders::open).await.map_err(|e| e.to_string())?;
    let (c, _) = codecs.get();
    info!("H.264 {:?} / H.265 {:?} / AV1 {:?}", c.h264, c.hevc, c.av1);
    let mut addr: SocketAddr = format!("{}:{}", cfg.bind, cfg.port).parse().map_err(|e| format!("주소: {e}"))?;
    // 시험 빌드는 모든 주소에 여는 설정이어도 이 PC 안에서만 연다 (방화벽 확인 창이 뜨지 않게)
    if cfg!(feature = "test-gpu") && addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    // 웹 뷰어의 UDP 길: 같은 주소·포트(UDP). 못 열어도 TCP로는 그대로 된다
    let wt = match crate::wt::WtServer::start(addr) {
        Ok(w) => Some(Arc::new(w)),
        Err(e) => {
            warn!("웹 뷰어 UDP(WebTransport)를 열지 못함 — TCP만: {e}");
            None
        }
    };
    let app = Arc::new(App {
        hostname: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into()),
        fp,
        cfg: cfg.clone(),
        data_dir: args.data_dir.clone(),
        auth: Mutex::new(Auth::load(&args.data_dir, cfg.password_hash.as_deref().unwrap_or(""))),
        active: Mutex::new(None),
        codecs,
        audio: tokio::task::spawn_blocking(crate::audio::available).await.unwrap_or(false),
        clipboard: Clipboard::start(),
        echo_text: Echo::new(),
        echo_files: Echo::new(),
        tickets: Mutex::new(HashMap::new()),
        since: unix_now(),
        live: Mutex::new(serde_json::Value::Null),
        relay: Mutex::new(serde_json::json!({"id": cfg.relay_id, "state": "off"})),
        wt,
        wake: Default::default(),
        power: crate::awake::power(cfg.port),
        nets: crate::nets::nets(cfg.port),
        reader: Default::default(),
        relay_set: AtomicBool::new(cfg.relay.is_some()),
        relay_on: AtomicBool::new(cfg.relay.is_some()),
        relay_start: Default::default(),
        routes_changed: Default::default(),
    });
    tokio::spawn(watch_clipboard(app.clone()));
    if let Some(w) = app.wt.clone() {
        info!("웹 뷰어 UDP(WebTransport): udp/{}", w.port);
        tokio::spawn(w.clone().renew_loop());
        tokio::spawn(w.serve(app.clone()));
    }
    if let Some(p) = args.status.clone() {
        tokio::spawn(write_status(app.clone(), p));
    }
    let relay_app = app.clone();
    let router = Router::new()
        .route("/", get(index))
        .route("/static/{*path}", get(static_file))
        .route("/ws", get(ws))
        .route("/ach", get(ach))
        .route("/wake", get(wake))
        .route("/dl/{ticket}", get(download))
        .route("/ul/{ticket}", axum::routing::post(upload).layer(axum::extract::DefaultBodyLimit::disable()))
        .with_state(app);

    let listener = TcpListener::bind(addr).await.map_err(|e| format!("포트 {}을 열 수 없음: {e}", cfg.port))?;
    info!("호스트 시작: {addr} ({})", if tls.is_some() { "https" } else { "http" });
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);

    // 인터넷 너머 연결: 중계 서버에 등록해 두고, 거쳐 오는 접속도 같은 방식(TLS + HTTP/WebSocket)으로 받는다
    {
        let (app, router, acceptor, dir) = (relay_app.clone(), router.clone(), acceptor.clone(), args.data_dir.clone());
        let _ = relay_app.relay_start.set(Box::new(move |rc| start_relay(&app, &router, &acceptor, &dir, rc)));
    }
    if let Some(s) = &cfg.relay {
        match relay::RelayCfg::parse(s) {
            Ok(rc) => relay_app.join_relay(rc),
            Err(e) => {
                warn!("중계 서버 설정이 올바르지 않음: {e}");
                *relay_app.relay.lock().unwrap() = serde_json::json!({"id": cfg.relay_id, "state": "error", "error": e.text(true), "en": e.text(false)});
            }
        }
    }

    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                warn!("접속 받기 오류: {e}");
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        serve_conn(router.clone(), tcp, peer.ip(), acceptor.clone(), ConnCtl { prio: None, direct: true });
    }
}

/// 중계 서버에 등록하고 끊기면 다시 등록하는 일을 뒤에서 돌린다 (지금 보고 있는 접속은 건드리지 않는다)
fn start_relay(app: &Arc<App>, router: &Router, acceptor: &Option<tokio_rustls::TlsAcceptor>, data_dir: &std::path::Path, rc: relay::RelayCfg) {
    let cfg = &app.cfg;
    info!("중계 서버: {} (ID {})", rc.addr, relay::proto::format_id(&cfg.relay_id));
    let (r2, a2, app2) = (router.clone(), acceptor.clone(), app.clone());
    let on_conn: relay::client::OnConn = Arc::new(move |tcp, ip| {
        info!("중계로 들어온 연결: {ip}");
        let _ = tcp.set_nodelay(true);
        serve_conn(r2.clone(), tcp, ip, a2.clone(), ConnCtl::default());
    });
    // 직접 연결 (UDP 구멍 뚫기 + QUIC): 안쪽은 똑같이 TLS + HTTP/WebSocket
    let on_punch = match p2p_server(data_dir) {
        Ok(server) => {
            let (r3, a3) = (router.clone(), acceptor.clone());
            let on_stream: relay::p2p::OnStream = Arc::new(move |stream, ip, sc| {
                serve_conn(r3.clone(), stream, ip, a3.clone(), ConnCtl { prio: Some(sc), direct: false })
            });
            let lan: Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync> =
                Arc::new(|| crate::addrs::local_ipv4s().into_iter().map(|a| IpAddr::V4(a.ip)).collect());
            Some(relay::p2p::host_handler(rc.clone(), server, lan, on_stream, Arc::new(|s: &str| info!("{s}"))))
        }
        Err(e) => {
            warn!("직접 연결을 준비하지 못함 (중계만 씀): {e}");
            None
        }
    };
    let id = cfg.relay_id.clone();
    // 휴대폰 브라우저도 중계로 받을 때의 주소 (메인 창이 보여 주고 복사·QR)
    let web = cfg.relay_web;
    let web_url = if web { Some(crate::config::web_url(data_dir, &rc, &id, &cfg.relay_web_domain)) } else { None };
    match &web_url {
        // 주소에는 꼬리표가 들어 있어서 로그에 남기지 않는다
        Some(Ok(_)) => info!("휴대폰 브라우저도 중계 서버로 받음 (주소는 메인 창)"),
        Some(Err(e)) => warn!("브라우저 주소를 만들 수 없음: {}", e.text(true)),
        None => {}
    }
    let on_state: relay::client::OnState = Arc::new(move |st| {
        use relay::client::LinkState;
        if st == LinkState::Connected && !app2.relay_on.swap(true, Ordering::AcqRel) {
            app2.routes_changed.notify_waiters();
        }
        let mut r = app2.relay.lock().unwrap();
        // 예전 중계 서버: 등록은 그대로, 브라우저 주소 대신 이유만
        if st == LinkState::WebOld {
            if r["web_error"].is_null() {
                warn!("중계 서버가 예전 버전이라 브라우저 접속을 이어 주지 못함");
            }
            let o = r.as_object_mut().expect("relay 상태");
            o.remove("web_url");
            o.insert("web_error".into(), "중계 서버가 예전 버전이라 브라우저 접속을 이어 주지 못합니다 — 중계 서버를 새 버전으로 바꾸세요".into());
            o.insert("web_en".into(), "The relay server is an older version that can't pass browser connections — update the relay server".into());
            return;
        }
        let (state, err) = match &st {
            LinkState::Connecting => ("connecting", String::new()),
            LinkState::Connected | LinkState::WebOld => ("connected", String::new()),
            LinkState::Failed(e) => ("error", e.text(true)),
        };
        if r["state"] != state || r["error"] != err.as_str() {
            match &st {
                LinkState::Connected => info!("중계 서버에 등록됨"),
                LinkState::Failed(e) => warn!("중계 서버: {e}"),
                _ => {}
            }
        }
        let mut v = serde_json::json!({"id": id, "state": state, "error": err, "web": web, "en": match &st {
            LinkState::Failed(e) => e.text(false),
            _ => String::new(),
        }});
        match &web_url {
            Some(Ok(u)) => v["web_url"] = u.clone().into(),
            Some(Err(e)) => {
                v["web_error"] = e.text(true).into();
                v["web_en"] = e.text(false).into();
            }
            None => {}
        }
        *r = v;
    });
    tokio::spawn(relay::client::host_loop(rc, cfg.relay_id.clone(), web, on_state, on_conn, on_punch));
}

/// 직접 연결의 QUIC 서버 설정 (호스트 인증서 그대로 — cert.pem/key.pem)
fn p2p_server(dir: &std::path::Path) -> Result<relay::p2p::ServerConfig, String> {
    let cert_pem = std::fs::read(dir.join("cert.pem")).map_err(|e| format!("cert.pem: {e}"))?;
    let key_pem = std::fs::read(dir.join("key.pem")).map_err(|e| format!("key.pem: {e}"))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_pem.as_slice()).filter_map(|c| c.ok()).collect();
    let key = rustls_pemfile::private_key(&mut key_pem.as_slice())
        .map_err(|e| format!("key.pem: {e}"))?
        .ok_or("key.pem에 키가 없음")?;
    relay::p2p::server_config(certs, key)
}

/// 연결 하나를 받아서 (TLS면 손잡고) HTTP/WebSocket으로 처리한다 — 직접 들어온 연결과 중계로 온 연결 공통.
/// ip: 접속 기기의 실제 IP (중계로 왔으면 중계 서버가 알려 준 것) — 로그인 잠금·상태 표시에 쓴다
/// ctl: 이 연결의 손잡이 (QUIC 우선순위)
fn serve_conn<S>(router: Router, tcp: S, ip: IpAddr, acceptor: Option<tokio_rustls::TlsAcceptor>, ctl: ConnCtl)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = router.map_request(move |mut req: axum::extract::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(ClientIp(ip));
        req.extensions_mut().insert(ctl.clone());
        req
    });
    tokio::spawn(async move {
        let hyper_svc = hyper_util::service::TowerToHyperService::new(svc);
        let builder = hyper::server::conn::http1::Builder::new();
        let r = match acceptor {
            Some(a) => match tokio::time::timeout(Duration::from_secs(15), a.accept(tcp)).await {
                Ok(Ok(s)) => builder.serve_connection(TokioIo::new(s), hyper_svc).with_upgrades().await,
                _ => return, // TLS 실패 (브라우저가 인증서를 거절하는 등)·시간 초과
            },
            None => builder.serve_connection(TokioIo::new(tcp), hyper_svc).with_upgrades().await,
        };
        let _ = r;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(bind: &str) -> HostConfig {
        HostConfig {
            bind: bind.into(),
            port: 8443,
            tls: true,
            password_hash: None,
            relay: None,
            relay_id: "123456789".into(),
            relay_web: false,
            relay_web_domain: String::new(),
        }
    }

    #[test]
    fn monitor_count_skips_short_gaps() {
        let (mut m, secs) = (Monitors::default(), Duration::from_secs);
        assert_eq!((m.seen(Some(2)), m.now), (secs(10), Some(2)));
        // 두 번까지는 잠깐 빈 것
        assert_eq!((m.seen(Some(0)), m.seen(Some(0)), m.now), (secs(2), secs(2), Some(2)));
        assert_eq!((m.seen(Some(1)), m.now), (secs(10), Some(1)));
        for _ in 0..3 {
            assert_eq!(m.seen(Some(0)), secs(2));
        }
        assert_eq!(m.now, Some(0));
        // 돌아오면 바로, 셀 수 없으면 모르는 것으로
        assert_eq!((m.seen(Some(1)), m.now), (secs(10), Some(1)));
        assert_eq!((m.seen(None), m.now), (secs(10), None));
    }

    /// 부탁받는 쪽 흉내: 이 라우터를 진짜처럼 TLS로 연다 → 주소, 지문
    fn fake_host(router: Router) -> (String, [u8; 32]) {
        let dir = std::env::temp_dir().join(format!("deullak-fake-{}", crate::config::token(6)));
        std::fs::create_dir_all(&dir).unwrap();
        crate::config::ensure_cert(&dir).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(crate::config::tls_config(&dir).unwrap());
        let mut pin = [0; 32];
        let fp = crate::config::cert_fingerprint(&dir).unwrap();
        fp.split(':').zip(&mut pin).for_each(|(h, b)| *b = u8::from_str_radix(h, 16).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let listener = TcpListener::from_std(listener).unwrap();
                while let Ok((tcp, peer)) = listener.accept().await {
                    serve_conn(router.clone(), tcp, peer.ip(), Some(acceptor.clone()), ConnCtl::default());
                }
            })
        });
        (url, pin)
    }

    /// 보기 앱이 깨우기를 부탁한 결과
    fn ask_wake((url, pin): &(String, [u8; 32]), cards: usize, cancel: &std::sync::atomic::AtomicBool) -> Result<(), viewer::wake::AskError> {
        let helper = viewer::wake::Helper { url: url.clone(), pin: *pin, token: "token".into() };
        viewer::wake::ask(&helper, "", &vec![viewer::store::WolEntry::default(); cards], cancel)
    }

    #[test]
    fn old_hosts_are_never_asked_through_ws() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use viewer::wake::AskError;
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let count = move || {
            h.fetch_add(1, Ordering::Relaxed);
            async { StatusCode::OK }
        };
        // /wake가 없는 예전 호스트: /ws에 로그인하면 보고 있던 사람이 끊긴다
        let old = fake_host(Router::new().route("/", get(count.clone())).route("/ws", get(count)));
        assert_eq!(ask_wake(&old, 1, &Default::default()), Err(AskError::Old));
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        // 암호화하지 않는 주소로는 붙지도 않는다
        let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        plain.set_nonblocking(true).unwrap();
        let url = format!("http://{}", plain.local_addr().unwrap());
        assert_eq!(ask_wake(&(url, old.1), 1, &Default::default()), Err(AskError::Connect));
        assert!(plain.accept().is_err());
    }

    /// 인증서가 다르면 요청도 가지 않는다: 그 서버가 무엇이라고 답하든 "인증서가 다름"이다. 원격 접속(/ws)도 같다
    #[test]
    fn other_certificates_get_no_request_at_all() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for status in [StatusCode::NOT_FOUND, StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK] {
            let hits = Arc::new(AtomicUsize::new(0));
            let h = hits.clone();
            let (url, pin) = fake_host(Router::new().fallback(move || {
                h.fetch_add(1, Ordering::Relaxed);
                async move { status }
            }));
            assert_eq!(ask_wake(&(url.clone(), [7; 32]), 1, &Default::default()), Err(viewer::wake::AskError::Cert), "{status}");
            let e = viewer::login_token(&url, viewer::Tls::Pin([7; 32]), "pw").unwrap_err();
            assert!(e.contains("인증서") || e.contains("certificate"), "{e}");
            assert_eq!(hits.load(Ordering::Relaxed), 0, "{status}");
            // 맞는 인증서면 그 서버의 답을 본다
            let r = ask_wake(&(url, pin), 1, &Default::default());
            assert_ne!(r, Err(viewer::wake::AskError::Cert));
            assert_eq!(hits.load(Ordering::Relaxed), 1, "{status}");
        }
    }

    #[test]
    fn helper_answers_and_drops() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use viewer::wake::AskError;
        /// 메시지를 받을 때마다 하나씩 답하고, 답이 떨어지면 끊는다. 빈 글이면 알리고 가만히 있는다
        type Script = (&'static [&'static str], Arc<AtomicBool>);
        async fn play(ws: WebSocketUpgrade, State((script, stuck)): State<Script>) -> Response {
            use axum::extract::ws::Message;
            ws.on_upgrade(async move |mut sock| {
                for s in script {
                    let Some(Ok(Message::Text(_))) = sock.recv().await else { return };
                    if s.is_empty() {
                        stuck.store(true, Ordering::Relaxed);
                        std::future::pending::<()>().await;
                    }
                    let _ = sock.send(Message::Text((*s).into())).await;
                }
                let _ = sock.recv().await;
            })
        }
        let host = |script: &'static [&'static str]| {
            let stuck = Arc::new(AtomicBool::new(false));
            (fake_host(Router::new().route("/wake", get(play)).with_state((script, stuck.clone()))), stuck)
        };
        let ask = |script, cards| ask_wake(&host(script).0, cards, &Default::default());
        const READY: &str = r#"{"t":"wake_ready"}"#;
        const SENT: &str = r#"{"t":"wake_sent"}"#;
        const RECENT: &str = r#"{"t":"wake_fail","reason":"recent"}"#;
        const BUSY: &str = r#"{"t":"wake_fail","reason":"busy"}"#;
        const NO_CARD: &str = r#"{"t":"wake_fail","reason":"no_card"}"#;
        assert_eq!(ask(&[READY, SENT], 1), Ok(()));
        // 방금 보냈다고 하면 보낸 것 (취소하고 바로 다시 누른 경우)
        assert_eq!(ask(&[READY, RECENT], 1), Ok(()));
        assert_eq!(ask(&[READY, NO_CARD, SENT], 2), Ok(()));
        assert_eq!(ask(&[READY, BUSY, NO_CARD], 2), Err(AskError::Busy));
        assert_eq!(ask(&[READY, NO_CARD], 1), Err(AskError::NoCard));
        assert_eq!(ask(&[READY, r#"{"t":"wake_fail","reason":"send"}"#], 1), Err(AskError::Send));
        for (reason, e) in [("bad", AskError::Login), ("locked", AskError::Locked), ("busy", AskError::Busy)] {
            let s: &'static str = format!(r#"{{"t":"auth_fail","reason":"{reason}"}}"#).leak();
            assert_eq!(ask(vec![s].leak(), 1), Err(e));
        }
        // 도중에 끊김: 하나라도 보냈으면 된 것
        assert_eq!(ask(&[], 1), Err(AskError::Connect));
        assert_eq!(ask(&[READY], 1), Err(AskError::Connect));
        assert_eq!(ask(&[READY, SENT], 2), Ok(()));
        assert_eq!(ask(&["?"], 1), Err(AskError::Connect));
        // 저장된 것과 다른 인증서에는 아무 말도 하지 않는다
        let (mut h, stuck) = host(&[""]);
        h.1 = [7; 32];
        assert_eq!(ask_wake(&h, 1, &Default::default()), Err(AskError::Cert));
        assert!(!stuck.load(Ordering::Relaxed));
        // 답을 기다리는 동안 취소
        let (h, stuck) = host(&[READY, ""]);
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        let t = std::thread::spawn(move || ask_wake(&h, 1, &c));
        while !stuck.load(Ordering::Relaxed) && !t.is_finished() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let t0 = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(t.join().unwrap(), Err(AskError::Connect));
        assert!(stuck.load(Ordering::Relaxed) && t0.elapsed() < Duration::from_secs(8), "취소가 늦음: {:?}", t0.elapsed());
    }

    #[test]
    fn routes_for_viewer() {
        let ips = ["192.168.0.5".parse().unwrap(), "100.101.102.103".parse().unwrap()];
        assert_eq!(
            routes_from(&cfg("0.0.0.0"), true, &ips),
            ["https://192.168.0.5:8443", "https://100.101.102.103:8443", "relay://123456789"]
        );
        assert_eq!(routes_from(&cfg("127.0.0.1"), false, &ips), Vec::<String>::new());
        assert_eq!(routes_from(&cfg("192.168.0.5"), false, &ips), ["https://192.168.0.5:8443"]);
        let mut c = cfg("");
        c.tls = false;
        assert_eq!(routes_from(&c, false, &ips[..1]), ["http://192.168.0.5:8443"]);
    }
}
