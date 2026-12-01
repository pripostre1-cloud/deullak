//! 서비스가 화면 세션에 SYSTEM 권한으로 띄우는 호스트 (DeullakHost.exe --agent [--data-dir <폴더>]).
//!
//! 로그는 데이터 폴더의 agent.log, 상태(접속 중인 기기·fps 등)는 status.json — 서비스가 읽어서 메인 창에 보여 준다.

use std::path::PathBuf;

pub fn main(args: &[String]) -> i32 {
    let get = |k: &str| args.iter().position(|x| x == k).and_then(|i| args.get(i + 1)).cloned();
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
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
    match rt.block_on(crate::server::run(a)) {
        Ok(()) => 0,
        Err(e) => {
            crate::util::log_line("ERROR", &e);
            1
        }
    }
}
