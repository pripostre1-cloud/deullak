//! 호스트와의 WebSocket 연결 — 별도 스레드의 tokio 런타임에서 돈다.
//!
//! 프로토콜은 웹 뷰어와 같다 (host/server.py 참고).
//!
//! 호스트 주소는 "https://주소:포트"(직접) 또는 "relay://123456789"(인터넷 너머, 중계 서버를 거침).
//! 어느 쪽이든 dial()이 호스트와 이어진 TCP 소켓을 주고, 그 위에서 똑같이 TLS(지문 확인) + WebSocket.
//! - 첫 메시지 {"t":"auth","pw"|"token"} → {"t":"auth_ok",...} 또는 {"t":"auth_fail"}
//! - 영상/소리: 이진 메시지 = 헤더(종류 1B, 플래그 1B, 시퀀스 4B, 캡처 시각 ms 8B) + 데이터
//! - 영상 패킷을 받으면 바로 {"t":"ack","s":시퀀스,"r":받은 시각} (r: 접속마다 0부터인 ms — 호스트가 한 방향 지연을 잰다)
//! - 호스트에서 5초 동안 아무것도 안 오면(퐁은 1초마다) 끊긴 것으로 보고 바로 다시 연결 (망이 바뀌어 길이 죽은 경우)
//! - 소리 전용 연결: auth에 "ach":true → auth_ok의 "ach"(열쇠)로 연결을 하나 더 열어(/ach) 소리만 받는다.
//!   같은 연결이면 보낼 영상이 쌓일 때 소리도 그 뒤에서 기다린다. 소리는 두 길 어느 쪽으로 와도 순번으로 걸러서 넘긴다.

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, MaybeTlsStream};

use crate::lang::t as tr;
use crate::log;

#[derive(Clone, Debug)]
pub enum Tls {
    /// ws:// (같은 PC 시험용)
    Plain,
    /// 정식 인증서 → 일반 검증
    Verify,
    /// 자체 서명 → 이 지문(sha256)일 때만
    Pin([u8; 32]),
}

pub enum Event {
    Json(Value),
    State(String),
    /// 원격 화면 창의 깨우기가 알려 옴 (몇 번째로 누른 것인지)
    Wake(u32, crate::wakeui::Said),
    /// 로그인한 뒤 뒤에서 알아낸 것 (몇 번째 접속인지)
    Found(u32, crate::noticeui::Found),
}

/// 영상 패킷 머리 (14바이트 기본, `flags & 0x80`이면 16바이트 확장: 모니터 번호·모니터별 순번)
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VideoHeader {
    pub kind: u8,
    pub flags: u8,
    pub seq: u32,
    pub cap: f64,
    pub monitor: Option<usize>,
    pub mon_seq_lo: Option<u8>,
    pub header_len: usize,
}

impl VideoHeader {
    pub fn keyframe(&self) -> bool {
        self.flags & 1 != 0
    }
}

/// 이진 영상 패킷 머리를 읽는다. 짧거나(14바이트 미만) 확장 비트가 켜졌는데 잘린 경우(14~15바이트) `None`.
pub(crate) fn parse_video_header(data: &[u8]) -> Option<VideoHeader> {
    if data.len() < 14 {
        return None;
    }
    let kind = data[0];
    let flags = data[1];
    let seq = u32::from_le_bytes([data[2], data[3], data[4], data[5]]);
    let cap = f64::from_le_bytes(data[6..14].try_into().ok()?);
    if flags & 0x80 != 0 {
        if data.len() < 16 {
            return None;
        }
        Some(VideoHeader {
            kind,
            flags,
            seq,
            cap,
            monitor: Some(data[14] as usize),
            mon_seq_lo: Some(data[15]),
            header_len: 16,
        })
    } else {
        Some(VideoHeader {
            kind,
            flags,
            seq,
            cap,
            monitor: None,
            mon_seq_lo: None,
            header_len: 14,
        })
    }
}

pub struct Callbacks {
    pub on_event: Box<dyn Fn(Event) + Send + Sync>,
    pub on_video: Box<dyn Fn(VideoHeader, Vec<u8>) + Send + Sync>,
    /// (종류, 플래그, 호스트 캡처 시각 ms, 데이터)
    pub on_audio: Box<dyn Fn(u8, u8, f64, &[u8]) + Send + Sync>,
}

/// 네트워크 스레드와 다른 스레드가 같이 보는 값 (지연 계산·통계용)
#[derive(Default)]
pub struct Shared {
    /// 호스트 시각 = 이 기기 시각 + offset (ms, f64 비트)
    offset: AtomicU64,
    has_offset: AtomicBool,
    rtt: AtomicU64,
    /// 소리 전용 연결: 0 없음(영상과 같은 연결로 받음), 1 여는 중, 2 열림
    ach: AtomicU8,
}

impl Shared {
    /// 소리가 전용 연결로 오는지 (통계 표시용)
    pub fn audio_separate(&self) -> bool {
        self.ach.load(Ordering::Relaxed) == 2
    }
    pub fn offset(&self) -> Option<f64> {
        if self.has_offset.load(Ordering::Relaxed) {
            Some(f64::from_bits(self.offset.load(Ordering::Relaxed)))
        } else {
            None
        }
    }
    pub fn rtt(&self) -> f64 {
        f64::from_bits(self.rtt.load(Ordering::Relaxed))
    }
}

enum Cmd {
    Send(String),
    Login(Value),
    Stop,
}

#[derive(Clone)]
pub struct Net {
    tx: mpsc::UnboundedSender<Cmd>,
    pub shared: Arc<Shared>,
}

impl Net {
    pub fn start(url: &str, tls: Tls, creds: Value, cb: Callbacks) -> Net {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::default());
        let net = Net { tx, shared: shared.clone() };
        let url = url.to_string();
        std::thread::Builder::new()
            .name("net".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio");
                rt.block_on(main_loop(url, tls, creds, cb, rx, shared));
            })
            .expect("net thread");
        net
    }

    pub fn send(&self, v: Value) {
        let _ = self.tx.send(Cmd::Send(v.to_string()));
    }

    pub fn login(&self, creds: Value) {
        let _ = self.tx.send(Cmd::Login(creds));
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Cmd::Stop);
    }
}

/// path: "/ws"(로그인·제어·영상) 또는 "/ach"(소리 전용)
fn ws_url(url: &str, path: &str) -> String {
    if is_relay(url) {
        return format!("wss://deullak{path}");
    }
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let host = rest.split('/').next().unwrap_or(rest);
    format!("{}://{}{path}", if scheme == "https" { "wss" } else { "ws" }, host)
}

