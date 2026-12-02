//! 중계 프로토콜: 손잡기는 줄 단위 JSON, 이어 붙인 뒤에는 원시 바이트.
//!
//! 1. 클라이언트 → `DEULLAK-RELAY/1\n`
//! 2. 서버 → `{"nonce":"<무작위>"}\n`
//! 3. 클라이언트 → `{"role":"host"|"connect"|"accept","id":"123456789","session":"…","mac":"<HMAC-SHA256(키, nonce|role|id|session) hex>"}\n`
//! 4. 서버 → `{"ok":true}\n` 또는 `{"ok":false,"error":"denied"|"offline"|"timeout"|"busy"|"session"}\n`
//!
//! 손잡기 줄은 한 바이트씩 읽는다 — 그 뒤에 오는 원시 바이트(안쪽 TLS)를 미리 읽어 버리지 않게.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use sha2::{Digest, Sha256};
use std::io;

pub const MAGIC: &str = "DEULLAK-RELAY/1";
pub const DEFAULT_PORT: u16 = 8444;
/// 손잡기 줄 최대 길이
pub const MAX_LINE: usize = 4096;

/// 중계 서버 연결 정보: 연결 문자열 "주소:포트#키"
#[derive(Clone, PartialEq)]
pub struct RelayCfg {
    /// "host:port"
    pub addr: String,
    pub key: Vec<u8>,
}

impl std::fmt::Debug for RelayCfg {
    // 키는 로그에 남기지 않는다
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RelayCfg({})", self.addr)
    }
}

impl RelayCfg {
    /// "주소:포트#키" (포트가 없으면 8444). 앞뒤 공백, 앞의 "deullak-relay://"는 무시.
    pub fn parse(s: &str) -> Result<RelayCfg, RelayError> {
        let s = s.trim();
        let s = s.strip_prefix("deullak-relay://").unwrap_or(s);
        let (addr, key) = s.rsplit_once('#').ok_or(RelayError::BadString)?;
        let addr = addr.trim().trim_end_matches('/');
        let key = B64.decode(key.trim()).map_err(|_| RelayError::BadString)?;
        if addr.is_empty() || key.len() < 16 {
            return Err(RelayError::BadString);
        }
        let addr = if has_port(addr) { addr.to_string() } else { format!("{addr}:{DEFAULT_PORT}") };
        Ok(RelayCfg { addr, key })
    }

    /// 연결 문자열
    pub fn string(&self) -> String {
        format!("{}#{}", self.addr, B64.encode(&self.key))
    }
}

/// "host:port" / "[v6]:port" 에 포트가 있는지
fn has_port(a: &str) -> bool {
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split_once("]:").is_some_and(|(_, p)| p.parse::<u16>().is_ok());
    }
    a.matches(':').count() == 1 && a.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok())
}

/// 새 중계 키 (32바이트, URL에 써도 되는 base64)
pub fn new_key() -> String {
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).expect("난수");
    B64.encode(k)
}

pub fn decode_key(s: &str) -> Option<Vec<u8>> {
    B64.decode(s.trim()).ok().filter(|k| k.len() >= 16)
}

/// 무작위 토큰 (nonce, 세션)
pub fn token() -> String {
    let mut b = [0u8; 18];
    getrandom::fill(&mut b).expect("난수");
    B64.encode(b)
}

/// HMAC-SHA256 (RFC 2104)
pub fn hmac(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(Sha256::digest(key).as_slice());
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new().chain_update(ipad).chain_update(msg).finalize();
    let outer = Sha256::new().chain_update(opad).chain_update(inner.as_slice()).finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(outer.as_slice());
    out
}

