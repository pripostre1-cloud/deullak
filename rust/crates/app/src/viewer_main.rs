//! Deullak-Viewer.exe — 들락 접속 전용 (메인 창과 원격 화면 창, 호스팅 엔진은 빠짐).
//!
//! 서명 없는 프로그램을 막는 스마트 앱 컨트롤은 호스팅 엔진(서비스·SYSTEM 실행·입력 주입)이 든 exe를 막기 쉬워서,
//! 그런 PC에서 다른 PC에 접속할 수 있게 엔진 코드를 넣지 않은 것. 이미 설치된 호스팅은 메인 창에서 조작할 수 있다.
//!
//! 모드 (인자):
//!   (없음)                               메인 창: 연결 / 이 PC 호스팅(설치된 것만) / 설정
//!   --view [--host id | 주소] [--setup] [--check]   원격 화면 창 (주소만 주고 실행해도 이것)

#![windows_subsystem = "windows"]

mod mainwin;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        None => mainwin::run(false),
        Some("--service" | "--service-console" | "--agent" | "--clip-helper" | "--install-service" | "--uninstall-service") => {
            mainwin::message(viewer::lang::t(
                "Deullak-Viewer.exe는 접속 전용입니다. 이 PC를 호스트로 쓰려면 Deullak.exe를 쓰세요.",
                "Deullak-Viewer.exe only connects to other PCs. Use Deullak.exe to host this PC.",
            ));
            1
        }
        Some(_) => {
            if let Some(i) = args.iter().position(|a| a == "--view") {
                args.remove(i);
            }
            viewer::run(args)
        }
    };
    std::process::exit(code);
}
