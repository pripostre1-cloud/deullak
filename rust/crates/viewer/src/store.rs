//! 들락의 사용자 설정 (%LOCALAPPDATA%\Deullak\config.json): 저장된 호스트 목록과 원격 화면 기본값.
//!
//! 메인 창과 원격 화면 창(Deullak.exe --view --host <id>) 두 프로세스가 같이 쓰므로, 고칠 때마다 다시 읽어서
//! 고친 뒤 바꿔치기로 저장한다 (반쯤 쓴 파일이 보이지 않게).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 저장된 호스트 하나
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct HostEntry {
    pub id: String,
    pub name: String,
    /// https://주소:포트
    pub url: String,
    /// 로그인 토큰 (호스트가 준 것, 7일)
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
            url: String::new(),
            token: String::new(),
            pin: String::new(),
            last: 0,
            monitor: -1,
        }
    }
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

/// %LOCALAPPDATA%\Deullak (시험용: DEULLAK_DIR)
pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DEULLAK_DIR") {
        return PathBuf::from(d);
    }
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("Deullak")
}

pub fn load() -> Store {
    std::fs::read_to_string(dir().join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()) // (메모장 등이 붙인 BOM은 무시)
        .unwrap_or_default()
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
            last: 0,
            monitor: c.monitor,
        });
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
}
