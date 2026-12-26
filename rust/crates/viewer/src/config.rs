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
    let routes: Vec<String> =
        auth_ok["routes"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    // 예전 호스트는 routes·wol을 주지 않는다 → 저장된 값을 그대로 둔다
    let wol = crate::store::wol_from_auth_ok(auth_ok);
    crate::store::set_host_connected(
        id,
        auth_ok["host"].as_str().unwrap_or(""),
        &routes,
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
    (!crate::store::saved_wol::is_empty(&h.wol)).then(|| h.id.clone())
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
    std::fs::read_to_string(dir().join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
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
        let _ = std::fs::write(d.join("config.json"), s);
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
