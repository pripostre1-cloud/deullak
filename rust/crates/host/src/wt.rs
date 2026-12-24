//! 웹 뷰어의 UDP 길 (WebTransport = HTTP/3 over QUIC). 웹 뷰어 메뉴의 "전송: UDP (QUIC)"를 고르면 영상·소리를 이쪽으로 받는다.
//! 약속은 예전 파이썬 호스트(host/quic.py)와 같아서 `web/app.js`의 startWT 그대로 붙는다.
//!
//! - 로그인·입력·제어 메시지는 계속 WebSocket. 로그인 응답(auth_ok)의 `"wt": {port, hash, ticket}`
//! - 브라우저는 `https://<주소>:<port>/wt?t=<ticket>`으로 붙고, 자체 서명 인증서는 지문(serverCertificateHashes)으로 믿는다.
//!   브라우저 조건: ECDSA P-256, 유효 기간 14일 이하 → 13일짜리를 메모리에만 만들고, 10일이 지나면 새로 만든다
//! - 영상: 프레임마다 단방향 스트림 하나. TCP처럼 패킷 하나를 잃어도 뒤 프레임 전부가 멈추지 않는다.
//!   먼저 만든 프레임을 먼저 보낸다 (우선순위). 뷰어는 순번대로 다시 맞추고, 40ms 안에 안 오는 프레임은 건너뛴다
//! - 소리: 데이터그램 (다시 보내지 않음 — 늦은 소리는 쓸모없다). 너무 크면 WebSocket 쪽으로
//! - 뷰어 → 호스트 데이터그램 `[0x41][순번 u32 LE]` = 영상 받음 확인 (WebSocket ack도 100ms마다 같이 온다)
//! - QUIC 설정은 창 앱 직접 연결과 같다 (BBR, 1200바이트 패킷, 2초 살아 있음 확인 — relay::p2p::transport)
//! - 같은 네트워크·Tailscale로 직접 들어온 접속에만 알려 준다 (중계 서버는 TCP만 넘긴다)

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use wtransport::endpoint::endpoint_side::Server;
use wtransport::{Connection, Endpoint, Identity, ServerConfig, VarInt};

use crate::server::App;
use crate::stream::Shared;

/// 뷰어가 데이터그램으로 보내는 영상 받음 확인
const ACK: u8 = 0x41;
/// 단기 인증서의 유효 기간 (브라우저는 14일 이하만 받는다)과 새로 만드는 때
const CERT_DAYS: u32 = 13;
const CERT_RENEW: Duration = Duration::from_secs(10 * 24 * 3600);
/// 패킷 머리 (kind u8, flags u8, 순번 u32, 캡처 시각 f64) — stream.rs
const HDR: usize = 14;

/// 영상 패킷인지 (1=H.264, 2=JPEG, 5=H.265, 6=AV1) — 소리(3·4)·코덱 비교(9)는 아님
pub fn is_video(pkt: &[u8]) -> bool {
    pkt.len() >= HDR && matches!(pkt[0], 1 | 2 | 5 | 6)
}

fn identity() -> Result<(Identity, String), String> {
    let id = Identity::self_signed_builder()
        .subject_alt_names(["localhost"])
        .from_now_utc()
        .validity_days(CERT_DAYS)
        .build()
        .map_err(|e| format!("인증서: {e}"))?;
    let hash = id.certificate_chain().as_slice().first().map(|c| STANDARD.encode(c.hash().as_ref())).ok_or("인증서 없음")?;
    Ok((id, hash))
}

fn config(bind: SocketAddr, id: Identity) -> ServerConfig {
    let b = ServerConfig::builder();
    let b = match bind {
        SocketAddr::V4(_) => b.with_bind_address(bind),
        SocketAddr::V6(v6) => b.with_bind_address_v6(v6, wtransport::config::Ipv6DualStackConfig::OsDefault),
    };
    // 시험용: RH_TEST_WT_CUBIC=1이면 혼잡 제어를 Cubic으로 (BBR과 비교)
    let bbr = std::env::var_os("RH_TEST_WT_CUBIC").is_none();
    b.with_custom_transport(id, relay::p2p::transport_with(bbr)).build()
}

/// UDP 서버 (호스트에 하나)
pub struct WtServer {
    endpoint: Endpoint<Server>,
    bind: SocketAddr,
    pub port: u16,
    /// 지금 인증서의 SHA-256 (base64)과 만든 때
    cert: Mutex<(String, SystemTime)>,
}

impl WtServer {
    /// TCP와 같은 주소·포트(UDP)에서 받기 시작
    pub fn start(bind: SocketAddr) -> Result<WtServer, String> {
        let (id, hash) = identity()?;
        let endpoint = Endpoint::server(config(bind, id)).map_err(|e| format!("UDP {} 열기: {e}", bind.port()))?;
        Ok(WtServer { endpoint, bind, port: bind.port(), cert: Mutex::new((hash, SystemTime::now())) })
    }

