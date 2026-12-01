//! Remote.exe — 통합 원격 프로그램.
//!
//! 모드 (인자):
//!   --view [주소] [--setup] [--check]   원격 화면 창
//!   (메인 창·호스트 엔진·서비스는 다음 단계에서 추가)

#![windows_subsystem = "windows"]

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // 메인 창이 생기기 전까지는 인자 없이 실행해도 원격 화면 창 (지금 RemoteDirect와 같은 동작)
    if let Some(i) = args.iter().position(|a| a == "--view") {
        args.remove(i);
    }
    std::process::exit(viewer::run(args));
}
