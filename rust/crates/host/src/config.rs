//! 호스트 설정과 비밀번호·인증서 — 파이썬 호스트(host/config.py)와 같은 파일을 그대로 쓴다.
//!
//! - config.json: bind, port, tls, password_hash ("scrypt$<salt b64>$<dk b64>", n=2^14 r=8 p=1 dklen=32)
//! - cert.pem / key.pem: 자체 서명 인증서 (뷰어들이 지문을 저장해 두므로 같은 것을 써야 계속 접속된다)

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use viewer::lang::Lang;

#[derive(Clone, Debug)]
pub struct HostConfig {
    pub bind: String,
    pub port: u16,
    pub tls: bool,
    pub password_hash: Option<String>,
    /// 인터넷 너머 연결: 중계 서버 연결 문자열 "주소:포트#키" (없으면 중계 안 씀)
    pub relay: Option<String>,
    /// 중계 서버에 등록하는 ID (9자리, 설정에 없으면 이 PC에서 만든 것)
    pub relay_id: String,
    /// 휴대폰 브라우저도 중계 서버를 거쳐 받음 (기본 꺼짐)
    pub relay_web: bool,
    /// 브라우저 주소에 쓸 내 도메인 (비면 sslip.io 자동 주소)
    pub relay_web_domain: String,
}

/// 브라우저 주소 (중계 서버 + 꼬리표). 이 PC가 중계 서버라서 127.0.0.1로 붙어 있으면 바깥 주소로 만든다
pub fn web_url(dir: &Path, rc: &relay::RelayCfg, id: &str, domain: &str) -> Result<String, relay::proto::WebUrlErr> {
    let local = rc.addr.starts_with("127.0.0.1:") || rc.addr.starts_with("localhost:");
    let rs = relay_server(dir);
    let addr = if local && rs.enabled && !rs.public.trim().is_empty() { format!("{}:{}", rs.public.trim(), rs.port) } else { rc.addr.clone() };
    relay::proto::web_url(&addr, &rc.key, id, domain)
}

pub fn load(dir: &Path) -> HostConfig {
    let v = read_value(dir);
    HostConfig {
        bind: v["bind"].as_str().unwrap_or("0.0.0.0").to_string(),
        port: v["port"].as_u64().unwrap_or(8443) as u16,
        tls: v["tls"].as_bool().unwrap_or(true),
        password_hash: v["password_hash"].as_str().map(String::from),
        relay: v["relay"].as_str().filter(|s| !s.trim().is_empty()).map(String::from),
        relay_id: v["relay_id"].as_str().and_then(relay::proto::normalize_id).unwrap_or_else(machine_id),
        relay_web: v["relay_web"].as_bool().unwrap_or(false),
        relay_web_domain: v["relay_web_domain"].as_str().and_then(relay::proto::clean_domain).unwrap_or_default(),
    }
}

/// "이 PC를 중계 서버로" 설정 (설치된 호스팅의 config.json "relay_server")
#[derive(Clone, Debug, Default)]
pub struct RelayServerCfg {
    pub enabled: bool,
    pub port: u16,
    /// 중계 키 (base64)
    pub key: String,
    /// 바깥에서 이 PC에 닿는 주소 (공유기 DDNS 이름이나 공인 IP) — 연결 문자열에 쓴다
    pub public: String,
}

impl RelayServerCfg {
    /// 다른 기기에 넣을 연결 문자열 (외부 주소·키가 있을 때)
    pub fn string(&self) -> Option<String> {
        let key = relay::proto::decode_key(&self.key)?;
        let public = self.public.trim();
        (!public.is_empty()).then(|| relay::RelayCfg { addr: format!("{public}:{}", self.port), key }.string())
    }

    /// 이 PC의 호스트가 자기 중계 서버에 붙을 때 쓰는 연결 문자열 (공유기를 거치지 않게 127.0.0.1)
    pub fn local_string(&self) -> Option<String> {
        let key = relay::proto::decode_key(&self.key)?;
        Some(relay::RelayCfg { addr: format!("127.0.0.1:{}", self.port), key }.string())
    }
}

pub fn relay_server(dir: &Path) -> RelayServerCfg {
    let v = read_value(dir);
    let r = &v["relay_server"];
    RelayServerCfg {
        enabled: r["enabled"].as_bool().unwrap_or(false),
        port: r["port"].as_u64().filter(|p| (1024..=65535).contains(p)).unwrap_or(relay::proto::DEFAULT_PORT as u64) as u16,
        key: r["key"].as_str().unwrap_or("").to_string(),
        public: r["public"].as_str().unwrap_or("").to_string(),
    }
}

