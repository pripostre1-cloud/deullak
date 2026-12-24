//! 기기끼리 직접 연결 (UDP 구멍 뚫기 + QUIC) — feature "p2p".
//!
//! 1. 양쪽이 UDP 소켓을 열고, 중계 서버(같은 포트의 UDP)에게 자기 바깥 주소를 묻는다
//! 2. 중계 서버를 거쳐 후보 주소(바깥 주소 + LAN 주소)를 바꾼다 (server.rs punch)
//! 3. 양쪽이 서로의 후보로 probe를 동시에 보낸다 → 상대 probe가 들어온 주소가 뚫린 길
//! 4. 그 소켓 그대로 QUIC (호스트가 서버). 스트림 하나 = 예전의 TCP 연결 하나 → 그 안에서 지금처럼 TLS + HTTP/WebSocket.
//!    QUIC 자체의 인증서는 확인하지 않는다 — 안쪽 TLS가 호스트 인증서 지문을 확인하므로 (중계 때와 같은 보안)
//!
//! 접속 기기 쪽은 QUIC 스트림을 127.0.0.1의 TCP로 내보내서(Dialer) 원래 코드가 그대로 TcpStream을 쓰게 한다.
//! 3초 안에 길이 안 뚫리면 부르는 쪽이 중계로 붙는다.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::UdpSocket;

use crate::client::{self, OnPunch, PunchReq};
use crate::proto::{self, RelayCfg};

const ALPN: &[u8] = b"deullak";
/// 구멍 뚫기를 기다리는 시간 (넘으면 중계로)
const PUNCH_TIME: Duration = Duration::from_secs(3);
/// 직접 연결에 실패한 호스트는 이 시간 동안 다시 시도하지 않고 바로 중계로 (그사이 이 기기의 망이 바뀌면 다시 시도)
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// 이만큼 아무 패킷도 못 받은 직접 연결은 끊긴 것으로 본다 (keep-alive 2초 — 살아 있으면 적어도 2초마다 뭔가 옴).
/// 망이 바뀌면(와이파이 ↔ 데이터) QUIC은 유휴 시간 제한(20초)까지 연결을 붙들고 있어서, 그동안 다시 쓰면 안 된다
const STALE: Duration = Duration::from_secs(4);
/// 127.0.0.1 다리에 처음 보내는 비밀 (다른 프로그램이 다리를 쓰지 못하게)
const SECRET_LEN: usize = 16;

/// QUIC 서버 설정 (호스트가 만들어 넘긴다)
pub type ServerConfig = quinn::ServerConfig;

/// QUIC 스트림 (AsyncRead + AsyncWrite)
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
/// 호스트: 직접 연결로 들어온 스트림을 받는 쪽 (스트림, 접속 기기의 바깥 IP, 그 스트림의 손잡이)
pub type OnStream = Arc<dyn Fn(Box<dyn Stream>, IpAddr, StreamCtl) + Send + Sync>;

/// 호스트가 받은 스트림 하나의 손잡이: 보내기 우선순위 (높을수록 먼저 — 영상은 0, 소리 전용 연결은 높게).
/// 스트림 안의 HTTP 경로(/ach)를 보고 나서야 알 수 있어서, 스트림을 넘긴 뒤에 바꾼다 (다음에 쓸 때 적용)
#[derive(Clone, Default)]
pub struct StreamCtl(Arc<std::sync::atomic::AtomicI32>);

impl StreamCtl {
    pub fn set_priority(&self, p: i32) {
        self.0.store(p, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 우선순위를 바꿀 수 있게 감싼 QUIC 보내기 스트림
struct PrioSend {
    inner: quinn::SendStream,
    want: Arc<std::sync::atomic::AtomicI32>,
    cur: i32,
}

impl AsyncWrite for PrioSend {
    fn poll_write(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        let me = self.get_mut();
        let want = me.want.load(std::sync::atomic::Ordering::Relaxed);
        if want != me.cur {
            let _ = me.inner.set_priority(want);
            me.cur = want;
        }
        AsyncWrite::poll_write(std::pin::Pin::new(&mut me.inner), cx, buf)
    }
    fn poll_flush(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(std::pin::Pin::new(&mut self.get_mut().inner), cx)
    }
    fn poll_shutdown(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(std::pin::Pin::new(&mut self.get_mut().inner), cx)
    }
}

/// BBR에서 ProbeRTT만 뺀 혼잡 제어.
/// quinn의 BBR은 10초마다 ProbeRTT에 들어가 창을 BDP의 0.75배로 줄이고 0.2초 + 왕복 한 번 동안 머문다. 그런데 최소 왕복은
/// 연결 내내의 최솟값(RttEstimator::min)을 그대로 쓰므로 ProbeRTT로 새로 알게 되는 것이 없다. 반면 영상은 프레임마다 몰려
/// 나가서 줄어든 창에 걸린다 — 이 PC UDP(WebTransport) 시험: BBR은 5초마다 '기다림' 1번(가장 늦은 확인 100~180ms),
/// Cubic은 0번. 창 앱 직접 연결의 '가장 늦은 확인 92~365ms'(14·16차 시험)에도 섞였을 수 있다.
/// → 창을 최근 STEADY_HOLD 동안 BBR이 정했던 가장 큰 값 아래로 내리지 않는다. ProbeRTT는 가려지고, 손실·대역 감소로
///   줄어든 창은 그만큼 늦게 따라간다 (속도는 호스트의 화질 자동 조절이 늦음을 보고 따로 줄인다)
#[derive(Default)]
struct SteadyBbrConfig(Arc<quinn::congestion::BbrConfig>);

/// ProbeRTT는 창 안의 데이터가 줄어들 때까지 + 0.2초 + 왕복 한 번 — 넉넉히 1초 동안 가린다
const STEADY_HOLD: Duration = Duration::from_secs(1);

impl quinn::congestion::ControllerFactory for SteadyBbrConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn quinn::congestion::Controller> {
        Box::new(SteadyBbr { inner: self.0.clone().build(now, current_mtu), hist: std::collections::VecDeque::new(), floor: 0 })
    }
}

struct SteadyBbr {
    inner: Box<dyn quinn::congestion::Controller>,
    /// (때, BBR이 정한 창) — 최근 STEADY_HOLD 동안
    hist: std::collections::VecDeque<(Instant, u64)>,
    floor: u64,
}

impl SteadyBbr {
    fn note(&mut self, now: Instant) {
        let w = self.inner.window();
        while self.hist.back().is_some_and(|&(_, v)| v <= w) {
            self.hist.pop_back(); // 작은 값은 최댓값이 될 일이 없다
        }
        self.hist.push_back((now, w));
        while self.hist.front().is_some_and(|&(t, _)| now.saturating_duration_since(t) > STEADY_HOLD) {
            self.hist.pop_front();
        }
        self.floor = self.hist.front().map_or(w, |&(_, v)| v.max(w));
    }
}

impl quinn::congestion::Controller for SteadyBbr {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.inner.on_sent(now, bytes, last_packet_number);
    }
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &quinn_proto::RttEstimator) {
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }
    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest: Option<u64>) {
        self.inner.on_end_acks(now, in_flight, app_limited, largest);
        self.note(now);
    }
    fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost_bytes: u64) {
        self.inner.on_congestion_event(now, sent, persistent, lost_bytes);
        if persistent {
            // 오래 아무것도 안 닿음(길이 끊김에 가까움) — 그때는 BBR을 그대로 따른다
            self.hist.clear();
            self.floor = 0;
        }
    }
    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
    }
    fn window(&self) -> u64 {
        self.inner.window().max(self.floor)
    }
    fn metrics(&self) -> quinn::congestion::ControllerMetrics {
        let mut m = self.inner.metrics();
        m.congestion_window = self.window();
        m
    }
    fn clone_box(&self) -> Box<dyn quinn::congestion::Controller> {
        Box::new(SteadyBbr { inner: self.inner.clone_box(), hist: self.hist.clone(), floor: self.floor })
    }
    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// 들락의 QUIC 설정 (직접 연결, 호스트의 브라우저용 UDP(WebTransport)도 같이 쓴다)
pub fn transport() -> quinn::TransportConfig {
    transport_with(true)
}

pub fn transport_with(bbr: bool) -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    // 2초마다 살아 있음 확인 (조용할 때만 나감) — 접속 기기가 끊긴 길을 빨리 알아채도록 (Dialer::reuse의 STALE)
    t.keep_alive_interval(Some(Duration::from_secs(2)));
    t.max_idle_timeout(quinn::IdleTimeout::try_from(Duration::from_secs(20)).ok());
    // 혼잡 제어 BBR: 휴대폰 데이터 UDP에는 속도와 상관없는 무작위 손실(약 1%)이 있어서, 기본(Cubic)은 손실마다 창을 줄여
    // 3 Mbps 아래로 묶였다 (7차 재시험: 창 10~36KB). BBR은 손실이 아니라 실제로 전달되는 속도와 최소 왕복으로 보낸다.
    // 혼자서는 속도 제한 길에서 넘치지만(화질 20 고정), 호스트의 화질 자동 조절과 같이 쓰면 모든 흉내에서 Cubic보다 낫다
    // (policer_sim: 손실 1% 길 1.3 → 14.4 Mbps, 10 Mbps 제한 길 95% 지연 80 → 26ms)
    // (흉내 시험에서 예전 BBR과 비교: SIM_RAW_BBR=1)
    let raw = cfg!(test) && std::env::var_os("SIM_RAW_BBR").is_some();
    if bbr && raw {
        t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    } else if bbr {
        t.congestion_controller_factory(Arc::new(SteadyBbrConfig::default()));
    }
    // 패킷 크기는 1200바이트(QUIC 최소)로 고정 — 키워 보지 않는다. 휴대폰 핫스팟(주소 변환 464XLAT을 거치는 길)에서는
    // 큰 패킷(1452)도 시험 패킷은 지나가지만 실제 영상에서는 6%가 사라졌다(11차 시험, 40초 내내). 1200으로 줄어든 뒤에는
    // 0.2% (10차 시험). 노트북 → 호스트 쪽은 1389까지만 지나갔다. 1200이면 어느 길에서나 쪼개지지 않고,
    // 20 Mbps에서 패킷 수가 조금(초당 약 1700 → 2100개) 늘 뿐이다
    t.mtu_discovery_config(None);
    t
}

/// 호스트의 QUIC 서버 설정 (호스트 인증서 그대로)
pub fn server_config(certs: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<quinn::ServerConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut c = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| e.to_string())?;
    c.alpn_protocols = vec![ALPN.to_vec()];
    let q = QuicServerConfig::try_from(c).map_err(|e| e.to_string())?;
    let mut s = quinn::ServerConfig::with_crypto(Arc::new(q));
    s.transport_config(Arc::new(transport()));
    Ok(s)
}

