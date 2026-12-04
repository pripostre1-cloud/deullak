//! 영상 스레드: 화면 캡처 → NV12 → 인코딩 → 세션으로 패킷 보내기 (파이썬 host/pipeline.py + _produce 이식).
//!
//! - 박자: '토큰 버킷'으로 평균은 설정 fps를 넘지 않게, 순간적인 짧은 간격은 허용 (고주사율 모니터에서
//!   60fps 콘텐츠가 들쭉날쭉 올라와도 놓치지 않게 — BURST장까지). 캡처할 수 있게 되면 새 화면이 올라오자마자 찍는다.
//!   (예전에는 평균을 설정 × 1.1까지 허용해서 90 요청에 99fps를 보냈다 — 접속 기기 화면 주사율을 넘는 프레임은 낭비)
//! - 화면이 멈추면 보내지 않는다. 멈춘 직후에는 마지막 화면을 두 번 더 보낸다 (디코더 버퍼 비우기).
//! - 뷰어가 받았다고 알려 오지 않은 프레임이 10개면(네트워크가 느림) 새로 만들지 않고 기다린다.
//! - 패킷 머리(14바이트): 종류 u8, 플래그 u8(1=키 프레임), 순번 u32, 캡처 시각 f64 ms (모두 리틀 엔디언)

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST;

use crate::capture::{Capture, OutputInfo, outputs};
use crate::convert::Converter;
use crate::cursor::{self, Shapes};
use crate::desktop::DesktopFollower;
use std::collections::HashSet;
use crate::encode::{Codec, Encoder};
use crate::nvenc::NvEncoder;
use crate::util::now_ms;

// 확인 안 된 프레임 수·대기열 제한과 화질 자동 조절 (ratectl.rs)
use crate::ratectl::{FpsCap, MAX_INFLIGHT, RateCtl};
const REPEAT_AFTER_CHANGE: u32 = 2;
const BURST: f64 = 3.0;
const HEADROOM: f64 = 1.0;

/// 인코더에 넣을 비트레이트: 실제로 fps장만 보내도 화질(rate)만큼 나가도록 (인코더는 want fps로 나눔)
fn enc_rate(rate: f64, want: u32, fps: u32) -> f64 {
    rate * want.max(1) as f64 / fps.clamp(1, want.max(1)) as f64
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub monitor: i32,
    pub fps: u32,
    pub bitrate_mbps: f64,
    pub scale: f64,
    pub codec: String,
    /// 접속 기기의 화면 크기 (화소) — 이보다 크게 보내지 않는다. 없으면 원래 크기 × scale
    pub fit: Option<(u32, u32)>,
}

impl Settings {
    pub fn from_json(m: &serde_json::Value, old: Option<&Settings>) -> Settings {
        let d = old.cloned().unwrap_or(Settings {
            monitor: -1, fps: 60, bitrate_mbps: 20.0, scale: 1.0, codec: "h264".into(), fit: None,
        });
        Settings {
            monitor: m["monitor"].as_i64().map(|v| v as i32).unwrap_or(d.monitor),
            fps: m["fps"].as_f64().map(|v| v as u32).unwrap_or(d.fps).clamp(5, 240),
            bitrate_mbps: m["bitrate"].as_f64().unwrap_or(d.bitrate_mbps).clamp(1.0, 200.0),
            scale: m["scale"].as_f64().unwrap_or(d.scale).clamp(0.25, 1.0),
            codec: match m["codec"].as_str().unwrap_or(&d.codec) {
                c @ ("h264" | "hevc" | "av1") => c.to_string(),
                _ => "h264".into(),
            },
            fit: match m["fit"].as_array() {
                Some(a) => {
                    let (w, h) = (a.first().and_then(|v| v.as_u64()).unwrap_or(0), a.get(1).and_then(|v| v.as_u64()).unwrap_or(0));
                    ((160..=16384).contains(&w) && (120..=16384).contains(&h)).then_some((w as u32, h as u32))
                }
                None => d.fit,
            },
        }
    }

    /// 이 모니터(w×h)에서 보낼 크기: 뷰어가 고른 비율(scale)로, 그리고 접속 기기 화면(fit)보다 크지 않게.
    /// 어차피 그쪽에서 줄여서 보여 줄 화소에 비트와 인코딩 시간을 쓰지 않으려고 (예: 2560×1440 → 1920×1080 노트북)
    pub fn out_size(&self, w: u32, h: u32) -> (u32, u32) {
        let mut k = self.scale;
        if let Some((fw, fh)) = self.fit {
            k = k.min(fw as f64 / w.max(1) as f64).min(fh as f64 / h.max(1) as f64);
        }
        let k = k.clamp(0.25, 1.0);
        (even(w as f64 * k), even(h as f64 * k))
    }
}

