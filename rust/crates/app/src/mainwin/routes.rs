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

/// 연결 방식 하나의 실제 왕복 지연 측정 결과 (viewer::RttProbe)
pub(super) use viewer::RttProbe as Meas;

/// 주소로 닿는지 가볍게 확인한 결과 (목록 상태 점용 TCP 연결 + 인증서 지문)
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Reach {
    /// 응답함 (TCP 연결까지 걸린 ms, 자체 서명 인증서면 그 지문 — 같은 주소에 다른 PC가 있는지 가리려고:
    /// 집과 회사 PC가 둘 다 192.168.0.5일 수 있다)
    Ok(u32, Option<[u8; 32]>),
    NoAnswer,
}

/// 네트워크 변화 감지를 위한 이 기기 주소 스냅샷
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NetSig {
    pub tailscale_up: bool,
    pub lan: Vec<Ipv4Addr>,
    pub lan_subnets: Vec<(Ipv4Addr, u8)>,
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
    /// 깨우기(WoL)용 물리 LAN 카드들의 (IPv4, 서브넷 길이)
    pub lan_subnets: Vec<(Ipv4Addr, u8)>,
}

impl Env {
    /// 네트워크(내 주소 목록·Tailscale) 비교용 정규화 값
    pub(super) fn net_sig(&self) -> NetSig {
        let mut lan = self.lan.clone();
        lan.sort();
        lan.dedup();
        let mut lan_subnets = self.lan_subnets.clone();
        lan_subnets.sort();
        lan_subnets.dedup();
        NetSig { tailscale_up: self.tailscale_up, lan, lan_subnets }
    }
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

fn no_response() -> &'static str {
    tr("응답 없음", "no response")
}

/// 지금은 이 방식으로 연결되지 않음 → 목록에서 접어 둔다. 직접 연결만 안 되는 들락 ID(중계로 연결됨)와
/// 다른 인증서로 응답하는 주소(연결하면 확인 창이 나옴)는 접지 않는다
pub(super) fn dead(av: &Avail) -> bool {
    matches!(av, Avail::Off(_)) || matches!(av, Avail::Warn(why) if *why == no_response())
}

/// 같은 대역인데 응답이 없고, 그 PC가 마지막 접속 때 그 네트워크를 공용으로 보고 있다고 알렸음
pub(super) fn blocked(h: &HostEntry, m: &Method, av: &Avail) -> bool {
    m.kind() == Kind::Lan && matches!(av, Avail::Warn(why) if *why == no_response()) && h.route(&m.url).is_some_and(|r| r.public)
}