/// QUIC 겉 인증서는 확인하지 않는다 (안쪽 TLS가 호스트 인증서 지문을 확인함)
#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn client_config() -> Result<quinn::ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut c = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
        .with_no_client_auth();
    c.alpn_protocols = vec![ALPN.to_vec()];
    let q = QuicClientConfig::try_from(c).map_err(|e| e.to_string())?;
    let mut cc = quinn::ClientConfig::new(Arc::new(q));
    cc.transport_config(Arc::new(transport()));
    Ok(cc)
}

/// 중계 서버의 UDP 주소 (TCP와 같은 주소·포트, IPv4)
async fn relay_udp_addr(cfg: &RelayCfg) -> Option<SocketAddr> {
    tokio::net::lookup_host(&cfg.addr).await.ok()?.find(|a| a.is_ipv4())
}

/// 이 기기의 기본 LAN 주소 (패킷은 보내지 않음 — 길만 정해 본다)
pub fn primary_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_unspecified())
}

/// 중계 서버에게 이 소켓의 바깥 주소를 묻는다
async fn reflect(sock: &UdpSocket, relay: SocketAddr) -> Option<SocketAddr> {
    let mut q = proto::REFLECT_Q.to_vec();
    q.resize(proto::REFLECT_MIN, 0);
    let mut buf = [0u8; 128];
    for _ in 0..3 {
        let _ = sock.send_to(&q, relay).await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            match tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
                Err(_) => break,
                Ok(Err(_)) => continue, // (Windows: 앞서 보낸 곳의 ICMP 오류)
                Ok(Ok((n, from))) => {
                    if from == relay {
                        let a = std::str::from_utf8(&buf[..n]).ok().and_then(|s| s.strip_prefix(proto::REFLECT_A)).and_then(|s| s.parse().ok());
                        if a.is_some() {
                            return a;
                        }
                    }
                }
            }
        }
    }
    None
}

/// 후보 주소: 바깥 주소(알아냈으면) + LAN 주소들 (같은 포트). Tailscale 주소는 넣지 않는다 (is_tailscale)
async fn candidates(sock: &UdpSocket, cfg: &RelayCfg, lan: &[IpAddr]) -> Vec<SocketAddr> {
    let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
    let mut v = Vec::new();
    if let Some(r) = relay_udp_addr(cfg).await {
        if let Some(p) = reflect(sock, r).await {
            v.push(p);
        }
    }
    for ip in lan.iter().filter(|ip| ip.is_ipv4() && !ip.is_loopback() && !is_tailscale(**ip)) {
        let a = SocketAddr::new(*ip, port);
        if !v.contains(&a) {
            v.push(a);
        }
    }
    v.truncate(proto::MAX_CANDS);
    v
}

/// 같은 네트워크 안 주소인지 (사설 IP) — 둘 다 있으면 공유기를 돌아 나가는 바깥 주소보다 낫다
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_link_local(),
        IpAddr::V6(_) => false,
    }
}

/// Tailscale 주소 범위 (100.64.0.0/10, 통신사 CGNAT와 같은 범위). 들락의 직접 연결은 이 길을 쓰지 않는다:
/// 들락 ID는 들락 자체 길(같은 네트워크·인터넷 직접·중계), Tailscale 길은 Tailscale 주소로 접속할 때만 —
/// 그래야 무엇으로 접속했는지가 곧 어느 길인지가 된다 (예전에는 Tailscale이 켜져 있으면 ID 접속도 그 안으로 갔음)
pub fn is_tailscale(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]),
        IpAddr::V6(_) => false,
    }
}

/// 구멍 뚫기: 상대 후보들로 probe를 보내다가, 상대 probe가 들어온 주소를 돌려준다.
/// 바깥 주소로 먼저 왔으면 같은 네트워크 주소로도 오는지 잠깐(150ms) 더 기다려 본다 (공유기를 한 바퀴 도는 길보다 빠르고 안정적)
async fn punch_loop(sock: &UdpSocket, session: &str, me: u8, peer: &[SocketAddr], limit: Duration) -> Option<SocketAddr> {
    let mine = proto::probe(session, me);
    let want = proto::probe(session, if me == b'v' { b'h' } else { b'v' });
    // 상대가 예전 버전이라 Tailscale 주소를 후보로 보내도 그리로는 보내지 않는다
    let peer: Vec<SocketAddr> = peer.iter().filter(|a| a.is_ipv4() && !is_tailscale(a.ip())).copied().collect();
    let local_possible = peer.iter().any(|a| is_local(a.ip()));
    let deadline = tokio::time::Instant::now() + limit;
    let mut tick = tokio::time::interval(Duration::from_millis(40));
    let mut buf = [0u8; 256];
    // 바깥 주소로 받은 첫 probe (같은 네트워크 주소를 잠깐 더 기다리는 동안)
    let mut found: Option<(SocketAddr, tokio::time::Instant)> = None;
    loop {
        let grace_end = found.map(|(_, t)| t).unwrap_or(deadline);
        tokio::select! {
            _ = tokio::time::sleep_until(grace_end.min(deadline)) => {
                return match found {
                    Some((a, _)) => confirm(sock, &mine, a).await,
                    None => None,
                };
            }
            _ = tick.tick() => {
                for a in &peer {
                    let _ = sock.send_to(&mine, a).await;
                }
            }
            r = sock.recv_from(&mut buf) => {
                if let Ok((n, from)) = r {
                    // Tailscale 안으로 들어온 probe는 받지 않는다 (예전 버전 상대가 내 Tailscale 주소로 보낸 것)
                    if buf[..n] == want[..] && !is_tailscale(from.ip()) {
                        if is_local(from.ip()) || !local_possible {
                            return confirm(sock, &mine, from).await;
                        }
                        if found.is_none() {
                            found = Some((from, tokio::time::Instant::now() + Duration::from_millis(150)));
                        }
                    }
                }
            }
        }
    }
}

/// 고른 길: 상대도 내 probe를 받을 수 있게 그 주소로 몇 번 더 보내 두고 돌려준다
async fn confirm(sock: &UdpSocket, mine: &[u8], to: SocketAddr) -> Option<SocketAddr> {
    for _ in 0..4 {
        let _ = sock.send_to(mine, to).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    Some(to)
}

// ======================= 호스트 =======================

/// 호스트의 직접 연결 요청 처리기: 자기 후보 주소를 돌려주고, 뒤에서 구멍 뚫기 → QUIC 서버 → 스트림마다 on_stream.
/// lan: 이 PC의 LAN 주소 목록 (부를 때마다 새로)
pub fn host_handler(
    relay: RelayCfg,
    server: quinn::ServerConfig,
    lan: Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync>,
    on_stream: OnStream,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> OnPunch {
    // 동시에 처리하는 직접 연결 요청
    let slots = Arc::new(tokio::sync::Semaphore::new(4));
    Arc::new(move |req: PunchReq| {
        let (relay, server, lan, on_stream, slots, log) =
            (relay.clone(), server.clone(), lan.clone(), on_stream.clone(), slots.clone(), log.clone());
        Box::pin(async move {
            let Ok(permit) = slots.try_acquire_owned() else { return Vec::new() };
            let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else { return Vec::new() };
            let cands = candidates(&sock, &relay, &lan()).await;
            let (session, viewer_ip, peer_cands) = (req.session, req.ip, req.cands);
            tokio::spawn(async move {
                let _permit = permit;
                let Some(peer) = punch_loop(&sock, &session, b'h', &peer_cands, PUNCH_TIME + Duration::from_secs(1)).await else { return };
                let Ok(std) = sock.into_std() else { return };
                let Ok(ep) = quinn::Endpoint::new(quinn::EndpointConfig::default(), Some(server), std, Arc::new(quinn::TokioRuntime)) else {
                    return;
                };
                let conn = match tokio::time::timeout(Duration::from_secs(5), ep.accept()).await {
                    Ok(Some(incoming)) => match incoming.await {
                        Ok(c) => c,
                        Err(_) => return,
                    },
                    _ => return,
                };
                // 그 접속 기기만: probe가 온 주소, 또는 접속 기기가 알려 준 후보 주소 (양쪽이 고른 길이 다를 수 있음)
                let remote = conn.remote_address();
                if is_tailscale(remote.ip()) || (remote != peer && !peer_cands.contains(&remote) && remote.ip() != viewer_ip) {
                    conn.close(0u32.into(), b"unexpected peer");
                    return;
                }
                log(&format!("직접 연결(P2P): {remote}"));
                // 5초마다 QUIC 상태 (보내는 쪽 = 호스트의 혼잡 창·손실이 영상 속도를 정한다)
                let (c2, l2) = (conn.clone(), log.clone());
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = c2.closed() => break,
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                                let s = c2.stats();
                                l2(&format!(
                                    "직접 연결 상태: rtt {:.0}ms cwnd {}KB 혼잡 {} lost {}/{} mtu {} 보냄 {:.1}MB",
                                    s.path.rtt.as_secs_f64() * 1000.0,
                                    s.path.cwnd / 1024,
                                    s.path.congestion_events,
                                    s.path.lost_packets,
                                    s.path.sent_packets,
                                    s.path.current_mtu,
                                    s.udp_tx.bytes as f64 / 1e6
                                ));
                            }
                        }
                    }
                });
                while let Ok((send, recv)) = conn.accept_bi().await {
                    let ctl = StreamCtl::default();
                    let send = PrioSend { inner: send, want: ctl.0.clone(), cur: 0 };
                    on_stream(Box::new(tokio::io::join(recv, send)), viewer_ip, ctl);
                }
                log(&format!("직접 연결 끝: {remote} ({})", conn.close_reason().map(|r| r.to_string()).unwrap_or_default()));
                ep.close(0u32.into(), b"");
            });
            cands
        })
    })
}

// ======================= 접속 기기 =======================

/// 접속 기기 쪽 직접 연결 관리 (프로세스에 하나): 호스트별로 QUIC 연결 하나를 유지하고,
/// 소켓이 필요할 때마다 127.0.0.1 다리를 거쳐 QUIC 스트림 하나를 연다
pub struct Dialer {
    rt: tokio::runtime::Runtime,
    state: Mutex<DialState>,
    /// 시도는 한 번에 하나씩 (같은 호스트에 두 번 구멍 뚫지 않게)
    attempt: Mutex<()>,
}

#[derive(Default)]
struct DialState {
    active: Option<Active>,
    /// 직접 연결에 실패한 호스트 (ID, 때, 그때 이 기기의 기본 주소)
    failed: Option<(String, Instant, Option<IpAddr>)>,
    /// 끊긴 직접 연결을 버린 까닭 (부르는 쪽이 로그에 남긴다 — take_note)
    note: Option<String>,
    /// 이 기기의 망이 바뀌어서 rx_watch가 직접 연결을 닫음 (부르는 쪽이 기다리지 않고 바로 다시 연결 — take_net_changed)
    net_changed: bool,
}

