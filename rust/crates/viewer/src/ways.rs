//! 저장된 컴퓨터에 닿는 길을 호스트가 알려 준 목록에 맞춘다: 새 길을 넣고, 없어진 길을 지운다.
//!
//! 원칙은 "없어진 길"만 지우고 "지금 여기서만 안 되는 길"은 두는 것이다. 응답이 없다는 것만으로는 둘을 가를 수 없어서
//! (PC가 자는 중, 밖에 나와 있음, VPN이 꺼짐) 로그인한 호스트가 방금 알려 준 목록을 증거로 쓴다:
//! - 호스트가 알려 줬던 길: 같은 자리(같은 카드, 같은 네트워크)의 주소가 다른 것으로 바뀌었으면 없어진 것.
//!   그냥 빠지기만 했으면(노트북이 밖에 나옴, Tailscale을 잠깐 끔) 30일 넘게 빠져 있을 때만
//! - 사용자가 넣었고 호스트가 알려 준 적이 없는 길: 여러 번 실패했고 30일이 지났을 때만. 들락 ID와 Tailscale 주소는 그 PC에
//!   하나뿐이라 호스트가 다른 것을 알려 주면 바로. 사설 주소는 그렇지 않다: 집과 카페가 둘 다 192.168.0.x일 수 있다
//! - 공인 주소, 도메인, 컴퓨터 이름은 어디로 이어지는지 알 수 없으므로 저절로 지우지 않는다
//! - 지금 같은 인증서로 응답하는 길은 지우지 않는다 (VPN이나 공유기를 거치는 주소일 수 있다)

use std::net::Ipv4Addr;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::Value;

use crate::lang::{ko, t as tr};
use crate::store::{self, HostEntry, Kind, Method, Route, norm_route};

/// 이만큼 (초) 넘게 안 된 길만 오래된 것으로 본다
const LONG: u64 = 30 * 24 * 3600;
/// 이만큼은 실패했어야 한다
const TRIES: u32 = 3;

/// 호스트가 알려 준 길 하나 (`auth_ok`와 `routes` 메시지)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Told {
    pub url: String,
    /// 그 주소의 자리: 어느 카드가 어느 네트워크에 붙어 있는지 (모르면 빈 글, 들락 ID와 예전 호스트도)
    pub place: String,
    pub mac: String,
    /// 붙어 있는 네트워크의 이름표와 이름 (모르면 빈 글)
    pub net: String,
    pub name: String,
    /// 호스트의 Windows가 그 네트워크를 공용으로 봐서 들락의 방화벽 규칙에 막힌다
    pub public: bool,
}

/// 메시지에서 길들을 꺼낸다. 예전 호스트는 주소만 주고, 더 오래된 호스트는 아무것도 주지 않는다 (빈 목록)
pub fn told(m: &Value) -> Vec<Told> {
    let mut out: Vec<Told> = Vec::new();
    for url in m["routes"].as_array().into_iter().flatten().filter_map(Value::as_str).map(norm_route).take(32) {
        if url.is_empty() || out.iter().any(|t| t.url == url) {
            continue;
        }
        let more = m["addrs"].as_array().and_then(|a| a.iter().find(|v| v["url"].as_str().map(norm_route).as_ref() == Some(&url)));
        let get = |k: &str| more.and_then(|v| v[k].as_str()).map(|s| s.chars().take(64).collect::<String>()).unwrap_or_default();
        out.push(Told {
            place: get("place"),
            mac: get("mac"),
            net: get("net"),
            name: get("name"),
            public: more.is_some_and(|v| v["public"] == true),
            url,
        });
    }
    out
}

/// 저절로 지울 수도 있는 길의 종류. 나머지(공인 주소, 도메인, 이름, 이 PC)는 None
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sort {
    Lan(Ipv4Addr),
    Tailscale,
    Id,
}

fn sort(url: &str) -> Option<Sort> {
    let kind = Method { url: url.into(), relay_only: false }.kind();
    if kind == Kind::IdDirect {
        return Some(Sort::Id);
    }
    let ip = crate::net::tls_host(url).parse::<Ipv4Addr>().ok()?;
    match kind {
        Kind::Lan => Some(Sort::Lan(ip)),
        Kind::Tailscale => Some(Sort::Tailscale),
        _ => None,
    }
}

