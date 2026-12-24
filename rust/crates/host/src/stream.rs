//! 영상 스레드: 화면 캡처 → NV12 → 인코딩 → 세션으로 패킷 보내기 (파이썬 host/pipeline.py + _produce 이식).
//!
//! - 박자: '토큰 버킷'으로 평균은 설정 fps를 넘지 않게, 순간적인 짧은 간격은 허용 (고주사율 모니터에서
//!   60fps 콘텐츠가 들쭉날쭉 올라와도 놓치지 않게 — BURST장까지). 캡처할 수 있게 되면 새 화면이 올라오자마자 찍는다.
//!   (예전에는 평균을 설정 × 1.1까지 허용해서 90 요청에 99fps를 보냈다 — 접속 기기 화면 주사율을 넘는 프레임은 낭비)
//! - 화면이 멈추면 보내지 않는다. 멈춘 직후에는 마지막 화면을 두 번 더 보낸다 (디코더 버퍼 비우기).
//! - 뷰어가 받았다고 알려 오지 않은 프레임이 10개면(네트워크가 느림) 새로 만들지 않고 기다린다.
//! - 인코더가 한 장도 못 내면 더 낮은 설정·다음 인코더로 내려가고(Ladder), 그래도 안 되면 뷰어에 이유를 알린다.
//!   드라이버 호출 안에서 멈춰 이 스레드가 돌아오지 않으면 바깥 스레드(spawn)가 알아채고 새 스레드로 이어 간다.
//!   멈춘 호출은 되돌릴 수 없으므로 멈췄던 인코더는 점점 오래 쉬게 하고(Rests), 두고 간 스레드 수에 상한을 둔다.
//! - 패킷 머리(14바이트): 종류 u8, 플래그 u8(1=키 프레임), 순번 u32, 캡처 시각 f64 ms (모두 리틀 엔디언)

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST;

use crate::capture::{Capture, DupSlot, OutputInfo, device_of, frame_texture, outputs};
use crate::convert::Converter;
use crate::cursor::{self, Shapes};
use crate::desktop::DesktopFollower;
use std::collections::HashSet;
use crate::encode::{Codec, Encoder, Tail, device_luid};
use crate::nvenc::NvEncoder;
use crate::util::now_ms;
use viewer::lang::Lang;

// 확인 안 된 프레임 수·대기열 제한과 화질 자동 조절 (ratectl.rs)
use crate::ratectl::{FpsCap, MAX_INFLIGHT, RateCtl};
const REPEAT_AFTER_CHANGE: u32 = 2;
const BURST: f64 = 3.0;
const HEADROOM: f64 = 1.0;

/// 인코더가 멈추면 낮춰 볼 fps
const SAFE_FPS: u32 = 60;
/// 잘 나오던 인코더가 멈췄을 때, 앞서 멈춘 지 이만큼 안 됐으면 같은 것을 다시 만들지 않고 다음으로
const BREAK_AGAIN: Duration = Duration::from_secs(10);
/// 모든 방법이 안 되면 이만큼 쉬었다가 처음부터 다시. 잇달아 안 되면 두 배씩 RETRY_MAX까지, 이만큼 지난 실패는 잊는다
const RETRY_ALL: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);
const RETRY_FORGET: Duration = Duration::from_secs(150);
/// 멈췄던 그래픽카드 인코더(카드·경로·코덱·fps마다)를 쉬게 하는 시간. 또 멈추면 두 배씩 REST_MAX까지,
/// 쉬는 시간이 끝나고 REST_FORGET이 지난 뒤에 멈춘 것은 처음 멈춘 것으로 본다. 다시 접속해도 이어진다
const REST_FIRST: Duration = Duration::from_secs(30);
const REST_MAX: Duration = Duration::from_secs(600);
const REST_FORGET: Duration = Duration::from_secs(600);
/// 이보다 오래 걸려서 난 인코딩 오류는 '응답 없음'으로 본다 (바로 돌아온 오류는 스레드를 묶어 두지 않으므로 쉬게 하지 않는다)
const HUNG: Duration = Duration::from_millis(400);
/// 영상 스레드 감시: 이 간격으로 보고, STUCK번 잇달아 움직임이 없으면 멈춘 것 (코덱 비교처럼 원래 오래 걸리는 일은 STUCK_SLOW번)
const WATCH: Duration = Duration::from_millis(50);
const STUCK: u32 = 100;
const STUCK_SLOW: u32 = 600;
/// 접속이 끝났는데 영상 스레드가 안 끝나면 이만큼만 기다리고 두고 간다
const END_POLLS: u32 = 60;
/// 멈춘 스레드는 되돌릴 수 없어서(그래픽 자원을 쥔 채 남는다) 한 접속에서 이만큼까지만 새로 만든다
const MAX_STUCK: u32 = 3;
/// 이 프로그램 전체에서 두고 간 스레드가 이만큼이면 그래픽카드 인코더를 더 부르지 않는다 (인코더 스레드도 셈)
const MAX_LEFT_HW: usize = 4;
/// 두고 간 영상 스레드가 이만큼이면 영상 스레드를 더 만들지 않는다
const MAX_LEFT: usize = 6;
/// 두고 간 영상 스레드 수 (돌아와서 끝나면 준다)
static LEFT: AtomicUsize = AtomicUsize::new(0);
/// 화면 캡처가 이만큼 계속 안 되면 뷰어에 이유를 알린다 (잠금 화면으로 바뀌는 순간 등은 금방 풀린다).
/// 그 뒤로는 이유가 바뀌었을 때만, 적어도 이 간격으로
const CAP_TELL: Duration = Duration::from_secs(3);
const CAP_TELL_AGAIN: Duration = Duration::from_secs(10);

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

/// 세션(네트워크 쪽)과 영상 스레드가 같이 보는 값 가운데 접속 하나에 하나뿐인 것
#[derive(Default)]
pub struct Shared {
    pub produced: AtomicU32,
    pub acked: AtomicU32,
    pub closed: AtomicBool,
    /// 코덱 비교 요청 (웹 뷰어의 bench)
    pub bench: AtomicBool,
    /// 뷰어의 화면 언어가 영어 (뷰어에게 보내는 문장)
    pub en: AtomicBool,
    pub pending: Mutex<Option<Settings>>,
    /// 뷰어가 프레임을 받은 시각 (순번, 뷰어 쪽 ms) — ack의 "r". 영상 스레드가 가져가서 한 방향 지연을 잰다
    pub ack_times: Mutex<std::collections::VecDeque<(u32, f64)>>,
    /// 보내는 모니터
    pub mon: Mon,
}

/// 모니터 하나를 보내는 데 필요한 값 (세션과 그 모니터의 영상 스레드, 감시 스레드가 같이 본다)
#[derive(Default)]
pub struct Mon {
    /// 다음 프레임은 키 프레임으로
    pub want_key: AtomicBool,
    /// 지금 보내는 모니터의 사각형 (left, top, w, h) — 입력 좌표 계산용
    pub rect: Mutex<(i32, i32, i32, i32)>,
    /// 지금 보내는 모니터 (번호, 장치 이름 \\.\DISPLAY1)
    pub monitor: Mutex<(i32, String)>,
    /// 영상 스레드가 돌고 있다는 표시 (한 바퀴마다 1씩), 지금 원래 오래 걸리는 일을 하는 중인지
    beat: AtomicU32,
    slow: AtomicBool,
    /// 지금 하는 일 (AT_…) — 멈추면 어디서 멈췄는지
    step: AtomicU8,
    /// 지금 영상 스레드의 번호 — 멈춰서 버린 스레드가 나중에 깨어나도 영상을 보내지 않게.
    /// 계획(Plan)을 잠근 채로 바꾼다 → 잠그고 확인한 스레드는 잠금을 놓을 때까지 버려지지 않는다
    turn: AtomicU32,
    /// 지금 쓰는 화면 캡처 (스레드가 멈추면 밖에서 놓아 주려고). 여기서 붙들면 다음 캡처가 안 되므로 약한 참조로
    dup: Mutex<Option<Weak<dyn Hold>>>,
}

/// 쥐고 있는 화면 캡처 권한
pub(crate) trait Hold: Send + Sync {
    /// 놓는다 (캡처하던 스레드가 화면을 기다리는 호출 안에 있으면 그것이 돌아올 때까지 멈춘다)
    fn release(&self);
}

impl Hold for DupSlot {
    fn release(&self) {
        let dup = self.lock().map(|mut g| g.take());
        drop(dup);
    }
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

/// 영상 스레드가 지금 하는 일
const AT_OTHER: u8 = 0;
const AT_CAPTURE: u8 = 1;
const AT_CONVERT: u8 = 2;
const AT_OPEN: u8 = 3;
const AT_ENCODE: u8 = 4;
const AT_BENCH: u8 = 5;

fn step_name(step: u8) -> &'static str {
    match step {
        AT_CAPTURE => "화면 캡처",
        AT_CONVERT => "색 변환",
        AT_OPEN => "인코더 열기",
        AT_ENCODE => "인코딩",
        AT_BENCH => "코덱 비교",
        _ => "그 밖의 일",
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

/// 어느 인코더까지 써 볼지
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Use {
    All,
    /// NVENC 직접 경로가 고장 → 나머지
    NoNvenc,
    /// CPU 인코더만
    Cpu,
}

/// 연 인코더
pub(crate) struct Opened<E = VideoEncoder> {
    pub enc: E,
    pub name: String,
    /// 인코더가 받아 준 fps (요청보다 낮을 수 있음)
    pub fps: u32,
}

/// 인코더를 열지 못한 이유
pub(crate) struct NotOpened {
    why: String,
    /// 멈췄던 인코더라 쉬는 중이어서 (고장이 아니라서 같은 코덱의 다음 단계는 해 볼 만하다)
    resting: bool,
}

impl From<NotOpened> for String {
    fn from(e: NotOpened) -> String {
        e.why
    }
}

/// 멈추는지 따로 보는 그래픽카드 인코더 하나 (fps는 요청한 값 — 같은 인코더도 fps에 따라 멈추기도 한다)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Hw {
    card: u64,
    nvenc: bool,
    codec: Codec,
    fps: u32,
}

/// 멈췄던 그래픽카드 인코더들: (인코더, 언제까지 쉬는지, 쉬는 시간). 이 프로그램 전체의 것이라 다시 접속해도 이어진다
#[derive(Default)]
struct Rests(Vec<(Hw, Instant, Duration)>);

static RESTS: Mutex<Rests> = Mutex::new(Rests(Vec::new()));

impl Rests {
    /// 멈춤 → 쉬게 할 시간
    fn hung(&mut self, hw: Hw, now: Instant) -> Duration {
        let old = self.0.iter().position(|r| r.0 == hw).map(|i| self.0.swap_remove(i));
        let wait = match old {
            Some((_, until, _)) if now > until + REST_FORGET => REST_FIRST,
            // 쉬는 동안 또 온 것은 같은 일 (한 번 멈춘 것을 두 곳에서 알릴 수 있다)
            Some((_, until, wait)) if now < until => wait,
            Some((_, _, wait)) => (wait * 2).min(REST_MAX),
            None => REST_FIRST,
        };
        self.0.push((hw, now + wait, wait));
        wait
    }

