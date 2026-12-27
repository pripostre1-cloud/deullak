//! 원격 데스크톱 뷰어 (Deullak.exe --view): 원격 화면 창.
//!
//! 영상은 Windows의 Media Foundation 디코더로 GPU에서 디코딩하고, 그 GPU 텍스처를 CPU로 꺼내지 않고
//! Direct3D 11로 바로 그린다. 프로토콜은 웹 뷰어와 같다 (host/server.py).
//!
//! 인자: [주소] [--host <저장된 호스트 id>] [--setup] [--check]

mod app;
mod audio;
mod clipfiles;
mod config;
/// (호스트의 코덱 비교도 화질을 재려고 이 디코더를 쓴다)
pub mod decode;
mod decwork;
mod hook;
mod keys;
pub mod lang;
pub mod layout;
mod net;
mod noticeui;
mod render;
pub mod savefile;
pub mod store;
mod ui;
pub mod wake;
mod wakeui;
pub mod ways;
pub mod wol;

// 메인 창이 쓰는 것: 인증서 확인과 로그인(토큰 받기), 지연 측정, 주소 정리
pub use config::normalize_url;
pub use net::{RttProbe, Tls, login_token, measure_rtt, probe_tls, tls_host};
// 원격 화면 창이 들락 창의 깨우기를 부르는 길
pub use wakeui::{Waker, Woken};

use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

/// 이 프로그램 시작 후 ms (지연 계산용 시계)
pub fn now_ms() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// 이 프로세스의 타이머 해상도를 1ms로 (기본 15.6ms).
/// QUIC(직접 연결)은 패킷을 일정 간격으로 나눠 보내는데(pacing), 타이머가 거칠면 한 번에 보내는 양(약 14KB)이
/// 15.6ms마다로 묶여 7~9 Mbps에서 막히고 지연이 쌓인다. 창이 없거나 가려진 프로세스도 요청이 무시되지 않게
/// 전원 절약용 타이머 제한도 끈다 (Windows 11).
pub fn high_res_timer() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    unsafe {
        let st = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &st as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
        windows::Win32::Media::timeBeginPeriod(1);
    }
}

/// waker: ‘PC 깨우기’를 눌렀을 때 하는 일 (들락 창의 것)
pub fn run(args: Vec<String>, waker: Waker) -> i32 {
    let code = run_view(args, waker);
    // 직접 연결(P2P)을 닫는다고 호스트에 알림 (안 알리면 호스트가 20초 동안 붙들고 있음)
    relay::p2p::shutdown();
    code
}

