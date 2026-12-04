//! HTTPS + WebSocket 서버 (한 포트). 웹 뷰어 파일은 exe 안에 들어 있다.
//!
//! - GET /            웹 뷰어 (index.html)
//! - GET /static/...  웹 뷰어 파일
//! - GET /ws          WebSocket (로그인·제어·영상)
//! - GET /ach         WebSocket (소리 전용, 로그인한 접속이 받은 열쇠로)

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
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
use crate::stream::Codecs;

#[derive(rust_embed::Embed)]
#[folder = "../../../web/"]
struct Web;

pub struct App {
    pub cfg: HostConfig,
    pub auth: Mutex<Auth>,
    pub active: Mutex<Option<Handle>>,
    pub codecs: Codecs,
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
}

/// 지금 시각 (유닉스 초)
pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 서비스(메인 창)에 보여 줄 상태: 포트, 인코더, 접속 중인 기기·영상·fps
fn status_json(app: &App) -> serde_json::Value {
    let viewer = app.active.lock().unwrap().as_ref().map(|h| {
        let live = app.live.lock().unwrap().clone();
        serde_json::json!({"ip": h.ip.to_string(), "since": h.since, "video": live["video"], "stat": live["hstat"]})
    });
    let c = &app.codecs;
    serde_json::json!({
        "pid": std::process::id(), "since": app.since, "port": app.cfg.port, "tls": app.cfg.tls,
        "system": crate::user::is_system(), "session": crate::user::session_id(),
        "codecs": {"h264": c.h264, "hevc": c.hevc, "av1": c.av1}, "audio": app.audio, "viewer": viewer, "fp": app.fp,
        "relay": app.relay.lock().unwrap().clone(),
    })
}

/// 상태 파일을 2초마다 새로 쓴다 (바꿔치기로 — 읽는 쪽이 반쯤 쓴 파일을 보지 않게)
async fn write_status(app: Arc<App>, path: PathBuf) {
    let tmp = path.with_extension("json.tmp");
    loop {
        let s = status_json(&app).to_string();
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
#[derive(Clone, Default)]
struct ConnCtl {
    prio: Option<relay::p2p::StreamCtl>,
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

async fn ws(ws: WebSocketUpgrade, Extension(ClientIp(ip)): Extension<ClientIp>, State(app): State<Arc<App>>) -> Response {
    ws.max_message_size(64 << 20).on_upgrade(move |sock| session::run(sock, ip, app))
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
    let codecs = tokio::task::spawn_blocking(crate::stream::probe).await.map_err(|e| e.to_string())?;
    info!("H.264 {:?} / H.265 {:?} / AV1 {:?}", codecs.h264, codecs.hevc, codecs.av1);
    let app = Arc::new(App {
        hostname: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into()),
        fp,
        cfg: cfg.clone(),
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
    });
    tokio::spawn(watch_clipboard(app.clone()));
    if let Some(p) = args.status.clone() {
        tokio::spawn(write_status(app.clone(), p));
    }
    let relay_app = app.clone();
    let router = Router::new()
        .route("/", get(index))
        .route("/static/{*path}", get(static_file))
        .route("/ws", get(ws))
        .route("/ach", get(ach))
        .route("/dl/{ticket}", get(download))
        .route("/ul/{ticket}", axum::routing::post(upload).layer(axum::extract::DefaultBodyLimit::disable()))
        .with_state(app);

    let addr: SocketAddr = format!("{}:{}", cfg.bind, cfg.port).parse().map_err(|e| format!("주소: {e}"))?;
    let listener = TcpListener::bind(addr).await.map_err(|e| format!("포트 {}을 열 수 없음: {e}", cfg.port))?;
    info!("호스트 시작: {addr} ({})", if tls.is_some() { "https" } else { "http" });
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);

    // 인터넷 너머 연결: 중계 서버에 등록해 두고, 거쳐 오는 접속도 같은 방식(TLS + HTTP/WebSocket)으로 받는다
    if let Some(s) = &cfg.relay {
        match relay::RelayCfg::parse(s) {
            Ok(rc) => {
                info!("중계 서버: {} (ID {})", rc.addr, relay::proto::format_id(&cfg.relay_id));
                let (r2, a2, app2) = (router.clone(), acceptor.clone(), relay_app.clone());
                let on_conn: relay::client::OnConn = Arc::new(move |tcp, ip| {
                    info!("중계로 들어온 연결: {ip}");
                    let _ = tcp.set_nodelay(true);
                    serve_conn(r2.clone(), tcp, ip, a2.clone(), ConnCtl::default());
                });
                // 직접 연결 (UDP 구멍 뚫기 + QUIC): 안쪽은 똑같이 TLS + HTTP/WebSocket
                let on_punch = match p2p_server(&args.data_dir) {
                    Ok(server) => {
                        let (r3, a3) = (router.clone(), acceptor.clone());
                        let on_stream: relay::p2p::OnStream = Arc::new(move |stream, ip, sc| {
                            serve_conn(r3.clone(), stream, ip, a3.clone(), ConnCtl { prio: Some(sc) })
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
                let web_url = if web { Some(crate::config::web_url(&args.data_dir, &rc, &id, &cfg.relay_web_domain)) } else { None };
                match &web_url {
                    // 주소에는 꼬리표가 들어 있어서 로그에 남기지 않는다
                    Some(Ok(_)) => info!("휴대폰 브라우저도 중계 서버로 받음 (주소는 메인 창)"),
                    Some(Err(e)) => warn!("브라우저 주소를 만들 수 없음: {}", e.text(true)),
                    None => {}
                }
                let on_state: relay::client::OnState = Arc::new(move |st| {
                    use relay::client::LinkState;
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
        serve_conn(router.clone(), tcp, peer.ip(), acceptor.clone(), ConnCtl::default());
    }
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