/// 손잡기 증명: HMAC(키, "nonce|role|id|session")을 16진수로
pub fn mac_hex(key: &[u8], nonce: &str, role: &str, id: &str, session: &str) -> String {
    hmac(key, format!("{nonce}|{role}|{id}|{session}").as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 같은 시간이 걸리는 비교
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// "123 456 789", "123-456-789" → "123456789" (9자리 숫자만)
pub fn normalize_id(s: &str) -> Option<String> {
    let d: String = s.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    (d.len() == 9 && d.chars().all(|c| c.is_ascii_digit())).then_some(d)
}

/// "123456789" → "123 456 789"
pub fn format_id(id: &str) -> String {
    if id.len() == 9 { format!("{} {} {}", &id[..3], &id[3..6], &id[6..]) } else { id.to_string() }
}

/// 중계 쪽 오류 (화면 언어는 부르는 쪽이 고른다)
#[derive(Debug, Clone, PartialEq)]
pub enum RelayError {
    /// 연결 문자열이 이상함
    BadString,
    /// 중계 서버에 연결 못 함
    Connect(String),
    /// 키가 틀림
    Denied,
    /// 그 ID의 호스트가 중계 서버에 없음
    Offline,
    /// 호스트가 제때 응답하지 않음
    Timeout,
    /// 그 호스트에 동시에 너무 많이 접속 중
    Busy,
    /// 그 밖의 프로토콜 오류
    Protocol(String),
}

impl RelayError {
    pub fn text(&self, ko: bool) -> String {
        let p = |k: &str, e: &str| if ko { k.to_string() } else { e.to_string() };
        match self {
            RelayError::BadString => p(
                "중계 서버 연결 문자열이 올바르지 않습니다 (주소:포트#키)",
                "The relay server string is not valid (address:port#key)",
            ),
            RelayError::Connect(e) => {
                if ko {
                    format!("중계 서버에 연결할 수 없습니다: {e}")
                } else {
                    format!("Can't reach the relay server: {e}")
                }
            }
            RelayError::Denied => p("중계 서버 키가 맞지 않습니다", "The relay server key doesn't match"),
            RelayError::Offline => p(
                "그 ID의 호스트가 중계 서버에 연결되어 있지 않습니다 (호스트가 꺼져 있거나 중계 설정이 없음)",
                "No host with that ID is connected to the relay server (the host is off or has no relay set)",
            ),
            RelayError::Timeout => p("호스트가 응답하지 않습니다", "The host didn't answer"),
            RelayError::Busy => p("그 호스트에 접속이 너무 많습니다", "Too many connections to that host"),
            RelayError::Protocol(e) => {
                if ko {
                    format!("중계 서버 응답이 이상합니다: {e}")
                } else {
                    format!("Unexpected relay server reply: {e}")
                }
            }
        }
    }

    /// 서버가 보낸 오류 이름 → 오류
    pub fn from_code(code: &str) -> RelayError {
        match code {
            "denied" => RelayError::Denied,
            "offline" => RelayError::Offline,
            "timeout" => RelayError::Timeout,
            "busy" => RelayError::Busy,
            other => RelayError::Protocol(other.to_string()),
        }
    }
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(true))
    }
}

// ---------------- 줄 읽고 쓰기 ----------------

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// 줄 하나 (한 바이트씩 — 뒤에 오는 원시 바이트를 건드리지 않게)
pub async fn read_line<R: tokio::io::AsyncRead + Unpin>(r: &mut R, max: usize) -> io::Result<String> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::with_capacity(128);
    loop {
        let mut b = [0u8; 1];
        if r.read(&mut b).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if b[0] == b'\n' {
            break;
        }
        buf.push(b[0]);
        if buf.len() > max {
            return Err(bad("줄이 너무 깁니다"));
        }
    }
    String::from_utf8(buf).map_err(|_| bad("UTF-8이 아닙니다"))
}

pub async fn write_line<W: tokio::io::AsyncWrite + Unpin>(w: &mut W, v: &serde_json::Value) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut s = v.to_string();
    s.push('\n');
    w.write_all(s.as_bytes()).await?;
    w.flush().await
}

pub fn read_line_blocking<R: io::Read>(r: &mut R, max: usize) -> io::Result<String> {
    let mut buf = Vec::with_capacity(128);
    loop {
        let mut b = [0u8; 1];
        if r.read(&mut b)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if b[0] == b'\n' {
            break;
        }
        buf.push(b[0]);
        if buf.len() > max {
            return Err(bad("줄이 너무 깁니다"));
        }
    }
    String::from_utf8(buf).map_err(|_| bad("UTF-8이 아닙니다"))
}

pub fn write_line_blocking<W: io::Write>(w: &mut W, v: &serde_json::Value) -> io::Result<()> {
    let mut s = v.to_string();
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_rfc4231() {
        // RFC 4231 test case 2
        let h = hmac(b"Jefe", b"what do ya want for nothing?");
        let hex: String = h.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn cfg_strings() {
        let k = new_key();
        let c = RelayCfg::parse(&format!("myhome.iptime.org#{k}")).unwrap();
        assert_eq!(c.addr, "myhome.iptime.org:8444");
        assert_eq!(RelayCfg::parse(&c.string()).unwrap(), c);
        let c = RelayCfg::parse(&format!(" 1.2.3.4:9000#{k} ")).unwrap();
        assert_eq!(c.addr, "1.2.3.4:9000");
        let c = RelayCfg::parse(&format!("[::1]:9000#{k}")).unwrap();
        assert_eq!(c.addr, "[::1]:9000");
        assert_eq!(RelayCfg::parse("1.2.3.4:9000"), Err(RelayError::BadString));
        assert_eq!(RelayCfg::parse("1.2.3.4#c2hvcnQ"), Err(RelayError::BadString));
    }

    #[test]
    fn ids() {
        assert_eq!(normalize_id("123 456 789").as_deref(), Some("123456789"));
        assert_eq!(normalize_id("123-456-789").as_deref(), Some("123456789"));
        assert_eq!(normalize_id("12345678"), None);
        assert_eq!(normalize_id("192.168.0.2"), None);
        assert_eq!(format_id("123456789"), "123 456 789");
    }
}
