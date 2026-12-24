//! 다른 PC 대신 깨우기 (/wake): 보기 앱이 집 밖에 있을 때, 집에 켜져 있는 이 PC가 깨우기 신호를 대신 보낸다.
//!
//! 1. {"t":"auth","token","for":"wake"} → {"t":"wake_ready"} 또는 {"t":"auth_fail","reason"}
//!    - "bad": 토큰이 틀리거나 끝남 (원격 화면의 비밀번호와 같은 5번 잠금에 센다). 비밀번호로 온 것은 보지도 세지도 않고 거절
//!    - "locked": 잠김, "busy": 로그인한 깨우기 연결이 너무 많음
//! 2. {"t":"wake","mac","ip","prefix"} → {"t":"wake_sent"} 또는 {"t":"wake_fail","reason"} (이유는 Fail)
//!
//! 지금 보고 있는 접속(app.active)은 읽지도 바꾸지도 않는다. 나가는 신호는 늘 이 PC 카드의 사설 네트워크 방송 주소로,
//! UDP 9번, 102바이트. MAC, IP, 토큰은 로그에 쓰지 않고, 로그인하지 않은 연결은 아무것도 쓰지 않는다.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};

use crate::addrs::WolAdapter;
use crate::auth::Auth;
use crate::server::App;
use crate::wol::{DEFAULT_GAP, DEFAULT_REPEATS, Mac, SendTarget, plan_targets_near, send_magic_to};

/// 받는 메시지의 최대 크기
pub const MAX_MESSAGE: usize = 4 << 10;
/// 첫 메시지(로그인)를 기다리는 시간, 연결 하나를 열어 두는 시간
const FIRST_WAIT: Duration = Duration::from_secs(10);
const LIFE: Duration = Duration::from_secs(90);
/// 연결 하나에서 받는 부탁 수
const MAX_ASKS: usize = 8;
/// 동시에 열어 두는 연결 수: 로그인하기 전에는 주소마다, 로그인한 다음에는 모두 합쳐서.
/// 로그인하기 전의 것을 모두 합친 상한은 두지 않는다: 주소가 많은 사람이 그것을 채우면 진짜 부탁이 막히고,
/// 같은 사람이 상한이 없는 /ws로 연결을 열 수 있어 이 PC를 더 지켜 주지도 않는다 (하나는 10초, 4KB까지)
const SEATS_PER_IP: usize = 4;
const SEATS_LOGGED_IN: usize = 8;
/// 같은 MAC은 이 시간에 한 번, 모두 합쳐 1분에 이만큼 (연결을 여러 개 열어도 같이 센다)
const SAME_MAC_GAP: Duration = Duration::from_secs(5);
const WINDOW: Duration = Duration::from_secs(60);
const MAX_PER_WINDOW: usize = 20;
/// 신호를 보내는 UDP 포트
const PORT: u16 = 9;

/// 깨우지 못한 이유
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fail {
    /// 부탁의 모양이 틀림 (ip·prefix가 없거나 사설 네트워크가 아닌 것도)
    BadRequest,
    BadMac,
    /// 그 PC와 같은 네트워크에 있는 카드가 이 PC에 없음
    NoCard,
    /// 이 MAC에는 방금 보냈음
    Recent,
    /// 모두 합쳐 너무 자주
    Busy,
    /// 보내지 못함
    Send,
}

impl Fail {
    fn code(self) -> &'static str {
        match self {
            Fail::BadRequest => "bad_request",
            Fail::BadMac => "bad_mac",
            Fail::NoCard => "no_card",
            Fail::Recent => "recent",
            Fail::Busy => "busy",
            Fail::Send => "send",
        }
    }
}

type Seats = Arc<Mutex<HashMap<Option<IpAddr>, usize>>>;

/// 호스트 하나의 깨우기 상태 (모든 연결이 같이 쓴다)
#[derive(Default)]
pub struct Wake {
    /// 열어 둔 연결 수: 로그인하기 전에는 주소마다, 로그인한 다음에는 None에
    seats: Seats,
    /// 지난 1분 동안 보낸 것
    sent: Mutex<Vec<(Instant, Mac)>>,
}