    /// 뷰어에게 알려 줄 인증서 지문
    pub fn hash(&self) -> String {
        self.cert.lock().unwrap().0.clone()
    }

    /// 인증서가 10일 넘으면 새로 만든다 (이미 붙은 연결은 그대로, 새 연결부터)
    pub async fn renew_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            let made = self.cert.lock().unwrap().1;
            if SystemTime::now().duration_since(made).unwrap_or_default() < CERT_RENEW {
                continue;
            }
            match identity() {
                Ok((id, hash)) => match self.endpoint.reload_config(config(self.bind, id), false) {
                    Ok(()) => {
                        *self.cert.lock().unwrap() = (hash, SystemTime::now());
                        info!("UDP(WebTransport) 인증서를 새로 만듦");
                    }
                    Err(e) => warn!("UDP(WebTransport) 인증서 바꾸기 실패: {e}"),
                },
                Err(e) => warn!("UDP(WebTransport) 인증서 만들기 실패: {e}"),
            }
        }
    }

    /// 들어오는 연결 받기 (끝나지 않음): 지금 접속의 티켓이 맞아야 붙는다
    pub async fn serve(self: Arc<Self>, app: Arc<App>) {
        loop {
            let incoming = self.endpoint.accept().await;
            let app = app.clone();
            tokio::spawn(async move {
                let Ok(Ok(req)) = tokio::time::timeout(Duration::from_secs(10), incoming).await else { return };
                let ip = req.remote_address().ip();
                let path = req.path().to_string();
                let ticket = path
                    .split_once('?')
                    .filter(|(p, _)| *p == "/wt")
                    .and_then(|(_, q)| q.split('&').find_map(|kv| kv.strip_prefix("t=")))
                    .unwrap_or("")
                    .to_string();
                let slot = app.active.lock().unwrap().as_ref().map(|h| h.wt.clone()).filter(|s| s.ticket_ok(&ticket));
                let Some(slot) = slot else {
                    info!("UDP(WebTransport) 연결 거절: {ip} (티켓이 없거나 맞지 않음)");
                    req.forbidden().await;
                    return;
                };
                match req.accept().await {
                    Ok(conn) => slot.attach(conn),
                    Err(e) => info!("UDP(WebTransport) 연결 실패: {ip}: {e}"),
                }
            });
        }
    }
}

/// 붙어 있는 UDP 연결
struct Link {
    id: usize,
    conn: Connection,
    frames: UnboundedSender<(u32, Vec<u8>)>,
}

/// 로그인한 접속 하나의 UDP 길: 티켓과 붙어 있는 연결 (없으면 영상·소리는 WebSocket으로)
pub struct Slot {
    ticket: String,
    shared: Arc<Shared>,
    link: Mutex<Option<Link>>,
}

impl Slot {
    pub fn new(shared: Arc<Shared>) -> Slot {
        Slot { ticket: crate::config::token(24), shared, link: Mutex::new(None) }
    }

    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    /// 티켓이 맞는지 (걸리는 시간이 내용에 따라 달라지지 않게 비교)
    fn ticket_ok(&self, t: &str) -> bool {
        let (a, b) = (self.ticket.as_bytes(), t.as_bytes());
        !a.is_empty() && a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
    }

    pub fn on(&self) -> bool {
        self.link.lock().unwrap().is_some()
    }

    fn attach(self: Arc<Self>, conn: Connection) {
        let ip = conn.remote_address().ip();
        let id = conn.stable_id();
        let (tx, rx) = unbounded_channel();
        if let Some(old) = self.link.lock().unwrap().replace(Link { id, conn: conn.clone(), frames: tx }) {
            old.conn.close(VarInt::from_u32(0), b"replaced");
        }
        info!("UDP(WebTransport) 연결: {ip} — 영상·소리를 이쪽으로");
        tokio::spawn(send_frames(conn.clone(), rx));
        tokio::spawn(async move {
            let why = tokio::select! {
                e = conn.closed() => e.to_string(),
                _ = recv_acks(conn.clone(), self.shared.clone()) => "받기 끝남".to_string(),
            };
            let mut l = self.link.lock().unwrap();
            if l.as_ref().is_some_and(|x| x.id == id) {
                *l = None;
                info!("UDP(WebTransport) 연결 끝남: {ip} ({why}) — 다시 WebSocket으로");
            }
        });
    }

    /// 영상 프레임 하나: UDP 길이 붙어 있으면 그리로. 없으면 돌려준다 (WebSocket으로 보내라고)
    pub fn send_frame(&self, pkt: Vec<u8>) -> Result<(), Vec<u8>> {
        let l = self.link.lock().unwrap();
        let Some(link) = l.as_ref() else { return Err(pkt) };
        let seq = seq_of(&pkt);
        link.frames.send((seq, pkt)).map_err(|e| e.0 .1)
    }

    /// 소리 패킷 하나를 데이터그램으로. 붙어 있지 않거나 너무 크면 false (다른 길로)
    pub fn send_datagram(&self, pkt: &[u8]) -> bool {
        let l = self.link.lock().unwrap();
        let Some(link) = l.as_ref() else { return false };
        if link.conn.max_datagram_size().is_none_or(|m| pkt.len() > m) {
            return false;
        }
        link.conn.send_datagram(pkt).is_ok()
    }

