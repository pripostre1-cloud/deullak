//! Remote.exe — 통합 원격 프로그램.
//!
//! 모드 (인자):
//!   --view [주소] [--setup] [--check]   원격 화면 창 (인자 없이 실행해도 지금은 이것)
//!   --install-service [--port N] [--import 폴더] [--manual]   이 PC 호스팅 서비스 설치 (UAC 확인)
//!   --uninstall-service                  서비스 제거
//!   --service                            (서비스 관리자가 실행) 호스트 감독 + 제어 파이프
//!   --agent [--data-dir 폴더]            (서비스가 화면 세션에 실행) 호스트 엔진
//!   --clip-helper get|set <json>         (호스트가 사용자 권한으로 실행) 클립보드 파일 목록 도우미
//!   (메인 창은 다음 단계에서 추가)

#![windows_subsystem = "windows"]

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--service") => host::service::run(),
        Some("--service-console") => host::service::console(&args), // 개발용
        Some("--agent") => host::agent::main(&args),
        Some("--clip-helper") if args.len() >= 3 => host::clipboard::helper_main(&args[1], &args[2]),
        Some("--install-service" | "--uninstall-service") => host::install::main(&args),
        _ => {
            // 메인 창이 생기기 전까지는 인자 없이 실행해도 원격 화면 창 (지금 RemoteDirect와 같은 동작)
            if let Some(i) = args.iter().position(|a| a == "--view") {
                args.remove(i);
            }
            viewer::run(args)
        }
    };
    std::process::exit(code);
}
