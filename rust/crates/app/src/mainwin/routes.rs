//! 메인 창 · 연결 방식: 이름, 쓸 수 있는지(이 기기 환경 + 응답 확인), 추천 (연결 기록을 바탕으로)

use super::*;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use viewer::store::{Kind, Method, Stats};

/// 연결 방식 이름
pub(super) fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::ThisPc => tr("이 PC", "This PC"),
        Kind::Lan => tr("같은 네트워크", "Same network"),
        Kind::Tailscale => "Tailscale",
        Kind::Internet => tr("주소 (인터넷)", "Address (internet)"),
        Kind::IdDirect => tr("들락 ID · 직접 연결", "Deullak ID · direct"),
        Kind::IdRelay => tr("들락 ID · 중계", "Deullak ID · relay"),
    }
}

/// 연결 방식 옆에 붙는 주소: "192.168.0.2:8443" / "ID 123 456 789"
pub(super) fn method_addr(m: &Method) -> String {
    match m.url.strip_prefix("relay://") {
        Some(id) => format!("ID {}", relay::proto::format_id(id)),
        None => store::pin_key(&m.url),
    }
}

/// 연결 기록의 실제 길 (store::Stats.path, 원격 화면 창이 남김)
pub(super) fn path_name(code: &str) -> &'static str {
    match code {
        "p2p" => tr("직접(P2P)", "direct (P2P)"),
        "relay" => tr("중계", "relay"),
        _ => "",
    }
}

/// 주소로 닿는지 확인한 결과 (TCP 연결 + 인증서 지문)
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Reach {
    /// 응답함 (TCP 연결까지 걸린 ms, 자체 서명 인증서면 그 지문 — 같은 주소에 다른 PC가 있는지 가리려고:
    /// 집과 회사 PC가 둘 다 192.168.0.5일 수 있다)
    Ok(u32, Option<[u8; 32]>),
    NoAnswer,
}

/// 이 기기의 연결 환경
#[derive(Clone, Debug, Default)]
pub(super) struct Env {
    /// 들락 중계 서버를 설정했는지 (설정 탭)
    pub relay_set: bool,
    /// Tailscale이 켜져 있는지 (100.64.0.0/10 주소가 있는 어댑터)
    pub tailscale_up: bool,
    /// 같은 네트워크(LAN) 쪽 내 주소들
    pub lan: Vec<Ipv4Addr>,
}

