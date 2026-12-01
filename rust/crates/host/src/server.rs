//! HTTPS + WebSocket 서버 (한 포트). 웹 뷰어 파일은 exe 안에 들어 있다.
//!
//! - GET /            웹 뷰어 (index.html)
//! - GET /static/...  웹 뷰어 파일
//! - GET /ws          WebSocket (로그인·제어·영상)

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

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
    /// 소리 출력 장치가 있는지
    pub audio: bool,
}

#[derive(Clone, Copy)]
struct ClientIp(IpAddr);

pub struct Args {
    pub data_dir: PathBuf,
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub no_tls: bool,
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
        return Err("접속 비밀번호가 없습니다 (data\\config.json의 password_hash)".into());
    }
    let tls = if cfg.tls { Some(crate::config::tls_config(&args.data_dir)?) } else { None };
    crate::display::init(&args.data_dir);
    crate::display::restore_leftovers();
    info!("인코더 확인 중…");
    let codecs = tokio::task::spawn_blocking(crate::stream::probe).await.map_err(|e| e.to_string())?;
    info!("H.264 {:?} / H.265 {:?} / AV1 {:?}", codecs.h264, codecs.hevc, codecs.av1);
    let app = Arc::new(App {
        hostname: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "원격".into()),
        cfg: cfg.clone(),
        auth: Mutex::new(Auth::default()),
        active: Mutex::new(None),
        codecs,
        audio: tokio::task::spawn_blocking(crate::audio::available).await.unwrap_or(false),
    });
    let router = Router::new()
        .route("/", get(index))
        .route("/static/{*path}", get(static_file))
        .route("/ws", get(ws))
        .with_state(app);

    let addr: SocketAddr = format!("{}:{}", cfg.bind, cfg.port).parse().map_err(|e| format!("주소: {e}"))?;
    let listener = TcpListener::bind(addr).await.map_err(|e| format!("포트 {}을 열 수 없음: {e}", cfg.port))?;
    info!("호스트 시작: {addr} ({})", if tls.is_some() { "https" } else { "http" });
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                warn!("접속 받기 오류: {e}");
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let svc = router.clone().map_request(move |mut req: axum::extract::Request<hyper::body::Incoming>| {
            req.extensions_mut().insert(ClientIp(peer.ip()));
            req
        });
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let hyper_svc = hyper_util::service::TowerToHyperService::new(svc);
            let builder = hyper::server::conn::http1::Builder::new();
            let r = match acceptor {
                Some(a) => match a.accept(tcp).await {
                    Ok(s) => builder.serve_connection(TokioIo::new(s), hyper_svc).with_upgrades().await,
                    Err(_) => return, // TLS 실패 (브라우저가 인증서를 거절하는 등)
                },
                None => builder.serve_connection(TokioIo::new(tcp), hyper_svc).with_upgrades().await,
            };
            let _ = r;
        });
    }
}