/// pin: 그 컴퓨터의 인증서 지문 (hex, 모르면 빈 글). meas(정밀 지연 측정)가 있으면 그것을 우선한다
pub(super) fn avail(m: &Method, env: &Env, meas: Option<Meas>, reach: Option<Reach>, pin: &str) -> Avail {
    let fp = match meas {
        Some(Meas::Ok { fp: Some(fp), .. }) => Some(fp),
        _ => match reach {
            Some(Reach::Ok(_, Some(fp))) => Some(fp),
            _ => None,
        },
    };
    if let Some(fp) = fp {
        let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
        if !pin.is_empty() && hex != pin {
            // 막지는 않는다 (호스트를 다시 설치해 인증서가 바뀐 것일 수도 — 연결하면 인증서 확인 창이 나옴)
            return Avail::Warn(tr("다른 PC가 응답 (인증서가 다름)", "another PC answers (different certificate)"));
        }
    }
    match m.kind() {
        Kind::IdDirect | Kind::IdRelay if !env.relay_set => return Avail::Off(tr("중계 서버 설정 필요", "needs a relay server")),
        Kind::Tailscale if !env.tailscale_up => return Avail::Off(tr("Tailscale 꺼져 있음", "Tailscale is off")),
        _ => {}
    }
    let warn = || Avail::Warn(no_response());
    if let Some(ms) = meas {
        return match ms {
            Meas::Ok { .. } => Avail::Ok,
            Meas::NoDirect => Avail::Warn(tr("직접 안 됨 (중계로 연결됨)", "direct unavailable (uses relay)")),
            Meas::NoAnswer => match m.kind() {
                Kind::Lan => match url_ipv4(&m.url) {
                    // 응답도 없고 내 네트워크 대역도 아니면 다른 곳(집·회사)의 주소
                    Some(ip) if !same_subnet(ip, &env.lan) => Avail::Off(tr("같은 네트워크 아님", "not on the same network")),
                    _ => warn(),
                },
                _ => warn(),
            },
        };
    }
    let no_answer = reach == Some(Reach::NoAnswer);
    match m.kind() {
        Kind::IdDirect | Kind::IdRelay => Avail::Ok,
        Kind::Lan if no_answer => match url_ipv4(&m.url) {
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

/// 이 PC의 물리 LAN 카드 중 하나가 저장된 깨우기 대상과 같은 사설 서브넷에 있는지 확인한다.
/// 신호도 그 카드들로만 보내므로(host::wol::plan_targets_near) 물리 카드가 없으면 VPN 주소가 같아 보여도 아니다
pub(super) fn on_same_wol_subnet(env: &Env, wol: &[viewer::store::WolEntry]) -> bool {
    wol.iter().any(|e| {
        let Ok(ip) = e.ip.parse::<Ipv4Addr>() else { return false };
        if host::wol::lan_broadcast(ip, e.prefix).is_none() {
            return false;
        }
        env.lan_subnets.iter().any(|&(lip, lpref)| {
            host::wol::lan_broadcast(lip, lpref).is_some()
                && host::wol::same_subnet(lip, ip, lpref)
                && host::wol::same_subnet(lip, ip, e.prefix)
        })
    })
}

/// 추천 점수 (작을수록 좋음, 대략 ms): 방금 잰 실제 지연 → 없으면 연결 기록 지연 → 없으면 TCP 응답 시간 →
/// 없으면 종류별 기본값. 지금 측정에 성공하면 옛 실패 감점은 빼고, 중계는 대역이 좁을 수 있어 뒤로 둔다.
pub(super) fn score(m: &Method, st: &Stats, av: &Avail, meas: Option<Meas>, reach: Option<Reach>) -> Option<f64> {
    if matches!(av, Avail::Off(_)) {
        return None;
    }
    let kind = m.kind();
    let measured_ok = match meas {
        Some(Meas::Ok { median_ms, jitter_ms, .. }) if matches!(av, Avail::Ok) => Some((median_ms, jitter_ms)),
        _ => None,
    };
    let live_tcp = matches!(reach, Some(Reach::Ok(..))) && matches!(av, Avail::Ok);
    let mut est = if let Some((rtt, jitter)) = measured_ok {
        rtt as f64 + jitter as f64 * 0.5
    } else if st.rtt > 0 {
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
    if measured_ok.is_none() {
        let tries = st.ok + st.fail;
        if tries > 0 {
            est *= 1.0 + 2.0 * st.fail as f64 / tries as f64;
        }
        // 방금 직접 닿는 것이 확인됐으면(인증서도 맞음), 예전에 다른 네트워크에서 실패한 기록 때문에 순위가 밀리지 않게
        if st.last_fail > st.last_ok && !live_tcp {
            est += 150.0;
        }
    }
    // 중계는 대역이 좁을 수 있으므로 다른 방식이 훨씬 느리거나 안 될 때만 추천
    if kind == Kind::IdRelay {
        est += 100.0;
    }
    if matches!(av, Avail::Warn(_)) {
        est += 400.0;
    }
    Some(est)
}

/// 이 컴퓨터의 추천 연결 방식 (쓸 수 있는 것 중 점수가 가장 좋은 것, 같으면 목록 앞쪽)
pub(super) fn recommend(h: &HostEntry, env: &Env, meas: Option<&HashMap<Method, Meas>>, reach: &HashMap<String, Reach>) -> Option<Method> {
    let mut best: Option<(f64, Method)> = None;
    for m in h.methods() {
        let ms = meas.and_then(|map| map.get(&m).copied());
        let r = reach.get(&m.url).copied();
        if let Some(s) = score(&m, &h.stats(&m), &avail(&m, env, ms, r, &h.pin), ms, r) {
            if best.as_ref().is_none_or(|(b, _)| s < *b) {
                best = Some((s, m));
            }
        }
    }
    best.map(|(_, m)| m)
}

/// 이 기기 환경만 확인한다 (막히는 함수 — 스레드에서)
pub(super) fn detect_env(relay_set: bool) -> Env {
    let addrs = host::addrs::local_ipv4s();
    let lan_subnets = host::addrs::wol_adapters()
        .into_iter()
        .filter(|a| host::wol::lan_broadcast(a.ip, a.prefix).is_some())
        .map(|a| (a.ip, a.prefix))
        .collect();
    Env {
        relay_set,
        tailscale_up: addrs.iter().any(|a| a.tailscale),
        lan: addrs.iter().filter(|a| !a.tailscale).map(|a| a.ip).collect(),
        lan_subnets,
    }
}

/// 이 기기 환경과 주소들의 가벼운 응답 확인 (목록 상태 점용 — 들락 ID는 하지 않음): 주소마다 TCP 연결 1초
pub(super) fn check(urls: Vec<String>, relay_set: bool) -> (Env, Vec<(String, Reach)>) {
    let env = detect_env(relay_set);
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

pub(super) fn tcp_probe(url: &str) -> Reach {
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
            // 응답하면 인증서 지문도 (호스트는 TLS를 끝까지 하지 않은 연결을 로그에 남기지 않는다).
            // 접속은 Windows가 받아 주므로 들락이 멈춰 있어도 된다 (최신 대기 모드로 자는 노트북) → 인증서까지 와야 켜진 것이다
            return match viewer::probe_tls(url) {
                Ok(Err(fp)) => Reach::Ok(ms, Some(fp)),
                Ok(Ok(_)) => Reach::Ok(ms, None),
                Err(_) => Reach::NoAnswer,
            };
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
        Env { relay_set: true, tailscale_up: true, lan: vec!["192.168.0.10".parse().unwrap()], lan_subnets: Vec::new() }
    }

    fn meas_ok(ms: u32, jitter: u32) -> Meas {
        Meas::Ok { median_ms: ms, jitter_ms: jitter, min_ms: ms, max_ms: ms + jitter, fp: None }
    }

    #[test]
    fn availability() {
        let e = env();
        assert_eq!(
            avail(&m("relay://123456789", false), &Env { relay_set: false, ..e.clone() }, None, None, ""),
            Avail::Off(tr("중계 서버 설정 필요", "needs a relay server"))
        );
        assert!(matches!(avail(&m("relay://123456789", false), &e, Some(Meas::NoAnswer), None, ""), Avail::Warn(_)));
        assert!(matches!(avail(&m("relay://123456789", false), &e, Some(Meas::NoDirect), None, ""), Avail::Warn(_)));
        assert_eq!(avail(&m("relay://123456789", true), &e, Some(meas_ok(42, 2)), None, ""), Avail::Ok);
        assert_eq!(
            avail(&m("https://100.101.102.103:8443", false), &Env { tailscale_up: false, ..e.clone() }, None, None, ""),
            Avail::Off(tr("Tailscale 꺼져 있음", "Tailscale is off"))
        );
        // 같은 대역인데 응답 없음 → 고를 수는 있음, 다른 대역 + 응답 없음 → 고를 수 없음
        assert!(matches!(avail(&m("https://192.168.0.5:8443", false), &e, None, Some(Reach::NoAnswer), ""), Avail::Warn(_)));
        assert!(matches!(avail(&m("https://192.168.1.5:8443", false), &e, None, Some(Reach::NoAnswer), ""), Avail::Off(_)));
        assert!(matches!(avail(&m("https://192.168.1.5:8443", false), &e, Some(Meas::NoAnswer), None, ""), Avail::Off(_)));
        assert_eq!(avail(&m("https://192.168.1.5:8443", false), &e, None, None, ""), Avail::Ok);
        assert_eq!(avail(&m("https://192.168.0.5:8443", false), &e, None, Some(Reach::Ok(3, None)), ""), Avail::Ok);
        assert!(matches!(avail(&m("https://home.example.com:8443", false), &e, None, Some(Reach::NoAnswer), ""), Avail::Warn(_)));
        // 같은 주소에 다른 PC (지문이 다름) → 주의, 같은 지문이면 그대로
        let fp = Some(Reach::Ok(2, Some([0xab; 32])));
        assert!(matches!(avail(&m("https://192.168.0.5:8443", false), &e, None, fp, "cd"), Avail::Warn(_)));
        assert_eq!(avail(&m("https://192.168.0.5:8443", false), &e, None, fp, &"ab".repeat(32)), Avail::Ok);
        let fp_m = Some(Meas::Ok { median_ms: 2, jitter_ms: 1, min_ms: 2, max_ms: 2, fp: Some([0xab; 32]) });
        assert!(matches!(avail(&m("https://192.168.0.5:8443", false), &e, fp_m, None, "cd"), Avail::Warn(_)));
        assert_eq!(avail(&m("https://192.168.0.5:8443", false), &e, fp_m, None, &"ab".repeat(32)), Avail::Ok);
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
        assert_eq!(recommend(&h, &e, None, &reach).unwrap().url, "https://192.168.0.5:8443");
        // 밖에 나가서 같은 네트워크가 응답 없음 + 다른 대역 → Tailscale
        let away = Env { lan: vec!["10.0.0.3".parse().unwrap()], ..e.clone() };
        reach.insert("https://192.168.0.5:8443".to_string(), Reach::NoAnswer);
        assert_eq!(recommend(&h, &away, None, &reach).unwrap().url, "https://100.101.102.103:8443");
        // Tailscale도 꺼져 있으면 → 들락 ID 직접 연결
        let away2 = Env { tailscale_up: false, ..away.clone() };
        assert_eq!(recommend(&h, &away2, None, &reach).unwrap(), m("relay://123456789", false));
        // 직접 연결이 늘 실패해 왔고 중계는 잘 됐으면 → 중계
        h.routes[0].st = Stats { ok: 1, fail: 4, rtt: 90, last_ok: 10, last_fail: 20, ..Default::default() };
        h.routes[0].st_relay = Stats { ok: 5, rtt: 85, last_ok: 30, ..Default::default() };
        assert_eq!(recommend(&h, &away2, None, &reach).unwrap(), m("relay://123456789", true));
        // 중계 서버 설정이 없고 다른 것도 안 되면 추천 없음
        let none = Env { relay_set: false, ..away2 };
        assert_eq!(recommend(&h, &none, None, &reach), None);
    }

    #[test]
    fn live_measurement_overrides_history_and_avoids_relay() {
        let mut h = HostEntry {
            id: "a".into(),
            url: "https://192.168.0.5:8443".into(),
            routes: vec![
                Route {
                    url: "https://192.168.0.5:8443".into(),
                    st: Stats { ok: 1, fail: 4, rtt: 90, last_ok: 10, last_fail: 20, ..Default::default() },
                    ..Default::default()
                },
                Route {
                    url: "https://100.101.102.103:8443".into(),
                    st: Stats { ok: 5, rtt: 35, last_ok: 25, ..Default::default() },
                    ..Default::default()
                },
                Route {
                    url: "relay://123456789".into(),
                    st: Stats { ok: 5, rtt: 40, last_ok: 25, ..Default::default() },
                    st_relay: Stats { ok: 5, rtt: 40, last_ok: 25, ..Default::default() },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        // 1) 옛 실패가 많아도 방금 잰 LAN 3ms가 Tailscale 35ms를 이긴다
        let mut meas = HashMap::new();
        meas.insert(m("https://192.168.0.5:8443", false), meas_ok(3, 1));
        meas.insert(m("https://100.101.102.103:8443", false), meas_ok(35, 2));
        meas.insert(m("relay://123456789", true), meas_ok(20, 1));
        assert_eq!(recommend(&h, &env(), Some(&meas), &HashMap::new()).unwrap().url, "https://192.168.0.5:8443");

        // 2) 중계 40ms vs Tailscale 55ms · 직접 ID 60ms → 대역이 좁은 중계는 비켜 서고 Tailscale을 추천
        let away = Env { lan: vec!["10.0.0.3".parse().unwrap()], ..env() };
        meas.insert(m("https://192.168.0.5:8443", false), Meas::NoAnswer);
        meas.insert(m("https://100.101.102.103:8443", false), meas_ok(55, 2));
        meas.insert(m("relay://123456789", false), meas_ok(60, 2));
        meas.insert(m("relay://123456789", true), meas_ok(40, 2));
        assert_eq!(recommend(&h, &away, Some(&meas), &HashMap::new()).unwrap().url, "https://100.101.102.103:8443");

        // 3) 다른 길이 훨씬 느리거나(220ms) 직접 안 됨이면 중계 45ms를 추천
        meas.insert(m("https://100.101.102.103:8443", false), meas_ok(220, 2));
        meas.insert(m("relay://123456789", false), Meas::NoDirect);
        meas.insert(m("relay://123456789", true), meas_ok(45, 2));
        assert_eq!(recommend(&h, &away, Some(&meas), &HashMap::new()).unwrap(), m("relay://123456789", true));
        // 기록 무시 확인용 필드 유지
        h.routes[0].st.rtt = 90;
    }

    #[test]
    fn net_sig_ignores_lan_order() {
        let e1 = Env {
            relay_set: true,
            tailscale_up: true,
            lan: vec!["192.168.0.10".parse().unwrap(), "10.0.0.5".parse().unwrap()],
            lan_subnets: vec![("192.168.0.10".parse().unwrap(), 24), ("10.0.0.5".parse().unwrap(), 24)],
        };
        let e2 = Env {
            relay_set: false,
            tailscale_up: true,
            lan: vec!["10.0.0.5".parse().unwrap(), "192.168.0.10".parse().unwrap()],
            lan_subnets: vec![("10.0.0.5".parse().unwrap(), 24), ("192.168.0.10".parse().unwrap(), 24)],
        };
        assert_eq!(e1.net_sig(), e2.net_sig());
    }

    #[test]
    fn same_wol_subnet_checks_both_masks_and_private_ranges() {
        use viewer::store::WolEntry;
        let entry = |ip: &str, prefix: u8| WolEntry {
            mac: "02:AA:BB:CC:DD:01".into(),
            ip: ip.into(),
            prefix,
            kind: "eth".into(),
        };
        let e_24 = Env {
            lan: vec!["192.168.50.10".parse().unwrap()],
            lan_subnets: vec![("192.168.50.10".parse().unwrap(), 24)],
            ..Default::default()
        };
        let e_22 = Env {
            lan: vec!["192.168.51.10".parse().unwrap()],
            lan_subnets: vec![("192.168.51.10".parse().unwrap(), 22)],
            ..Default::default()
        };
        assert!(on_same_wol_subnet(&e_24, &[entry("192.168.50.25", 24)]));
        assert!(!on_same_wol_subnet(&e_24, &[entry("192.168.51.25", 24)]));
        // 한쪽은 /22여도 다른 쪽이 /24면 같은 서브넷으로 보지 않는다
        assert!(!on_same_wol_subnet(&e_24, &[entry("192.168.51.25", 22)]));
        assert!(on_same_wol_subnet(&e_22, &[entry("192.168.50.25", 22)]));
        // 비사설·무효 prefix·빈 목록은 false
        assert!(!on_same_wol_subnet(&e_24, &[entry("198.51.100.10", 24)]));
        assert!(!on_same_wol_subnet(&e_24, &[entry("192.168.50.25", 32)]));
        assert!(!on_same_wol_subnet(&Env::default(), &[entry("192.168.50.25", 24)]));
        // 물리 카드가 없고 VPN 주소만 같은 대역이면 이 PC에서는 신호를 보낼 수 없다
        assert!(!on_same_wol_subnet(&Env { lan_subnets: vec![], ..e_24 }, &[entry("192.168.50.25", 24)]));
    }
}
