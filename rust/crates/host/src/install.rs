//! 호스트 서비스 설치·제거 (관리자 권한). 설치 프로그램(installer\deullak.iss)과 메인 창이 부른다.
//!
//!   DeullakHost.exe --install-service [--port N] [--import <파이썬 호스트 data 폴더>] [--manual] [--no-copy] [--log 파일]
//!     1. 데이터 폴더 %ProgramData%\Deullak (SYSTEM·관리자만 읽고 쓰게 — 비밀번호 해시와 인증서 키가 있다)
//!     2. --import: 파이썬 호스트의 config.json·cert.pem·key.pem을 가져온다 (이미 있으면 그대로 — 저장된 지문·비밀번호 유지)
//!     3. 자기 자신을 %ProgramFiles%\Deullak\DeullakHost.exe로 복사 (도는 중인 서비스는 먼저 멈춤, --no-copy면 이 자리 그대로)
//!     4. 서비스 DeullakHost 등록(이미 있으면 설정 갱신) — 부팅 때 자동 시작(--manual이면 수동), 죽으면 5초 뒤 다시
//!     5. 방화벽: 개인 네트워크에서 그 포트(TCP·UDP)를 이 프로그램에만 열기
//!     6. 서비스 시작
//!   DeullakHost.exe --uninstall-service : 서비스 멈추고 지우기, 방화벽 규칙 지우기 (데이터·프로그램 파일은 남김)
//!
//! 관리자 권한이 아니면 UAC 확인을 거쳐 자기 자신을 다시 실행한다. 결과는 로그 파일(기본 %TEMP%\Deullak-install.log)과 종료 코드.

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::*;
use windows::Win32::Security::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, PCWSTR, w};
use windows_service::service::*;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::service::NAME;

const RULE: &str = "Deullak Host";
// 이름을 바꾸기 전(Remote)의 것: 설치할 때 지우거나 가져온다
const LEGACY_SERVICE: &str = "RemoteHost";
const LEGACY_RULE: &str = "Remote Host";
const LEGACY_DIR: &str = "Remote";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn main(args: &[String]) -> i32 {
    let get = |k: &str| args.iter().position(|x| x == k).and_then(|i| args.get(i + 1)).cloned();
    let log = get("--log").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("Deullak-install.log"));
    if !is_elevated() {
        return relaunch_elevated(args, &log);
    }
    crate::util::init_log(Some(log), true);
    let r = match args.first().map(String::as_str) {
        Some("--install-service") => install(args, &get),
        Some("--uninstall-service") => uninstall(),
        _ => Err("모르는 명령".into()),
    };
    match r {
        Ok(()) => {
            info!("완료");
            0
        }
        Err(e) => {
            crate::util::log_line("ERROR", &e);
            1
        }
    }
}

fn is_elevated() -> bool {
    unsafe {
        let mut h = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h).is_err() {
            return false;
        }
        let t = crate::user::Token(h);
        crate::user::token_info(t.0, TokenElevation)
            .map(|b| (*(b.as_ptr() as *const TOKEN_ELEVATION)).TokenIsElevated != 0)
            .unwrap_or(false)
    }
}

/// UAC 확인을 거쳐 같은 인자로 다시 실행하고 끝날 때까지 기다린다
fn relaunch_elevated(args: &[String], log: &Path) -> i32 {
    let Ok(exe) = std::env::current_exe() else { return 1 };
    let mut params: Vec<String> = args.iter().map(|a| format!("\"{a}\"")).collect();
    if !args.iter().any(|a| a == "--log") {
        params.push("--log".into());
        params.push(format!("\"{}\"", log.display()));
    }
    let file = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(params.join(" "));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        // ShellExecuteEx는 셸 확장을 쓸 수 있어서 COM(STA)이 필요하다
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED | windows::Win32::System::Com::COINIT_DISABLE_OLE1DDE,
        );
        if ShellExecuteExW(&mut info).is_err() || info.hProcess.is_invalid() {
            return 1223; // ERROR_CANCELLED: UAC에서 '아니요'
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code as i32
    }
}

/// 설치 위치: %ProgramFiles%\Deullak\DeullakHost.exe
pub fn program_path() -> PathBuf {
    std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("Deullak")
        .join("DeullakHost.exe")
}