    /// 쉬는 중이면 남은 시간
    fn left(&self, hw: Hw, now: Instant) -> Option<Duration> {
        self.0.iter().find(|r| r.0 == hw && now < r.1).map(|r| r.1 - now)
    }
}

/// 멈춘 인코더를 쉬게 한다
fn rest_hw(hw: Hw) {
    let wait = RESTS.lock().unwrap().hung(hw, Instant::now());
    let path = if hw.nvenc { "NVENC" } else { "Media Foundation" };
    warn!("응답이 없던 인코더를 {}초 동안 쓰지 않음: {path} {:?} {}fps", wait.as_secs(), hw.codec, hw.fps);
}

/// 지금 이 인코더를 부르면 안 되는 이유
fn not_now(hw: Hw) -> Option<String> {
    let n = LEFT.load(Ordering::SeqCst) + crate::encode::left();
    if n >= MAX_LEFT_HW {
        return Some(format!("드라이버 안에서 멈춘 스레드가 {n}개라 쓰지 않음"));
    }
    RESTS.lock().unwrap().left(hw, Instant::now()).map(|t| format!("응답이 없던 인코더라 {}초 더 쉼", t.as_secs() + 1))
}

/// 시험용 환경 변수. 배포용에도 들어 있으므로 쓰이면 로그에 남긴다 (변수마다 한 번)
fn test_var(name: &'static str) -> Option<String> {
    static TOLD: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    let v = std::env::var(name).ok()?;
    let mut told = TOLD.lock().unwrap();
    if !told.contains(&name) {
        told.push(name);
        warn!("시험용 환경 변수가 켜져 있음: {name}={v} — 평소에는 지우세요");
    }
    Some(v)
}

/// NVENC 직접 또는 Media Foundation
pub(crate) enum VideoEncoder {
    Nv(NvEncoder),
    Mf(Encoder),
    /// 그래픽카드 인코더가 없을 때 (H.264만, CPU)
    Sw(crate::swenc::SwEncoder),
}

impl VideoEncoder {
    /// 이 장치에서 연다 (textures: 인코더에 넣을 NV12 텍스처들 — NVENC는 미리 등록해 둔다)
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_on(device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
                          textures: &[windows::Win32::Graphics::Direct3D11::ID3D11Texture2D], codec: Codec, w: u32, h: u32,
                          fps: u32, bitrate: u32, which: Use) -> Result<Opened, NotOpened> {
        // 시험용 (RH_FORCE_SW=1): 그래픽카드 인코더가 없는 PC처럼, (RH_FORCE_MF=1): NVENC 직접 경로가 없는 PC처럼
        let which = if std::env::var_os("RH_FORCE_SW").is_some() {
            Use::Cpu
        } else if which == Use::All && test_var("RH_FORCE_MF").is_some() {
            Use::NoNvenc
        } else {
            which
        };
        let card = device_luid(device);
        let mut resting = false;
        let mut skip = |nvenc: bool| {
            let why = not_now(Hw { card, nvenc, codec, fps });
            resting |= why.is_some();
            why
        };
        let nv_err = if which != Use::All {
            "쓰지 않음".to_string()
        } else if let Some(why) = skip(true) {
            why
        } else {
            match NvEncoder::new(device, codec, w, h, fps, bitrate, textures) {
                Ok(e) => return Ok(Opened { name: e.name.clone(), enc: VideoEncoder::Nv(e), fps }),
                Err(e) => e,
            }
        };
        let mf_err = if which == Use::Cpu {
            "쓰지 않음".to_string()
        } else if let Some(why) = skip(false) {
            why
        } else {
            match Encoder::new(device, codec, w, h, fps, bitrate) {
                Ok(e) => return Ok(Opened { name: format!("{} (Media Foundation)", e.name), fps: e.fps, enc: VideoEncoder::Mf(e) }),
                Err(e) => e.to_string(),
            }
        };
        // 마지막 대안: Windows의 H.264 소프트웨어 인코더 (CPU). 그래픽카드 인코더가 쉬는 중이면 여기서 바로 CPU로 가지 않고
        // 낮은 fps부터 해 본다 (Ladder가 맨 끝에서 Use::Cpu로 다시 부른다)
        let mut why = format!("NVENC: {nv_err} / Media Foundation: {mf_err}");
        if codec == Codec::H264 && !resting {
            match crate::swenc::SwEncoder::new(device, w, h, fps, bitrate) {
                Ok(e) => return Ok(Opened { enc: VideoEncoder::Sw(e), name: crate::swenc::NAME.to_string(), fps }),
                Err(e) => why += &format!(" / CPU: {e}"),
            }
        }
        Err(NotOpened { why, resting })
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
        if key {
            // 시험용 (RH_TEST_ENC_HANG): dead = 그래픽카드 인코더가 한 장도 못 냄, all = CPU 인코더까지,
            // thread = 그래픽 드라이버 호출이 돌아오지 않음
            match test_var("RH_TEST_ENC_HANG").as_deref() {
                Some("thread") if !matches!(self, VideoEncoder::Sw(_)) => loop {
                    std::thread::sleep(Duration::from_secs(3600));
                },
                Some(v) if v == "all" || (v == "dead" && !matches!(self, VideoEncoder::Sw(_))) => {
                    std::thread::sleep(Duration::from_millis(1000));
                    return Err("시험: 응답 없음".into());
                }
                _ => {}
            }
        }
        match self {
            VideoEncoder::Nv(e) => e.encode(tex, key),
            VideoEncoder::Mf(e) => e.encode(tex, key),
            VideoEncoder::Sw(e) => e.encode(tex, key).map_err(|e| e.to_string()),
        }
    }
}

/// 연 인코더가 어느 경로인지
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Path {
    Nvenc,
    MediaFoundation,
    Cpu,
}

/// 영상 스레드가 부르는 그래픽카드·화면 쪽 일. 시험에서는 가짜로 바꿔 멈춤과 실패를 만들고, 내보내는 메시지를 본다
pub(crate) trait Gpu: Send + Sync + 'static {
    type Cap;
    type Conv;
    type Tex;
    type Enc;
    fn outputs(&self) -> windows::core::Result<Vec<OutputInfo>>;
    fn capture(&self, o: &OutputInfo) -> windows::core::Result<Self::Cap>;
    /// 캡처한 화면의 크기
    fn size(cap: &Self::Cap) -> (u32, u32);
    fn info(cap: &Self::Cap) -> &OutputInfo;
    /// 그래픽카드 번호 (LUID)
    fn card(cap: &Self::Cap) -> u64;
    fn dup(cap: &Self::Cap) -> Weak<dyn Hold>;
    fn acquire(cap: &mut Self::Cap, timeout_ms: u32) -> windows::core::Result<bool>;
    fn converter(cap: &Self::Cap, ow: u32, oh: u32) -> windows::core::Result<Self::Conv>;
    fn convert(cap: &Self::Cap, conv: &mut Self::Conv) -> windows::core::Result<Self::Tex>;
    #[allow(clippy::too_many_arguments)]
    fn open(&self, cap: &Self::Cap, conv: &Self::Conv, codec: Codec, w: u32, h: u32, fps: u32, bitrate: u32,
            which: Use) -> Result<Opened<Self::Enc>, NotOpened>;
    fn path(enc: &Self::Enc) -> Path;
    fn set_bitrate(enc: &mut Self::Enc, bps: u32) -> Result<(), String>;
    fn encode(enc: &mut Self::Enc, tex: &Self::Tex, key: bool) -> Result<(Vec<u8>, bool), String>;
    /// 코덱 비교 (bench.rs)
    #[allow(clippy::too_many_arguments)]
    fn bench(cap: &Self::Cap, ow: u32, oh: u32, fps: u32, bitrate: u32, codecs: &Codecs,
             lang: Lang) -> (serde_json::Value, Vec<crate::bench::Sample>);
    /// 두고 간 영상 스레드 수 (시험마다 따로 셀 수 있게)
    fn left(&self) -> &'static AtomicUsize {
        &LEFT
    }
    /// 커서 (x, y, 보이는지, 핸들)
    fn cursor(&self) -> (i32, i32, bool, isize);
    /// 입력 데스크톱을 따라간다 (옮겼으면 true)
    fn follow(&self, desk: &mut DesktopFollower) -> bool;
}

/// 실제 그래픽카드
pub(crate) struct Real;

impl Gpu for Real {
    type Cap = Capture;
    type Conv = Converter;
    type Tex = windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
    type Enc = VideoEncoder;

    fn outputs(&self) -> windows::core::Result<Vec<OutputInfo>> {
        outputs()
    }
    fn capture(&self, o: &OutputInfo) -> windows::core::Result<Capture> {
        Capture::new(o)
    }
    fn size(cap: &Capture) -> (u32, u32) {
        (cap.width, cap.height)
    }
    fn info(cap: &Capture) -> &OutputInfo {
        &cap.info
    }
    fn card(cap: &Capture) -> u64 {
        device_luid(&cap.device)
    }
    fn dup(cap: &Capture) -> Weak<dyn Hold> {
        let d: Weak<DupSlot> = Arc::downgrade(&cap.dup);
        d
    }
    fn acquire(cap: &mut Capture, timeout_ms: u32) -> windows::core::Result<bool> {
        cap.acquire(timeout_ms)
    }
    fn converter(cap: &Capture, ow: u32, oh: u32) -> windows::core::Result<Converter> {
        Converter::new(&cap.device, &cap.ctx, &cap.frame, cap.width, cap.height, ow, oh, 4)
    }
    fn convert(cap: &Capture, conv: &mut Converter) -> windows::core::Result<Self::Tex> {
        let tex = conv.convert()?;
        unsafe { cap.ctx.Flush() };
        Ok(tex)
    }
    fn open(&self, cap: &Capture, conv: &Converter, codec: Codec, w: u32, h: u32, fps: u32, bitrate: u32,
            which: Use) -> Result<Opened, NotOpened> {
        VideoEncoder::open_on(&cap.device, &conv.textures(), codec, w, h, fps, bitrate, which)
    }
    fn path(enc: &VideoEncoder) -> Path {
        match enc {
            VideoEncoder::Nv(_) => Path::Nvenc,
            VideoEncoder::Mf(_) => Path::MediaFoundation,
            VideoEncoder::Sw(_) => Path::Cpu,
        }
    }
    fn set_bitrate(enc: &mut VideoEncoder, bps: u32) -> Result<(), String> {
        enc.set_bitrate(bps)
    }
    fn encode(enc: &mut VideoEncoder, tex: &Self::Tex, key: bool) -> Result<(Vec<u8>, bool), String> {
        enc.encode(tex, key)
    }
    fn bench(cap: &Capture, ow: u32, oh: u32, fps: u32, bitrate: u32, codecs: &Codecs,
             lang: Lang) -> (serde_json::Value, Vec<crate::bench::Sample>) {
        crate::bench::run(cap, ow, oh, fps, bitrate, codecs, lang)
    }
    fn cursor(&self) -> (i32, i32, bool, isize) {
        cursor::position()
    }
    fn follow(&self, desk: &mut DesktopFollower) -> bool {
        desk.follow(false, Duration::from_millis(250))
    }
}