/// 나가는 것: 세션의 WebSocket 쓰기 작업이 받는다
pub enum Out {
    Json(String),
    Bin(Vec<u8>),
    Close,
}

/// 세션(네트워크 쪽)과 영상 스레드가 같이 보는 값
#[derive(Default)]
pub struct Shared {
    pub produced: AtomicU32,
    pub acked: AtomicU32,
    pub want_key: AtomicBool,
    pub closed: AtomicBool,
    /// 코덱 비교 요청 (웹 뷰어의 bench)
    pub bench: AtomicBool,
    /// 뷰어의 화면 언어가 영어 (뷰어에게 보내는 문장)
    pub en: AtomicBool,
    pub pending: Mutex<Option<Settings>>,
    /// 지금 보내는 모니터의 사각형 (left, top, w, h) — 입력 좌표 계산용
    pub rect: Mutex<(i32, i32, i32, i32)>,
    /// 지금 보내는 모니터 (번호, 장치 이름 \\.\DISPLAY1)
    pub monitor: Mutex<(i32, String)>,
    /// 뷰어가 프레임을 받은 시각 (순번, 뷰어 쪽 ms) — ack의 "r". 영상 스레드가 가져가서 한 방향 지연을 잰다
    pub ack_times: Mutex<std::collections::VecDeque<(u32, f64)>>,
}

impl Shared {
    /// ack에 받은 시각이 있으면 기억 (오래된 것은 버림 — 영상 스레드가 못 가져가는 경우 대비)
    pub fn note_ack_time(&self, seq: u32, r: f64) {
        let mut q = self.ack_times.lock().unwrap();
        q.push_back((seq, r));
        while q.len() > 256 {
            q.pop_front();
        }
    }
}

/// 코덱별로 이 PC가 쓸 수 있는 인코더 이름 (auth_ok의 codecs)
#[derive(Clone, Debug, Default)]
pub struct Codecs {
    pub h264: Vec<String>,
    pub hevc: Vec<String>,
    pub av1: Vec<String>,
}

impl Codecs {
    pub fn get(&self, c: &str) -> &[String] {
        match c {
            "hevc" => &self.hevc,
            "av1" => &self.av1,
            _ => &self.h264,
        }
    }
}

pub(crate) fn codec_of(s: &str) -> Codec {
    match s {
        "hevc" => Codec::Hevc,
        "av1" => Codec::Av1,
        _ => Codec::H264,
    }
}

pub(crate) fn kind_of(s: &str) -> u8 {
    match s {
        "hevc" => 5,
        "av1" => 6,
        _ => 1,
    }
}

/// NVENC 직접 또는 Media Foundation
pub(crate) enum VideoEncoder {
    Nv(NvEncoder),
    Mf(Encoder),
    /// 그래픽카드 인코더가 없을 때 (H.264만, CPU)
    Sw(crate::swenc::SwEncoder),
}

impl VideoEncoder {
    fn open(cap: &Capture, conv: &Converter, codec: Codec, w: u32, h: u32, fps: u32, bitrate: u32) -> Result<(VideoEncoder, String), String> {
        Self::open_on(&cap.device, &conv.textures(), codec, w, h, fps, bitrate)
    }

    /// 이 장치에서 연다 (textures: 인코더에 넣을 NV12 텍스처들 — NVENC는 미리 등록해 둔다)
    pub(crate) fn open_on(device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
                          textures: &[windows::Win32::Graphics::Direct3D11::ID3D11Texture2D], codec: Codec, w: u32, h: u32,
                          fps: u32, bitrate: u32) -> Result<(VideoEncoder, String), String> {
        // 시험용 (RH_FORCE_SW=1): 그래픽카드 인코더가 없는 PC처럼
        let force_sw = std::env::var_os("RH_FORCE_SW").is_some();
        let nv_err = if force_sw {
            "시험: 하드웨어 인코더 끔".to_string()
        } else {
            match NvEncoder::new(device, codec, w, h, fps, bitrate, textures) {
                Ok(e) => {
                    let n = e.name.clone();
                    return Ok((VideoEncoder::Nv(e), n));
                }
                Err(e) => e,
            }
        };
        let mf_err = if force_sw {
            String::new()
        } else {
            match Encoder::new(device, codec, w, h, fps, bitrate) {
                Ok(e) => {
                    let n = format!("{} (Media Foundation)", e.name);
                    return Ok((VideoEncoder::Mf(e), n));
                }
                Err(e) => e.to_string(),
            }
        };
        // 마지막 대안: Windows의 H.264 소프트웨어 인코더 (CPU)
        if codec == Codec::H264 {
            match crate::swenc::SwEncoder::new(device, w, h, fps, bitrate) {
                Ok(e) => return Ok((VideoEncoder::Sw(e), crate::swenc::NAME.to_string())),
                Err(e) => return Err(format!("NVENC: {nv_err} / Media Foundation: {mf_err} / CPU: {e}")),
            }
        }
        Err(format!("NVENC: {nv_err} / Media Foundation: {mf_err}"))
    }