fn run_view(mut args: Vec<String>, waker: Waker) -> i32 {
    now_ms();
    // 메인 창이 띄움: --host <id> (설정은 통합 설정의 그 호스트 항목)
    if let Some(i) = args.iter().position(|a| a == "--host") {
        if i + 1 < args.len() {
            config::set_host(args.remove(i + 1));
        }
        args.remove(i);
    }
    // 메인 창이 연결 직전에 고른 연결 방식: --via <길>[#relay]
    if let Some(i) = args.iter().position(|a| a == "--via") {
        if i + 1 < args.len() {
            config::set_via(&args.remove(i + 1));
        }
        args.remove(i);
    }
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    config::init_log();
    high_res_timer();
    // 원격 화면 창은 들락 ID 호스트에 기기끼리 직접 연결(P2P)을 먼저 시도한다 — 메인 창에서 띄웠으면 고른 방식대로
    // ('중계만'이면 안 함), 주소·ID만 주고 띄웠으면 예전 설정(viewer.p2p)대로
    net::allow_p2p(match config::host_id() {
        Some(_) => !config::via().is_some_and(|m| m.relay_only),
        None => store::load().viewer.p2p,
    });
    let setup = args.iter().any(|a| a == "--setup");
    if args.iter().any(|a| a == "--check") {
        return check();
    }
    let arg_url = args.iter().find(|a| !a.starts_with("--")).map(|u| config::normalize_url(u));

    if let Err(e) = config::check() {
        log!("{e}");
        ui::message(&e, true);
        return 1;
    }
    let mut cfg = config::load();
    let mut url = arg_url.clone().unwrap_or_else(|| cfg.url.clone());
    let mut pw: Option<String> = std::env::var("RD_TEST_PW").ok(); // 시험용 (숨긴 창 자동 시험)
    if pw.is_none() && (setup || url.is_empty() || cfg.token.is_empty() || url != cfg.url) {
        match ui::ask_login(&url, "") {
            Some((u, p)) => {
                url = u;
                pw = Some(p);
            }
            None => return 0,
        }
    }
    if url != cfg.url {
        cfg.url = url.clone();
        cfg.token.clear();
        config::save(&cfg);
    }

    // 인증서: 정식이면 그대로, 자체 서명이면 처음 한 번 확인받고 지문을 저장
    let tls = match net::probe_tls(&url) {
        Err(e) => {
            config::note_failed(&url);
            let m = if lang::ko() {
                format!("호스트에 연결할 수 없습니다.\n{url}\n\n{e}\n\n호스트가 켜져 있는지, 주소가 맞는지 확인하세요.")
            } else {
                format!("Can't reach the host.\n{url}\n\n{e}\n\nCheck that the host is running and the address is right.")
            };
            ui::message(&m, true);
            return 0;
        }
        Ok(Ok(t)) => t,
        Ok(Err(fp)) => {
            let key = url.split_once("://").map(|(_, r)| r).unwrap_or(&url).to_string();
            let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
            if cfg.pins.get(&key) != Some(&hex) {
                let short: Vec<String> = fp[..8].iter().map(|b| format!("{b:02X}")).collect();
                let fp = short.join(":");
                let text = match (cfg.pins.contains_key(&key), lang::ko()) {
                    (true, true) => format!("{key}의 인증서가 전과 다릅니다.\n\n호스트를 다시 설치했거나 인증서를 새로 만들었다면 정상입니다. 그런 적이 없다면 다른 PC일 수 있으니 접속하지 마세요.\n\n새 인증서 지문: {fp}…\n\n계속할까요?"),
                    (true, false) => format!("{key}'s certificate has changed.\n\nThat's expected if the host was reinstalled or its certificate renewed. Otherwise it may be a different PC — don't connect.\n\nNew certificate fingerprint: {fp}…\n\nContinue?"),
                    (false, true) => format!("{key}는 자체 서명 인증서를 씁니다(호스트가 직접 만든 인증서).\n\n인증서 지문: {fp}…\n\n내 호스트가 맞으면 '예'를 누르세요. 다음부터는 이 인증서일 때만 접속합니다."),
                    (false, false) => format!("{key} uses a self-signed certificate (made by the host itself).\n\nCertificate fingerprint: {fp}…\n\nIf this is your host, press ‘Yes’. From then on only this certificate is accepted."),
                };
                if !ui::confirm(&text) {
                    return 0;
                }
                cfg.pins.insert(key, hex);
                config::save(&cfg);
            }
            net::Tls::Pin(fp)
        }
    };
    let creds = match pw {
        Some(p) => serde_json::json!({"pw": p}),
        None => serde_json::json!({"token": cfg.token}),
    };
    log!("접속: {url}");
    app::run(cfg, url, tls, creds, waker)
}

/// 실행에 필요한 것 확인 (Direct3D 11, H.264 GPU 디코더, 소리 장치) → 로그에 기록
pub fn check() -> i32 {
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Media::MediaFoundation::*;
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let _ = MFStartup(decode::MF_VERSION, MFSTARTUP_NOSOCKET);
        let mut device = None;
        let d3d = D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .is_ok();
        let mut results = Vec::new();
        if let Some(device) = device {
            let device: ID3D11Device = device;
            if let Ok(mt) = windows::core::Interface::cast::<ID3D11Multithread>(&device) {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut token = 0u32;
            let mut mgr = None;
            if MFCreateDXGIDeviceManager(&mut token, &mut mgr).is_ok() {
                let mgr: IMFDXGIDeviceManager = mgr.unwrap();
                let _ = mgr.ResetDevice(&device, token);
                for c in [decode::Codec::H264, decode::Codec::Hevc, decode::Codec::Av1] {
                    let r = decode::Decoder::new(Some(&mgr), c, (1920, 1080));
                    results.push(format!("{}={}", c.name(), match &r {
                        Ok(d) => if d.gpu { "GPU" } else { "CPU" },
                        Err(_) => "없음",
                    }));
                }
            }
        }
        let snd = audio::Audio::new().is_ok();
        log!("확인: Direct3D11={d3d} 디코더 {} 소리={snd}", results.join(" "));
        if d3d && results.first().map(|s| s.ends_with("GPU")).unwrap_or(false) { 0 } else { 1 }
    }
}

#[cfg(test)]
mod timer_tests {
    /// 1ms 잠자기가 실제로 얼마나 걸리는지 (타이머 해상도 확인)
    fn avg_sleep_ms() -> f64 {
        // tokio의 타이머(= QUIC pacing이 기다리는 방식): IOCP 대기 시간이 시스템 타이머 해상도를 따른다
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let t0 = std::time::Instant::now();
            for _ in 0..50 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            t0.elapsed().as_secs_f64() * 1000.0 / 50.0
        })
    }

    #[test]
    #[ignore] // 수동: cargo test -p viewer --lib timer -- --ignored --nocapture
    fn timer_resolution() {
        let before = avg_sleep_ms();
        super::high_res_timer();
        let after = avg_sleep_ms();
        eprintln!("1ms sleep: before {before:.2} ms, after {after:.2} ms");
        assert!(after < 3.0);
    }
}
