//! 들락의 사용자 설정 (%LOCALAPPDATA%\Deullak\config.json): 저장된 호스트 목록과 원격 화면 기본값.
//!
//! 메인 창과 원격 화면 창(Deullak.exe --view --host <id>) 여러 프로세스가 같이 쓰므로, 잠근 채로 다시 읽어서
//! 고친 뒤 바꿔치기로 저장한다 (savefile). 읽지 못하면 덮어쓰지 않는다: 컴퓨터 목록과 로그인이 모두 여기에 있다.

use crate::savefile;
use crate::ways::Told;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Wake-on-LAN용으로 호스트가 로그인 뒤 알려 준 네트워크 카드 정보 (어댑터 이름은 저장하지 않는다)
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct WolEntry {
    pub mac: String,
    pub ip: String,
    pub prefix: u8,
    /// `"eth"`, `"wifi"`, 또는 `"net"`(어느 네트워크에 있는지만 알려 줌: 자는 동안 깨울 수 없는 카드)
    pub kind: String,
}

/// 저장하는 깨우기 카드 목록: MAC 모양·사설 LAN IP/prefix·kind 검사, 유선 먼저, 중복 제거, 최대 4개.
/// 읽을 때와 저장할 때 모두 적용하고, 값이 없거나 깨져 있어도 설정 파일 전체는 그대로 읽는다.
pub mod saved_wol {
    use super::WolEntry;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::HashSet;
    use std::net::Ipv4Addr;

    pub const MAX_WOL: usize = 4;

    /// `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`, `AABBCCDDEEFF`를 대문자 콜론 형식으로.
    /// 00:..:00, FF:..:FF, 멀티캐스트, 구분자 혼용은 거부한다.
    pub fn normalize_mac(s: &str) -> Option<String> {
        crate::wol::Mac::parse(s).ok().map(crate::wol::format_mac)
    }

    /// RFC 1918 사설 IPv4이고 prefix가 1..=30이며 계산한 방송 주소도 사설 대역 안인지 확인한다
    pub fn valid_lan_ip_prefix(ip_s: &str, prefix: u8) -> Option<String> {
        let ip: Ipv4Addr = ip_s.trim().parse().ok()?;
        crate::wol::lan_broadcast(ip, prefix).map(|_| ip.to_string())
    }

    pub fn valid_kind(s: &str) -> Option<&'static str> {
        match s.trim().to_ascii_lowercase().as_str() {
            "eth" => Some("eth"),
            "wifi" => Some("wifi"),
            "net" => Some("net"),
            _ => None,
        }
    }

    fn clean_one(e: &WolEntry) -> Option<WolEntry> {
        Some(WolEntry {
            mac: normalize_mac(&e.mac)?,
            ip: valid_lan_ip_prefix(&e.ip, e.prefix)?,
            prefix: e.prefix,
            kind: valid_kind(&e.kind)?.to_string(),
        })
    }

    pub fn sanitize(list: &[WolEntry]) -> Vec<WolEntry> {
        let mut out: Vec<WolEntry> = list.iter().filter_map(clean_one).collect();
        out.sort_by_key(|e| u8::from(e.kind != "eth"));
        let mut seen = HashSet::new();
        out.retain(|e| seen.insert((e.mac.clone(), e.ip.clone(), e.prefix)));
        out.truncate(MAX_WOL);
        out
    }

    pub fn is_empty(list: &[WolEntry]) -> bool {
        sanitize(list).is_empty()
    }

    pub fn parse_value(v: &serde_json::Value) -> Vec<WolEntry> {
        let Some(arr) = v.as_array() else { return Vec::new() };
        let raw: Vec<WolEntry> = arr
            .iter()
            .filter_map(|item| {
                let obj = item.as_object()?;
                let mac = obj.get("mac")?.as_str()?;
                let ip = obj.get("ip")?.as_str()?;
                let prefix_u64 = obj.get("prefix")?.as_u64()?;
                let prefix = u8::try_from(prefix_u64).ok()?;
                let kind = obj.get("kind")?.as_str()?;
                Some(WolEntry {
                    mac: mac.to_string(),
                    ip: ip.to_string(),
                    prefix,
                    kind: kind.to_string(),
                })
            })
            .collect();
        sanitize(&raw)
    }

    pub fn serialize<S: Serializer>(list: &[WolEntry], s: S) -> Result<S::Ok, S::Error> {
        sanitize(list).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<WolEntry>, D::Error> {
        let v = serde_json::Value::deserialize(d).unwrap_or(serde_json::Value::Null);
        Ok(parse_value(&v))
    }
}

/// `auth_ok`에서 유효한 `wol` 목록을 꺼낸다. 칸이 없거나 비었거나 모두 무효하면 `None` (저장해 둔 목록 유지).
pub fn wol_from_auth_ok(auth_ok: &serde_json::Value) -> Option<Vec<WolEntry>> {
    let v = auth_ok.get("wol")?;
    let parsed = saved_wol::parse_value(v);
    (!parsed.is_empty()).then_some(parsed)
}

/// 저장된 컴퓨터(호스트) 하나. 닿는 길(주소·들락 ID)이 여러 개일 수 있다 — 같은 컴퓨터는 인증서 지문이 같으므로
/// 지문이 같은 항목은 읽을 때 하나로 합친다 (예전에는 길마다 항목이 따로 있었다).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct HostEntry {
    pub id: String,
    /// 사용자가 붙인 이름 (비어 있으면 호스트가 알려 준 컴퓨터 이름)
    pub name: String,
    /// 호스트가 알려 준 컴퓨터 이름 (접속할 때마다 새로)
    pub hostname: String,
    /// 지금(마지막으로) 쓰는 길: https://주소:포트 또는 relay://ID (예전 버전은 이것만 읽는다)
    pub url: String,
    /// 이 컴퓨터에 닿는 길들 (url 포함)
    pub routes: Vec<Route>,
    /// 로그인 토큰 (호스트가 준 것, 7일 — 길과 상관없이 같은 호스트면 그대로 쓴다)
    pub token: String,
    /// 자체 서명 인증서 지문 (sha256 hex) — 이것일 때만 접속
    pub pin: String,
    /// 마지막 접속 (유닉스 초, 0 = 아직)
    pub last: u64,
    /// 마지막으로 본 모니터 (-1 = 주 모니터)
    pub monitor: i32,
    /// 다중 모니터 보기 설정 (없으면 옛 monitor 값으로 대체)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_pref: Option<crate::layout::MonitorPref>,
    /// 여러 대 보기로 저장돼 있을 때, 마지막으로 본 모니터 목록 (다음 접속을 처음부터 여러 대로 시작하려고)
    #[serde(default, with = "crate::layout::saved_list", skip_serializing_if = "crate::layout::saved_list::is_empty")]
    pub monitors_seen: Vec<crate::layout::MonitorInfo>,
    /// 같은 집 네트워크 깨우기용 카드 목록 (로그인 뒤 `auth_ok.wol`로 받은 것, 어댑터 이름은 없음)
    #[serde(default, with = "saved_wol", skip_serializing_if = "saved_wol::is_empty")]
    pub wol: Vec<WolEntry>,
    /// 다른 PC를 대신 깨워 줄 수 있는 버전인지 (마지막 로그인 때 `auth_ok.wake`로 받은 것)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub wake: bool,
    /// '다음에'를 누른 네트워크들 (같은 네트워크 허용을 다시 묻지 않는다)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skip_nets: Vec<String>,
    /// 중계 서버 설정 넘겨주기에서 '다음에'를 누름 (메뉴에는 남는다)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skip_relay: bool,
}

impl Default for HostEntry {
    fn default() -> Self {
        HostEntry {
            id: String::new(),
            name: String::new(),
            hostname: String::new(),
            url: String::new(),
            routes: Vec::new(),
            token: String::new(),
            pin: String::new(),
            last: 0,
            monitor: -1,
            monitor_pref: None,
            monitors_seen: Vec::new(),
            wol: Vec::new(),
            wake: false,
            skip_nets: Vec::new(),
            skip_relay: false,
        }
    }
}

impl HostEntry {
    /// 목록에 보여 줄 이름: 사용자가 붙인 이름 → 컴퓨터 이름 → 첫 길
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            self.name.trim().to_string()
        } else if !self.hostname.is_empty() {
            self.hostname.clone()
        } else {
            pin_key(&self.url)
        }
    }

    /// 신호를 보내 이 컴퓨터를 깨울 수 있는 카드들 (비었으면 깨울 수 없다)
    pub fn wakeable(&self) -> Vec<WolEntry> {
        let mut list = saved_wol::sanitize(&self.wol);
        list.retain(|e| e.kind != "net");
        list
    }

    pub fn route(&self, url: &str) -> Option<&Route> {
        self.routes.iter().find(|r| r.url == url)
    }

    /// 연결 방식 목록: 길마다 하나, 들락 ID는 둘 (직접 연결(P2P) 먼저 / 중계만)
    pub fn methods(&self) -> Vec<Method> {
        let mut out = Vec::new();
        for r in &self.routes {
            out.push(Method { url: r.url.clone(), relay_only: false });
            if r.url.starts_with("relay://") {
                out.push(Method { url: r.url.clone(), relay_only: true });
            }
        }
        out
    }

    /// 그 연결 방식의 기록
    pub fn stats(&self, m: &Method) -> Stats {
        self.route(&m.url).map(|r| if m.relay_only { r.st_relay.clone() } else { r.st.clone() }).unwrap_or_default()
    }

    /// 길을 정리: 예전 항목(url만 있음)을 길 목록으로, url이 목록에 있게, 같은 길 두 번 없게
    fn fix_routes(&mut self) {
        self.url = norm_route(&self.url);
        let mut seen = std::collections::HashSet::new();
        self.routes.retain_mut(|r| {
            r.url = norm_route(&r.url);
            !r.url.is_empty() && seen.insert(r.url.clone())
        });
        if !self.url.is_empty() && !seen.contains(&self.url) {
            let st = Stats { ok: u32::from(self.last > 0), last_ok: self.last, ..Default::default() };
            self.routes.insert(0, Route { url: self.url.clone(), st, ..Default::default() });
        }
        if self.url.is_empty() {
            if let Some(r) = self.routes.first() {
                self.url = r.url.clone();
            }
        }
    }
}