    /// 비트레이트 바꾸기 (키 프레임 없이, 다음 프레임부터)
    pub(crate) fn set_bitrate(&mut self, bps: u32) -> Result<(), String> {
        match self {
            VideoEncoder::Nv(e) => e.set_bitrate(bps),
            VideoEncoder::Mf(e) => {
                e.set_bitrate(bps);
                Ok(())
            }
            VideoEncoder::Sw(e) => {
                e.set_bitrate(bps);
                Ok(())
            }
        }
    }

    pub(crate) fn encode(&mut self, tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, key: bool) -> Result<(Vec<u8>, bool), String> {
        match self {
            VideoEncoder::Nv(e) => e.encode(tex, key),
            VideoEncoder::Mf(e) => {
                e.submit(tex.clone(), key, 0);
                let p = e.rx.recv_timeout(Duration::from_millis(500)).map_err(|_| "인코더 응답 없음".to_string())?;
                Ok((p.data, p.key))
            }
            VideoEncoder::Sw(e) => e.encode(tex, key).map_err(|e| e.to_string()),
        }
    }
}

/// 시작할 때 한 번: 코덱별로 주 모니터 그래픽카드에서 열리는 인코더
pub fn probe() -> Codecs {
    let mut out = Codecs::default();
    let Ok(list) = outputs() else { return out };
    let Some(info) = list.iter().find(|o| o.primary).or(list.first()).cloned() else { return out };
    let Ok(cap) = Capture::new(&info) else { return out };
    let Ok(conv) = Converter::new(&cap.device, &cap.ctx, &cap.frame, cap.width, cap.height, 640, 360, 1) else { return out };
    for (name, codec) in [("h264", Codec::H264), ("hevc", Codec::Hevc), ("av1", Codec::Av1)] {
        if let Ok((_, n)) = VideoEncoder::open(&cap, &conv, codec, 640, 360, 30, 2_000_000) {
            let v = match name {
                "hevc" => &mut out.hevc,
                "av1" => &mut out.av1,
                _ => &mut out.h264,
            };
            v.push(n);
        }
    }
    out
}

fn monitors_json(list: &[OutputInfo]) -> serde_json::Value {
    json!(list
        .iter()
        .enumerate()
        .map(|(i, o)| json!({
            "index": i, "name": o.name, "left": o.rect.left, "top": o.rect.top,
            "width": o.rect.right - o.rect.left, "height": o.rect.bottom - o.rect.top, "primary": o.primary,
        }))
        .collect::<Vec<_>>())
}

fn even(v: f64) -> u32 {
    ((v.round() as u32) / 2 * 2).max(16)
}

struct Stage {
    cap: Capture,
    conv: Converter,
    enc: Option<(VideoEncoder, String)>,
    out_w: u32,
    out_h: u32,
}

/// 영상 스레드를 시작한다 (세션이 끝나면 shared.closed로 멈춤)
pub fn spawn(first: Settings, shared: Arc<Shared>, out: UnboundedSender<Out>, codecs: Codecs) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("stream".into())
        .spawn(move || {
            // 화면이 잠금 화면·UAC 창으로 바뀌었는데 캡처 스레드를 옮길 수 없으면(Windows 제약)
            // 그 스레드는 끝내고 새 스레드에서 이어서 돌린다
            let mut s = first;
            loop {
                let (sh, out, codecs) = (shared.clone(), out.clone(), codecs.clone());
                let r = std::thread::Builder::new()
                    .name("capture".into())
                    .spawn(move || {
                        unsafe {
                            let _ = windows::Win32::System::Com::CoInitializeEx(
                                None,
                                windows::Win32::System::Com::COINIT_MULTITHREADED,
                            );
                        }
                        run(s, &sh, &out, &codecs)
                    })
                    .expect("capture thread")
                    .join();
                match r {
                    Ok(Some(next)) if !shared.closed.load(Ordering::Relaxed) => {
                        info!("화면 전환 → 캡처 스레드를 새로 만들어 이어서 캡처");
                        s = next;
                    }
                    _ => break,
                }
            }
            info!("영상 스레드 끝");
        })
        .expect("stream thread")
}

