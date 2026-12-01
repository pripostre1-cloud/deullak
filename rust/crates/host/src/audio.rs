//! 소리 (host/audio.py 이식): 기본 출력 장치의 소리를 WASAPI 루프백으로 받아 10ms 블록으로 보낸다.
//!
//! - 48kHz 스테레오. 장치 형식이 다르면(44.1kHz, 5.1채널, 16비트 등) 여기서 맞춘다 (앞 두 채널, 선형 보간).
//! - Opus(웹 뷰어, 128kbps 지연 최소) 또는 무압축 PCM s16(들락 원격 화면 창)
//! - 무음: 소리가 멈추면 3블록까지만 보내고 쉰다. 쉰 뒤 첫 패킷에는 '다시 시작' 표시(flags 2) →
//!   뷰어가 네트워크 끊김과 구분한다. (루프백은 아무것도 재생되지 않으면 데이터 자체가 오지 않는다)
//! - 기본 출력 장치를 바꾸면 따라간다.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::*;

use crate::stream::Out;
use crate::util::now_ms;

pub const KIND_OPUS: u8 = 3;
pub const KIND_PCM: u8 = 4;
const FLAG_RESUMED: u8 = 0x02;
const RATE: u32 = 48000;
const BLOCK: usize = 480; // 10ms
const SILENT_TAIL: u32 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Opus,
    Pcm,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "opus" => Some(Mode::Opus),
            "pcm" => Some(Mode::Pcm),
            _ => None,
        }
    }
}

pub struct AudioStreamer {
    pub mode: Mode,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioStreamer {
    pub fn start(mode: Mode, out: UnboundedSender<Out>) -> AudioStreamer {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let seq = AtomicU32::new(0);
                let mut last_warn = Instant::now() - Duration::from_secs(120);
                while !s.load(Ordering::Relaxed) {
                    if let Err(e) = capture(mode, &out, &s, &seq) {
                        if last_warn.elapsed() > Duration::from_secs(60) {
                            crate::warn!("소리 캡처 오류 ({e}), 2초마다 다시 시도");
                            last_warn = Instant::now();
                        }
                        for _ in 0..20 {
                            if s.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .expect("audio thread");
        AudioStreamer { mode, stop, thread: Some(thread) }
    }
}

impl Drop for AudioStreamer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 이 PC에 소리 출력 장치가 있는지 (auth_ok의 audio)
pub fn available() -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .and_then(|e| e.GetDefaultAudioEndpoint(eRender, eConsole))
            .is_ok()
    }
}

fn default_id(en: &IMMDeviceEnumerator) -> String {
    unsafe {
        en.GetDefaultAudioEndpoint(eRender, eConsole)
            .and_then(|d| d.GetId())
            .map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            })
            .unwrap_or_default()
    }
}

/// 장치 샘플 형식
#[derive(Clone, Copy)]
enum Sample {
    F32,
    I16,
    I24,
    I32,
}

