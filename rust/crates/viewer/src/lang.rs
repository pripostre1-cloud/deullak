//! 화면 언어: 한국어 / English.
//!
//! 기본은 Windows 표시 언어(한국어면 한국어, 아니면 영어). 메인 창 설정(store의 lang: "auto" | "ko" | "en")이나
//! 환경 변수 DEULLAK_LANG으로 바꾼다. 로그는 언어와 상관없이 한국어로 남긴다.
//!
//! 쓰는 법: `t("한국어", "English")`, 형식 문자열은 `if ko() { format!(..) } else { format!(..) }`.
//! 호스트처럼 상대(접속한 기기)의 언어로 말해야 하면 `Lang::pick`.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Ko,
    En,
}

impl Lang {
    pub fn pick<'a>(self, ko: &'a str, en: &'a str) -> &'a str {
        if self == Lang::Ko { ko } else { en }
    }

    /// "ko" / "en" (뷰어가 호스트에 알려 주는 값)
    pub fn code(self) -> &'static str {
        if self == Lang::Ko { "ko" } else { "en" }
    }

    pub fn from_code(s: &str) -> Option<Lang> {
        match s {
            "ko" => Some(Lang::Ko),
            "en" => Some(Lang::En),
            _ => None,
        }
    }

    /// Windows 표시 언어
    pub fn system() -> Lang {
        // LANG_KOREAN = 0x12 (주 언어 ID는 아래 10비트)
        let id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
        if id & 0x3FF == 0x12 { Lang::Ko } else { Lang::En }
    }

    /// 설정값("auto" | "ko" | "en")과 DEULLAK_LANG으로 정한 언어
    pub fn resolve(pref: &str) -> Lang {
        if let Some(l) = std::env::var("DEULLAK_LANG").ok().as_deref().and_then(Lang::from_code) {
            return l;
        }
        Lang::from_code(pref).unwrap_or_else(Lang::system)
    }
}

/// 0: 아직 안 정함, 1: 한국어, 2: 영어
static CUR: AtomicU8 = AtomicU8::new(0);

pub fn set(l: Lang) {
    CUR.store(if l == Lang::Ko { 1 } else { 2 }, Ordering::Relaxed);
}

/// 지금 화면 언어 (정하지 않았으면 저장된 설정 → Windows 표시 언어)
pub fn current() -> Lang {
    match CUR.load(Ordering::Relaxed) {
        1 => Lang::Ko,
        2 => Lang::En,
        _ => {
            let l = Lang::resolve(&crate::store::load().viewer.lang);
            set(l);
            l
        }
    }
}

pub fn ko() -> bool {
    current() == Lang::Ko
}

/// 지금 언어의 문장
pub fn t(ko: &'static str, en: &'static str) -> &'static str {
    current().pick(ko, en)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        assert_eq!(Lang::from_code("ko"), Some(Lang::Ko));
        assert_eq!(Lang::from_code("en"), Some(Lang::En));
        assert_eq!(Lang::from_code("auto"), None);
        assert_eq!(Lang::En.pick("가", "a"), "a");
        assert_eq!(Lang::Ko.code(), "ko");
    }
}