fn install(args: &[String], get: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let dir = crate::config::service_data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    protect_dir(&dir)?;
    info!("데이터 폴더: {} (SYSTEM·관리자만)", dir.display());
    // 이름을 바꾸기 전(Remote)의 데이터가 있으면 가져온다 (비밀번호·인증서 유지 → 저장된 지문이 계속 맞음)
    if !dir.join("config.json").exists() {
        if let Some(old) = dir.parent().map(|p| p.join(LEGACY_DIR)).filter(|o| o.join("config.json").exists()) {
            info!("예전 데이터 가져오기: {}", old.display());
            import(&old, &dir)?;
        }
    }
    if let Some(src) = get("--import") {
        import(Path::new(&src), &dir)?;
    }
    if let Some(p) = get("--port") {
        let port: u16 = p.parse().map_err(|_| format!("포트가 숫자가 아님: {p}"))?;
        crate::config::update(&dir, |v| {
            v.insert("port".into(), port.into());
        })?;
    }
    crate::config::ensure_cert(&dir)?;
    let cfg = crate::config::load(&dir);
    if cfg.password_hash.is_none() {
        warn!("접속 비밀번호가 아직 없습니다 — 정할 때까지 호스트는 시작하지 않습니다");
    }

    remove_legacy();
    stop_service()?;
    // --no-copy: 설치 프로그램이 이미 제자리에 둔 이 파일을 그대로 등록.
    // 단 Program Files 안일 때만 — SYSTEM으로 도는 서비스 파일은 관리자만 바꿀 수 있는 곳에 있어야 한다
    // (사용자가 쓸 수 있는 폴더면 그 파일을 바꿔치기해서 SYSTEM 권한을 얻을 수 있음)
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = if args.iter().any(|a| a == "--no-copy") && in_program_files(&me) {
        me
    } else {
        let t = program_path();
        copy_self(&t)?;
        t
    };
    register(&target, args.iter().any(|a| a == "--manual"))?;
    firewall_set(cfg.port, &target)?;
    info!("방화벽: 개인 네트워크 TCP·UDP {} 허용 ({})", cfg.port, target.display());
    start_service()?;
    info!("서비스 시작함: {NAME} (포트 {})", cfg.port);
    Ok(())
}

/// 파일이 Program Files(관리자만 쓸 수 있는 곳) 안에 있는지
fn in_program_files(p: &Path) -> bool {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    match (std::fs::canonicalize(p), std::fs::canonicalize(pf)) {
        (Ok(a), Ok(b)) => a.starts_with(b),
        _ => false,
    }
}

/// 이름을 바꾸기 전(Remote)의 서비스와 방화벽 규칙을 지운다 (데이터 폴더는 남김 — 위에서 가져옴)
fn remove_legacy() {
    let Ok(mgr) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) else { return };
    if let Ok(s) = mgr.open_service(LEGACY_SERVICE, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS | ServiceAccess::DELETE) {
        if s.query_status().map(|st| st.current_state != ServiceState::Stopped).unwrap_or(false) {
            let _ = s.stop();
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(20)
                && s.query_status().map(|st| st.current_state != ServiceState::Stopped).unwrap_or(false)
            {
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        match s.delete() {
            Ok(()) => info!("예전 서비스를 지웠습니다: {LEGACY_SERVICE}"),
            Err(e) => warn!("예전 서비스를 지우지 못함: {e}"),
        }
    }
    firewall_remove_named(LEGACY_RULE);
}

fn uninstall() -> Result<(), String> {
    remove_legacy();
    stop_service()?;
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(|e| e.to_string())?;
    match mgr.open_service(NAME, ServiceAccess::DELETE) {
        Ok(s) => {
            s.delete().map_err(|e| format!("서비스 지우기: {e}"))?;
            info!("서비스를 지웠습니다: {NAME}");
        }
        Err(_) => info!("서비스가 없습니다: {NAME}"),
    }
    firewall_remove();
    info!("방화벽 규칙을 지웠습니다");
    Ok(())
}

/// 데이터 폴더 권한: SYSTEM과 관리자만 (위에서 물려받는 권한은 끊는다)
fn protect_dir(dir: &Path) -> Result<(), String> {
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"), SDDL_REVISION_1, &mut sd, None)
            .map_err(|e| e.to_string())?;
        let mut present = windows::core::BOOL(0);
        let mut defaulted = windows::core::BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted).map_err(|e| e.to_string())?;
        let r = SetNamedSecurityInfoW(
            &HSTRING::from(dir.as_os_str()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        );
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        if r != ERROR_SUCCESS {
            return Err(format!("데이터 폴더 권한: {}", windows::core::Error::from(r)));
        }
    }
    Ok(())
}

/// 파이썬 호스트의 설정·인증서 가져오기 (이미 있는 파일은 그대로)
fn import(src: &Path, dir: &Path) -> Result<(), String> {
    for name in ["config.json", "cert.pem", "key.pem"] {
        let (from, to) = (src.join(name), dir.join(name));
        if to.exists() {
            info!("가져오기: {name}은 이미 있어서 그대로 둠");
        } else if from.exists() {
            std::fs::copy(&from, &to).map_err(|e| format!("{name} 가져오기: {e}"))?;
            info!("가져옴: {}", from.display());
        }
    }
    Ok(())
}

