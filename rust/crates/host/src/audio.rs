//! 소리 (host/audio.py 이식): 기본 출력 장치의 소리를 WASAPI 루프백으로 받아 10ms 블록으로 보낸다.
//!
//! - 48kHz 스테레오. 장치 형식이 다르면(44.1kHz, 5.1채널, 16비트 등) 여기서 맞춘다 (앞 두 채널, 선형 보간).
//! - Opus(웹 뷰어, 128kbps 지연 최소) 또는 무압축 PCM s16(들락 원격 화면 창)
//! - 무음: 소리가 멈추면 3블록까지만 보내고 쉰다. 쉰 뒤 첫 패킷에는 '다시 시작' 표시(flags 2) →
//!   뷰어가 네트워크 끊김과 구분한다. (루프백은 아무것도 재생되지 않으면 데이터 자체가 오지 않는다)
//! - 기본 출력 장치를 바꾸면 따라간다.
//! - 접속 직후에는 첫 영상이 접속 기기에 닿을 때까지(ack) 보내지 않는다. 첫 화면(키 프레임)은 커서, 같은 연결로 가는 소리가
//!   그 뒤에서 기다리다가 접속 기기에서 1초쯤 비었다가 몰려 왔다 (14차 시험). 그동안 잡힌 소리는 버린다.
//!   영상이 오지 않으면(잠금 화면 등) GATE_MAX 뒤부터 그냥 보낸다.
//! - 소리 전용 연결(/ach): 접속 기기가 연결을 하나 더 열어 오면 소리는 그리로 보낸다 (Route). 영상과 같은 연결이면
//!   보낼 영상이 쌓일 때 소리도 그 뒤에서 기다려서, 접속 기기가 소리 여유를 120ms까지 늘려야 했다 (14차 시험).
//!   직접 연결(QUIC)에서는 따로 된 스트림이라 번갈아 보내지고, TCP에서는 따로 된 보내기 대기열을 쓴다.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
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
const GATE_MAX: Duration = Duration::from_secs(3);

/// 소리를 보낼 길 (접속 하나에 하나): 소리 전용 연결이 붙어 있으면 그리로, 아니면 영상과 같은 연결로
pub struct Route {
    main: UnboundedSender<Out>,
    /// 접속 기기가 소리 전용 연결을 열겠다고 했는지 (auth의 "ach") — 열 때까지 소리 보내기를 기다린다
    pub expect: bool,
    /// 소리 전용 연결의 열쇠 (auth_ok로 접속 기기에만 알려 줌, expect일 때만)
    pub key: String,
    /// 붙어 있는 소리 전용 연결 (번호, 보낼 곳)
    side: Mutex<Option<(u64, UnboundedSender<Vec<u8>>)>>,
    /// 소리 패킷 순번: 접속 하나 동안 이어진다 (두 길로 온 패킷을 접속 기기가 순번으로 거른다)
    seq: AtomicU32,
    /// 웹 뷰어의 UDP 길 — 붙어 있으면 소리는 데이터그램으로 (가장 먼저)
    wt: Arc<crate::wt::Slot>,
}

impl Route {
    pub fn new(main: UnboundedSender<Out>, expect: bool, wt: Arc<crate::wt::Slot>) -> Route {
        let key = if expect { crate::config::token(24) } else { String::new() };
        Route { main, expect, key, side: Mutex::new(None), seq: AtomicU32::new(0), wt }
    }

    /// 열쇠가 맞는지 (걸리는 시간이 내용에 따라 달라지지 않게 비교)
    pub fn key_ok(&self, key: &str) -> bool {
        let (a, b) = (self.key.as_bytes(), key.as_bytes());
        !a.is_empty() && a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
    }

    /// 소리 전용 연결이 붙음 (먼저 붙어 있던 것은 보낼 곳을 잃고 닫힌다)
    pub fn attach(&self, id: u64, tx: UnboundedSender<Vec<u8>>) {
        *self.side.lock().unwrap() = Some((id, tx));
    }

    /// 소리 전용 연결이 끊김 → 다시 영상과 같은 연결로
    pub fn detach(&self, id: u64) {
        let mut s = self.side.lock().unwrap();
        if s.as_ref().is_some_and(|(i, _)| *i == id) {
            *s = None;
        }
    }

