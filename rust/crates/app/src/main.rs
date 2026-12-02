//! Deullak.exe — 들락: 통합 원격 프로그램 (메인 창과 원격 화면 창).
//!
//! 모드 (인자):
//!   (없음)                               메인 창: 연결 / 이 PC 호스팅 / 설정
//!   --view [--host id | 주소] [--setup] [--check]   원격 화면 창 (주소만 주고 실행해도 이것)
//!
//! 이 PC 호스팅 엔진(서비스·호스트)은 같은 폴더의 DeullakHost.exe — 메인 창이 제어 파이프로 조작하고 설치할 때 실행한다.

#![windows_subsystem = "windows"]

mod mainwin;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let code = if args.is_empty() {
        mainwin::run()
    } else {
        // --view, 또는 주소만 주고 실행 (예전 RemoteDirect처럼)
        if let Some(i) = args.iter().position(|a| a == "--view") {
            args.remove(i);
        }
        viewer::run(args)
    };
    std::process::exit(code);
}

/// 알림 상자 (창이 없을 때의 오류 표시)
pub fn message(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::HSTRING;
    let title = HSTRING::from(viewer::lang::t("들락", "Deullak"));
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), &title, MB_OK | MB_ICONERROR);
    }
}
