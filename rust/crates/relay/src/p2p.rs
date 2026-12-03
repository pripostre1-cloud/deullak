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
/// 직접 연결에 실패한 호스트는 이 시간 동안 다시 시도하지 않고 바로 중계로
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// 127.0.0.1 다리에 처음 보내는 비밀 (다른 프로그램이 다리를 쓰지 못하게)
const SECRET_LEN: usize = 16;

/// QUIC 서버 설정 (호스트가 만들어 넘긴다)
pub type ServerConfig = quinn::ServerConfig;

/// QUIC 스트림 (AsyncRead + AsyncWrite)
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
/// 호스트: 직접 연결로 들어온 스트림을 받는 쪽 (스트림, 접속 기기의 바깥 IP)
pub type OnStream = Arc<dyn Fn(Box<dyn Stream>, IpAddr) + Send + Sync>;

fn transport() -> quinn::TransportConfig {
    transport_with(true)
}

fn transport_with(bbr: bool) -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(5)));
    t.max_idle_timeout(quinn::IdleTimeout::try_from(Duration::from_secs(20)).ok());
    // 혼잡 제어 BBR: 휴대폰 데이터 UDP에는 속도와 상관없는 무작위 손실(약 1%)이 있어서, 기본(Cubic)은 손실마다 창을 줄여
    // 3 Mbps 아래로 묶였다 (7차 재시험: 창 10~36KB). BBR은 손실이 아니라 실제로 전달되는 속도와 최소 왕복으로 보낸다.
    // 혼자서는 속도 제한 길에서 넘치지만(화질 20 고정), 호스트의 화질 자동 조절과 같이 쓰면 모든 흉내에서 Cubic보다 낫다
    // (policer_sim: 손실 1% 길 1.3 → 14.4 Mbps, 10 Mbps 제한 길 95% 지연 80 → 26ms)
    if bbr {
        t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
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
                    on_stream(Box::new(tokio::io::join(recv, send)), viewer_ip);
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
    failed: Option<(String, Instant)>,
}