/// 이 PC의 중계 ID: Windows MachineGuid로 만든 9자리 숫자 — 같은 PC면 설치형·설치 없이 어느 쪽이든 같은 ID
pub fn machine_id() -> String {
    use sha2::{Digest, Sha256};
    let guid = machine_guid().unwrap_or_else(|| std::env::var("COMPUTERNAME").unwrap_or_default());
    let h = Sha256::digest(format!("deullak-relay-id|{guid}").as_bytes());
    let n = u64::from_le_bytes(h.as_slice()[..8].try_into().unwrap_or([0; 8]));
    format!("{}", 100_000_000 + n % 900_000_000)
}

/// HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid (일반 사용자도 읽을 수 있음)
fn machine_guid() -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::w;
    let mut buf = [0u16; 128];
    let mut len = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Cryptography"),
            w!("MachineGuid"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
            Some(&mut len),
        )
    };
    if r.is_err() {
        return None;
    }
    let n = (len as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..n])).filter(|s| !s.is_empty())
}

fn scrypt_params() -> scrypt::Params {
    scrypt::Params::new(14, 8, 1, 32).expect("scrypt 설정")
}

/// 비밀번호 확인 (scrypt라서 수십 ms 걸림 — 비동기 쪽에서는 spawn_blocking으로)
pub fn verify_password(pw: &str, stored: Option<&str>) -> bool {
    let (Some(stored), false) = (stored, pw.is_empty()) else { return false };
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 3 || parts[0] != "scrypt" {
        return false;
    }
    let (Ok(salt), Ok(expected)) = (STANDARD.decode(parts[1]), STANDARD.decode(parts[2])) else { return false };
    let mut dk = vec![0u8; expected.len().max(1)];
    if scrypt::scrypt(pw.as_bytes(), &salt, &scrypt_params(), &mut dk).is_err() {
        return false;
    }
    // 같은 시간이 걸리게 비교
    dk.len() == expected.len() && dk.iter().zip(&expected).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

/// 새 비밀번호 해시 (같은 형식)
pub fn hash_password(pw: &str) -> String {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("난수");
    let mut dk = [0u8; 32];
    scrypt::scrypt(pw.as_bytes(), &salt, &scrypt_params(), &mut dk).expect("scrypt");
    format!("scrypt${}${}", STANDARD.encode(salt), STANDARD.encode(dk))
}

/// URL에 써도 되는 무작위 토큰 (파이썬 secrets.token_urlsafe(n)과 같은 모양)
pub fn token(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("난수");
    URL_SAFE_NO_PAD.encode(b)
}

/// 서비스용 데이터 폴더: %ProgramData%\Deullak (config.json, cert.pem, key.pem, 로그)
pub fn service_data_dir() -> std::path::PathBuf {
    std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"))
        .join("Deullak")
}

/// 설치 없이 '잠금 화면·UAC 포함'으로 호스팅할 때(임시 서비스)의 데이터 폴더: %ProgramData%\Deullak\portable
/// (설치된 호스트의 비밀번호를 건드리지 않게 따로. 권한은 위 폴더에서 물려받아 SYSTEM·관리자만)
pub fn portable_data_dir() -> std::path::PathBuf {
    service_data_dir().join("portable")
}

/// 설치 없이 일반 권한으로 호스팅할 때의 데이터 폴더: %LOCALAPPDATA%\Deullak\host (그 사용자만)
pub fn user_host_dir() -> std::path::PathBuf {
    viewer::store::dir().join("host")
}

/// 임시 접속 비밀번호: 헷갈리는 글자(0 o 1 l i)를 뺀 8자, 가운데 하이픈 (예: k7mq-2x9p)
pub fn temp_password() -> String {
    const A: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("난수");
    let s: String = b.iter().map(|x| A[*x as usize % A.len()] as char).collect();
    format!("{}-{}", &s[..4], &s[4..])
}

/// config.json 동시 읽기·수정·저장 보호용 전역 잠금
static CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn config_lock() -> std::sync::MutexGuard<'static, ()> {
    CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 깨진 config.json을 남겨 두는 이름: config.json.broken-<연월일-시분초-밀리초> (이름 순서 = 시간 순서)
const BROKEN_PREFIX: &str = "config.json.broken-";
/// 남겨 두는 깨진 파일 수 (오래된 것부터 지운다)
const BROKEN_KEEP: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigErrorKind {
    /// 파일은 있는데 읽지 못함 (다른 프로그램이 잡고 있음, 권한) — 내용이 멀쩡할 수 있으니 건드리지 않는다
    Unreadable,
    /// 내용이 깨져서 해석하지 못함
    Broken,
    /// 깨진 파일을 따로 남겨 두지 못함 → 덮어쓰지 않고 멈춤
    NotKept,
    /// 저장하지 못함
    NotSaved,
    /// 다른 설정은 멀쩡한데 원래 보안 정책 값 기록(sas_backup)만 알아볼 수 없음
    BadSasRecord,
}

/// config.json을 읽거나 저장하지 못한 이유. 로그에는 한국어(`Display`), 창에는 그 창의 언어(`text`)로 보인다
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub kind: ConfigErrorKind,
    pub path: PathBuf,
    detail: String,
}