/// 연결 방식을 지금 쓸 수 있는지
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Avail {
    Ok,
    /// 고를 수는 있지만 안 될 것 같음 (이유)
    Warn(&'static str),
    /// 이 기기에 준비가 안 돼 고를 수 없음 (이유)
    Off(&'static str),
}

/// pin: 그 컴퓨터의 인증서 지문 (hex, 모르면 빈 글)
pub(super) fn avail(m: &Method, env: &Env, reach: Option<Reach>, pin: &str) -> Avail {
    let no_answer = reach == Some(Reach::NoAnswer);
    let warn = || Avail::Warn(tr("응답 없음", "no response"));
    if let Some(Reach::Ok(_, Some(fp))) = reach {
        let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
        if !pin.is_empty() && hex != pin {
            // 막지는 않는다 (호스트를 다시 설치해 인증서가 바뀐 것일 수도 — 연결하면 인증서 확인 창이 나옴)
            return Avail::Warn(tr("다른 PC가 응답 (인증서가 다름)", "another PC answers (different certificate)"));
        }
    }
    match m.kind() {
        Kind::IdDirect | Kind::IdRelay if !env.relay_set => Avail::Off(tr("중계 서버 설정 필요", "needs a relay server")),
        Kind::IdDirect | Kind::IdRelay => Avail::Ok,
        Kind::Tailscale if !env.tailscale_up => Avail::Off(tr("Tailscale 꺼져 있음", "Tailscale is off")),
        Kind::Lan if no_answer => match url_ipv4(&m.url) {
            // 응답도 없고 내 네트워크 대역도 아니면 다른 곳(집·회사)의 주소
            Some(ip) if !same_subnet(ip, &env.lan) => Avail::Off(tr("같은 네트워크 아님", "not on the same network")),
            _ => warn(),
        },
        _ if no_answer => warn(),
        _ => Avail::Ok,
    }
}

/// 주소의 IPv4 (이름 주소면 None)
fn url_ipv4(url: &str) -> Option<Ipv4Addr> {
    viewer::tls_host(url).parse().ok()
}

/// 내 LAN 주소 중 하나와 앞 세 자리(/24)가 같은지 (집 공유기는 거의 /24)
fn same_subnet(ip: Ipv4Addr, lan: &[Ipv4Addr]) -> bool {
    lan.iter().any(|l| l.octets()[..3] == ip.octets()[..3])
}

/// 추천 점수 (작을수록 좋음, 대략 ms): 연결 기록의 지연 → 없으면 응답 시간 → 없으면 종류별 기본값,
/// 실패가 많거나 마지막이 실패면 뒤로, 응답 없음이면 더 뒤로. 쓸 수 없으면 None
pub(super) fn score(m: &Method, st: &Stats, av: &Avail, reach: Option<Reach>) -> Option<f64> {
    if matches!(av, Avail::Off(_)) {
        return None;
    }
    let kind = m.kind();
    let mut est = if st.rtt > 0 {
        st.rtt as f64
    } else if let (Some(Reach::Ok(ms, _)), false) = (reach, matches!(kind, Kind::IdDirect | Kind::IdRelay)) {
        ms as f64 + 2.0
    } else {
        match kind {
            Kind::ThisPc => 1.0,
            Kind::Lan => 5.0,
            Kind::Tailscale => 40.0,
            Kind::IdDirect | Kind::Internet => 60.0,
            Kind::IdRelay => 120.0,
        }
    };
    let tries = st.ok + st.fail;
    if tries > 0 {
        est *= 1.0 + 2.0 * st.fail as f64 / tries as f64;
    }
    if st.last_fail > st.last_ok {
        est += 150.0;
    }
    if matches!(av, Avail::Warn(_)) {
        est += 400.0;
    }
    Some(est)
}

/// 이 컴퓨터의 추천 연결 방식 (쓸 수 있는 것 중 점수가 가장 좋은 것, 같으면 목록 앞쪽)
pub(super) fn recommend(h: &HostEntry, env: &Env, reach: &HashMap<String, Reach>) -> Option<Method> {
    let mut best: Option<(f64, Method)> = None;
    for m in h.methods() {
        let r = reach.get(&m.url).copied();
        if let Some(s) = score(&m, &h.stats(&m), &avail(&m, env, r, &h.pin), r) {
            if best.as_ref().is_none_or(|(b, _)| s < *b) {
                best = Some((s, m));
            }
        }
    }
    best.map(|(_, m)| m)
}

/// 이 기기 환경과 주소들의 응답을 확인한다 (막히는 함수 — 스레드에서): 주소마다 TCP 연결 1초
pub(super) fn check(urls: Vec<String>, relay_set: bool) -> (Env, Vec<(String, Reach)>) {
    let addrs = host::addrs::local_ipv4s();
    let env = Env {
        relay_set,
        tailscale_up: addrs.iter().any(|a| a.tailscale),
        lan: addrs.iter().filter(|a| !a.tailscale).map(|a| a.ip).collect(),
    };
    let handles: Vec<_> = urls
        .into_iter()
        .filter(|u| !u.starts_with("relay://"))
        .map(|u| std::thread::spawn(move || {
            let r = tcp_probe(&u);
            (u, r)
        }))
        .collect();
    let res = handles.into_iter().filter_map(|h| h.join().ok()).collect();
    (env, res)
}

fn tcp_probe(url: &str) -> Reach {
    use std::net::ToSocketAddrs;
    let hostport = store::pin_key(url);
    let has_port = match hostport.strip_prefix('[') {
        Some(r) => r.contains("]:"),
        None => hostport.matches(':').count() == 1,
    };
    let addr = if has_port { hostport } else { format!("{hostport}:443") };
    let Ok(list) = addr.to_socket_addrs() else { return Reach::NoAnswer };
    for sa in list {
        let t = Instant::now();
        if std::net::TcpStream::connect_timeout(&sa, Duration::from_millis(1000)).is_ok() {
            let ms = t.elapsed().as_millis().max(1) as u32;
            // 응답하면 인증서 지문도 (호스트는 TLS를 끝까지 하지 않은 연결을 로그에 남기지 않는다)
            let fp = match viewer::probe_tls(url) {
                Ok(Err(fp)) => Some(fp),
                _ => None,
            };
            return Reach::Ok(ms, fp);
        }
    }
    Reach::NoAnswer
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer::store::Route;

    fn m(url: &str, relay_only: bool) -> Method {
        Method { url: url.into(), relay_only }
    }

    fn env() -> Env {
        Env { relay_set: true, tailscale_up: true, lan: vec!["192.168.0.10".parse().unwrap()] }
    }

    #[test]
    fn availability() {
        let e = env();
        assert_eq!(avail(&m("relay://123456789", false), &Env { relay_set: false, ..e.clone() }, None, ""), Avail::Off(tr("중계 서버 설정 필요", "needs a relay server")));
        assert_eq!(avail(&m("https://100.101.102.103:8443", false), &Env { tailscale_up: false, ..e.clone() }, None, ""), Avail::Off(tr("Tailscale 꺼져 있음", "Tailscale is off")));
        // 같은 대역인데 응답 없음 → 고를 수는 있음, 다른 대역 + 응답 없음 → 고를 수 없음
        assert!(matches!(avail(&m("https://192.168.0.5:8443", false), &e, Some(Reach::NoAnswer), ""), Avail::Warn(_)));
        assert!(matches!(avail(&m("https://192.168.1.5:8443", false), &e, Some(Reach::NoAnswer), ""), Avail::Off(_)));
        assert_eq!(avail(&m("https://192.168.1.5:8443", false), &e, None, ""), Avail::Ok);
        assert_eq!(avail(&m("https://192.168.0.5:8443", false), &e, Some(Reach::Ok(3, None)), ""), Avail::Ok);
        assert!(matches!(avail(&m("https://home.example.com:8443", false), &e, Some(Reach::NoAnswer), ""), Avail::Warn(_)));
        // 같은 주소에 다른 PC (지문이 다름) → 주의, 같은 지문이면 그대로
        let fp = Some(Reach::Ok(2, Some([0xab; 32])));
        assert!(matches!(avail(&m("https://192.168.0.5:8443", false), &e, fp, "cd"), Avail::Warn(_)));
        assert_eq!(avail(&m("https://192.168.0.5:8443", false), &e, fp, &"ab".repeat(32)), Avail::Ok);
    }

    #[test]
    fn recommendation_follows_reach_and_history() {
        let mut h = HostEntry {
            id: "a".into(),
            url: "relay://123456789".into(),
            routes: vec![
                Route { url: "relay://123456789".into(), ..Default::default() },
                Route { url: "https://192.168.0.5:8443".into(), ..Default::default() },
                Route { url: "https://100.101.102.103:8443".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let e = env();
        let mut reach = HashMap::new();
        // 기록이 없으면: 같은 네트워크가 응답하면 그것
        reach.insert("https://192.168.0.5:8443".to_string(), Reach::Ok(3, None));
        reach.insert("https://100.101.102.103:8443".to_string(), Reach::Ok(30, None));
        assert_eq!(recommend(&h, &e, &reach).unwrap().url, "https://192.168.0.5:8443");
        // 밖에 나가서 같은 네트워크가 응답 없음 + 다른 대역 → Tailscale
        let away = Env { lan: vec!["10.0.0.3".parse().unwrap()], ..e.clone() };
        reach.insert("https://192.168.0.5:8443".to_string(), Reach::NoAnswer);
        assert_eq!(recommend(&h, &away, &reach).unwrap().url, "https://100.101.102.103:8443");
        // Tailscale도 꺼져 있으면 → 들락 ID 직접 연결
        let away2 = Env { tailscale_up: false, ..away.clone() };
        assert_eq!(recommend(&h, &away2, &reach).unwrap(), m("relay://123456789", false));
        // 직접 연결이 늘 실패해 왔고 중계는 잘 됐으면 → 중계
        h.routes[0].st = Stats { ok: 1, fail: 4, rtt: 90, last_ok: 10, last_fail: 20, ..Default::default() };
        h.routes[0].st_relay = Stats { ok: 5, rtt: 85, last_ok: 30, ..Default::default() };
        assert_eq!(recommend(&h, &away2, &reach).unwrap(), m("relay://123456789", true));
        // 중계 서버 설정이 없고 다른 것도 안 되면 추천 없음
        let none = Env { relay_set: false, ..away2 };
        assert_eq!(recommend(&h, &none, &reach), None);
    }
}