    /// 접속이 끝남: 소리 전용 연결도 닫히게 한다
    pub fn close(&self) {
        self.side.lock().unwrap().take();
    }

    fn side_on(&self) -> bool {
        self.side.lock().unwrap().is_some()
    }

    /// 패킷 하나 보내기. false = 접속이 끝남
    fn send(&self, pkt: Vec<u8>) -> bool {
        if self.wt.send_datagram(&pkt) {
            return true;
        }
        let pkt = {
            let mut s = self.side.lock().unwrap();
            match s.as_ref() {
                Some((_, tx)) => match tx.send(pkt) {
                    Ok(()) => return true,
                    Err(e) => {
                        *s = None;
                        crate::info!("소리 전용 연결이 끊김 → 영상과 같은 연결로 보냄");
                        e.0
                    }
                },
                None => pkt,
            }
        };
        self.main.send(Out::Bin(pkt)).is_ok()
    }
}

/// 첫 영상이 닿았는지(그리고 소리 전용 연결이 붙었는지) 보고 소리 보내기를 시작한다
struct Gate {
    ready: Box<dyn Fn() -> bool + Send>,
    open: bool,
    since: Instant,
}

impl Gate {
    fn check(&mut self, route: &Route) -> bool {
        if !self.open {
            let video = (self.ready)();
            let side = route.side_on();
            if (video && (side || !route.expect)) || self.since.elapsed() > GATE_MAX {
                self.open = true;
                crate::info!(
                    "소리 보내기 시작: {}, {} ({:.1}초 기다림)",
                    if video { "첫 영상이 접속 기기에 닿음" } else { "영상이 아직 없음" },
                    match (route.expect, side) {
                        (_, true) => "소리 전용 연결로",
                        (true, false) => "소리 전용 연결이 아직 없어서 영상과 같은 연결로",
                        (false, false) => "영상과 같은 연결로 (접속 기기가 소리 전용 연결을 모름)",
                    },
                    self.since.elapsed().as_secs_f64()
                );
            }
        }
        self.open
    }
}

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
    /// video_ready: 첫 영상이 접속 기기에 닿았는지 (그때부터 보낸다)
    pub fn start(mode: Mode, route: Arc<Route>, video_ready: Box<dyn Fn() -> bool + Send>) -> AudioStreamer {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let mut gate = Gate { ready: video_ready, open: false, since: Instant::now() };
                let mut last_warn = Instant::now() - Duration::from_secs(120);
                while !s.load(Ordering::Relaxed) {
                    if let Err(e) = capture(mode, &route, &s, &mut gate) {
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

fn capture(mode: Mode, route: &Route, stop: &AtomicBool, gate: &mut Gate) -> Result<(), String> {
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
        let mut sent_any = false;
        let r = (|| -> Result<(), String> {
            while !stop.load(Ordering::Relaxed) {
                let t_sleep = Instant::now();
                std::thread::sleep(Duration::from_millis(4));
                let slept = t_sleep.elapsed();
                if slept > Duration::from_millis(100) {
                    crate::warn!("소리 스레드가 {}ms 밀림 (4ms 쉬려고 했음)", slept.as_millis());
                }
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
                    if !gate.check(route) {
                        continue; // 첫 영상이 아직 접속 기기에 닿지 않음 → 버림
                    }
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
                            let gap = last_sent.elapsed();
                            if sent_any && gap > Duration::from_millis(100) {
                                crate::info!(
                                    "소리: {}ms 쉬었다가 다시 보냄 ({})",
                                    gap.as_millis(),
                                    if silent > SILENT_TAIL { "원본이 조용했음" } else { "루프백 데이터가 안 왔음" }
                                );
                            }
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
                    let sq = route.seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                    let mut pkt = Vec::with_capacity(14 + payload.len());
                    pkt.push(kind);
                    pkt.push(fl);
                    pkt.extend_from_slice(&sq.to_le_bytes());
                    pkt.extend_from_slice(&cap_ms.to_le_bytes());
                    pkt.extend_from_slice(&payload);
                    if !route.send(pkt) {
                        stop.store(true, Ordering::Relaxed);
                        return Ok(());
                    }
                    last_sent = Instant::now();
                    sent_any = true;
                }
            }
            Ok(())
        })();
        let _ = client.Stop();
        r
    }
}