    /// 뷰어가 UDP를 그만 씀(wt_off)·접속이 끝남: 끊는다
    pub fn close(&self) {
        if let Some(l) = self.link.lock().unwrap().take() {
            l.conn.close(VarInt::from_u32(0), b"off");
        }
    }
}

/// 머리의 순번 (모니터 여러 대를 따로 보낼 때의 16바이트 머리도 앞 14바이트는 같다. 순번은 모니터를 가리지 않고 하나로 이어진다)
fn seq_of(pkt: &[u8]) -> u32 {
    u32::from_le_bytes([pkt[2], pkt[3], pkt[4], pkt[5]])
}

/// 프레임마다 단방향 스트림을 열어 보낸다. 여는 것은 순서대로, 쓰는 것은 따로 (느린 프레임이 다음 프레임을 막지 않게)
async fn send_frames(conn: Connection, mut rx: UnboundedReceiver<(u32, Vec<u8>)>) {
    while let Some((seq, pkt)) = rx.recv().await {
        let Ok(opening) = conn.open_uni().await else { break };
        let Ok(mut s) = opening.await else { break };
        // 먼저 만든 프레임을 먼저: 순번이 작을수록 우선순위가 높다 (같으면 여러 프레임이 대역을 나눠 써서 모두 늦어진다)
        s.set_priority(i32::MAX - (seq & 0x3fff_ffff) as i32);
        tokio::spawn(async move {
            if s.write_all(&pkt).await.is_ok() {
                let _ = s.finish().await;
            }
        });
    }
}

/// 뷰어의 데이터그램 (영상 받음 확인)
async fn recv_acks(conn: Connection, shared: Arc<Shared>) {
    while let Ok(d) = conn.receive_datagram().await {
        let p = d.payload();
        if p.len() >= 5 && p[0] == ACK {
            shared.acked.fetch_max(u32::from_le_bytes([p[1], p[2], p[3], p[4]]), Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_kinds() {
        let mut p = vec![0u8; HDR + 4];
        for (k, v) in [(1, true), (2, true), (3, false), (4, false), (5, true), (6, true), (9, false)] {
            p[0] = k;
            assert_eq!(is_video(&p), v, "kind {k}");
        }
        assert!(!is_video(&[1, 0, 0]));
    }

    #[test]
    fn frames_with_the_longer_head_go_the_same_way() {
        for (kind, mon) in [(1, None), (5, Some((0, 7))), (6, Some((3, 255)))] {
            let p = crate::stream::packet(kind, true, 0x8000_0102, 12.5, mon, b"data");
            assert!(is_video(&p));
            assert_eq!(seq_of(&p), 0x8000_0102);
            // 빈 프레임이어도 머리만으로 가려낸다
            assert!(is_video(&crate::stream::packet(kind, false, 1, 0.0, mon, &[])));
        }
    }

    #[test]
    fn short_lived_ecdsa_cert() {
        let (id, hash) = identity().unwrap();
        assert_eq!(STANDARD.decode(&hash).unwrap().len(), 32);
        let der = id.certificate_chain().as_slice()[0].der().to_vec();
        // 유효 기간 13일 (브라우저 조건 14일 이하)
        let t = utc_times(&der);
        assert!(t.len() >= 2, "UTCTime을 못 찾음");
        let days = (t[1] - t[0]).whole_hours() as f64 / 24.0;
        assert!((12.9..=14.0).contains(&days), "유효 기간 {days}일");
    }

    /// 인증서 DER에서 UTCTime(0x17, "YYMMDDHHMMSSZ")들을 꺼낸다 (시험용 — notBefore, notAfter 순서)
    fn utc_times(der: &[u8]) -> Vec<time::PrimitiveDateTime> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 15 <= der.len() {
            if der[i] == 0x17 && der[i + 1] == 13 && der[i + 14] == b'Z' {
                let s = std::str::from_utf8(&der[i + 2..i + 14]).unwrap();
                let n = |a: usize| s[a..a + 2].parse::<u8>().unwrap();
                let date = time::Date::from_calendar_date(2000 + n(0) as i32, time::Month::try_from(n(2)).unwrap(), n(4)).unwrap();
                out.push(date.with_hms(n(6), n(8), n(10)).unwrap());
                i += 15;
            } else {
                i += 1;
            }
        }
        out
    }

    #[test]
    fn ticket_compare() {
        let s = Slot::new(Arc::new(Shared::default()));
        let t = s.ticket().to_string();
        assert!(s.ticket_ok(&t));
        assert!(!s.ticket_ok(""));
        assert!(!s.ticket_ok(&t[1..]));
        let mut bad = t.clone().into_bytes();
        bad[0] ^= 1;
        assert!(!s.ticket_ok(std::str::from_utf8(&bad).unwrap()));
    }
}
