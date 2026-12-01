//! 개발용: 화면 캡처 → NV12 → 하드웨어 인코딩 지연 재기 (주 모니터).
//! 사용: hostbench [초=10] [fps=120] [Mbps=20] [h264|hevc|av1] [출력 파일]
//! 화면이 안 바뀌면 마지막 화면을 다시 인코딩한다 (인코딩 시간은 같고, 반복으로 따로 센다).

use host::capture::{Capture, outputs};
use host::convert::Converter;
use host::encode::{Codec, Encoder};
use std::collections::HashMap;
use std::io::Write;
use std::time::{Duration, Instant};

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn line(name: &str, v: &mut Vec<f64>) {
    let avg = if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };
    println!(
        "  {name:<22} 평균 {avg:6.2}  중간 {:6.2}  95% {:6.2}  최대 {:6.2} ms  ({}개)",
        pct(v, 0.5),
        pct(v, 0.95),
        pct(v, 1.0),
        v.len()
    );
}

/// 다른 그래픽카드에서 Media Foundation 인코더 시험 (RH_ADAPTER)
fn other_adapter(ai: u32, cap: &mut Capture, secs: f64, fps: u32, mbps: u32, codec: Codec, out: Option<&str>) {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    let (w, h) = (cap.width, cap.height);
    let (device, ctx, name) = unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1().expect("DXGI");
        let ad = f.EnumAdapters1(ai).expect("그런 그래픽카드가 없음");
        let d = ad.GetDesc1().expect("desc");
        let n = String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string();
        let (mut dev, mut c) = (None, None);
        D3D11CreateDevice(
            &ad,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut c),
        )
        .expect("장치");
        let dev: ID3D11Device = dev.unwrap();
        let _ = windows::core::Interface::cast::<ID3D11Multithread>(&dev).map(|m| m.SetMultithreadProtected(true));
        (dev, c.unwrap(), n)
    };
    let tex = unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut t = None;
        device.CreateTexture2D(&desc, None, Some(&mut t)).expect("텍스처");
        t.unwrap()
    };
    let mut conv = Converter::new(&device, &ctx, &tex, w, h, w, h, 4).expect("NV12 변환");
    println!("인코딩 장치: {name} (LUID {:#x})", host::encode::device_luid(&device));
    for (n, l) in host::encode::list(codec, Some(host::encode::device_luid(&device))) {
        println!("  하드웨어 인코더: {n}  {l}");
    }
    let enc = Encoder::new(&device, codec, w, h, fps, mbps * 1_000_000).expect("인코더");
    println!("인코더: {} [{codec:?}, {fps}fps, {mbps}Mbps]", enc.name);
    let mut file = out.map(|p| std::fs::File::create(p).expect("출력 파일"));
    let (mut up_ms, mut enc_ms) = (Vec::new(), Vec::new());
    let (mut n, mut packets, mut keys, mut bytes) = (0u64, 0u32, 0u32, 0usize);
    let start = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let mut take = |p: host::encode::Packet| {
        enc_ms.push((p.done - p.submitted).as_secs_f64() * 1000.0);
        packets += 1;
        keys += p.key as u32;
        bytes += p.data.len();
        if let Some(f) = file.as_mut() {
            let _ = f.write_all(&p.data);
        }
    };
    while start.elapsed().as_secs_f64() < secs {
        let t0 = Instant::now();
        let _ = cap.acquire(0);
        let px = cap.read_frame().expect("화면 읽기");
        unsafe { ctx.UpdateSubresource(&tex, 0, None, px.as_ptr() as *const _, w * 4, 0) };
        up_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let nv12 = conv.convert().expect("변환");
        enc.submit(nv12, n == 0, n);
        while let Ok(p) = enc.rx.try_recv() {
            take(p);
        }
        n += 1;
        if let Some(rest) = interval.checked_sub(t0.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    let end = Instant::now() + Duration::from_millis(500);
    while Instant::now() < end {
        if let Ok(p) = enc.rx.recv_timeout(Duration::from_millis(50)) {
            take(p);
        }
    }
    let el = start.elapsed().as_secs_f64();
    println!("\n{el:.1}초: 넣은 프레임 {n}, 나온 패킷 {packets} (키 {keys}), {:.1} Mbps", bytes as f64 * 8.0 / el / 1e6);
    line("화면 읽기+올리기", &mut up_ms);
    line("인코딩", &mut enc_ms);
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let secs: f64 = a.first().and_then(|s| s.parse().ok()).unwrap_or(10.0);
    let fps: u32 = a.get(1).and_then(|s| s.parse().ok()).unwrap_or(120);
    let mbps: u32 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(20);
    let codec = match a.get(3).map(|s| s.as_str()) {
        Some("hevc") => Codec::Hevc,
        Some("av1") => Codec::Av1,
        _ => Codec::H264,
    };
    let out_path = a.get(4).cloned();

    let outs = outputs().expect("모니터 목록");
    for o in &outs {
        println!(
            "모니터 {}-{} {} {}x{} {}{}",
            o.adapter,
            o.output,
            o.name,
            o.rect.right - o.rect.left,
            o.rect.bottom - o.rect.top,
            o.adapter_name,
            if o.primary { " (주)" } else { "" }
        );
    }
    let info = outs.iter().find(|o| o.primary).unwrap_or(&outs[0]).clone();
    let mut cap = Capture::new(&info).expect("캡처");
    // RH_ADAPTER=n: 다른 그래픽카드(예: 모니터가 안 붙은 내장 GPU)의 Media Foundation 인코더 시험.
    // 화면을 CPU로 읽어 그 카드의 텍스처로 올린 뒤, 그 카드에서 NV12 변환·인코딩한다 (올리는 시간은 따로 셈).
    if let Some(ai) = std::env::var("RH_ADAPTER").ok().and_then(|s| s.parse::<u32>().ok()) {
        other_adapter(ai, &mut cap, secs, fps, mbps, codec, out_path.as_deref());
        return;
    }
    let mut conv = Converter::new(&cap.device, &cap.ctx, &cap.frame, cap.width, cap.height, cap.width, cap.height, 4).expect("NV12 변환");
    println!("캡처 장치 LUID {:#x}", host::encode::device_luid(&cap.device));
    for (n, l) in host::encode::list(codec, Some(host::encode::device_luid(&cap.device))) {
        println!("  하드웨어 인코더: {n}  {l}");
    }
    let t_open = Instant::now();
    // 기본은 NVENC 직접, RH_BACKEND=mf면 Media Foundation 인코더
    let use_mf = std::env::var("RH_BACKEND").as_deref() == Ok("mf");
    let mut nv = if use_mf {
        None
    } else {
        Some(
            host::nvenc::NvEncoder::new(&cap.device, codec, cap.width, cap.height, fps, mbps * 1_000_000, &conv.textures())
                .expect("NVENC"),
        )
    };
    let enc = if use_mf {
        Some(Encoder::new(&cap.device, codec, cap.width, cap.height, fps, mbps * 1_000_000).expect("인코더"))
    } else {
        None
    };
    let enc_name = nv.as_ref().map(|e| e.name.clone()).or(enc.as_ref().map(|e| e.name.clone())).unwrap_or_default();
    println!(
        "캡처 {}x{} ({}) → 인코더 {} [{:?}, {fps}fps, {mbps}Mbps] (여는 데 {:.0}ms)",
        cap.width,
        cap.height,
        info.adapter_name,
        enc_name,
        codec,
        t_open.elapsed().as_secs_f64() * 1000.0
    );
    let mut file = out_path.as_ref().map(|p| std::fs::File::create(p).expect("출력 파일"));

    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let start = Instant::now();
    let mut next = start;
    let (mut have, mut fresh, mut repeats, mut n) = (false, 0u32, 0u32, 0u64);
    let mut ready: HashMap<u64, (Instant, bool)> = HashMap::new();
    let (mut conv_ms, mut enc_new, mut enc_rep, mut total_new) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut bytes, mut packets, mut keys) = (0usize, 0u32, 0u32);
    let mut take = |p: host::encode::Packet, ready: &mut HashMap<u64, (Instant, bool)>| {
        let now = p.done;
        let enc_ms = (now - p.submitted).as_secs_f64() * 1000.0;
        if let Some((t, new)) = ready.remove(&p.tag) {
            if new {
                enc_new.push(enc_ms);
                total_new.push((now - t).as_secs_f64() * 1000.0);
            } else {
                enc_rep.push(enc_ms);
            }
        }
        bytes += p.data.len();
        packets += 1;
        keys += p.key as u32;
        if let Some(f) = file.as_mut() {
            let _ = f.write_all(&p.data);
        }
    };
    while start.elapsed().as_secs_f64() < secs {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
        let got = match cap.acquire(0) {
            Ok(g) => g,
            Err(e) => {
                println!("캡처 오류: {e}");
                break;
            }
        };
        if got {
            have = true;
            fresh += 1;
        } else if have {
            repeats += 1;
        } else {
            next += interval;
            continue;
        }
        // 시험용: 첫 화면의 원본 픽셀을 저장 (RH_DUMP=파일) → 스트림 첫 프레임과 색 비교
        if n == 0 {
            if let Ok(p) = std::env::var("RH_DUMP") {
                let px = cap.read_frame().expect("화면 읽기");
                let mut f = std::fs::File::create(&p).expect("덤프 파일");
                let _ = f.write_all(&cap.width.to_le_bytes());
                let _ = f.write_all(&cap.height.to_le_bytes());
                let _ = f.write_all(&px);
            }
        }
        let t1 = Instant::now();
        let tex = conv.convert().expect("변환");
        unsafe { cap.ctx.Flush() };
        conv_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        ready.insert(n, (t1, got));
        if let Some(nv) = nv.as_mut() {
            let submitted = Instant::now();
            let (data, key) = nv.encode(&tex, n == 0).expect("NVENC 인코딩");
            take(host::encode::Packet { data, key, submitted, done: Instant::now(), tag: n }, &mut ready);
        } else if let Some(enc) = enc.as_ref() {
            enc.submit(tex, n == 0, n);
            while let Ok(p) = enc.rx.try_recv() {
                take(p, &mut ready);
            }
        }
        n += 1;
        next += interval;
        if next + interval < Instant::now() {
            next = Instant::now();
        }
    }
    let end = Instant::now() + Duration::from_millis(300);
    while let Some(enc) = enc.as_ref() {
        if Instant::now() >= end {
            break;
        }
        if let Ok(p) = enc.rx.recv_timeout(Duration::from_millis(50)) {
            take(p, &mut ready);
        }
    }
    let el = start.elapsed().as_secs_f64();
    println!(
        "\n{el:.1}초: 넣은 프레임 {n} (새 화면 {fresh}, 반복 {repeats}), 나온 패킷 {packets} (키 {keys}), {:.1} Mbps",
        bytes as f64 * 8.0 / el / 1e6
    );
    line("NV12 변환 (CPU 쪽)", &mut conv_ms);
    line("인코딩 (새 화면)", &mut enc_new);
    line("인코딩 (반복)", &mut enc_rep);
    line("캡처 완료→패킷 (새 화면)", &mut total_new);
}