struct Active {
    id: String,
    relay: String,
    local: SocketAddr,
    secret: [u8; SECRET_LEN],
    conn: quinn::Connection,
    ep: quinn::Endpoint,
    /// 연결할 때 이 기기의 기본 주소, 마지막으로 패킷을 받은 때 (rx_watch가 0.5초마다 고침)
    lan: Option<IpAddr>,
    rx_at: Arc<Mutex<Instant>>,
}

impl Active {
    /// 끊긴 길이면 그 까닭: 한동안 아무것도 못 받음, 또는 이 기기의 망이 바뀌었는데 1초 넘게 못 받음
    /// (망이 바뀌어도 QUIC이 새 주소로 옮겨 가서 계속 받고 있으면 그대로 쓴다)
    fn stale(&self) -> Option<String> {
        let quiet = self.rx_at.lock().unwrap().elapsed();
        if quiet > STALE {
            return Some(format!("{:.1}초 동안 받은 패킷 없음", quiet.as_secs_f64()));
        }
        let now_lan = primary_ip();
        if now_lan != self.lan && quiet > Duration::from_secs(1) {
            return Some(format!("이 기기의 망이 바뀜 ({:?} → {:?})", self.lan, now_lan));
        }
        None
    }
}

/// 직접 연결이 패킷을 받는지 0.5초마다 본다 (연결이 닫히면 끝).
/// 이 기기의 망이 바뀌었는데(와이파이 ↔ 휴대폰 데이터) 1초 넘게 받은 게 없으면 바로 닫는다 — 접속 기기가
/// "호스트에서 5초 동안 아무것도 안 옴"을 기다리지 않고 곧장 새로 연결하도록. (QUIC이 새 주소로 옮겨 가서
/// 계속 받고 있으면 그대로 둔다 — stale()과 같은 규칙)
fn rx_watch(conn: quinn::Connection, at: Arc<Mutex<Instant>>, lan: Option<IpAddr>) {
    tokio::spawn(async move {
        let mut last = conn.stats().udp_rx.datagrams;
        loop {
            tokio::select! {
                _ = conn.closed() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {
                    let n = conn.stats().udp_rx.datagrams;
                    if n != last {
                        last = n;
                        *at.lock().unwrap() = Instant::now();
                    }
                    let quiet = at.lock().unwrap().elapsed();
                    if quiet > Duration::from_secs(1) {
                        let now_lan = primary_ip();
                        if now_lan != lan {
                            conn.close(0u32.into(), b"network changed");
                            let mut st = dialer().state.lock().unwrap();
                            st.note = Some(format!("이 기기의 망이 바뀜 ({lan:?} → {now_lan:?}) → 직접 연결을 닫고 새로 연결"));
                            st.net_changed = true;
                            break;
                        }
                    }
                }
            }
        }
    });
}

static DIALER: OnceLock<Dialer> = OnceLock::new();

pub fn dialer() -> &'static Dialer {
    DIALER.get_or_init(|| Dialer {
        rt: tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("p2p").enable_all().build().expect("tokio"),
        state: Mutex::new(DialState::default()),
        attempt: Mutex::new(()),
    })
}

impl Dialer {
    /// 그 ID의 호스트와 직접 이어진 TCP 소켓 (막히는 함수). 직접 연결이 안 되면 Err — 부르는 쪽이 중계로 붙는다
    pub fn dial(&self, cfg: &RelayCfg, id: &str) -> Result<std::net::TcpStream, String> {
        let _one = self.attempt.lock().unwrap();
        if let Some(s) = self.reuse(cfg, id) {
            return s;
        }
        if let Some((fid, t, lan)) = &self.state.lock().unwrap().failed {
            if fid == id && t.elapsed() < RETRY_AFTER && *lan == primary_ip() {
                return Err("직접 연결이 안 되는 호스트 (잠시 뒤 다시 시도)".into());
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (c, i) = (cfg.clone(), id.to_string());
        self.rt.spawn(async move {
            let my_ip = primary_ip();
            let lan: Vec<IpAddr> = my_ip.into_iter().collect();
            let r = match connect(&c, &i, &lan).await {
                Ok((conn, ep)) => {
                    let mut secret = [0u8; SECRET_LEN];
                    let _ = getrandom::fill(&mut secret);
                    match bridge(conn.clone(), secret).await {
                        Ok(local) => {
                            let rx_at = Arc::new(Mutex::new(Instant::now()));
                            rx_watch(conn.clone(), rx_at.clone(), my_ip);
                            Ok(Active { id: i, relay: c.addr.clone(), local, secret, conn, ep, lan: my_ip, rx_at })
                        }
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(e),
            };
            let _ = tx.send(r);
        });
        match rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| Err("시간 초과".into())) {
            Ok(a) => {
                let s = connect_local(a.local, &a.secret);
                let mut st = self.state.lock().unwrap();
                st.active = Some(a);
                st.failed = None;
                s
            }
            Err(e) => {
                self.state.lock().unwrap().failed = Some((id.to_string(), Instant::now(), primary_ip()));
                Err(e)
            }
        }
    }

    /// 살아 있는 직접 연결이 있으면 그것으로. 끊긴 길(망이 바뀜 등)이면 닫고 버린다 → 부르는 쪽이 새로 뚫거나 중계로
    fn reuse(&self, cfg: &RelayCfg, id: &str) -> Option<Result<std::net::TcpStream, String>> {
        let mut st = self.state.lock().unwrap();
        let a = st.active.as_ref()?;
        if a.id != id || a.relay != cfg.addr || a.conn.close_reason().is_some() {
            return None;
        }
        if let Some(why) = a.stale() {
            a.conn.close(0u32.into(), b"stale");
            st.note = Some(format!("끊긴 직접 연결을 버림 ({why}) → 새로 연결"));
            st.active = None;
            st.failed = None;
            return None;
        }
        Some(connect_local(a.local, &a.secret))
    }

    /// 이미 살아 있는 직접 연결에 스트림만 하나 더 (구멍 뚫기는 새로 하지 않음 — 소리 전용 연결용). 없으면 None
    pub fn dial_existing(&self, cfg: &RelayCfg, id: &str) -> Option<Result<std::net::TcpStream, String>> {
        let _one = self.attempt.lock().unwrap();
        self.reuse(cfg, id)
    }

    /// 끊긴 직접 연결을 버렸으면 그 설명 (한 번만)
    pub fn take_note(&self) -> Option<String> {
        self.state.lock().unwrap().note.take()
    }

    /// 이 기기의 망이 바뀌어서 직접 연결을 닫았는지 (한 번만) — 그렇다면 부르는 쪽은 기다리지 않고 바로 다시 연결
    pub fn take_net_changed(&self) -> bool {
        std::mem::take(&mut self.state.lock().unwrap().net_changed)
    }

    /// 지금 그 호스트와 직접 연결되어 있는지 (통계 표시용)
    pub fn is_direct(&self, id: &str) -> bool {
        self.state.lock().unwrap().active.as_ref().is_some_and(|a| a.id == id && a.conn.close_reason().is_none())
    }

    /// 직접 연결 상태 한 줄 (통계·로그용): 상대 주소, 왕복 시간, 혼잡 창, 잃은 패킷
    pub fn debug(&self, id: &str) -> Option<String> {
        let st = self.state.lock().unwrap();
        let a = st.active.as_ref().filter(|a| a.id == id)?;
        let s = a.conn.stats();
        Some(format!(
            "{} rtt {:.0}ms cwnd {}KB lost {}/{} mtu {}{}",
            a.conn.remote_address(),
            s.path.rtt.as_secs_f64() * 1000.0,
            s.path.cwnd / 1024,
            s.path.lost_packets,
            s.path.sent_packets,
            s.path.current_mtu,
            a.conn.close_reason().map(|r| format!(" closed: {r}")).unwrap_or_default()
        ))
    }

    /// 직접 연결의 왕복 시간 (QUIC이 잰 것)
    pub fn rtt(&self, id: &str) -> Option<Duration> {
        let st = self.state.lock().unwrap();
        st.active.as_ref().filter(|a| a.id == id && a.conn.close_reason().is_none()).map(|a| a.conn.rtt())
    }

    /// 직접 연결이 뚫린 상대 주소 (통계의 경로 표시: 같은 네트워크인지 인터넷인지)
    pub fn remote(&self, id: &str) -> Option<SocketAddr> {
        let st = self.state.lock().unwrap();
        st.active.as_ref().filter(|a| a.id == id && a.conn.close_reason().is_none()).map(|a| a.conn.remote_address())
    }
}

/// 일회용 직접 연결(P2P) 측정 실패 사유
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeErr {
    /// 중계 서버 불통 / 키 틀림 / 호스트가 꺼져 있거나 중계에 없음
    Offline(String),
    /// 호스트는 켜져 있으나 UDP 구멍 뚫기·QUIC 직접 연결 불가 (중계로 연결됨)
    NoDirect(String),
}

/// 일회용 직접 연결 측정용 손잡이 (버리면 QUIC 연결을 바로 닫아 호스트 쪽 슬롯을 비운다)
pub struct ProbeGuard {
    conn: quinn::Connection,
    ep: quinn::Endpoint,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"probe");
        let ep = self.ep.clone();
        dialer().rt.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(300), ep.wait_idle()).await;
        });
    }
}

