//! DeullakHost.exe — 들락의 이 PC 호스팅 엔진 (메인 창 Deullak.exe가 설치·조작한다).
//!
//! 원격 화면을 보는 쪽(Deullak.exe)과 나눈 이유: 호스트 엔진은 서비스·SYSTEM 권한 실행·입력 주입 같은 기능이 있어서
//! 서명 없는 프로그램이면 스마트 앱 컨트롤이 막기 쉽다. 접속만 하는 기기에는 Deullak.exe만 있으면 된다.
//!
//! 모드 (인자):
//!   --install-service [--port N] [--import 폴더] [--manual]   서비스 설치 (UAC 확인)
//!   --uninstall-service                  서비스 제거
//!   --service                            (서비스 관리자가 실행) 호스트 감독 + 제어 파이프
//!   --agent [--data-dir 폴더]            (서비스가 화면 세션에 실행) 호스트 엔진
//!   --clip-helper get|set <json>         (호스트가 사용자 권한으로 실행) 클립보드 파일 목록 도우미
//!   --service-console --data-dir 폴더    (개발용) 서비스 없이 감시 + 제어 파이프

#![windows_subsystem = "windows"]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--service") => host::service::run(),
        Some("--service-console") => host::service::console(&args),
        Some("--agent") => host::agent::main(&args),
        Some("--clip-helper") if args.len() >= 3 => host::clipboard::helper_main(&args[1], &args[2]),
        Some("--install-service" | "--uninstall-service") => host::install::main(&args),
        _ => {
            use windows::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
            use viewer::lang::t;
            use windows::core::HSTRING;
            let text = HSTRING::from(t(
                "DeullakHost.exe는 이 PC 호스팅 엔진입니다.\n\nDeullak.exe를 실행해서 ‘이 PC 호스팅’ 탭에서 설치·설정하세요.",
                "DeullakHost.exe is the hosting engine for this PC.\n\nRun Deullak.exe and set it up on the ‘Host this PC’ tab.",
            ));
            let title = HSTRING::from(t("들락", "Deullak"));
            unsafe {
                MessageBoxW(None, &text, &title, MB_OK | MB_ICONINFORMATION);
            }
            0
        }
    };
    std::process::exit(code);
}