/// 컴퓨터에 닿는 길 하나와 그 길로 연결한 기록
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Route {
    /// https://주소:포트 또는 relay://ID
    pub url: String,
    /// 호스트가 알려 준 길: 사용자가 넣었어도 호스트의 목록에 있으면 이때부터 (지우는 규칙은 ways.rs)
    pub auto: bool,
    /// 호스트가 알려 준 그 주소의 자리 (어느 카드가 어느 네트워크에)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub place: String,
    /// 호스트의 Windows가 그 네트워크를 공용으로 봐서 막힘 (마지막으로 들은 것)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub public: bool,
    /// 호스트가 알려 주지 않은 로그인이 잇달아 몇 번인지와 그 처음
    #[serde(skip_serializing_if = "zero")]
    pub missed: u32,
    #[serde(skip_serializing_if = "zero")]
    pub missed_since: u64,
    /// 이 길로 연결한 기록 (들락 ID는 직접 연결(P2P)을 먼저 시도한 연결)
    pub st: Stats,
    /// 들락 ID를 중계로만 연결한 기록
    pub st_relay: Stats,
}

fn zero<T: Default + PartialEq>(n: &T) -> bool {
    *n == T::default()
}

impl Route {
    /// 마지막으로 된 뒤 잇달아 실패한 횟수와 그 첫 실패 때 (들락 ID는 두 방식을 합쳐서).
    /// 예전 파일에는 따로 센 것이 없지만, 한 번도 된 적이 없으면 모든 실패가 그것이다
    pub fn failures(&self) -> (u32, u64) {
        let ok = self.st.last_ok.max(self.st_relay.last_ok) > 0;
        let of = |s: &Stats| if ok { (s.bad, s.bad_since) } else { (s.fail, if s.bad_since > 0 { s.bad_since } else { s.last_fail }) };
        let (a, b) = (of(&self.st), of(&self.st_relay));
        (a.0 + b.0, [a.1, b.1].into_iter().filter(|t| *t > 0).min().unwrap_or(0))
    }
}

/// 연결 기록 (추천에 씀)
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Stats {
    pub ok: u32,
    pub fail: u32,
    /// 왕복 지연 (ms, 최근 쪽에 무게를 둔 평균, 0 = 모름)
    pub rtt: u32,
    pub last_ok: u64,
    pub last_fail: u64,
    /// 마지막으로 된 뒤 잇달아 실패한 횟수와 그 첫 실패 때
    #[serde(skip_serializing_if = "zero")]
    pub bad: u32,
    #[serde(skip_serializing_if = "zero")]
    pub bad_since: u64,
    /// 마지막 연결이 실제로 지난 길 (예: "직접(P2P)", "중계", "같은 네트워크")
    pub path: String,
}

/// 연결 방식: 길 하나 (+ 들락 ID면 직접 연결을 먼저 시도할지)
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Method {
    pub url: String,
    /// 들락 ID를 중계로만 (직접 연결(P2P)을 시도하지 않음)
    pub relay_only: bool,
}

impl Method {
    /// 원격 화면 창에 넘기는 글 (--via): 길 그대로, 중계만이면 끝에 "#relay"
    pub fn key(&self) -> String {
        if self.relay_only { format!("{}#relay", self.url) } else { self.url.clone() }
    }

    pub fn parse(key: &str) -> Method {
        match key.strip_suffix("#relay") {
            Some(u) => Method { url: norm_route(u), relay_only: true },
            None => Method { url: norm_route(key), relay_only: false },
        }
    }

    pub fn kind(&self) -> Kind {
        if self.url.starts_with("relay://") {
            return if self.relay_only { Kind::IdRelay } else { Kind::IdDirect };
        }
        let host = crate::net::tls_host(&self.url).to_ascii_lowercase();
        match host.parse::<std::net::IpAddr>() {
            Ok(ip) if ip.is_loopback() => Kind::ThisPc,
            Ok(ip) if relay::p2p::is_tailscale(ip) => Kind::Tailscale,
            Ok(ip) if relay::p2p::is_local(ip) => Kind::Lan,
            Ok(_) => Kind::Internet,
            Err(_) if host == "localhost" => Kind::ThisPc,
            Err(_) if host.ends_with(".ts.net") => Kind::Tailscale,
            Err(_) if !host.contains('.') || host.ends_with(".local") || host.ends_with(".lan") => Kind::Lan,
            Err(_) => Kind::Internet,
        }
    }
}

/// 연결 방식의 종류 (보여 주는 이름·추천·쓸 수 있는지 판단에 씀)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    ThisPc,
    /// 같은 네트워크 (사설 주소)
    Lan,
    Tailscale,
    /// 공인 주소나 도메인
    Internet,
    /// 들락 ID · 직접 연결(P2P) 먼저, 안 되면 중계
    IdDirect,
    /// 들락 ID · 중계만
    IdRelay,
}

/// 길 글을 한 모양으로: 앞뒤 공백·끝 '/' 없음, 9자리 ID는 relay://ID
pub fn norm_route(u: &str) -> String {
    let u = u.trim();
    if u.is_empty() {
        return String::new();
    }
    crate::config::normalize_url(u)
}