/// 호스트가 알려 준 길을 넣는다. 사용자가 넣은 길도 목록에 있으면 그때부터 호스트가 관리하는 길로 본다
pub(crate) fn add(h: &mut HostEntry, told: &[Told]) {
    for t in told {
        let i = h.routes.iter().position(|r| r.url == t.url).unwrap_or_else(|| {
            h.routes.push(Route { url: t.url.clone(), ..Default::default() });
            h.routes.len() - 1
        });
        let r = &mut h.routes[i];
        (r.auto, r.missed, r.missed_since) = (true, 0, 0);
        // 호스트가 이번에 알아내지 못한 것은 전에 안 것을 그대로 둔다
        if !t.place.is_empty() {
            r.place = t.place.clone();
        }
        if !t.net.is_empty() {
            r.public = t.public;
        }
    }
}

/// 로그인할 때마다: 알려 준 길을 넣고, 이번에 빠진 길을 센다. 빈 목록(예전 버전, 주소를 알리지 않는 설정)이면 그대로 둔다
pub(crate) fn login(h: &mut HostEntry, told: &[Told], current: &str, now: u64) {
    add(h, told);
    if told.is_empty() {
        return;
    }
    for r in h.routes.iter_mut().filter(|r| r.auto && r.url != current && !told.iter().any(|t| t.url == r.url)) {
        if r.missed == 0 {
            r.missed_since = now;
        }
        r.missed = r.missed.saturating_add(1);
    }
}

/// 없어진 길들. 응답하는지는 여기서 보지 않는다 (`tidy`)
pub(crate) fn gone(h: &HostEntry, told: &[Told], current: &str, now: u64) -> Vec<String> {
    let absent = |r: &&Route| !told.is_empty() && r.url != current && !told.iter().any(|t| t.url == r.url);
    h.routes.iter().filter(absent).filter(|r| is_gone(r, told, now)).map(|r| r.url.clone()).collect()
}

fn is_gone(r: &Route, told: &[Told], now: u64) -> bool {
    let Some(kind) = sort(&r.url) else { return false };
    let long = |since: u64| since > 0 && now.saturating_sub(since) > LONG;
    let other_id = told.iter().any(|t| sort(&t.url) == Some(Sort::Id));
    let last_ok = r.st.last_ok.max(r.st_relay.last_ok);
    if r.auto {
        let replaced = match kind {
            Sort::Id => other_id,
            _ => !r.place.is_empty() && told.iter().any(|t| t.place == r.place),
        };
        return replaced || (r.missed >= TRIES && long(r.missed_since.max(last_ok)));
    }
    // 사용자가 넣었고 호스트가 알려 준 적이 없는 길
    let (fails, since) = r.failures();
    if fails < TRIES {
        return false;
    }
    if last_ok > 0 {
        return long(last_ok);
    }
    // 한 번도 된 적이 없음
    let wrong = match kind {
        Sort::Lan(_) => false,
        Sort::Tailscale => told.iter().any(|t| t.place == "tailscale"),
        Sort::Id => other_id,
    };
    wrong || long(since)
}

/// `dead`(응답하지 않는 것을 확인한 길) 가운데 없어진 길을 지운다 → 지운 길들. 길이 하나도 남지 않게 되면 지우지 않는다
pub(crate) fn remove(h: &mut HostEntry, dead: &[String], told: &[Told], current: &str, now: u64) -> Vec<String> {
    let mut list = gone(h, told, current, now);
    list.retain(|u| dead.contains(u));
    if list.is_empty() || list.len() >= h.routes.len() {
        return Vec::new();
    }
    h.routes.retain(|r| !list.contains(&r.url));
    if list.contains(&h.url) {
        // (남겨 두면 다음에 읽을 때 목록에 다시 들어온다)
        h.url = h.route(current).or(h.routes.first()).map(|r| r.url.clone()).unwrap_or_default();
    }
    list
}

