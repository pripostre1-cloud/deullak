//! 들락의 사용자 설정 (%LOCALAPPDATA%\Deullak\config.json): 저장된 호스트 목록과 원격 화면 기본값.
//!
//! 메인 창과 원격 화면 창(Deullak.exe --view --host <id>) 두 프로세스가 같이 쓰므로, 고칠 때마다 다시 읽어서
//! 고친 뒤 바꿔치기로 저장한다 (반쯤 쓴 파일이 보이지 않게).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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
            self.routes.insert(0, Route { url: self.url.clone(), auto: false, st, st_relay: Stats::default() });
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
    /// 호스트가 알려 준 길 (사용자가 넣은 길이 아님) — 호스트가 더는 알려 주지 않으면 지운다
    pub auto: bool,
    /// 이 길로 연결한 기록 (들락 ID는 직접 연결(P2P)을 먼저 시도한 연결)
    pub st: Stats,
    /// 들락 ID를 중계로만 연결한 기록
    pub st_relay: Stats,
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
    a.last_ok = a.last_ok.max(b.last_ok);
    a.last_fail = a.last_fail.max(b.last_fail);
}

/// 연결 기록 남기기 (메인 창·원격 화면 창): 성공 — 실제로 지난 길
pub fn record_ok(id: &str, m: &Method, path: &str) {
    update(|s| {
        if let Some(st) = stats_mut(s, id, m) {
            st.ok = st.ok.saturating_add(1);
            st.last_ok = unix_now();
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
        }
    });
}

fn stats_mut<'a>(s: &'a mut Store, id: &str, m: &Method) -> Option<&'a mut Stats> {
    let h = s.host_mut(id)?;
    let r = h.routes.iter_mut().find(|r| r.url == m.url)?;
    Some(if m.relay_only { &mut r.st_relay } else { &mut r.st })
}

/// 호스트가 로그인 때 알려 준 컴퓨터 이름과 길들을 저장: 호스트가 알려 준 길(auto)은 이번 목록으로 바꾸고
/// (지금 연결한 길과 사용자가 넣은 길은 남김), 새 길은 더한다
pub fn set_host_routes(id: &str, hostname: &str, routes: &[String], current: &str) {
    let routes: Vec<String> = routes.iter().map(|r| norm_route(r)).filter(|r| !r.is_empty()).collect();
    update(|s| {
        let Some(h) = s.host_mut(id) else { return };
        if !hostname.is_empty() {
            h.hostname = hostname.to_string();
        }
        h.routes.retain(|r| !r.auto || r.url == current || routes.contains(&r.url));
        for u in routes {
            if !h.routes.iter().any(|r| r.url == u) {
                h.routes.push(Route { url: u, auto: true, ..Default::default() });
            }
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

pub fn load() -> Store {
    let mut s: Store = std::fs::read_to_string(dir().join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()) // (메모장 등이 붙인 BOM은 무시)
        .unwrap_or_default();
    s.normalize();
    s
}

pub fn save(s: &Store) -> Result<(), String> {
    let d = dir();
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    let tmp = d.join(format!("config.json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, d.join("config.json")).map_err(|e| e.to_string())
}

/// 다시 읽어서 고친 뒤 저장, 고친 것을 돌려준다
pub fn update(f: impl FnOnce(&mut Store)) -> Store {
    let mut s = load();
    f(&mut s);
    let _ = save(&s);
    s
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

/// 처음 한 번: 예전 이름의 설정을 가져온다
/// 1. 이름을 바꾸기 전(Remote)의 통합 설정 %LOCALAPPDATA%\Remote\config.json → 그대로 옮김 (호스트 목록·로그인·기본값)
/// 2. 예전 원격 화면 창(%LOCALAPPDATA%\RemoteDirect)의 주소·토큰·지문·설정 → 호스트 하나로
pub fn migrate_legacy() {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    let new_cfg = dir().join("config.json");
    let old_cfg = local.join("Remote").join("config.json");
    if !new_cfg.exists() && old_cfg.exists() && std::env::var_os("DEULLAK_DIR").is_none() {
        let _ = std::fs::create_dir_all(dir());
        let _ = std::fs::copy(&old_cfg, &new_cfg);
    }
    let s = load();
    if s.migrated {
        // 예전 모양(길마다 항목)이면 읽으면서 정리된 것(컴퓨터마다 항목)을 저장해 둔다
        if dir().join("config.json").exists() {
            let _ = save(&s);
        }
        return;
    }
    let legacy = local.join("RemoteDirect").join("config.json");
    let old: Option<crate::config::Config> = std::fs::read_to_string(legacy).ok().and_then(|t| serde_json::from_str(&t).ok());
    update(|s| {
        s.migrated = true;
        let Some(c) = old else { return };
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
        s.normalize();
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

    #[test]
    fn host_routes_replace_auto_keep_manual_and_current() {
        let d = std::env::temp_dir().join(format!("deullak-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // (DEULLAK_DIR는 이 시험만 쓴다)
        unsafe { std::env::set_var("DEULLAK_DIR", &d) };
        let mut h = host("a", "https://192.168.0.5:8443", "aa", 0);
        h.routes = vec![
            Route { url: "https://192.168.0.5:8443".into(), auto: true, ..Default::default() },
            Route { url: "https://192.168.0.6:8443".into(), auto: true, ..Default::default() },
            Route { url: "https://my.example.com:8443".into(), auto: false, ..Default::default() },
        ];
        save(&Store { hosts: vec![h], ..Default::default() }).unwrap();
        set_host_routes("a", "DESKTOP-1", &["https://192.168.0.9:8443".into(), "relay://123456789".into()], "https://192.168.0.5:8443");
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
        let _ = std::fs::remove_dir_all(&d);
    }
}
