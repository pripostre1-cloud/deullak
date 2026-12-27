//! 원격 화면 창의 설정과 로그 파일.
//! 메인 창에서 띄웠으면(--host <id>) 통합 설정(store.rs), 주소를 직접 주고 띄웠으면(Deullak.exe <주소>)
//! %LOCALAPPDATA%\Deullak\direct\config.json (시험용: REMOTE_DIRECT_DIR).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub url: String,
    pub token: String,
    /// 자체 서명 인증서 지문 (호스트:포트 → sha256 hex)
    pub pins: HashMap<String, String>,
    /// 0 = 이 기기 화면 주사율
    pub fps: u32,
    pub bitrate: u32,
    pub codec: String,
    pub vsync: bool,
    pub syskeys: bool,
    pub stats: bool,
    pub audio: bool,
    pub monitor: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_pref: Option<crate::layout::MonitorPref>,
    /// 여러 대 보기로 저장돼 있을 때, 마지막으로 본 호스트의 모니터 목록 (다음 접속을 처음부터 여러 대로 시작하려고)
    #[serde(default, with = "crate::layout::saved_list", skip_serializing_if = "crate::layout::saved_list::is_empty")]
    pub monitors_seen: Vec<crate::layout::MonitorInfo>,
    /// 같은 집 네트워크 깨우기용 카드 목록 (직접 주소로 실행할 때 저장)
    #[serde(default, with = "crate::store::saved_wol", skip_serializing_if = "crate::store::saved_wol::is_empty")]
    pub wol: Vec<crate::store::WolEntry>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            url: String::new(),
            token: String::new(),
            pins: HashMap::new(),
            fps: 0,
            bitrate: 20,
            codec: "h264".into(),
            vsync: false,
            syskeys: true,
            stats: false,
            audio: true,
            monitor: -1,
            monitor_pref: None,
            monitors_seen: Vec::new(),
            wol: Vec::new(),
        }
    }
}

/// 메인 창이 띄운 원격 화면 창 (--host <id>): 설정은 통합 설정(store.rs)의 그 호스트 항목과 공통 기본값
static HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_host(id: String) {
    let _ = HOST.set(id);
}

pub fn host_id() -> Option<&'static str> {
    HOST.get().map(String::as_str)
}

/// 메인 창이 연결 직전에 고른 연결 방식 (--via <길>[#relay])
static VIA: std::sync::OnceLock<crate::store::Method> = std::sync::OnceLock::new();

pub fn set_via(key: &str) {
    let _ = VIA.set(crate::store::Method::parse(key));
}

pub fn via() -> Option<&'static crate::store::Method> {
    VIA.get()
}

/// 이번 연결의 방식 (기록용): 고른 방식, 없으면 그 길로 직접 연결 먼저
fn method(url: &str) -> crate::store::Method {
    match via() {
        Some(m) if m.url == url => m.clone(),
        _ => crate::store::Method { url: crate::store::norm_route(url), relay_only: false },
    }
}

static NOTED_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static NOTED_FAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 로그인됨 (auth_ok): 호스트가 알려 준 컴퓨터 이름·길을 저장하고, 이 방식의 성공을 한 번 기록
pub fn note_connected(url: &str, auth_ok: &serde_json::Value) {
    let Some(id) = host_id() else { return };
    // 예전 호스트는 routes·wol을 주지 않는다 → 저장된 값을 그대로 둔다
    let wol = crate::store::wol_from_auth_ok(auth_ok);
    crate::store::set_host_connected(
        id,
        auth_ok["host"].as_str().unwrap_or(""),
        &crate::ways::told(auth_ok),
        &crate::store::norm_route(url),
        wol.as_deref(),
        auth_ok["wake"].as_bool() == Some(true),
    );
    if !NOTED_OK.swap(true, std::sync::atomic::Ordering::Relaxed) {
        crate::store::record_ok(id, &method(url), crate::net::path_code());
    }
}

/// 메인 창 목록에서 이 컴퓨터에 붙인 이름 (창 제목·막대에 씀). 정하지 않았거나 주소만 주고 띄웠으면 None
pub fn saved_name() -> Option<String> {
    let id = host_id()?;
    crate::store::load().host(id).map(|h| h.name.trim().to_string()).filter(|n| !n.is_empty())
}

/// 메인 창에서 띄웠고 저장된 깨우기 주소가 있으면 그 컴퓨터의 id (‘PC 깨우기’를 보일지)
pub fn wake_id() -> Option<String> {
    let s = crate::store::load();
    let h = s.host(host_id()?)?;
    (!h.wakeable().is_empty()).then(|| h.id.clone())
}