/// 끝나면 None, 스레드를 새로 만들어야 하면 그때의 설정
fn run(first: Settings, sh: &Shared, out: &UnboundedSender<Out>, codecs: &Codecs) -> Option<Settings> {
    let send_json = |v: serde_json::Value| {
        let _ = out.send(Out::Json(v.to_string()));
    };
    let mut s = first;
    if codecs.get(&s.codec).is_empty() {
        s.codec = "h264".into();
    }
    let mut mons = outputs().unwrap_or_default();
    send_json(json!({"t": "monitors", "list": monitors_json(&mons)}));
    let mut stage: Option<Stage> = None;
    let mut need_info = true;
    let (mut tokens, mut token_t) = (BURST, Instant::now());
    let mut last_cap = Instant::now() - Duration::from_secs(1);
    let mut have_frame = false;
    let mut repeat_left = 0u32;
    let mut last_warn = Instant::now() - Duration::from_secs(60);
    // 1초 통계
    let mut stat_t = Instant::now();
    let (mut frames, mut enc_sum, mut enc_max, mut pmax, mut stalls, mut waiting) = (0u32, 0.0f64, 0.0f64, 0.0f64, 0u32, false);
    // 보낸 프레임 (번호, 보낸 시각) — 뷰어 확인까지 걸린 시간으로 평소 왕복과 대기열을 잰다
    let mut sent: std::collections::VecDeque<(u32, Instant, usize)> = std::collections::VecDeque::new();
    // 뷰어가 받은 시각 (순번, 뷰어 ms) — 보낸 시각(epoch부터 ms)과 빼서 한 방향 지연
    let epoch = Instant::now();
    let mut rx_times: std::collections::VecDeque<(u32, f64)> = std::collections::VecDeque::new();
    let mut ctl = RateCtl::new(s.bitrate_mbps * 1e6);
    // 아주 느린 회선에서 줄인 fps (프레임마다 화질을 지키려고)
    let mut cap = FpsCap::new(s.fps);
    // 인코더에 실제로 넣은 화질(전송 속도 기준)과 그때의 fps, 바꾸지 못하는 인코더인지
    // (RH_NO_ABR: 시험용 — 자동 조절 끄기)
    let (mut applied, mut fixed_rate) = (ctl.rate, std::env::var_os("RH_NO_ABR").is_some());
    let mut applied_fps = s.fps;
    // 대기열 때문에 건너뛴 횟수·가장 늦은 미확인 프레임 (5초마다 로그 — 느린 회선 진단용)
    let (mut q_waits, mut q_frames, mut q_age, mut q_t) = (0u32, 0u32, 0.0f64, Instant::now());

    let mut desk = DesktopFollower::new("캡처");
    let mut shapes = Shapes::default();
    let mut shapes_sent: HashSet<isize> = HashSet::new();
    let mut last_cur: Option<(f64, f64, bool, isize)> = None;
    // 커서가 바뀌었으면 (모양이 처음이면 모양 먼저) 뷰어에 알린다
    let mut send_cursor = |rect: (i32, i32, i32, i32)| {
        let (x, y, vis, h) = cursor::position();
        let r4 = |v: f64| (v * 10000.0).round() / 10000.0;
        let cur = (r4((x - rect.0) as f64 / rect.2.max(1) as f64), r4((y - rect.1) as f64 / rect.3.max(1) as f64), vis, h);
        if Some(cur) == last_cur {
            return;
        }
        last_cur = Some(cur);
        if vis && h != 0 && shapes_sent.insert(h) {
            if let Some(shape) = shapes.get(h) {
                let _ = out.send(Out::Json(shape.to_string()));
            }
        }
        let _ = out.send(Out::Json(json!({"t": "cur", "x": cur.0, "y": cur.1, "v": vis, "id": h}).to_string()));
    };
    while !sh.closed.load(Ordering::Relaxed) {
        // 잠금 화면·UAC 창으로 바뀌면 이 스레드를 그 화면으로 옮긴다 (못 옮기면 새 스레드에서)
        if desk.follow(false, Duration::from_millis(250)) {
            stage = None;
        }
        if desk.stuck {
            return Some(s);
        }
        // 1초마다 통계
        if stat_t.elapsed() >= Duration::from_secs(1) {
            let span = stat_t.elapsed().as_secs_f64();
            let mut st = json!({
                "t": "hstat", "fps": (frames as f64 / span * 10.0).round() / 10.0,
                "enc": ((enc_sum / frames.max(1) as f64) * 10.0).round() / 10.0, "stall": stalls,
                "rate": (applied / 1e5).round() / 10.0,
                "qmax": 0, "wmax": 0, "pmax": (pmax * 10.0).round() / 10.0, "encmax": (enc_max * 10.0).round() / 10.0,
                "amax": 0, "azero": 0, "gcmax": 0, "lagmax": 0,
            });
            // 아주 느린 회선이라 fps를 줄였으면 그 값 (뷰어 통계: "느린 회선 → 최대 N fps")
            if cap.fps < s.fps {
                st["cap"] = json!(cap.fps);
            }
            send_json(st);
            if pmax >= 30.0 {
                info!("호스트 멈춤 감지 (지난 1초 최대): 캡처→전송준비 {pmax:.0}ms, 인코딩 {enc_max:.0}ms");
            }
            stat_t = Instant::now();
            (frames, enc_sum, enc_max, pmax, stalls) = (0, 0.0, 0.0, 0.0, 0);
        }
        // 설정 바꾸기 (start를 다시 받음)
        if let Some(new) = sh.pending.lock().unwrap().take() {
            let mut new = new;
            if codecs.get(&new.codec).is_empty() {
                new.codec = "h264".into();
            }
            if new.monitor != s.monitor {
                stage = None;
                have_frame = false;
            } else if let Some(st) = stage.as_mut() {
                st.enc = None; // fps·화질·코덱·크기가 바뀌면 인코더를 새로
            }
            // 보낼 크기가 바뀌면 (비율, 접속 기기 화면 — 창을 다른 모니터로 옮김) 변환기부터 새로
            if stage.as_ref().is_some_and(|st| new.out_size(st.cap.width, st.cap.height) != (st.out_w, st.out_h)) {
                stage = None;
                have_frame = false;
            }
            if new.bitrate_mbps != s.bitrate_mbps {
                ctl = RateCtl::new(new.bitrate_mbps * 1e6);
            }
            s = new;
            sh.want_key.store(true, Ordering::Relaxed);
            need_info = true;
            if have_frame {
                repeat_left = repeat_left.max(1);
            }
        }
        let acked = sh.acked.load(Ordering::Relaxed);
        rx_times.extend(sh.ack_times.lock().unwrap().drain(..));
        while let Some(&(q, t, n)) = sent.front() {
            if acked.wrapping_sub(q) < 0x8000_0000 {
                sent.pop_front();
                // 뷰어가 받은 시각이 있으면 한 방향 지연 = 받은 시각 - 보낸 시각. 두 시계의 차이는 상수라 화질 조절이 최솟값을
                // 빼서 없앤다. 돌아오는 길(ack)의 흔들림과 이 스레드가 ack를 늦게 보는 것이 빠진다
                while rx_times.front().is_some_and(|&(r, _)| (r.wrapping_sub(q) as i32) < 0) {
                    rx_times.pop_front();
                }
                let owd = match rx_times.front() {
                    Some(&(r, at)) if r == q => {
                        rx_times.pop_front();
                        Some(at - t.duration_since(epoch).as_secs_f64() * 1000.0)
                    }
                    _ => None,
                };
                ctl.on_ack(n, t.elapsed().as_secs_f64() * 1000.0, owd);
            } else {
                break;
            }
        }
        while rx_times.len() > 256 {
            rx_times.pop_front();
        }
        let oldest = sent.front().map(|(_, t, _)| t.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0);
        ctl.update(oldest);
        let base = ctl.base().unwrap_or(f64::MAX);
        // 뷰어가 못 받은 프레임이 많거나, 가장 오래된 것이 평소보다 많이 늦으면(=대기열이 쌓임) 새 프레임은 건너뛰고 기다림
        let inflight = sh.produced.load(Ordering::Relaxed).wrapping_sub(acked);
        let late = base < f64::MAX && oldest > base + ctl.queue_ms();
        if let Some(n) = ctl.note.take() {
            info!("화질 자동 조절: {n}");
        }
        q_age = q_age.max(oldest);
        if q_t.elapsed() >= Duration::from_secs(5) {
            // 지난 5초 동안 화질을 전달 속도로 내린 횟수, 10% 내린 횟수, 이미 실어 나른 속도라 넘긴 튐, 가장 길었던 밀림, 막힘 기준
            let adj = format!(
                "내림 {}번, 조금 내림 {}번, 넘긴 튐 {}번, 가장 긴 밀림 {:.0}ms, 막힘 기준 {:.0}ms",
                ctl.cuts, ctl.trims, ctl.ignored, ctl.longest, ctl.target
            );
            if q_waits > 0 {
                info!(
                    "영상 대기열 제한 (지난 5초): {q_waits}번 기다림, 보냄 {q_frames}장, 평소 확인 {:.0}ms, 가장 늦은 확인 {q_age:.0}ms, 화질 {:.1}Mbps, {adj}",
                    if base < f64::MAX { base } else { -1.0 },
                    applied / 1e6
                );
            } else if applied < ctl.max {
                info!("화질 자동 조절: {:.1}Mbps (설정 {:.0}Mbps), 평소 확인 {:.0}ms, {adj}", applied / 1e6, ctl.max / 1e6, base.min(9999.0));
            }
            (q_waits, q_frames, q_age, q_t) = (0, 0, 0.0, Instant::now());
            (ctl.cuts, ctl.trims, ctl.ignored, ctl.longest) = (0, 0, 0, 0.0);
        }
        if inflight >= MAX_INFLIGHT || (late && inflight > 0) {
            ctl.on_wait();
            if !waiting {
                stalls += 1;
                waiting = true;
                if inflight < MAX_INFLIGHT {
                    q_waits += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        waiting = false;

        // 캡처·변환기 준비
        if stage.is_none() {
            let idx = if s.monitor >= 0 && (s.monitor as usize) < mons.len() {
                s.monitor as usize
            } else {
                mons.iter().position(|o| o.primary).unwrap_or(0)
            };
            s.monitor = idx as i32;
            let made = mons.get(idx).ok_or("모니터가 없음".to_string()).and_then(|o| {
                let cap = Capture::new(o).map_err(|e| e.to_string())?;
                let (ow, oh) = s.out_size(cap.width, cap.height);
                match s.fit {
                    Some((fw, fh)) if (ow, oh) != (cap.width, cap.height) => {
                        info!("보낼 크기: {}x{} → {ow}x{oh} (접속 기기 화면 {fw}x{fh}, 비율 {})", cap.width, cap.height, s.scale)
                    }
                    // 줄이지 않아도 접속 기기가 알려 준 화면 크기는 남긴다 (맞춤이 제대로 오는지 확인용)
                    Some((fw, fh)) => info!("보낼 크기: {}x{} 그대로 (접속 기기 화면 {fw}x{fh})", cap.width, cap.height),
                    None => {}
                }
                let conv = Converter::new(&cap.device, &cap.ctx, &cap.frame, cap.width, cap.height, ow, oh, 4)
                    .map_err(|e| e.to_string())?;
                Ok(Stage { cap, conv, enc: None, out_w: ow, out_h: oh })
            });
            match made {
                Ok(st) => {
                    let r = st.cap.info.rect;
                    *sh.rect.lock().unwrap() = (r.left, r.top, r.right - r.left, r.bottom - r.top);
                    *sh.monitor.lock().unwrap() = (s.monitor, st.cap.info.name.clone());
                    stage = Some(st);
                    have_frame = false;
                    sh.want_key.store(true, Ordering::Relaxed);
                }
                Err(e) => {
                    if last_warn.elapsed() > Duration::from_secs(10) {
                        warn!("캡처 시작 실패 ({e}), 잠시 후 재시도");
                        last_warn = Instant::now();
                    }
                    let new = outputs().unwrap_or_default();
                    if monitors_json(&new) != monitors_json(&mons) {
                        mons = new;
                        send_json(json!({"t": "monitors", "list": monitors_json(&mons)}));
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        let st = stage.as_mut().unwrap();
        // 아주 느린 회선: 프레임 수를 줄여 프레임마다 화질을 지킨다. 비트레이트를 못 바꾸는 인코더는 프레임당 몫도
        // 못 바꾸므로 그대로 (그때는 프레임 건너뛰기가 회선에 맞춘다)
        let fps = if fixed_rate { s.fps } else { cap.update(ctl.rate, st.out_w as f64 * st.out_h as f64, s.fps, Instant::now()) };
        if let Some(n) = cap.note.take() {
            info!("{n}");
        }

        // 인코더 준비 (H.265/AV1이 안 열리면 H.264로)
        if st.enc.is_none() {
            let bitrate = enc_rate(ctl.rate, s.fps, fps) as u32;
            (applied, applied_fps) = (ctl.rate, fps);
            match VideoEncoder::open(&st.cap, &st.conv, codec_of(&s.codec), st.out_w, st.out_h, s.fps, bitrate) {
                Ok(e) => {
                    info!("인코더: {} {}x{} {}fps {}Mbps", e.1, st.out_w, st.out_h, s.fps, (applied / 1e5).round() / 10.0);
                    st.enc = Some(e);
                    sh.want_key.store(true, Ordering::Relaxed);
                    need_info = true;
                }
                Err(e) => {
                    warn!("인코더를 열 수 없음 ({}): {e}", s.codec);
                    if s.codec != "h264" {
                        s.codec = "h264".into();
                    } else {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    continue;
                }
            }
        }
        if need_info {
            need_info = false;
            send_json(json!({
                "t": "video", "codec": s.codec, "encoder": st.enc.as_ref().map(|e| e.1.clone()).unwrap_or_default(),
                "w": st.out_w, "h": st.out_h, "srcw": st.cap.width, "srch": st.cap.height,
                "monitor": s.monitor, "fps": s.fps, "bitrate": s.bitrate_mbps, "scale": s.scale,
            }));
        }
        // 코덱 비교 (웹 뷰어가 요청): 지금 화면으로 코덱마다 짧게 인코딩해 보고 결과와 샘플을 보낸다.
        // 그동안(2~3초) 실제 전송은 쉬고, 끝나면 키 프레임부터 다시
        if sh.bench.swap(false, Ordering::Relaxed) {
            if !have_frame {
                let lang = if sh.en.load(Ordering::Relaxed) { viewer::lang::Lang::En } else { viewer::lang::Lang::Ko };
                send_json(json!({"t": "bench_end", "error": lang.pick("아직 화면을 받지 못했습니다", "No screen received yet")}));
            } else {
                let bitrate = (s.bitrate_mbps * 1e6) as u32;
                let lang = if sh.en.load(Ordering::Relaxed) { viewer::lang::Lang::En } else { viewer::lang::Lang::Ko };
                let (res, samples) = crate::bench::run(&st.cap, st.out_w, st.out_h, s.fps, bitrate, codecs, lang);
                send_json(json!({"t": "bench_begin", "host": res, "bitrate": s.bitrate_mbps, "scale": s.scale, "fps": s.fps}));
                for smp in samples {
                    // 머리는 영상 패킷과 같은 모양: 종류 9, 플래그(키), 순번 자리에 (코덱 종류 << 16) | 번호, 시각 0
                    let mut b = Vec::with_capacity(14 + smp.data.len());
                    b.push(crate::bench::BENCH_KIND);
                    b.push(smp.key as u8);
                    b.extend_from_slice(&(((smp.kind as u32) << 16) | smp.index).to_le_bytes());
                    b.extend_from_slice(&0f64.to_le_bytes());
                    b.extend_from_slice(&smp.data);
                    let _ = out.send(Out::Bin(b));
                }
                send_json(json!({"t": "bench_end"}));
                sh.want_key.store(true, Ordering::Relaxed);
                repeat_left = repeat_left.max(1);
                (token_t, stat_t) = (Instant::now(), Instant::now());
                (frames, enc_sum, enc_max, pmax, stalls) = (0, 0.0, 0.0, 0.0, 0);
            }
        }

        // 박자 맞추기 (토큰 버킷)
        let interval = 1.0 / fps as f64;
        let rate = fps as f64 * HEADROOM;
        let now = Instant::now();
        tokens = (tokens + now.duration_since(token_t).as_secs_f64() * rate).min(BURST);
        token_t = now;
        let wait = ((1.0 - tokens) / rate).max(interval * 0.6 - now.duration_since(last_cap).as_secs_f64()).max(0.0);
        if wait > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(wait));
        }
        // 새 화면 기다리기 (최대 50ms — 그동안 바뀐 게 없으면 설정·통계를 보러 돌아간다)
        enum Got {
            Fresh,
            Repeat,
            Idle,
            Lost,
        }
        let deadline = Instant::now() + Duration::from_millis(50);
        let got = loop {
            match st.cap.acquire(4) {
                Ok(true) => break Got::Fresh,
                Ok(false) => {}
                Err(e) => {
                    if e.code() != DXGI_ERROR_ACCESS_LOST && last_warn.elapsed() > Duration::from_secs(10) {
                        warn!("캡처 오류 ({e}), 다시 시작");
                        last_warn = Instant::now();
                    }
                    break Got::Lost;
                }
            }
            let now = Instant::now();
            if have_frame
                && (sh.want_key.load(Ordering::Relaxed)
                    || (repeat_left > 0 && now.duration_since(last_cap).as_secs_f64() >= 2.0 * interval))
            {
                repeat_left = repeat_left.saturating_sub(1);
                break Got::Repeat;
            }
            if now >= deadline || sh.pending.lock().unwrap().is_some() || sh.closed.load(Ordering::Relaxed) {
                break Got::Idle;
            }
        };
        match got {
            Got::Lost => {
                // 캡처를 잃음 (잠금 화면·해상도 변경 등) → 모니터 목록부터 다시
                stage = None;
                mons = outputs().unwrap_or(mons);
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            Got::Idle => {
                send_cursor(*sh.rect.lock().unwrap());
                continue;
            }
            Got::Fresh => {
                have_frame = true;
                repeat_left = REPEAT_AFTER_CHANGE;
            }
            Got::Repeat => {}
        }
        let now = Instant::now();
        tokens = (tokens + now.duration_since(token_t).as_secs_f64() * rate).min(BURST) - 1.0;
        token_t = now;
        last_cap = now;
        let cap_ms = now_ms();

        let tex = match st.conv.convert() {
            Ok(t) => t,
            Err(e) => {
                warn!("NV12 변환 오류: {e}");
                stage = None;
                continue;
            }
        };
        unsafe { st.cap.ctx.Flush() };
        let key = sh.want_key.load(Ordering::Relaxed);
        let t_enc = Instant::now();
        let enc = st.enc.as_mut().unwrap();
        // 3% 넘게 바뀔 때만 인코더에 알림. 단 설정 값까지 올라왔으면 차이가 작아도 (11차 시험: 19.8에서 멈춰 있었음)
        // fps를 줄였으면 인코더에는 그만큼 키운 값을 넣는다: 인코더는 정해 둔 fps(s.fps)로 프레임당 몫을 나누므로
        // (NVENC frameRate, Media Foundation 고정 길이 시간표) — 실제로 나가는 양은 화질(ctl.rate) 그대로
        if !fixed_rate
            && ((ctl.rate - applied).abs() > applied * 0.03 || (ctl.rate >= ctl.max && applied < ctl.max) || fps != applied_fps)
        {
            match enc.0.set_bitrate(enc_rate(ctl.rate, s.fps, fps) as u32) {
                Ok(()) => (applied, applied_fps) = (ctl.rate, fps),
                Err(e) => {
                    warn!("이 인코더는 비트레이트를 바꿀 수 없음 ({}): {e} — 느린 회선에서는 프레임만 건너뜀", enc.1);
                    fixed_rate = true;
                }
            }
        }
        let (data, is_key) = match enc.0.encode(&tex, key) {
            Ok(r) => r,
            Err(e) => {
                warn!("인코딩 오류 ({}): {e} — 인코더를 다시 만듦", enc.1);
                st.enc = None;
                continue;
            }
        };
        let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
        frames += 1;
        enc_sum += enc_ms;
        enc_max = enc_max.max(enc_ms);
        if is_key {
            sh.want_key.store(false, Ordering::Relaxed);
        }
        if data.is_empty() {
            continue;
        }
        let seq = sh.produced.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let mut pkt = Vec::with_capacity(14 + data.len());
        pkt.push(kind_of(&s.codec));
        pkt.push(is_key as u8);
        pkt.extend_from_slice(&seq.to_le_bytes());
        pkt.extend_from_slice(&cap_ms.to_le_bytes());
        pkt.extend_from_slice(&data);
        pmax = pmax.max(now_ms() - cap_ms);
        if out.send(Out::Bin(pkt)).is_err() {
            break;
        }
        sent.push_back((seq, Instant::now(), data.len()));
        ctl.on_sent(data.len());
        q_frames += 1;
        if sent.len() > 64 {
            sent.pop_front(); // (확인이 오지 않는 경우 대비)
        }
        send_cursor(*sh.rect.lock().unwrap());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(fit: Option<(u32, u32)>, scale: f64) -> Settings {
        Settings { monitor: 0, fps: 60, bitrate_mbps: 20.0, scale, codec: "h264".into(), fit }
    }

    #[test]
    fn out_size_fits_viewer_screen() {
        // 1080p 노트북: 2560×1440 → 1920×1080
        assert_eq!(settings(Some((1920, 1080)), 1.0).out_size(2560, 1440), (1920, 1080));
        // 16:10 노트북: 가로세로 비율은 호스트 것 그대로, 더 좁은 쪽(가로)에 맞춤
        assert_eq!(settings(Some((1920, 1200)), 1.0).out_size(2560, 1440), (1920, 1080));
        // 세로 화면: 가로에 맞춤
        assert_eq!(settings(Some((1080, 1920)), 1.0).out_size(2560, 1440), (1080, 608));
        // 접속 기기 화면이 더 크거나 같으면 원래 크기 (키우지 않음)
        assert_eq!(settings(Some((3840, 2160)), 1.0).out_size(2560, 1440), (2560, 1440));
        assert_eq!(settings(Some((2560, 1440)), 1.0).out_size(2560, 1440), (2560, 1440));
        // 화면 크기를 안 보내는 뷰어(웹·예전 버전)는 예전처럼
        assert_eq!(settings(None, 1.0).out_size(2560, 1440), (2560, 1440));
        assert_eq!(settings(None, 0.5).out_size(2560, 1440), (1280, 720));
        // 뷰어가 고른 비율이 더 작으면 그것
        assert_eq!(settings(Some((1920, 1080)), 0.5).out_size(2560, 1440), (1280, 720));
        // 너무 작은 화면도 1/4 아래로는 줄이지 않음
        assert_eq!(settings(Some((320, 240)), 1.0).out_size(2560, 1440), (640, 360));
    }

    #[test]
    fn fit_from_json() {
        let s = Settings::from_json(&json!({"fit": [1920, 1080]}), None);
        assert_eq!(s.fit, Some((1920, 1080)));
        // 다음 start에 없으면 그대로, 이상한 값이면 끔
        assert_eq!(Settings::from_json(&json!({"fps": 30}), Some(&s)).fit, Some((1920, 1080)));
        assert_eq!(Settings::from_json(&json!({"fit": [0, 1080]}), Some(&s)).fit, None);
        assert_eq!(Settings::from_json(&json!({"fit": "x"}), Some(&s)).fit, Some((1920, 1080)));
    }
}
