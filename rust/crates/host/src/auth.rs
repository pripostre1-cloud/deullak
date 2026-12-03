//! 로그인: 비밀번호(scrypt) 또는 7일짜리 토큰. 같은 IP에서 10분에 5번 틀리면 잠금 (파이썬 호스트와 같음).
//!
//! 토큰(저장된 로그인)은 데이터 폴더의 logins.json에도 남겨서 호스트가 다시 시작해도(재부팅·로그아웃·다시 설치·업데이트)
//! 7일 동안 유지된다. 파일에는 토큰 자체가 아니라 SHA-256만 둔다 (파일을 읽어도 그 값으로 로그인할 수 없음).
//! 파일은 그때의 비밀번호 해시에 묶여 있어서, 비밀번호를 바꾸면(임시 비밀번호가 새로 나와도) 예전 로그인은 모두 끝난다.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TOKEN_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const FAIL_WINDOW: Duration = Duration::from_secs(600);
const FAIL_LIMIT: usize = 5;
const FILE: &str = "logins.json";

#[derive(Default)]
pub struct Auth {
    /// SHA-256(토큰) hex → 만료 (유닉스 초)
    tokens: HashMap<String, u64>,
    fails: HashMap<String, Vec<Instant>>,
    /// 저장할 파일과, 지금 비밀번호 해시의 표시 (없으면 메모리에만)
    store: Option<(PathBuf, String)>,
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn sha_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

impl Auth {
    /// 데이터 폴더의 저장된 로그인을 읽어 온다. 비밀번호가 그때와 다르거나 만료된 것은 버린다.
    pub fn load(dir: &Path, password_hash: &str) -> Auth {
        let path = dir.join(FILE);
        let pw = sha_hex(password_hash);
        let now = now_unix();
        let mut tokens = HashMap::new();
        let v: Value = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        if v["pw"].as_str() == Some(pw.as_str()) {
            for t in v["tokens"].as_array().into_iter().flatten() {
                if let (Some(h), Some(exp)) = (t["h"].as_str(), t["exp"].as_u64()) {
                    if exp > now && h.len() == 64 {
                        tokens.insert(h.to_string(), exp);
                    }
                }
            }
        }
        let auth = Auth { tokens, fails: HashMap::new(), store: Some((path, pw)) };
        if v.get("tokens").is_some() {
            // 버린 것이 있으면(만료·비밀번호 바뀜) 파일도 맞춘다
            auth.save();
        }
        auth
    }

    pub fn locked(&mut self, ip: &str) -> bool {
        let now = Instant::now();
        // 오래된 실패 기록은 버린다 (실패가 없는 주소는 기록을 만들지 않음 — 표가 끝없이 커지지 않게)
        self.fails.retain(|_, v| {
            v.retain(|t| now.duration_since(*t) < FAIL_WINDOW);
            !v.is_empty()
        });
        self.fails.get(ip).is_some_and(|v| v.len() >= FAIL_LIMIT)
    }

    pub fn token_ok(&self, tok: &str) -> bool {
        !tok.is_empty() && self.tokens.get(&sha_hex(tok)).is_some_and(|exp| *exp > now_unix())
    }

    pub fn failed(&mut self, ip: &str) {
        self.fails.entry(ip.to_string()).or_default().push(Instant::now());
    }

    /// 비밀번호가 맞았음 → 새 토큰 (파일에도 남긴다)
    pub fn issue(&mut self, ip: &str) -> String {
        self.fails.remove(ip);
        let now = now_unix();
        self.tokens.retain(|_, exp| *exp > now);
        let tok = crate::config::token(32);
        self.tokens.insert(sha_hex(&tok), now + TOKEN_TTL.as_secs());
        self.save();
        tok
    }

    /// 바꿔치기로 저장 (반쯤 쓴 파일이 남지 않게). 실패해도 메모리의 로그인은 그대로 쓴다
    fn save(&self) {
        let Some((path, pw)) = &self.store else { return };
        let list: Vec<Value> = self.tokens.iter().map(|(h, exp)| json!({"h": h, "exp": exp})).collect();
        let body = json!({"pw": pw, "tokens": list}).to_string();
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, path)) {
            crate::warn!("저장된 로그인을 파일에 쓰지 못함 ({}): {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("deullak-auth-{}", crate::config::token(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn logins_survive_a_restart() {
        let d = dir();
        let tok = Auth::load(&d, "scrypt$a$b").issue("1.2.3.4");
        // 호스트가 다시 시작함 → 같은 비밀번호면 그대로
        let a = Auth::load(&d, "scrypt$a$b");
        assert!(a.token_ok(&tok));
        assert!(!a.token_ok("wrong") && !a.token_ok(""));
        // 파일에는 토큰 자체가 없다
        let file = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!file.contains(&tok) && file.contains(&sha_hex(&tok)));
        // 비밀번호를 바꾸면 예전 로그인은 끝, 파일에서도 지워짐
        assert!(!Auth::load(&d, "scrypt$c$d").token_ok(&tok));
        assert!(!Auth::load(&d, "scrypt$a$b").token_ok(&tok));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn expired_logins_are_dropped() {
        let d = dir();
        let tok = "x".repeat(43);
        let body = json!({"pw": sha_hex("p"), "tokens": [{"h": sha_hex(&tok), "exp": now_unix() - 1}]});
        std::fs::write(d.join(FILE), body.to_string()).unwrap();
        let a = Auth::load(&d, "p");
        assert!(!a.token_ok(&tok));
        assert!(a.tokens.is_empty());
        // 파일이 없거나 깨져도 그냥 빈 상태로 시작
        std::fs::write(d.join(FILE), "{broken").unwrap();
        assert!(Auth::load(&d, "p").tokens.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