/// 로그인한 뒤 없어진 길을 정리한다 (막히는 함수: 지우기 전에 응답하는지 확인한다) → 지운 길들
pub fn tidy(id: &str, told: &[Told], current: &str) -> Vec<String> {
    let s = store::load();
    let Some(h) = s.host(id) else { return Vec::new() };
    let list = gone(h, told, current, store::unix_now());
    if list.is_empty() {
        return Vec::new();
    }
    let dead: Vec<String> = std::thread::scope(|sc| {
        let probes: Vec<_> = list.iter().take(16).map(|u| (u, sc.spawn(|| answers(u, &h.pin, &s.viewer.relay)))).collect();
        probes.into_iter().filter_map(|(u, t)| (!t.join().unwrap_or(true)).then(|| u.clone())).collect()
    });
    let mut out = Vec::new();
    store::update(|s| {
        if let Some(h) = s.host_mut(id) {
            out = remove(h, &dead, told, current, store::unix_now());
        }
    });
    out
}

/// 지금 이 길에서 그 컴퓨터가 응답하는지 (막히는 함수). 다른 인증서로 응답하면 다른 컴퓨터다
pub fn answers(url: &str, pin: &str, relay: &str) -> bool {
    let same = |fp: [u8; 32]| pin.is_empty() || fp.iter().map(|b| format!("{b:02x}")).collect::<String>() == pin;
    if crate::net::is_relay(url) {
        return crate::wake::relay_answers(url, relay, &AtomicBool::new(false)).is_some_and(same);
    }
    match crate::net::probe_tls(url) {
        Ok(Err(fp)) => same(fp),
        Ok(Ok(crate::net::Tls::Plain)) => crate::net::dial(url, Duration::from_secs(5)).is_ok(),
        Ok(Ok(_)) => true,
        Err(_) => false,
    }
}

/// 사람에게 보일 이름: "같은 네트워크 192.168.0.5"
pub fn name(url: &str) -> String {
    let host = crate::net::tls_host(url);
    match sort(url) {
        Some(Sort::Id) => format!("{} {}", tr("들락 ID", "Deullak ID"), relay::proto::format_id(url.trim_start_matches("relay://"))),
        Some(Sort::Tailscale) => format!("Tailscale {host}"),
        Some(Sort::Lan(_)) => format!("{} {host}", tr("같은 네트워크", "same network")),
        None => host,
    }
}

/// 무엇을 정리했는지 알리는 글
pub fn removed_text(list: &[String]) -> String {
    let mut names = list.iter().take(2).map(|u| name(u)).collect::<Vec<_>>().join(", ");
    if list.len() > 2 {
        names += &if ko() { format!(" 외 {}개", list.len() - 2) } else { format!(" and {} more", list.len() - 2) };
    }
    if ko() {
        format!("없어진 연결 방식을 목록에서 정리했습니다: {names}\n필요하면 들락 창의 편집에서 다시 넣을 수 있습니다.")
    } else {
        format!("Removed connection methods that no longer exist: {names}\nYou can add them again with Edit in the Deullak window.")
    }
}

/// 같은 네트워크에 있는데 호스트의 Windows가 그 네트워크를 공용으로 봐서 막힌 길 하나.
/// `skip`: 다음에 하겠다고 한 네트워크들. `answers`: 응답하는지, `near`: 그 주소를 쓰는 기기의 MAC (같은 네트워크에 있을 때만)
pub fn blocked(told: &[Told], current: &str, skip: &[String], answers: impl Fn(&str) -> bool, near: impl Fn(Ipv4Addr) -> Option<String>) -> Option<Told> {
    // 이미 같은 네트워크로 보고 있으면(카드가 두 개인 PC) 권할 것이 없다
    if matches!(sort(current), Some(Sort::Lan(_))) && told.iter().any(|t| t.url == current) {
        return None;
    }
    let lan = |t: &&Told| match sort(&t.url) {
        // 주소 모양이 같은 다른 집이나 카페에 있을 수도 있다 → 그 주소의 기기가 정말 그 PC인지 MAC으로 확인한다.
        // 확인하지 않으면 엉뚱한 네트워크를 개인으로 바꾸게 이끌 수 있다
        Some(Sort::Lan(ip)) => !answers(&t.url) && near(ip).is_some_and(|m| m.eq_ignore_ascii_case(&t.mac)),
        _ => false,
    };
    told.iter().filter(|t| t.public && !t.net.is_empty() && !t.mac.is_empty() && t.url != current && !skip.contains(&t.net)).find(lan).cloned()
}