/// 한 번 해 볼 설정
#[derive(Clone, Debug, PartialEq)]
struct Try {
    codec: String,
    fps: u32,
    cpu: bool,
}

/// 인코더가 고장 났을 때 차례로 내려가는 단계: 요청대로 → 60fps → (H.265·AV1이면) H.264로 같은 순서 → CPU.
/// 열리지 않는 것뿐 아니라, 열렸는데 한 장도 못 내는 것까지 여기서 다룬다
#[derive(Clone, Debug)]
struct Ladder {
    steps: Vec<Try>,
    at: usize,
    /// 지금 인코더가 NVENC 직접 경로인지, 그것이 고장이라 빼는지
    nvenc: bool,
    no_nvenc: bool,
    /// 지금 인코더가 받아 준 fps (요청보다 낮을 수 있음)
    got: u32,
    /// 지금 인코더가 한 장이라도 냈는지
    made: bool,
    broke: Option<Instant>,
    /// 뷰어에 알린 단계 (같은 말을 되풀이하지 않게)
    told: usize,
    /// 모든 방법이 안 된 횟수(잇달아)와 마지막 때, 그것을 뷰어에 알렸는지
    fails: u32,
    failed_at: Option<Instant>,
    told_dead: bool,
}

impl Ladder {
    fn new(codec: &str, fps: u32) -> Ladder {
        let mut steps = Vec::new();
        for c in [codec, "h264"] {
            for f in [fps, fps.min(SAFE_FPS)] {
                let t = Try { codec: c.into(), fps: f, cpu: false };
                if !steps.contains(&t) {
                    steps.push(t);
                }
            }
        }
        steps.push(Try { codec: "h264".into(), fps: fps.min(SAFE_FPS), cpu: true });
        Ladder {
            steps, at: 0, nvenc: false, no_nvenc: false, got: fps, made: false, broke: None, told: 0,
            fails: 0, failed_at: None, told_dead: false,
        }
    }

    /// 지금 해 볼 것 (다 해 봤으면 None)
    fn now(&self) -> Option<&Try> {
        self.steps.get(self.at)
    }

    /// 지금 단계에서 써 볼 인코더
    fn which(&self) -> Use {
        match self.now() {
            Some(t) if t.cpu => Use::Cpu,
            _ if self.no_nvenc => Use::NoNvenc,
            _ => Use::All,
        }
    }

    /// 열림
    fn opened(&mut self, nvenc: bool, fps: u32) {
        (self.nvenc, self.got) = (nvenc, fps);
    }

    /// 열리지 않음 → 다음 코덱으로 (fps를 낮춰 여는 것은 Encoder가 이미 해 봤다). 쉬는 중이라 안 연 것이면 다음 단계로
    fn not_opened(&mut self, resting: bool) {
        if resting {
            self.at += 1;
            return;
        }
        let old = self.now().cloned();
        while self.at < self.steps.len() && self.now().map(|t| (&t.codec, t.cpu)) == old.as_ref().map(|t| (&t.codec, t.cpu)) {
            self.at += 1;
        }
    }

    /// 인코더가 멈춤. 다음 방법으로 넘어갔으면 true, 같은 것을 다시 만들어 볼 것이면 false
    fn broken(&mut self, now: Instant) -> bool {
        let again = self.broke.is_some_and(|t| now - t < BREAK_AGAIN);
        self.broke = Some(now);
        // 잘 나오다가 멈춘 것은 한 번은 다시 만들어 본다 (드라이버가 다시 시작됨 등)
        if std::mem::take(&mut self.made) && !again {
            return false;
        }
        if std::mem::take(&mut self.nvenc) {
            self.no_nvenc = true; // 같은 설정으로 Media Foundation 쪽을
        } else {
            // 요청보다 낮춰서 열렸던 것이면 그 fps로 한 번 더 해 보지 않는다
            let old = self.now().cloned();
            self.at += 1;
            while let (Some(t), Some(old)) = (self.now(), &old) {
                if t.cpu || t.codec != old.codec || t.fps < self.got {
                    break;
                }
                self.at += 1;
            }
        }
        true
    }

    /// 드라이버 호출에서 돌아오지 않음: 같은 것은 다시 부르지 않는다. 두 번째면 그래픽카드 인코더는 그만두고 CPU로
    fn stuck(&mut self, now: Instant, times: u32) {
        self.made = false;
        self.broken(now);
        if times > 1 {
            self.at = self.at.max(self.steps.len() - 1);
        }
    }

    /// 다 안 됨 → (쉴 시간, 뷰어에 알릴지). 잇달아 안 될수록 오래 쉬고, 알리는 것은 처음과 다시 나오다가 또 안 될 때만
    fn all_failed(&mut self, now: Instant) -> (Duration, bool) {
        if self.failed_at.is_some_and(|t| now - t > RETRY_FORGET) {
            self.fails = 0;
        }
        let wait = (RETRY_ALL * 2u32.pow(self.fails.min(8))).min(RETRY_MAX);
        self.fails += 1;
        self.failed_at = Some(now);
        (wait, !std::mem::replace(&mut self.told_dead, true))
    }

    /// 쉬었으니 처음부터
    fn restart(&mut self) {
        (self.at, self.no_nvenc, self.told) = (0, false, 0);
    }

    /// 한 장 나옴. 요청과 다른 방법이면 뷰어에 알릴 말 (단계마다 한 번)
    fn ok(&mut self, lang: Lang) -> Option<String> {
        (self.made, self.told_dead) = (true, false);
        if self.told == self.at {
            return None;
        }
        self.told = self.at;
        let (first, t) = (&self.steps[0], self.now()?);
        Some(if t.cpu {
            lang.pick(
                "원격 PC의 그래픽카드 인코더가 영상을 만들지 못해 CPU로 보냅니다 (느릴 수 있음)",
                "The remote PC's graphics encoder isn't producing video, so the CPU is used instead (may be slow)",
            )
            .to_string()
        } else if t.codec != first.codec {
            let name = if first.codec == "hevc" { "H.265" } else { "AV1" };
            match lang {
                Lang::Ko => format!("원격 PC의 {name} 인코더가 영상을 만들지 못해 H.264로 바꿨습니다"),
                Lang::En => format!("The remote PC's {name} encoder isn't producing video, so switched to H.264"),
            }
        } else {
            match lang {
                Lang::Ko => format!("원격 PC의 인코더가 영상을 만들지 못해 {}fps로 낮췄습니다", t.fps),
                Lang::En => format!("The remote PC's encoder isn't producing video, so lowered to {} fps", t.fps),
            }
        })
    }
}

/// 뷰어의 화면 언어
fn lang_of(sh: &Shared) -> Lang {
    if sh.en.load(Ordering::Relaxed) { Lang::En } else { Lang::Ko }
}

/// 뷰어에 잠깐 띄울 말 (ms: 띄워 둘 시간 — 예전 뷰어는 모르고 짧게 띄운다)
fn notice(msg: &str, ms: u32) -> Out {
    Out::Json(json!({"t": "error", "msg": msg, "ms": ms}).to_string())
}

/// 시작할 때 한 번: 코덱별로 주 모니터 그래픽카드에서 열리는 인코더.
/// 화면은 캡처하지 않는다 — 잠금 화면이나 화면 보호기가 떠 있을 때 시작해도 목록이 비지 않게
pub fn probe() -> Codecs {
    let mut out = Codecs::default();
    let Ok(list) = outputs() else { return out };
    let Some(info) = list.iter().find(|o| o.primary).or(list.first()) else { return out };
    let Ok((device, ctx)) = device_of(info) else { return out };
    let Ok(frame) = frame_texture(&device, 640, 360) else { return out };
    let Ok(conv) = Converter::new(&device, &ctx, &frame, 640, 360, 640, 360, 1) else { return out };
    for (name, codec) in [("h264", Codec::H264), ("hevc", Codec::Hevc), ("av1", Codec::Av1)] {
        if let Ok(o) = VideoEncoder::open_on(&device, &conv.textures(), codec, 640, 360, 30, 2_000_000, Use::All) {
            let v = match name {
                "hevc" => &mut out.hevc,
                "av1" => &mut out.av1,
                _ => &mut out.h264,
            };
            v.push(o.name);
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

/// 영상 패킷: 머리 14바이트(종류, 1=키 프레임, 순번, 캡처 시각) + 내용
fn packet(kind: u8, key: bool, seq: u32, cap_ms: f64, data: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(14 + data.len());
    pkt.push(kind);
    pkt.push(key as u8);
    pkt.extend_from_slice(&seq.to_le_bytes());
    pkt.extend_from_slice(&cap_ms.to_le_bytes());
    pkt.extend_from_slice(data);
    pkt
}

struct Stage<G: Gpu> {
    cap: G::Cap,
    conv: G::Conv,
    /// 인코더와 그 코덱 (요청한 것과 다를 수 있음)
    enc: Option<(Opened<G::Enc>, String)>,
    out_w: u32,
    out_h: u32,
}

/// 영상 스레드들이 이어받는 것 (바깥 감시 스레드도 본다)
struct Plan {
    s: Settings,
    lad: Ladder,
    /// 여는 중이거나 쓰고 있는 그래픽카드 인코더 (멈추면 이것을 쉬게 한다)
    hw: Option<Hw>,
}

impl Plan {
    fn new(mut s: Settings, codecs: &Codecs) -> Plan {
        if codecs.get(&s.codec).is_empty() {
            s.codec = "h264".into();
        }
        Plan { lad: Ladder::new(&s.codec, s.fps), s, hw: None }
    }

    /// 새 설정. 코덱·fps가 그대로면 어느 인코더가 고장인지는 잊지 않는다. 처음부터 다시 해 볼 것이면 true
    fn set(&mut self, s: Settings, codecs: &Codecs) -> bool {
        let new = Plan::new(s, codecs);
        let fresh = (&new.s.codec, new.s.fps) != (&self.s.codec, self.s.fps);
        if fresh {
            self.lad = new.lad;
        }
        self.s = new.s;
        fresh
    }

    /// 쓰던 인코더가 응답하지 않았음 → 쉬게 한다. 인코더가 요청보다 낮은 fps로 열렸으면 그 fps로 요청한 것도
    fn rest(&self, nvenc: bool) {
        let Some(hw) = self.hw else { return };
        for fps in if self.lad.got == hw.fps { vec![hw.fps] } else { vec![hw.fps, self.lad.got] } {
            rest_hw(Hw { nvenc, fps, ..hw });
        }
    }

    /// 영상 스레드가 드라이버 안에서 멈춤 (step: 하던 일, times: 이 접속에서 몇 번째) → 다음 방법으로
    fn stuck(&mut self, step: u8, now: Instant, times: u32) {
        match step {
            AT_ENCODE => self.rest(self.lad.nvenc),
            // 어느 쪽을 열다가 멈췄는지 모른다
            AT_OPEN => {
                if self.lad.which() == Use::All {
                    self.rest(true);
                }
                if self.lad.which() != Use::Cpu {
                    self.rest(false);
                }
                self.lad.nvenc = false;
            }
            // 화면 캡처에서 멈춘 것은 인코더 탓이 아니다 — 처음이면 인코더는 그대로
            AT_CAPTURE if times < 2 => return,
            _ => {}
        }
        self.lad.stuck(now, times);
    }
}

/// 영상 스레드 하나의 자격 (n: 그 스레드의 번호). 버려진 뒤에 드라이버에서 돌아온 스레드는 계획과 공용 값을 바꾸거나
/// 뷰어에 보낼 수 없다
struct Turn<'a> {
    plan: &'a Mutex<Plan>,
    sh: &'a Shared,
    mon: &'a Mon,
    out: &'a UnboundedSender<Out>,
    n: u32,
}

impl Turn<'_> {
    fn alive(&self) -> bool {
        !self.sh.closed.load(Ordering::Relaxed) && self.mon.turn.load(Ordering::SeqCst) == self.n
    }

    /// 계획. 버려졌으면 None. 쥐고 있는 동안은 버려지지 않는다 (쥔 채로 send를 부르면 안 됨)
    fn plan(&self) -> Option<MutexGuard<'_, Plan>> {
        let p = self.plan.lock().unwrap();
        self.alive().then_some(p)
    }

    /// 보냈으면 true (버려졌거나 접속이 끝났으면 false)
    fn send(&self, o: Out) -> bool {
        self.plan().is_some_and(|_p| self.out.send(o).is_ok())
    }

    fn json(&self, v: serde_json::Value) -> bool {
        self.send(Out::Json(v.to_string()))
    }

    /// 지금부터 하는 일
    fn step(&self, at: u8) {
        if self.alive() {
            self.mon.step.store(at, Ordering::Relaxed);
        }
    }
}