/// 연결 하나의 자리. 없어지면 비운다
pub struct Seat {
    seats: Seats,
    key: Option<IpAddr>,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut s = self.seats.lock().unwrap();
        if let Some(n) = s.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                s.remove(&self.key);
            }
        }
    }
}

impl Wake {
    /// 로그인하기 전의 자리. 이 주소에서 이미 많이 열어 두었으면 None
    pub fn seat(&self, ip: IpAddr) -> Option<Seat> {
        self.take_seat(Some(ip), SEATS_PER_IP)
    }

    fn take_seat(&self, key: Option<IpAddr>, max: usize) -> Option<Seat> {
        let mut s = self.seats.lock().unwrap();
        let n = s.get(&key).copied().unwrap_or(0);
        if n >= max {
            return None;
        }
        s.insert(key, n + 1);
        Some(Seat { seats: self.seats.clone(), key })
    }

    /// 부탁 하나: 모양을 보고, 이 PC의 카드 가운데 그 PC와 같은 네트워크에 있는 것으로 보낸다
    fn ask(
        &self,
        m: &Value,
        cards: impl FnOnce() -> Vec<WolAdapter>,
        send: impl FnOnce(Mac, &[SendTarget], u16) -> bool,
        now: Instant,
    ) -> Result<(), Fail> {
        if m["t"] != "wake" {
            return Err(Fail::BadRequest);
        }
        let mac = m["mac"].as_str().and_then(|s| Mac::parse(s).ok()).ok_or(Fail::BadMac)?;
        let ip = m["ip"].as_str().and_then(|s| s.parse::<Ipv4Addr>().ok()).ok_or(Fail::BadRequest)?;
        let prefix = m["prefix"].as_u64().and_then(|p| u8::try_from(p).ok()).ok_or(Fail::BadRequest)?;
        if crate::wol::lan_broadcast(ip, prefix).is_none() {
            return Err(Fail::BadRequest);
        }
        let targets = plan_targets_near(&cards(), ip, prefix);
        if targets.is_empty() {
            return Err(Fail::NoCard);
        }
        self.count(mac, now)?;
        if !send(mac, &targets, PORT) {
            // 보내지 못한 것은 세지 않는다 (바로 다시 부탁할 수 있게)
            self.sent.lock().unwrap().retain(|e| *e != (now, mac));
            return Err(Fail::Send);
        }
        Ok(())
    }

    fn count(&self, mac: Mac, now: Instant) -> Result<(), Fail> {
        let mut sent = self.sent.lock().unwrap();
        sent.retain(|(at, _)| now.duration_since(*at) < WINDOW);
        if sent.iter().any(|(at, m)| *m == mac && now.duration_since(*at) < SAME_MAC_GAP) {
            return Err(Fail::Recent);
        }
        if sent.len() >= MAX_PER_WINDOW {
            return Err(Fail::Busy);
        }
        sent.push((now, mac));
        Ok(())
    }
}

/// 토큰을 보고, 틀리면 바로 센다. 잠금을 쥔 채 부르므로 연결을 여러 개 열어도 5번을 넘겨 해 볼 수 없다.
/// 맞아도 틀린 기록을 지우지 않는다 (원격 화면에 비밀번호로 로그인할 때만 지운다)
fn login(auth: &mut Auth, first: &Value, ip: &str) -> Result<(), &'static str> {
    if !first["pw"].is_null() {
        return Err("bad");
    }
    if auth.locked(ip) {
        return Err("locked");
    }
    if !auth.token_ok(first["token"].as_str().unwrap_or("")) {
        auth.failed(ip);
        return Err("bad");
    }
    Ok(())
}

/// 연결 하나 (seat: 로그인하기 전의 자리)
pub async fn run(sock: WebSocket, seat: Seat, ip: IpAddr, app: Arc<App>) {
    let _ = tokio::time::timeout(net::life(app.cfg.port), talk(sock, seat, ip, app)).await;
}

