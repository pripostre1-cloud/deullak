//! 코덱 비교 (웹 뷰어의 '코덱 비교'·코덱 '자동'): 지금 화면으로 짧은 스크롤 영상을 만들어 코덱마다 인코딩해 보고
//! 인코딩 시간과 화질(PSNR, 원본과의 차이)을 잰다. 인코딩한 패킷은 뷰어로 보내서 뷰어 기기의 디코딩 시간도 재게 한다
//! (기기마다 하드웨어 디코더가 다르므로). 파이썬 호스트(host/bench.py)와 같은 방식·같은 메시지.
//!
//! - 화질: 인코딩한 것을 이 PC의 GPU 디코더로 다시 풀어서 원본 NV12와 밝기(Y)를 비교한다. 4프레임마다 하나씩.
//!   NV12는 제한 범위(16~235)라서 차이를 전체 범위로 늘려 계산한다 (파이썬 호스트의 회색 PSNR과 비슷한 값).
//! - 결과: {"h264": {"encoder", "enc_ms", "psnr", "kb"} 또는 {"skipped": 이유}, ...}

use std::collections::VecDeque;
use std::time::Instant;

use serde_json::{Value, json};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::Result;

use crate::capture::Capture;
use crate::convert::Converter;
use crate::stream::{Codecs, Opened, Use, VideoEncoder, codec_of, kind_of};

/// 코덱마다 인코딩할 프레임 수 (약 0.4초 분량)
const FRAMES: u32 = 24;
/// 프레임마다 아래로 스크롤하는 줄 수 (움직임이 있어야 인코더 차이가 드러난다)
const SCROLL: u32 = 8;
/// 비교용 샘플 패킷의 종류 (뷰어가 디코딩 시간만 재고 화면에는 그리지 않음)
pub const BENCH_KIND: u8 = 9;

/// 뷰어로 보낼 샘플 패킷 하나
pub struct Sample {
    pub kind: u8,
    pub index: u32,
    pub key: bool,
    pub data: Vec<u8>,
}

/// 지금 화면(cap.frame)으로 코덱마다 비교한다. 출력 크기 ow×oh, 지금 설정의 fps·비트레이트(bps).
pub fn run(
    cap: &Capture,
    ow: u32,
    oh: u32,
    fps: u32,
    bitrate: u32,
    codecs: &Codecs,
    lang: viewer::lang::Lang,
) -> (Value, Vec<Sample>) {
    let mut results = serde_json::Map::new();
    let mut samples = Vec::new();
    let t0 = Instant::now();
    for name in ["h264", "hevc", "av1"] {
        let names = codecs.get(name);
        if names.is_empty() {
            continue; // 이 PC에서 쓸 수 없는 코덱
        }
        if names.iter().all(|n| n == crate::swenc::NAME) {
            // CPU 인코더는 실시간용으로 느려서 자동 선택에서 뺀다 (파이썬 호스트와 같음)
            results.insert(name.into(), json!({"skipped": lang.pick("CPU 인코더만 있음", "CPU encoder only")}));
            continue;
        }
        match one(cap, name, ow, oh, fps, bitrate) {
            Ok((r, s)) => {
                info!(
                    "코덱 비교 {name}: {} 인코딩 {}ms 화질 {}dB {}KB/프레임",
                    r["encoder"].as_str().unwrap_or(""),
                    r["enc_ms"],
                    r["psnr"],
                    r["kb"]
                );
                results.insert(name.into(), r);
                samples.extend(s);
            }
            Err(e) => {
                warn!("코덱 비교 {name}: {e}");
                results.insert(name.into(), json!({"skipped": e.chars().take(80).collect::<String>()}));
            }
        }
    }
    info!("코덱 비교 끝 ({:.1}초)", t0.elapsed().as_secs_f64());
    (Value::Object(results), samples)
}

