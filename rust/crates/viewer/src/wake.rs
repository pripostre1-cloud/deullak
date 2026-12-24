//! 켜져 있는 다른 PC에 깨우기를 부탁한다 (받는 쪽은 host/src/wake.rs). 메인 창이 스레드에서 부른다.
//!
//! 전용 주소 /wake로만 붙고, 안 되면 /ws로 다시 해 보지 않는다 (/ws에 로그인하면 지금 보고 있는 사람이 끊긴다).
//! 직접 붙든 중계를 거치든 저장된 지문의 인증서일 때만 요청과 토큰을 보낸다. 오류에는 주소도 토큰도 넣지 않는다.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::net::{self, Tls, UpgradeError, Ws};
use crate::store::WolEntry;

/// 부탁이나 확인 한 번에 걸리는 최대 시간 (중계 서버의 답은 8초까지 기다린다)
const LIMIT: Duration = Duration::from_secs(15);

/// 부탁받을 PC
#[derive(Clone)]
pub struct Helper {
    /// https://주소:포트 또는 relay://ID
    pub url: String,
    pub pin: [u8; 32],
    pub token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskError {
    /// 저장된 로그인이 끝남
    Login,
    /// 여러 번 틀려서 로그인이 잠김
    Locked,
    /// /wake가 없는 예전 버전
    Old,
    /// 깨울 PC와 같은 네트워크에 있지 않음
    NoCard,
    /// 부탁이 너무 많음
    Busy,
    /// 신호를 보내지 못함
    Send,
    /// 인증서가 저장된 것과 다름
    Cert,
    /// 닿지 않거나 도중에 끊김, 시간 초과, 취소
    Connect,
}

/// 이 카드들로 깨우기 신호를 보내 달라고 한다 (막히는 함수). 하나라도 보냈으면 Ok.
/// 방금 보낸 카드라고 하면 그것도 보낸 것으로 친다
pub fn ask(helper: &Helper, relay: &str, cards: &[WolEntry], cancel: &AtomicBool) -> Result<(), AskError> {
    if !helper.url.starts_with("https://") && !net::is_relay(&helper.url) {
        return Err(AskError::Connect);
    }
    run(cancel, talk(helper, relay, cards)).unwrap_or(Err(AskError::Connect))
}

/// 이 스레드에서 끝까지 돌린다. 취소하거나 LIMIT이 지나면 하던 것을 버리고(소켓도 닫힘) None
fn run<T>(cancel: &AtomicBool, work: impl Future<Output = T>) -> Option<T> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    let r = rt.block_on(async {
        let cancelled = async {
            while !cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            biased;
            _ = cancelled => None,
            r = work => Some(r),
            _ = tokio::time::sleep(LIMIT) => None,
        }
    });
    // 이름으로 주소를 찾는 중이면 기다리지 않는다
    rt.shutdown_background();
    r
}

async fn talk(helper: &Helper, relay: &str, cards: &[WolEntry]) -> Result<(), AskError> {
    let tcp = net::dial_async(&helper.url, relay).await.ok_or(AskError::Connect)?;
    let mut ws = net::upgrade(&helper.url, &Tls::Pin(helper.pin), "/wake", tcp).await.map_err(|e| match e {
        UpgradeError::Http(404, _) => AskError::Old,
        UpgradeError::Http(503, _) => AskError::Busy,
        UpgradeError::Cert => AskError::Cert,
        _ => AskError::Connect,
    })?;
    let v = say(&mut ws, json!({"t": "auth", "token": helper.token, "for": "wake"})).await?;
    match (v["t"].as_str(), v["reason"].as_str()) {
        (Some("wake_ready"), _) => {}
        (Some("auth_fail"), Some("bad")) => return Err(AskError::Login),
        (Some("auth_fail"), Some("locked")) => return Err(AskError::Locked),
        (Some("auth_fail"), _) => return Err(AskError::Busy),
        _ => return Err(AskError::Connect),
    }
    let mut out = Err(AskError::NoCard);
    for c in cards {
        let r = say(&mut ws, json!({"t": "wake", "mac": c.mac, "ip": c.ip, "prefix": c.prefix})).await.and_then(|v| {
            match (v["t"].as_str(), v["reason"].as_str()) {
                (Some("wake_sent"), _) | (Some("wake_fail"), Some("recent")) => Ok(()),
                (Some("wake_fail"), Some("no_card")) => Err(AskError::NoCard),
                (Some("wake_fail"), Some("busy")) => Err(AskError::Busy),
                (Some("wake_fail"), _) => Err(AskError::Send),
                _ => Err(AskError::Connect),
            }
        });
        if out.is_err() && r != Err(AskError::NoCard) {
            out = r;
        }
        if r == Err(AskError::Connect) {
            return out;
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), ws.close(None)).await;
    out
}

/// 하나를 보내고 답을 받는다
async fn say(ws: &mut Ws, v: Value) -> Result<Value, AskError> {
    ws.send(Message::text(v.to_string())).await.map_err(|_| AskError::Connect)?;
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).map_err(|_| AskError::Connect),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            _ => return Err(AskError::Connect),
        }
    }
}

/// 중계로 닿는지 로그인 없이 한 번만 본다 (막히는 함수) → 답한 호스트의 인증서 지문. 취소하면 바로 그만둔다
pub fn relay_answers(url: &str, relay: &str, cancel: &AtomicBool) -> Option<[u8; 32]> {
    run(cancel, net::who_answers(url, relay))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    /// 답하지 않는 곳에 부탁하거나 확인하다가 취소하면 바로 끝나고, 열어 둔 연결도 닫힌다
    #[test]
    fn cancel_closes_the_connection_at_once() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let relay = format!("{addr}#{}", relay::proto::new_key());
        let helper = |url: &str| Helper { url: url.into(), pin: [0; 32], token: "t".into() };
        let ask = |url: &str, c: &AtomicBool| assert_eq!(ask(&helper(url), &relay, &[], c), Err(AskError::Connect));
        let works: [&(dyn Fn(&AtomicBool) + Sync); 3] = [
            &|c| ask(&format!("https://{addr}"), c),
            &|c| ask("relay://123456789", c),
            &|c| assert_eq!(relay_answers("relay://123456789", &relay, c), None),
        ];
        for (i, work) in works.iter().enumerate() {
            let cancel = AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| work(&cancel));
                let (mut tcp, _) = l.accept().unwrap();
                let t0 = std::time::Instant::now();
                cancel.store(true, Ordering::Relaxed);
                let _ = tcp.read_to_end(&mut Vec::new());
                // 취소하지 않으면 8초(중계)나 15초를 기다린다
                assert!(t0.elapsed() < Duration::from_secs(6), "{i}: {:?}", t0.elapsed());
            });
            // 이미 취소했으면 붙지도 않는다
            work(&cancel);
        }
        l.set_nonblocking(true).unwrap();
        assert!(l.accept().is_err());
    }
}
