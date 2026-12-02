//! Deullak.exe — 들락: 원격 연결 + 이 PC 호스팅 + 설정을 exe 하나로 (설치하지 않고 실행해도 다 된다).
//!
//! 모드 (인자):
//!   (없음)                               메인 창: 연결 / 이 PC 호스팅 / 설정
//!   --view [--host id | 주소] [--setup] [--check]   원격 화면 창 (주소만 주고 실행해도 이것)
//!   --agent [--data-dir 폴더] [--owner pid]          호스트 엔진 (서비스가 SYSTEM으로, 또는 메인 창이 일반 권한으로 띄움)
//!   --install-service [--temporary --owner pid] [--port N] [--import 폴더] [--manual] [--no-copy]
//!                                        서비스 설치 (UAC 확인). --temporary: 설치 없이 잠금 화면·UAC까지 (임시 서비스)
//!   --uninstall-service                  서비스 제거
//!   --service                            (서비스 관리자가 실행) 호스트 감독 + 제어 파이프
//!   --clip-helper get|set <json>         (호스트가 사용자 권한으로 실행) 클립보드 파일 목록 도우미
//!   --service-console --data-dir 폴더    (개발용) 서비스 없이 감시 + 제어 파이프
//!
//! 접속 전용 Deullak-Viewer.exe(viewer_main.rs)는 호스팅 엔진이 빠진 것 — 스마트 앱 컨트롤이 켜진 PC용.

#![windows_subsystem = "windows"]

mod mainwin;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        None => mainwin::run(true),
        Some("--service") => host::service::run(),
        Some("--service-console") => host::service::console(&args),
        Some("--agent") => host::agent::main(&args),
        Some("--clip-helper") if args.len() >= 3 => host::clipboard::helper_main(&args[1], &args[2]),
        Some("--install-service" | "--uninstall-service") => host::install::main(&args),
        Some(_) => {
            // --view, 또는 주소만 주고 실행 (예전 RemoteDirect처럼)
            if let Some(i) = args.iter().position(|a| a == "--view") {
                args.remove(i);
            }
            viewer::run(args)
        }
    };
    std::process::exit(code);
}