/// 중계 서버를 거치는 호스트 ("relay://123456789")
pub fn is_relay(url: &str) -> bool {
    url.starts_with("relay://")
}

/// TLS(SNI)와 HTTP Host에 쓸 이름 (중계 호스트는 늘 자체 서명 → 지문으로 확인하므로 이름은 상관없음)
pub fn tls_host(url: &str) -> String {
    if is_relay(url) {
        return "deullak".into();
    }
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let hostport = rest.split('/').next().unwrap_or(rest);
    hostport.rsplit_once(':').filter(|(h, _)| !h.is_empty() && (!h.contains(':') || h.ends_with(']'))).map(|(h, _)| h).unwrap_or(hostport).trim_matches(['[', ']']).to_string()
}

/// "주소:포트" (HTTP Host 머리)
pub fn host_header(url: &str) -> String {
    if is_relay(url) {
        return "deullak".into();
    }
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    rest.split('/').next().unwrap_or(rest).to_string()
}

/// 지금 호스트와 이어진 길: 0 주소로 직접, 1 중계 서버, 2 기기끼리 직접(UDP 구멍 뚫기 + QUIC)
static PATH: AtomicU8 = AtomicU8::new(0);
/// 이 프로세스가 직접 연결(구멍 뚫기)을 시도해도 되는지 — 원격 화면 창만 (메인 창의 확인·로그인은 중계로 충분)
static P2P_ALLOWED: AtomicBool = AtomicBool::new(false);

pub fn allow_p2p(on: bool) {
    P2P_ALLOWED.store(on, Ordering::Relaxed);
}

/// 지금 접속한 중계 호스트 ID (직접 연결 상태 표시용)
static P2P_ID: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// 직접 연결(P2P)의 상태 한 줄 (통계 로그용)
pub fn p2p_debug() -> Option<String> {
    let id = P2P_ID.lock().unwrap().clone();
    if id.is_empty() || PATH.load(Ordering::Relaxed) != 2 {
        return None;
    }
    relay::p2p::dialer().debug(&id)
}

/// 주소로 접속했을 때 실제로 이어진 호스트 IP (통계의 경로 표시용)
static ADDR_IP: std::sync::Mutex<Option<IpAddr>> = std::sync::Mutex::new(None);

/// 그 주소가 어디인지: 같은 네트워크(사설 IP) / Tailscale(100.64.0.0/10) / 인터넷
fn where_is(ip: IpAddr) -> &'static str {
    if ip.is_loopback() {
        tr("이 PC", "this PC")
    } else if relay::p2p::is_local(ip) {
        tr("같은 네트워크", "same network")
    } else if relay::p2p::is_tailscale(ip) {
        "Tailscale"
    } else {
        tr("인터넷", "internet")
    }
}

/// 지금 이어진 길 (연결 기록용, 언어와 상관없는 글): "addr" 주소로 직접 / "relay" 중계 / "p2p" 기기끼리 직접
pub fn path_code() -> &'static str {
    match PATH.load(Ordering::Relaxed) {
        1 => "relay",
        2 => "p2p",
        _ => "addr",
    }
}

/// 통계에 보여 줄 길: 무엇으로 접속했는지(주소 / 들락 ID의 직접 연결 / 중계) + 실제로 지나는 곳
pub fn path_label() -> String {
    match PATH.load(Ordering::Relaxed) {
        1 => tr("경로 중계", "via relay").into(),
        2 => {
            let id = P2P_ID.lock().unwrap().clone();
            let base = tr("경로 직접(P2P)", "direct (P2P)");
            match relay::p2p::dialer().remote(&id) {
                Some(a) => format!("{base} · {}", where_is(a.ip())),
                None => base.into(),
            }
        }
        _ => match *ADDR_IP.lock().unwrap() {
            Some(ip) => format!("{} · {}", tr("경로 주소", "address"), where_is(ip)),
            None => String::new(),
        },
    }
}

/// 소켓이 실제로 이어진 길
enum Through {
    Address(IpAddr),
    Relay,
    P2p,
}

/// 호스트와 이어진 TCP 소켓 (막히는 함수): 주소로 직접, 기기끼리 직접(P2P), 또는 중계 서버를 거쳐서.
/// 소켓의 시간 제한은 부르는 쪽에서 정한다. 응답 확인과 파일 복사도 쓰므로 지금 보고 있는 연결의 길 표시는 바꾸지 않는다.
pub fn dial(url: &str, timeout: Duration) -> Result<std::net::TcpStream, String> {
    dial_with(url, timeout, false).map(|(s, _)| s)
}

/// 원격 화면이 쓸 소켓: 이어진 길을 적어 둔다 (통계, 연결 기록, 소리 연결이 따라간다)
fn dial_main(url: &str, timeout: Duration) -> Result<std::net::TcpStream, String> {
    let (s, through) = dial_with(url, timeout, false)?;
    let path = match through {
        Through::Address(ip) => {
            *ADDR_IP.lock().unwrap() = Some(ip);
            0
        }
        Through::Relay => 1,
        Through::P2p => {
            *P2P_ID.lock().unwrap() = relay_id(url).to_string();
            2
        }
    };
    if PATH.swap(path, Ordering::Relaxed) != path && path == 2 {
        log!("직접 연결(P2P)로 접속");
    }
    Ok(s)
}