fn one(cap: &Capture, name: &str, ow: u32, oh: u32, fps: u32, bitrate: u32) -> std::result::Result<(Value, Vec<Sample>), String> {
    let e = |e: windows::core::Error| e.to_string();
    let (w, h) = (cap.width, cap.height);
    // 스크롤한 화면을 만들 텍스처와, 그것을 NV12로 바꾸는 변환기 (실제 전송과 같은 크기·변환)
    let scr = unsafe {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        cap.frame.GetDesc(&mut d);
        let mut t = None;
        cap.device.CreateTexture2D(&d, None, Some(&mut t)).map_err(e)?;
        t.unwrap()
    };
    let mut conv = Converter::new(&cap.device, &cap.ctx, &scr, w, h, ow, oh, 2).map_err(e)?;
    let Opened { mut enc, name: enc_name, .. } =
        VideoEncoder::open_on(&cap.device, &conv.textures(), codec_of(name), ow, oh, fps, bitrate, Use::All)?;
    // 화질을 재는 디코더 (같은 그래픽카드에서)
    let mgr = unsafe {
        let _ = MFStartup(crate::encode::MF_VERSION, MFSTARTUP_NOSOCKET);
        let mut token = 0u32;
        let mut m = None;
        MFCreateDXGIDeviceManager(&mut token, &mut m).map_err(e)?;
        let m: IMFDXGIDeviceManager = m.unwrap();
        m.ResetDevice(&cap.device, token).map_err(e)?;
        m
    };
    let vcodec = match name {
        "hevc" => viewer::decode::Codec::Hevc,
        "av1" => viewer::decode::Codec::Av1,
        _ => viewer::decode::Codec::H264,
    };
    let mut dec = viewer::decode::Decoder::new(Some(&mgr), vcodec, (ow, oh)).ok();

    let kind = kind_of(name);
    let (mut enc_ms, mut psnrs, mut samples, mut bytes) = (Vec::new(), Vec::new(), Vec::new(), 0usize);
    // 디코더에서 나올 차례의 원본 (화질을 잴 프레임이면 밝기 평면)
    let mut waiting: VecDeque<Option<Vec<u8>>> = VecDeque::new();
    for i in 0..FRAMES {
        unsafe { scroll(cap, &scr, (i * SCROLL) % h, w, h) };
        let nv12 = conv.convert().map_err(e)?;
        let measure = i % 4 == 3;
        waiting.push_back(if measure { Some(unsafe { read_y(cap, &nv12, 0, ow, oh) }.map_err(e)?) } else { None });
        let t = Instant::now();
        let (data, key) = enc.encode(&nv12, i == 0)?;
        enc_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        bytes += data.len();
        if let Some(d) = dec.as_mut() {
            match d.decode(&data) {
                Ok(frames) => {
                    for f in frames {
                        if let Some(Some(src)) = waiting.pop_front() {
                            if let Ok(y) = unsafe { read_y(cap, &f.tex, f.index, ow, oh) } {
                                psnrs.push(psnr(&src, &y));
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!("코덱 비교 {name}: 디코딩 실패 ({err}) — 화질은 재지 않음");
                    dec = None;
                }
            }
        }
        samples.push(Sample { kind, index: i, key, data });
    }
    // 처음 두 프레임은 준비 단계라 빼고, 중앙값으로 (그 순간 그래픽카드가 다른 일로 바쁜 프레임 하나에 흔들리지 않게 —
    // 평균을 쓸 때는 H.264가 한 번 10ms로 재져서 자동 선택이 H.265로 바뀐 적이 있다)
    let enc_avg = median(&enc_ms[2.min(enc_ms.len())..]);
    let r = json!({
        "encoder": enc_name,
        "enc_ms": (enc_avg * 100.0).round() / 100.0,
        "psnr": if psnrs.is_empty() { Value::Null } else { json!((mean(&psnrs) * 100.0).round() / 100.0) },
        "kb": ((bytes as f64 / FRAMES as f64 / 1024.0) * 10.0).round() / 10.0,
    });
    Ok((r, samples))
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = s.len();
    if n % 2 == 1 { s[n / 2] } else { (s[n / 2 - 1] + s[n / 2]) / 2.0 }
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
}

/// 원본 화면을 k줄 아래로 굴린 그림을 dst에 (아래로 넘친 줄은 위로)
unsafe fn scroll(cap: &Capture, dst: &ID3D11Texture2D, k: u32, w: u32, h: u32) {
    unsafe {
        if k == 0 {
            cap.ctx.CopyResource(dst, &cap.frame);
            return;
        }
        let b1 = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h - k, back: 1 };
        cap.ctx.CopySubresourceRegion(dst, 0, 0, k, 0, &cap.frame, 0, Some(&b1));
        let b2 = D3D11_BOX { left: 0, top: h - k, front: 0, right: w, bottom: h, back: 1 };
        cap.ctx.CopySubresourceRegion(dst, 0, 0, 0, 0, &cap.frame, 0, Some(&b2));
    }
}

/// NV12 텍스처(배열이면 그 칸)의 밝기 평면 왼쪽 위 w×h를 CPU로 읽는다
unsafe fn read_y(cap: &Capture, tex: &ID3D11Texture2D, sub: u32, w: u32, h: u32) -> Result<Vec<u8>> {
    unsafe {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        let sd = D3D11_TEXTURE2D_DESC {
            Width: d.Width,
            Height: d.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: d.Format,
            SampleDesc: d.SampleDesc,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut st = None;
        cap.device.CreateTexture2D(&sd, None, Some(&mut st))?;
        let st: ID3D11Texture2D = st.unwrap();
        cap.ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, tex, sub, None);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        cap.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
        let (rw, rh) = (w.min(d.Width) as usize, h.min(d.Height) as usize);
        let mut out = Vec::with_capacity(rw * rh);
        for y in 0..rh {
            let row = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), rw);
            out.extend_from_slice(row);
        }
        cap.ctx.Unmap(&st, 0);
        Ok(out)
    }
}

/// 밝기 PSNR (dB). 제한 범위(16~235)의 차이를 전체 범위(0~255)로 늘려서 계산한다.
fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let n = a.len().min(b.len()).max(1);
    let mut sum = 0f64;
    for i in 0..n {
        let d = a[i] as f64 - b[i] as f64;
        sum += d * d;
    }
    let scale = 255.0 / 219.0;
    let mse = (sum / n as f64) * scale * scale;
    10.0 * (255.0f64 * 255.0 / mse.max(1e-6)).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_ignores_one_slow_frame() {
        let v = [3.5, 3.6, 3.4, 12.0, 3.5];
        assert!((median(&v) - 3.5).abs() < 1e-9);
        assert!((median(&[1.0, 3.0]) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn psnr_values() {
        let a = vec![100u8; 1000];
        assert!(psnr(&a, &a) > 90.0); // 같으면 아주 큼
        let b = vec![110u8; 1000];
        // 차이 10(제한 범위) → 전체 범위 11.64 → MSE 135.6 → 26.8dB
        assert!((psnr(&a, &b) - 26.8).abs() < 0.1);
    }
}
