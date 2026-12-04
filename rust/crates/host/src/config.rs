//! 호스트 설정과 비밀번호·인증서 — 파이썬 호스트(host/config.py)와 같은 파일을 그대로 쓴다.
//!
//! - config.json: bind, port, tls, password_hash ("scrypt$<salt b64>$<dk b64>", n=2^14 r=8 p=1 dklen=32)
//! - cert.pem / key.pem: 자체 서명 인증서 (뷰어들이 지문을 저장해 두므로 같은 것을 써야 계속 접속된다)

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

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
    let v: Value = std::fs::read_to_string(dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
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
    let v: Value = std::fs::read_to_string(dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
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

/// config.json을 읽어서 고친 뒤 저장 (모르는 항목은 그대로 둔다). 바꿔치기로 저장해서 반쯤 쓴 파일이 남지 않게.
pub fn update(dir: &Path, f: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Result<(), String> {
    let p = dir.join("config.json");
    let mut v: serde_json::Map<String, Value> =
        std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    f(&mut v);
    let s = serde_json::to_string_pretty(&Value::Object(v)).map_err(|e| e.to_string())?;
    let tmp = dir.join("config.json.tmp");
    std::fs::write(&tmp, s).map_err(|e| format!("config.json 저장: {e}"))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("config.json 저장: {e}"))
}

/// 호스팅을 켜 두었는지 (서비스용, 기본 켬)
pub fn enabled(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["enabled"].as_bool())
        .unwrap_or(true)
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
}