struct Active {
    id: String,
    relay: String,
    local: SocketAddr,
    secret: [u8; SECRET_LEN],
    conn: quinn::Connection,
    ep: quinn::Endpoint,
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
        if let Some((fid, t)) = &self.state.lock().unwrap().failed {
            if fid == id && t.elapsed() < RETRY_AFTER {
                return Err("직접 연결이 안 되는 호스트 (잠시 뒤 다시 시도)".into());
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (c, i) = (cfg.clone(), id.to_string());
        self.rt.spawn(async move {
            let lan: Vec<IpAddr> = primary_ip().into_iter().collect();
            let r = match connect(&c, &i, &lan).await {
                Ok((conn, ep)) => {
                    let mut secret = [0u8; SECRET_LEN];
                    let _ = getrandom::fill(&mut secret);
                    match bridge(conn.clone(), secret).await {
                        Ok(local) => Ok(Active { id: i, relay: c.addr.clone(), local, secret, conn, ep }),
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
                self.state.lock().unwrap().failed = Some((id.to_string(), Instant::now()));
                Err(e)
            }
        }
    }

    /// 살아 있는 직접 연결이 있으면 그것으로
    fn reuse(&self, cfg: &RelayCfg, id: &str) -> Option<Result<std::net::TcpStream, String>> {
        let st = self.state.lock().unwrap();
        let a = st.active.as_ref()?;
        (a.id == id && a.relay == cfg.addr && a.conn.close_reason().is_none()).then(|| connect_local(a.local, &a.secret))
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
    use tokio::io::AsyncWriteExt;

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
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let cfg = RelayCfg { addr: format!("127.0.0.1:{port}"), key: key.clone() };
        let srv = Server::new(key, Arc::new(|_: &str| {}));
        rt.spawn(async move { srv.serve("127.0.0.1", port).await });
        std::thread::sleep(Duration::from_millis(200));

        // 호스트: 자체 서명 인증서로 QUIC 서버. 받은 3바이트 앞에 "hi"를 붙여 돌려준다
        // (QUIC 스트림은 여는 쪽이 먼저 보내야 상대가 안다 — 실제로도 접속 기기가 TLS를 먼저 보냄)
        let ck = rcgen_like_cert();
        let server = server_config(vec![ck.0], ck.1).unwrap();
        let on_stream: OnStream = Arc::new(|mut s, _ip| {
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
        let on_state: client::OnState = Arc::new(|_| {});
        rt.spawn(client::host_loop(cfg.clone(), "123456789".into(), on_state, on_conn, Some(on_punch)));
        std::thread::sleep(Duration::from_millis(300));

        // 접속 기기: 후보에 127.0.0.1이 없으므로 테스트에서는 바깥 주소(=127.0.0.1:포트)로 뚫린다
        let mut s = dialer().dial(&cfg, "123456789").expect("direct dial");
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
    fn policer_proxy(server: SocketAddr, mbps: f64, bucket: usize, jitter: f64, loss: f64, stall: f64, wander: f64) -> (SocketAddr, Arc<std::sync::atomic::AtomicU64>) {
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
            let bps = mbps * 1e6 / 8.0;
            let (mut tokens, mut last) = (bucket as f64, Instant::now());
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            let mut due_last = [Instant::now(), Instant::now()];
            let t0 = Instant::now();
            let period = Duration::from_millis(4500);
            let (mut extra, mut extra_t) = (Duration::ZERO, t0);
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                let now = Instant::now();
                let down = from == server;
                // 무작위 손실 (양쪽 모두, 속도와 상관없이)
                if rng.next() < loss {
                    d2.fetch_add(1, Relaxed);
                    continue;
                }
                if down {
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
                let mut due = (now + one_way + extra + Duration::from_secs_f64(rng.next() * jitter / 1000.0)).max(due_last[i]);
                if stall > 0.0 {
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
    fn policer_run(bbr: bool, adaptive: bool, mbps: f64, bucket: usize, jitter: f64, content: f64, loss: f64, stall: f64, wander: f64) {
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        const SECS: u64 = 15;
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let epoch = Instant::now();
            let us = move || epoch.elapsed().as_micros() as u64;
            let ck = rcgen_like_cert();
            let mut server = server_config(vec![ck.0], ck.1).unwrap();
            server.transport_config(Arc::new(transport_with(bbr)));
            let sep = quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap();
            let (paddr, dropped) = policer_proxy(sep.local_addr().unwrap(), mbps, bucket, jitter, loss, stall, wander);
            let mut cep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut cc = client_config().unwrap();
            cc.transport_config(Arc::new(transport_with(bbr)));
            cep.set_default_client_config(cc);

            // 호스트
            let host = tokio::spawn(async move {
                let conn = sep.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let mut go = [0u8; 2];
                recv.read_exact(&mut go).await.unwrap();
                let acked = Arc::new(AtomicU32::new(0));
                let a2 = acked.clone();
                tokio::spawn(async move {
                    let mut b = [0u8; 4];
                    while recv.read_exact(&mut b).await.is_ok() {
                        a2.fetch_max(u32::from_be_bytes(b), Relaxed);
                    }
                });
                let mut ctl = ratectl::RateCtl::new(20e6);
                let audio = vec![0u8; 480];
                let (mut seq, mut waits, mut was_waiting) = (0u32, 0u32, false);
                let mut sent: std::collections::VecDeque<(u32, Instant, usize)> = Default::default();
                let start = Instant::now();
                let (mut next_v, mut next_a) = (start, start);
                let (mut rate_min, mut rate_sum, mut rate_n) = (f64::MAX, 0.0, 0u32);
                while start.elapsed() < Duration::from_secs(SECS) {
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
                        send.write_all(&m).await.unwrap();
                        next_a += Duration::from_millis(20);
                    }
                    if now >= next_v {
                        let ack = acked.load(Relaxed);
                        while let Some(&(q, t, n)) = sent.front() {
                            if q <= ack {
                                sent.pop_front();
                                ctl.on_ack(n, t.elapsed().as_secs_f64() * 1000.0);
                            } else {
                                break;
                            }
                        }
                        let oldest = sent.front().map(|(_, t, _)| t.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0);
                        ctl.update(oldest);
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
                tokio::time::sleep(Duration::from_millis(500)).await;
                let avg = if rate_n > 0 { rate_sum / rate_n as f64 } else { -1.0 };
                (waits, conn.stats(), avg, rate_min, (ctl.cuts, ctl.trims, ctl.ignored, ctl.tests_noise, ctl.tests_short, ctl.target))
            });

            // 접속 기기
            let conn = cep.connect(paddr, "deullak").unwrap().await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(b"go").await.unwrap();
            let (mut vlat, mut alat, mut bytes) = (Vec::new(), Vec::new(), 0u64);
            let t0 = Instant::now();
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
                    send.write_all(&n.to_be_bytes()).await.unwrap();
                } else if warm {
                    alat.push(lat);
                }
            }
            let span = t0.elapsed().as_secs_f64().min(SECS as f64) - 2.0;
            let (waits, st, rate, rate_min, (cuts, trims, ignored, tnoise, tshort, target)) = host.await.unwrap();
            let pct = |v: &mut Vec<f64>, p: f64| {
                v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                v.get(((v.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(-1.0)
            };
            let frames = vlat.len();
            let a_late = alat.iter().filter(|&&x| x > 150.0).count();
            println!(
                "{:>10} | 제한 {mbps} Mbps 흔들림 {jitter}ms 손실 {:.1}% 멎음 {stall}ms 출렁 {wander}ms 화면 {content}Mbps | 받음 {:.1} Mbps {:.0} fps | 영상 지연 중간 {:.0} / 95% {:.0} / 최대 {:.0} ms | 소리 150ms 넘음 {}/{} | 화질 평균 {:.1} 최저 {:.1} (내림 {cuts} 조금 {trims} 넘김 {ignored} 확인 흔들림{tnoise}/모자람{tshort} 기준 {target:.0}ms) | 기다림 {waits} | 버려짐 {} lost {} rtt {:.0}ms",
                format!("{}{}", if bbr { "BBR" } else { "Cubic" }, if adaptive { "+자동" } else { "+고정" }),
                loss * 100.0,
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
            if !only.is_empty() && !only.split(',').any(|x| x == (i + 1).to_string()) {
                continue;
            }
            for &bbr in &ccs {
                for &adaptive in &autos {
                    for _ in 0..reps {
                        print!("{:>2} ", i + 1);
                        policer_run(bbr, adaptive, mbps, bucket, jitter, content, loss, stall, wander);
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
}