/// 이 기기와 같은 네트워크에서 그 주소를 쓰는 기기의 MAC (ARP). 다른 네트워크의 주소거나 아무도 없으면 None (막히는 함수, 최대 몇 초)
pub fn mac_of(ip: Ipv4Addr) -> Option<String> {
    let (mut mac, mut len) = ([0u8; 8], 8u32);
    let to = u32::from_ne_bytes(ip.octets());
    let r = unsafe { windows::Win32::NetworkManagement::IpHelper::SendARP(to, 0, mac.as_mut_ptr().cast(), &mut len) };
    (r == 0 && len == 6).then(|| crate::wol::Mac::from_bytes(&mac[..6]).ok()).flatten().map(|m| m.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Stats;
    use serde_json::json;

    const DAY: u64 = 24 * 3600;
    const NOW: u64 = 2_000_000_000;

    fn lan(n: u8) -> String {
        format!("https://192.168.0.{n}:8443")
    }

    const TS: &str = "https://100.101.102.103:8443";
    const ID: &str = "relay://123456789";

    fn t(url: &str, place: &str) -> Told {
        Told { url: url.into(), place: place.into(), ..Default::default() }
    }

    fn auto(url: &str, place: &str) -> Route {
        Route { url: url.into(), auto: true, place: place.into(), ..Default::default() }
    }

    /// 사용자가 넣은 길: 마지막 성공이 며칠 전인지(0이면 없음), 실패 횟수, 첫 실패가 며칠 전인지
    fn typed(url: &str, ok_days: u64, fails: u32, since_days: u64) -> Route {
        let last_ok = if ok_days == 0 { 0 } else { NOW - ok_days * DAY };
        let st = Stats { ok: u32::from(ok_days > 0), last_ok, fail: fails, bad: fails, bad_since: NOW - since_days * DAY, ..Default::default() };
        Route { url: url.into(), st, ..Default::default() }
    }

    fn pc(routes: Vec<Route>) -> HostEntry {
        HostEntry { id: "a".into(), url: ID.into(), routes, ..Default::default() }
    }

    /// 지금 ID로 연결했을 때 없어진 것으로 보는 길들
    fn gone_of(routes: Vec<Route>, told: &[Told]) -> Vec<String> {
        gone(&pc(routes), told, ID, NOW)
    }

    #[test]
    fn a_host_that_says_nothing_removes_nothing() {
        let routes = vec![auto(&lan(5), "home"), typed(&lan(6), 0, 9, 90), typed(TS, 90, 9, 80), auto(ID, "")];
        assert_eq!(gone_of(routes.clone(), &[]), Vec::<String>::new());
        let mut h = pc(routes.clone());
        login(&mut h, &[], ID, NOW);
        assert_eq!(h.routes, routes, "예전 호스트는 세지도 않는다");
        for m in [json!({}), json!({"routes": []}), json!({"routes": "x"}), json!({"routes": [1, null, ""]})] {
            assert_eq!(told(&m), vec![], "{m}");
        }
    }

    #[test]
    fn a_typed_address_the_host_knows_becomes_the_hosts() {
        let mut h = pc(vec![typed(&lan(5), 0, 4, 3), typed("https://pc.example.com:8443", 3, 0, 0)]);
        login(&mut h, &[t(&lan(5), "home"), t(TS, "tailscale")], ID, NOW);
        assert_eq!(h.routes.iter().map(|r| (r.url.as_str(), r.auto)).collect::<Vec<_>>(), [
            (lan(5).as_str(), true), ("https://pc.example.com:8443", false), (TS, true)]);
        assert_eq!((h.routes[0].st.fail, h.routes[0].place.as_str()), (4, "home"), "기록은 그대로");
        // 공유기가 주소를 바꿔 줌: 같은 카드가 같은 네트워크에서 다른 주소를 쓴다 → 예전 주소는 없어진 것
        let told = [t(&lan(9), "home"), t(TS, "tailscale")];
        login(&mut h, &told, ID, NOW);
        assert_eq!(gone(&h, &told, ID, NOW), [lan(5)]);
        assert_eq!(remove(&mut h, &[lan(5)], &told, ID, NOW), [lan(5)]);
        assert_eq!(h.routes.iter().map(|r| r.url.as_str()).collect::<Vec<_>>(), ["https://pc.example.com:8443", TS, lan(9).as_str()]);
    }

    /// 노트북이 카페에 가거나 Tailscale을 잠깐 껐다고 집 주소를 잃지 않는다
    #[test]
    fn being_away_does_not_remove_the_way_home() {
        let mut home = auto(&lan(5), "wifi-home");
        home.st = Stats { ok: 9, last_ok: NOW - 2 * DAY, ..Default::default() };
        let mut h = pc(vec![home, auto(&lan(7), "wired-home"), auto(TS, "tailscale"), auto(ID, "")]);
        // 카페도 주소 모양은 같다. 통신사 회선의 100.64 주소는 Tailscale이 아니다
        let cafe = [t(&lan(33), "wifi-cafe"), t("https://100.70.1.2:8443", ""), t(ID, "")];
        for day in 0..=29 {
            login(&mut h, &cafe, ID, NOW + day * DAY);
            assert_eq!(gone(&h, &cafe, ID, NOW + day * DAY), Vec::<String>::new(), "{day}일째");
        }
        // 돌아오면 처음부터 다시 센다
        let mut back = h.clone();
        login(&mut back, &[t(&lan(5), "wifi-home"), t(TS, "tailscale"), t(ID, "")], ID, NOW + 29 * DAY);
        assert_eq!((back.routes[0].missed, back.routes[1].missed, back.routes[2].missed), (0, 31, 0));
        // 30일 넘게 한 번도 알려 주지 않으면 없어진 것
        assert_eq!(gone(&h, &cafe, ID, NOW + 31 * DAY), [lan(5), lan(7), TS.to_string()]);
        // 오래됐어도 몇 번밖에 로그인하지 않았으면 둔다
        let mut h = pc(vec![auto(&lan(5), "wifi-home"), auto(ID, "")]);
        login(&mut h, &cafe, ID, NOW);
        login(&mut h, &cafe, ID, NOW + 90 * DAY);
        assert_eq!(gone(&h, &cafe, ID, NOW + 90 * DAY), Vec::<String>::new());
    }

    #[test]
    fn typed_addresses_go_only_with_proof_or_after_a_month() {
        let here = [t(&lan(9), "home"), t(ID, "")];
        let one = |r: Route, told: &[Told]| !gone_of(vec![r, auto(ID, "")], told).is_empty();
        // 한 번도 된 적이 없는 사설 주소: 호스트가 같은 대역의 다른 주소를 알려 줘도 한 달은 둔다. 집과 카페가 둘 다
        // 192.168.0.x일 수 있고, PC가 자는 동안 세 번 눌러 본 것일 수도 있다
        for url in [lan(5).as_str(), "https://10.8.0.5:8443"] {
            for (fails, days, want) in [(9, 1, false), (9, 29, false), (2, 90, false), (3, 31, true)] {
                assert_eq!(one(typed(url, 0, fails, days), &here), want, "{url} {days}일 동안 {fails}번 실패");
            }
        }
        // Tailscale: 호스트가 다른 Tailscale 주소를 알려 줄 때만 틀린 주소 (꺼져 있으면 모르는 것)
        let ts_on = [t(TS, "tailscale"), t(ID, "")];
        assert!(one(typed("https://100.64.0.9:8443", 0, 3, 1), &ts_on) && !one(typed("https://100.64.0.9:8443", 0, 3, 1), &here));
        // 통신사 회선의 100.64 주소는 Tailscale 주소가 바뀐 증거가 아니다
        assert!(!one(typed("https://100.64.0.9:8443", 0, 3, 1), &[t("https://100.70.1.2:8443", ""), t(ID, "")]));
        // 다른 들락 ID
        assert!(one(typed("relay://987654321", 0, 3, 1), &here) && !one(typed("relay://987654321", 0, 3, 1), &here[..1]));
        // 된 적이 있음: 30일 넘게 안 되고 그 사이 여러 번 실패했을 때만. 호스트의 목록에 다른 주소가 있어도 그렇다
        for (ok_days, fails, want) in [(31, 3, true), (31, 2, false), (31, 0, false), (29, 50, false), (1, 3, false)] {
            assert_eq!(one(typed(&lan(5), ok_days, fails, 1), &here), want, "{ok_days}일 전 성공, 그 뒤 {fails}번 실패");
        }
        // 예전 파일: 잇달아 실패한 횟수가 없다. 된 적이 없으면 모든 실패가 그것이고, 된 적이 있으면 처음부터 센다
        let mut old = typed(&lan(5), 0, 4, 0);
        (old.st.bad, old.st.bad_since, old.st.last_fail) = (0, 0, NOW - 31 * DAY);
        assert!(one(old.clone(), &here));
        (old.st.ok, old.st.last_ok) = (1, NOW - 90 * DAY);
        assert!(!one(old, &here));
        // 시계가 뒤로 감
        assert!(!one(Route { st: Stats { last_ok: NOW + DAY, ..typed(&lan(5), 1, 9, 1).st }, ..typed(&lan(5), 1, 9, 1) }, &here));
    }

    #[test]
    fn some_ways_are_never_removed() {
        let told = [t(&lan(9), "home"), t(TS, "tailscale"), t("relay://987654321", "")];
        let never = ["https://203.0.113.5:8443", "https://pc.example.com:8443", "https://desktop-pc:8443", "https://pc.tail1.ts.net:8443", "https://127.0.0.1:8443", "https://[fd00::5]:8443"];
        for url in never {
            let gone = gone_of(vec![typed(url, 0, 99, 900), Route { missed: 99, missed_since: 1, ..auto(url, "home") }], &told);
            assert_eq!(gone, Vec::<String>::new(), "{url}");
        }
        // 지금 연결한 길, 호스트가 알려 준 길
        let mut h = pc(vec![typed(ID, 0, 99, 900), typed(&lan(9), 0, 99, 900)]);
        assert_eq!(gone(&h, &told, ID, NOW), Vec::<String>::new());
        assert_eq!(gone(&h, &told, TS, NOW), [ID.to_string()]);
        // 그사이 다른 길이 모두 없어졌으면 마지막 하나는 남긴다
        h.routes.truncate(1);
        assert_eq!(remove(&mut h, &[ID.into()], &told, TS, NOW), Vec::<String>::new());
        assert_eq!(h.routes.len(), 1);
    }

    #[test]
    fn only_silent_ways_are_removed_and_a_retyped_one_stays() {
        let told = [t(&lan(9), "home"), t(ID, "")];
        let mut h = pc(vec![auto(&lan(5), "home"), auto(&lan(6), "home"), auto(ID, "")]);
        h.url = lan(5);
        // .6은 확인해 보니 응답한다
        assert_eq!(remove(&mut h, &[lan(5)], &told, ID, NOW), [lan(5)]);
        assert_eq!((h.url.as_str(), h.routes.len()), (ID, 2), "마지막으로 쓴 길이 지워졌으면 지금 길로");
        // 사용자가 편집에서 다시 넣음: 새로 넣은 길과 같다
        h.routes.push(Route { url: lan(5), ..Default::default() });
        for _ in 0..5 {
            login(&mut h, &told, ID, NOW + 90 * DAY);
            assert!(!gone(&h, &told, ID, NOW + 90 * DAY).contains(&lan(5)));
        }
    }

    #[test]
    fn told_reads_new_and_old_messages() {
        let m = json!({"t": "auth_ok", "routes": ["https://192.168.0.5:8443/", "123 456 789", "https://192.168.0.5:8443"],
            "addrs": [{"url": "https://192.168.0.5:8443", "place": "p", "mac": "02:00:00:00:00:01", "net": "n", "name": "집", "public": true, "prefix": 24}]});
        let got = told(&m);
        assert_eq!(got[0], Told { url: lan(5), place: "p".into(), mac: "02:00:00:00:00:01".into(), net: "n".into(), name: "집".into(), public: true });
        assert_eq!((got.len(), &got[1]), (2, &t(ID, "")));
        // 예전 호스트(0.9.0): 주소만
        assert_eq!(told(&json!({"routes": [lan(5)]})), [t(&lan(5), "")]);
        // 공용인지는 호스트가 네트워크를 알아냈을 때만 바꾼다
        let mut h = pc(vec![]);
        add(&mut h, &got);
        assert!(h.route(&lan(5)).unwrap().public);
        add(&mut h, &[t(&lan(5), "")]);
        assert!(h.route(&lan(5)).is_some_and(|r| r.public && r.place == "p"));
        add(&mut h, &[Told { net: "n".into(), ..t(&lan(5), "p") }]);
        assert!(!h.route(&lan(5)).unwrap().public);
    }

    #[test]
    fn the_notice_needs_the_same_network_and_no_answer() {
        let public = Told { mac: "02:00:00:00:00:01".into(), net: "n".into(), public: true, ..t(&lan(5), "p") };
        let private = Told { public: false, ..public.clone() };
        let same = |_: Ipv4Addr| Some("02:00:00:00:00:01".to_string());
        let see = |t: &Told, current: &str, skip: &[String], up: bool, near: &dyn Fn(Ipv4Addr) -> Option<String>| blocked(std::slice::from_ref(t), current, skip, |_| up, near).is_some();
        assert!(see(&public, ID, &[], false, &same));
        assert!(!see(&private, ID, &[], false, &same), "개인 네트워크이거나 모름");
        assert!(!see(&public, ID, &[], true, &same), "다른 방화벽 규칙이 열어 줘서 응답함");
        assert!(!see(&public, &lan(5), &[], false, &same), "지금 그 길로 보고 있음");
        let wired = [t(&lan(9), "wired"), public.clone()];
        assert_eq!(blocked(&wired, &lan(9), &[], |_| false, same), None, "다른 카드의 같은 네트워크로 보고 있음");
        assert!(blocked(&wired, "https://10.8.0.5:8443", &[], |_| false, same).is_some(), "VPN으로 보고 있음");
        assert!(!see(&public, ID, &["n".into()], false, &same), "다음에 하겠다고 함");
        assert!(!see(&public, ID, &[], false, &|_| None), "같은 네트워크가 아님");
        assert!(!see(&public, ID, &[], false, &|_| Some("02:00:00:00:00:02".into())), "주소만 같은 다른 집의 기기");
        assert!(!see(&Told { mac: String::new(), ..public.clone() }, ID, &[], false, &same));
        // 자기 자신에게 물어본 ARP: 형식만 본다 (다른 기기에는 묻지 않는다)
        assert_eq!(mac_of(Ipv4Addr::new(127, 0, 0, 1)).map(|m| m.len()).unwrap_or(17), 17);
    }

    /// 지우기 전에 확인: 같은 인증서로 응답하면 남고, 아무도 없거나 다른 컴퓨터면 지울 수 있다
    #[test]
    fn silence_is_checked_before_removing() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(!answers(&format!("https://{closed}"), "aa", "") && !answers(&format!("http://{closed}"), "aa", ""));
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(answers(&format!("http://{}", open.local_addr().unwrap()), "aa", ""), "암호화하지 않는 길은 열려 있기만 하면 둔다");
        assert!(!answers(ID, "aa", ""), "중계 서버를 정하지 않음");
    }

    #[test]
    fn removed_ways_are_named() {
        let list = [lan(5), TS.to_string(), ID.to_string()];
        let s = removed_text(&list);
        assert!(s.contains("192.168.0.5") && s.contains("Tailscale 100.101.102.103") && !s.contains("123"), "{s}");
        assert!(removed_text(&list[2..]).contains("123 456 789"));
    }
}