impl ConfigError {
    fn new(kind: ConfigErrorKind, path: &Path, detail: impl ToString) -> Self {
        Self { kind, path: path.to_path_buf(), detail: detail.to_string() }
    }

    /// 원래 보안 정책 값 기록을 더는 알 수 없는 경우인지 (다시 읽어도 달라지지 않음)
    pub fn sas_record_lost(&self) -> bool {
        matches!(self.kind, ConfigErrorKind::Broken | ConfigErrorKind::BadSasRecord)
    }

    /// 무엇이 잘못됐고 무엇을 하면 되는지
    pub fn text(&self, lang: Lang) -> String {
        let (p, d) = (self.path.display(), &self.detail);
        let ko = lang == Lang::Ko;
        match self.kind {
            ConfigErrorKind::Unreadable if ko => format!(
                "설정 파일을 읽지 못해 바꾸지 않았습니다: {p} ({d}). 이 파일을 열어 둔 프로그램을 닫고 다시 시도하세요. 계속되면 PC를 다시 시작하세요."
            ),
            ConfigErrorKind::Unreadable => format!(
                "Couldn't read the settings file, so nothing was changed: {p} ({d}). Close any program that has this file open and try again. If it keeps happening, restart the PC."
            ),
            ConfigErrorKind::Broken if ko => format!(
                "설정 파일이 깨져 있습니다: {p} ({d}). 접속 비밀번호를 다시 정하면 새 설정으로 시작하고, 깨진 파일은 같은 폴더에 따로 남겨 둡니다. 포트와 중계 서버 설정도 다시 확인하세요."
            ),
            ConfigErrorKind::Broken => format!(
                "The settings file is damaged: {p} ({d}). Set the connection password again to start with new settings; the damaged file is kept in the same folder. Check the port and relay server settings too."
            ),
            ConfigErrorKind::NotKept if ko => format!(
                "깨진 설정 파일을 따로 남겨 두지 못해 새로 시작하지 않았습니다: {p} ({d}). 관리자 권한으로 이 파일을 다른 곳으로 옮긴 뒤 다시 시도하세요."
            ),
            ConfigErrorKind::NotKept => format!(
                "Couldn't keep a copy of the damaged settings file, so it was not replaced: {p} ({d}). Move this file somewhere else as an administrator, then try again."
            ),
            ConfigErrorKind::NotSaved if ko => {
                format!("설정을 저장하지 못했습니다: {p} ({d}). 디스크에 빈 공간이 있는지, 이 파일을 열어 둔 프로그램이 없는지 확인하고 다시 시도하세요.")
            }
            ConfigErrorKind::NotSaved => {
                format!("Couldn't save the settings: {p} ({d}). Check that the disk has free space and no program has this file open, then try again.")
            }
            ConfigErrorKind::BadSasRecord if ko => format!(
                "설정 파일의 원래 보안 정책 값 기록(sas_backup)을 알아볼 수 없습니다: {p}. '원격 Ctrl+Alt+Del 허용'을 껐다가 다시 켜세요."
            ),
            ConfigErrorKind::BadSasRecord => format!(
                "The record of the original security policy value (sas_backup) in the settings file can't be read: {p}. Turn 'Allow remote Ctrl+Alt+Del' off and on again."
            ),
        }
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(Lang::Ko))
    }
}

impl From<ConfigError> for String {
    fn from(e: ConfigError) -> String {
        e.to_string()
    }
}

/// 깨진 config.json을 따로 남겨 두고 새 설정으로 시작했음
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    /// 남겨 둔 깨진 파일
    pub kept: PathBuf,
}