/// 원격 화면 기본값 (모든 호스트 공통 — 원격 화면 창의 설정 막대에서 바꿔도 여기에 저장됨)
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Prefs {
    /// 0 = 이 기기 화면 주사율
    pub fps: u32,
    pub bitrate: u32,
    pub codec: String,
    pub vsync: bool,
    pub syskeys: bool,
    pub stats: bool,
    pub audio: bool,
    /// 화면 언어: "auto"(Windows 표시 언어) | "ko" | "en"
    pub lang: String,
    /// 인터넷 너머 연결: 중계 서버 연결 문자열 "주소:포트#키" (비어 있으면 안 씀)
    pub relay: String,
    /// 인터넷 너머 연결 방식: 직접 연결(UDP 구멍 뚫기)을 먼저 시도하고 안 되면 중계 (false면 늘 중계)
    pub p2p: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            fps: 0,
            bitrate: 20,
            codec: "h264".into(),
            vsync: false,
            syskeys: true,
            stats: false,
            audio: true,
            lang: "auto".into(),
            relay: String::new(),
            p2p: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Store {
    pub hosts: Vec<HostEntry>,
    pub viewer: Prefs,
    /// 예전 뷰어(RemoteDirect) 설정을 한 번 가져왔는지
    pub migrated: bool,
    /// 설치 없이 호스팅할 때 휴대폰 브라우저 접속 허용 (중계 서버)
    pub relay_web: bool,
    /// 휴대폰 브라우저 접속용 내 도메인 (비어 있으면 sslip.io 자동 주소)
    pub relay_web_domain: String,
}

impl Store {
    pub fn host(&self, id: &str) -> Option<&HostEntry> {
        self.hosts.iter().find(|h| h.id == id)
    }

    pub fn host_mut(&mut self, id: &str) -> Option<&mut HostEntry> {
        self.hosts.iter_mut().find(|h| h.id == id)
    }

    /// 읽은 뒤 정리: 길 목록 만들기, 인증서 지문이 같은 항목(= 같은 컴퓨터)을 하나로 합치기
    pub fn normalize(&mut self) {
        for h in &mut self.hosts {
            h.fix_routes();
        }
        let mut i = 0;
        while i < self.hosts.len() {
            let pin = self.hosts[i].pin.clone();
            if !pin.is_empty() {
                let same: Vec<usize> = (i..self.hosts.len()).filter(|&j| self.hosts[j].pin == pin).collect();
                if same.len() > 1 {
                    let group: Vec<HostEntry> = same.iter().map(|&j| self.hosts[j].clone()).collect();
                    for &j in same.iter().skip(1).rev() {
                        self.hosts.remove(j);
                    }
                    self.hosts[i] = merge(group);
                }
            }
            i += 1;
        }
    }

    /// 그 컴퓨터의 인증서 지문을 정한 뒤: 같은 지문의 다른 항목이 있으면 합친다. 남은 항목의 id를 돌려준다
    pub fn merge_into(&mut self, id: &str) -> String {
        let Some(pin) = self.host(id).map(|h| h.pin.clone()) else { return id.to_string() };
        self.normalize();
        self.hosts.iter().find(|h| !pin.is_empty() && h.pin == pin).map(|h| h.id.clone()).unwrap_or_else(|| id.to_string())
    }
}

/// 같은 컴퓨터 항목 여럿을 하나로: 가장 최근에 쓴 항목을 바탕으로 길·기록을 모은다
fn merge(mut group: Vec<HostEntry>) -> HostEntry {
    // 가장 최근 것 먼저 (같으면 목록 앞쪽)
    let best = (0..group.len()).max_by_key(|&k| (group[k].last, std::cmp::Reverse(k))).unwrap_or(0);
    let mut out = group.remove(best);
    group.sort_by_key(|h| std::cmp::Reverse(h.last));
    let mut fallback_seen: Option<Vec<crate::layout::MonitorInfo>> = None;
    for h in group {
        if out.name.trim().is_empty() {
            out.name = h.name.clone();
        }
        if out.hostname.is_empty() {
            out.hostname = h.hostname.clone();
        }
        if out.token.is_empty() {
            out.token = h.token.clone();
        }
        if out.monitor_pref.is_none() {
            out.monitor_pref = h.monitor_pref.clone();
        }
        if fallback_seen.is_none() && !crate::layout::saved_list::is_empty(&h.monitors_seen) {
            fallback_seen = Some(h.monitors_seen);
        }
        if saved_wol::is_empty(&out.wol) && !saved_wol::is_empty(&h.wol) {
            out.wol = h.wol;
        }
        out.skip_relay |= h.skip_relay;
        for n in h.skip_nets {
            if !out.skip_nets.contains(&n) {
                out.skip_nets.push(n);
            }
        }
        out.last = out.last.max(h.last);
        for r in h.routes {
            match out.routes.iter_mut().find(|o| o.url == r.url) {
                Some(o) => {
                    o.auto &= r.auto;
                    add_stats(&mut o.st, &r.st);
                    add_stats(&mut o.st_relay, &r.st_relay);
                }
                None => out.routes.push(r),
            }
        }
    }
    out.wol = saved_wol::sanitize(&out.wol);
    if out.monitor_pref.as_ref().is_some_and(crate::layout::MonitorPref::wants_multi) {
        if crate::layout::saved_list::is_empty(&out.monitors_seen) {
            if let Some(seen) = fallback_seen {
                out.monitors_seen = seen;
            }
        }
    } else {
        out.monitors_seen.clear();
    }
    out
}

fn add_stats(a: &mut Stats, b: &Stats) {
    a.ok += b.ok;
    a.fail += b.fail;
    // 지연·실제 길은 더 최근에 성공한 쪽 것
    if b.rtt != 0 && (a.rtt == 0 || b.last_ok > a.last_ok) {
        a.rtt = b.rtt;
    }
    if !b.path.is_empty() && (a.path.is_empty() || b.last_ok > a.last_ok) {
        a.path = b.path.clone();
    }
    // 어느 실패가 마지막 성공 뒤인지 모른다 → 적은 쪽으로 (오래 안 된 것으로 잘못 보지 않게)
    a.bad = a.bad.min(b.bad);
    a.bad_since = a.bad_since.max(b.bad_since);
    a.last_ok = a.last_ok.max(b.last_ok);
    a.last_fail = a.last_fail.max(b.last_fail);
}

/// 연결 기록 남기기 (메인 창·원격 화면 창): 성공 — 실제로 지난 길
pub fn record_ok(id: &str, m: &Method, path: &str) {
    update(|s| {
        if let Some(st) = stats_mut(s, id, m) {
            st.ok = st.ok.saturating_add(1);
            st.last_ok = unix_now();
            (st.bad, st.bad_since) = (0, 0);
            if !path.is_empty() {
                st.path = path.to_string();
            }
        }
    });
}

/// 연결 기록 남기기: 연결 중에 잰 왕복 지연 (최근 쪽에 무게)
pub fn record_rtt(id: &str, m: &Method, rtt_ms: u32, path: &str) {
    if rtt_ms == 0 {
        return;
    }
    update(|s| {
        if let Some(st) = stats_mut(s, id, m) {
            st.rtt = if st.rtt == 0 { rtt_ms } else { ((st.rtt as u64 + rtt_ms as u64 * 2) / 3) as u32 };
            if !path.is_empty() {
                st.path = path.to_string();
            }
        }
    });
}

/// 연결 기록 남기기: 실패 (닿지 않음)
pub fn record_fail(id: &str, m: &Method) {
    update(|s| {
        if let Some(st) = stats_mut(s, id, m) {
            st.fail = st.fail.saturating_add(1);
            st.last_fail = unix_now();
            if st.bad == 0 {
                st.bad_since = st.last_fail;
            }
            st.bad = st.bad.saturating_add(1);
        }
    });
}

fn stats_mut<'a>(s: &'a mut Store, id: &str, m: &Method) -> Option<&'a mut Stats> {
    let h = s.host_mut(id)?;
    let r = h.routes.iter_mut().find(|r| r.url == m.url)?;
    Some(if m.relay_only { &mut r.st_relay } else { &mut r.st })
}

/// 호스트가 로그인 때 알려 준 컴퓨터 이름·길·깨우기 목록을 저장한다.
/// 없어진 길은 여기서 지우지 않는다 (응답하는지 확인한 뒤 ways::tidy가). `wol`이 `None`이거나 비어 있으면 저장해 둔 깨우기 목록을 지우지 않는다.
/// `wake`는 늘 이번 것으로 (예전 버전으로 되돌린 호스트에 깨우기를 부탁하지 않게).
pub fn set_host_connected(id: &str, hostname: &str, told: &[Told], current: &str, wol: Option<&[WolEntry]>, wake: bool) {
    update(|s| set_host_connected_in(s, id, hostname, told, current, wol, wake));
}

fn set_host_connected_in(s: &mut Store, id: &str, hostname: &str, told: &[Told], current: &str, wol: Option<&[WolEntry]>, wake: bool) {
    let Some(h) = s.host_mut(id) else { return };
    h.wake = wake;
    if !hostname.is_empty() {
        h.hostname = hostname.to_string();
    }
    crate::ways::login(h, told, current, unix_now());
    if let Some(w) = wol {
        let cleaned = saved_wol::sanitize(w);
        if !cleaned.is_empty() {
            h.wol = cleaned;
        }
    }
}

/// '다음에': 이 네트워크의 허용을 다시 묻지 않는다
pub fn skip_net(id: &str, net: &str) {
    update(|s| {
        if let Some(h) = s.host_mut(id).filter(|h| !net.is_empty() && !h.skip_nets.iter().any(|n| n == net)) {
            h.skip_nets.push(net.to_string());
        }
    });
}

/// '다음에': 이 PC에 중계 서버 설정을 넘겨주겠냐고 다시 묻지 않는다
pub fn skip_relay(id: &str) {
    update(|s| {
        if let Some(h) = s.host_mut(id) {
            h.skip_relay = true;
        }
    });
}

/// 접속해 있는 동안 호스트가 다시 알려 준 길을 넣는다. 지우는 일은 로그인한 때에만 한다 (주소가 바뀌는 도중일 수 있다)
pub fn add_host_routes(id: &str, told: &[Told]) {
    update(|s| {
        if let Some(h) = s.host_mut(id) {
            crate::ways::add(h, told);
        }
    });
}

/// %LOCALAPPDATA%\Deullak (시험용: DEULLAK_DIR)
pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DEULLAK_DIR") {
        return PathBuf::from(d);
    }
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("Deullak")
}

fn path() -> PathBuf {
    dir().join("config.json")
}

/// 보기만 할 때 다시 읽어 보는 시간 (화면 스레드도 부른다)
const LOOK_PATIENCE: Duration = Duration::from_millis(150);
/// 고치려고 읽을 때
const READ_PATIENCE: Duration = Duration::from_millis(500);
/// 다른 창이 고치는 동안 기다리는 시간. 한 번 넘겼으면(그 창이 멈춤) 풀릴 때까지는 잠깐만 기다린다
const LOCK_WAIT: Duration = Duration::from_secs(2);
const STUCK_WAIT: Duration = Duration::from_millis(50);

/// 설정 파일에 생긴 일. 글은 보일 때 만든다 (언어를 정하는 데에도 이 파일을 읽는다)
#[derive(Clone, Debug, PartialEq)]
enum Trouble {
    /// 있는데 읽지 못함 → 건드리지 않음
    Unreadable(String),
    /// 내용이 깨져 있음 (보기만 했을 때)
    Broken,
    /// 저장하지 못함 → 파일은 예전 그대로
    NotSaved(String),
    /// 깨진 파일을 남기고 새로 저장함. 이 창이 기억하던 내용으로 되살렸는지
    Replaced { kept: PathBuf, restored: bool },
}

