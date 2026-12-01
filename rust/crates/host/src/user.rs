//! 시스템 모드에서 '화면 앞 사용자' 대신 하기 (host/usersession.py 이식).
//!
//! 서비스가 띄운 호스트(--agent)는 SYSTEM 권한이라 '내 폴더'가 systemprofile이 되고, 화면 잠금과
//! 탐색기와의 파일 목록 클립보드는 사용자 권한이어야 된다. 그래서 이 세션에 로그인한 사용자의 토큰
//! (WTSQueryUserToken — SYSTEM만 얻을 수 있음)으로 대신 한다. 일반 권한으로 돌 때는 지금 사용자 기준.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::*;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::*;
use windows::core::{PCWSTR, PWSTR};

/// 닫아야 하는 토큰 핸들
pub struct Token(pub HANDLE);

impl Drop for Token {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// 이 프로세스가 SYSTEM 계정으로 도는지 (서비스가 띄운 호스트)
pub fn is_system() -> bool {
    static S: OnceLock<bool> = OnceLock::new();
    *S.get_or_init(|| unsafe {
        let mut h = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h).is_err() {
            return false;
        }
        token_user_sid(&Token(h)).as_deref() == Some("S-1-5-18")
    })
}

/// 이 프로세스의 세션 번호
pub fn session_id() -> u32 {
    let mut s = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut s);
    }
    s
}

/// 토큰 정보 (8바이트 정렬된 버퍼로)
pub fn token_info(tok: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u64>> {
    unsafe {
        let mut need = 0u32;
        let _ = GetTokenInformation(tok, class, None, 0, &mut need);
        if need == 0 {
            return None;
        }
        let mut buf = vec![0u64; (need as usize).div_ceil(8)];
        GetTokenInformation(tok, class, Some(buf.as_mut_ptr() as *mut _), need, &mut need).ok()?;
        Some(buf)
    }
}

/// SID → "S-1-5-..." 문자열
pub fn sid_string(sid: PSID) -> Option<String> {
    unsafe {
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(sid, &mut s).ok()?;
        let r = s.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(s.0 as *mut _)));
        r
    }
}

pub fn token_user_sid(tok: &Token) -> Option<String> {
    let buf = token_info(tok.0, TokenUser)?;
    let tu = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    sid_string(tu.User.Sid)
}

/// 토큰이 관리자 계정인지. UAC로 걸러진 토큰(관리자 그룹이 '거부 전용')도 관리자 계정으로 친다.
pub fn token_is_admin(tok: HANDLE) -> bool {
    if let Some(buf) = token_info(tok, TokenUser) {
        let tu = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
        if sid_string(tu.User.Sid).as_deref() == Some("S-1-5-18") {
            return true;
        }
    }
    let Some(buf) = token_info(tok, TokenGroups) else { return false };
    unsafe {
        let g = &*(buf.as_ptr() as *const TOKEN_GROUPS);
        let groups = std::slice::from_raw_parts(g.Groups.as_ptr(), g.GroupCount as usize);
        groups.iter().any(|x| {
            const SE_GROUP_ENABLED: u32 = 0x4;
            const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x10;
            let on = x.Attributes & (SE_GROUP_ENABLED | SE_GROUP_USE_FOR_DENY_ONLY) != 0;
            on && sid_string(x.Sid).as_deref() == Some("S-1-5-32-544")
        })
    }
}

/// 이 세션에 로그인한 사용자의 토큰 (SYSTEM일 때만). 로그인 전(로그인 화면)이면 None.
pub fn user_token() -> Option<Token> {
    let mut h = HANDLE::default();
    unsafe { WTSQueryUserToken(session_id(), &mut h) }.ok()?;
    Some(Token(h))
}

/// 사용자 권한으로 프로그램 실행 (SYSTEM에서만). wait를 주면 끝날 때까지 기다려 종료 코드를 돌려준다.
pub fn run_as_user(cmdline: &str, wait: Option<Duration>) -> Result<Option<u32>, String> {
    let tok = user_token().ok_or("이 화면에 로그인한 사용자가 없습니다")?;
    unsafe {
        let mut desk: Vec<u16> = "winsta0\\default".encode_utf16().chain([0]).collect();
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desk.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let mut cmd: Vec<u16> = cmdline.encode_utf16().chain([0]).collect();
        // 사용자의 환경 변수 (LOCALAPPDATA 등이 SYSTEM 것이 되지 않게)
        let mut env: *mut std::ffi::c_void = std::ptr::null_mut();
        let have_env = CreateEnvironmentBlock(&mut env, Some(tok.0), false).is_ok();
        let flags = if have_env { CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT } else { CREATE_NO_WINDOW };
        let r = CreateProcessAsUserW(
            Some(tok.0),
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            if have_env { Some(env as *const _) } else { None },
            PCWSTR::null(),
            &si,
            &mut pi,
        );
        if have_env {
            let _ = DestroyEnvironmentBlock(env);
        }
        r.map_err(|e| format!("사용자 권한으로 실행하지 못함: {e}"))?;
        let _ = CloseHandle(pi.hThread);
        let out = match wait {
            None => Ok(None),
            Some(d) => {
                if WaitForSingleObject(pi.hProcess, d.as_millis() as u32) != WAIT_OBJECT_0 {
                    Err(format!("사용자 권한 프로그램이 {}초 안에 끝나지 않음", d.as_secs()))
                } else {
                    let mut code = 0u32;
                    let _ = GetExitCodeProcess(pi.hProcess, &mut code);
                    Ok(Some(code))
                }
            }
        };
        let _ = CloseHandle(pi.hProcess);
        out
    }
}

/// 알려진 폴더 (다운로드, LocalAppData 등) — 화면 앞 사용자 기준. 시스템 모드에서 로그인 전이면 None.
pub fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let tok = if is_system() { Some(user_token()?) } else { None };
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, tok.as_ref().map(|t| t.0)).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// 공용 사용자 폴더 (C:\Users\Public) — 시스템 모드에서 로그인 전일 때 쓴다
pub fn public_dir() -> PathBuf {
    std::env::var_os("PUBLIC").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"))
}

/// 화면 잠금 (Win+L과 같음). SYSTEM은 '로그인한 사용자'가 아니라서 LockWorkStation이 듣지 않으므로 사용자 권한으로.
pub fn lock_screen() -> Result<(), String> {
    if crate::desktop::input_desktop_name().eq_ignore_ascii_case("winlogon") {
        return Ok(()); // 이미 잠금 화면/로그인 화면
    }
    if is_system() {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        match run_as_user(&format!("\"{root}\\System32\\rundll32.exe\" user32.dll,LockWorkStation"), None) {
            Ok(_) => {
                info!("화면 잠금 (사용자 권한으로 실행)");
                return Ok(());
            }
            Err(e) => warn!("사용자 권한으로 화면 잠금 실패, 직접 시도: {e}"),
        }
    }
    unsafe { windows::Win32::System::Shutdown::LockWorkStation() }.map_err(|e| format!("화면을 잠그지 못했습니다: {e}"))?;
    info!("화면 잠금");
    Ok(())
}