impl Recovered {
    pub fn text(&self, lang: Lang) -> String {
        let p = self.kept.display();
        if lang == Lang::Ko {
            format!("설정 파일이 깨져 있어 새로 시작했습니다. 접속 비밀번호, 포트, 중계 서버, 원격 Ctrl+Alt+Del 설정을 다시 확인하세요. 깨진 파일은 {p}에 남겨 두었습니다.")
        } else {
            format!("The settings file was damaged, so Deullak started a new one. Check the connection password, port, relay server and remote Ctrl+Alt+Del settings. The damaged file was kept as {p}.")
        }
    }
}

/// config.json 내용 해석. 메모장 같은 편집기가 앞에 붙인 UTF-8 BOM은 떼고 읽는다
fn parse_config(bytes: &[u8]) -> Result<serde_json::Map<String, Value>, String> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err("not a JSON object".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn read_config_map(dir: &Path) -> Result<serde_json::Map<String, Value>, ConfigError> {
    let p = dir.join("config.json");
    match std::fs::read(&p) {
        Ok(b) => parse_config(&b).map_err(|e| ConfigError::new(ConfigErrorKind::Broken, &p, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(e) => Err(ConfigError::new(ConfigErrorKind::Unreadable, &p, e)),
    }
}

/// 보기만 할 때: 없거나 읽지 못하면 Null (각 항목이 기본값이 된다)
fn read_value(dir: &Path) -> Value {
    read_config_map(dir).map(Value::Object).unwrap_or(Value::Null)
}

/// config.json이 깨졌거나 읽을 수 없는 상태인지 (창에 알리기용)
pub fn problem(dir: &Path) -> Option<ConfigError> {
    let _guard = config_lock();
    read_config_map(dir).err()
}

/// 깨진 config.json에 이름을 하나 더 붙여 남긴다. 복사가 아니라 같은 파일(하드 링크)이라서
/// 접근 권한이 원본 그대로이고, 새 config.json으로 바꿔치기한 뒤에는 이 이름에만 남는다.
fn keep_broken(p: &Path) -> Result<PathBuf, ConfigError> {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let mut n = 1;
    loop {
        let kept = p.with_file_name(if n == 1 { format!("{BROKEN_PREFIX}{stamp}") } else { format!("{BROKEN_PREFIX}{stamp}-{n}") });
        match std::fs::hard_link(p, &kept) {
            Ok(()) => return Ok(kept),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 9 => n += 1,
            Err(e) => return Err(ConfigError::new(ConfigErrorKind::NotKept, p, e)),
        }
    }
}

/// 남겨 둔 깨진 파일은 최근 것만 둔다 (비밀번호 해시와 중계 키가 들어 있을 수 있어 쌓아 두지 않는다)
fn prune_broken(dir: &Path, just_kept: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut old: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            // 들락이 붙인 이름(숫자와 '-')만. 사용자가 따로 이름 붙인 것은 건드리지 않는다
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            p != just_kept
                && name.strip_prefix(BROKEN_PREFIX).is_some_and(|s| s.len() >= 15 && s.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
        })
        .collect();
    old.sort();
    let extra = (old.len() + 1).saturating_sub(BROKEN_KEEP);
    for p in &old[..extra] {
        if let Err(e) = std::fs::remove_file(p) {
            warn!("오래된 깨진 설정 파일을 지우지 못함: {} ({e})", p.display());
        }
    }
}

fn save_config_map(dir: &Path, v: serde_json::Map<String, Value>) -> Result<(), ConfigError> {
    use std::io::Write;
    let (p, tmp) = (dir.join("config.json"), dir.join("config.json.tmp"));
    let fail = |e: std::io::Error| ConfigError::new(ConfigErrorKind::NotSaved, &p, e);
    let s = serde_json::to_string_pretty(&Value::Object(v)).map_err(|e| fail(e.into()))?;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp).map_err(fail)?;
    let r = f.write_all(s.as_bytes()).and_then(|()| f.sync_all());
    drop(f);
    r.and_then(|()| std::fs::rename(&tmp, &p)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(e)
    })
}