/// extra: 이미 접속한 호스트에 연결을 하나 더 (소리 전용) — 지금 쓰는 길을 따른다:
/// 직접 연결(P2P) 중이면 그 위에 스트림 하나 더, 아니면 중계로. 구멍 뚫기를 새로 하지 않는다.
fn dial_with(url: &str, timeout: Duration, extra: bool) -> Result<(std::net::TcpStream, Through), String> {
    if let Some(id) = url.strip_prefix("relay://") {
        let id = id.trim_end_matches('/');
        let prefs = crate::store::load().viewer;
        let s = prefs.relay;
        if s.trim().is_empty() {
            return Err(tr(
                "중계 서버가 설정되어 있지 않습니다 (메인 창 → 설정 → 인터넷 너머 연결)",
                "No relay server is set (main window → Settings → Connect over the internet)",
            )
            .into());
        }
        let cfg = relay::RelayCfg::parse(&s).map_err(|e| e.text(crate::lang::ko()))?;
        if extra {
            // 살아 있는 직접 연결에 스트림만 하나 더 — 소리 쪽이 구멍 뚫기를 새로 하지는 않는다 (없으면 중계)
            if PATH.load(Ordering::Relaxed) == 2 {
                let r = relay::p2p::dialer().dial_existing(&cfg, id);
                if let Some(n) = relay::p2p::dialer().take_note() {
                    log!("{n}");
                }
                if let Some(r) = r {
                    return r.map(|s| (s, Through::P2p));
                }
            }
        }
        // 기기끼리 직접 먼저 (구멍이 안 뚫리면 3초쯤 뒤 중계로 — 한 번 실패한 호스트는 1분 동안 바로 중계)
        if !extra && P2P_ALLOWED.load(Ordering::Relaxed) {
            let r = relay::p2p::dialer().dial(&cfg, id);
            if let Some(n) = relay::p2p::dialer().take_note() {
                log!("{n}");
            }
            match r {
                Ok(s) => return Ok((s, Through::P2p)),
                Err(e) => log!("직접 연결 안 됨 → 중계로: {e}"),
            }
        }
        return relay::client::dial_blocking(&cfg, id).map(|s| (s, Through::Relay)).map_err(|e| e.text(crate::lang::ko()));
    }
    use std::net::ToSocketAddrs;
    let (_, addr) = direct_hostport(url);
    let mut last = tr("주소를 찾지 못함", "address not found").to_string();
    for sa in addr.to_socket_addrs().map_err(|e| e.to_string())? {
        match std::net::TcpStream::connect_timeout(&sa, timeout) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok((s, Through::Address(sa.ip())));
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

fn relay_id(url: &str) -> &str {
    url.trim_start_matches("relay://").trim_end_matches('/')
}

/// 원격 화면과 상관없이 소켓 하나 (막히는 함수, 메인 창의 지연 측정): 주소로 직접 또는 중계로.
/// 설정 파일을 읽지 않고, 지금 이어진 길 표시(PATH)도 바꾸지 않는다
fn dial_quiet(url: &str, relay_str: &str, cancel: &AtomicBool) -> Option<std::net::TcpStream> {
    use std::net::ToSocketAddrs;
    if is_relay(url) {
        let cfg = relay::RelayCfg::parse(relay_str).ok()?;
        return relay::client::dial_blocking_timeout(&cfg, relay_id(url), Duration::from_secs(4), Duration::from_secs(8)).ok();
    }
    direct_hostport(url)
        .1
        .to_socket_addrs()
        .ok()?
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .find_map(|sa| std::net::TcpStream::connect_timeout(&sa, Duration::from_millis(1500)).ok())
}

/// dial_quiet과 같은 일을 비동기로: 도중에 그만두면(이 작업을 버리면) 소켓도 바로 닫힌다
pub(crate) async fn dial_async(url: &str, relay_str: &str) -> Option<tokio::net::TcpStream> {
    let cfg = if is_relay(url) { Some(relay::RelayCfg::parse(relay_str).ok()?) } else { None };
    let (addr, each) = match &cfg {
        Some(c) => (c.addr.clone(), Duration::from_secs(4)),
        None => (direct_hostport(url).1, Duration::from_millis(1500)),
    };
    for sa in tokio::net::lookup_host(addr).await.ok()? {
        let Ok(Ok(mut s)) = tokio::time::timeout(each, tokio::net::TcpStream::connect(sa)).await else { continue };
        let _ = s.set_nodelay(true);
        if let Some(c) = &cfg {
            let hello = relay::client::handshake(&mut s, &c.key, "connect", relay_id(url), "");
            tokio::time::timeout(Duration::from_secs(8), hello).await.ok()?.ok()?;
        }
        return Some(s);
    }
    None
}

fn direct_hostport(url: &str) -> (&str, String) {
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let hostport = rest.split('/').next().unwrap_or(rest);
    let has_port = match hostport.strip_prefix('[') {
        Some(r) => r.contains("]:"),
        None => hostport.matches(':').count() == 1,
    };
    let addr = if has_port { hostport.to_string() } else { format!("{hostport}:{}", if scheme == "https" { 443 } else { 80 }) };
    (scheme, addr)
}

pub fn now_ms() -> f64 {
    crate::now_ms()
}

async fn main_loop(url: String, tls: Tls, mut creds: Value, cb: Callbacks, mut rx: mpsc::UnboundedReceiver<Cmd>,
                   shared: Arc<Shared>) {
    let mut halted = false;
    loop {
        // 응답이 끊겨서 끝났으면 바로 다시 (망이 바뀐 것일 수 있음 — 새 길은 대개 바로 됨)
        let mut quick = false;
        if !halted {
            let end = session(&url, &tls, &mut creds, &cb, &mut rx, &shared).await;
            // 이 기기의 망이 바뀌어서 직접 연결이 닫혔으면(relay::p2p rx_watch) 기다리지 않고 새 길로 바로
            let net_changed = relay::p2p::dialer().take_net_changed();
            match end {
                Ok(SessionEnd::Stop) => return,
                Ok(SessionEnd::Halt) => halted = true,
                Ok(SessionEnd::Closed) | Err(_) if net_changed => {
                    quick = true;
                    (cb.on_event)(Event::State(tr("연결이 끊겼습니다 — 다시 연결 중", "Disconnected — reconnecting").into()));
                }
                Ok(SessionEnd::Closed) => (cb.on_event)(Event::State(tr("연결이 끊겼습니다 — 다시 연결 중", "Disconnected — reconnecting").into())),
                Ok(SessionEnd::Stale) => {
                    quick = true;
                    (cb.on_event)(Event::State(tr("호스트의 응답이 끊겼습니다 — 다시 연결 중", "The host stopped responding — reconnecting").into()));
                }
                Err(e) => {
                    log!("연결 실패: {e}");
                    crate::config::note_failed(&url);
                    (cb.on_event)(Event::State(format!("{}\n{e}", tr("호스트에 연결할 수 없습니다 — 다시 시도 중", "Can't reach the host — retrying"))));
                }
            }
        }
        // 끊김: 2초 뒤 다시 (인증 실패/다른 기기 접속이면 새 비밀번호가 올 때까지)
        let wait = async {
            if halted {
                std::future::pending::<()>().await
            } else {
                tokio::time::sleep(Duration::from_millis(if quick { 300 } else { 2000 })).await
            }
        };
        tokio::select! {
            _ = wait => {}
            cmd = rx.recv() => match cmd {
                None | Some(Cmd::Stop) => return,
                Some(Cmd::Login(c)) => { creds = c; halted = false; }
                Some(Cmd::Send(_)) => {}
            }
        }
    }
}

enum SessionEnd {
    Stop,
    Halt,
    Closed,
    /// 호스트에서 한동안 아무것도 안 옴 (길이 죽음)
    Stale,
}

/// 호스트에서 이만큼 아무것도 안 오면 끊긴 것으로 본다 (핑은 1초마다 — 휴대폰 망의 멎음은 길어야 1초 안쪽이었다)
const SILENCE: Duration = Duration::from_secs(5);

pub(crate) type Ws = tokio_tungstenite::WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(url: &str, tls: &Tls) -> Result<Ws, String> {
    connect_to(url, tls, "/ws", false).await
}

/// path: "/ws" 또는 "/ach", extra: 이미 접속한 호스트에 하나 더 (dial_with 참고)
async fn connect_to(url: &str, tls: &Tls, path: &str, extra: bool) -> Result<Ws, String> {
    // 소켓은 직접 만든다 (중계 서버를 거치는 호스트도 같은 길로)
    let host = url.to_string();
    let fut = async move {
        let limit = Duration::from_secs(8);
        let dial = move || if extra { dial_with(&host, limit, true).map(|(s, _)| s) } else { dial_main(&host, limit) };
        let tcp = tokio::task::spawn_blocking(dial).await.map_err(|e| e.to_string())??;
        tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
        let tcp = tokio::net::TcpStream::from_std(tcp).map_err(|e| e.to_string())?;
        upgrade(url, tls, path, tcp).await.map_err(|e| e.text())
    };
    // (중계 서버는 호스트가 응답하기를 최대 10초 기다린다)
    let limit = Duration::from_secs(if is_relay(url) { 20 } else { 8 });
    tokio::time::timeout(limit, fut).await.map_err(|_| tr("시간 초과", "timed out").to_string())?
}

pub(crate) enum UpgradeError {
    /// 호스트가 이 주소(path)를 받지 않음: HTTP 상태
    Http(u16, String),
    /// 인증서가 저장된 것과 다름
    Cert,
    Other(String),
}

impl UpgradeError {
    fn other(e: impl ToString) -> UpgradeError {
        UpgradeError::Other(e.to_string())
    }

    fn text(self) -> String {
        match self {
            UpgradeError::Http(_, e) | UpgradeError::Other(e) => e,
            UpgradeError::Cert => tr("호스트 인증서가 저장된 것과 다릅니다", "the host certificate differs from the saved one").into(),
        }
    }
}

/// 이어진 소켓 위에서 TLS와 WebSocket을 연다. 지문이 정해져 있으면 TLS만 먼저 맺어 보고, 다른 인증서면 요청도 보내지 않고 끊는다
pub(crate) async fn upgrade(url: &str, tls: &Tls, path: &str, tcp: tokio::net::TcpStream) -> Result<Ws, UpgradeError> {
    use tokio_tungstenite::tungstenite::Error;
    let to = ws_url(url, path);
    let r = match tls {
        Tls::Pin(fp) => {
            // 인증서 검증을 끈 대신 지문이 맞는지 직접 확인
            let s = if to.starts_with("wss:") { Some(tls_any(url, tcp).await.map_err(|e| UpgradeError::other(Error::Tls(e.into())))?) } else { None };
            let Some(s) = s.filter(|s| cert_fp(s.get_ref()) == Some(*fp)) else { return Err(UpgradeError::Cert) };
            tokio_tungstenite::client_async(to, MaybeTlsStream::NativeTls(s)).await
        }
        Tls::Plain => tokio_tungstenite::client_async_tls_with_config(to, tcp, None, None).await,
        Tls::Verify => {
            let c = native_tls::TlsConnector::new().map_err(UpgradeError::other)?;
            tokio_tungstenite::client_async_tls_with_config(to, tcp, None, Some(Connector::NativeTls(c))).await
        }
    };
    r.map(|(ws, _)| ws).map_err(|e| match &e {
        Error::Http(r) => UpgradeError::Http(r.status().as_u16(), e.to_string()),
        _ => UpgradeError::other(e),
    })
}

/// 어떤 인증서든 받아 TLS만 맺는다 (그 위로는 아직 아무것도 보내지 않음)
async fn tls_any(url: &str, tcp: tokio::net::TcpStream) -> native_tls::Result<tokio_native_tls::TlsStream<tokio::net::TcpStream>> {
    let c = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).danger_accept_invalid_hostnames(true).build()?;
    tokio_native_tls::TlsConnector::from(c).connect(&tls_host(url), tcp).await
}

/// 상대 인증서의 지문 (SHA-256)
fn cert_fp<S: std::io::Read + std::io::Write>(s: &native_tls::TlsStream<S>) -> Option<[u8; 32]> {
    let der = s.peer_certificate().ok()??.to_der().ok()?;
    Some(Sha256::digest(&der).into())
}

/// 이 주소로 지금 답하는 호스트의 인증서 지문. TLS만 맺어 보고 끊는다
pub(crate) async fn who_answers(url: &str, relay_str: &str) -> Option<[u8; 32]> {
    let s = tls_any(url, dial_async(url, relay_str).await?).await.ok()?;
    cert_fp(s.get_ref())
}

/// 세션이 끝나면 소리 전용 연결 작업도 끝낸다
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 소리 패킷을 넘긴다. 두 길(같은 연결·소리 전용 연결)로 온 것 중 이미 넘긴 것보다 늦은 순번은 버린다
/// (전용 연결이 붙는 순간에는 같은 연결로 먼저 보낸 것이 영상 뒤에서 늦게 올 수 있다)
fn deliver_audio(cb: &Callbacks, last: &mut Option<u32>, stale: &mut u32, data: &[u8]) {
    if data.len() < 14 {
        return;
    }
    let seq = u32::from_le_bytes([data[2], data[3], data[4], data[5]]);
    if let Some(l) = *last {
        if (seq.wrapping_sub(l) as i32) <= 0 {
            *stale += 1;
            if *stale == 1 {
                log!("소리: 늦게 온 패킷을 버림 (순번 {seq}, 이미 {l}까지 받음)");
            }
            return;
        }
    }
    *last = Some(seq);
    let cap = f64::from_le_bytes(data[6..14].try_into().unwrap());
    (cb.on_audio)(data[0], data[1], cap, &data[14..]);
}

/// 소리 전용 연결을 열고 받은 소리 패킷을 tx로 넘긴다. 끊기면 다시 연다 (못 열면 세 번까지).
/// 그동안 호스트는 영상과 같은 연결로 소리를 보낸다.
async fn audio_side(url: String, tls: Tls, key: String, tx: mpsc::UnboundedSender<Vec<u8>>, shared: Arc<Shared>) {
    let mut fails = 0;
    loop {
        shared.ach.store(1, Ordering::Relaxed);
        let r = audio_side_once(&url, &tls, &key, &tx, &shared).await;
        shared.ach.store(0, Ordering::Relaxed);
        match r {
            Ok(true) => return,
            Ok(false) => {
                log!("소리 전용 연결 끊김 → 다시 여는 중 (그동안 영상과 같은 연결로 받음)");
                fails = 0;
            }
            Err(e) => {
                fails += 1;
                log!("소리 전용 연결을 열지 못함 ({fails}번째): {e}");
                if fails >= 3 {
                    log!("소리 전용 연결 포기 — 소리는 영상과 같은 연결로 받음");
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        if tx.is_closed() {
            return;
        }
    }
}

/// Ok(true) 다시 열 필요 없음 (호스트가 거절·세션 끝), Ok(false) 열렸다가 끊김
async fn audio_side_once(url: &str, tls: &Tls, key: &str, tx: &mpsc::UnboundedSender<Vec<u8>>, shared: &Shared)
    -> Result<bool, String> {
    let t0 = std::time::Instant::now();
    let mut ws = connect_to(url, tls, "/ach", true).await?;
    ws.send(Message::text(json!({"t": "ach", "key": key}).to_string())).await.map_err(|e| e.to_string())?;
    let answer = tokio::time::timeout(Duration::from_secs(10), ws.next()).await.map_err(|_| tr("시간 초과", "timed out").to_string())?;
    match answer {
        Some(Ok(Message::Text(t))) if t.as_str().contains(r#""ach_ok""#) => {}
        Some(Ok(Message::Text(_))) => return Ok(true), // ach_fail: 그 세션이 이미 끝남
        Some(Err(e)) => return Err(e.to_string()),
        _ => return Err(tr("호스트가 연결을 끊었습니다", "The host closed the connection").into()),
    }
    shared.ach.store(2, Ordering::Relaxed);
    log!("소리 전용 연결 열림 ({:.0}ms)", t0.elapsed().as_secs_f64() * 1000.0);
    while let Some(msg) = ws.next().await {
        match msg.map_err(|e| e.to_string())? {
            Message::Binary(data) => {
                if tx.send(data.to_vec()).is_err() {
                    let _ = ws.close(None).await;
                    return Ok(true);
                }
            }
            Message::Close(_) => return Ok(false),
            _ => {}
        }
    }
    Ok(false)
}

async fn session(url: &str, tls: &Tls, creds: &mut Value, cb: &Callbacks, rx: &mut mpsc::UnboundedReceiver<Cmd>,
                 shared: &Arc<Shared>) -> Result<SessionEnd, String> {
    let ws = connect(url, tls).await?;
    let (mut w, mut r) = ws.split();
    // 소리 전용 연결로 온 패킷 (작업은 이 세션이 끝나면 멈춘다)
    let (side_tx, mut side_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let mut _side: Option<AbortOnDrop> = None;
    let mut last_audio: Option<u32> = None;
    let mut stale = 0u32;
    shared.ach.store(0, Ordering::Relaxed);
    let mut auth = json!({"t": "auth", "lang": crate::lang::current().code(), "ach": true});
    if let (Some(a), Some(c)) = (auth.as_object_mut(), creds.as_object()) {
        for (k, v) in c {
            a.insert(k.clone(), v.clone());
        }
    }
    w.send(Message::text(auth.to_string())).await.map_err(|e| e.to_string())?;
    let mut ping = tokio::time::interval(Duration::from_secs(1));
    let mut samples: Vec<(f64, f64)> = Vec::new();
    // 받은 시각의 기준 (ack의 "r"), 마지막으로 호스트에서 뭔가 받은 때
    let t0 = std::time::Instant::now();
    let mut last_rx = std::time::Instant::now();
    loop {
        tokio::select! {
            msg = r.next() => {
                let Some(msg) = msg else { return Ok(SessionEnd::Closed) };
                let msg = msg.map_err(|e| e.to_string())?;
                last_rx = std::time::Instant::now();
                match msg {
                    Message::Binary(data) => {
                        if data.is_empty() { continue; }
                        match data[0] {
                            1 | 5 | 6 => {
                                let Some(hdr) = parse_video_header(&data) else { continue };
                                let at = (last_rx.duration_since(t0).as_secs_f64() * 1e5).round() / 100.0;
                                let _ = w.send(Message::text(json!({"t": "ack", "s": hdr.seq, "r": at}).to_string())).await;
                                (cb.on_video)(hdr, data[hdr.header_len..].to_vec());
                            }
                            3 | 4 => deliver_audio(cb, &mut last_audio, &mut stale, &data),
                            _ => {}
                        }
                    }
                    Message::Text(t) => {
                        let Ok(m) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                        match m["t"].as_str().unwrap_or("") {
                            "pong" => {
                                let now = now_ms();
                                let c = m["c"].as_f64().unwrap_or(now);
                                let rtt = now - c;
                                samples.push((rtt, m["h"].as_f64().unwrap_or(0.0) - (c + rtt / 2.0)));
                                if samples.len() > 10 { samples.remove(0); }
                                let best = samples.iter().cloned().fold((f64::MAX, 0.0), |a, b| if b.0 < a.0 { b } else { a });
                                shared.offset.store(best.1.to_bits(), Ordering::Relaxed);
                                shared.has_offset.store(true, Ordering::Relaxed);
                                shared.rtt.store(rtt.to_bits(), Ordering::Relaxed);
                                continue;
                            }
                            "auth_ok" => {
                                if let Some(tok) = m["token"].as_str() { *creds = json!({"token": tok}); }
                                // 호스트가 소리 전용 연결 열쇠를 주면 연다 (예전 호스트는 안 줌 → 같은 연결로)
                                if let Some(key) = m["ach"].as_str().filter(|k| !k.is_empty()) {
                                    let t = tokio::spawn(audio_side(url.to_string(), tls.clone(), key.to_string(), side_tx.clone(), shared.clone()));
                                    _side = Some(AbortOnDrop(t));
                                }
                                (cb.on_event)(Event::Json(m));
                            }
                            "auth_fail" | "kicked" => {
                                (cb.on_event)(Event::Json(m));
                                return Ok(SessionEnd::Halt);
                            }
                            _ => (cb.on_event)(Event::Json(m)),
                        }
                    }
                    Message::Close(_) => return Ok(SessionEnd::Closed),
                    _ => {}
                }
            }
            Some(data) = side_rx.recv() => deliver_audio(cb, &mut last_audio, &mut stale, &data),
            cmd = rx.recv() => match cmd {
                None | Some(Cmd::Stop) => { let _ = w.close().await; return Ok(SessionEnd::Stop); }
                Some(Cmd::Send(s)) => { w.send(Message::text(s)).await.map_err(|e| e.to_string())?; }
                Some(Cmd::Login(c)) => { *creds = c; let _ = w.close().await; return Ok(SessionEnd::Closed); }
            },
            _ = ping.tick() => {
                if last_rx.elapsed() > SILENCE {
                    log!("호스트에서 {:.1}초 동안 아무것도 안 옴 → 끊긴 것으로 보고 다시 연결", last_rx.elapsed().as_secs_f64());
                    return Ok(SessionEnd::Stale);
                }
                w.send(Message::text(json!({"t": "ping", "c": now_ms()}).to_string())).await.map_err(|e| e.to_string())?;
            }
        }
    }
}

/// 메인 창에서: 비밀번호로 로그인해서 토큰만 받아 오고 바로 끊는다 (막히는 함수).
/// 호스트는 한 번에 뷰어 하나라서, 이 로그인도 이미 접속해 있던 다른 기기를 내보낸다 (곧 이 기기가 접속할 것이므로 괜찮음).
pub fn login_token(url: &str, tls: Tls, pw: &str) -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async {
        let mut ws = connect(url, &tls).await?;
        let auth = json!({"t": "auth", "pw": pw, "lang": crate::lang::current().code()});
        ws.send(Message::text(auth.to_string())).await.map_err(|e| e.to_string())?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let msg = tokio::time::timeout_at(deadline, ws.next())
                .await
                .map_err(|_| tr("호스트가 답하지 않습니다 (시간 초과)", "The host didn't answer (timed out)").to_string())?;
            let Some(msg) = msg else { return Err(tr("연결이 끊겼습니다", "Disconnected").into()) };
            match msg.map_err(|e| e.to_string())? {
                Message::Text(t) => {
                    let Ok(m) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                    match m["t"].as_str().unwrap_or("") {
                        "auth_ok" => {
                            let tok = m["token"].as_str().unwrap_or("").to_string();
                            let _ = ws.close(None).await;
                            return if tok.is_empty() { Err(tr("호스트가 토큰을 주지 않았습니다", "The host didn't send a token").into()) } else { Ok(tok) };
                        }
                        "auth_fail" => {
                            return Err(if m["reason"].as_str() == Some("locked") {
                                tr(
                                    "로그인 실패가 많아 잠시 잠겼습니다. 10분 뒤 다시 시도하세요.",
                                    "Too many failed sign-ins, so it's locked for a while. Try again in 10 minutes.",
                                )
                                .into()
                            } else {
                                tr("비밀번호가 틀렸습니다.", "Wrong password.").into()
                            });
                        }
                        _ => {}
                    }
                }
                Message::Close(_) => return Err(tr("호스트가 연결을 끊었습니다", "The host closed the connection").into()),
                _ => {}
            }
        }
    })
}

/// 접속 전에 인증서를 확인한다 (막히는 함수, 메인 스레드에서). 정식 인증서면 Verify,
/// 자체 서명이면 지문과 함께 돌려준다 (저장된 지문과 비교·확인은 호출하는 쪽에서).
pub fn probe_tls(url: &str) -> Result<Result<Tls, [u8; 32]>, String> {
    let relay = is_relay(url);
    let (scheme, _) = url.split_once("://").unwrap_or(("https", url));
    if scheme != "https" && !relay {
        return Ok(Ok(Tls::Plain));
    }
    let host = tls_host(url);
    let tcp = || -> Result<std::net::TcpStream, String> {
        let s = dial(url, Duration::from_secs(5))?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        Ok(s)
    };
    // 중계 호스트는 늘 자체 서명이라 정식 인증서 확인은 건너뛴다
    if !relay {
        let strict = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
        if strict.connect(&host, tcp()?).is_ok() {
            return Ok(Ok(Tls::Verify));
        }
    }
    let lax = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()
        .map_err(|e| e.to_string())?;
    let s = lax.connect(&host, tcp()?).map_err(|e| e.to_string())?;
    let der = s.peer_certificate().map_err(|e| e.to_string())?.ok_or(tr("인증서 없음", "no certificate"))?.to_der().map_err(|e| e.to_string())?;
    let mut fp = [0u8; 32];
    fp.copy_from_slice(&Sha256::digest(&der));
    Ok(Err(fp))
}

/// 연결 방식 하나의 실제 왕복 지연 측정 결과
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RttProbe {
    /// 호스트까지 길을 하나 열어 두고 인증 전 경로(GET /static/_probe)로 여러 번 잰 결과
    Ok {
        median_ms: u32,
        jitter_ms: u32,
        min_ms: u32,
        max_ms: u32,
        fp: Option<[u8; 32]>,
    },
    /// 호스트는 켜져 있으나 직접 연결(P2P) 구멍 뚫기 안 됨 (중계로 연결됨)
    NoDirect,
    /// 응답 없음 (호스트 꺼짐 · 주소 불통 · 중계 서버/키 오류)
    NoAnswer,
}

/// 연결 방식 하나의 실제 왕복 지연(왕복 시간)을 안정적으로 잰다 (막히는 함수 — 스레드에서):
/// 길을 하나 열어 두고 GET /static/_probe를 40ms 간격으로 25번 보내 앞 5번을 버린 뒤
/// 중앙값과 오차 범위(10~90 백분위 폭의 절반, 최소 1)를 구한다.
/// 비밀번호·토큰·세션·로그인 잠금을 건드리지 않는다.
pub fn measure_rtt(url: &str, relay_only: bool, relay_str: &str, cancel: &AtomicBool) -> RttProbe {
    measure_rtt_with(url, relay_only, relay_str, cancel, 25, 5, Duration::from_millis(40))
}

pub fn measure_rtt_with(
    url: &str,
    relay_only: bool,
    relay_str: &str,
    cancel: &AtomicBool,
    total: usize,
    warmup: usize,
    gap: Duration,
) -> RttProbe {
    if cancel.load(Ordering::Relaxed) {
        return RttProbe::NoAnswer;
    }
    let mut _guard: Option<relay::p2p::ProbeGuard> = None;
    let tcp = if is_relay(url) && !relay_only {
        let Ok(cfg) = relay::RelayCfg::parse(relay_str) else {
            return RttProbe::NoAnswer;
        };
        match relay::p2p::dial_probe(&cfg, relay_id(url), cancel) {
            Ok((s, g)) => {
                _guard = Some(g);
                s
            }
            Err(relay::p2p::ProbeErr::NoDirect(_)) => return RttProbe::NoDirect,
            Err(relay::p2p::ProbeErr::Offline(_)) => return RttProbe::NoAnswer,
        }
    } else {
        let Some(s) = dial_quiet(url, relay_str, cancel) else {
            return RttProbe::NoAnswer;
        };
        s
    };

    if cancel.load(Ordering::Relaxed) {
        return RttProbe::NoAnswer;
    }
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(4)));

    let host_hdr: String = host_header(url).chars().filter(|c| *c != '\r' && *c != '\n').collect();
    let use_tls = is_relay(url) || url.starts_with("https://");
    let (fp, stats) = if use_tls {
        let Ok(lax) = native_tls::TlsConnector::builder()
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()
        else {
            return RttProbe::NoAnswer;
        };
        let Ok(mut tls) = lax.connect(&tls_host(url), tcp) else {
            return RttProbe::NoAnswer;
        };
        let fp = tls
            .peer_certificate()
            .ok()
            .flatten()
            .and_then(|c| c.to_der().ok())
            .map(|der| {
                let mut out = [0u8; 32];
                out.copy_from_slice(&Sha256::digest(&der));
                out
            });
        (fp, http_keepalive_rtts(&mut tls, &host_hdr, cancel, total, warmup, gap))
    } else {
        let mut tcp = tcp;
        (None, http_keepalive_rtts(&mut tcp, &host_hdr, cancel, total, warmup, gap))
    };

    let Some((median_ms, jitter_ms, min_ms, max_ms)) = stats else {
        return RttProbe::NoAnswer;
    };
    RttProbe::Ok { median_ms, jitter_ms, min_ms, max_ms, fp }
}

fn http_keepalive_rtts<S: std::io::Read + std::io::Write>(
    stream: &mut S,
    host_hdr: &str,
    cancel: &AtomicBool,
    total: usize,
    warmup: usize,
    gap: Duration,
) -> Option<(u32, u32, u32, u32)> {
    use std::io::{BufReader, Write};
    let req = format!("GET /static/_probe HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: keep-alive\r\n\r\n");
    let mut br = BufReader::new(stream);
    let mut kept = Vec::with_capacity(total.saturating_sub(warmup));
    let t_loop = std::time::Instant::now();
    for i in 0..total.max(1) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let t0 = std::time::Instant::now();
        if br.get_mut().write_all(req.as_bytes()).is_err() || br.get_mut().flush().is_err() {
            break;
        }
        let Ok(close) = read_http_reply(&mut br) else {
            break;
        };
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            kept.push(ms);
        }
        if close || (kept.len() >= 8 && t_loop.elapsed() >= Duration::from_millis(3500)) {
            break;
        }
        if i + 1 < total && !sleep_cancellable(gap, cancel) {
            return None;
        }
    }
    summarize_rtts(&mut kept)
}