/// 영상 스레드가 끝난 모양
enum End {
    /// 접속이 끝남
    Done,
    /// 스레드를 새로 만들어 이어서 (화면 전환)
    Again,
    /// 드라이버 호출에서 돌아오지 않음 → 두고 감
    Stuck,
}

/// 영상 스레드가 끝나거나 멈출 때까지 지켜본다. 시간이 아니라 본 횟수로 센다 (PC가 잠자기에서 깬 순간을 멈춤으로 보지 않게)
fn watch(h: std::thread::JoinHandle<bool>, sh: &Shared, mon: &Mon) -> End {
    let (mut last, mut same, mut closing) = (mon.beat.load(Ordering::Relaxed), 0u32, 0u32);
    loop {
        if h.is_finished() {
            return match h.join() {
                Ok(true) if !sh.closed.load(Ordering::Relaxed) => End::Again,
                Ok(_) => End::Done,
                Err(_) => {
                    warn!("영상 스레드가 오류로 끝남");
                    End::Done
                }
            };
        }
        std::thread::sleep(WATCH);
        let b = mon.beat.load(Ordering::Relaxed);
        same = if b == last { same + 1 } else { 0 };
        last = b;
        if sh.closed.load(Ordering::Relaxed) {
            closing += 1;
            if closing >= END_POLLS {
                return End::Stuck;
            }
        }
        if same >= if mon.slow.load(Ordering::Relaxed) { STUCK_SLOW } else { STUCK } {
            return End::Stuck;
        }
    }
}

/// 멈춘 스레드가 쥐고 있는 화면 캡처를 놓는다 (안 놓으면 새 스레드도 다음 접속도 캡처를 못 한다).
/// 놓는 것도 드라이버가 붙들 수 있어서 다른 스레드에서 하고 잠깐만 기다린다. 화면을 기다리는 호출(AcquireNextFrame)
/// 안에서 멈춘 것은 놓을 방법이 없다
fn release_capture(mon: &Mon, left: &'static AtomicUsize) {
    let Some(d) = mon.dup.lock().unwrap().as_ref().and_then(Weak::upgrade) else { return };
    let (tail, end) = Tail::new(left);
    let _ = std::thread::Builder::new().name("capture-release".into()).spawn(move || {
        let _end = end;
        d.release();
    });
    if !tail.wait(Duration::from_secs(1)) && tail.leave() {
        warn!("멈춘 화면 캡처를 놓지 못함 — 두고 간 영상 스레드 {}개", left.load(Ordering::SeqCst));
    }
}

/// 화면을 보낼 수 없다고 한 번 알리고, 접속이 끝나거나 다시 해 볼 만해질 때까지(again) 기다린다
fn give_up(sh: &Shared, out: &UnboundedSender<Out>, again: impl Fn() -> bool) {
    let msg = lang_of(sh).pick(
        "원격 PC의 그래픽 드라이버가 응답하지 않아 화면을 보낼 수 없습니다. 원격 PC를 다시 시작해 보세요 (키보드·마우스는 계속 됩니다).",
        "The remote PC's graphics driver isn't responding, so the screen can't be sent. Try restarting the remote PC (keyboard and mouse still work).",
    );
    let _ = out.send(notice(msg, 15000));
    while !sh.closed.load(Ordering::Relaxed) && !again() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 영상 스레드를 시작한다 (세션이 끝나면 shared.closed로 멈춤 — 드라이버가 멈춰 있어도 몇 초 안에 끝난다)
pub fn spawn(first: Settings, shared: Arc<Shared>, out: UnboundedSender<Out>, codecs: Codecs) -> std::thread::JoinHandle<()> {
    spawn_on(Arc::new(Real), first, shared, out, codecs)
}

fn spawn_on<G: Gpu>(gpu: Arc<G>, first: Settings, shared: Arc<Shared>, out: UnboundedSender<Out>,
                    codecs: Codecs) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("stream".into())
        .spawn(move || {
            // 화면이 잠금 화면·UAC 창으로 바뀌었는데 캡처 스레드를 옮길 수 없으면(Windows 제약)
            // 그 스레드는 끝내고 새 스레드에서 이어서 돌린다
            let plan = Arc::new(Mutex::new(Plan::new(first, &codecs)));
            let (mut stuck, left) = (0u32, gpu.left());
            loop {
                let room = || left.load(Ordering::SeqCst) < MAX_LEFT;
                if !room() {
                    warn!("드라이버 안에서 멈춘 영상 스레드가 {}개 — 줄어들 때까지 화면을 보내지 않음", left.load(Ordering::SeqCst));
                    give_up(&shared, &out, room);
                }
                if shared.closed.load(Ordering::Relaxed) {
                    break;
                }
                let (gpu, sh, out_t, codecs, plan_t) = (gpu.clone(), shared.clone(), out.clone(), codecs.clone(), plan.clone());
                let n = shared.mon.turn.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
                shared.mon.slow.store(false, Ordering::Relaxed);
                shared.mon.step.store(AT_OTHER, Ordering::Relaxed);
                let (tail, end) = Tail::new(left);
                let h = std::thread::Builder::new()
                    .name("capture".into())
                    .spawn(move || {
                        let _end = end;
                        unsafe {
                            let _ = windows::Win32::System::Com::CoInitializeEx(
                                None,
                                windows::Win32::System::Com::COINIT_MULTITHREADED,
                            );
                        }
                        run(&*gpu, &Turn { plan: &plan_t, sh: &sh, mon: &sh.mon, out: &out_t, n }, &codecs)
                    })
                    .expect("capture thread");
                match watch(h, &shared, &shared.mon) {
                    End::Done => break,
                    End::Again => info!("화면 전환 → 캡처 스레드를 새로 만들어 이어서 캡처"),
                    End::Stuck => {
                        // 이제부터 그 스레드가 깨어나도 아무것도 바꾸거나 보내지 않는다
                        let step = {
                            let _p = plan.lock().unwrap();
                            shared.mon.turn.fetch_add(1, Ordering::SeqCst);
                            shared.mon.step.load(Ordering::Relaxed)
                        };
                        tail.leave();
                        warn!("영상 스레드가 그래픽 드라이버 안에서 멈춤 ({}) — 두고 간 영상 스레드 {}개", step_name(step), left.load(Ordering::SeqCst));
                        release_capture(&shared.mon, left);
                        stuck += 1;
                        let next = {
                            let mut p = plan.lock().unwrap();
                            p.stuck(step, Instant::now(), stuck);
                            p.lad.now().cloned()
                        };
                        if shared.closed.load(Ordering::Relaxed) {
                            break; // 그 스레드는 두고 접속을 정리
                        }
                        if stuck >= MAX_STUCK {
                            warn!("영상 스레드가 {stuck}번 멈춤 — 더 해 보지 않음");
                            give_up(&shared, &out, || false);
                            break;
                        }
                        warn!("새 영상 스레드에서 이어서: {next:?}");
                        let _ = out.send(notice(
                            lang_of(&shared).pick("원격 PC의 그래픽 드라이버가 멈춰서 다른 방법을 해 봅니다…", "The remote PC's graphics driver stopped, trying another way…"),
                            5000,
                        ));
                    }
                }
            }
            info!("영상 스레드 끝");
        })
        .expect("stream thread")
}

fn out_size<G: Gpu>(s: &Settings, cap: &G::Cap) -> (u32, u32) {
    let (w, h) = G::size(cap);
    s.out_size(w, h)
}