/// config.json을 읽어서 고친 뒤 저장 (모르는 항목은 그대로 둔다).
/// - 전역 잠금으로 동시 수정을 직렬화한다.
/// - 읽지 못하면(잠김, 권한) 기존 파일을 건드리지 않고 오류를 돌려준다.
/// - 내용이 깨졌으면 그 파일을 `config.json.broken-<시각>`으로 남기고 빈 설정에서 시작한다(`Recovered`를 돌려줌).
///   남겨 두지 못하면 덮어쓰지 않는다.
/// - 임시 파일에 쓰고 sync_all()로 디스크에 내린 뒤 바꿔치기한다.
pub fn update(dir: &Path, f: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Result<Option<Recovered>, ConfigError> {
    let _guard = config_lock();
    let (mut v, recovered) = match read_config_map(dir) {
        Ok(v) => (v, None),
        Err(e) if e.kind == ConfigErrorKind::Broken => {
            let r = Recovered { kept: keep_broken(&e.path)? };
            warn!("{e}");
            (serde_json::Map::new(), Some(r))
        }
        Err(e) => return Err(e),
    };
    f(&mut v);
    if let Err(e) = save_config_map(dir, v) {
        // 깨진 파일이 아직 제자리에 있으므로, 더 붙인 이름만 뗀다
        if let Some(r) = &recovered {
            let _ = std::fs::remove_file(&r.kept);
        }
        return Err(e);
    }
    if let Some(r) = &recovered {
        warn!("깨진 설정 파일을 남기고 새 설정으로 시작함: {}", r.kept.display());
        prune_broken(dir, &r.kept);
    }
    Ok(recovered)
}

/// 호스팅을 켜 두었는지 (서비스용, 기본 켬)
pub fn enabled(dir: &Path) -> bool {
    read_value(dir)["enabled"].as_bool().unwrap_or(true)
}

/// 원격 Ctrl+Alt+Del(SAS) 허용 설정과 되돌리기용 원래 값 기록
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SasCfg {
    pub enabled: bool,
    pub backup: Option<crate::sas::SasBackup>,
}

/// SAS 설정 읽기: 파일 없음만 기본값으로 처리하고, 읽기·해석 실패나 손상된 기록은 오류로 돌려준다.
pub fn try_sas(dir: &Path) -> Result<SasCfg, ConfigError> {
    let _guard = config_lock();
    let v = read_config_map(dir)?;
    let enabled = v.get("sas").and_then(Value::as_bool).unwrap_or(false);
    let backup = match v.get("sas_backup") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            crate::sas::SasBackup::from_json(raw)
                .ok_or_else(|| ConfigError::new(ConfigErrorKind::BadSasRecord, &dir.join("config.json"), "sas_backup"))?,
        ),
    };
    Ok(SasCfg { enabled, backup })
}

pub fn sas(dir: &Path) -> SasCfg {
    try_sas(dir).unwrap_or_default()
}

pub fn save_sas(dir: &Path, cfg: &SasCfg) -> Result<Option<Recovered>, ConfigError> {
    update(dir, |v| {
        v.insert("sas".into(), cfg.enabled.into());
        match cfg.backup {
            Some(b) => {
                v.insert("sas_backup".into(), b.to_json());
            }
            None => {
                v.remove("sas_backup");
            }
        }
    })
}

/// 자체 서명 인증서가 없으면 새로 만든다 (파이썬 호스트와 같은 모양: EC P-256, 397일).
/// 이미 있으면 그대로 — 뷰어들이 지문을 저장해 두므로 바꾸면 다시 확인을 받아야 한다.
pub fn ensure_cert(dir: &Path) -> Result<(), String> {
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    if cert.exists() && key.exists() {
        return Ok(());
    }
    use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, PKCS_ECDSA_P256_SHA256, SanType};
    let host = std::env::var("COMPUTERNAME").unwrap_or_default();
    let mut names = vec!["localhost".to_string()];
    // DNS 이름에 쓸 수 있는 글자만 (한글 PC 이름은 빼고 IP·localhost로)
    if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        names.push(host.to_ascii_lowercase());
    }
    let mut p = CertificateParams::new(names).map_err(|e| format!("인증서: {e}"))?;
    p.subject_alt_names.push(SanType::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)));
    p.distinguished_name.push(DnType::CommonName, format!("Deullak ({host})"));
    let now = time::OffsetDateTime::now_utc();
    p.not_before = now - time::Duration::days(1);
    p.not_after = now + time::Duration::days(397);
    p.is_ca = IsCa::ExplicitNoCa;
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("인증서 키: {e}"))?;
    let c = p.self_signed(&kp).map_err(|e| format!("인증서: {e}"))?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    std::fs::write(&key, kp.serialize_pem()).map_err(|e| format!("key.pem: {e}"))?;
    std::fs::write(&cert, c.pem()).map_err(|e| format!("cert.pem: {e}"))?;
    info!("새 자체 서명 인증서를 만들었습니다: {}", cert.display());
    Ok(())
}