impl Trouble {
    fn text(&self) -> String {
        let (ko, p) = (crate::lang::ko(), path());
        let p = p.display();
        match self {
            Trouble::Unreadable(e) if ko => format!("설정 파일을 읽지 못했습니다. 파일은 그대로 두었습니다: {p} ({e}). 이 파일을 열어 둔 프로그램을 닫고 다시 시도하세요."),
            Trouble::Unreadable(e) => format!("Couldn't read the settings file, so it was left as it is: {p} ({e}). Close any program that has this file open and try again."),
            Trouble::Broken if ko => format!("설정 파일이 깨져 있습니다: {p}. 들락 창을 다시 여세요. 깨진 파일은 따로 남겨 두고 새로 시작합니다."),
            Trouble::Broken => format!("The settings file is damaged: {p}. Reopen the Deullak window; it keeps the damaged file and starts a new one."),
            Trouble::NotSaved(e) if ko => format!("설정을 저장하지 못했습니다: {p} ({e}). 디스크에 빈 공간이 있는지, 멈춘 들락 창이 없는지 확인하고 다시 시도하세요."),
            Trouble::NotSaved(e) => format!("Couldn't save the settings: {p} ({e}). Check that the disk has free space and no Deullak window is frozen, then try again."),
            Trouble::Replaced { kept, restored: true } if ko => format!("설정 파일이 깨져 있어 이 창에 남아 있던 내용으로 다시 저장했습니다. 깨진 파일은 {}에 남겨 두었습니다.", kept.display()),
            Trouble::Replaced { kept, restored: true } => format!("The settings file was damaged, so it was saved again from what this window remembered. The damaged file was kept as {}.", kept.display()),
            Trouble::Replaced { kept, .. } if ko => format!("설정 파일이 깨져 있어 새로 시작했습니다. 컴퓨터 목록과 중계 서버를 다시 넣어야 합니다. 깨진 파일은 {}에 남겨 두었습니다.", kept.display()),
            Trouble::Replaced { kept, .. } => format!("The settings file was damaged, so Deullak started a new one. Add your computers and the relay server again. The damaged file was kept as {}.", kept.display()),
        }
    }
}

/// 아직 알리지 않은 것
static TROUBLE: Mutex<Option<Trouble>> = Mutex::new(None);
/// 마지막으로 생긴 것과 그때 (같은 일은 30초에 한 번만 알린다)
static LAST_TROUBLE: Mutex<Option<(Trouble, Instant)>> = Mutex::new(None);

fn say(t: Trouble) {
    let mut last = LAST_TROUBLE.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref().is_some_and(|(l, at)| *l == t && at.elapsed() < Duration::from_secs(30)) {
        return;
    }
    crate::log!("설정 파일: {t:?}");
    *last = Some((t.clone(), Instant::now()));
    *TROUBLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
}

/// 설정 파일을 읽거나 저장하지 못했으면 그 까닭 (들락 창이 알린다)
pub fn take_trouble() -> Option<String> {
    let t = TROUBLE.lock().unwrap_or_else(|e| e.into_inner()).take();
    t.map(|t| t.text())
}

/// 이 프로세스가 마지막으로 제대로 읽거나 저장한 내용. 읽지 못하는 동안은 이것을 보인다
static GOOD: Mutex<Option<HashMap<PathBuf, Store>>> = Mutex::new(None);

fn good(p: &Path) -> Option<Store> {
    GOOD.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(p).cloned()
}

fn remember(p: &Path, s: &Store) {
    GOOD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(p.to_path_buf(), s.clone());
}

/// 파일 내용과 그것을 해석한 것 (파일이 없으면 둘 다 빈 것)
fn read(p: &Path, patience: Duration) -> Result<(Store, Option<Vec<u8>>), Trouble> {
    let Some(raw) = savefile::read(p, patience).map_err(|e| Trouble::Unreadable(e.to_string()))? else {
        return Ok((Store::default(), None));
    };
    // (메모장 등이 붙인 BOM은 무시)
    let mut s: Store = serde_json::from_slice(raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw)).map_err(|_| Trouble::Broken)?;
    s.normalize();
    Ok((s, Some(raw)))
}

/// 보기만 하기. 읽지 못하면 이 창이 마지막으로 읽은 것
pub fn load() -> Store {
    load_at(&path())
}

fn load_at(p: &Path) -> Store {
    match read(p, LOOK_PATIENCE) {
        Ok((s, _)) => {
            remember(p, &s);
            s
        }
        Err(t) => good(p).unwrap_or_else(|| {
            say(t);
            Store::default()
        }),
    }
}

/// 설정 파일을 읽을 수 있는지. 원격 화면 창은 읽지 못했으면 시작하지 않는다
/// (로그인과 인증서 지문을 빈 것으로 알고 있다가 나중에 저장하면 진짜 것을 덮는다)
pub fn check() -> Result<(), String> {
    read(&path(), READ_PATIENCE).map(drop).map_err(|t| t.text())
}

/// 잠근 채로 다시 읽어서 고친 뒤 저장, 고친 것을 돌려준다.
/// 읽지 못했거나 저장하지 못하면 파일은 그대로이고 돌려준 것에만 들어 있다 (까닭은 take_trouble)
pub fn update(f: impl FnOnce(&mut Store)) -> Store {
    update_at(&path(), f)
}

fn update_at(p: &Path, f: impl FnOnce(&mut Store)) -> Store {
    let (mut s, file) = match open(p) {
        Ok((s, file)) => (s, Ok(file)),
        Err(t) => (good(p).unwrap_or_default(), Err(t)),
    };
    f(&mut s);
    match file.and_then(|file| write(p, &file, &s)) {
        Ok(replaced) => {
            remember(p, &s);
            if let Some(t) = replaced {
                say(t);
            }
        }
        Err(t) => say(t),
    }
    s
}

/// 고치려고 잠그고 읽은 파일
struct Opened {
    _lock: savefile::Lock,
    raw: Option<Vec<u8>>,
    /// 깨져 있었음: 이 창이 기억하던 내용에서 시작하는지
    broken: Option<bool>,
}

fn open(p: &Path) -> Result<(Store, Opened), Trouble> {
    static STUCK: AtomicBool = AtomicBool::new(false);
    let not_saved = |e: std::io::Error| Trouble::NotSaved(e.to_string());
    std::fs::create_dir_all(p.parent().unwrap_or(p)).map_err(not_saved)?;
    let lock = savefile::lock(p, if STUCK.load(Ordering::Relaxed) { STUCK_WAIT } else { LOCK_WAIT });
    STUCK.store(lock.is_err(), Ordering::Relaxed);
    let _lock = lock.map_err(not_saved)?;
    match read(p, READ_PATIENCE) {
        Ok((s, raw)) => Ok((s, Opened { _lock, raw, broken: None })),
        Err(Trouble::Broken) => {
            let mine = good(p);
            let broken = Some(mine.is_some());
            Ok((mine.unwrap_or_default(), Opened { _lock, raw: None, broken }))
        }
        Err(t) => Err(t),
    }
}

/// 달라졌으면 저장한다. 깨진 파일은 먼저 따로 남긴다
fn write(p: &Path, file: &Opened, s: &Store) -> Result<Option<Trouble>, Trouble> {
    let not_saved = |e: std::io::Error| Trouble::NotSaved(e.to_string());
    let text = serde_json::to_vec_pretty(s).map_err(|e| not_saved(e.into()))?;
    if file.raw.as_ref() == Some(&text) {
        return Ok(None);
    }
    let staged = savefile::stage(p, &text).map_err(not_saved)?;
    let Some(restored) = file.broken else {
        return staged.commit().map(|()| None).map_err(not_saved);
    };
    let kept = savefile::keep_broken(p).map_err(not_saved)?;
    if let Err(e) = staged.commit() {
        let _ = std::fs::remove_file(&kept); // 깨진 파일은 아직 제자리에 있다
        return Err(not_saved(e));
    }
    savefile::prune_broken(p, &kept);
    Ok(Some(Trouble::Replaced { kept, restored }))
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 새 호스트 id
pub fn new_id() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("h{ms:x}")
}

/// 인증서 지문을 구분하는 열쇠: "주소:포트" (원격 화면 창의 pins와 같은 모양)
pub fn pin_key(url: &str) -> String {
    url.split_once("://").map(|(_, r)| r).unwrap_or(url).trim_end_matches('/').to_string()
}

fn migrate_legacy_entry(s: &mut Store, c: &crate::config::Config) {
    s.migrated = true;
    if c.url.is_empty() || s.hosts.iter().any(|h| h.url == c.url) {
        return;
    }
    let key = pin_key(&c.url);
    s.hosts.push(HostEntry {
        id: new_id(),
        name: key.split(':').next().unwrap_or("PC").to_string(),
        url: c.url.clone(),
        token: c.token.clone(),
        pin: c.pins.get(&key).cloned().unwrap_or_default(),
        monitor: c.monitor,
        monitor_pref: c.monitor_pref.clone(),
        monitors_seen: c.monitors_seen.clone(),
        wol: saved_wol::sanitize(&c.wol),
        ..Default::default()
    });
    s.normalize();
    s.viewer = Prefs {
        fps: c.fps,
        bitrate: c.bitrate,
        codec: c.codec.clone(),
        vsync: c.vsync,
        syskeys: c.syskeys,
        stats: c.stats,
        audio: c.audio,
        lang: s.viewer.lang.clone(),
        relay: s.viewer.relay.clone(),
        p2p: s.viewer.p2p,
    };
}

