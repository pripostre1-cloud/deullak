//! 원격 데스크톱 네이티브 뷰어 (Rust) — RemoteDirect.exe
//!
//! 영상은 Windows의 Media Foundation 디코더로 GPU에서 디코딩하고, 그 GPU 텍스처를 CPU로 꺼내지 않고
//! Direct3D 11로 바로 그린다. 프로토콜은 웹 뷰어와 같다 (host/server.py).
//!
//! 사용법: RemoteDirect.exe [주소] [--setup] [--check]

#![windows_subsystem = "windows"]

mod app;
mod audio;
mod clipfiles;
mod config;
mod decode;
mod hook;
mod keys;
mod net;
mod render;
mod ui;

use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

/// 이 프로그램 시작 후 ms (지연 계산용 시계)
pub fn now_ms() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

fn main() {
    now_ms();
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    config::init_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let setup = args.iter().any(|a| a == "--setup");
    if args.iter().any(|a| a == "--check") {
        std::process::exit(check());
    }
    let arg_url = args.iter().find(|a| !a.starts_with("--")).map(|u| config::normalize_url(u));

    let mut cfg = config::load();
    let mut url = arg_url.clone().unwrap_or_else(|| cfg.url.clone());
    let mut pw: Option<String> = std::env::var("RD_TEST_PW").ok(); // 시험용 (숨긴 창 자동 시험)
    if pw.is_none() && (setup || url.is_empty() || cfg.token.is_empty() || url != cfg.url) {
        match ui::ask_login(&url, "") {
            Some((u, p)) => {
                url = u;
                pw = Some(p);
            }
            None => return,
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
            ui::message(&format!("호스트에 연결할 수 없습니다.\n{url}\n\n{e}\n\n호스트가 켜져 있는지, 주소가 맞는지 확인하세요."), true);
            return;
        }
        Ok(Ok(t)) => t,
        Ok(Err(fp)) => {
            let key = url.split_once("://").map(|(_, r)| r).unwrap_or(&url).to_string();
            let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
            if cfg.pins.get(&key) != Some(&hex) {
                let short: Vec<String> = fp[..8].iter().map(|b| format!("{b:02X}")).collect();
                let text = if cfg.pins.contains_key(&key) {
                    format!("{key}의 인증서가 전과 다릅니다.\n\n호스트를 다시 설치했거나 인증서를 새로 만들었다면 정상입니다. 그런 적이 없다면 다른 PC일 수 있으니 접속하지 마세요.\n\n새 인증서 지문: {}…\n\n계속할까요?", short.join(":"))
                } else {
                    format!("{key}는 자체 서명 인증서를 씁니다(호스트가 직접 만든 인증서).\n\n인증서 지문: {}…\n\n내 호스트가 맞으면 '예'를 누르세요. 다음부터는 이 인증서일 때만 접속합니다.", short.join(":"))
                };
                if !ui::confirm(&text) {
                    return;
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
    std::process::exit(app::run(cfg, url, tls, creds));
}

/// 실행에 필요한 것 확인 (Direct3D 11, H.264 GPU 디코더, 소리 장치) → 로그에 기록
fn check() -> i32 {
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