async fn talk(sock: WebSocket, seat: Seat, ip: IpAddr, app: Arc<App>) {
    let (mut tx, mut rx) = sock.split();
    let Ok(Some(first)) = tokio::time::timeout(FIRST_WAIT, next_json(&mut rx)).await else { return };
    if first["t"] != "auth" || first["for"] != "wake" {
        return;
    }
    let ok = login(&mut app.auth.lock().unwrap(), &first, &ip.to_string());
    let ok = ok.and_then(|_| app.wake.take_seat(None, SEATS_LOGGED_IN).ok_or("busy"));
    let _logged_in = match ok {
        Ok(s) => s,
        Err(reason) => {
            if reason == "bad" {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let _ = tx.send(text(json!({"t": "auth_fail", "reason": reason}))).await;
            return crate::session::close_gracefully(tx, rx).await;
        }
    };
    drop(seat);
    if tx.send(text(json!({"t": "wake_ready"}))).await.is_err() {
        return;
    }
    for _ in 0..MAX_ASKS {
        let Some(m) = next_json(&mut rx).await else { return };
        let a = app.clone();
        let r = tokio::task::spawn_blocking(move || a.wake.ask(&m, net::cards, net::send, Instant::now())).await;
        let answer = match r.unwrap_or(Err(Fail::Send)) {
            Ok(()) => {
                info!("깨우기 부탁: 신호를 보냄");
                json!({"t": "wake_sent"})
            }
            Err(e) => {
                warn!("깨우기 부탁: 보내지 않음 ({})", e.code());
                json!({"t": "wake_fail", "reason": e.code()})
            }
        };
        if tx.send(text(answer)).await.is_err() {
            return;
        }
    }
    crate::session::close_gracefully(tx, rx).await;
}

fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

/// 다음 글 메시지 (JSON이 아니면 Null). 닫히거나 다른 것이 오면 None
async fn next_json(rx: &mut SplitStream<WebSocket>) -> Option<Value> {
    loop {
        match rx.next().await? {
            Ok(Message::Text(t)) => return Some(serde_json::from_str(t.as_str()).unwrap_or(Value::Null)),
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            _ => return None,
        }
    }
}

fn transmit(mac: Mac, targets: &[SendTarget], port: u16) -> bool {
    send_magic_to(mac, targets, &[port], DEFAULT_REPEATS, DEFAULT_GAP, viewer::lang::Lang::Ko).is_ok()
}

#[cfg(not(any(test, feature = "test-gpu")))]
mod net {
    pub(super) use super::transmit as send;
    pub(super) use crate::addrs::wol_adapters as cards;

    pub(super) fn life(_port: u16) -> std::time::Duration {
        super::LIFE
    }
}

/// 시험에서는 지어낸 카드를 쓰고, 보내라고 한 것을 적어 두고, 신호는 127.0.0.1로만 보낸다 (진짜 네트워크로는 나갈 수 없음)
#[cfg(any(test, feature = "test-gpu"))]
pub mod net {
    use super::*;

    pub type Sent = (Mac, Vec<SendTarget>, u16);

    static CARDS: Mutex<Vec<WolAdapter>> = Mutex::new(Vec::new());
    /// 신호를 받을 127.0.0.1의 포트
    static TO: Mutex<u16> = Mutex::new(0);
    static SENT: Mutex<Vec<Sent>> = Mutex::new(Vec::new());
    /// 연결을 열어 두는 시간을 줄인 호스트 (포트)
    static LIVES: Mutex<Vec<(u16, Duration)>> = Mutex::new(Vec::new());

    pub fn set_life(port: u16, life: Duration) {
        LIVES.lock().unwrap().push((port, life));
    }

    pub(super) fn life(port: u16) -> Duration {
        LIVES.lock().unwrap().iter().find(|l| l.0 == port).map_or(LIFE, |l| l.1)
    }

    pub fn set(cards: Vec<WolAdapter>, to: u16) {
        *CARDS.lock().unwrap() = cards;
        *TO.lock().unwrap() = to;
    }

    /// 이 MAC으로 보내라고 한 것들
    pub fn sent(mac: Mac) -> Vec<Sent> {
        SENT.lock().unwrap().iter().filter(|s| s.0 == mac).cloned().collect()
    }

    pub(super) fn cards() -> Vec<WolAdapter> {
        CARDS.lock().unwrap().clone()
    }

    pub(super) fn send(mac: Mac, targets: &[SendTarget], port: u16) -> bool {
        SENT.lock().unwrap().push((mac, targets.to_vec(), port));
        let here = SendTarget { bind_ip: Ipv4Addr::LOCALHOST, dest_ip: Ipv4Addr::LOCALHOST };
        transmit(mac, &vec![here; targets.len()], *TO.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addrs::NicKind;

    fn card(tail: u8, ip: [u8; 4], prefix: u8) -> WolAdapter {
        let mac = Mac::from_octets([0x02, 0, 0, 0, 0, tail]).unwrap();
        WolAdapter { mac, ip: ip.into(), prefix, kind: NicKind::Eth, name: String::new() }
    }

    fn cards() -> Vec<WolAdapter> {
        vec![card(1, [192, 168, 77, 20], 24), card(2, [10, 9, 0, 20], 16), card(3, [192, 168, 77, 21], 24)]
    }

    fn wake(mac: &str, ip: &str, prefix: u32) -> Value {
        json!({"t": "wake", "mac": mac, "ip": ip, "prefix": prefix})
    }

    const A: &str = "02:AA:BB:CC:DD:01";

    #[test]
    fn signal_goes_only_to_this_pcs_own_broadcast_address() {
        let to = |ip: &str, prefix| {
            let mut out = None;
            let r = Wake::default().ask(&wake(A, ip, prefix), cards, |m, t, p| out.insert((m, t.to_vec(), p)).2 == PORT, Instant::now());
            r.map(|_| {
                let (mac, t, port) = out.unwrap();
                assert_eq!((mac, port), (Mac::parse(A).unwrap(), 9));
                t.iter().map(|t| (t.bind_ip.to_string(), t.dest_ip.to_string())).collect::<Vec<_>>()
            })
        };
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        // 같은 네트워크에 있는 카드마다, 주소는 받은 것이 아니라 카드의 것으로
        let both = vec![s("192.168.77.20", "192.168.77.255"), s("192.168.77.21", "192.168.77.255")];
        assert_eq!(to("192.168.77.10", 24), Ok(both));
        assert_eq!(to("10.9.0.7", 16), Ok(vec![s("10.9.0.20", "10.9.255.255")]));
        // 서로 다르게 알고 있어도 보내는 곳은 카드의 방송 주소
        assert_eq!(to("10.9.0.7", 24), Ok(vec![s("10.9.0.20", "10.9.255.255")]));
        // 한쪽에서 보면 다른 네트워크
        assert_eq!(to("10.9.5.7", 24), Err(Fail::NoCard));
        assert_eq!(to("192.168.78.10", 16), Err(Fail::NoCard));
        assert_eq!(to("172.16.0.5", 24), Err(Fail::NoCard));
        // 사설 네트워크가 아니거나 방송 주소가 없는 것
        for (ip, prefix) in [("8.8.8.8", 24), ("127.0.0.1", 8), ("100.64.0.1", 24), ("255.255.255.255", 24), ("::1", 24), ("", 24)] {
            assert_eq!(to(ip, prefix), Err(Fail::BadRequest), "{ip}");
        }
        for prefix in [0, 8, 31, 32, 33, 280] {
            assert_eq!(to("192.168.77.10", prefix), Err(Fail::BadRequest), "/{prefix}");
        }
    }

    #[test]
    fn malformed_requests_are_refused_before_anything_is_sent() {
        let w = Wake::default();
        let ask = |m: Value| w.ask(&m, cards, |_, _, _| panic!("보내면 안 됨"), Instant::now());
        for mac in ["", "00:00:00:00:00:00", "FF:FF:FF:FF:FF:FF", "01:00:5E:00:00:01", "02:AA:BB:CC:DD", "02:AA:BB:CC:DD:01:02"] {
            assert_eq!(ask(wake(mac, "192.168.77.10", 24)), Err(Fail::BadMac), "{mac}");
        }
        assert_eq!(ask(json!({"t": "wake", "ip": "192.168.77.10", "prefix": 24})), Err(Fail::BadMac));
        assert_eq!(ask(json!({"t": "wake", "mac": A, "prefix": 24})), Err(Fail::BadRequest));
        assert_eq!(ask(json!({"t": "wake", "mac": A, "ip": "192.168.77.10"})), Err(Fail::BadRequest));
        assert_eq!(ask(json!({"t": "start", "mac": A, "ip": "192.168.77.10", "prefix": 24})), Err(Fail::BadRequest));
        assert_eq!(ask(Value::Null), Err(Fail::BadRequest));
        assert!(w.sent.lock().unwrap().is_empty());
    }

    #[test]
    fn limits_count_all_connections_together() {
        let (w, t0) = (Wake::default(), Instant::now());
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let ask = |mac: &str, t, ok| w.ask(&wake(mac, "192.168.77.10", 24), cards, |_, _, _| ok, t);
        assert_eq!(ask(A, at(0.0), true), Ok(()));
        // 적는 방법이 달라도 같은 MAC
        assert_eq!(ask("02-aa-bb-cc-dd-01", at(4.9), true), Err(Fail::Recent));
        assert_eq!(ask(A, at(5.0), true), Ok(()));
        // 보내지 못한 것은 세지 않는다
        assert_eq!(ask("02:AA:BB:CC:DD:02", at(6.0), false), Err(Fail::Send));
        assert_eq!(ask("02:AA:BB:CC:DD:02", at(6.0), true), Ok(()));
        for i in 3..MAX_PER_WINDOW {
            assert_eq!(ask(&format!("02:AA:BB:CC:EE:{i:02X}"), at(7.0), true), Ok(()), "{i}");
        }
        assert_eq!(ask("02:AA:BB:CC:DD:FF", at(8.0), true), Err(Fail::Busy));
        // 1분이 지난 것부터 빠진다
        assert_eq!(ask("02:AA:BB:CC:DD:FF", at(59.9), true), Err(Fail::Busy));
        assert_eq!(ask("02:AA:BB:CC:DD:FF", at(60.0), true), Ok(()));
        assert_eq!(ask("02:AA:BB:CC:DD:FE", at(60.0), true), Err(Fail::Busy));
    }

    #[test]
    fn seats_are_per_address_before_login_and_shared_after() {
        let w = Wake::default();
        let (a, b): (IpAddr, IpAddr) = ("203.0.113.1".parse().unwrap(), "203.0.113.2".parse().unwrap());
        let mut held: Vec<Seat> = (0..SEATS_PER_IP).map(|_| w.seat(a).unwrap()).collect();
        assert!(w.seat(a).is_none());
        // 다른 주소와 로그인한 사람은 막지 않는다
        assert!(w.seat(b).is_some());
        let logged_in: Vec<Seat> = (0..SEATS_LOGGED_IN).map(|_| w.take_seat(None, SEATS_LOGGED_IN).unwrap()).collect();
        assert!(w.take_seat(None, SEATS_LOGGED_IN).is_none());
        held.pop();
        assert!(w.seat(a).is_some());
        drop((held, logged_in));
        assert!(w.seats.lock().unwrap().is_empty());
    }

    #[test]
    fn wrong_tokens_share_the_lock_and_passwords_are_not_looked_at() {
        let mut auth = Auth::default();
        let tok = auth.issue("x");
        let t = |v: Value| json!({"t": "auth", "for": "wake", "token": v});
        assert_eq!(login(&mut auth, &t(json!(tok)), "a"), Ok(()));
        for _ in 0..9 {
            // 비밀번호가 있으면 토큰이 맞아도 거절하고, 세지 않는다
            assert_eq!(login(&mut auth, &json!({"pw": "p", "token": tok}), "a"), Err("bad"));
        }
        assert_eq!(login(&mut auth, &t(json!("wrong")), "a"), Err("bad"));
        assert_eq!(login(&mut auth, &t(Value::Null), "a"), Err("bad"));
        // 맞는 토큰은 틀린 기록을 지우지 않는다
        assert_eq!(login(&mut auth, &t(json!(tok)), "a"), Ok(()));
        for v in [json!(""), json!(7), json!("wrong")] {
            assert_eq!(login(&mut auth, &t(v), "a"), Err("bad"));
        }
        assert_eq!(login(&mut auth, &t(json!(tok)), "a"), Err("locked"));
        assert!(auth.locked("a"), "원격 화면 로그인도 같이 잠긴다");
        assert_eq!(login(&mut auth, &t(json!(tok)), "b"), Ok(()));
    }
}
