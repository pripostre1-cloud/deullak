//! 호스트 엔진 (Deullak.exe --agent [--data-dir <폴더>] [--owner <pid>]).
//!
//! - 서비스가 화면 세션에 SYSTEM 권한으로 띄운다 (설치한 호스팅, 임시 서비스)
//! - 설치 없이 일반 권한으로 호스팅할 때는 메인 창이 바로 띄운다 (--owner: 메인 창이 끝나면 같이 끝남)
//!
//! 로그는 데이터 폴더의 agent.log, 상태(접속 중인 기기·fps 등)는 status.json — 서비스나 메인 창이 읽는다.

use std::path::PathBuf;

pub fn main(args: &[String]) -> i32 {
    let get = |k: &str| args.iter().position(|x| x == k).and_then(|i| args.get(i + 1)).cloned();
    if let Some(pid) = get("--owner").and_then(|p| p.parse::<u32>().ok()) {
        if !watch_owner(pid) {
            return 0; // 메인 창이 벌써 끝남
        }
    }
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    // 직접 연결(QUIC)이 패킷을 고르게 나눠 보낼 수 있게 1ms 타이머 (창 없는 프로세스라 기본 15.6ms)
    viewer::high_res_timer();
    let dir = get("--data-dir").map(PathBuf::from).unwrap_or_else(crate::config::service_data_dir);
    let _ = std::fs::create_dir_all(&dir);
    let log = dir.join("agent.log");
    crate::util::rotate_log(&log, 2_000_000);
    crate::util::init_log(Some(log), false);
    info!(
        "호스트 시작: pid {}, 세션 {}, SYSTEM {}, 데이터 {}",
        std::process::id(),
        crate::user::session_id(),
        crate::user::is_system(),
        dir.display()
    );
    let a = crate::server::Args {
        data_dir: dir.clone(),
        port: None,
        bind: None,
        no_tls: false,
        status: Some(dir.join("status.json")),
    };
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            crate::util::log_line("ERROR", &format!("tokio: {e}"));
            return 1;
        }
    };
    // 서비스 상태(원격 Ctrl+Alt+Del 가능 여부)를 별도 스레드에서 미리 읽어 로그인 응답이 늦어지지 않게 한다
    crate::session::warm_cad_cache();
    match rt.block_on(crate::server::run(a)) {
        Ok(()) => 0,
        Err(e) => {
            crate::util::log_line("ERROR", &e);
            1
        }
    }
}

/// 주인(메인 창) 프로세스가 끝나면 이 호스트도 끝낸다. 주인이 이미 없으면 false.
fn watch_owner(pid: u32) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    let Ok(h) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else { return false };
    let raw = h.0 as isize;
    std::thread::spawn(move || {
        unsafe { WaitForSingleObject(HANDLE(raw as *mut _), INFINITE) };
        info!("메인 창이 끝나서 호스트도 끝냅니다");
        crate::display::restore_leftovers(); // 바꿔 둔 해상도가 있으면 되돌리고
        std::process::exit(0);
    });
    true
}