/// 인증서 지문: cert.pem의 SHA-256을 "AB:CD:…" 모양으로 (뷰어가 처음 접속할 때 보여 주는 것과 같은 값)
pub fn cert_fingerprint(dir: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let pem = std::fs::read(dir.join("cert.pem")).ok()?;
    let der = rustls_pemfile::certs(&mut pem.as_slice()).next()?.ok()?;
    Some(Sha256::digest(&der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"))
}

/// data 폴더의 cert.pem/key.pem으로 TLS 설정
pub fn tls_config(dir: &Path) -> Result<Arc<tokio_rustls::rustls::ServerConfig>, String> {
    use tokio_rustls::rustls;
    let cert_pem = std::fs::read(dir.join("cert.pem")).map_err(|e| format!("cert.pem: {e}"))?;
    let key_pem = std::fs::read(dir.join("key.pem")).map_err(|e| format!("key.pem: {e}"))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_pem.as_slice()).filter_map(|c| c.ok()).collect();
    let key = rustls_pemfile::private_key(&mut key_pem.as_slice())
        .map_err(|e| format!("key.pem: {e}"))?
        .ok_or("key.pem에 키가 없음")?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("인증서: {e}"))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_round_trip() {
        let h = hash_password("test-pass-1234");
        assert!(verify_password("test-pass-1234", Some(&h)));
        assert!(!verify_password("wrong", Some(&h)));
        assert!(!verify_password("", Some(&h)));
    }

    #[test]
    fn temp_password_shape() {
        for _ in 0..50 {
            let p = temp_password();
            assert_eq!(p.len(), 9);
            assert_eq!(&p[4..5], "-");
            assert!(p.chars().filter(|c| *c != '-').all(|c| "abcdefghjkmnpqrstuvwxyz23456789".contains(c)));
        }
        assert_ne!(temp_password(), temp_password());
    }

    #[test]
    fn fingerprint_is_sha256_of_the_cert() {
        use sha2::{Digest, Sha256};
        let d = std::env::temp_dir().join(format!("deullak-cert-{}", token(6)));
        assert_eq!(cert_fingerprint(&d), None);
        ensure_cert(&d).unwrap();
        let fp = cert_fingerprint(&d).unwrap();
        // 뷰어가 계산하는 것과 같은 값: 인증서 DER의 SHA-256
        let pem = std::fs::read(d.join("cert.pem")).unwrap();
        let der = rustls_pemfile::certs(&mut pem.as_slice()).next().unwrap().unwrap();
        let want: Vec<String> = Sha256::digest(&der).iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(fp, want.join(":"));
        assert_eq!(fp.split(':').count(), 32);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sas_cfg_round_trip() {
        let d = std::env::temp_dir().join(format!("deullak-sascfg-{}", token(6)));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(try_sas(&d).unwrap(), SasCfg::default());
        assert_eq!(sas(&d), SasCfg::default());

        let c1 = SasCfg {
            enabled: true,
            backup: Some(crate::sas::SasBackup { prev: None, applied: 1 }),
        };
        save_sas(&d, &c1).unwrap();
        assert_eq!(try_sas(&d).unwrap(), c1);

        let c2 = SasCfg {
            enabled: true,
            backup: Some(crate::sas::SasBackup { prev: Some(2), applied: 3 }),
        };
        save_sas(&d, &c2).unwrap();
        assert_eq!(try_sas(&d).unwrap(), c2);

        let c3 = SasCfg { enabled: false, backup: None };
        save_sas(&d, &c3).unwrap();
        assert_eq!(try_sas(&d).unwrap(), c3);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("deullak-cfg-{tag}-{}", token(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 남겨 둔 깨진 파일 이름들 (정렬)
    fn kept_files(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(BROKEN_PREFIX))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn locked_config_is_never_overwritten() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = temp_dir("lock");
        let p = d.join("config.json");
        let original = r#"{"password_hash":"keep-me","relay":"example:8444#key","sas":true,"sas_backup":{"prev":0,"applied":1}}"#;
        std::fs::write(&p, original).unwrap();

        // 파일이 독점 잠긴 동안에는 update와 try_sas가 실패하고 원본을 덮어쓰지 않아야 한다
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&p).unwrap();
        let e = update(&d, |v| { v.insert("port".into(), 9000.into()); }).unwrap_err();
        assert_eq!(e.kind, ConfigErrorKind::Unreadable);
        assert!(!e.sas_record_lost());
        assert_eq!(try_sas(&d).unwrap_err().kind, ConfigErrorKind::Unreadable);
        assert_eq!(problem(&d).unwrap().kind, ConfigErrorKind::Unreadable);
        drop(lock);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        assert!(kept_files(&d).is_empty());
        assert_eq!(problem(&d), None);

        // 손상된 sas_backup 형식은 try_sas가 따로 구분하고, 다른 설정은 계속 바꿀 수 있다
        std::fs::write(&p, r#"{"port":8450,"sas":true,"sas_backup":"bad"}"#).unwrap();
        assert_eq!(try_sas(&d).unwrap_err().kind, ConfigErrorKind::BadSasRecord);
        assert_eq!(update(&d, |v| { v.insert("enabled".into(), false.into()); }).unwrap(), None);
        assert_eq!(load(&d).port, 8450);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn broken_config_is_kept_aside_and_started_over() {
        let good = r#"{"password_hash":"x","port":8450}"#;
        for body in [
            Vec::new(),
            vec![0u8; 300],
            good.as_bytes()[..20].to_vec(),
            b"[1,2]".to_vec(),
            good.encode_utf16().flat_map(|c| c.to_le_bytes()).collect(),
        ] {
            let d = temp_dir("broken");
            let p = d.join("config.json");
            std::fs::write(&p, &body).unwrap();
            // 보기만 해서는 파일을 바꾸지 않는다
            assert_eq!(load(&d).port, 8443);
            assert_eq!(problem(&d).unwrap().kind, ConfigErrorKind::Broken);
            assert!(try_sas(&d).unwrap_err().sas_record_lost());
            assert_eq!(std::fs::read(&p).unwrap(), body);
            assert!(kept_files(&d).is_empty());

            let r = update(&d, |v| { v.insert("password_hash".into(), "new".into()); }).unwrap().unwrap();
            assert_eq!(std::fs::read(&r.kept).unwrap(), body);
            assert_eq!(load(&d).password_hash.as_deref(), Some("new"));
            assert_eq!(problem(&d), None);
            // 그다음부터는 보통 저장
            assert_eq!(update(&d, |v| { v.insert("port".into(), 9000.into()); }).unwrap(), None);
            assert_eq!(load(&d).password_hash.as_deref(), Some("new"));
            assert_eq!(kept_files(&d).len(), 1);
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn bom_is_ignored() {
        let d = temp_dir("bom");
        let p = d.join("config.json");
        std::fs::write(&p, [b"\xEF\xBB\xBF".as_slice(), br#"{"password_hash":"x","port":8450,"enabled":false,"relay_server":{"port":9001}}"#].concat()).unwrap();
        assert_eq!(problem(&d), None);
        assert_eq!((load(&d).port, load(&d).password_hash.as_deref()), (8450, Some("x")));
        assert_eq!(relay_server(&d).port, 9001);
        assert!(!enabled(&d));
        assert_eq!(update(&d, |v| { v.insert("sas".into(), true.into()); }).unwrap(), None);
        assert_eq!(load(&d).password_hash.as_deref(), Some("x"));
        assert!(kept_files(&d).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn broken_copies_do_not_pile_up() {
        let d = temp_dir("pile");
        // 사용자가 따로 이름 붙인 파일은 세지도 지우지도 않는다
        std::fs::write(d.join("config.json.broken-mine"), "x").unwrap();
        for i in 0..6 {
            std::fs::write(d.join("config.json"), format!("{{broken {i}")).unwrap();
            let r = update(&d, |_| {}).unwrap().unwrap();
            assert_eq!(std::fs::read_to_string(&r.kept).unwrap(), format!("{{broken {i}"));
        }
        let kept = kept_files(&d);
        assert_eq!(kept.len(), BROKEN_KEEP + 1, "{kept:?}");
        assert!(kept.contains(&"config.json.broken-mine".to_string()));
        let mut bodies: Vec<String> =
            kept.iter().filter(|n| !n.ends_with("mine")).map(|n| std::fs::read_to_string(d.join(n)).unwrap()).collect();
        bodies.sort();
        assert_eq!(bodies, ["{broken 3", "{broken 4", "{broken 5"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn broken_file_stays_when_it_cannot_be_replaced() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = temp_dir("stay");
        let p = d.join("config.json");
        std::fs::write(&p, "{broken").unwrap();
        // 읽을 수는 있지만 바꿔치기는 안 되게 (삭제 공유 없이 열어 둠)
        let hold = std::fs::OpenOptions::new().read(true).share_mode(1).open(&p).unwrap();
        for _ in 0..3 {
            let e = update(&d, |_| {}).unwrap_err();
            assert!(matches!(e.kind, ConfigErrorKind::NotSaved | ConfigErrorKind::NotKept), "{e:?}");
        }
        drop(hold);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{broken");
        assert!(kept_files(&d).is_empty(), "실패할 때마다 이름이 쌓이면 안 된다");
        assert!(update(&d, |_| {}).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn kept_file_has_the_same_permissions() {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::*;
        use windows::Win32::Security::*;
        use windows::core::{HSTRING, PWSTR, w};
        fn dacl(p: &Path) -> String {
            unsafe {
                let mut sd = PSECURITY_DESCRIPTOR::default();
                let r = GetNamedSecurityInfoW(&HSTRING::from(p.as_os_str()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, None, None, &mut sd);
                assert!(r.is_ok(), "{r:?}");
                let mut s = PWSTR::null();
                ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut s, None).unwrap();
                let out = s.to_string().unwrap();
                let _ = LocalFree(Some(HLOCAL(s.0 as *mut _)));
                let _ = LocalFree(Some(HLOCAL(sd.0)));
                out
            }
        }
        let d = temp_dir("acl");
        let p = d.join("config.json");
        std::fs::write(&p, "{broken").unwrap();
        // 폴더에서 물려받는 것과 다른 권한을 파일에 직접 준다
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(w!("D:P(A;;FA;;;WD)"), SDDL_REVISION_1, &mut sd, None).unwrap();
            let (mut present, mut defaulted, mut acl) = (windows::core::BOOL(0), windows::core::BOOL(0), std::ptr::null_mut());
            GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted).unwrap();
            let info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
            assert!(SetNamedSecurityInfoW(&HSTRING::from(p.as_os_str()), SE_FILE_OBJECT, info, None, None, Some(acl), None).is_ok());
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        let before = dacl(&p);
        let r = update(&d, |_| {}).unwrap().unwrap();
        assert_eq!(dacl(&r.kept), before);
        assert_ne!(dacl(&p), before, "새 파일은 폴더에서 물려받은 권한이어야 한다");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn config_messages_name_the_file_and_what_to_do() {
        let p = Path::new(r"C:\ProgramData\Deullak\config.json");
        use ConfigErrorKind::*;
        for (kind, ko, en) in [
            (Unreadable, "다시 시도", "try again"),
            (Broken, "비밀번호를 다시 정하면", "Set the connection password again"),
            (NotKept, "다른 곳으로 옮긴 뒤", "Move this file"),
            (NotSaved, "빈 공간", "free space"),
            (BadSasRecord, "껐다가 다시", "off and on again"),
        ] {
            let e = ConfigError::new(kind, p, "detail");
            assert!(e.text(Lang::Ko).contains(ko) && e.text(Lang::Ko).contains(r"C:\ProgramData\Deullak"), "{}", e.text(Lang::Ko));
            assert!(e.text(Lang::En).contains(en) && e.text(Lang::En).contains(r"C:\ProgramData\Deullak"), "{}", e.text(Lang::En));
            assert!(e.text(Lang::En).is_ascii(), "{}", e.text(Lang::En));
        }
        let r = Recovered { kept: p.with_file_name("config.json.broken-1") };
        assert!(r.text(Lang::Ko).contains("broken-1") && r.text(Lang::En).contains("broken-1"));
    }

    #[test]
    fn update_concurrent_writers_do_not_lose_fields() {
        let d = std::env::temp_dir().join(format!("deullak-cfgrace-{}", token(6)));
        std::fs::create_dir_all(&d).unwrap();
        let b = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (d1, b1) = (d.clone(), b.clone());
        let h1 = std::thread::spawn(move || {
            b1.wait();
            for i in 0..50u64 {
                update(&d1, |v| { v.insert("port".into(), (8500 + i).into()); }).unwrap();
            }
        });
        let (d2, b2) = (d.clone(), b.clone());
        let h2 = std::thread::spawn(move || {
            b2.wait();
            for _ in 0..50 {
                save_sas(&d2, &SasCfg { enabled: true, backup: Some(crate::sas::SasBackup { prev: Some(0), applied: 1 }) }).unwrap();
            }
        });
        h1.join().unwrap();
        h2.join().unwrap();
        assert_eq!(load(&d).port, 8549);
        assert_eq!(try_sas(&d).unwrap().backup, Some(crate::sas::SasBackup { prev: Some(0), applied: 1 }));
        let _ = std::fs::remove_dir_all(&d);
    }
}