/// 지연 측정용 일회용 직접 연결(P2P): 전역 Dialer 상태를 건드리지 않고 새 QUIC 연결을 열어 TCP 스트림과 손잡이를 돌려준다
pub fn dial_probe(
    cfg: &RelayCfg,
    id: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(std::net::TcpStream, ProbeGuard), ProbeErr> {
    use std::sync::atomic::{AtomicBool, Ordering};
    if cancel.load(Ordering::Relaxed) {
        return Err(ProbeErr::Offline("취소됨".into()));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let aborted = Arc::new(AtomicBool::new(false));
    let (c, i, ab) = (cfg.clone(), id.to_string(), aborted.clone());
    dialer().rt.spawn(async move {
        let my_ip = primary_ip();
        let lan: Vec<IpAddr> = my_ip.into_iter().collect();
        let r = match connect_probe(&c, &i, &lan, &ab).await {
            Ok((conn, ep)) => {
                let mut secret = [0u8; SECRET_LEN];
                let _ = getrandom::fill(&mut secret);
                match bridge(conn.clone(), secret).await {
                    Ok(local) => match tokio::task::spawn_blocking(move || connect_local(local, &secret)).await {
                        Ok(Ok(s)) => Ok((s, ProbeGuard { conn, ep })),
                        Ok(Err(e)) => {
                            conn.close(0u32.into(), b"probe");
                            Err(ProbeErr::NoDirect(e))
                        }
                        Err(e) => {
                            conn.close(0u32.into(), b"probe");
                            Err(ProbeErr::NoDirect(e.to_string()))
                        }
                    },
                    Err(e) => {
                        conn.close(0u32.into(), b"probe");
                        Err(ProbeErr::NoDirect(e.to_string()))
                    }
                }
            }
            Err(e) => Err(e),
        };
        let _ = tx.send(r);
    });
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if cancel.load(Ordering::Relaxed) {
            aborted.store(true, Ordering::Relaxed);
            return Err(ProbeErr::Offline("취소됨".into()));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            aborted.store(true, Ordering::Relaxed);
            return Err(ProbeErr::Offline("시간 초과".into()));
        }
        match rx.recv_timeout(left.min(Duration::from_millis(50))) {
            Ok(r) => return r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(ProbeErr::Offline("측정 중단".into())),
        }
    }
}

/// 직접 연결(P2P) 측정용 구멍 뚫기 + QUIC 연결 (호스트 꺼짐/중계 오류 vs P2P 불가 구분)
async fn connect_probe(
    cfg: &RelayCfg,
    id: &str,
    lan: &[IpAddr],
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(quinn::Connection, quinn::Endpoint), ProbeErr> {
    use std::sync::atomic::Ordering;
    if cancel.load(Ordering::Relaxed) {
        return Err(ProbeErr::Offline("취소됨".into()));
    }
    let sock = UdpSocket::bind("0.0.0.0:0").await.map_err(|e| ProbeErr::NoDirect(e.to_string()))?;
    let cands = candidates(&sock, cfg, lan).await;
    if cancel.load(Ordering::Relaxed) {
        return Err(ProbeErr::Offline("취소됨".into()));
    }
    let mut tcp = client::tcp_timeout(&cfg.addr, Duration::from_secs(4))
        .await
        .map_err(|e| ProbeErr::Offline(e.to_string()))?;
    let r = tokio::time::timeout(
        Duration::from_secs(5),
        client::handshake_with(&mut tcp, &cfg.key, "punch", id, "", &json!({"cands": proto::cands_json(&cands)})),
    )
    .await
    .map_err(|_| ProbeErr::Offline("주소 교환 시간 초과".into()))?
    .map_err(|e| ProbeErr::Offline(e.to_string()))?;
    drop(tcp);
    if cancel.load(Ordering::Relaxed) {
        return Err(ProbeErr::Offline("취소됨".into()));
    }
    let session = r["session"].as_str().unwrap_or("").to_string();
    let peer = proto::parse_cands(&r["cands"]);
    if peer.is_empty() {
        return Err(ProbeErr::NoDirect("호스트가 직접 연결을 하지 않습니다".into()));
    }
    let addr = punch_loop(&sock, &session, b'v', &peer, PUNCH_TIME)
        .await
        .ok_or_else(|| ProbeErr::NoDirect("구멍을 뚫지 못했습니다".into()))?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ProbeErr::Offline("취소됨".into()));
    }
    let std = sock.into_std().map_err(|e| ProbeErr::NoDirect(e.to_string()))?;
    let mut ep = quinn::Endpoint::new(quinn::EndpointConfig::default(), None, std, Arc::new(quinn::TokioRuntime))
        .map_err(|e| ProbeErr::NoDirect(e.to_string()))?;
    ep.set_default_client_config(client_config().map_err(ProbeErr::NoDirect)?);
    let connecting = ep.connect(addr, "deullak").map_err(|e| ProbeErr::NoDirect(e.to_string()))?;
    let conn = tokio::time::timeout(Duration::from_secs(4), connecting)
        .await
        .map_err(|_| ProbeErr::NoDirect("QUIC 연결 시간 초과".into()))?
        .map_err(|e| ProbeErr::NoDirect(e.to_string()))?;
    Ok((conn, ep))
}

/// 원격 화면 창이 끝날 때: 직접 연결을 닫는다고 호스트에 알린다. 알리지 않고 프로세스가 끝나면 호스트는
/// 응답 없는 연결을 20초(유휴 시간 제한) 동안 붙들고 있다 (10차 시험). 닫는 신호가 나갈 때까지 잠깐(최대 0.3초) 기다림
pub fn shutdown() {
    let Some(d) = DIALER.get() else { return };
    let Some(a) = d.state.lock().unwrap().active.take() else { return };
    a.conn.close(0u32.into(), b"bye");
    // timeout은 런타임 안에서 만들어야 한다 (밖에서 만들면 "no reactor running" panic — 11차 시험의 종료 코드 101)
    d.rt.block_on(async {
        let _ = tokio::time::timeout(Duration::from_millis(300), a.ep.wait_idle()).await;
    });
}

fn connect_local(local: SocketAddr, secret: &[u8; SECRET_LEN]) -> Result<std::net::TcpStream, String> {
    use std::io::Write;
    let mut s = std::net::TcpStream::connect_timeout(&local, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    let _ = s.set_nodelay(true);
    s.write_all(secret).map_err(|e| e.to_string())?;
    Ok(s)
}

/// 구멍 뚫기 + QUIC 연결 (접속 기기)
async fn connect(cfg: &RelayCfg, id: &str, lan: &[IpAddr]) -> Result<(quinn::Connection, quinn::Endpoint), String> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.map_err(|e| e.to_string())?;
    let cands = candidates(&sock, cfg, lan).await;
    // 중계 서버를 거쳐 후보 주소를 바꾼다
    let mut tcp = client::tcp(&cfg.addr).await.map_err(|e| e.to_string())?;
    let r = tokio::time::timeout(
        Duration::from_secs(8),
        client::handshake_with(&mut tcp, &cfg.key, "punch", id, "", &json!({"cands": proto::cands_json(&cands)})),
    )
    .await
    .map_err(|_| "주소 교환 시간 초과".to_string())?
    .map_err(|e| e.to_string())?;
    drop(tcp);
    let session = r["session"].as_str().unwrap_or("").to_string();
    let peer = proto::parse_cands(&r["cands"]);
    if peer.is_empty() {
        return Err("호스트가 직접 연결을 하지 않습니다".into());
    }
    let addr = punch_loop(&sock, &session, b'v', &peer, PUNCH_TIME).await.ok_or("구멍을 뚫지 못했습니다 (공유기·통신사 NAT)")?;
    let std = sock.into_std().map_err(|e| e.to_string())?;
    let mut ep = quinn::Endpoint::new(quinn::EndpointConfig::default(), None, std, Arc::new(quinn::TokioRuntime)).map_err(|e| e.to_string())?;
    ep.set_default_client_config(client_config()?);
    let conn = tokio::time::timeout(Duration::from_secs(4), ep.connect(addr, "deullak").map_err(|e| e.to_string())?)
        .await
        .map_err(|_| "QUIC 연결 시간 초과".to_string())?
        .map_err(|e| e.to_string())?;
    Ok((conn, ep))
}