/// 처음 한 번: 예전 이름의 설정을 가져온다
/// 1. 이름을 바꾸기 전(Remote)의 통합 설정 %LOCALAPPDATA%\Remote\config.json → 그대로 옮김 (호스트 목록·로그인·기본값)
/// 2. 예전 원격 화면 창(%LOCALAPPDATA%\RemoteDirect)의 주소·토큰·지문·설정 → 호스트 하나로
pub fn migrate_legacy() {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    // (있는지 알 수 없으면 있는 것으로 본다)
    if !path().try_exists().unwrap_or(true)
        && std::env::var_os("DEULLAK_DIR").is_none()
        && let Ok(old) = std::fs::read(local.join("Remote").join("config.json"))
    {
        let _ = std::fs::create_dir_all(dir());
        let _ = savefile::stage(&path(), &old).and_then(|s| s.commit());
    }
    if load().migrated {
        // 예전 모양(길마다 항목)이면 읽으면서 정리된 것(컴퓨터마다 항목)을 저장해 둔다
        update(|_| {});
        return;
    }
    let legacy = local.join("RemoteDirect").join("config.json");
    let old: Option<crate::config::Config> = std::fs::read_to_string(legacy).ok().and_then(|t| serde_json::from_str(&t).ok());
    update(|s| {
        if let Some(c) = &old {
            migrate_legacy_entry(s, c);
        } else {
            s.migrated = true;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(pin_key("https://192.168.0.2:8443"), "192.168.0.2:8443");
        assert_eq!(pin_key("https://host:8443/"), "host:8443");
        let h: HostEntry = serde_json::from_str(r#"{"id":"a","url":"https://x:1"}"#).unwrap();
        assert_eq!(h.monitor, -1);
        let s: Store = serde_json::from_str("{}").unwrap();
        assert_eq!(s.viewer.bitrate, 20);
        assert!(!s.relay_web);
        assert!(s.relay_web_domain.is_empty());
    }

    fn host(id: &str, url: &str, pin: &str, last: u64) -> HostEntry {
        HostEntry { id: id.into(), name: id.into(), url: url.into(), pin: pin.into(), last, token: format!("t-{id}"), ..Default::default() }
    }

    #[test]
    fn old_entries_become_routes_and_merge_by_pin() {
        let mut s = Store {
            hosts: vec![
                host("lan", "https://192.168.0.5:8443/", "aa", 100),
                host("other", "https://10.0.0.9:8443", "bb", 50),
                host("id", "123 456 789", "aa", 300),
                host("ts", "https://100.101.102.103:8443", "aa", 0),
                host("new", "https://192.168.0.7:8443", "", 0),
            ],
            ..Default::default()
        };
        // '다음에'를 누른 것은 합쳐도 남는다 (다시 조르지 않게)
        (s.hosts[0].skip_relay, s.hosts[0].skip_nets) = (true, vec!["n1".into()]);
        s.hosts[2].skip_nets = vec!["n2".into(), "n1".into()];
        s.normalize();
        assert_eq!((s.hosts[0].skip_relay, &s.hosts[0].skip_nets, s.hosts[1].skip_relay), (true, &vec!["n2".to_string(), "n1".into()], false));
        // 지문 aa 셋이 하나로: 가장 최근(id)의 이름·토큰, 자리는 처음 나온 자리
        let ids: Vec<&str> = s.hosts.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["id", "other", "new"]);
        let h = &s.hosts[0];
        assert_eq!(h.name, "id");
        assert_eq!(h.token, "t-id");
        assert_eq!(h.last, 300);
        assert_eq!(h.url, "relay://123456789");
        let urls: Vec<&str> = h.routes.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["relay://123456789", "https://192.168.0.5:8443", "https://100.101.102.103:8443"]);
        assert_eq!(h.routes[1].st.last_ok, 100);
        assert_eq!(h.routes[2].st.ok, 0);
        // 방식: ID는 둘
        let ms = h.methods();
        assert_eq!(ms.len(), 4);
        assert_eq!(ms[0].kind(), Kind::IdDirect);
        assert_eq!(ms[1].kind(), Kind::IdRelay);
        assert_eq!(ms[2].kind(), Kind::Lan);
        assert_eq!(ms[3].kind(), Kind::Tailscale);
        // 다시 해도 그대로
        let before = serde_json::to_string(&s).unwrap();
        s.normalize();
        assert_eq!(before, serde_json::to_string(&s).unwrap());
    }

    #[test]
    fn method_keys_and_kinds() {
        let m = Method { url: "relay://123456789".into(), relay_only: true };
        assert_eq!(m.key(), "relay://123456789#relay");
        assert_eq!(Method::parse(&m.key()), m);
        assert_eq!(Method::parse("https://x.example.com:8443/").url, "https://x.example.com:8443");
        let k = |u: &str| Method::parse(u).kind();
        assert_eq!(k("https://127.0.0.1:8443"), Kind::ThisPc);
        assert_eq!(k("https://172.20.1.2:8443"), Kind::Lan);
        assert_eq!(k("https://desktop-pc:8443"), Kind::Lan);
        assert_eq!(k("https://pc.tail1234.ts.net:8443"), Kind::Tailscale);
        assert_eq!(k("https://203.0.113.5:8443"), Kind::Internet);
        assert_eq!(k("https://home.example.com:8443"), Kind::Internet);
        assert_eq!(k("relay://123456789"), Kind::IdDirect);
    }

    /// 다른 들락 창 노릇: 아래 시험들이 이 시험만 골라 새 프로세스로 띄운다 (설정 폴더가 프로세스마다 하나라서)
    #[test]
    fn window() {
        use std::io::Write;
        let Ok(job) = std::env::var("DEULLAK_TEST_WINDOW") else { return };
        let add = |id: String| update(|s| s.hosts.push(host(&id, "https://192.168.0.5:8443", "", 0)));
        let ready = || {
            println!("ready");
            std::io::stdout().flush().unwrap();
        };
        match job.as_str() {
            "many" => std::thread::scope(|sc| {
                for t in 0..4 {
                    let add = &add;
                    sc.spawn(move || (0..10).for_each(|i| drop(add(format!("{}-{t}-{i}", std::process::id())))));
                }
            }),
            "one" => assert!(add("new".into()).host("new").is_some()),
            "remember" => {
                assert!(load().host("old").is_some());
                ready();
                std::io::stdin().read_line(&mut String::new()).unwrap();
                assert!(load().host("old").is_some()); // 깨진 뒤에도 보고 있던 목록은 그대로
                add("new".into());
            }
            "look" => {
                assert!(check().is_err());
                assert!(load().hosts.is_empty() && take_trouble().is_some() && take_trouble().is_none());
            }
            "freeze" => {
                let _held = savefile::lock(&path(), LOCK_WAIT).unwrap();
                ready();
                std::thread::sleep(Duration::from_secs(60));
            }
            "wait" => {
                let ms = |id: &str| {
                    let t = Instant::now();
                    add(id.into());
                    t.elapsed().as_millis()
                };
                let (a, b) = (ms("1"), ms("2"));
                assert!(a < 3500 && b < 1000 && take_trouble().is_some(), "{a} {b}");
            }
            _ => unreachable!(),
        }
    }

    fn open_window(d: &Path, job: &str) -> std::process::Child {
        use std::process::{Command, Stdio};
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "store::tests::window", "--nocapture"]).env("DEULLAK_TEST_WINDOW", job).env("DEULLAK_DIR", d);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap()
    }

    fn run_window(d: &Path, job: &str) {
        let o = open_window(d, job).wait_with_output().unwrap();
        assert!(o.status.success(), "{job}: {}", String::from_utf8_lossy(&o.stdout));
    }

    fn wait_ready(c: &mut std::process::Child) {
        use std::io::BufRead;
        let out = std::io::BufReader::new(c.stdout.as_mut().unwrap());
        assert!(out.lines().map_while(Result::ok).any(|l| l.ends_with("ready")));
    }

    /// 컴퓨터 하나("old")가 저장된 새 폴더
    fn folder(name: &str) -> (PathBuf, PathBuf, String) {
        let d = std::env::temp_dir().join(format!("deullak-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let s = Store { hosts: vec![host("old", "https://192.168.0.5:8443", "aa", 0)], ..Default::default() };
        let (p, text) = (d.join("config.json"), serde_json::to_string_pretty(&s).unwrap());
        std::fs::write(&p, &text).unwrap();
        (d, p, text)
    }

    fn ids(p: &Path) -> Vec<String> {
        serde_json::from_slice::<Store>(&std::fs::read(p).unwrap()).unwrap().hosts.into_iter().map(|h| h.id).collect()
    }

    #[test]
    fn many_windows_saving_at_once_lose_nothing() {
        let (d, p, _) = folder("many");
        let all: Vec<_> = (0..3).map(|_| open_window(&d, "many")).collect();
        for c in all {
            assert!(c.wait_with_output().unwrap().status.success());
        }
        assert_eq!(ids(&p).len(), 1 + 3 * 4 * 10);
        // 남은 임시 파일이 없다
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|f| f.file_name()).collect();
        assert!(left.iter().all(|n| n == "config.json" || n == "config.json.lock"), "{left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        use std::os::windows::fs::OpenOptionsExt;
        let (d, p, text) = folder("unreadable");
        // 읽기는 막고 바꿔치기는 막지 않는다 (FILE_SHARE_DELETE)
        let hold = || std::fs::OpenOptions::new().read(true).share_mode(4).open(&p).unwrap();
        let held = hold();
        run_window(&d, "one");
        run_window(&d, "look");
        drop(held);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        // 잠깐이면 기다렸다가 저장한다
        let held = hold();
        let c = open_window(&d, "one");
        std::thread::sleep(Duration::from_millis(250));
        drop(held);
        assert!(c.wait_with_output().unwrap().status.success());
        assert_eq!(ids(&p), ["old", "new"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_file_is_kept() {
        use std::io::Write;
        let (d, p, text) = folder("damaged");
        let kept = || {
            let all = std::fs::read_dir(&d).unwrap().flatten().filter(|f| f.file_name().to_string_lossy().starts_with("config.json.broken-"));
            let mut v: Vec<String> = all.map(|f| std::fs::read_to_string(f.path()).unwrap()).collect();
            v.sort();
            v
        };
        let half = &text[..text.len() / 2];
        std::fs::write(&p, half).unwrap();
        run_window(&d, "look"); // 보기만 하면 아무것도 바꾸지 않는다
        assert_eq!((std::fs::read_to_string(&p).unwrap().as_str(), kept()), (half, vec![]));
        run_window(&d, "one");
        assert_eq!((ids(&p), kept()), (vec!["new".to_string()], vec![half.to_string()]));

        // 열려 있던 창은 기억하던 목록으로 되살린다
        std::fs::write(&p, &text).unwrap();
        let mut c = open_window(&d, "remember");
        wait_ready(&mut c);
        std::fs::write(&p, "").unwrap();
        c.stdin.take().unwrap().write_all(b"\n").unwrap();
        assert!(c.wait().unwrap().success());
        assert_eq!((ids(&p), kept()), (vec!["old".to_string(), "new".to_string()], vec![String::new(), half.to_string()]));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_frozen_window_does_not_hold_up_the_others() {
        let (d, p, text) = folder("frozen");
        let mut c = open_window(&d, "freeze");
        wait_ready(&mut c);
        run_window(&d, "wait"); // 기다리다 그만두고, 저장하지 못한 것을 알린다
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        // 그 창이 죽으면 바로 풀린다
        c.kill().unwrap();
        c.wait().unwrap();
        run_window(&d, "one");
        assert_eq!(ids(&p), ["old", "new"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn login_adds_routes_and_removes_only_what_is_gone() {
        let d = std::env::temp_dir().join(format!("deullak-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // (DEULLAK_DIR는 이 시험만 쓴다)
        unsafe { std::env::set_var("DEULLAK_DIR", &d) };
        let mut h = host("a", "https://192.168.0.5:8443", "aa", 0);
        h.routes = vec![
            Route { url: "https://192.168.0.5:8443".into(), auto: true, ..Default::default() },
            Route { url: "https://127.0.0.6:8443".into(), auto: true, ..Default::default() },
            Route { url: "https://my.example.com:8443".into(), auto: false, ..Default::default() },
        ];
        update(|s| s.hosts = vec![h]);
        // 빈 목록이면 아무것도 지우지 않는다 (예전에는 지금 연결한 길 말고는 다 지웠다)
        let count = || load().host("a").unwrap().routes.len();
        set_host_connected("a", "DESKTOP-1", &[], "https://192.168.0.5:8443", None, false);
        assert_eq!((crate::ways::tidy("a", &[], "https://192.168.0.5:8443"), count()), (vec![], 3));
        let told = crate::ways::told(&serde_json::json!({"routes": ["https://192.168.0.9:8443", "relay://123456789"]}));
        set_host_connected("a", "DESKTOP-1", &told, "https://192.168.0.5:8443", None, false);
        assert_eq!(count(), 5);
        update(|s| s.host_mut("a").unwrap().routes.retain(|r| r.url != "https://127.0.0.6:8443"));
        let m = Method { url: "relay://123456789".into(), relay_only: false };
        record_ok("a", &m, "직접(P2P)");
        record_rtt("a", &m, 30, "");
        record_rtt("a", &m, 60, "");
        record_fail("a", &Method { url: "relay://123456789".into(), relay_only: true });
        let s = load();
        let h = s.host("a").unwrap();
        assert_eq!(h.hostname, "DESKTOP-1");
        assert_eq!(h.display_name(), "a");
        let urls: Vec<&str> = h.routes.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://192.168.0.5:8443", "https://my.example.com:8443", "https://192.168.0.9:8443", "relay://123456789"]);
        let st = h.stats(&m);
        assert_eq!((st.ok, st.rtt, st.path.as_str()), (1, 50, "직접(P2P)"));
        assert_eq!(h.stats(&Method { url: m.url.clone(), relay_only: true }).fail, 1);

        // 접속 중에 Tailscale이 켜짐: 넣기만 한다
        add_host_routes("a", &crate::ways::told(&serde_json::json!({"routes": ["https://100.101.102.103:8443"]})));
        assert_eq!(count(), 5);
        // 다음 로그인: 다른 들락 ID를 알려 주면 예전 ID는 없어진 길 (중계 서버를 정하지 않았으니 응답할 수 없다)
        let told = crate::ways::told(&serde_json::json!({"routes": ["https://192.168.0.9:8443", "relay://987654321"]}));
        set_host_connected("a", "", &told, "https://192.168.0.9:8443", None, false);
        assert_eq!(crate::ways::tidy("a", &told, "https://192.168.0.9:8443"), ["relay://123456789"]);
        let s = load();
        let urls: Vec<&str> = s.host("a").unwrap().routes.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://192.168.0.5:8443", "https://my.example.com:8443", "https://192.168.0.9:8443", "https://100.101.102.103:8443", "relay://987654321"]);

        // 잇달아 실패한 것은 되면 처음부터 다시 센다
        let lan = Method::parse("https://192.168.0.9:8443");
        let fails = || load().host("a").unwrap().route(&lan.url).unwrap().failures().0;
        record_fail("a", &lan);
        record_fail("a", &lan);
        assert_eq!(fails(), 2);
        record_ok("a", &lan, "");
        assert_eq!(fails(), 0);
        record_fail("a", &lan);
        assert_eq!((fails(), load().host("a").unwrap().stats(&lan).fail), (1, 3));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn monitor_pref_backward_compat_and_unknown_mode_preserved() {
        use crate::layout::{MonitorPref, ViewMode};

        // 옛 버전 HostEntry 구조 (monitor_pref 필드가 없는 옛 코드가 새 JSON을 읽는 상황 흉내)
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(default)]
        struct LegacyHostEntry {
            id: String,
            url: String,
            monitor: i32,
        }
        impl Default for LegacyHostEntry {
            fn default() -> Self {
                Self { id: String::new(), url: String::new(), monitor: -1 }
            }
        }

        // 1. 옛 저장 파일(monitor_pref 없음)을 새 코드가 읽기
        let old_primary: HostEntry = serde_json::from_str(r#"{"id":"p","url":"https://x:1","monitor":-1}"#).unwrap();
        assert_eq!(old_primary.monitor, -1);
        assert!(old_primary.monitor_pref.is_none());
        let old_second: HostEntry = serde_json::from_str(r#"{"id":"s","url":"https://x:1","monitor":1}"#).unwrap();
        assert_eq!(old_second.monitor, 1);
        assert!(old_second.monitor_pref.is_none());

        // None이면 직렬화에서 monitor_pref 키를 생략 (옛 파일 모양 유지)
        let old_json = serde_json::to_value(&old_primary).unwrap();
        assert!(old_json.get("monitor_pref").is_none());

        // 2. 새 저장(all / pick / single / 미래의 모르는 모드) 왕복 및 옛 코드 호환
        let prefs = [
            MonitorPref::all_in_one(),
            MonitorPref::subset(["id-a", "id-c"]),
            MonitorPref::single("id-b"),
            MonitorPref::from_json(&serde_json::json!({"mode": "future_grid", "selected": ["id1"]})),
        ];
        for pref in prefs {
            let entry = HostEntry {
                id: "h1".into(),
                url: "https://x:8443".into(),
                monitor: -1,
                monitor_pref: Some(pref.clone()),
                ..Default::default()
            };
            let json = serde_json::to_string(&entry).unwrap();
            let roundtrip: HostEntry = serde_json::from_str(&json).unwrap();
            let rt_pref = roundtrip.monitor_pref.unwrap();
            assert_eq!(rt_pref.to_json(), pref.to_json());
            if pref.raw_mode().is_some() {
                assert_eq!(rt_pref.mode(), ViewMode::Single);
                assert_eq!(rt_pref.raw_mode(), Some("future_grid"));
                assert_eq!(rt_pref.selected(), &["id1".to_string()]);
            }
            // 옛 버전 구조로도 오류 없이 읽힘
            let legacy: LegacyHostEntry = serde_json::from_str(&json).unwrap();
            assert_eq!((legacy.id.as_str(), legacy.monitor), ("h1", -1));
        }

        // 3. Config 왕복 (직접 주소 실행 시 config.json)
        let cfg_old: crate::config::Config = serde_json::from_str(r#"{"url":"https://x:1","monitor":2}"#).unwrap();
        assert_eq!((cfg_old.monitor, cfg_old.monitor_pref), (2, None));
        let cfg_new = crate::config::Config {
            url: "https://x:1".into(),
            monitor: -1,
            monitor_pref: Some(MonitorPref::all_in_one()),
            ..Default::default()
        };
        let cfg_json = serde_json::to_string(&cfg_new).unwrap();
        let cfg_rt: crate::config::Config = serde_json::from_str(&cfg_json).unwrap();
        assert_eq!(cfg_rt.monitor_pref.unwrap().mode(), ViewMode::AllInOne);
    }

    #[test]
    fn seen_monitors_roundtrip_and_never_break_the_file() {
        use crate::layout::MonitorInfo;
        let list = MonitorInfo::list_from_json(&serde_json::json!([
            {"index": 0, "id": "aaaaaaaaaaaaaaa1", "name": r"\\.\DISPLAY1", "left": 0, "top": 0, "width": 2560, "height": 1440, "primary": true},
            {"index": 1, "id": "bbbbbbbbbbbbbbb2", "name": r"\\.\DISPLAY2", "left": -1080, "top": -240, "width": 1080, "height": 1920, "primary": false, "scale": 1.25},
        ]));
        assert_eq!(list.len(), 2);

        // 없으면 안 쓰고, 있으면 그대로 돌아온다 (HostEntry와 Config 둘 다)
        assert!(serde_json::to_value(HostEntry::default()).unwrap().get("monitors_seen").is_none());
        assert!(serde_json::to_value(crate::config::Config::default()).unwrap().get("monitors_seen").is_none());
        let h = HostEntry { id: "h".into(), monitors_seen: list.clone(), ..Default::default() };
        let back: HostEntry = serde_json::from_str(&serde_json::to_string(&h).unwrap()).unwrap();
        assert_eq!(back.monitors_seen, list);
        let c = crate::config::Config { monitors_seen: list.clone(), ..Default::default() };
        let back: crate::config::Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.monitors_seen, list);

        // 이 값이 없거나 깨져 있어도 나머지 설정은 읽힌다
        for bad in ["null", "7", r#""x""#, r#"{"a":1}"#, r#"[1,null,{"index":"x"}]"#] {
            let s = format!(r#"{{"id":"h","monitor":1,"monitors_seen":{bad}}}"#);
            let h: HostEntry = serde_json::from_str(&s).unwrap();
            assert_eq!((h.id.as_str(), h.monitor, h.monitors_seen.len()), ("h", 1, 0), "{bad}");
        }
    }

    #[test]
    fn seen_monitors_limits_enforced_on_read_and_write() {
        use crate::layout::MonitorInfo;
        let id64 = "a".repeat(64);
        let id65 = "b".repeat(65);
        let name70: String = "모니터가나다라마바사아자차카타파하".chars().cycle().take(70).collect();
        let name64: String = name70.chars().take(64).collect();
        let mut raw = vec![
            MonitorInfo { index: 0, id: id64.clone(), name: name70.clone(), left: 0, top: 0, width: 0, height: 1080, primary: true, scale: 1.0 },
            MonitorInfo { index: 1, id: id64.clone(), name: name70.clone(), left: 0, top: 0, width: 1920, height: 0, primary: false, scale: 1.0 },
            MonitorInfo { index: 2, id: id65.clone(), name: name70.clone(), left: 0, top: 0, width: 1920, height: 1080, primary: false, scale: 1.0 },
        ];
        for i in 3..22usize {
            raw.push(MonitorInfo { index: i, id: id64.clone(), name: format!("D{i}"), left: 0, top: 0, width: 1280, height: 720, primary: false, scale: 1.0 });
        }

        // 저장할 때 한도 적용 (크기 0 제거, 16대 제한, id 64자 초과 비움, 이름 64자 자름)
        let saved = serde_json::to_value(HostEntry { id: "h".into(), monitors_seen: raw.clone(), ..Default::default() }).unwrap();
        let arr = saved["monitors_seen"].as_array().unwrap();
        assert_eq!(arr.len(), 16);
        assert_eq!((arr[0]["index"].as_u64(), arr[0]["id"].as_str(), arr[0]["name"].as_str()), (Some(2), Some(""), Some(name64.as_str())));
        assert_eq!(arr[1]["id"].as_str(), Some(id64.as_str()));

        // 크기 0인 것만 있으면 저장하지 않는다
        let zero_only = HostEntry { id: "h".into(), monitors_seen: raw[..2].to_vec(), ..Default::default() };
        assert!(serde_json::to_value(&zero_only).unwrap().get("monitors_seen").is_none());

        // 읽을 때도 같은 한도 적용 (HostEntry와 Config 둘 다)
        let json_arr: Vec<serde_json::Value> = raw.iter().map(MonitorInfo::to_json).collect();
        let h_json = serde_json::json!({"id": "h", "monitors_seen": json_arr});
        let h_in: HostEntry = serde_json::from_value(h_json).unwrap();
        assert_eq!(h_in.monitors_seen.len(), 16);
        assert_eq!((h_in.monitors_seen[0].index, h_in.monitors_seen[0].id.as_str(), h_in.monitors_seen[0].name.as_str()), (2, "", name64.as_str()));
        assert_eq!(h_in.monitors_seen[1].id, id64);
        let c_json = serde_json::json!({"url": "https://x:1", "monitors_seen": json_arr});
        let c_in: crate::config::Config = serde_json::from_value(c_json).unwrap();
        assert_eq!(c_in.monitors_seen.len(), 16);
        assert_eq!(c_in.monitors_seen[0].id, "");
    }

    #[test]
    fn merge_copies_monitors_seen_only_for_multi_pref() {
        use crate::layout::{MonitorInfo, MonitorPref};
        let seen_a = MonitorInfo::list_from_json(&serde_json::json!([
            {"index": 0, "id": "id-a", "name": "D1", "left": 0, "top": 0, "width": 1920, "height": 1080, "primary": true},
            {"index": 1, "id": "id-b", "name": "D2", "left": 1920, "top": 0, "width": 1920, "height": 1080, "primary": false},
        ]));
        let seen_b = MonitorInfo::list_from_json(&serde_json::json!([
            {"index": 0, "id": "id-c", "name": "D3", "left": 0, "top": 0, "width": 2560, "height": 1440, "primary": true},
            {"index": 1, "id": "id-d", "name": "D4", "left": 2560, "top": 0, "width": 2560, "height": 1440, "primary": false},
        ]));

        // 1. 여러 대 보기인데 목록이 비어 있으면 다른 항목에서 가져온다
        let m1 = merge(vec![
            HostEntry { id: "new".into(), last: 20, monitor_pref: Some(MonitorPref::all_in_one()), ..Default::default() },
            HostEntry { id: "old".into(), last: 10, monitor_pref: Some(MonitorPref::all_in_one()), monitors_seen: seen_a.clone(), ..Default::default() },
        ]);
        assert_eq!(m1.monitors_seen, seen_a);

        // 2. 이미 자기 목록이 있으면 그대로 유지
        let m2 = merge(vec![
            HostEntry { id: "new".into(), last: 20, monitor_pref: Some(MonitorPref::all_in_one()), monitors_seen: seen_b.clone(), ..Default::default() },
            HostEntry { id: "old".into(), last: 10, monitor_pref: Some(MonitorPref::all_in_one()), monitors_seen: seen_a.clone(), ..Default::default() },
        ]);
        assert_eq!(m2.monitors_seen, seen_b);

        // 3. 한 대 보기·모르는 보기 방식에는 여러 대 목록이 붙지 않는다
        let future = MonitorPref::from_json(&serde_json::json!({"mode": "future_grid", "selected": ["id-a"]}));
        for pref in [MonitorPref::single("id-a"), future] {
            let m3 = merge(vec![
                HostEntry { id: "new".into(), last: 20, monitor_pref: Some(pref), ..Default::default() },
                HostEntry { id: "old".into(), last: 10, monitor_pref: Some(MonitorPref::all_in_one()), monitors_seen: seen_a.clone(), ..Default::default() },
            ]);
            assert!(m3.monitors_seen.is_empty());
        }
        // 새 항목에 설정이 없으면 옛 항목의 설정을 물려받으므로, 옛 항목도 여러 대일 때만 목록을 가져온다
        let m4 = merge(vec![
            HostEntry { id: "new".into(), last: 20, monitor_pref: None, ..Default::default() },
            HostEntry { id: "old".into(), last: 10, monitor_pref: Some(MonitorPref::all_in_one()), monitors_seen: seen_a.clone(), ..Default::default() },
        ]);
        assert_eq!(m4.monitor_pref, Some(MonitorPref::all_in_one()));
        assert_eq!(m4.monitors_seen, seen_a);
        let m5 = merge(vec![
            HostEntry { id: "new".into(), last: 20, monitor_pref: None, ..Default::default() },
            HostEntry { id: "old".into(), last: 10, monitor_pref: Some(MonitorPref::single("id-a")), monitors_seen: seen_a, ..Default::default() },
        ]);
        assert!(m5.monitors_seen.is_empty());
    }

    #[test]
    fn wol_entries_validated_capped_and_compat_with_legacy() {
        let mk = |mac: &str, ip: &str, prefix: u8, kind: &str| WolEntry {
            mac: mac.into(),
            ip: ip.into(),
            prefix,
            kind: kind.into(),
        };
        let raw_json = serde_json::json!({
            "id": "home",
            "url": "https://192.168.50.10:8443",
            "wol": [
                {"mac": "02-aa-bb-cc-dd-11", "ip": "192.168.50.11", "prefix": 24, "kind": "wifi", "name": "IgnoreMe"},
                {"mac": "00:00:00:00:00:00", "ip": "192.168.50.12", "prefix": 24, "kind": "eth"},
                {"mac": "FF:FF:FF:FF:FF:FF", "ip": "192.168.50.13", "prefix": 24, "kind": "eth"},
                {"mac": "01:AA:BB:CC:DD:14", "ip": "192.168.50.14", "prefix": 24, "kind": "eth"},
                {"mac": "02:AA-BB:CC:DD:15", "ip": "192.168.50.15", "prefix": 24, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:16", "ip": "198.51.100.16", "prefix": 24, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:17", "ip": "127.0.0.1", "prefix": 8, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:18", "ip": "169.254.1.1", "prefix": 16, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:19", "ip": "100.64.0.19", "prefix": 10, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:20", "ip": "192.168.50.20", "prefix": 0, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:21", "ip": "192.168.50.21", "prefix": 31, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:22", "ip": "192.168.50.22", "prefix": 32, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:23", "ip": "172.16.0.23", "prefix": 8, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:24", "ip": "192.168.50.24", "prefix": 24, "kind": "bt"},
                {"mac": "02aabbccdd01", "ip": "192.168.50.10", "prefix": 24, "kind": "ETH"},
                {"mac": "02:AA:BB:CC:DD:01", "ip": "192.168.50.10", "prefix": 24, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:02", "ip": "10.0.0.2", "prefix": 24, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:03", "ip": "172.20.1.3", "prefix": 24, "kind": "eth"},
                {"mac": "02:AA:BB:CC:DD:04", "ip": "192.168.51.4", "prefix": 24, "kind": "wifi"}
            ]
        });
        let h: HostEntry = serde_json::from_value(raw_json).unwrap();
        assert_eq!(h.wol.len(), 4);
        assert_eq!(h.wol[0], mk("02:AA:BB:CC:DD:01", "192.168.50.10", 24, "eth"));
        assert_eq!(h.wol[1], mk("02:AA:BB:CC:DD:02", "10.0.0.2", 24, "eth"));
        assert_eq!(h.wol[2], mk("02:AA:BB:CC:DD:03", "172.20.1.3", 24, "eth"));
        assert_eq!(h.wol[3], mk("02:AA:BB:CC:DD:11", "192.168.50.11", 24, "wifi"));

        // 저장할 때도 같은 한도 적용 및 빈/무효 항목 생략
        let over = HostEntry {
            id: "h".into(),
            wol: vec![
                mk("02:AA:BB:CC:DD:01", "192.168.50.1", 24, "wifi"),
                mk("02:AA:BB:CC:DD:02", "192.168.50.2", 24, "eth"),
                mk("02:AA:BB:CC:DD:03", "192.168.50.3", 24, "eth"),
                mk("02:AA:BB:CC:DD:04", "192.168.50.4", 24, "eth"),
                mk("02:AA:BB:CC:DD:05", "192.168.50.5", 24, "eth"),
                mk("00:00:00:00:00:00", "192.168.50.6", 24, "eth"),
            ],
            ..Default::default()
        };
        let saved = serde_json::to_value(&over).unwrap();
        let arr = saved["wol"].as_array().unwrap();
        assert_eq!(arr.len(), 4);
        assert_eq!(arr[0]["mac"], "02:AA:BB:CC:DD:02");
        assert!(arr.iter().all(|v| v["mac"] != "00:00:00:00:00:00"));
        assert!(serde_json::to_value(HostEntry::default()).unwrap().get("wol").is_none());
        let bad_only = HostEntry { wol: vec![mk("00:00:00:00:00:00", "192.168.50.1", 24, "eth")], ..Default::default() };
        assert!(serde_json::to_value(&bad_only).unwrap().get("wol").is_none());

        // 옛 저장 파일(wol 없음)과 깨진 wol 값도 나머지 설정을 그대로 읽는다
        for bad in ["null", "42", r#""x""#, r#"{"mac":"02:AA:BB:CC:DD:01"}"#, r#"[1,null,{"mac":3}]"#] {
            let s = format!(r#"{{"id":"legacy","monitor":1,"wol":{bad}}}"#);
            let h: HostEntry = serde_json::from_str(&s).unwrap();
            assert_eq!((h.id.as_str(), h.monitor, h.wol.len()), ("legacy", 1, 0), "{bad}");
        }
        let no_wol: HostEntry = serde_json::from_str(r#"{"id":"old","url":"https://192.168.50.10:8443"}"#).unwrap();
        assert!(no_wol.wol.is_empty());
        assert!(wol_from_auth_ok(&serde_json::json!({"t": "auth_ok"})).is_none());
        assert!(wol_from_auth_ok(&serde_json::json!({"t": "auth_ok", "wol": []})).is_none());
        assert_eq!(
            wol_from_auth_ok(&serde_json::json!({"t": "auth_ok", "wol": [{"mac": "02-aa-bb-cc-dd-09", "ip": "192.168.50.9", "prefix": 24, "kind": "eth"}]})).unwrap()[0].mac,
            "02:AA:BB:CC:DD:09"
        );
    }

    #[test]
    fn wake_flag_follows_the_last_login() {
        // 예전 파일에는 없다 → 부탁할 수 없는 것으로
        let old = r#"{"hosts": [{"id": "a", "url": "https://192.168.50.10:8443", "pin": "aa", "last": 10}]}"#;
        let mut s: Store = serde_json::from_str(old).unwrap();
        assert!(!s.host("a").unwrap().wake);
        let mut login = |wake| {
            set_host_connected_in(&mut s, "a", "", &[], "https://192.168.50.10:8443", None, wake);
            let text = serde_json::to_string(&s).unwrap();
            (serde_json::from_str::<Store>(&text).unwrap().host("a").unwrap().wake, text.contains("\"wake\""))
        };
        assert_eq!(login(true), (true, true));
        // 예전 버전으로 되돌린 호스트
        assert_eq!(login(false), (false, false));
        // 같은 컴퓨터의 두 항목은 최근에 로그인한 쪽
        let h = |last, wake| HostEntry { last, wake, ..Default::default() };
        assert!(merge(vec![h(10, false), h(20, true)]).wake);
        assert!(!merge(vec![h(20, false), h(10, true)]).wake);
    }

    /// 최신 대기 모드 노트북: 예전에 저장한 와이파이 주소가 로그인 한 번으로 못 쓰는 것이 된다.
    /// 아무 말도 하지 않는 예전 호스트면 그대로 둔다
    #[test]
    fn a_pc_that_cannot_be_woken_loses_its_old_address() {
        let card = |kind: &str| serde_json::json!({"mac": "02:AA:BB:CC:DD:01", "ip": "192.168.50.10", "prefix": 24, "kind": kind});
        let mut s = Store { hosts: vec![HostEntry { id: "a".into(), ..Default::default() }], ..Default::default() };
        // 로그인하고, 저장했다가 다시 읽은 것
        let mut login = |auth_ok: serde_json::Value| {
            set_host_connected_in(&mut s, "a", "", &[], "", wol_from_auth_ok(&auth_ok).as_deref(), true);
            s = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
            let h = s.host("a").unwrap();
            (h.wakeable().iter().map(|e| e.kind.clone()).collect::<Vec<_>>(), h.wol.len())
        };
        assert_eq!(login(serde_json::json!({"wol": [card("wifi")]})), (vec!["wifi".to_string()], 1));
        assert_eq!(login(serde_json::json!({})), (vec!["wifi".to_string()], 1), "예전 호스트");
        assert_eq!(login(serde_json::json!({"wol": [card("net")]})), (vec![], 1), "네트워크는 남는다");
        assert_eq!(login(serde_json::json!({})), (vec![], 1));
        // 유선을 꽂고 접속하면 다시 깨울 수 있다
        assert_eq!(login(serde_json::json!({"wol": [card("eth"), card("net")]})).0, ["eth"]);
    }

    #[test]
    fn old_host_preserves_saved_wol_and_merge_and_migrate() {
        let w_a = vec![WolEntry { mac: "02:AA:BB:CC:DD:01".into(), ip: "192.168.50.10".into(), prefix: 24, kind: "eth".into() }];
        let w_b = vec![WolEntry { mac: "02:AA:BB:CC:DD:02".into(), ip: "192.168.50.20".into(), prefix: 24, kind: "wifi".into() }];

        // 옛 호스트가 wol을 안 보내면(None) 저장해 둔 목록 유지, 새 목록이 오면 갱신
        let mut s = Store {
            hosts: vec![HostEntry { id: "a".into(), url: "https://192.168.50.10:8443".into(), wol: w_a.clone(), ..Default::default() }],
            ..Default::default()
        };
        set_host_connected_in(&mut s, "a", "Home-PC", &[], "https://192.168.50.10:8443", None, false);
        assert_eq!(s.host("a").unwrap().wol, w_a);
        set_host_connected_in(&mut s, "a", "Home-PC", &[], "https://192.168.50.10:8443", Some(&[]), false);
        assert_eq!(s.host("a").unwrap().wol, w_a);
        set_host_connected_in(&mut s, "a", "Home-PC", &[], "https://192.168.50.10:8443", Some(&w_b), false);
        assert_eq!(s.host("a").unwrap().wol, w_b);

        // 합치기(merge): 새 항목이 비었으면 옛 항목에서 가져오고, 둘 다 있으면 최근 것을 유지
        let m1 = merge(vec![
            HostEntry { id: "new".into(), last: 20, ..Default::default() },
            HostEntry { id: "old".into(), last: 10, wol: w_a.clone(), ..Default::default() },
        ]);
        assert_eq!(m1.wol, w_a);
        let m2 = merge(vec![
            HostEntry { id: "new".into(), last: 20, wol: w_b.clone(), ..Default::default() },
            HostEntry { id: "old".into(), last: 10, wol: w_a.clone(), ..Default::default() },
        ]);
        assert_eq!(m2.wol, w_b);

        // 옛 형식 옮기기(migrate_legacy): Config.wol도 함께 옮겨진다
        let mut mig = Store::default();
        let old_cfg = crate::config::Config {
            url: "https://192.168.50.10:8443".into(),
            wol: w_a.clone(),
            ..Default::default()
        };
        migrate_legacy_entry(&mut mig, &old_cfg);
        assert_eq!(mig.hosts.len(), 1);
        assert_eq!(mig.hosts[0].wol, w_a);
    }
}