fn copy_self(target: &Path) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let same = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    };
    if same(&me, target) {
        return Ok(());
    }
    if let Some(d) = target.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    // 방금 멈춘 호스트가 아직 파일을 잡고 있을 수 있어서 잠깐 다시 시도
    let t0 = Instant::now();
    loop {
        match std::fs::copy(&me, target) {
            Ok(_) => {
                info!("복사: {} → {}", me.display(), target.display());
                return Ok(());
            }
            Err(e) if t0.elapsed() < Duration::from_secs(15) => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => return Err(format!("{} 복사: {e}", target.display())),
        }
    }
}

fn register(exe: &Path, manual: bool) -> Result<(), String> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|e| format!("서비스 관리자: {e}"))?;
    let info = ServiceInfo {
        name: OsString::from(NAME),
        display_name: OsString::from("들락 호스트"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: if manual { ServiceStartType::OnDemand } else { ServiceStartType::AutoStart },
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: vec![OsString::from("--service")],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS;
    let svc = match mgr.open_service(NAME, access) {
        Ok(s) => {
            s.change_config(&info).map_err(|e| format!("서비스 설정 바꾸기: {e}"))?;
            info!("서비스 설정을 갱신했습니다: {NAME}");
            s
        }
        Err(_) => {
            let s = mgr.create_service(&info, access).map_err(|e| format!("서비스 만들기: {e}"))?;
            info!("서비스를 만들었습니다: {NAME}");
            s
        }
    };
    let _ = svc.set_description("이 PC의 화면·소리·입력을 들락 원격 연결로 보내는 호스트 (잠금 화면·UAC 포함)");
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(5) };
    let _ = svc.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart.clone(), restart.clone(), restart]),
    });
    Ok(())
}

fn stop_service() -> Result<(), String> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(|e| e.to_string())?;
    let Ok(svc) = mgr.open_service(NAME, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS) else { return Ok(()) };
    let st = svc.query_status().map_err(|e| e.to_string())?;
    if st.current_state == ServiceState::Stopped {
        return Ok(());
    }
    let _ = svc.stop();
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(20) {
        if svc.query_status().map(|s| s.current_state == ServiceState::Stopped).unwrap_or(true) {
            info!("서비스를 멈췄습니다");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err("서비스가 20초 안에 멈추지 않았습니다".into())
}

fn start_service() -> Result<(), String> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(|e| e.to_string())?;
    let svc = mgr.open_service(NAME, ServiceAccess::START).map_err(|e| format!("서비스 열기: {e}"))?;
    svc.start::<&str>(&[]).map_err(|e| format!("서비스 시작: {e}"))
}

/// 서비스 상태 (설치되어 있지 않으면 None) — 일반 권한으로도 볼 수 있다
pub fn service_state() -> Option<ServiceState> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
    let s = mgr.open_service(NAME, ServiceAccess::QUERY_STATUS).ok()?;
    s.query_status().ok().map(|st| st.current_state)
}

/// 부팅 때 자동으로 시작하는지
pub fn autostart() -> Option<bool> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
    let s = mgr.open_service(NAME, ServiceAccess::QUERY_CONFIG).ok()?;
    s.query_config().ok().map(|c| c.start_type == ServiceStartType::AutoStart)
}

/// 부팅 때 자동 시작 켜기/끄기 (서비스 자신 = SYSTEM이 제어 파이프 요청으로 실행)
pub fn set_autostart(on: bool) -> Result<(), String> {
    let out = std::process::Command::new("sc.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["config", NAME, "start=", if on { "auto" } else { "demand" }])
        .output()
        .map_err(|e| format!("sc.exe: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("시작 방식을 바꾸지 못했습니다 ({})", out.status)) }
}

fn netsh(args: &[String]) -> Result<(), String> {
    let mut c = std::process::Command::new("netsh");
    c.creation_flags(CREATE_NO_WINDOW);
    for a in args {
        c.raw_arg(a);
    }
    let out = c.output().map_err(|e| format!("netsh: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("netsh 실패 ({})", out.status)) }
}

/// 방화벽: 개인 네트워크에서 이 포트(TCP·UDP)를 이 프로그램에만 연다 (같은 이름의 규칙은 먼저 지움)
pub fn firewall_set(port: u16, exe: &Path) -> Result<(), String> {
    firewall_remove();
    for proto in ["TCP", "UDP"] {
        netsh(&[
            "advfirewall".into(),
            "firewall".into(),
            "add".into(),
            "rule".into(),
            format!("name=\"{RULE} ({proto})\""),
            "dir=in".into(),
            "action=allow".into(),
            format!("protocol={proto}"),
            format!("localport={port}"),
            "profile=private".into(),
            format!("program=\"{}\"", exe.display()),
            "enable=yes".into(),
        ])?;
    }
    Ok(())
}

pub fn firewall_remove() {
    firewall_remove_named(RULE);
}

fn firewall_remove_named(rule: &str) {
    for proto in ["TCP", "UDP"] {
        let _ = netsh(&[
            "advfirewall".into(),
            "firewall".into(),
            "delete".into(),
            "rule".into(),
            format!("name=\"{rule} ({proto})\""),
        ]);
    }
}