/// 127.0.0.1 다리: 들어온 TCP마다 QUIC 스트림을 하나 열어 잇는다 (처음 16바이트는 비밀 확인)
async fn bridge(conn: quinn::Connection, secret: [u8; SECRET_LEN]) -> std::io::Result<SocketAddr> {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = l.local_addr()?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                r = l.accept() => {
                    let Ok((mut tcp, _)) = r else { continue };
                    let _ = tcp.set_nodelay(true);
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        let mut got = [0u8; SECRET_LEN];
                        let ok = tokio::time::timeout(Duration::from_secs(2), tcp.read_exact(&mut got)).await;
                        if !matches!(ok, Ok(Ok(_))) || got != secret {
                            return;
                        }
                        if let Ok((send, recv)) = conn.open_bi().await {
                            let mut q = tokio::io::join(recv, send);
                            let _ = tokio::io::copy_bidirectional(&mut tcp, &mut q).await;
                        }
                    });
                }
                _ = conn.closed() => break,
            }
        }
    });
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Server;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::AsyncWriteExt;

    /// 중계 서버의 TCP 포트와 UDP reflect 응답이 모두 준비될 때까지 기다린다
    fn wait_relay_ready(cfg: &RelayCfg, limit: Duration) -> bool {
        let Ok(addr) = cfg.addr.parse::<SocketAddr>() else { return false };
        let mut q = proto::REFLECT_Q.to_vec();
        q.resize(proto::REFLECT_MIN, 0);
        let mut buf = [0u8; 128];
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
                if let Ok(udp) = std::net::UdpSocket::bind("127.0.0.1:0") {
                    let _ = udp.set_read_timeout(Some(Duration::from_millis(50)));
                    if udp.send_to(&q, addr).is_ok() {
                        if let Ok((n, from)) = udp.recv_from(&mut buf) {
                            if from == addr
                                && std::str::from_utf8(&buf[..n])
                                    .ok()
                                    .and_then(|s| s.strip_prefix(proto::REFLECT_A))
                                    .and_then(|s| s.parse::<SocketAddr>().ok())
                                    .is_some()
                            {
                                return true;
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    /// TCP·UDP가 함께 비어 있는 임시 포트로 시험용 중계 서버를 띄우고 준비될 때까지 기다린다
    fn start_test_relay(rt: &tokio::runtime::Runtime, key: Vec<u8>) -> RelayCfg {
        for _ in 0..3 {
            let mut picked = None;
            for _ in 0..20 {
                let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = tcp.local_addr().unwrap().port();
                if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() {
                    picked = Some(port);
                    break;
                }
            }
            let port = picked.expect("TCP·UDP 임시 포트 찾기");
            let cfg = RelayCfg { addr: format!("127.0.0.1:{port}"), key: key.clone() };
            let srv = Server::new(key.clone(), Arc::new(|_: &str| {}));
            let task = rt.spawn(async move { srv.serve("127.0.0.1", port).await });
            if wait_relay_ready(&cfg, Duration::from_secs(5)) {
                return cfg;
            }
            task.abort();
        }
        panic!("시험용 중계 서버가 제때 준비되지 않았습니다");
    }

    /// 호스트를 띄우고 중계 서버 등록(Connected)이 끝날 때까지 기다린다
    fn spawn_host_and_wait(
        rt: &tokio::runtime::Runtime,
        cfg: &RelayCfg,
        id: &str,
        on_conn: client::OnConn,
        on_punch: Option<OnPunch>,
    ) {
        let connected = Arc::new(AtomicBool::new(false));
        let c2 = connected.clone();
        let on_state: client::OnState = Arc::new(move |st| {
            if matches!(st, client::LinkState::Connected) {
                c2.store(true, Ordering::Release);
            }
        });
        rt.spawn(client::host_loop(cfg.clone(), id.to_string(), false, on_state, on_conn, on_punch));
        let deadline = Instant::now() + Duration::from_secs(15);
        while !connected.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                panic!("호스트({id})가 15초 안에 중계 서버에 등록되지 않았습니다");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 등록 직후 후보가 일시적으로 비었을 때("호스트가 직접 연결을 하지 않습니다")만 제한 시간 안에서 다시 시도
    fn dial_direct_retry(cfg: &RelayCfg, id: &str, limit: Duration) -> std::net::TcpStream {
        let deadline = Instant::now() + limit;
        loop {
            match dialer().dial(cfg, id) {
                Ok(s) => return s,
                Err(e) if e == "호스트가 직접 연결을 하지 않습니다" && Instant::now() < deadline => {
                    dialer().state.lock().unwrap().failed = None;
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => panic!("direct dial: {e}"),
            }
        }
    }

    /// dial_probe 정상 경로용: 후보가 일시적으로 비었을 때(NoDirect "호스트가 직접 연결을 하지 않습니다")만 재시도
    fn dial_probe_ok_retry(
        cfg: &RelayCfg,
        id: &str,
        cancel: &AtomicBool,
        limit: Duration,
    ) -> (std::net::TcpStream, ProbeGuard) {
        let deadline = Instant::now() + limit;
        loop {
            match dial_probe(cfg, id, cancel) {
                Ok(v) => return v,
                Err(ProbeErr::NoDirect(e)) if e == "호스트가 직접 연결을 하지 않습니다" && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => panic!("probe ok: {e:?}"),
            }
        }
    }

    /// 들락 ID의 직접 연결은 Tailscale 길을 쓰지 않는다: 후보에 넣지 않고, 상대가 보내도 그리로 쏘지 않음
    #[test]
    fn tailscale_is_not_a_direct_path() {
        let ts: IpAddr = [100, 72, 240, 118].into();
        let lan: IpAddr = [192, 168, 0, 2].into();
        assert!(is_tailscale(ts) && !is_local(ts));
        assert!(is_local(lan) && !is_tailscale(lan));
        assert!(!is_tailscale([100, 128, 0, 1].into()) && !is_tailscale([8, 8, 8, 8].into()));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            // 중계 서버 주소를 못 찾으면 바깥 주소 없이 LAN 후보만
            let cfg = RelayCfg { addr: "invalid.invalid:1".into(), key: proto::decode_key(&proto::new_key()).unwrap() };
            let c = candidates(&sock, &cfg, &[lan, ts]).await;
            assert_eq!(c.iter().map(|a| a.ip()).collect::<Vec<_>>(), vec![lan]);
            // 상대(예전 버전)가 Tailscale 주소만 알려 주면 뚫을 길이 없다
            let peer = [SocketAddr::new(ts, 9)];
            assert!(punch_loop(&sock, "s", b'v', &peer, Duration::from_millis(200)).await.is_none());
        });
    }

    /// 이 PC 안에서: 중계 서버 + 호스트(직접 연결 처리기) + 접속 기기 Dialer → QUIC 스트림으로 주고받기
    #[test]
    fn direct_connection_local() {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let key = proto::decode_key(&proto::new_key()).unwrap();
        let cfg = start_test_relay(&rt, key);

        // 호스트: 자체 서명 인증서로 QUIC 서버. 받은 3바이트 앞에 "hi"를 붙여 돌려준다
        // (QUIC 스트림은 여는 쪽이 먼저 보내야 상대가 안다 — 실제로도 접속 기기가 TLS를 먼저 보냄)
        let ck = rcgen_like_cert();
        let server = server_config(vec![ck.0], ck.1).unwrap();
        let on_stream: OnStream = Arc::new(|mut s, _ip, _ctl| {
            tokio::spawn(async move {
                let mut b = [0u8; 3];
                s.read_exact(&mut b).await.unwrap();
                s.write_all(b"hi").await.unwrap();
                s.write_all(&b).await.unwrap();
                if &b == b"big" {
                    // 큰 데이터 (영상처럼): 20 MB를 64 KB씩
                    let chunk = vec![7u8; 65536];
                    for _ in 0..320 {
                        s.write_all(&chunk).await.unwrap();
                    }
                }
                let _ = s.shutdown().await;
            });
        });
        let lan: Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync> = Arc::new(|| vec![IpAddr::from([127, 0, 0, 1])]);
        let on_punch = host_handler(cfg.clone(), server, lan, on_stream, Arc::new(|_: &str| {}));
        let on_conn: client::OnConn = Arc::new(|_, _| {});
        spawn_host_and_wait(&rt, &cfg, "123456789", on_conn, Some(on_punch));

        // 접속 기기: 후보에 127.0.0.1이 없으므로 테스트에서는 바깥 주소(=127.0.0.1:포트)로 뚫린다
        let mut s = dial_direct_retry(&cfg, "123456789", Duration::from_secs(10));
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        use std::io::{Read, Write};
        s.write_all(b"abc").unwrap();
        let mut b = [0u8; 5];
        s.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"hiabc");
        assert!(dialer().is_direct("123456789"));

        // 큰 데이터가 끝까지 오는지 (새 스트림)
        let mut s = dialer().dial(&cfg, "123456789").expect("direct dial 2");
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        s.write_all(b"big").unwrap();
        let mut head = [0u8; 5];
        s.read_exact(&mut head).unwrap();
        let t0 = Instant::now();
        let mut total = 0usize;
        let mut buf = vec![0u8; 65536];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) => panic!("read after {total} bytes: {e}"),
            }
        }
        let secs = t0.elapsed().as_secs_f64();
        eprintln!("20 MB: {total} bytes in {secs:.2}s ({:.0} Mbps)", total as f64 * 8.0 / secs / 1e6);
        assert_eq!(total, 320 * 65536);
    }

    /// 시험용 자체 서명 인증서 (그때그때 만듦)
    /// 호스트의 화질 자동 조절기 (std만 쓰는 파일이라 그대로 불러온다)
    #[path = "../../../../host/src/ratectl.rs"]
    #[allow(dead_code)]
    mod ratectl;

    /// 아주 단순한 난수 (시험용)
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// 휴대폰 데이터 흉내 UDP 중간자: 내려가는 쪽(호스트 → 접속 기기)을 일정 속도로 자르고(넘치면 버림),
    /// 양쪽을 한쪽 25ms + 흔들림(0~jitter ms, 순서는 유지) 늦춘다. 돌려주는 것: 중간자 주소, 버린 패킷 수
    /// stall: 4.5초마다 이만큼(ms) 길이 멎었다가 한꺼번에 풀림 (휴대폰 망의 주기적인 지연 튐, 8차 시험)
    /// wander: 0.2초마다 길 전체가 0~wander ms 늦어짐 (흔들림이 한동안 이어지는 무선 — 혼잡은 아님)
    /// up_only: 흔들림·멎음·출렁임을 올라가는 쪽(접속 기기 → 호스트, ack가 가는 길)에만 (내려가는 쪽은 25ms + 속도 제한만)
    /// bucket이 0이면 버리는 대신 줄 세움: 깊은 대기열(0.3초까지 기다렸다가 차례로, 그보다 밀리면 버림) — 휴대폰 망 기지국처럼
    /// slow_open: 0이 아니면 처음 SLOW_OPEN 동안은 이 속도(Mbps)만 (접속 직후 길이 늦게 열림 — 12-04 중계 시험)
    /// 깊은 대기열의 길이: bucket 0은 휴대폰 망 기지국처럼 0.3초까지, DEEP는 5초까지 (TCP가 중계 길에 쌓는 양 —
    /// 12-05 밤 중계 시험에서 4~6초). 그보다 밀리면 버린다. 그 밖의 값은 토큰 버킷 (넘치면 버림)
    const DEEP: usize = 1;
    fn queue_limit(bucket: usize) -> Option<Duration> {
        match bucket {
            0 => Some(Duration::from_millis(300)),
            DEEP => Some(Duration::from_millis(5000)),
            _ => None,
        }
    }

    fn policer_proxy(server: SocketAddr, mbps: f64, bucket: usize, jitter: f64, loss: f64, stall: f64, wander: f64, up_only: bool, slow_open: f64) -> (SocketAddr, Arc<std::sync::atomic::AtomicU64>) {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let one_way = Duration::from_millis(25);
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        let dropped = Arc::new(AtomicU64::new(0));
        // 방향마다 보내는 스레드 (늦추는 정도가 달라도 서로 막지 않게)
        let mut txs = Vec::new();
        for _ in 0..2 {
            let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>, SocketAddr)>();
            let out = sock.try_clone().unwrap();
            std::thread::spawn(move || {
                while let Ok((due, data, to)) = rx.recv() {
                    let now = Instant::now();
                    if due > now {
                        std::thread::sleep(due - now);
                    }
                    let _ = out.send_to(&data, to);
                }
            });
            txs.push(tx);
        }
        let d2 = dropped.clone();
        std::thread::spawn(move || {
            let mut client: Option<SocketAddr> = None;
            let mut buf = vec![0u8; 65536];
            let full_bps = mbps * 1e6 / 8.0;
            let (mut tokens, mut last) = (bucket as f64, Instant::now());
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            let mut due_last = [Instant::now(), Instant::now()];
            let t0 = Instant::now();
            let period = Duration::from_millis(4500);
            let (mut extra, mut extra_t) = (Duration::ZERO, t0);
            // 깊은 대기열: 회선이 비는 시각
            let mut free_at = t0;
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                let now = Instant::now();
                let down = from == server;
                let bps = if slow_open > 0.0 && now.duration_since(t0) < SLOW_OPEN { slow_open * 1e6 / 8.0 } else { full_bps };
                // 무작위 손실 (양쪽 모두, 속도와 상관없이)
                if rng.next() < loss {
                    d2.fetch_add(1, Relaxed);
                    continue;
                }
                let mut queued = Duration::ZERO;
                if let (true, Some(limit)) = (down, queue_limit(bucket)) {
                    let start = free_at.max(now);
                    if start.duration_since(now) > limit {
                        d2.fetch_add(1, Relaxed);
                        continue;
                    }
                    free_at = start + Duration::from_secs_f64(n as f64 / bps);
                    queued = free_at.duration_since(now);
                } else if down {
                    tokens = (tokens + now.duration_since(last).as_secs_f64() * bps).min(bucket as f64);
                    last = now;
                    if tokens < n as f64 {
                        d2.fetch_add(1, Relaxed);
                        continue;
                    }
                    tokens -= n as f64;
                } else {
                    client = Some(from);
                }
                let Some(to) = (if down { client } else { Some(server) }) else { continue };
                let i = down as usize;
                if wander > 0.0 && now.duration_since(extra_t) > Duration::from_millis(200) {
                    (extra, extra_t) = (Duration::from_secs_f64(rng.next() * wander / 1000.0), now);
                }
                let shaken = !(up_only && down);
                let (ex, jit) = if shaken { (extra, rng.next() * jitter / 1000.0) } else { (Duration::ZERO, 0.0) };
                let mut due = (now + queued + one_way + ex + Duration::from_secs_f64(jit)).max(due_last[i]);
                if stall > 0.0 && shaken {
                    let el = now.duration_since(t0);
                    let phase = Duration::from_nanos((el.as_nanos() % period.as_nanos()) as u64);
                    let st = Duration::from_secs_f64(stall / 1000.0);
                    if el > period && phase < st {
                        due = due.max(now - phase + st + one_way);
                    }
                }
                due_last[i] = due;
                let _ = txs[i].send((due, buf[..n].to_vec(), to));
            }
        });
        (addr, dropped)
    }

    /// 한 번 흉내: 호스트처럼 90fps 영상(확인 안 된 프레임 10장까지, 대기열 제한 50ms, adaptive면 호스트의 화질 자동 조절기)
    /// + 20ms마다 소리를 한 스트림으로 보내고, 받는 쪽에서 프레임·소리 지연을 잰다.
    /// content: 화면이 만들어 내는 양의 상한 (Mbps, 화면이 조금씩만 바뀌면 작음)
    /// 환경 변수: NO_OWD=1 이면 받은 시각을 화질 조절에 안 씀(예전 방식), SPLIT=1 이면 소리를 따로 된 스트림으로(우선순위 0),
    /// SPLIT=prio 면 따로 된 스트림 + 높은 우선순위 (호스트의 소리 전용 연결과 같음)
    const SLOW_OPEN: Duration = Duration::from_secs(3);

    fn policer_run(bbr: bool, adaptive: bool, mbps: f64, bucket: usize, jitter: f64, content: f64, loss: f64, stall: f64, wander: f64, up_only: bool, slow_open: f64) {
        let no_owd = std::env::var_os("NO_OWD").is_some();
        let split = std::env::var("SPLIT").ok();
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        // SIM_SECS=N 이면 N초 (기본 15), SIM_NOTES=1 이면 화질 조절기가 남긴 설명을 모두 찍는다
        let secs: u64 = std::env::var("SIM_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(15);
        let show_notes = slow_open > 0.0 || std::env::var_os("SIM_NOTES").is_some();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let epoch = Instant::now();
            let us = move || epoch.elapsed().as_micros() as u64;
            let ck = rcgen_like_cert();
            let mut server = server_config(vec![ck.0], ck.1).unwrap();
            server.transport_config(Arc::new(transport_with(bbr)));
            let sep = quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap();
            let (paddr, dropped) = policer_proxy(sep.local_addr().unwrap(), mbps, bucket, jitter, loss, stall, wander, up_only, slow_open);
            // 접속 기기가 받은 시각에 더하는 상수 (실제로는 두 시계가 다르다 — 화질 조절이 최솟값을 빼서 없애야 함)
            const CLOCK_SKEW_MS: f64 = 123_456.0;
            let mut cep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut cc = client_config().unwrap();
            cc.transport_config(Arc::new(transport_with(bbr)));
            cep.set_default_client_config(cc);

            // 호스트
            let split_host = split.clone();
            let host = tokio::spawn(async move {
                let split = split_host;
                let conn = sep.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut go = [0u8; 2];
                recv.read_exact(&mut go).await.unwrap();
                let acked = Arc::new(AtomicU32::new(0));
                let a2 = acked.clone();
                // 접속 기기가 받은 시각 (순번, ms — 접속 기기 시계)
                let rx_times = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<(u32, f64)>::new()));
                let r2 = rx_times.clone();
                tokio::spawn(async move {
                    let mut b = [0u8; 12];
                    while recv.read_exact(&mut b).await.is_ok() {
                        let n = u32::from_be_bytes(b[..4].try_into().unwrap());
                        let at = u64::from_be_bytes(b[4..].try_into().unwrap()) as f64 / 1000.0 + CLOCK_SKEW_MS;
                        r2.lock().unwrap().push_back((n, at));
                        a2.fetch_max(n, Relaxed);
                    }
                });
                // 소리를 따로 된 스트림으로 (SPLIT)
                let mut asend = match split.as_deref() {
                    Some(v) => {
                        let s = conn.open_uni().await.unwrap();
                        if v == "prio" {
                            s.set_priority(10).unwrap();
                        }
                        Some(s)
                    }
                    None => None,
                };
                let mut ctl = ratectl::RateCtl::new(20e6);
                let audio = vec![0u8; 480];
                let (mut seq, mut waits, mut was_waiting) = (0u32, 0u32, false);
                let mut sent: std::collections::VecDeque<(u32, Instant, usize)> = Default::default();
                let start = Instant::now();
                let (mut next_v, mut next_a) = (start, start);
                let (mut rate_min, mut rate_sum, mut rate_n) = (f64::MAX, 0.0, 0u32);
                // 길이 늦게 열리는 경우: 화질이 10 Mbps 아래로 내려갔다가 18 Mbps로 돌아온 때 (초)
                let (mut sank, mut back_at) = (false, None::<f64>);
                while start.elapsed() < Duration::from_secs(secs) {
                    let now = Instant::now();
                    let msg = |kind: u8, n: u32, body: &[u8]| {
                        let mut m = Vec::with_capacity(17 + body.len());
                        m.push(kind);
                        m.extend_from_slice(&n.to_be_bytes());
                        m.extend_from_slice(&us().to_be_bytes());
                        m.extend_from_slice(&(body.len() as u32).to_be_bytes());
                        m.extend_from_slice(body);
                        m
                    };
                    if now >= next_a {
                        let m = msg(1, 0, &audio);
                        match asend.as_mut() {
                            Some(a) => a.write_all(&m).await.unwrap(),
                            None => send.write_all(&m).await.unwrap(),
                        }
                        next_a += Duration::from_millis(20);
                    }
                    if now >= next_v {
                        let ack = acked.load(Relaxed);
                        let mut rx = std::mem::take(&mut *rx_times.lock().unwrap());
                        while let Some(&(q, t, n)) = sent.front() {
                            if q <= ack {
                                sent.pop_front();
                                while rx.front().is_some_and(|&(r, _)| r < q) {
                                    rx.pop_front();
                                }
                                let owd = match rx.front() {
                                    Some(&(r, at)) if r == q && !no_owd => Some(at - t.duration_since(start).as_secs_f64() * 1000.0),
                                    _ => None,
                                };
                                ctl.on_ack(n, t.elapsed().as_secs_f64() * 1000.0, owd);
                            } else {
                                break;
                            }
                        }
                        // 아직 확인 안 된 프레임의 받은 시각은 남겨 둔다
                        {
                            let mut keep = rx_times.lock().unwrap();
                            while let Some(x) = rx.pop_back() {
                                keep.push_front(x);
                            }
                        }
                        let oldest = sent.front().map(|(_, t, _)| t.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0);
                        ctl.update(oldest);
                        sank |= ctl.rate < 10e6;
                        if sank && back_at.is_none() && ctl.rate >= 18e6 {
                            back_at = Some(start.elapsed().as_secs_f64());
                        }
                        if let Some(n) = ctl.note.take() {
                            if show_notes {
                                println!("      {:.1}s {n}", start.elapsed().as_secs_f64());
                            }
                        }
                        if start.elapsed() > Duration::from_secs(3) {
                            rate_min = rate_min.min(ctl.rate);
                            (rate_sum, rate_n) = (rate_sum + ctl.rate, rate_n + 1);
                        }
                        let base = ctl.base().unwrap_or(f64::MAX);
                        let inflight = seq - ack;
                        let late = base < f64::MAX && oldest > base + ctl.queue_ms();
                        if inflight >= ratectl::MAX_INFLIGHT || (late && inflight > 0) {
                            ctl.on_wait();
                            if !was_waiting {
                                waits += 1;
                                was_waiting = true;
                            }
                        } else {
                            was_waiting = false;
                            seq += 1;
                            let rate = if adaptive { ctl.rate } else { 20e6 };
                            let frame = vec![0u8; (rate.min(content * 1e6) / 8.0 / 90.0) as usize];
                            let m = msg(0, seq, &frame);
                            send.write_all(&m).await.unwrap();
                            sent.push_back((seq, Instant::now(), frame.len()));
                            ctl.on_sent(frame.len());
                            next_v = now + Duration::from_micros(1_000_000 / 90);
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let _ = send.finish();
                if let Some(a) = asend.as_mut() {
                    let _ = a.finish();
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                let avg = if rate_n > 0 { rate_sum / rate_n as f64 } else { -1.0 };
                if slow_open > 0.0 {
                    match back_at {
                        Some(t) => println!("      18 Mbps로 돌아옴: {t:.1}초"),
                        None => println!("      18 Mbps로 돌아오지 못함 (내려갔음: {sank})"),
                    }
                }
                (waits, conn.stats(), avg, rate_min, (ctl.cuts, ctl.trims, ctl.ignored, ctl.tests_noise, ctl.tests_short, ctl.target))
            });

            // 접속 기기
            let conn = cep.connect(paddr, "deullak").unwrap().await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"go").await.unwrap();
            let (mut vlat, mut alat, mut bytes) = (Vec::new(), Vec::new(), 0u64);
            let t0 = Instant::now();
            // 따로 된 소리 스트림 (SPLIT): 따로 읽어서 지연만 모은다
            let side = if split.is_some() {
                let c2 = conn.clone();
                Some(tokio::spawn(async move {
                    let mut lat = Vec::new();
                    let Ok(mut r) = c2.accept_uni().await else { return lat };
                    let mut head = [0u8; 17];
                    let mut body = vec![0u8; 4096];
                    while r.read_exact(&mut head).await.is_ok() {
                        let t = u64::from_be_bytes(head[5..13].try_into().unwrap());
                        let len = u32::from_be_bytes(head[13..17].try_into().unwrap()) as usize;
                        if r.read_exact(&mut body[..len]).await.is_err() {
                            break;
                        }
                        if t0.elapsed() > Duration::from_secs(2) {
                            lat.push((us() - t) as f64 / 1000.0);
                        }
                    }
                    lat
                }))
            } else {
                None
            };
            let mut head = [0u8; 17];
            let mut body = vec![0u8; 1 << 20];
            loop {
                match tokio::time::timeout(Duration::from_secs(3), recv.read_exact(&mut head)).await {
                    Ok(Ok(())) => {}
                    _ => break,
                }
                let n = u32::from_be_bytes(head[1..5].try_into().unwrap());
                let t = u64::from_be_bytes(head[5..13].try_into().unwrap());
                let len = u32::from_be_bytes(head[13..17].try_into().unwrap()) as usize;
                if recv.read_exact(&mut body[..len]).await.is_err() {
                    break;
                }
                let lat = (us() - t) as f64 / 1000.0;
                let warm = t0.elapsed() > Duration::from_secs(2);
                if warm {
                    bytes += (17 + len) as u64;
                }
                if head[0] == 0 {
                    if warm {
                        vlat.push(lat);
                    }
                    let mut ack = [0u8; 12];
                    ack[..4].copy_from_slice(&n.to_be_bytes());
                    ack[4..].copy_from_slice(&us().to_be_bytes());
                    send.write_all(&ack).await.unwrap();
                } else if warm {
                    alat.push(lat);
                }
            }
            let span = t0.elapsed().as_secs_f64().min(secs as f64) - 2.0;
            let (waits, st, rate, rate_min, (cuts, trims, ignored, tnoise, tshort, target)) = host.await.unwrap();
            if let Some(h) = side {
                if let Ok(Ok(v)) = tokio::time::timeout(Duration::from_secs(2), h).await {
                    alat = v;
                }
            }
            let pct = |v: &mut Vec<f64>, p: f64| {
                v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                v.get(((v.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(-1.0)
            };
            let frames = vlat.len();
            let a_late = alat.iter().filter(|&&x| x > 150.0).count();
            let (a50, a99) = (pct(&mut alat.clone(), 0.5), pct(&mut alat.clone(), 0.99));
            println!(
                "{:>10} | 제한 {mbps} Mbps{} 흔들림 {jitter}ms 손실 {:.1}% 멎음 {stall}ms 출렁 {wander}ms{} 화면 {content}Mbps | 받음 {:.1} Mbps {:.0} fps | 영상 지연 중간 {:.0} / 95% {:.0} / 최대 {:.0} ms | 소리 중간 {a50:.0} / 99% {a99:.0} ms, 150ms 넘음 {}/{} | 화질 평균 {:.1} 최저 {:.1} (내림 {cuts} 조금 {trims} 넘김 {ignored} 확인 흔들림{tnoise}/모자람{tshort} 기준 {target:.0}ms) | 기다림 {waits} | 버려짐 {} lost {} rtt {:.0}ms",
                format!("{}{}", if bbr { "BBR" } else { "Cubic" }, if adaptive { "+자동" } else { "+고정" }),
                format!(
                    "{}{}",
                    match bucket {
                        0 => " 깊은 대기열(0.3초)",
                        DEEP => " 깊은 대기열(5초)",
                        _ => "",
                    },
                    if slow_open > 0.0 { format!(" 처음 3초 {slow_open} Mbps") } else { String::new() }
                ),
                loss * 100.0,
                if up_only { " (올라가는 쪽만)" } else { "" },
                bytes as f64 * 8.0 / span / 1e6,
                frames as f64 / span,
                pct(&mut vlat, 0.5),
                pct(&mut vlat, 0.95),
                pct(&mut vlat, 1.0),
                a_late,
                alat.len(),
                rate / 1e6,
                if rate_min < f64::MAX { rate_min / 1e6 } else { -1.0 },
                dropped.load(std::sync::atomic::Ordering::Relaxed),
                st.path.lost_packets,
                st.path.rtt.as_secs_f64() * 1000.0,
            );
        });
    }

    /// cargo test --release -p relay --features p2p policer_sim -- --ignored --nocapture
    /// (SIM=번호 로 한 경우만)
    #[test]
    #[ignore]
    fn policer_sim() {
        #[cfg(windows)]
        {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeBeginPeriod(u: u32) -> u32;
            }
            unsafe { timeBeginPeriod(1) };
        }
        let only = std::env::var("SIM").unwrap_or_default();
        // (제한 Mbps, 버킷, 흔들림 ms, 화면 Mbps, 무작위 손실, 주기적 멎음 ms, 출렁임 ms)
        let cases = [
            (10.0, 64 * 1024, 0.0, 99.0, 0.0, 0.0, 0.0),    // 1 휴대폰 속도 제한
            (10.0, 64 * 1024, 30.0, 99.0, 0.0, 0.0, 0.0),   // 2 + 흔들림
            (60.0, 64 * 1024, 30.0, 99.0, 0.0, 0.0, 0.0),   // 3 빠른 길 + 흔들림: 20을 유지해야 함
            (60.0, 64 * 1024, 30.0, 4.0, 0.0, 0.0, 0.0),    // 4 빠른 길 + 흔들림 + 화면이 조금씩만 바뀜: 내려가면 안 됨 (6차 시험의 톱니)
            (8.0, 64 * 1024, 20.0, 99.0, 0.0, 0.0, 0.0),    // 5
            (60.0, 64 * 1024, 10.0, 99.0, 0.01, 0.0, 0.0),  // 6 빠른 길 + 무작위 손실 1% (7차 재시험의 직접 연결)
            (10.0, 64 * 1024, 10.0, 99.0, 0.005, 0.0, 0.0), // 7 속도 제한 + 손실 0.5%
            (60.0, 64 * 1024, 10.0, 99.0, 0.002, 250.0, 0.0), // 8 빠른 길 + 4.5초마다 250ms 멎음 (8차 시험의 직접 연결)
            (10.0, 64 * 1024, 10.0, 99.0, 0.002, 250.0, 0.0), // 9 속도 제한 + 멎음
            (60.0, 64 * 1024, 10.0, 99.0, 0.01, 250.0, 0.0),  // 10 빠른 길 + 손실 1% + 멎음 (휴대폰 데이터 직접 연결을 모두 합친 것)
            (60.0, 64 * 1024, 10.0, 99.0, 0.0, 0.0, 60.0),  // 11 빠른 길인데 0.2초마다 0~60ms씩 출렁임 (혼잡 아님): 20을 유지해야 함
            (10.0, 64 * 1024, 10.0, 99.0, 0.0, 0.0, 60.0),  // 12 속도 제한 + 출렁임
            (60.0, 64 * 1024, 10.0, 99.0, 0.0, 250.0, 60.0), // 13 빠른 길인데 올라가는 쪽(ack 길)만 멎음·출렁임: 20을 유지해야 함
            (10.0, 64 * 1024, 10.0, 99.0, 0.0, 250.0, 60.0), // 14 속도 제한 + 올라가는 쪽만 멎음·출렁임
            (10.0, 0, 10.0, 99.0, 0.0, 0.0, 0.0),            // 15 깊은 대기열(0.3초) 10 Mbps — 휴대폰 망 + TCP에서 20 ↔ 2 Mbps 왔다 갔다 (H2 측정)
            (10.0, 0, 10.0, 99.0, 0.0, 0.0, 60.0),           // 16 깊은 대기열 + 출렁임
            (60.0, 0, 10.0, 99.0, 0.0, 0.0, 0.0),            // 17 처음 3초만 2 Mbps (접속 직후 길이 늦게 열림): 20으로 빨리 돌아와야 함
            (3.0, 0, 10.0, 99.0, 0.0, 0.0, 0.0),             // 18 정말 느린 길(3 Mbps) 깊은 대기열: 빨리 되찾기가 넘쳐도 오래 밀리면 안 됨
            (1.5, DEEP, 10.0, 99.0, 0.0, 0.0, 0.0),          // 19 12-05 밤 중계: 1.5 Mbps에 5초짜리 대기열(TCP Cubic) — 20 Mbps로 되돌리면 안 됨 (SIM_CC=cubic SIM_SECS=30)
            (2.5, DEEP, 10.0, 99.0, 0.0, 0.0, 0.0),          // 20 같은 길이 2.5 Mbps
        ];
        // SIM_REP=N 이면 경우마다 N번 (한 번은 흔들림이 크다)
        let reps: usize = std::env::var("SIM_REP").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        // SIM_CC=bbr / cubic / both (기본 both), AUTO=0 이면 고정도
        let ccs: Vec<bool> = match std::env::var("SIM_CC").as_deref() {
            Ok("bbr") => vec![true],
            Ok("cubic") => vec![false],
            _ => vec![false, true],
        };
        let autos: Vec<bool> = if std::env::var("FIXED").is_ok() { vec![false, true] } else { vec![true] };
        for (i, (mbps, bucket, jitter, content, loss, stall, wander)) in cases.into_iter().enumerate() {
            let up_only = i == 12 || i == 13;
            let slow_open = if i == 16 { 2.0 } else { 0.0 };
            if !only.is_empty() && !only.split(',').any(|x| x == (i + 1).to_string()) {
                continue;
            }
            for &bbr in &ccs {
                for &adaptive in &autos {
                    for _ in 0..reps {
                        print!("{:>2} ", i + 1);
                        policer_run(bbr, adaptive, mbps, bucket, jitter, content, loss, stall, wander, up_only, slow_open);
                    }
                }
            }
        }
    }

    /// 모니터 두 대를 따로 보낼 때 (host/stream.rs의 Link와 같은 방식): 화질 조절기 하나로 회선을 재고 ratectl::Split로 나눈다.
    /// 확인 안 된 프레임은 모니터마다 MAX_INFLIGHT까지, 가장 오래된 것이 늦으면 둘 다 기다린다. 1번 모니터는 늘 바뀌고(90fps),
    /// 2번은 both면 늘, 아니면 4초마다 바뀌었다 멈췄다 한다. half면 Split 대신 늘 반씩 (비교용)
    #[allow(clippy::too_many_arguments)]
    fn policer_run_two(bbr: bool, both: bool, half: bool, mbps: f64, bucket: usize, jitter: f64, loss: f64, wander: f64) {
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        const FPS: u32 = 90;
        let secs: u64 = std::env::var("SIM_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(15);
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let epoch = Instant::now();
            let us = move || epoch.elapsed().as_micros() as u64;
            let ck = rcgen_like_cert();
            let mut server = server_config(vec![ck.0], ck.1).unwrap();
            server.transport_config(Arc::new(transport_with(bbr)));
            let sep = quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap();
            let (paddr, _) = policer_proxy(sep.local_addr().unwrap(), mbps, bucket, jitter, loss, 0.0, wander, false, 0.0);
            let mut cep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut cc = client_config().unwrap();
            cc.transport_config(Arc::new(transport_with(bbr)));
            cep.set_default_client_config(cc);

            // 호스트. 메시지: 종류(0·1 = 모니터, 2 = 소리), 순번, 보낸 시각, 길이
            let host = tokio::spawn(async move {
                let conn = sep.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut go = [0u8; 2];
                recv.read_exact(&mut go).await.unwrap();
                let acked = Arc::new(AtomicU32::new(0));
                let rx_times = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<(u32, f64)>::new()));
                let (a2, r2) = (acked.clone(), rx_times.clone());
                tokio::spawn(async move {
                    let mut b = [0u8; 12];
                    while recv.read_exact(&mut b).await.is_ok() {
                        let n = u32::from_be_bytes(b[..4].try_into().unwrap());
                        r2.lock().unwrap().push_back((n, u64::from_be_bytes(b[4..].try_into().unwrap()) as f64 / 1000.0 + 123_456.0));
                        a2.fetch_max(n, Relaxed);
                    }
                });
                let mut ctl = ratectl::RateCtl::new(20e6);
                let mut split = ratectl::Split::default();
                let start = Instant::now();
                for m in [0, 1] {
                    split.set(m, 1920.0 * 1080.0, start);
                }
                let (mut seq, mut waits, mut was_waiting) = (0u32, 0u32, false);
                let mut sent: std::collections::VecDeque<(u32, Instant, usize, usize)> = Default::default();
                let mut rx: std::collections::VecDeque<(u32, f64)> = Default::default();
                let (mut next_v, mut next_a) = ([start, start + Duration::from_millis(5)], start);
                let (mut rate_min, mut rate_sum, mut rate_n) = (f64::MAX, 0.0, 0u32);
                while start.elapsed() < Duration::from_secs(secs) {
                    let msg = |kind: u8, n: u32, body: usize| {
                        let mut m = Vec::with_capacity(17 + body);
                        m.push(kind);
                        m.extend_from_slice(&n.to_be_bytes());
                        m.extend_from_slice(&us().to_be_bytes());
                        m.extend_from_slice(&(body as u32).to_be_bytes());
                        m.resize(17 + body, 0);
                        m
                    };
                    let now = Instant::now();
                    if now >= next_a {
                        send.write_all(&msg(2, 0, 480)).await.unwrap();
                        next_a += Duration::from_millis(20);
                    }
                    for m in [0usize, 1] {
                        let now = Instant::now();
                        let changing = m == 0 || both || now.duration_since(start).as_secs() % 8 >= 4;
                        if now < next_v[m] || !changing {
                            continue;
                        }
                        let ack = acked.load(Relaxed);
                        rx.extend(rx_times.lock().unwrap().drain(..));
                        while let Some(&(q, t, n, _)) = sent.front().filter(|s| s.0 <= ack) {
                            sent.pop_front();
                            while rx.front().is_some_and(|&(r, _)| r < q) {
                                rx.pop_front();
                            }
                            let owd = rx.front().filter(|r| r.0 == q).map(|r| r.1 - t.duration_since(start).as_secs_f64() * 1000.0);
                            ctl.on_ack(n, t.elapsed().as_secs_f64() * 1000.0, owd);
                        }
                        let oldest = sent.front().map(|s| s.1.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0);
                        ctl.update(oldest);
                        ctl.note = None;
                        if start.elapsed() > Duration::from_secs(3) {
                            rate_min = rate_min.min(ctl.rate);
                            (rate_sum, rate_n) = (rate_sum + ctl.rate, rate_n + 1);
                        }
                        let share = split.share(m as u32, now).unwrap();
                        let inflight = sent.iter().filter(|s| s.3 == m).count() as u32;
                        let late = ctl.base().is_some_and(|b| oldest > b + ctl.queue_ms());
                        if inflight >= ratectl::MAX_INFLIGHT || late {
                            ctl.on_wait();
                            split.hold(m as u32, now);
                            waits += !std::mem::replace(&mut was_waiting, true) as u32;
                            continue;
                        }
                        was_waiting = false;
                        seq += 1;
                        let bytes = (ctl.rate * if half { 0.5 } else { share } / 8.0 / FPS as f64) as usize;
                        send.write_all(&msg(m as u8, seq, bytes)).await.unwrap();
                        sent.push_back((seq, Instant::now(), bytes, m));
                        ctl.on_sent(bytes);
                        split.on_frame(m as u32, FPS, now);
                        next_v[m] = now + Duration::from_micros(1_000_000 / FPS as u64);
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let _ = send.finish();
                tokio::time::sleep(Duration::from_millis(500)).await;
                (waits, rate_sum / rate_n.max(1) as f64, rate_min)
            });

            // 접속 기기
            let conn = cep.connect(paddr, "deullak").unwrap().await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"go").await.unwrap();
            let t0 = Instant::now();
            // 종류마다 지연(ms)과 받은 양
            let mut lat = [Vec::new(), Vec::new(), Vec::new()];
            let mut bytes = [0u64; 3];
            let mut head = [0u8; 17];
            let mut body = vec![0u8; 1 << 20];
            while let Ok(Ok(())) = tokio::time::timeout(Duration::from_secs(3), recv.read_exact(&mut head)).await {
                let (k, len) = (head[0] as usize, u32::from_be_bytes(head[13..17].try_into().unwrap()) as usize);
                if recv.read_exact(&mut body[..len]).await.is_err() {
                    break;
                }
                if k < 2 {
                    let mut ack = [0u8; 12];
                    ack[..4].copy_from_slice(&head[1..5]);
                    ack[4..].copy_from_slice(&us().to_be_bytes());
                    send.write_all(&ack).await.unwrap();
                }
                if t0.elapsed() > Duration::from_secs(2) {
                    lat[k].push((us() - u64::from_be_bytes(head[5..13].try_into().unwrap())) as f64 / 1000.0);
                    bytes[k] += len as u64;
                }
            }
            let span = t0.elapsed().as_secs_f64().min(secs as f64) - 2.0;
            let (waits, rate, rate_min) = host.await.unwrap();
            let mut show = |k: usize| {
                let v = &mut lat[k];
                v.sort_by(f64::total_cmp);
                let p = |q: f64| v.get(((v.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(-1.0);
                format!("{:.1} Mbps {:.0} fps, 지연 {:.0} / {:.0} / {:.0} ms", bytes[k] as f64 * 8.0 / span / 1e6, v.len() as f64 / span, p(0.5), p(0.95), p(1.0))
            };
            println!(
                "{:>10} | 두 대, 2번은 {} ({}) | 제한 {mbps} Mbps{} 흔들림 {jitter}ms 손실 {:.1}% 출렁 {wander}ms | 1번 {} | 2번 {} | 소리 {} | 화질 평균 {:.1} 최저 {:.1} | 기다림 {waits}",
                if bbr { "BBR" } else { "Cubic" },
                if both { "늘 바뀜" } else { "4초마다 켜졌다 꺼졌다" },
                if half { "늘 반씩" } else { "Split" },
                if bucket == 0 { " 깊은 대기열(0.3초)" } else { "" },
                loss * 100.0, show(0), show(1), show(2), rate / 1e6, rate_min / 1e6,
            );
        });
    }

    /// 모니터 두 대를 따로 보낼 때: cargo test --release -p relay --features p2p policer_two -- --ignored --nocapture
    /// (SIM=번호로 한 경우만, SIM_CC=bbr / cubic, HALF=1이면 늘 반씩 나눈 것도)
    #[test]
    #[ignore]
    fn policer_two() {
        #[cfg(windows)]
        {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeBeginPeriod(u: u32) -> u32;
            }
            unsafe { timeBeginPeriod(1) };
        }
        // (제한 Mbps, 버킷, 흔들림 ms, 무작위 손실, 출렁임 ms) — policer_sim의 1·3·6·12·15·18번 회선
        let lines = [
            (10.0, 64 * 1024, 0.0, 0.0, 0.0),
            (60.0, 64 * 1024, 30.0, 0.0, 0.0),
            (60.0, 64 * 1024, 10.0, 0.01, 0.0),
            (10.0, 64 * 1024, 10.0, 0.0, 60.0),
            (10.0, 0, 10.0, 0.0, 0.0),
            (3.0, 0, 10.0, 0.0, 0.0),
        ];
        let only = std::env::var("SIM").unwrap_or_default();
        let ccs: &[bool] = match std::env::var("SIM_CC").as_deref() {
            Ok("bbr") => &[true],
            Ok("cubic") => &[false],
            _ => &[false, true],
        };
        for (i, (mbps, bucket, jitter, loss, wander)) in lines.into_iter().enumerate() {
            if !only.is_empty() && !only.split(',').any(|x| x == (i + 1).to_string()) {
                continue;
            }
            for &bbr in ccs {
                for both in [true, false] {
                    for half in [false, true] {
                        if !half || std::env::var_os("HALF").is_some() {
                            print!("{:>2} ", i + 1);
                            policer_run_two(bbr, both, half, mbps, bucket, jitter, loss, wander);
                        }
                    }
                }
            }
        }
    }

    fn rcgen_like_cert() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let c = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap().self_signed(&kp).unwrap();
        (c.der().clone(), PrivateKeyDer::Pkcs8(kp.serialize_der().into()))
    }

    #[test]
    fn dial_probe_reports_offline_nodirect_and_ok() {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let key = proto::decode_key(&proto::new_key()).unwrap();
        let cfg = start_test_relay(&rt, key);

        let cancel = AtomicBool::new(false);
        // 1) 미등록 ID → Offline
        assert!(matches!(dial_probe(&cfg, "999888777", &cancel), Err(ProbeErr::Offline(_))));

        // 2) 등록됐지만 직접 연결 불가(후보 빈 목록) → 결정적으로 NoDirect (등록 전 Offline 아님)
        let on_conn: client::OnConn = Arc::new(|_, _| {});
        let no_punch: OnPunch = Arc::new(|_| Box::pin(async { Vec::new() }));
        spawn_host_and_wait(&rt, &cfg, "222333444", on_conn.clone(), Some(no_punch));
        assert!(matches!(dial_probe(&cfg, "222333444", &cancel), Err(ProbeErr::NoDirect(_))));

        // 3) 직접 연결 가능한 호스트 → Ok((stream, guard)) 및 왕복 후 clean drop
        let ck = rcgen_like_cert();
        let server = server_config(vec![ck.0], ck.1).unwrap();
        let on_stream: OnStream = Arc::new(|mut s, _ip, _ctl| {
            tokio::spawn(async move {
                let mut b = [0u8; 4];
                if s.read_exact(&mut b).await.is_ok() {
                    let _ = s.write_all(&b).await;
                    let _ = s.flush().await;
                }
            });
        });
        let lan: Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync> = Arc::new(|| vec![IpAddr::from([127, 0, 0, 1])]);
        let on_punch = host_handler(cfg.clone(), server, lan, on_stream, Arc::new(|_: &str| {}));
        spawn_host_and_wait(&rt, &cfg, "555666777", on_conn, Some(on_punch));
        let (mut s, guard) = dial_probe_ok_retry(&cfg, "555666777", &cancel, Duration::from_secs(10));
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        use std::io::{Read, Write};
        s.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        s.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
        drop(s);
        drop(guard);
    }
}
