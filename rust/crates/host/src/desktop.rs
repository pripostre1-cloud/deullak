//! 입력 데스크톱 따라가기 (host/desktop.py 이식).
//!
//! 잠금 화면·UAC 창은 다른 데스크톱(Winlogon)에 있다. 화면 캡처와 입력은 '지금 입력 데스크톱'에 붙은
//! 스레드에서만 되므로, 스레드마다 하나씩 두고 주기적으로 옮긴다 (SYSTEM 권한일 때만 Winlogon을 열 수 있음).
//! 화면 캡처를 한 스레드는 옮길 수 없는 경우가 있어서(오류 170) 그때는 stuck → 스레드를 새로 만들어야 한다.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_BUSY, HANDLE};
use windows::Win32::System::StationsAndDesktops::*;


const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

fn desk_name(h: HDESK) -> String {
    let mut buf = [0u16; 256];
    let mut need = 0u32;
    unsafe {
        if GetUserObjectInformationW(
            HANDLE(h.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            (buf.len() * 2) as u32,
            Some(&mut need),
        )
        .is_err()
        {
            return String::new();
        }
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// 지금 입력 데스크톱 이름 ("Default", 잠금 화면·UAC는 "Winlogon"). 알 수 없으면 "".
pub fn input_desktop_name() -> String {
    unsafe {
        let Ok(h) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0)) else {
            return String::new();
        };
        let n = desk_name(h);
        let _ = CloseDesktop(h);
        n
    }
}

pub struct DesktopFollower {
    label: &'static str,
    name: Option<String>,
    handle: Option<HDESK>,
    checked: Instant,
    /// 옮길 수 없음 → 이 스레드를 버리고 새로 만들어야 함
    pub stuck: bool,
}

impl DesktopFollower {
    pub fn new(label: &'static str) -> DesktopFollower {
        DesktopFollower { label, name: None, handle: None, checked: Instant::now() - Duration::from_secs(10), stuck: false }
    }

    /// 입력 데스크톱이 바뀌었으면 이 스레드를 옮긴다. 옮겼으면 true (캡처를 다시 만들어야 함).
    pub fn follow(&mut self, force: bool, interval: Duration) -> bool {
        if !force && self.checked.elapsed() < interval {
            return false;
        }
        self.checked = Instant::now();
        unsafe {
            let Ok(h) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(MAXIMUM_ALLOWED)) else {
                return false; // 권한 없음 (일반 사용자로 돌 때 보안 데스크톱이 떠 있으면) → 그대로
            };
            let name = desk_name(h);
            if Some(&name) == self.name.as_ref() {
                let _ = CloseDesktop(h);
                return false;
            }
            if let Err(e) = SetThreadDesktop(h) {
                let _ = CloseDesktop(h);
                if e.code() == ERROR_BUSY.to_hresult() {
                    if !self.stuck {
                        self.stuck = true;
                        info!("{}: 화면이 {name}(으)로 바뀜 — 이 스레드는 옮길 수 없어 새로 만든다", self.label);
                    }
                } else {
                    warn!("{}: 데스크톱 전환 실패 ({name}): {e}", self.label);
                }
                return false;
            }
            if let Some(old) = self.handle.replace(h) {
                let _ = CloseDesktop(old);
            }
            let old = self.name.replace(name.clone());
            if let Some(old) = old {
                info!("{}: 화면 전환 {old} → {name}", self.label);
            }
            true
        }
    }
}

impl Drop for DesktopFollower {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseDesktop(h);
            }
        }
    }
}