fn sleep_cancellable(d: Duration, cancel: &AtomicBool) -> bool {
    let end = std::time::Instant::now() + d;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(20)));
    }
}

fn read_line_limited<R: std::io::BufRead>(br: &mut R, limit: usize) -> Result<String, ()> {
    use std::io::{BufRead, Read};
    let mut s = String::new();
    let mut taken = br.take((limit + 1) as u64);
    let n = taken.read_line(&mut s).map_err(|_| ())?;
    if n == 0 || s.len() > limit {
        return Err(());
    }
    Ok(s)
}

fn discard_exact<R: std::io::Read>(br: &mut R, mut rem: usize) -> Result<(), ()> {
    let mut buf = [0u8; 4096];
    while rem > 0 {
        let want = rem.min(buf.len());
        br.read_exact(&mut buf[..want]).map_err(|_| ())?;
        rem -= want;
    }
    Ok(())
}

/// HTTP 응답 한 건을 본문 끝까지 읽는다. 서버가 Connection: close를 보냈으면 Ok(true)
fn read_http_reply<R: std::io::BufRead>(br: &mut R) -> Result<bool, ()> {
    let status = read_line_limited(br, 8192)?;
    if !status.starts_with("HTTP/") {
        return Err(());
    }
    let mut len: usize = 0;
    let mut chunked = false;
    let mut close = false;
    for _ in 0..64 {
        let line = read_line_limited(br, 8192)?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" {
                len = v.parse::<usize>().map_err(|_| ())?;
                if len > (1 << 20) {
                    return Err(());
                }
            } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            } else if k == "connection" && v.to_ascii_lowercase().contains("close") {
                close = true;
            }
        }
    }
    if chunked {
        loop {
            let sz_line = read_line_limited(br, 1024)?;
            let hex = sz_line.split(';').next().unwrap_or("").trim();
            let sz = usize::from_str_radix(hex, 16).map_err(|_| ())?;
            if sz > (1 << 20) {
                return Err(());
            }
            if sz == 0 {
                for _ in 0..16 {
                    let tr_line = read_line_limited(br, 1024)?;
                    if tr_line.trim_end_matches(['\r', '\n']).is_empty() {
                        break;
                    }
                }
                break;
            }
            discard_exact(br, sz)?;
            let mut crlf = [0u8; 2];
            br.read_exact(&mut crlf).map_err(|_| ())?;
        }
    } else if len > 0 {
        discard_exact(br, len)?;
    }
    Ok(close)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let pos = p * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
    }
}