/// 연결 중에 잰 왕복 지연 기록 (원격 화면 창이 가끔 부름)
pub fn note_rtt(url: &str, rtt_ms: f64) {
    let Some(id) = host_id() else { return };
    if rtt_ms.is_finite() && rtt_ms > 0.0 {
        crate::store::record_rtt(id, &method(url), rtt_ms.round().max(1.0) as u32, crate::net::path_code());
    }
}

/// 한 번도 연결되지 못하고 실패: 이 방식의 실패를 한 번 기록
pub fn note_failed(url: &str) {
    let Some(id) = host_id() else { return };
    if !NOTED_OK.load(std::sync::atomic::Ordering::Relaxed) && !NOTED_FAIL.swap(true, std::sync::atomic::Ordering::Relaxed) {
        crate::store::record_fail(id, &method(url));
    }
}

/// 설정·클립보드 파일 폴더. 메인 창에서 띄웠으면 %LOCALAPPDATA%\Deullak, 주소만 주고 띄웠으면 그 안의 direct
pub fn dir() -> PathBuf {
    if host_id().is_some() {
        return crate::store::dir();
    }
    if let Some(d) = std::env::var_os("REMOTE_DIRECT_DIR") {
        return PathBuf::from(d); // 시험용
    }
    crate::store::dir().join("direct")
}

