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
    }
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
}