fn summarize_rtts(samples: &mut [f64]) -> Option<(u32, u32, u32, u32)> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    let n = samples.len();
    let median_ms = percentile(samples, 0.50).round().max(1.0) as u32;
    let min_ms = samples[0].round().max(1.0) as u32;
    let max_ms = samples[n - 1].round().max(1.0) as u32;
    // 오차 범위(±): 남은 표본의 10~90 백분위 폭의 절반 (반올림, 최소 1)
    let p10 = percentile(samples, 0.10);
    let p90 = percentile(samples, 0.90);
    let jitter_ms = ((p90 - p10) / 2.0).round().max(1.0) as u32;
    Some((median_ms, jitter_ms, min_ms, max_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    /// 들락 ID로 직접(P2P) 보는 중에 저장된 주소가 응답하는지 확인해도, 소리와 통계가 따라가는 길은 그대로여야 한다
    #[test]
    fn checking_an_address_leaves_the_live_path_alone() {
        let live: IpAddr = "203.0.113.9".parse().unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        std::thread::spawn(move || l.incoming().for_each(drop)); // 받자마자 끊는다
        PATH.store(2, Ordering::Relaxed);
        *ADDR_IP.lock().unwrap() = Some(live);
        assert!(crate::ways::answers(&format!("http://{at}"), "", ""));
        assert!(!crate::ways::answers(&format!("https://{at}"), "", ""));
        assert_eq!((PATH.load(Ordering::Relaxed), *ADDR_IP.lock().unwrap()), (2, Some(live)));
        // 원격 화면의 연결은 적는다
        dial_main(&format!("http://{at}"), Duration::from_secs(5)).unwrap();
        assert_eq!((path_code(), *ADDR_IP.lock().unwrap()), ("addr", Some(at.ip())));
    }

    #[test]
    fn parse_video_header_14b_16b_and_truncated() {
        let mk_hdr = |kind: u8, flags: u8, seq: u32, cap: f64, extra: &[u8]| {
            let mut b = Vec::with_capacity(14 + extra.len());
            b.push(kind);
            b.push(flags);
            b.extend_from_slice(&seq.to_le_bytes());
            b.extend_from_slice(&cap.to_le_bytes());
            b.extend_from_slice(extra);
            b
        };

        // 짧거나 비어 있는 패킷은 거절
        assert_eq!(parse_video_header(&[]), None);
        assert_eq!(parse_video_header(&vec![0u8; 13]), None);

        // 14바이트 일반 머리 (0x00, 0x01 키 프레임)
        let p14 = mk_hdr(1, 0x00, 42, 1234.5, &[0xAA, 0xBB]);
        let h14 = parse_video_header(&p14).unwrap();
        assert_eq!((h14.kind, h14.flags, h14.seq, h14.cap, h14.monitor, h14.mon_seq_lo, h14.header_len), (1, 0x00, 42, 1234.5, None, None, 14));
        assert!(!h14.keyframe());
        assert_eq!(&p14[h14.header_len..], &[0xAA, 0xBB]);

        let p14k = mk_hdr(5, 0x01, 99, 55.25, &[]);
        let h14k = parse_video_header(&p14k).unwrap();
        assert!(h14k.keyframe());
        assert_eq!((h14k.kind, h14k.header_len, h14k.monitor, h14k.mon_seq_lo), (5, 14, None, None));
        assert!(p14k[h14k.header_len..].is_empty());

        // flags & 0x80 확장 표시가 켜졌는데 14~15바이트로 잘린 경우 거절
        assert_eq!(parse_video_header(&mk_hdr(1, 0x80, 1, 1.0, &[])), None);
        assert_eq!(parse_video_header(&mk_hdr(1, 0x81, 1, 1.0, &[])), None);
        assert_eq!(parse_video_header(&mk_hdr(1, 0x80, 1, 1.0, &[2])), None);
        assert_eq!(parse_video_header(&mk_hdr(1, 0x81, 1, 1.0, &[2])), None);

        // 정확히 16바이트 확장 머리 (빈 본문)
        let p16 = mk_hdr(6, 0x80, 0x0102_0304, 9876.5, &[3, 0xFE]);
        let h16 = parse_video_header(&p16).unwrap();
        assert_eq!((h16.kind, h16.flags, h16.seq, h16.cap, h16.monitor, h16.mon_seq_lo, h16.header_len), (6, 0x80, 0x0102_0304, 9876.5, Some(3), Some(0xFE), 16));
        assert!(!h16.keyframe());
        assert!(p16[h16.header_len..].is_empty());

        // 16바이트 확장 머리 + 본문 (키 프레임 비트 동시 켜짐)
        let p20 = mk_hdr(1, 0x81, 777, 12.75, &[1, 0x05, 0x00, 0x00, 0x00, 0x01]);
        let h20 = parse_video_header(&p20).unwrap();
        assert!(h20.keyframe());
        assert_eq!((h20.monitor, h20.mon_seq_lo, h20.header_len), (Some(1), Some(0x05), 16));
        assert_eq!(&p20[h20.header_len..], &[0x00, 0x00, 0x00, 0x01]);
    }

    #[test]
    fn summarize_rtts_median_and_jitter() {
        let mut steady = [2.0; 20];
        steady[19] = 18.0;
        assert_eq!(summarize_rtts(&mut steady), Some((2, 1, 2, 18)));
        assert_eq!(summarize_rtts(&mut [5.0]), Some((5, 1, 5, 5)));
        let mut jittery = [30.0, 31.0, 32.0, 33.0, 34.0, 34.0, 35.0, 36.0, 37.0, 38.0, 120.0];
        assert_eq!(summarize_rtts(&mut jittery), Some((34, 4, 30, 120)));
        assert_eq!(summarize_rtts(&mut []), None);
    }

    #[test]
    fn measure_rtt_http_keepalive_reuses_single_connection() {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let reqs = Arc::new(AtomicUsize::new(0));
        let (a2, r2) = (accepts.clone(), reqs.clone());
        let srv = std::thread::spawn(move || {
            let (mut s, _) = ln.accept().unwrap();
            a2.fetch_add(1, Ordering::Relaxed);
            let mut br = BufReader::new(s.try_clone().unwrap());
            loop {
                let mut line = String::new();
                let Ok(n) = br.read_line(&mut line) else { break };
                if n == 0 {
                    break;
                }
                assert!(line.starts_with("GET /static/_probe HTTP/1.1"), "unexpected: {line}");
                loop {
                    line.clear();
                    if br.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                r2.fetch_add(1, Ordering::Relaxed);
                let _ = write!(s, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                let _ = s.flush();
            }
        });
        let cancel = AtomicBool::new(false);
        let r = measure_rtt_with(&format!("http://{addr}"), false, "", &cancel, 6, 2, Duration::from_millis(10));
        srv.join().unwrap();
        assert!(matches!(r, RttProbe::Ok { fp: None, .. }));
        assert_eq!(accepts.load(Ordering::Relaxed), 1);
        assert_eq!(reqs.load(Ordering::Relaxed), 6);
    }
}