fn capture(mode: Mode, out: &UnboundedSender<Out>, stop: &AtomicBool, seq: &AtomicU32) -> Result<(), String> {
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("장치 목록: {e}"))?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(|e| format!("출력 장치 없음: {e}"))?;
        let dev_id = default_id(&en);
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| format!("Activate: {e}"))?;
        let mix = client.GetMixFormat().map_err(|e| format!("GetMixFormat: {e}"))?;
        let wf = *mix;
        let (ch, rate, bits) = (wf.nChannels as usize, wf.nSamplesPerSec, wf.wBitsPerSample);
        let float = if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 {
            let ext = mix as *const WAVEFORMATEXTENSIBLE;
            std::ptr::read_unaligned(std::ptr::addr_of!((*ext).SubFormat)) == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT as u16
        };
        let sample = match (float, bits) {
            (true, 32) => Sample::F32,
            (false, 16) => Sample::I16,
            (false, 24) => Sample::I24,
            (false, 32) => Sample::I32,
            _ => {
                CoTaskMemFree(Some(mix as *const _));
                return Err(format!("모르는 소리 형식 ({bits}비트, float={float})"));
            }
        };
        let r = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000, 0, mix, None);
        CoTaskMemFree(Some(mix as *const _));
        r.map_err(|e| format!("Initialize: {e}"))?;
        let cap: IAudioCaptureClient = client.GetService().map_err(|e| format!("GetService: {e}"))?;
        client.Start().map_err(|e| format!("Start: {e}"))?;
        let name = dev
            .OpenPropertyStore(STGM_READ)
            .and_then(|ps| ps.GetValue(&windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName))
            .map(|v| v.to_string())
            .unwrap_or_default();
        crate::info!(
            "소리 캡처 시작: {name} ({}, {rate}Hz {ch}채널 {bits}비트)",
            if mode == Mode::Opus { "opus" } else { "pcm" }
        );

        let mut enc = if mode == Mode::Opus {
            let mut e = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::LowDelay)
                .map_err(|e| format!("Opus: {e}"))?;
            let _ = e.set_bitrate(opus::Bitrate::Bits(128_000));
            Some(e)
        } else {
            None
        };
        let mut opus_buf = vec![0u8; 4000];
        // 48kHz 스테레오로 맞춘 샘플이 쌓이는 곳 (L, R, L, R, …)
        let mut pending: Vec<f32> = Vec::with_capacity(BLOCK * 8);
        // 리샘플: 장치 샘플 위치 (분수), 직전 샘플
        let step = rate as f64 / RATE as f64;
        let mut pos = 0.0f64;
        let mut prev = [0f32; 2];
        let mut silent = SILENT_TAIL;
        let mut last_sent = Instant::now() - Duration::from_secs(1);
        let mut next_check = Instant::now() + Duration::from_secs(2);
        let r = (|| -> Result<(), String> {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(4));
                if Instant::now() > next_check {
                    next_check = Instant::now() + Duration::from_secs(2);
                    if default_id(&en) != dev_id {
                        crate::info!("기본 출력 장치가 바뀜 → 다시 연결");
                        return Ok(());
                    }
                }
                loop {
                    let n = cap.GetNextPacketSize().map_err(|e| format!("GetNextPacketSize: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).map_err(|e| format!("GetBuffer: {e}"))?;
                    let silent_buf = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    let read = |f: usize, c: usize| -> f32 {
                        if silent_buf {
                            return 0.0;
                        }
                        let c = c.min(ch - 1);
                        let i = f * ch + c;
                        match sample {
                            Sample::F32 => *(data as *const f32).add(i),
                            Sample::I16 => *(data as *const i16).add(i) as f32 / 32768.0,
                            Sample::I32 => *(data as *const i32).add(i) as f32 / 2147483648.0,
                            Sample::I24 => {
                                let p = data.add(i * 3);
                                let v = (*p as i32) | ((*p.add(1) as i32) << 8) | ((*p.add(2) as i8 as i32) << 16);
                                v as f32 / 8388608.0
                            }
                        }
                    };
                    for f in 0..frames as usize {
                        let cur = [read(f, 0), read(f, 1)];
                        if rate == RATE {
                            pending.extend_from_slice(&cur);
                        } else {
                            // 직전 샘플(prev)과 지금 샘플(cur) 사이에서 48kHz 지점들을 뽑는다
                            while pos <= 1.0 {
                                let t = pos as f32;
                                pending.push(prev[0] + (cur[0] - prev[0]) * t);
                                pending.push(prev[1] + (cur[1] - prev[1]) * t);
                                pos += step;
                            }
                            pos -= 1.0;
                        }
                        prev = cur;
                    }
                    cap.ReleaseBuffer(frames).map_err(|e| format!("ReleaseBuffer: {e}"))?;
                }
                // 10ms 블록마다 보내기
                while pending.len() >= BLOCK * 2 {
                    let block: Vec<f32> = pending.drain(..BLOCK * 2).collect();
                    let cap_ms = now_ms();
                    let nonzero = block.iter().any(|v| *v != 0.0);
                    let mut fl = 0u8;
                    if !nonzero {
                        silent += 1;
                        if silent > SILENT_TAIL {
                            continue;
                        }
                    } else {
                        // 무음이라 안 보냈거나(블록 수) 루프백이 데이터를 안 줘서 비었던 뒤의 첫 패킷
                        if silent > SILENT_TAIL || last_sent.elapsed() > Duration::from_millis(60) {
                            fl = FLAG_RESUMED;
                        }
                        silent = 0;
                    }
                    let (kind, payload) = match enc.as_mut() {
                        Some(e) => {
                            let n = e.encode_float(&block, &mut opus_buf).map_err(|e| format!("Opus 인코딩: {e}"))?;
                            (KIND_OPUS, opus_buf[..n].to_vec())
                        }
                        None => {
                            let mut v = Vec::with_capacity(BLOCK * 4);
                            for s in &block {
                                v.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
                            }
                            (KIND_PCM, v)
                        }
                    };
                    let sq = seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                    let mut pkt = Vec::with_capacity(14 + payload.len());
                    pkt.push(kind);
                    pkt.push(fl);
                    pkt.extend_from_slice(&sq.to_le_bytes());
                    pkt.extend_from_slice(&cap_ms.to_le_bytes());
                    pkt.extend_from_slice(&payload);
                    if out.send(Out::Bin(pkt)).is_err() {
                        stop.store(true, Ordering::Relaxed);
                        return Ok(());
                    }
                    last_sent = Instant::now();
                }
            }
            Ok(())
        })();
        let _ = client.Stop();
        r
    }
}
