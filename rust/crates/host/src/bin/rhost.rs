//! 개발용: Rust 호스트를 콘솔에서 실행 (로그가 화면에 나옴).
//! 사용: rhost [--port 8444] [--data-dir ..\data] [--bind 0.0.0.0] [--no-tls] [--log 파일]

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let get = |k: &str| a.iter().position(|x| x == k).and_then(|i| a.get(i + 1)).cloned();
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    host::util::init_log(get("--log").map(Into::into), true);
    let args = host::server::Args {
        data_dir: get("--data-dir").map(Into::into).unwrap_or_else(|| "data".into()),
        port: get("--port").and_then(|p| p.parse().ok()),
        bind: get("--bind"),
        no_tls: a.iter().any(|x| x == "--no-tls"),
        status: get("--status").map(Into::into),
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio");
    if let Err(e) = rt.block_on(host::server::run(args)) {
        host::util::log_line("ERROR", &e);
        std::process::exit(1);
    }
}
