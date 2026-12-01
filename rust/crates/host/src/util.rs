//! 공용: 호스트 시계, 로그.
//!
//! 시계: 이 프로세스가 시작한 뒤의 ms. 영상 패킷의 캡처 시각과 pong의 호스트 시각이 같은 시계여야
//! 뷰어가 지연을 계산할 수 있다 (파이썬 호스트의 time.perf_counter()*1000과 같은 역할).

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

pub fn now_ms() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);
static ECHO: OnceLock<bool> = OnceLock::new();

/// 로그 파일 (없으면 화면에만). echo: 콘솔에도 찍을지.
pub fn init_log(path: Option<PathBuf>, echo: bool) {
    now_ms();
    let _ = ECHO.set(echo);
    if let Some(p) = path {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            *LOG.lock().unwrap() = Some(f);
        }
    }
}

pub fn log_line(level: &str, s: &str) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let line = format!(
        "{:02}-{:02} {:02}:{:02}:{:02} {level:<5} {s}",
        t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    if *ECHO.get().unwrap_or(&true) {
        eprintln!("{line}");
    }
    if let Ok(mut g) = LOG.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "{line}");
        }
    }
}

#[macro_export]
macro_rules! info {
    ($($a:tt)*) => { $crate::util::log_line("INFO", &format!($($a)*)) };
}

#[macro_export]
macro_rules! warn {
    ($($a:tt)*) => { $crate::util::log_line("WARN", &format!($($a)*)) };
}
