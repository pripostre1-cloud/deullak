//! 설정 파일 (%LOCALAPPDATA%\RemoteDirect\config.json)과 로그 파일.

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
        }
    }
}

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("REMOTE_DIRECT_DIR") {
        return PathBuf::from(d); // 시험용
    }
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("RemoteDirect")
}

pub fn load() -> Config {
    std::fs::read_to_string(dir().join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(cfg: &Config) {
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    if let Ok(s) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(d.join("config.json"), s);
    }
}

pub fn normalize_url(u: &str) -> String {
    let u = u.trim();
    let u = if !u.is_empty() && !u.contains("://") { format!("https://{u}") } else { u.to_string() };
    u.trim_end_matches('/').to_string()
}

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn init_log() {
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    // direct.log를 열 수 없으면 (다른 프로그램이 잡고 있거나, 다른 실행 환경에서 만든 파일이라 권한이 다르거나)
    // 로그 없이 돌지 말고 다른 이름으로라도 남긴다. 왜 못 열었는지도 첫 줄에 적는다.
    let (f, why) = match std::fs::File::create(d.join("direct.log")) {
        Ok(f) => (Some(f), None),
        Err(e) => (std::fs::File::create(d.join(format!("direct-{}.log", std::process::id()))).ok(), Some(e)),
    };
    *LOG.lock().unwrap() = f;
    if let Some(e) = why {
        log_line(&format!("direct.log를 열지 못해 이 파일에 씁니다: {e}"));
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