/// 끝나면 false, 스레드를 새로 만들어 이어서 해야 하면 true. 드라이버를 부르고 돌아올 때마다 아직 내 차례인지(me) 본다
fn run<G: Gpu>(gpu: &G, me: &Turn, codecs: &Codecs) -> bool {
    let (sh, mon) = (me.sh, me.mon);
    let Some(mut s) = me.plan().map(|p| p.s.clone()) else { return false };
    // 지금 인코더에 맞춘 fps (요청보다 낮을 수 있음), 모든 방법이 안 돼서 쉬는 중이면 다시 해 볼 때
    let mut want = s.fps;
    let mut rest: Option<Instant> = None;
    // 화면 캡처가 안 되기 시작한 때, 마지막으로 뷰어에 알린 때와 그 이유
    let mut no_cap: Option<(Instant, Option<(Instant, String)>)> = None;
    let mut mons = gpu.outputs().unwrap_or_default();
    me.json(json!({"t": "monitors", "list": monitors_json(&mons)}));
    let mut stage: Option<Stage<G>> = None;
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
        let (x, y, vis, h) = gpu.cursor();
        let r4 = |v: f64| (v * 10000.0).round() / 10000.0;
        let cur = (r4((x - rect.0) as f64 / rect.2.max(1) as f64), r4((y - rect.1) as f64 / rect.3.max(1) as f64), vis, h);
        if Some(cur) == last_cur {
            return;
        }
        last_cur = Some(cur);
        if vis && h != 0 && shapes_sent.insert(h) {
            if let Some(shape) = shapes.get(h) {
                me.send(Out::Json(shape.to_string()));
            }
        }
        me.json(json!({"t": "cur", "x": cur.0, "y": cur.1, "v": vis, "id": h}));
    };
    while me.alive() {
        mon.beat.fetch_add(1, Ordering::Relaxed);
        me.step(AT_OTHER);
        // 잠금 화면·UAC 창으로 바뀌면 이 스레드를 그 화면으로 옮긴다 (못 옮기면 새 스레드에서)
        if gpu.follow(&mut desk) {
            stage = None;
        }
        if desk.stuck {
            return true;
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
            if cap.fps < want {
                st["cap"] = json!(cap.fps);
            }
            me.json(st);
            if pmax >= 30.0 {
                info!("호스트 멈춤 감지 (지난 1초 최대): 캡처→전송준비 {pmax:.0}ms, 인코딩 {enc_max:.0}ms");
            }
            stat_t = Instant::now();
            (frames, enc_sum, enc_max, pmax, stalls) = (0, 0.0, 0.0, 0.0, 0);
        }
        // 설정 바꾸기 (start를 다시 받음)
        if let Some(new) = sh.pending.lock().unwrap().take() {
            let Some(mut p) = me.plan() else { break };
            if p.set(new, codecs) {
                rest = None; // 새 코덱·fps는 쉬지 않고 바로
            }
            let new = p.s.clone();
            drop(p);
            if new.monitor != s.monitor {
                stage = None;
                have_frame = false;
            } else if let Some(st) = stage.as_mut() {
                st.enc = None; // fps·화질·코덱·크기가 바뀌면 인코더를 새로
            }
            // 보낼 크기가 바뀌면 (비율, 접속 기기 화면 — 창을 다른 모니터로 옮김) 변환기부터 새로
            if stage.as_ref().is_some_and(|st| out_size::<G>(&new, &st.cap) != (st.out_w, st.out_h)) {
                stage = None;
                have_frame = false;
            }
            if new.bitrate_mbps != s.bitrate_mbps {
                ctl = RateCtl::new(new.bitrate_mbps * 1e6);
            }
            s = new;
            mon.want_key.store(true, Ordering::Relaxed);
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
            me.step(AT_CAPTURE);
            let made = mons.get(idx).ok_or("모니터가 없음".to_string()).and_then(|o| {
                let cap = gpu.capture(o).map_err(|e| e.to_string())?;
                let ((w, h), (ow, oh)) = (G::size(&cap), out_size::<G>(&s, &cap));
                match s.fit {
                    Some((fw, fh)) if (ow, oh) != (w, h) => {
                        info!("보낼 크기: {w}x{h} → {ow}x{oh} (접속 기기 화면 {fw}x{fh}, 비율 {})", s.scale)
                    }
                    // 줄이지 않아도 접속 기기가 알려 준 화면 크기는 남긴다 (맞춤이 제대로 오는지 확인용)
                    Some((fw, fh)) => info!("보낼 크기: {w}x{h} 그대로 (접속 기기 화면 {fw}x{fh})"),
                    None => {}
                }
                let conv = G::converter(&cap, ow, oh).map_err(|e| e.to_string())?;
                Ok(Stage { cap, conv, enc: None, out_w: ow, out_h: oh })
            });
            // 버려진 스레드면 여기서 끝 (캡처도 바로 놓는다 — 새 스레드가 캡처할 수 있게)
            let Some(mut p) = me.plan() else { break };
            p.s.monitor = s.monitor;
            match made {
                Ok(st) => {
                    let r = G::info(&st.cap).rect;
                    *mon.rect.lock().unwrap() = (r.left, r.top, r.right - r.left, r.bottom - r.top);
                    *mon.monitor.lock().unwrap() = (s.monitor, G::info(&st.cap).name.clone());
                    *mon.dup.lock().unwrap() = Some(G::dup(&st.cap));
                    stage = Some(st);
                    (have_frame, no_cap) = (false, None);
                    mon.want_key.store(true, Ordering::Relaxed);
                }
                Err(e) => {
                    drop(p);
                    if last_warn.elapsed() > Duration::from_secs(10) {
                        warn!("캡처 시작 실패 ({e}), 잠시 후 재시도");
                        last_warn = Instant::now();
                    }
                    let (since, told) = no_cap.get_or_insert((Instant::now(), None));
                    if since.elapsed() >= CAP_TELL
                        && told.as_ref().is_none_or(|(at, why)| *why != e && at.elapsed() >= CAP_TELL_AGAIN)
                    {
                        *told = Some((Instant::now(), e.clone()));
                        let text = lang_of(sh).pick(
                            "원격 PC의 화면을 가져오지 못하고 있습니다 (잠금 화면·관리자 확인 창이거나 그래픽 드라이버 문제)",
                            "Can't get the remote PC's screen (lock screen, an admin prompt, or a graphics driver problem)",
                        );
                        me.send(notice(&format!("{text}\n{e}"), 15000));
                    }
                    let new = gpu.outputs().unwrap_or_default();
                    if monitors_json(&new) != monitors_json(&mons) {
                        mons = new;
                        me.json(json!({"t": "monitors", "list": monitors_json(&mons)}));
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        let st = stage.as_mut().unwrap();
        // 인코더 준비 (안 열리거나 영상을 못 만들면 다음 방법으로 — Ladder)
        if st.enc.is_none() {
            let Some(mut p) = me.plan() else { break };
            let (now, which) = (p.lad.now().cloned(), p.lad.which());
            let Some(t) = now else {
                // 다 안 됨: 까만 화면으로 조용히 있지 않게 알리고, 쉬었다가 처음부터
                let mut tell = false;
                match rest {
                    None => {
                        let (wait, first) = p.lad.all_failed(Instant::now());
                        warn!("쓸 수 있는 인코더가 없음 — {}초 뒤에 처음부터 다시", wait.as_secs());
                        (rest, tell) = (Some(Instant::now() + wait), first);
                    }
                    Some(until) if Instant::now() >= until => {
                        rest = None;
                        p.lad.restart();
                    }
                    Some(_) => {}
                }
                drop(p);
                if tell {
                    let msg = lang_of(sh).pick(
                        "원격 PC의 인코더가 영상을 만들지 못해 화면을 보낼 수 없습니다. 원격 PC의 그래픽 드라이버를 업데이트하거나 다시 시작해 보세요 (키보드·마우스는 계속 됩니다).",
                        "The remote PC's encoder isn't producing video, so the screen can't be sent. Update its graphics driver or restart it (keyboard and mouse still work).",
                    );
                    me.send(notice(msg, 15000));
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            p.hw = Some(Hw { card: G::card(&st.cap), nvenc: false, codec: codec_of(&t.codec), fps: t.fps });
            p.lad.got = t.fps;
            drop(p);
            me.step(AT_OPEN);
            // 여는 fps에 맞춰 회선 제한부터 다시 본다. 앞 설정의 낮은 fps로 계산하면(60 → 170) 몇 배 큰 비트레이트로 열리고,
            // 나중에 바꾸는 값을 듣지 않는 인코더(인텔)는 끝까지 그대로 보낸다
            let fps = if fixed_rate { t.fps } else { cap.update(ctl.rate, st.out_w as f64 * st.out_h as f64, t.fps, Instant::now()) };
            let bitrate = enc_rate(ctl.rate, t.fps, fps) as u32;
            let opened = gpu.open(&st.cap, &st.conv, codec_of(&t.codec), st.out_w, st.out_h, t.fps, bitrate, which);
            let Some(mut p) = me.plan() else { break };
            match opened {
                Ok(mut e) => {
                    want = e.fps;
                    (applied, applied_fps) = (ctl.rate, cap.fps.min(want));
                    if e.fps != t.fps {
                        // 인코더가 fps를 낮춰 열렸으면 프레임당 몫을 그 fps로 다시
                        let _ = G::set_bitrate(&mut e.enc, enc_rate(applied, want, applied_fps) as u32);
                    }
                    info!("인코더: {} {}x{} {}fps {}Mbps", e.name, st.out_w, st.out_h, want, (applied / 1e5).round() / 10.0);
                    p.lad.opened(G::path(&e.enc) == Path::Nvenc, want);
                    if G::path(&e.enc) == Path::Cpu {
                        p.hw = None;
                    }
                    st.enc = Some((e, t.codec));
                    mon.want_key.store(true, Ordering::Relaxed);
                    need_info = true;
                }
                Err(e) => {
                    warn!("인코더를 열 수 없음 ({} {}fps): {}", t.codec, t.fps, e.why);
                    p.lad.not_opened(e.resting);
                    continue;
                }
            }
        }
        // 아주 느린 회선: 프레임 수를 줄여 프레임마다 화질을 지킨다. 비트레이트를 못 바꾸는 인코더는 프레임당 몫도
        // 못 바꾸므로 그대로 (그때는 프레임 건너뛰기가 회선에 맞춘다)
        let fps = if fixed_rate { want } else { cap.update(ctl.rate, st.out_w as f64 * st.out_h as f64, want, Instant::now()) };
        if let Some(n) = cap.note.take() {
            info!("{n}");
        }
        if need_info {
            need_info = false;
            let (srcw, srch) = G::size(&st.cap);
            me.json(json!({
                "t": "video", "codec": st.enc.as_ref().map(|e| e.1.as_str()), "encoder": st.enc.as_ref().map(|e| e.0.name.as_str()),
                "w": st.out_w, "h": st.out_h, "srcw": srcw, "srch": srch,
                "monitor": s.monitor, "fps": want, "bitrate": s.bitrate_mbps, "scale": s.scale,
            }));
        }
        // 코덱 비교 (웹 뷰어가 요청): 지금 화면으로 코덱마다 짧게 인코딩해 보고 결과와 샘플을 보낸다.
        // 그동안(2~3초) 실제 전송은 쉬고, 끝나면 키 프레임부터 다시
        if sh.bench.swap(false, Ordering::Relaxed) {
            let lang = lang_of(sh);
            if !have_frame {
                me.json(json!({"t": "bench_end", "error": lang.pick("아직 화면을 받지 못했습니다", "No screen received yet")}));
            } else {
                let bitrate = (s.bitrate_mbps * 1e6) as u32;
                me.step(AT_BENCH);
                mon.slow.store(true, Ordering::Relaxed);
                let (res, samples) = G::bench(&st.cap, st.out_w, st.out_h, s.fps, bitrate, codecs, lang);
                if !me.alive() {
                    break;
                }
                mon.slow.store(false, Ordering::Relaxed);
                me.json(json!({"t": "bench_begin", "host": res, "bitrate": s.bitrate_mbps, "scale": s.scale, "fps": s.fps}));
                for smp in samples {
                    // 머리는 영상 패킷과 같은 모양: 종류 9, 플래그(키), 순번 자리에 (코덱 종류 << 16) | 번호, 시각 0
                    let mut b = Vec::with_capacity(14 + smp.data.len());
                    b.push(crate::bench::BENCH_KIND);
                    b.push(smp.key as u8);
                    b.extend_from_slice(&(((smp.kind as u32) << 16) | smp.index).to_le_bytes());
                    b.extend_from_slice(&0f64.to_le_bytes());
                    b.extend_from_slice(&smp.data);
                    me.send(Out::Bin(b));
                }
                me.json(json!({"t": "bench_end"}));
                mon.want_key.store(true, Ordering::Relaxed);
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
        me.step(AT_CAPTURE);
        let deadline = Instant::now() + Duration::from_millis(50);
        let got = loop {
            match G::acquire(&mut st.cap, 4) {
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
                && (mon.want_key.load(Ordering::Relaxed)
                    || (repeat_left > 0 && now.duration_since(last_cap).as_secs_f64() >= 2.0 * interval))
            {
                repeat_left = repeat_left.saturating_sub(1);
                break Got::Repeat;
            }
            if now >= deadline || sh.pending.lock().unwrap().is_some() || sh.closed.load(Ordering::Relaxed) {
                break Got::Idle;
            }
        };
        if !me.alive() {
            break;
        }
        match got {
            Got::Lost => {
                // 캡처를 잃음 (잠금 화면·해상도 변경 등) → 모니터 목록부터 다시
                stage = None;
                mons = gpu.outputs().unwrap_or(mons);
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            Got::Idle => {
                send_cursor(*mon.rect.lock().unwrap());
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

        me.step(AT_CONVERT);
        let tex = match G::convert(&st.cap, &mut st.conv) {
            Ok(t) => t,
            Err(e) => {
                warn!("NV12 변환 오류: {e}");
                stage = None;
                continue;
            }
        };
        let key = mon.want_key.load(Ordering::Relaxed);
        me.step(AT_ENCODE);
        let t_enc = Instant::now();
        let enc = st.enc.as_mut().unwrap();
        // 3% 넘게 바뀔 때만 인코더에 알림. 단 설정 값까지 올라왔으면 차이가 작아도 (11차 시험: 19.8에서 멈춰 있었음)
        // fps를 줄였으면 인코더에는 그만큼 키운 값을 넣는다: 인코더는 정해 둔 fps(want)로 프레임당 몫을 나누므로
        // (NVENC frameRate, Media Foundation 고정 길이 시간표) — 실제로 나가는 양은 화질(ctl.rate) 그대로
        if !fixed_rate
            && ((ctl.rate - applied).abs() > applied * 0.03 || (ctl.rate >= ctl.max && applied < ctl.max) || fps != applied_fps)
        {
            match G::set_bitrate(&mut enc.0.enc, enc_rate(ctl.rate, want, fps) as u32) {
                Ok(()) => (applied, applied_fps) = (ctl.rate, fps),
                Err(e) => {
                    warn!("이 인코더는 비트레이트를 바꿀 수 없음 ({}): {e} — 느린 회선에서는 프레임만 건너뜀", enc.0.name);
                    fixed_rate = true;
                }
            }
        }
        let encoded = G::encode(&mut enc.0.enc, &tex, key);
        // 오래 멈춰 있던 사이에 버려진 스레드면 여기서 끝 — 새 스레드의 영상·계획과 섞이지 않게
        let Some(mut p) = me.plan() else { break };
        let (data, is_key) = match encoded {
            Ok(r) => r,
            Err(e) => {
                let nvenc = p.lad.nvenc;
                let moved = p.lad.broken(Instant::now());
                if moved && t_enc.elapsed() >= HUNG {
                    p.rest(nvenc);
                }
                let next = p.lad.now().cloned();
                drop(p); // 아래에서 인코더를 버리는 데 1초 넘게 걸릴 수 있다
                me.step(AT_OTHER);
                warn!("인코딩 오류 ({}): {e} — {}", enc.0.name, match (moved, next) {
                    (false, _) => "인코더를 다시 만듦".to_string(),
                    (true, Some(t)) => format!("다음 방법으로: {}{} {}fps", t.codec, if t.cpu { " CPU" } else { "" }, t.fps),
                    (true, None) => "더 해 볼 방법이 없음".to_string(),
                });
                if moved {
                    stage = None; // 멈춘 인코더가 장치를 쥐고 있을 수 있어서 장치부터 새로
                } else {
                    st.enc = None;
                }
                continue;
            }
        };
        if is_key {
            mon.want_key.store(false, Ordering::Relaxed);
        }
        let (told, seq) = if data.is_empty() {
            (None, 0)
        } else {
            (p.lad.ok(lang_of(sh)), sh.produced.fetch_add(1, Ordering::Relaxed).wrapping_add(1))
        };
        drop(p);
        let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
        frames += 1;
        enc_sum += enc_ms;
        enc_max = enc_max.max(enc_ms);
        if data.is_empty() {
            continue;
        }
        if let Some(msg) = told {
            me.send(notice(&msg, 5000));
        }
        let pkt = packet(kind_of(&enc.1), is_key, seq, cap_ms, &data);
        pmax = pmax.max(now_ms() - cap_ms);
        if !me.send(Out::Bin(pkt)) {
            break;
        }
        sent.push_back((seq, Instant::now(), data.len()));
        ctl.on_sent(data.len());
        q_frames += 1;
        if sent.len() > 64 {
            sent.pop_front(); // (확인이 오지 않는 경우 대비)
        }
        send_cursor(*mon.rect.lock().unwrap());
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake::*;

    /// 가짜 그래픽카드: 화면·인코더가 하는 일을 시험이 정한다
    mod fake {
        use super::super::*;
        use windows::Win32::Foundation::{LUID, RECT};

        /// 가짜가 부르는 일마다 어떻게 할지
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Act {
            Go,
            /// 돌아오지 않음 (Rules::wake를 부를 때까지)
            Hang,
            Fail,
        }

        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Op {
            Capture,
            Acquire,
            Open,
            Encode,
        }

        pub type Rule = Box<dyn Fn(&str, Op, Path) -> Act + Send + Sync>;

        /// 가짜들이 같이 보는 것
        pub struct Rules {
            pub act: Mutex<Rule>,
            pub mons: Mutex<Vec<OutputInfo>>,
            pub cursor: Mutex<(i32, i32, bool, isize)>,
            wake: AtomicBool,
            /// 한 일 (모니터 이름, 일, 경로)
            pub log: Mutex<Vec<(String, Op, Path)>>,
            /// 지금 열려 있는 캡처
            pub caps: Mutex<Vec<String>>,
        }

        impl Rules {
            fn go(&self, mon: &str, op: Op, path: Path) -> bool {
                if op != Op::Acquire {
                    self.log.lock().unwrap().push((mon.into(), op, path));
                }
                let act = (self.act.lock().unwrap())(mon, op, path);
                if act == Act::Hang {
                    while !self.wake.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                act == Act::Go
            }
            /// 멈춰 있던 것들을 모두 돌려보낸다
            pub fn wake(&self) {
                self.wake.store(true, Ordering::SeqCst);
            }
        }

        pub struct Fake {
            pub r: Arc<Rules>,
            left: &'static AtomicUsize,
        }

        pub fn output(name: &str, card: u32, rect: (i32, i32, i32, i32), primary: bool) -> OutputInfo {
            OutputInfo {
                adapter: 0, output: 0, adapter_name: "fake".into(), name: name.into(), primary,
                rect: RECT { left: rect.0, top: rect.1, right: rect.0 + rect.2, bottom: rect.1 + rect.3 },
                luid: LUID { LowPart: card, HighPart: 0 },
            }
        }

        impl Fake {
            pub fn new(mons: Vec<OutputInfo>, act: impl Fn(&str, Op, Path) -> Act + Send + Sync + 'static) -> Arc<Fake> {
                Arc::new(Fake {
                    r: Arc::new(Rules {
                        act: Mutex::new(Box::new(act)), mons: Mutex::new(mons), cursor: Mutex::new((10, 10, true, 0)),
                        wake: AtomicBool::new(false), log: Mutex::default(), caps: Mutex::default(),
                    }),
                    left: Box::leak(Box::new(AtomicUsize::new(0))),
                })
            }
        }

        pub struct Cap {
            r: Arc<Rules>,
            info: OutputInfo,
            dup: Arc<Slot>,
        }

        /// 진짜(DupSlot)처럼: 화면을 기다리는 동안은 잠겨 있고, 밖에서 놓으면 다른 스레드가 그 모니터를 캡처할 수 있다
        pub struct Slot {
            r: Arc<Rules>,
            name: String,
            held: Mutex<bool>,
        }

        impl Hold for Slot {
            fn release(&self) {
                if std::mem::take(&mut *self.held.lock().unwrap()) {
                    self.r.caps.lock().unwrap().retain(|n| *n != self.name);
                }
            }
        }

        impl Drop for Slot {
            fn drop(&mut self) {
                self.release();
            }
        }

        pub struct Enc {
            r: Arc<Rules>,
            mon: String,
            path: Path,
        }

        fn fail() -> windows::core::Error {
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG)
        }

        impl Gpu for Fake {
            type Cap = Cap;
            type Conv = ();
            type Tex = ();
            type Enc = Enc;

            fn outputs(&self) -> windows::core::Result<Vec<OutputInfo>> {
                Ok(self.r.mons.lock().unwrap().clone())
            }
            fn capture(&self, o: &OutputInfo) -> windows::core::Result<Cap> {
                if !self.r.go(&o.name, Op::Capture, Path::Cpu) {
                    return Err(fail());
                }
                // 진짜처럼 한 모니터는 한 번만 캡처할 수 있다
                let mut c = self.r.caps.lock().unwrap();
                if c.contains(&o.name) {
                    return Err(fail());
                }
                c.push(o.name.clone());
                let dup = Arc::new(Slot { r: self.r.clone(), name: o.name.clone(), held: Mutex::new(true) });
                Ok(Cap { r: self.r.clone(), info: o.clone(), dup })
            }
            fn size(cap: &Cap) -> (u32, u32) {
                ((cap.info.rect.right - cap.info.rect.left) as u32, (cap.info.rect.bottom - cap.info.rect.top) as u32)
            }
            fn info(cap: &Cap) -> &OutputInfo {
                &cap.info
            }
            fn card(cap: &Cap) -> u64 {
                cap.info.luid.LowPart as u64
            }
            fn dup(cap: &Cap) -> Weak<dyn Hold> {
                let d: Weak<Slot> = Arc::downgrade(&cap.dup);
                d
            }
            fn acquire(cap: &mut Cap, _: u32) -> windows::core::Result<bool> {
                std::thread::sleep(Duration::from_millis(1));
                let held = cap.dup.held.lock().unwrap();
                if cap.r.go(&cap.info.name, Op::Acquire, Path::Cpu) && *held { Ok(true) } else { Err(DXGI_ERROR_ACCESS_LOST.into()) }
            }
            fn converter(_: &Cap, _: u32, _: u32) -> windows::core::Result<()> {
                Ok(())
            }
            fn convert(_: &Cap, _: &mut ()) -> windows::core::Result<()> {
                Ok(())
            }
            /// 진짜(VideoEncoder::open_on)처럼 NVENC → Media Foundation → (H.264면) CPU
            fn open(&self, cap: &Cap, _: &(), codec: Codec, _: u32, _: u32, fps: u32, _: u32, which: Use) -> Result<Opened<Enc>, NotOpened> {
                let paths: &[Path] = match which {
                    Use::All => &[Path::Nvenc, Path::MediaFoundation, Path::Cpu],
                    Use::NoNvenc => &[Path::MediaFoundation, Path::Cpu],
                    Use::Cpu => &[Path::Cpu],
                };
                for &path in paths {
                    if (path != Path::Cpu || codec == Codec::H264) && self.r.go(&cap.info.name, Op::Open, path) {
                        let enc = Enc { r: self.r.clone(), mon: cap.info.name.clone(), path };
                        return Ok(Opened { enc, name: format!("{path:?}"), fps });
                    }
                }
                Err(NotOpened { why: "가짜".into(), resting: false })
            }
            fn path(enc: &Enc) -> Path {
                enc.path
            }
            fn set_bitrate(_: &mut Enc, _: u32) -> Result<(), String> {
                Ok(())
            }
            fn encode(enc: &mut Enc, _: &(), key: bool) -> Result<(Vec<u8>, bool), String> {
                if !enc.r.go(&enc.mon, Op::Encode, enc.path) {
                    return Err("가짜 오류".into());
                }
                Ok((enc.mon.as_bytes().to_vec(), key))
            }
            fn bench(_: &Cap, _: u32, _: u32, _: u32, _: u32, _: &Codecs, _: Lang) -> (serde_json::Value, Vec<crate::bench::Sample>) {
                (json!([]), vec![])
            }
            fn left(&self) -> &'static AtomicUsize {
                self.left
            }
            fn cursor(&self) -> (i32, i32, bool, isize) {
                *self.r.cursor.lock().unwrap()
            }
            fn follow(&self, _: &mut DesktopFollower) -> bool {
                false
            }
        }
    }

    fn some_codecs() -> Codecs {
        let v = vec!["x".to_string()];
        Codecs { h264: v.clone(), hevc: v.clone(), av1: v }
    }

    /// 뷰어 흉내: 받은 것을 모으고 프레임마다 확인을 보낸다. until이 true가 되거나 max가 지나면 돌아온다
    fn view(sh: &Shared, rx: &mut tokio::sync::mpsc::UnboundedReceiver<Out>, got: &mut Vec<Out>, max: Duration,
            until: impl Fn(&[Out]) -> bool) -> bool {
        let t = Instant::now();
        while t.elapsed() < max {
            while let Ok(o) = rx.try_recv() {
                if let Out::Bin(b) = &o {
                    sh.acked.fetch_max(u32::from_le_bytes(b[2..6].try_into().unwrap()), Ordering::Relaxed);
                }
                got.push(o);
            }
            if until(got) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    fn bins(got: &[Out]) -> Vec<&Vec<u8>> {
        got.iter().filter_map(|o| if let Out::Bin(b) = o { Some(b) } else { None }).collect()
    }

    /// 종류(t)가 이것인 메시지들
    fn msgs(got: &[Out], t: &str) -> Vec<serde_json::Value> {
        got.iter()
            .filter_map(|o| if let Out::Json(s) = o { serde_json::from_str::<serde_json::Value>(s).ok() } else { None })
            .filter(|v| v["t"] == t)
            .collect()
    }

    /// 두 모니터: 왼쪽(주 모니터)과 오른쪽. card는 시험마다 다른 번호로 (쉬는 인코더 목록은 프로그램 전체의 것)
    fn two(card: u32) -> Vec<OutputInfo> {
        vec![output("A", card, (0, 0, 1920, 1080), true), output("B", card, (1920, 0, 1280, 720), false)]
    }

    #[test]
    fn packet_head_is_14_bytes() {
        assert_eq!(
            packet(1, true, 0x0403_0201, 1.5, &[0xaa, 0xbb]),
            [1, 1, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f, 0xaa, 0xbb]
        );
        assert_eq!(packet(6, false, 7, 0.0, &[]), [6, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// 보기 하나가 받는 것의 순서와 모양을 고정한다 (모니터 여러 대 보내기를 넣어도 바이트까지 그대로여야 한다)
    #[test]
    fn single_view_messages_and_packets_stay_the_same() {
        let gpu = Fake::new(two(9101), |_, _, _| Act::Go);
        let (sh, (out, mut rx)) = (Arc::new(Shared::default()), tokio::sync::mpsc::unbounded_channel());
        let first = Settings::from_json(&json!({"monitor": 1, "fps": 60, "bitrate": 20, "codec": "hevc"}), None);
        let h = spawn_on(gpu, first, sh.clone(), out, some_codecs());
        let mut got = Vec::new();
        assert!(view(&sh, &mut rx, &mut got, Duration::from_secs(20), |g| bins(g).len() >= 20 && !msgs(g, "hstat").is_empty()));
        sh.closed.store(true, Ordering::Relaxed);
        h.join().unwrap();
        let first: Vec<String> = got.iter().take(3).map(|o| match o {
            Out::Json(s) => s.clone(),
            Out::Bin(b) => format!("{:?}", (b[0], b[1], &b[2..6], &b[14..])),
            Out::Close => "close".into(),
        }).collect();
        assert_eq!(first, [
            json!({"t": "monitors", "list": [
                {"index": 0, "name": "A", "left": 0, "top": 0, "width": 1920, "height": 1080, "primary": true},
                {"index": 1, "name": "B", "left": 1920, "top": 0, "width": 1280, "height": 720, "primary": false},
            ]}).to_string(),
            json!({"t": "video", "codec": "hevc", "encoder": "Nvenc", "w": 1280, "h": 720, "srcw": 1280, "srch": 720,
                "monitor": 1, "fps": 60, "bitrate": 20.0, "scale": 1.0}).to_string(),
            format!("{:?}", (5, 1, [1, 0, 0, 0], b"B")),
        ]);
        // 커서는 보내는 모니터 기준 (여기서는 왼쪽 바깥), 바뀔 때만
        assert_eq!(msgs(&got, "cur"), [json!({"t": "cur", "x": -1.4922, "y": 0.0139, "v": true, "id": 0})]);
        for (i, b) in bins(&got).iter().enumerate() {
            assert_eq!((b.len(), b[0], b[1], u32::from_le_bytes(b[2..6].try_into().unwrap())), (15, 5, (i == 0) as u8, i as u32 + 1));
            let at = f64::from_le_bytes(b[6..14].try_into().unwrap());
            assert!((now_ms() - at).abs() < 60_000.0);
        }
        let mut keys: Vec<String> = msgs(&got, "hstat")[0].as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["amax", "azero", "enc", "encmax", "fps", "gcmax", "lagmax", "pmax", "qmax", "rate", "stall", "t", "wmax"]);
    }

    /// 화면 캡처를 잃거나 인코더가 오류를 내면 다시 만들어 이어서 보낸다
    #[test]
    fn single_view_goes_on_after_errors() {
        let n = Arc::new(AtomicU32::new(0));
        let gpu = Fake::new(two(9103), move |_, op, _| match op {
            Op::Acquire if n.fetch_add(1, Ordering::SeqCst) == 10 => Act::Fail,
            Op::Encode if n.load(Ordering::SeqCst) == 20 => Act::Fail,
            _ => Act::Go,
        });
        let rules = gpu.r.clone();
        let (sh, (out, mut rx)) = (Arc::new(Shared::default()), tokio::sync::mpsc::unbounded_channel());
        let h = spawn_on(gpu, settings(None, 1.0), sh.clone(), out, some_codecs());
        let mut got = Vec::new();
        assert!(view(&sh, &mut rx, &mut got, Duration::from_secs(20), |g| bins(g).len() >= 40));
        sh.closed.store(true, Ordering::Relaxed);
        h.join().unwrap();
        let count = |op: Op| rules.log.lock().unwrap().iter().filter(|l| l.1 == op).count();
        assert_eq!((count(Op::Capture), count(Op::Open)), (2, 3));
        assert_eq!(bins(&got).iter().filter(|b| b[1] == 1).count(), 3); // 새로 만들 때마다 키 프레임
        assert!(rules.caps.lock().unwrap().is_empty());
    }

    /// 드라이버 안에서 멈추면 새 스레드가 다른 방법으로 이어서 보내고, 멈췄던 스레드는 깨어나도 아무것도 보내지 않는다
    #[test]
    fn single_view_goes_on_after_a_stuck_encoder() {
        let gpu = Fake::new(two(9102), |_, op, path| if op == Op::Encode && path == Path::Nvenc { Act::Hang } else { Act::Go });
        let (rules, left) = (gpu.r.clone(), gpu.left());
        let (sh, (out, mut rx)) = (Arc::new(Shared::default()), tokio::sync::mpsc::unbounded_channel());
        let h = spawn_on(gpu, settings(None, 1.0), sh.clone(), out, some_codecs());
        let mut got = Vec::new();
        assert!(view(&sh, &mut rx, &mut got, Duration::from_secs(20), |g| bins(g).len() >= 5));
        assert_eq!((left.load(Ordering::SeqCst), msgs(&got, "error").len()), (1, 1));
        let video = msgs(&got, "video");
        assert_eq!((video.len(), &video[0]["encoder"], &video[1]["encoder"]), (2, &json!("Nvenc"), &json!("MediaFoundation")));
        assert!(RESTS.lock().unwrap().left(Hw { card: 9102, nvenc: true, codec: Codec::H264, fps: 60 }, Instant::now()).is_some());
        // 멈췄던 스레드가 돌아와도 번호와 순서가 이어진다
        rules.wake();
        let n = bins(&got).len();
        assert!(view(&sh, &mut rx, &mut got, Duration::from_secs(10), |g| bins(g).len() >= n + 20 && left.load(Ordering::SeqCst) == 0));
        sh.closed.store(true, Ordering::Relaxed);
        h.join().unwrap();
        for (i, b) in bins(&got).iter().enumerate() {
            assert_eq!(u32::from_le_bytes(b[2..6].try_into().unwrap()), i as u32 + 1);
        }
        assert_eq!(msgs(&got, "video").len(), 2);
    }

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
    fn t(codec: &str, fps: u32, cpu: bool) -> Try {
        Try { codec: codec.into(), fps, cpu }
    }

    #[test]
    fn ladder_steps() {
        assert_eq!(Ladder::new("h264", 170).steps, [t("h264", 170, false), t("h264", 60, false), t("h264", 60, true)]);
        assert_eq!(Ladder::new("h264", 30).steps, [t("h264", 30, false), t("h264", 30, true)]);
        assert_eq!(
            Ladder::new("hevc", 90).steps,
            [t("hevc", 90, false), t("hevc", 60, false), t("h264", 90, false), t("h264", 60, false), t("h264", 60, true)]
        );
    }

    #[test]
    fn dead_encoder_goes_down_to_cpu_then_starts_over() {
        let now = Instant::now();
        let mut l = Ladder::new("hevc", 170);
        l.nvenc = true;
        // NVENC가 한 장도 못 냄 → 같은 설정으로 Media Foundation 쪽
        assert!(l.broken(now));
        assert_eq!((l.now(), l.which()), (Some(&t("hevc", 170, false)), Use::NoNvenc));
        assert!(l.broken(now));
        assert_eq!(l.now(), Some(&t("hevc", 60, false)));
        assert!(l.broken(now));
        assert_eq!(l.now(), Some(&t("h264", 170, false)));
        assert!(l.broken(now) && l.broken(now));
        assert_eq!((l.now(), l.which()), (Some(&t("h264", 60, true)), Use::Cpu));
        assert!(l.broken(now));
        assert_eq!(l.now(), None);
        l.restart();
        assert_eq!((l.now(), l.which()), (Some(&t("hevc", 170, false)), Use::All));
    }

    #[test]
    fn unopened_codec_skips_to_next_codec() {
        let mut l = Ladder::new("hevc", 90);
        l.not_opened(false);
        assert_eq!(l.now(), Some(&t("h264", 90, false)));
        l.not_opened(false);
        assert_eq!(l.now(), Some(&t("h264", 60, true)));
        l.not_opened(false);
        assert_eq!(l.now(), None);
        // 멈췄던 것이라 쉬는 중이면 같은 코덱의 60fps는 해 본다
        let mut l = Ladder::new("hevc", 90);
        l.not_opened(true);
        assert_eq!(l.now(), Some(&t("hevc", 60, false)));
    }

    #[test]
    fn fps_already_lowered_by_the_encoder_is_not_tried_again() {
        let now = Instant::now();
        // 예전: 170을 요청해 60으로 열린 인코더가 한 장도 못 내면, 60fps로 똑같이 한 번 더 해 봤다
        let mut l = Ladder::new("hevc", 170);
        l.opened(false, 60);
        l.broken(now);
        assert_eq!(l.now(), Some(&t("h264", 170, false)));
        l.opened(false, 120); // 120으로 열린 것은 60fps로도 해 볼 만하다
        l.broken(now);
        assert_eq!(l.now(), Some(&t("h264", 60, false)));
        // NVENC 직접 경로가 안 된 것은 같은 단계를 Media Foundation으로
        let mut l = Ladder::new("h264", 60);
        l.opened(true, 60);
        l.broken(now);
        assert_eq!((l.now(), l.which()), (Some(&t("h264", 60, false)), Use::NoNvenc));
    }

    #[test]
    fn all_failed_waits_longer_and_tells_once() {
        let s = Duration::from_secs;
        let mut now = Instant::now();
        let mut l = Ladder::new("h264", 60);
        for (i, wait) in [5, 10, 20, 40, 60, 60].into_iter().enumerate() {
            assert_eq!(l.all_failed(now), (s(wait), i == 0)); // 예전: 5초마다 같은 말
            now += s(wait + 3);
            l.restart();
        }
        // 나오다가 또 안 되면 다시 알린다. 금방이면 쉬는 시간은 이어서
        l.ok(Lang::Ko);
        assert_eq!(l.all_failed(now), (s(60), true));
        assert_eq!(l.all_failed(now + s(200)), (s(5), false)); // 오래전 실패는 잊는다
    }

    fn hw(fps: u32) -> Hw {
        Hw { card: 1, nvenc: false, codec: Codec::H264, fps }
    }

    #[test]
    fn hung_encoder_rests_longer_each_time() {
        let s = Duration::from_secs;
        let mut now = Instant::now();
        let mut r = Rests::default();
        assert_eq!(r.left(hw(60), now), None);
        for wait in [30, 60, 120, 240, 480, 600, 600] {
            assert_eq!(r.hung(hw(60), now), s(wait));
            assert_eq!(r.hung(hw(60), now), s(wait)); // 같은 일을 두 번 알려도 한 번
            assert!(r.left(hw(60), now + s(wait - 1)).is_some());
            assert_eq!(r.left(hw(60), now + s(wait)), None);
            now += s(wait + 1);
        }
        // 다른 fps·코덱·경로는 따로
        r.hung(hw(60), now);
        assert_eq!(r.left(hw(120), now), None);
        assert_eq!(r.left(Hw { nvenc: true, ..hw(60) }, now), None);
        // 오래 멀쩡했으면 처음부터
        assert_eq!(r.hung(hw(60), now + s(3600)), s(30));
        assert_eq!(r.0.len(), 1);
    }

    #[test]
    fn stuck_step_decides_what_rests() {
        let now = Instant::now();
        let all = Codecs { h264: vec!["x".into()], hevc: vec![], av1: vec![] };
        let plan = |card: u64| {
            let mut p = Plan::new(settings(None, 1.0), &all);
            p.hw = Some(Hw { card, ..hw(60) });
            p
        };
        let resting = |card: u64, nvenc: bool| RESTS.lock().unwrap().left(Hw { card, nvenc, ..hw(60) }, Instant::now()).is_some();
        // 인코딩하다 멈춤 → 그 경로만 (카드 번호는 이 시험만 쓰는 것)
        let mut p = plan(9001);
        p.lad.opened(true, 60);
        p.stuck(AT_ENCODE, now, 1);
        assert_eq!((resting(9001, true), resting(9001, false), p.lad.which()), (true, false, Use::NoNvenc));
        // 열다가 멈춤 → 어느 쪽인지 몰라 둘 다
        let mut p = plan(9002);
        p.stuck(AT_OPEN, now, 1);
        assert_eq!((resting(9002, true), resting(9002, false), p.lad.at), (true, true, 1));
        // 화면을 받다가 멈춤 → 인코더 탓이 아님. 두 번째면 그래픽카드 인코더 없이
        let mut p = plan(9003);
        p.stuck(AT_CAPTURE, now, 1);
        assert_eq!((resting(9003, true), resting(9003, false), p.lad.at), (false, false, 0));
        p.stuck(AT_CAPTURE, now, 2);
        assert_eq!(p.lad.which(), Use::Cpu);
    }

    #[test]
    fn abandoned_thread_changes_and_sends_nothing() {
        let all = Codecs::default();
        let plan = Mutex::new(Plan::new(settings(None, 1.0), &all));
        let sh = Shared::default();
        let (out, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let old = Turn { plan: &plan, sh: &sh, mon: &sh.mon, out: &out, n: 0 };
        assert!(old.plan().is_some() && old.json(json!({"t": "video"})) && rx.try_recv().is_ok());
        old.step(AT_ENCODE);
        // 바깥에서 버리고 새 스레드를 만듦
        sh.mon.turn.fetch_add(2, Ordering::SeqCst);
        let new = Turn { plan: &plan, sh: &sh, mon: &sh.mon, out: &out, n: 2 };
        new.step(AT_CAPTURE);
        old.step(AT_ENCODE);
        assert_eq!(sh.mon.step.load(Ordering::Relaxed), AT_CAPTURE);
        assert!(!old.alive() && old.plan().is_none());
        assert!(!old.send(Out::Bin(vec![1])) && !old.json(json!({"t": "video"})) && rx.try_recv().is_err());
        assert!(new.send(Out::Bin(vec![2])) && rx.try_recv().is_ok());
        // 접속이 끝나면 아무도
        sh.closed.store(true, Ordering::Relaxed);
        assert!(!new.send(Out::Bin(vec![3])) && rx.try_recv().is_err());
    }

    #[test]
    fn giving_up_tells_once_and_waits() {
        let sh = Arc::new(Shared::default());
        let (out, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // 다시 해 볼 만해지면 돌아온다 (두고 간 스레드가 줄어듦)
        let n = std::cell::Cell::new(0);
        give_up(&sh, &out, || n.replace(n.get() + 1) >= 3);
        assert!(rx.try_recv().is_ok() && rx.try_recv().is_err());
        // 접속이 끝나도 돌아온다
        let sh2 = sh.clone();
        let h = std::thread::spawn(move || give_up(&sh2, &out, || false));
        std::thread::sleep(Duration::from_millis(350));
        assert!(!h.is_finished());
        sh.closed.store(true, Ordering::Relaxed);
        h.join().unwrap();
        assert!(rx.try_recv().is_ok() && rx.try_recv().is_err());
    }

    #[test]
    fn working_encoder_gets_one_more_chance() {
        let now = Instant::now();
        let mut l = Ladder::new("h264", 60);
        assert_eq!(l.ok(Lang::Ko), None); // 요청대로 나오면 알릴 것 없음
        assert!(!l.broken(now)); // 잘 나오다 멈춤 → 같은 것을 다시
        l.ok(Lang::Ko);
        assert!(l.broken(now + Duration::from_secs(3))); // 금방 또 멈춤 → 다음
        assert_eq!(l.now(), Some(&t("h264", 60, true)));
        // 오래 잘 나오다가 멈추면 다시 한 번은 그대로
        l.ok(Lang::Ko);
        assert!(!l.broken(now + Duration::from_secs(60)));
        // 다시 만든 것이 한 장도 못 내면 바로 다음
        assert!(l.broken(now + Duration::from_secs(61)));
    }

    #[test]
    fn viewer_is_told_once_per_step() {
        let now = Instant::now();
        let mut l = Ladder::new("hevc", 120);
        l.broken(now);
        assert!(l.ok(Lang::Ko).unwrap().contains("60fps"));
        assert_eq!(l.ok(Lang::Ko), None);
        (l.at, l.made) = (2, false);
        assert!(l.ok(Lang::En).unwrap().contains("H.265"));
        l.at = l.steps.len() - 1;
        assert!(l.ok(Lang::Ko).unwrap().contains("CPU"));
    }

    #[test]
    fn stuck_driver_goes_to_cpu_the_second_time() {
        let now = Instant::now();
        let mut l = Ladder::new("hevc", 120);
        l.ok(Lang::Ko);
        l.stuck(now, 1); // 잘 나오던 것이라도 같은 것을 다시 부르지 않는다
        assert_eq!(l.now(), Some(&t("hevc", 60, false)));
        l.stuck(now, 2);
        assert_eq!(l.which(), Use::Cpu);
    }

    #[test]
    fn same_codec_and_fps_keep_the_ladder() {
        let all = Codecs { h264: vec!["x".into()], hevc: vec!["x".into()], av1: vec![] };
        let mut p = Plan::new(settings(None, 1.0), &all);
        p.lad.broken(Instant::now());
        let at = p.lad.at;
        assert!(!p.set(settings(Some((1920, 1080)), 1.0), &all)); // 창을 다른 모니터로 옮김
        assert_eq!((p.lad.at, p.s.fit), (at, Some((1920, 1080))));
        assert!(p.set(Settings { codec: "hevc".into(), ..settings(None, 1.0) }, &all));
        assert_eq!((p.lad.at, p.s.codec.as_str()), (0, "hevc"));
        // 이 PC가 못 하는 코덱은 H.264로
        p.set(Settings { codec: "av1".into(), ..settings(None, 1.0) }, &all);
        assert_eq!(p.s.codec, "h264");
    }

    #[test]
    fn watch_sees_end_and_stuck_threads() {
        // 스스로 끝남
        let sh = Shared::default();
        assert!(matches!(watch(std::thread::spawn(|| false), &sh, &sh.mon), End::Done));
        assert!(matches!(watch(std::thread::spawn(|| true), &sh, &sh.mon), End::Again));
        // 움직임이 없으면 멈춘 것 (STUCK번 × 50ms = 5초)
        let t = Instant::now();
        let h = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(30));
            false
        });
        assert!(matches!(watch(h, &sh, &sh.mon), End::Stuck));
        assert!(t.elapsed() >= WATCH * STUCK && t.elapsed() < Duration::from_secs(12));
    }

    #[test]
    fn closing_does_not_wait_for_a_stuck_thread() {
        let sh = Shared::default();
        sh.closed.store(true, Ordering::Relaxed);
        let t = Instant::now();
        let h = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(30));
            false
        });
        assert!(matches!(watch(h, &sh, &sh.mon), End::Stuck));
        assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    }
}
