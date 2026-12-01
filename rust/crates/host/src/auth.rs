//! 로그인: 비밀번호(scrypt) 또는 7일짜리 토큰. 같은 IP에서 10분에 5번 틀리면 잠금 (파이썬 호스트와 같음).
//! 토큰은 메모리에만 있어서 호스트를 다시 시작하면 비밀번호를 다시 넣어야 한다.

use std::collections::HashMap;
use std::time::{Duration, Instant};

const TOKEN_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const FAIL_WINDOW: Duration = Duration::from_secs(600);
const FAIL_LIMIT: usize = 5;

#[derive(Default)]
pub struct Auth {
    tokens: HashMap<String, Instant>,
    fails: HashMap<String, Vec<Instant>>,
}

impl Auth {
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
        !tok.is_empty() && self.tokens.get(tok).is_some_and(|exp| *exp > Instant::now())
    }

    pub fn failed(&mut self, ip: &str) {
        self.fails.entry(ip.to_string()).or_default().push(Instant::now());
    }

    /// 비밀번호가 맞았음 → 새 토큰
    pub fn issue(&mut self, ip: &str) -> String {
        self.fails.remove(ip);
        let now = Instant::now();
        self.tokens.retain(|_, exp| *exp > now);
        let tok = crate::config::token(32);
        self.tokens.insert(tok.clone(), now + TOKEN_TTL);
        tok
    }
}