pub fn load() -> Config {
    if let Some(id) = host_id() {
        let s = crate::store::load();
        let h = s.hosts.iter().find(|h| h.id == id).cloned().unwrap_or_default();
        // 메인 창이 연결 방식을 골랐으면 그 길로 (같은 컴퓨터라 인증서 지문·로그인 토큰은 길과 상관없이 같다)
        let url = via().map(|m| m.url.clone()).unwrap_or_else(|| h.url.clone());
        let mut pins = HashMap::new();
        if !h.pin.is_empty() {
            pins.insert(crate::store::pin_key(&url), h.pin.clone());
        }
        let p = s.viewer;
        return Config {
            url,
            token: h.token,
            pins,
            fps: p.fps,
            bitrate: p.bitrate,
            codec: p.codec,
            vsync: p.vsync,
            syskeys: p.syskeys,
            stats: p.stats,
            audio: p.audio,
            monitor: h.monitor,
            monitor_pref: h.monitor_pref,
            monitors_seen: h.monitors_seen,
            wol: h.wol,
        };
    }
    std::fs::read(dir().join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// 시작하기 전에: 설정을 읽을 수 있는지. 읽지 못한 채 시작하면 빈 로그인과 인증서 지문을 저장해 진짜 것을 덮는다
pub fn check() -> Result<(), String> {
    if host_id().is_some() { crate::store::check() } else { check_direct(&dir().join("config.json")) }
}

/// 주소만 주고 띄웠을 때의 설정 파일. 깨졌으면 이름을 바꿔 남기고 새로 시작한다
fn check_direct(p: &std::path::Path) -> Result<(), String> {
    use crate::savefile::{keep_broken, prune_broken, read};
    let fail = |e: std::io::Error| {
        let what = crate::lang::t("설정 파일을 읽지 못했습니다. 이 파일을 열어 둔 프로그램을 닫고 다시 시도하세요.", "Couldn't read the settings file. Close any program that has it open and try again.");
        format!("{what}\n{} ({e})", p.display())
    };
    let Some(b) = read(p, std::time::Duration::from_millis(500)).map_err(fail)? else { return Ok(()) };
    if serde_json::from_slice::<Config>(&b).is_err() {
        let kept = keep_broken(p).map_err(fail)?;
        std::fs::remove_file(p).map_err(fail)?;
        prune_broken(p, &kept);
        log_line(&format!("설정 파일이 깨져 있어 새로 시작함. 깨진 파일: {}", kept.display()));
    }
    Ok(())
}

pub fn save(cfg: &Config) {
    if let Some(id) = host_id() {
        crate::store::update(|s| {
            if let Some(h) = s.hosts.iter_mut().find(|h| h.id == id) {
                if !cfg.url.is_empty() {
                    h.url = cfg.url.clone(); // 마지막으로 쓴 길 (로그인 창에서 주소를 바꿀 수도 있다 — 새 길이면 길 목록에 더해짐)
                }
                h.token = cfg.token.clone();
                if let Some(p) = cfg.pins.get(&crate::store::pin_key(&h.url)) {
                    h.pin = p.clone();
                }
                h.monitor = cfg.monitor;
                h.monitor_pref = cfg.monitor_pref.clone();
                h.monitors_seen = cfg.monitors_seen.clone();
            }
            s.viewer = crate::store::Prefs {
                fps: cfg.fps,
                bitrate: cfg.bitrate,
                codec: cfg.codec.clone(),
                vsync: cfg.vsync,
                syskeys: cfg.syskeys,
                stats: cfg.stats,
                audio: cfg.audio,
                lang: s.viewer.lang.clone(),
                relay: s.viewer.relay.clone(),
                p2p: s.viewer.p2p,
            };
        });
        return;
    }
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    if let Ok(s) = serde_json::to_string_pretty(cfg) {
        let _ = crate::savefile::stage(&d.join("config.json"), s.as_bytes()).and_then(|s| s.commit());
    }
}

pub fn normalize_url(u: &str) -> String {
    let u = u.trim();
    // 9자리 ID ("123 456 789") → 중계 서버를 거치는 호스트
    if let Some(id) = relay::proto::normalize_id(u) {
        return format!("relay://{id}");
    }
    let u = if !u.is_empty() && !u.contains("://") { format!("https://{u}") } else { u.to_string() };
    u.trim_end_matches('/').to_string()
}

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn init_log() {
    // 메인 창에서 띄웠으면 %LOCALAPPDATA%\Deullak\logs\view-<호스트 id>.log, 아니면 예전처럼 direct.log
    let (d, name) = match host_id() {
        Some(id) => (dir().join("logs"), format!("view-{id}.log")),
        None => (dir(), "direct.log".to_string()),
    };
    let _ = std::fs::create_dir_all(&d);
    if host_id().is_some() {
        // 지난번 접속의 로그는 하나 남겨 둔다 (문제가 있었던 접속을 다시 열기 전에 볼 수 있게)
        let cur = d.join(&name);
        let prev = d.join(name.replace(".log", ".prev.log"));
        let _ = std::fs::remove_file(&prev);
        let _ = std::fs::rename(&cur, &prev);
    }
    // 로그 파일을 열 수 없으면 (다른 프로그램이 잡고 있거나, 다른 실행 환경에서 만든 파일이라 권한이 다르거나)
    // 로그 없이 돌지 말고 다른 이름으로라도 남긴다. 왜 못 열었는지도 첫 줄에 적는다.
    let (f, why) = match std::fs::File::create(d.join(&name)) {
        Ok(f) => (Some(f), None),
        Err(e) => (std::fs::File::create(d.join(format!("direct-{}.log", std::process::id()))).ok(), Some(e)),
    };
    *LOG.lock().unwrap() = f;
    if let Some(e) = why {
        log_line(&format!("{name}을 열지 못해 이 파일에 씁니다: {e}"));
    }
}

pub fn log_line(s: &str) {
    if let Ok(mut g) = LOG.lock() {
        if let Some(f) = g.as_mut() {
            let t = crate::now_ms() / 1000.0;
            let _ = writeln!(f, "{t:9.3} {s}");
        }
    }
}

#[macro_export]
macro_rules! log {
    ($($a:tt)*) => { $crate::config::log_line(&format!($($a)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 주소만 주고 띄운 창: 읽지 못하면 시작하지 않고, 깨졌으면 원본을 남기고 새로 시작한다
    #[test]
    fn a_window_without_the_list_never_overwrites_what_it_could_not_read() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = std::env::temp_dir().join(format!("deullak-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("config.json");
        let names = || std::fs::read_dir(&d).unwrap().flatten().map(|f| f.file_name().into_string().unwrap()).collect::<Vec<_>>();
        assert_eq!((check_direct(&p), names()), (Ok(()), vec![]));
        std::fs::write(&p, r#"{"url": "https://192.0.2.5:8443", "token": "t"}"#).unwrap();
        assert_eq!((check_direct(&p), names()), (Ok(()), vec!["config.json".to_string()]));
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&p).unwrap();
        assert!(check_direct(&p).unwrap_err().contains("config.json"));
        drop(held);
        std::fs::write(&p, "{broken").unwrap();
        assert_eq!(check_direct(&p), Ok(()));
        let left = names();
        assert!(left.len() == 1 && left[0].starts_with("config.json.broken-"), "{left:?}");
        assert_eq!(std::fs::read_to_string(d.join(&left[0])).unwrap(), "{broken");
        let _ = std::fs::remove_dir_all(&d);
    }
}
