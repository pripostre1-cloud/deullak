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
//! - 모니터 여러 대를 따로 받겠다고 한 보기(start의 streams)에는 모니터마다 영상 스레드를 하나씩 둔다. 접속에 하나뿐인 것
//!   (순번, 받음 확인, 화질 조절, 커서, 모니터 목록)은 Shared에, 모니터마다 따로인 것(캡처·인코더 스레드, 감시, 사다리, 키 프레임
//!   요청)은 Mon에 있다. 머리는 16바이트: 앞 14바이트는 같고(플래그에 0x80), 15번째는 모니터 번호, 16번째는 그 모니터에서
//!   보낸 순번의 아래 8비트. streams가 없는 보기에는 지금까지와 똑같이 한 대를 14바이트 머리로 보낸다.
//!   잠그는 순서: 커서·목록·자리 → 계획(Plan) → 회선(Link). 잠근 채로 드라이버를 부르지 않는다.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST;

use crate::capture::{Capture, DupSlot, OutputInfo, device_of, frame_texture, outputs};
use crate::convert::Converter;
use crate::cursor::{self, Shapes};
use crate::desktop::DesktopFollower;
use std::collections::{HashSet, VecDeque};
use crate::encode::{Codec, Encoder, Owner, Tail, device_luid};
use crate::nvenc::NvEncoder;
use crate::util::now_ms;
use viewer::lang::Lang;

// 확인 안 된 프레임 수·대기열 제한과 화질 자동 조절 (ratectl.rs)
use crate::ratectl::{FpsCap, MAX_INFLIGHT, RateCtl, Split};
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
/// 두고 간 영상 스레드가 이만큼이면 영상 스레드를 더 만들지 않는다. 모니터가 여러 대면 돌고 있는 것까지 더해 이만큼 (모두
/// 한꺼번에 멈춰도 넘지 않게) — 자리가 모자라면 보내는 모니터를 줄이고, 마지막 한 자리는 마우스가 있는 모니터 몫 (choose)
const MAX_LEFT: usize = 6;
/// 마우스가 이만큼 머물러야 그 모니터로 자리를 옮긴다 (지나가기만 해도 켜고 끄지 않게)
const MOUSE_STAY: Duration = Duration::from_millis(1500);
/// 한 번에 따로 받을 수 있는 모니터 수
const MAX_STREAMS: usize = 16;
/// 받아들이는 모니터 id의 길이 (우리가 알려 주는 것은 16자)
const MAX_ID: usize = 64;
/// 키 프레임 차례를 이만큼까지 쥔다 (인코더가 멈춰도 다른 모니터가 오래 기다리지 않게. 보통은 수십 ms면 나온다)
const KEY_HOLD: Duration = Duration::from_millis(400);
/// 키 프레임 하나를 보내고 다음 모니터의 것까지: 그것이 나가는 데 걸릴 시간, 이 사이로
const KEY_GAP_MIN: Duration = Duration::from_millis(20);
const KEY_GAP_MAX: Duration = Duration::from_millis(300);
/// 여러 대를 보낼 때 인코더를 열기 전에 다른 모니터들을 이만큼까지 기다린다
const ALL_READY: Duration = Duration::from_millis(500);
/// 이만큼 안 물어보면 키 프레임 차례를 기다리는 것이 아니다
const KEY_ASK: Duration = Duration::from_millis(500);
/// 두고 간 영상 스레드 수 (돌아와서 끝나면 준다)
static LEFT: AtomicUsize = AtomicUsize::new(0);
/// 화면 캡처가 이만큼 계속 안 되면 뷰어에 이유를 알린다 (잠금 화면으로 바뀌는 순간 등은 금방 풀린다).
/// 그 뒤로는 이유가 바뀌었을 때만, 적어도 이 간격으로
const CAP_TELL: Duration = Duration::from_secs(3);
const CAP_TELL_AGAIN: Duration = Duration::from_secs(10);
/// 모니터 없이 시작한 호스트가 모니터가 생겼는지 보는 간격
const NONE_LOOK: Duration = Duration::from_secs(2);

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
    /// 따로따로 받을 모니터들 (비어 있으면 monitor 한 대). start마다 새로 적는다 — 없으면 한 대로 돌아간다
    pub streams: Vec<Want>,
}

/// 따로 받겠다고 한 모니터 하나 (start의 streams)
#[derive(Clone, Debug, PartialEq)]
pub struct Want {
    /// 보기가 받은 monitors 목록에서의 번호. 머리와 메시지(m)에 그대로 돌려준다
    pub m: u8,
    /// 모니터의 id (monitors 목록의 것). 있으면 번호 대신 이것으로 찾는다
    pub id: Option<String>,
    /// 이 모니터를 보여 줄 칸의 크기 (화소). 없으면 Settings::fit
    pub fit: Option<(u32, u32)>,
}

/// [가로, 세로] (이상한 값이면 None)
fn fit_of(a: &[serde_json::Value]) -> Option<(u32, u32)> {
    let (w, h) = (a.first().and_then(|v| v.as_u64()).unwrap_or(0), a.get(1).and_then(|v| v.as_u64()).unwrap_or(0));
    ((160..=16384).contains(&w) && (120..=16384).contains(&h)).then_some((w as u32, h as u32))
}

/// start의 streams. 번호가 없거나 겹치는 것은 뺀다. 너무 긴 id는 없는 것으로 본다. MAX_STREAMS개가 차면 나머지는 보지 않는다
fn wants_of<'a>(list: impl IntoIterator<Item = &'a serde_json::Value>) -> Vec<Want> {
    let mut out: Vec<Want> = Vec::new();
    for v in list {
        let Some(m) = v["m"].as_u64().and_then(|m| u8::try_from(m).ok()) else { continue };
        let id = v["id"].as_str().filter(|s| (1..=MAX_ID).contains(&s.len()));
        if out.iter().any(|w| w.m == m || (id.is_some() && w.id.as_deref() == id)) {
            continue;
        }
        out.push(Want { m, id: id.map(String::from), fit: v["fit"].as_array().and_then(|a| fit_of(a)) });
        if out.len() >= MAX_STREAMS {
            break;
        }
    }
    out
}

impl Settings {
    pub fn from_json(m: &serde_json::Value, old: Option<&Settings>) -> Settings {
        let d = old.cloned().unwrap_or(Settings {
            monitor: -1, fps: 60, bitrate_mbps: 20.0, scale: 1.0, codec: "h264".into(), fit: None, streams: vec![],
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
                Some(a) => fit_of(a),
                None => d.fit,
            },
            streams: wants_of(m["streams"].as_array().into_iter().flatten()),
        }
    }

    /// 이 모니터를 맡은 스레드에 줄 설정 (want가 None이면 한 대만 보낼 때 — 그대로)
    fn of(&self, want: Option<&Want>) -> Settings {
        let mut s = self.clone();
        s.streams.clear();
        if let Some(w) = want {
            // 칸의 크기는 바뀔 수 있으므로 처음 요청한 것이 아니라 지금 것
            let fit = self.streams.iter().find(|n| n.m == w.m).and_then(|n| n.fit);
            (s.monitor, s.fit) = (w.m as i32, fit.or(self.fit));
        }
        s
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
    /// 새 설정 (start를 다시 받음). 관리하는 스레드(manage)가 가져가서 모니터들에 나눠 준다
    pending: Mutex<Option<Settings>>,
    wake: Condvar,
    /// 뷰어에 알린 인코더 목록의 번호 (Encoders::get). 달라지면 새 목록을 알린다
    pub codecs_no: AtomicU32,
    /// 뷰어가 프레임을 받은 시각 (순번, 뷰어 쪽 ms) — ack의 "r". 영상 스레드가 가져가서 한 방향 지연을 잰다
    pub ack_times: Mutex<VecDeque<(u32, f64)>>,
    /// 보내는 모니터들 (한 대만 보낼 때는 하나, 요청한 순서)
    mons: Mutex<Vec<Arc<Mon>>>,
    link: Mutex<Link>,
    cur: Mutex<Cur>,
    list: Mutex<List>,
    slots: Mutex<Slots>,
}

/// 모니터 하나를 보내는 데 필요한 값 (세션과 그 모니터의 영상 스레드, 감시 스레드가 같이 본다)
#[derive(Default)]
pub struct Mon {
    /// 안에서 쓰는 번호 (프로그램 전체에서 모니터 요청마다 다름)
    key: u32,
    /// 여러 대를 따로 보낼 때 요청한 것 (한 대만 보낼 때는 None → 14바이트 머리, 메시지에 m 없음)
    want: Option<Want>,
    /// 처음 찾은 장치 (dev_of) — 그 뒤로 목록의 번호가 바뀌어도 같은 모니터를 보낸다
    bound: Mutex<Option<String>>,
    /// 이 모니터에 줄 새 설정
    pending: Mutex<Option<Settings>>,
    /// 이 모니터는 그만 보냄 (보기가 껐거나 보기 방식이 바뀜), 자리가 모자라 잠시 쉼, 여러 번 멈춰서 포기함
    off: AtomicBool,
    pause: AtomicBool,
    dead: AtomicBool,
    /// 이 모니터에서 보낸 프레임 수 (16바이트 머리의 마지막 바이트)
    sent: AtomicU32,
    /// 그만 보낸다고 알린 까닭 (mon_off). 다시 영상 정보(video)를 보내면 지운다
    off_why: Mutex<Option<String>>,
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

impl Mon {
    fn new(want: Option<Want>) -> Mon {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        Mon { key: NEXT.fetch_add(1, Ordering::Relaxed), want, ..Default::default() }
    }

    /// 보기가 붙인 번호 (여러 대를 따로 보낼 때만)
    pub fn m(&self) -> Option<u8> {
        self.want.as_ref().map(|w| w.m)
    }

    /// 접속이 끝났거나 이 모니터를 그만 보냄
    fn over(&self, sh: &Shared) -> bool {
        sh.closed.load(Ordering::Relaxed) || self.off.load(Ordering::Relaxed)
    }

    /// 여러 대를 보낼 때 이 모니터는 그만 보낸다고 알린다. 다시 영상 정보(video)를 보낼 때까지 한 번만
    fn stop(&self, out: &UnboundedSender<Out>, why: &str) {
        let mut w = self.off_why.lock().unwrap();
        if w.is_none() {
            let _ = out.send(mon_off(self.m(), why));
            *w = Some(why.into());
        }
    }

    /// start를 다시 받으면 보기가 상태를 새로 만들 수 있으므로, 꺼져 있는 모니터는 다시 알린다
    fn stop_again(&self, out: &UnboundedSender<Out>) {
        if let Some(why) = &*self.off_why.lock().unwrap() {
            let _ = out.send(mon_off(self.m(), why));
        }
    }
}

/// 보낸 프레임 하나 — 뷰어 확인까지 걸린 시간으로 평소 왕복과 대기열을 잰다
struct Sent {
    seq: u32,
    at: Instant,
    bytes: usize,
    mon: u32,
}

/// 회선 쪽: 한 접속의 모니터들이 같이 쓴다 (화질은 회선 하나로 재고 모니터에 나눈다)
struct Link {
    ctl: RateCtl,
    sent: VecDeque<Sent>,
    /// 뷰어가 받은 시각 (순번, 뷰어 ms) — 보낸 시각(epoch부터 ms)과 빼서 한 방향 지연
    epoch: Instant,
    rx_times: VecDeque<(u32, f64)>,
    /// 대기열 때문에 건너뛴 횟수·가장 늦은 미확인 프레임 (5초마다 로그 — 느린 회선 진단용)
    q_waits: u32,
    q_frames: u32,
    q_age: f64,
    q_t: Instant,
    /// 여러 대를 보낼 때만: 모니터마다의 몫, 키 프레임 차례, 1초 통계 (모니터, 받은 때, 내용)와 마지막으로 보낸 때
    split: Split,
    keys: KeyTurn,
    stats: Vec<(u32, Instant, serde_json::Value)>,
    stat_t: Instant,
}

impl Default for Link {
    fn default() -> Link {
        Link::new(20e6)
    }
}

impl Link {
    fn new(max: f64) -> Link {
        let now = Instant::now();
        Link {
            ctl: RateCtl::new(max), sent: VecDeque::new(), epoch: now, rx_times: VecDeque::new(),
            q_waits: 0, q_frames: 0, q_age: 0.0, q_t: now,
            split: Split::default(), keys: KeyTurn::default(), stats: Vec::new(), stat_t: now,
        }
    }

    /// 설정한 화질이 바뀌면 화질 조절을 처음부터
    fn set_max(&mut self, max: f64) {
        if self.ctl.max != max {
            self.ctl = RateCtl::new(max);
        }
    }

    /// 확인된 프레임을 지우며 잰다 → 가장 오래된 미확인 프레임이 보낸 지 얼마나 됐는지 (ms, 없으면 0)
    fn acks(&mut self, acked: u32, times: &Mutex<VecDeque<(u32, f64)>>) -> f64 {
        self.rx_times.extend(times.lock().unwrap().drain(..));
        while let Some(&Sent { seq: q, at: t, bytes: n, .. }) = self.sent.front() {
            if acked.wrapping_sub(q) < 0x8000_0000 {
                self.sent.pop_front();
                // 뷰어가 받은 시각이 있으면 한 방향 지연 = 받은 시각 - 보낸 시각. 두 시계의 차이는 상수라 화질 조절이 최솟값을
                // 빼서 없앤다. 돌아오는 길(ack)의 흔들림과 이 스레드가 ack를 늦게 보는 것이 빠진다
                while self.rx_times.front().is_some_and(|&(r, _)| (r.wrapping_sub(q) as i32) < 0) {
                    self.rx_times.pop_front();
                }
                let owd = match self.rx_times.front() {
                    Some(&(r, at)) if r == q => {
                        self.rx_times.pop_front();
                        Some(at - t.duration_since(self.epoch).as_secs_f64() * 1000.0)
                    }
                    _ => None,
                };
                self.ctl.on_ack(n, t.elapsed().as_secs_f64() * 1000.0, owd);
            } else {
                break;
            }
        }
        while self.rx_times.len() > 256 {
            self.rx_times.pop_front();
        }
        self.sent.front().map(|s| s.at.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0)
    }

    /// 보냄
    fn on_sent(&mut self, seq: u32, bytes: usize, mon: u32) {
        self.sent.push_back(Sent { seq, at: Instant::now(), bytes, mon });
        self.ctl.on_sent(bytes);
        self.q_frames += 1;
        if self.sent.len() > 64 * self.split.len().max(1) {
            self.sent.pop_front(); // (확인이 오지 않는 경우 대비)
        }
    }

    /// 이 모니터가 보낸 것 가운데 아직 확인 안 된 수
    fn unacked(&self, mon: u32) -> u32 {
        self.sent.iter().filter(|s| s.mon == mon).count() as u32
    }

    /// 이 모니터가 쓸 화질과 그 최대값 (bps). 한 대만 보내면 전부
    fn rate(&mut self, mon: u32) -> (f64, f64) {
        match self.split.share(mon, Instant::now()) {
            Some(k) => (self.ctl.rate * k, self.ctl.max * k),
            None => (self.ctl.rate, self.ctl.max),
        }
    }

    /// 모니터 하나의 1초 통계를 모은다. 1초마다 모두 합친 것을 돌려준다: fps·enc·pmax·encmax는 가장 큰 값, stall은 합,
    /// rate는 회선 전체의 화질(모니터마다의 값을 더한 것보다 작을 수 있다 — Split), streams에 모니터마다의 값
    fn stat(&mut self, mon: u32, st: serde_json::Value, now: Instant) -> Option<serde_json::Value> {
        self.stats.retain(|s| s.0 != mon && now - s.1 < Duration::from_millis(2500));
        self.stats.push((mon, now, st));
        if now - self.stat_t < Duration::from_millis(950) {
            return None;
        }
        self.stat_t = now;
        self.stats.sort_by_key(|s| s.2["m"].as_u64());
        let mut all = self.stats[0].2.clone();
        for (_, _, s) in &self.stats[1..] {
            for k in ["fps", "enc", "pmax", "encmax"] {
                all[k] = json!(all[k].as_f64().unwrap_or(0.0).max(s[k].as_f64().unwrap_or(0.0)));
            }
            all["stall"] = json!(all["stall"].as_u64().unwrap_or(0) + s["stall"].as_u64().unwrap_or(0));
            if let Some(c) = s["cap"].as_u64() {
                all["cap"] = json!(all["cap"].as_u64().map_or(c, |a| a.min(c)));
            }
        }
        let each = self.stats.iter().map(|(_, _, s)| {
            let mut o = json!({"m": s["m"], "fps": s["fps"], "enc": s["enc"], "stall": s["stall"], "rate": s["rate"],
                               "pmax": s["pmax"], "encmax": s["encmax"]});
            if !s["cap"].is_null() {
                o["cap"] = s["cap"].clone();
            }
            o
        });
        all["streams"] = each.collect();
        all["rate"] = json!((self.ctl.rate / 1e5).round() / 10.0);
        all.as_object_mut().unwrap().remove("m");
        Some(all)
    }
}

/// 키 프레임 차례: 모니터가 여러 대면 큰 키 프레임이 한꺼번에 나가 회선이 막히지 않게 하나씩 엇갈리게 보낸다
#[derive(Default)]
struct KeyTurn {
    /// 차례인 모니터, 언제까지, 이미 보내고 그것이 나가기를 기다리는 중인지
    now: Option<(u32, Instant, bool)>,
    /// 기다리는 모니터와 마지막으로 물어본 때 (먼저 온 순서)
    wait: Vec<(u32, Instant)>,
}

impl KeyTurn {
    /// 지금 키 프레임을 만들어도 되면 true
    fn claim(&mut self, mon: u32, now: Instant) -> bool {
        self.wait.retain(|w| now - w.1 < KEY_ASK);
        let ok = match self.now {
            Some((who, until, sent)) if now < until => who == mon && (!sent || self.wait.is_empty()),
            _ => self.wait.first().is_none_or(|w| w.0 == mon),
        };
        if !ok {
            match self.wait.iter_mut().find(|w| w.0 == mon) {
                Some(w) => w.1 = now,
                None => self.wait.push((mon, now)),
            }
            return false;
        }
        self.wait.retain(|w| w.0 != mon);
        // 차례를 쥔 채로 다시 물어봐도(인코더가 아직 못 냄) 쥐는 시간은 늘지 않는다
        if !matches!(self.now, Some((who, until, false)) if who == mon && now < until) {
            self.now = Some((mon, now + KEY_HOLD, false));
        }
        true
    }

    /// 키 프레임을 보냄 (bytes, 회선 속도 rate) 또는 만들지 못함 (None)
    fn done(&mut self, mon: u32, sent: Option<(usize, f64)>, now: Instant) {
        if self.now.is_none_or(|n| n.0 != mon) {
            return; // 쥐는 시간이 지나 다른 모니터 차례
        }
        self.now = sent.map(|(bytes, rate)| {
            let gap = Duration::from_secs_f64((bytes as f64 * 8.0 / rate.max(1.0)).min(10.0)).clamp(KEY_GAP_MIN, KEY_GAP_MAX);
            (mon, now + gap, true)
        });
    }
}

/// 뷰어에 알린 커서. 여러 대를 보낼 때는 커서가 있는 모니터의 스레드만 알린다
#[derive(Default)]
struct Cur {
    /// (모니터, x, y, 보이는지, 핸들)
    last: Option<(u32, f64, f64, bool, isize)>,
    /// 모양을 보낸 커서들
    shapes: HashSet<isize>,
}

/// 모니터 목록 (여러 대면 스레드마다 따로 보므로, 먼저 본 옛 목록이 나중에 덮어쓰지 않게 번호를 매긴다)
#[derive(Default)]
struct List {
    next: u32,
    seen: u32,
    /// 여러 대를 보낼 때: 마지막으로 본 것과 뷰어에 알린 것
    mons: Vec<OutputInfo>,
    told: Option<String>,
    /// 모니터가 하나도 없게 된 때, 그것을 뷰어에 알렸는지 (no_display), 알린 뒤에 돌아왔는지
    none: Option<Instant>,
    none_told: bool,
    came: bool,
    /// 돌아온 것을 monitors로 알린 모니터들 (manage가 가져가서 인코더 목록을 알린다)
    back: Option<Vec<OutputInfo>>,
}

impl List {
    /// 이 목록을 뷰어에 알렸음
    fn sent(&mut self, mons: &[OutputInfo]) {
        if !mons.is_empty() && std::mem::take(&mut self.came) {
            self.back = Some(mons.to_vec());
        }
    }
}

/// 모니터를 알아보는 값: id, 없으면 장치 이름
fn dev_of(o: &OutputInfo) -> &str {
    o.id.as_deref().unwrap_or(&o.name)
}

/// 요청한 모니터가 목록의 몇 번째인지. bound: 이미 보내던 장치 (있으면 이것으로만 — 번호가 바뀌었을 수 있다)
fn find(list: &[OutputInfo], want: &Want, bound: Option<&str>) -> Option<usize> {
    match (bound, &want.id) {
        (Some(b), _) => list.iter().position(|o| dev_of(o) == b),
        (None, Some(id)) => list.iter().position(|o| o.id.as_ref() == Some(id)),
        (None, None) => Some(want.m as usize).filter(|&i| i < list.len()),
    }
}

/// 이 접속에서 모니터마다 영상 스레드가 멈춘 횟수. 요청(번호, id)이 아니라 실제 장치로 센다 → 껐다 켜거나 번호·id를 바꿔 다시
/// 요청해도 이어지고, 요청을 아무리 바꿔도 이 PC의 모니터 수보다 늘지 않는다 (장치를 아직 모를 때만 번호로, 많아야 256개)
#[derive(Default)]
struct Stalls(Mutex<std::collections::HashMap<String, u32>>);

impl Stalls {
    /// 무엇으로 셀지. 한 대만 보낼 때는 어느 모니터든 하나로
    fn key(sh: &Shared, mon: &Mon) -> String {
        let Some(want) = &mon.want else { return String::new() };
        let bound = mon.bound.lock().unwrap().clone();
        bound.unwrap_or_else(|| {
            let l = sh.list.lock().unwrap();
            find(&l.mons, want, None).map_or_else(|| format!("#{}", want.m), |i| dev_of(&l.mons[i]).to_string())
        })
    }

    fn times(&self, key: &str) -> u32 {
        self.0.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    /// 또 멈춤 → 모두 몇 번째인지. before: 장치를 알기 전부터 센 것 (장치를 알게 되면 거기에 이어서 센다)
    fn add(&self, key: String, before: u32) -> u32 {
        let mut all = self.0.lock().unwrap();
        let n = all.entry(key).or_default();
        *n = before.max(*n) + 1;
        *n
    }
}

/// 영상 스레드 자리 (여러 대를 보낼 때 모두 멈춰도 두고 간 스레드가 MAX_LEFT를 넘지 않게)
#[derive(Default)]
struct Slots {
    /// 영상 스레드가 돌고 있는 모니터 (Mon::key)
    live: Vec<u32>,
    /// 마우스가 있는 모니터, 마우스가 새로 간 모니터와 그때
    mouse: Option<u32>,
    moved: Option<(u32, Instant)>,
}

/// 어느 모니터를 보낼지: 마우스가 있는 모니터 먼저, 그다음 이미 돌고 있는 것, 그다음 요청한 순서로 남은 자리만큼.
/// on: 돌고 있는지, mouse: 마우스가 있는 것, left: 두고 간 스레드 수. 마우스가 있는 모니터가 잘 돌고 있으면 자리가 없어도 그대로 둔다
fn choose(on: &[bool], mouse: usize, left: usize) -> Vec<bool> {
    let mut room = MAX_LEFT.saturating_sub(left);
    let mut pick = vec![false; on.len()];
    let rest = |live: bool| (0..on.len()).filter(move |&i| i != mouse && on[i] == live);
    for i in std::iter::once(mouse).filter(|&i| i < on.len()).chain(rest(true)).chain(rest(false)) {
        pick[i] = room > 0 || (i == mouse && on[i]);
        room = room.saturating_sub(1);
    }
    pick
}

impl Slots {
    /// 이 모니터들 가운데 보낼 것
    fn pick(&self, mons: &[u32], left: usize) -> Vec<bool> {
        let on: Vec<bool> = mons.iter().map(|k| self.live.contains(k)).collect();
        let mouse = mons.iter().position(|k| Some(*k) == self.mouse).unwrap_or(0);
        // 꺼지는 중인 모니터의 스레드도 자리를 차지한다
        let ending = self.live.iter().filter(|k| !mons.contains(k)).count();
        choose(&on, mouse, left + ending)
    }

    /// 마우스가 있는 모니터 (MOUSE_STAY 넘게 머물러야 바뀐다)
    fn mouse_at(&mut self, mon: Option<u32>, now: Instant) {
        let Some(k) = mon.filter(|k| Some(*k) != self.mouse) else {
            self.moved = None;
            return;
        };
        match self.moved {
            Some((m, since)) if m == k => {
                if now - since >= MOUSE_STAY {
                    (self.mouse, self.moved) = (Some(k), None);
                }
            }
            _ => self.moved = Some((k, now)),
        }
    }
}

impl Shared {
    /// 새 설정 (start를 다시 받음)
    pub fn set(&self, s: Settings) {
        *self.pending.lock().unwrap() = Some(s);
        self.wake.notify_all();
    }

    /// 요청한 모니터 (m: 메시지의 번호). 한 대만 보낼 때는 번호를 보지 않는다. 번호가 없으면 첫 모니터, 모르는 번호면 None
    pub fn mon(&self, m: &serde_json::Value) -> Option<Arc<Mon>> {
        let mons = self.mons.lock().unwrap();
        let first = mons.first()?;
        if first.want.is_none() || m.is_null() {
            return Some(first.clone());
        }
        mons.iter().find(|x| x.m().map(u64::from) == m.as_u64()).cloned()
    }

    /// 키 프레임을 요청한다 (번호가 없으면 모두)
    pub fn want_key(&self, m: &serde_json::Value) {
        if m.is_null() {
            self.mons.lock().unwrap().iter().for_each(|x| x.want_key.store(true, Ordering::Relaxed));
        } else if let Some(x) = self.mon(m) {
            x.want_key.store(true, Ordering::Relaxed);
        }
    }

    /// 회선 재기와 커서를 처음부터 (영상 스레드를 새로 만들거나 보기 방식이 바뀔 때)
    fn restart(&self, bitrate_mbps: f64) {
        *self.link.lock().unwrap() = Link::new(bitrate_mbps * 1e6);
        *self.cur.lock().unwrap() = Cur::default();
    }

    /// 보내는 모니터들 (포기한 것은 빼고)
    fn sending(&self) -> Vec<Arc<Mon>> {
        self.mons.lock().unwrap().iter().filter(|m| !m.dead.load(Ordering::Relaxed)).cloned().collect()
    }

    /// 영상 스레드를 만들 자리를 잡는다. 자리가 없으면 false
    fn enter(&self, mon: &Mon, left: &AtomicUsize) -> bool {
        let keys: Vec<u32> = self.sending().iter().map(|m| m.key).collect();
        let mut sl = self.slots.lock().unwrap();
        let n = left.load(Ordering::SeqCst);
        let ok = n + sl.live.len() < MAX_LEFT && keys.iter().zip(sl.pick(&keys, n)).any(|(k, ok)| ok && *k == mon.key);
        if ok {
            sl.live.push(mon.key);
        }
        ok
    }

    /// 자리를 내놓는다. f는 자리를 내놓는 것과 한꺼번에 할 일 (두고 간 스레드 세기)
    fn leave<T>(&self, mon: &Mon, f: impl FnOnce() -> T) -> T {
        let mut sl = self.slots.lock().unwrap();
        sl.live.retain(|k| *k != mon.key);
        f()
    }

    /// 자리가 모자라면 보내는 모니터를 줄인다 (마우스가 있는 모니터부터 남긴다)
    fn balance<G: Gpu>(&self, gpu: &G) {
        let mons = self.sending();
        let left = gpu.left().load(Ordering::SeqCst);
        if left + mons.len() <= MAX_LEFT {
            return;
        }
        let (x, y, ..) = gpu.cursor();
        let at = {
            let l = self.list.lock().unwrap();
            mons.iter().find(|m| {
                let i = m.want.as_ref().and_then(|w| find(&l.mons, w, m.bound.lock().unwrap().as_deref()));
                i.is_some_and(|i| {
                    let r = l.mons[i].rect;
                    (r.left..r.right).contains(&x) && (r.top..r.bottom).contains(&y)
                })
            })
        };
        let keys: Vec<u32> = mons.iter().map(|m| m.key).collect();
        let mut sl = self.slots.lock().unwrap();
        sl.mouse_at(at.map(|m| m.key), Instant::now());
        for (m, ok) in mons.iter().zip(sl.pick(&keys, left)) {
            if !ok && sl.live.contains(&m.key) {
                m.pause.store(true, Ordering::Relaxed);
            }
        }
    }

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
#[derive(Clone, Debug, Default, PartialEq)]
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

    fn is_empty(&self) -> bool {
        self.h264.is_empty() && self.hevc.is_empty() && self.av1.is_empty()
    }

    /// 뷰어에 알리는 모양 (auth_ok와 codecs 메시지의 codecs)
    pub fn to_json(&self) -> serde_json::Value {
        let one = |names: &[String]| json!({"encoders": names, "hw": names.iter().any(|n| n != crate::swenc::NAME)});
        json!({"h264": one(&self.h264), "hevc": one(&self.hevc), "av1": one(&self.av1)})
    }
}

/// 인코더를 살핀 결과
#[derive(Clone, Debug, Default)]
pub(crate) struct Probed {
    pub codecs: Codecs,
    /// 어느 그래픽카드에서 살폈는지 (LUID). 모니터가 없어서 못 살폈으면 None
    pub card: Option<u64>,
}

/// 이 PC에서 열리는 인코더 목록. 호스트에 하나를 접속들이 같이 본다.
/// 어느 그래픽카드인지는 모니터를 보고 정하므로, 모니터 없이 시작했으면 모니터가 생긴 뒤에 채운다
#[derive(Default)]
pub struct Encoders {
    now: Mutex<Probed>,
    /// 목록의 번호 (다시 살필 때마다 1씩)
    no: AtomicU32,
    /// 지금 살피는 스레드가 있음 (드라이버가 멈춰도 하나보다 늘지 않게)
    busy: AtomicBool,
}

impl From<Codecs> for Arc<Encoders> {
    fn from(codecs: Codecs) -> Self {
        Arc::new(Encoders { now: Mutex::new(Probed { codecs, card: None }), ..Default::default() })
    }
}

impl Encoders {
    /// 호스트가 시작할 때 한 번. 모니터가 하나도 없으면 생길 때까지 지켜보는 스레드를 둔다 (모니터가 있으면 두지 않는다)
    pub fn open() -> Arc<Encoders> {
        #[cfg(feature = "test-gpu")]
        if crate::testgpu::on() {
            return Encoders::open_on(Arc::new(crate::testgpu::Fake), NONE_LOOK);
        }
        Encoders::open_on(Arc::new(Real), NONE_LOOK)
    }

    fn open_on<G: Gpu>(gpu: Arc<G>, every: Duration) -> Arc<Encoders> {
        let first = gpu.probe();
        let none = first.card.is_none();
        let me = Arc::new(Encoders { now: Mutex::new(first), ..Default::default() });
        if none {
            info!("모니터가 없어 인코더를 확인하지 못함 — 모니터가 생기면 확인");
            let (me, spawn) = (me.clone(), std::thread::Builder::new().name("encoders-wait".into()));
            let _ = spawn.spawn(move || me.wait(&*gpu, every));
        }
        me
    }

    /// 목록과 그 번호
    pub fn get(&self) -> (Codecs, u32) {
        let now = self.now.lock().unwrap();
        (now.codecs.clone(), self.no.load(Ordering::SeqCst))
    }

    /// 모니터가 생길 때까지 지켜보다가 살핀다. 살피지 못하면 점점 드물게 다시
    fn wait<G: Gpu>(&self, gpu: &G, every: Duration) {
        let mut wait = every;
        let empty = || self.now.lock().unwrap().codecs.is_empty();
        while empty() {
            std::thread::sleep(wait);
            // 그사이 접속이 먼저 살폈을 수 있다
            if !empty() {
                return;
            }
            if gpu.outputs().is_ok_and(|l| !l.is_empty()) {
                self.look(gpu);
                wait = (wait * 2).min(RETRY_MAX);
            } else {
                wait = every;
            }
        }
    }

    /// 이 모니터들로는 다시 살펴야 하는지: 아직 못 살폈거나 다른 그래픽카드
    fn stale(&self, mons: &[OutputInfo]) -> bool {
        let now = self.now.lock().unwrap();
        now.codecs.is_empty() || main_of(mons).is_some_and(|o| now.card != Some(card_of(o)))
    }

    /// 다시 살핀다 (1초쯤 걸리고, 드라이버가 멈추면 돌아오지 않는다). 이미 살피는 중이면 아무것도 하지 않는다
    fn look<G: Gpu>(&self, gpu: &G) {
        if self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let new = gpu.probe();
        info!("인코더 다시 확인: H.264 {:?} / H.265 {:?} / AV1 {:?}", new.codecs.h264, new.codecs.hevc, new.codecs.av1);
        {
            let mut now = self.now.lock().unwrap();
            if !new.codecs.is_empty() {
                *now = new;
            }
            self.no.fetch_add(1, Ordering::SeqCst);
        }
        self.busy.store(false, Ordering::SeqCst);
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
    // 여러 모니터가 한꺼번에 멈춘 것은 한 번으로 센다 (한 번의 드라이버 문제로 그래픽카드 인코더를 모두 끊지 않게)
    let n = crate::encode::incidents(&LEFT);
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
    /// 지금 모니터들로 인코더를 살핀다 (probe_on)
    fn probe(&self) -> Probed;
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
    fn probe(&self) -> Probed {
        probe_on(&outputs().unwrap_or_default())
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

/// 뷰어에 잠깐 띄울 말 (ms: 띄워 둘 시간 — 예전 뷰어는 모르고 짧게 띄운다, m: 여러 대를 보낼 때 어느 모니터 일인지)
fn notice(msg: &str, ms: u32, m: Option<u8>) -> Out {
    let mut v = json!({"t": "error", "msg": msg, "ms": ms});
    if let Some(m) = m {
        v["m"] = json!(m);
    }
    Out::Json(v.to_string())
}

const NO_MONITOR: &str = "모니터가 없음";

/// 화면을 가져오지 못하는 이유 (CAP_TELL이 지나도 안 될 때)
fn no_screen(lang: Lang, why: &str) -> String {
    let text = lang.pick(
        "원격 PC의 화면을 가져오지 못하고 있습니다 (잠금 화면·관리자 확인 창이거나 그래픽 드라이버 문제)",
        "Can't get the remote PC's screen (lock screen, an admin prompt, or a graphics driver problem)",
    );
    let why = if why == NO_MONITOR { lang.pick(NO_MONITOR, "No monitor") } else { why };
    format!("{text}\n{why}")
}

/// 여러 대를 보낼 때 모니터 하나를 그만 보냄. 보기는 그 모니터의 video가 다시 오면 켜진 것으로 본다
fn mon_off(m: Option<u8>, why: &str) -> Out {
    Out::Json(json!({"t": "mon_off", "m": m, "msg": why}).to_string())
}

/// 지금 붙어 있는 모니터 수 (알 수 없으면 None)
pub fn monitor_count() -> Option<usize> {
    #[cfg(feature = "test-gpu")]
    if crate::testgpu::on() {
        return crate::testgpu::Fake.outputs().ok().map(|l| l.len());
    }
    outputs().ok().map(|l| l.len())
}

/// 주 모니터 (없으면 첫 모니터)
fn main_of(list: &[OutputInfo]) -> Option<&OutputInfo> {
    list.iter().find(|o| o.primary).or(list.first())
}

/// 이 모니터가 붙은 그래픽카드 (LUID — encode::device_luid와 같은 값)
fn card_of(o: &OutputInfo) -> u64 {
    ((o.luid.HighPart as u32 as u64) << 32) | o.luid.LowPart as u64
}

/// 지금 이 PC의 모니터로 인코더를 살핀다
pub fn probe() -> Codecs {
    Real.probe().codecs
}

/// 코덱별로 주 모니터 그래픽카드에서 열리는 인코더.
/// 화면은 캡처하지 않는다 — 잠금 화면이나 화면 보호기가 떠 있을 때 시작해도 목록이 비지 않게
pub(crate) fn probe_on(list: &[OutputInfo]) -> Probed {
    let Some(info) = main_of(list) else { return Probed::default() };
    Probed { codecs: probe_card(info), card: Some(card_of(info)) }
}

fn probe_card(info: &OutputInfo) -> Codecs {
    let mut out = Codecs::default();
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
        .map(|(i, o)| {
            let mut v = json!({
                "index": i, "name": o.name, "left": o.rect.left, "top": o.rect.top,
                "width": o.rect.right - o.rect.left, "height": o.rect.bottom - o.rect.top, "primary": o.primary,
            });
            // 알 수 없으면 넣지 않는다 (보기 쪽은 이름으로 알아본다)
            if let Some(id) = &o.id {
                v["id"] = json!(id);
            }
            v
        })
        .collect::<Vec<_>>())
}

fn even(v: f64) -> u32 {
    ((v.round() as u32) / 2 * 2).max(16)
}

/// 16바이트 머리라는 표시 (플래그)
pub(crate) const MULTI: u8 = 0x80;

/// 영상 패킷: 머리 14바이트(종류, 1=키 프레임, 순번, 캡처 시각) + 내용.
/// mon(모니터 번호, 그 모니터에서 보낸 순번의 아래 8비트)이 있으면 머리는 16바이트
pub(crate) fn packet(kind: u8, key: bool, seq: u32, cap_ms: f64, mon: Option<(u8, u8)>, data: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(16 + data.len());
    pkt.push(kind);
    pkt.push(key as u8 | if mon.is_some() { MULTI } else { 0 });
    pkt.extend_from_slice(&seq.to_le_bytes());
    pkt.extend_from_slice(&cap_ms.to_le_bytes());
    if let Some((m, n)) = mon {
        pkt.extend_from_slice(&[m, n]);
    }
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
    /// 이 모니터가 붙은 그래픽카드 (LUID)
    card: Option<u64>,
}

impl Plan {
    fn new(mut s: Settings, codecs: &Codecs) -> Plan {
        if codecs.get(&s.codec).is_empty() {
            s.codec = "h264".into();
        }
        Plan { lad: Ladder::new(&s.codec, s.fps), s, hw: None, card: None }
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
        !self.mon.over(self.sh) && self.mon.turn.load(Ordering::SeqCst) == self.n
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

    /// 뷰어에 잠깐 띄울 말
    fn tell(&self, msg: &str, ms: u32) -> bool {
        self.send(notice(msg, ms, self.mon.m()))
    }

    /// 이 모니터는 그만 보낸다고 알린다 (여러 대를 보낼 때)
    fn stop(&self, why: &str) {
        if let Some(_p) = self.plan() {
            self.mon.stop(self.out, why);
        }
    }

    /// 영상 정보. 여러 대면 보기는 이것이 오면 그 모니터가 켜진 것으로 본다
    fn video(&self, v: serde_json::Value) -> bool {
        let Some(_p) = self.plan() else { return false };
        let mut why = self.mon.off_why.lock().unwrap();
        *why = None;
        self.out.send(Out::Json(v.to_string())).is_ok()
    }

    /// 영상 한 장. 순번을 매기는 것과 보내는 것을 한 잠금 안에서 한다 (모니터마다 스레드가 따로라 순서가 뒤바뀔 수 있다)
    /// fps: 지금 목표 (얼마나 자주 바뀌는 화면인지 잴 때)
    fn frame(&self, kind: u8, key: bool, cap_ms: f64, data: &[u8], fps: u32) -> bool {
        let mut pkt = packet(kind, key, 0, cap_ms, self.mon.m().map(|m| (m, 0)), data);
        let Some(_p) = self.plan() else { return false };
        let mut link = self.sh.link.lock().unwrap();
        let seq = self.sh.produced.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        pkt[2..6].copy_from_slice(&seq.to_le_bytes());
        if self.mon.m().is_some() {
            pkt[15] = self.mon.sent.fetch_add(1, Ordering::Relaxed).wrapping_add(1) as u8;
        }
        if self.out.send(Out::Bin(pkt)).is_err() {
            return false;
        }
        link.on_sent(seq, data.len(), self.mon.key);
        link.split.on_frame(self.mon.key, fps, Instant::now());
        true
    }

    /// 모니터 목록을 새로 본다. 여러 대를 보낼 때는 바뀌었으면 뷰어에 알린다 (한 대일 때는 부른 쪽이)
    fn look<G: Gpu>(&self, gpu: &G) -> windows::core::Result<Vec<OutputInfo>> {
        let ticket = {
            let mut l = self.sh.list.lock().unwrap();
            l.next += 1;
            l.next
        };
        let new = gpu.outputs()?;
        let mut l = self.sh.list.lock().unwrap();
        if ticket > l.seen {
            l.seen = ticket;
            self.none(&mut l, new.is_empty());
            if self.mon.want.is_some() {
                let text = json!({"t": "monitors", "list": monitors_json(&new)}).to_string();
                if l.told.as_ref() != Some(&text) && self.send(Out::Json(text.clone())) {
                    l.told = Some(text);
                }
                l.sent(&new);
                l.mons = new.clone();
            }
        }
        Ok(new)
    }

    /// 모니터가 하나도 없는 채로 이어지면 접속에 한 번 알린다 (no_display). 잠깐 빈 것은 말고
    fn none(&self, l: &mut List, none: bool) {
        if !none {
            l.none = None;
            l.came |= std::mem::take(&mut l.none_told);
            return;
        }
        if l.none.get_or_insert_with(Instant::now).elapsed() < CAP_TELL || l.none_told {
            return;
        }
        // no_display를 모르는 예전 뷰어에게는 지금까지의 알림으로 (아는 뷰어는 뒤이어 온 no_display를 보고 이 알림을 지운다)
        if self.mon.want.is_none() {
            self.tell(&no_screen(lang_of(self.sh), NO_MONITOR), 15000);
        }
        l.none_told = self.json(json!({"t": "no_display"}));
    }

    /// 한 대만 보낼 때: 목록이 마지막으로 알린 것(told)과 다르면 알린다 (모니터가 잠깐 하나도 없는 순간은 말고).
    /// 하나도 없다고 알린 뒤에 돌아왔으면 그대로여도 알린다
    fn tell_list(&self, mons: &[OutputInfo], told: &mut serde_json::Value) {
        let list = monitors_json(mons);
        let mut l = self.sh.list.lock().unwrap();
        if !mons.is_empty() && (list != *told || l.came) {
            self.json(json!({"t": "monitors", "list": list}));
            *told = list;
        }
        l.sent(mons);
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
                Ok(true) if !mon.over(sh) => End::Again,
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
        if mon.over(sh) {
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
    let _ = out.send(notice(msg, 15000, None));
    while !sh.closed.load(Ordering::Relaxed) && !again() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 여러 대를 보낼 때 한 모니터만 쉰다고 알리고(mon_off), 다시 보낼 수 있을 때까지(again) 기다린다. forever: 다시 해 보지 않음
fn stand_by(sh: &Shared, mon: &Mon, out: &UnboundedSender<Out>, forever: bool, again: impl Fn() -> bool) {
    let msg = lang_of(sh);
    let msg = if forever {
        msg.pick(
            "이 모니터는 그래픽 드라이버가 응답하지 않아 보낼 수 없습니다. 원격 PC를 다시 시작해 보세요.",
            "This monitor can't be sent because the graphics driver isn't responding. Try restarting the remote PC.",
        )
    } else {
        msg.pick(
            "그래픽 드라이버 문제로 이 모니터는 잠시 쉽니다 (마우스가 있는 모니터를 먼저 보냅니다).",
            "This monitor is paused because of a graphics driver problem (the monitor with the mouse comes first).",
        )
    };
    if !mon.over(sh) {
        mon.stop(out, msg);
    }
    while !mon.over(sh) && !again() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 영상 스레드를 시작한다 (세션이 끝나면 shared.closed로 멈춤 — 드라이버가 멈춰 있어도 몇 초 안에 끝난다)
pub fn spawn(first: Settings, shared: Arc<Shared>, out: UnboundedSender<Out>,
             codecs: impl Into<Arc<Encoders>>) -> std::thread::JoinHandle<()> {
    let codecs = codecs.into();
    #[cfg(feature = "test-gpu")]
    if crate::testgpu::on() {
        return spawn_on(Arc::new(crate::testgpu::Fake), first, shared, out, codecs);
    }
    spawn_on(Arc::new(Real), first, shared, out, codecs)
}

fn spawn_on<G: Gpu>(gpu: Arc<G>, first: Settings, shared: Arc<Shared>, out: UnboundedSender<Out>,
                    codecs: Arc<Encoders>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("stream".into())
        .spawn(move || {
            manage(&gpu, first, &shared, &out, &codecs);
            info!("영상 스레드 끝");
        })
        .expect("stream thread")
}

/// 요청한 모니터마다 맡을 스레드(guard)를 두고, 설정이 바뀌면 나눠 주거나 켜고 끈다. 접속이 끝나면 모두 끝날 때까지 기다린다.
/// 이 스레드는 드라이버를 부르지 않는다 (멈추면 접속을 정리할 수 없으므로)
fn manage<G: Gpu>(gpu: &Arc<G>, first: Settings, shared: &Arc<Shared>, out: &UnboundedSender<Out>, codecs: &Arc<Encoders>) {
    let mut now = first;
    // 돌고 있는 모니터: 그 모니터, 마지막으로 준 설정, 맡은 스레드
    let mut runs: Vec<(Arc<Mon>, Settings, std::thread::JoinHandle<()>)> = Vec::new();
    let mut ending: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let stalls = Arc::new(Stalls::default());
    let mut new = true;
    let mut multi = false;
    while !shared.closed.load(Ordering::Relaxed) {
        if std::mem::take(&mut new) {
            // 그대로 있는 모니터에는 새 설정을 주고, 없어진 것은 끈다
            let list = shared.list.lock().unwrap().mons.clone();
            let stays = |mon: &Mon| match &mon.want {
                None => now.streams.is_empty(),
                Some(w) => {
                    // id 없이 번호로 요청했으면 그 번호가 아직 같은 모니터인지
                    let bound = mon.bound.lock().unwrap().clone();
                    now.streams.iter().any(|n| n.m == w.m && n.id == w.id)
                        && (w.id.is_some() || bound.is_none() || find(&list, w, None) == find(&list, w, bound.as_deref()))
                }
            };
            // 여러 대를 보낼 때는 바뀐 모니터에만 (한 대면 예전처럼 늘). 모니터가 늘거나 줄거나 다른 것으로 바뀌면 몫이 바뀌므로 모두 새로 연다
            let same_set = multi && runs.len() == now.streams.len() && runs.iter().all(|r| stays(&r.0));
            for (mon, old, h) in std::mem::take(&mut runs) {
                if stays(&mon) {
                    mon.stop_again(out);
                    let s = now.of(mon.want.as_ref());
                    if !same_set || s != old {
                        *mon.pending.lock().unwrap() = Some(s.clone());
                    }
                    runs.push((mon, s, h));
                } else {
                    mon.off.store(true, Ordering::Relaxed);
                    ending.push(h);
                }
            }
            // 꺼지는 것은 입력·키 프레임 요청에서도 뺀다
            shared.mons.lock().unwrap().retain(|m| !m.off.load(Ordering::Relaxed));
        }
        // 새로 켤 모니터는 꺼지는 것이 다 끝난 뒤에 (한 프로그램은 같은 모니터를 한 번만 캡처할 수 있다)
        ending.retain(|h| !h.is_finished());
        let want: Vec<Option<Want>> = match now.streams.is_empty() {
            true => vec![None],
            false => now.streams.iter().cloned().map(Some).collect(),
        };
        let same = |a: &Option<Want>, b: &Option<Want>| a.as_ref().map(|w| (w.m, &w.id)) == b.as_ref().map(|w| (w.m, &w.id));
        if ending.is_empty() && runs.len() < want.len() {
            if !now.streams.is_empty() && !multi {
                shared.restart(now.bitrate_mbps); // (한 대일 때는 영상 스레드가 시작할 때마다 한다)
            }
            multi = !now.streams.is_empty();
            let (mut all, mut start) = (Vec::new(), Vec::new());
            for w in want {
                match runs.iter().position(|r| same(&r.0.want, &w)) {
                    Some(i) => all.push(runs[i].0.clone()),
                    None => {
                        let mon = Arc::new(Mon::new(w));
                        all.push(mon.clone());
                        start.push(mon);
                    }
                }
            }
            *shared.mons.lock().unwrap() = all;
            for mon in start {
                let given = now.of(mon.want.as_ref());
                let (gpu, s, sh, m, out, codecs) = (gpu.clone(), given.clone(), shared.clone(), mon.clone(), out.clone(), codecs.clone());
                let stalls = stalls.clone();
                let h = std::thread::Builder::new()
                    .name("stream-guard".into())
                    .spawn(move || guard(&gpu, s, &sh, &m, &out, &codecs, &stalls))
                    .expect("stream guard thread");
                runs.push((mon, given, h));
            }
        }
        if multi {
            shared.balance(&**gpu);
        }
        tell_codecs(gpu, shared, out, codecs);
        let p = shared.pending.lock().unwrap();
        if let Some(s) = shared.wake.wait_timeout_while(p, WATCH, |p| p.is_none()).unwrap().0.take() {
            (now, new) = (s, true);
        }
    }
    for h in runs.into_iter().map(|r| r.2).chain(ending) {
        let _ = h.join();
    }
}

/// 인코더 목록이 로그인할 때와 달라졌으면 알린다. 모니터가 하나도 없다가 돌아왔으면 (monitors 다음에) 그대로여도 알리고,
/// 필요하면 다른 스레드에서 다시 살핀다 (영상은 기다리지 않는다)
fn tell_codecs<G: Gpu>(gpu: &Arc<G>, shared: &Shared, out: &UnboundedSender<Out>, codecs: &Arc<Encoders>) {
    let back = shared.list.lock().unwrap().back.take();
    let mut tell = false;
    if let Some(mons) = back {
        if codecs.stale(&mons) {
            let (gpu, codecs) = (gpu.clone(), codecs.clone());
            let _ = std::thread::Builder::new().name("encoders".into()).spawn(move || codecs.look(&*gpu));
        } else {
            tell = true;
        }
    }
    if tell || codecs.no.load(Ordering::SeqCst) != shared.codecs_no.load(Ordering::Relaxed) {
        let (list, no) = codecs.get();
        shared.codecs_no.store(no, Ordering::Relaxed);
        if !list.is_empty() {
            let _ = out.send(Out::Json(json!({"t": "codecs", "codecs": list.to_json()}).to_string()));
        }
    }
}

/// 모니터 하나를 맡는다: 영상 스레드를 만들어 지켜보고, 드라이버 안에서 멈추면 두고 새 스레드에서 다른 방법으로 이어 간다.
/// 접속이 끝나거나 그 모니터를 끄면 돌아온다 (드라이버가 멈춰 있어도 몇 초 안에). stalls: 이 접속에서 모니터마다 멈춘 횟수
fn guard<G: Gpu>(gpu: &Arc<G>, first: Settings, shared: &Arc<Shared>, mon: &Arc<Mon>, out: &UnboundedSender<Out>,
                 codecs: &Arc<Encoders>, stalls: &Stalls) {
    // 화면이 잠금 화면·UAC 창으로 바뀌었는데 캡처 스레드를 옮길 수 없으면(Windows 제약)
    // 그 스레드는 끝내고 새 스레드에서 이어서 돌린다
    let plan = Arc::new(Mutex::new(Plan::new(first, &codecs.get().0)));
    let left = gpu.left();
    let mut times = 0;
    loop {
        // (번호로 요청한 것은 목록을 받은 뒤에야 어느 장치인지 안다)
        times = stalls.times(&Stalls::key(shared, mon)).max(times);
        if times >= MAX_STUCK {
            warn!("영상 스레드가 {times}번 멈춤 — 더 해 보지 않음");
            mon.dead.store(true, Ordering::Relaxed);
            match mon.m() {
                None => give_up(shared, out, || mon.over(shared)),
                Some(_) => stand_by(shared, mon, out, true, || false),
            }
            break;
        }
        let entered = std::cell::Cell::new(shared.enter(mon, left));
        if !entered.get() {
            warn!("드라이버 안에서 멈춘 영상 스레드가 {}개 — 줄어들 때까지 화면을 보내지 않음", left.load(Ordering::SeqCst));
            let again = || {
                entered.set(shared.enter(mon, left));
                entered.get()
            };
            match mon.m() {
                None => give_up(shared, out, || mon.over(shared) || again()),
                Some(_) => stand_by(shared, mon, out, false, again),
            }
        }
        if mon.over(shared) {
            shared.leave(mon, || ());
            break;
        }
        let (gpu, sh, mon_t, out_t, codecs, plan_t) = (gpu.clone(), shared.clone(), mon.clone(), out.clone(), codecs.clone(), plan.clone());
        let n = mon.turn.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        mon.pause.store(false, Ordering::Relaxed);
        mon.slow.store(false, Ordering::Relaxed);
        mon.step.store(AT_OTHER, Ordering::Relaxed);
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
                run(&*gpu, &Turn { plan: &plan_t, sh: &sh, mon: &mon_t, out: &out_t, n }, &codecs)
            })
            .expect("capture thread");
        let end = watch(h, shared, mon);
        if mon.m().is_some() {
            // 쉬는 동안 다른 모니터가 회선을 다 쓰게
            shared.link.lock().unwrap().split.remove(mon.key);
        }
        match end {
            End::Done => {
                shared.leave(mon, || ());
                break;
            }
            End::Again => {
                shared.leave(mon, || ());
                if !mon.pause.load(Ordering::Relaxed) {
                    info!("화면 전환 → 캡처 스레드를 새로 만들어 이어서 캡처");
                }
            }
            End::Stuck => {
                // 이제부터 그 스레드가 깨어나도 아무것도 바꾸거나 보내지 않는다
                let (step, owner) = {
                    let p = plan.lock().unwrap();
                    mon.turn.fetch_add(1, Ordering::SeqCst);
                    (mon.step.load(Ordering::Relaxed), owner_of(mon, p.card))
                };
                shared.leave(mon, || tail.leave_as(owner));
                warn!("영상 스레드가 그래픽 드라이버 안에서 멈춤 ({}) — 두고 간 영상 스레드 {}개", step_name(step), left.load(Ordering::SeqCst));
                release_capture(mon, left);
                times = stalls.add(Stalls::key(shared, mon), times);
                let next = {
                    let mut p = plan.lock().unwrap();
                    p.stuck(step, Instant::now(), times);
                    p.lad.now().cloned()
                };
                if mon.over(shared) {
                    break; // 그 스레드는 두고 접속을 정리
                }
                if times >= MAX_STUCK {
                    continue; // 위에서 포기한다고 알린다
                }
                warn!("새 영상 스레드에서 이어서: {next:?}");
                let _ = out.send(notice(
                    lang_of(shared).pick("원격 PC의 그래픽 드라이버가 멈춰서 다른 방법을 해 봅니다…", "The remote PC's graphics driver stopped, trying another way…"),
                    5000,
                    mon.m(),
                ));
            }
        }
    }
}

/// 두고 가는 스레드의 임자. 한 대만 보낼 때는 없음 → 하나하나 따로 센다
fn owner_of(mon: &Mon, card: Option<u64>) -> Option<Owner> {
    mon.want.as_ref()?;
    card.map(|card| Owner { card, mon: mon.key })
}

fn out_size<G: Gpu>(s: &Settings, cap: &G::Cap) -> (u32, u32) {
    let (w, h) = G::size(cap);
    s.out_size(w, h)
}

/// 영상 정보 (video). m: 여러 대를 보낼 때 어느 모니터인지 (번호와, 알 수 있으면 id —
/// 목록의 순서가 바뀐 직후에는 그 번호로 아직 앞 모니터를 보내고 있을 수 있어서 보기가 id로 알아본다)
fn video_info<G: Gpu>(st: &Stage<G>, s: &Settings, fps: u32, m: Option<u8>) -> serde_json::Value {
    let (srcw, srch) = G::size(&st.cap);
    let mut v = json!({
        "t": "video", "codec": st.enc.as_ref().map(|e| e.1.as_str()), "encoder": st.enc.as_ref().map(|e| e.0.name.as_str()),
        "w": st.out_w, "h": st.out_h, "srcw": srcw, "srch": srch,
        "monitor": s.monitor, "fps": fps, "bitrate": s.bitrate_mbps, "scale": s.scale,
    });
    if let Some(m) = m {
        v["m"] = json!(m);
        if let Some(id) = &G::info(&st.cap).id {
            v["id"] = json!(id);
        }
    }
    v
}

/// 끝나면 false, 스레드를 새로 만들어 이어서 해야 하면 true. 드라이버를 부르고 돌아올 때마다 아직 내 차례인지(me) 본다
fn run<G: Gpu>(gpu: &G, me: &Turn, codecs: &Encoders) -> bool {
    let (sh, mon) = (me.sh, me.mon);
    // 여러 대를 따로 보내는 중인지
    let multi = mon.want.is_some();
    let Some(mut s) = me.plan().map(|p| p.s.clone()) else { return false };
    // 지금 인코더에 맞춘 fps (요청보다 낮을 수 있음), 모든 방법이 안 돼서 쉬는 중이면 다시 해 볼 때
    let mut want = s.fps;
    let mut rest: Option<Instant> = None;
    // 여러 대를 보낼 때 다른 모니터들이 준비되기를 기다리기 시작한 때
    let mut all_ready: Option<Instant> = None;
    // 화면 캡처가 안 되기 시작한 때, 마지막으로 뷰어에 알린 때와 그 이유
    let mut no_cap: Option<(Instant, Option<(Instant, String)>)> = None;
    let mut mons = me.look(gpu).unwrap_or_default();
    // 한 대만 보낼 때 마지막으로 뷰어에 알린 목록 (여러 대일 때는 look이 알린다)
    let mut list_told = monitors_json(&mons);
    if multi {
        // 회선은 다른 모니터와 같이 쓴다 (한 모니터의 스레드를 새로 만들어도 재던 것을 버리지 않는다)
        sh.link.lock().unwrap().set_max(s.bitrate_mbps * 1e6);
    } else {
        me.json(json!({"t": "monitors", "list": list_told}));
        sh.list.lock().unwrap().sent(&mons);
        // 회선 재기는 처음부터 (목록을 보다가 멈춰 버려진 스레드가 늦게 와서 새 스레드의 것을 지우지 않게 자격을 보고)
        let Some(_p) = me.plan() else { return false };
        *sh.link.lock().unwrap() = Link::new(s.bitrate_mbps * 1e6);
        drop(_p);
        *sh.cur.lock().unwrap() = Cur::default();
    }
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
    // 아주 느린 회선에서 줄인 fps (프레임마다 화질을 지키려고)
    let mut cap = FpsCap::new(s.fps);
    // 인코더에 실제로 넣은 화질(전송 속도 기준)과 그때의 fps, 바꾸지 못하는 인코더인지
    // (RH_NO_ABR: 시험용 — 자동 조절 끄기)
    let (mut applied, mut fixed_rate) = (s.bitrate_mbps * 1e6, std::env::var_os("RH_NO_ABR").is_some());
    let mut applied_fps = s.fps;

    let mut desk = DesktopFollower::new("캡처");
    let mut shapes = Shapes::default();
    // 커서가 바뀌었으면 (모양이 처음이면 모양 먼저) 뷰어에 알린다
    let mut send_cursor = |rect: (i32, i32, i32, i32)| {
        let (x, y, vis, h) = gpu.cursor();
        let r4 = |v: f64| (v * 10000.0).round() / 10000.0;
        let mut cur = (mon.key, r4((x - rect.0) as f64 / rect.2.max(1) as f64), r4((y - rect.1) as f64 / rect.3.max(1) as f64), vis, h);
        let mut c = sh.cur.lock().unwrap();
        if multi && !((0..rect.2).contains(&(x - rect.0)) && (0..rect.3).contains(&(y - rect.1))) {
            // 이 모니터 밖: 여기 있다가 나갔으면 한 번 감춘다 (다른 모니터로 갔으면 그쪽이 이미 알렸을 수 있다)
            if !c.last.is_some_and(|l| l.0 == mon.key && l.3) {
                return;
            }
            cur.3 = false;
        }
        if Some(cur) == c.last {
            return;
        }
        c.last = Some(cur);
        if cur.3 && h != 0 && c.shapes.insert(h) {
            if let Some(shape) = shapes.get(h) {
                me.send(Out::Json(shape.to_string()));
            }
        }
        let mut v = json!({"t": "cur", "x": cur.1, "y": cur.2, "v": cur.3, "id": h});
        if let Some(m) = mon.m() {
            v["m"] = json!(m);
        }
        me.json(v);
    };
    while me.alive() {
        mon.beat.fetch_add(1, Ordering::Relaxed);
        me.step(AT_OTHER);
        if multi && mon.pause.load(Ordering::Relaxed) {
            return true; // 자리가 모자라 이 모니터는 잠시 쉰다 (guard가 자리가 날 때까지 기다린다)
        }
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
            if let Some(m) = mon.m() {
                st["m"] = json!(m);
                let all = sh.link.lock().unwrap().stat(mon.key, st, Instant::now());
                if let Some(all) = all {
                    me.json(all);
                }
            } else {
                me.json(st);
            }
            if pmax >= 30.0 {
                info!("호스트 멈춤 감지 (지난 1초 최대): 캡처→전송준비 {pmax:.0}ms, 인코딩 {enc_max:.0}ms");
            }
            stat_t = Instant::now();
            (frames, enc_sum, enc_max, pmax, stalls) = (0, 0.0, 0.0, 0.0, 0);
        }
        // 설정 바꾸기 (start를 다시 받음)
        if let Some(new) = mon.pending.lock().unwrap().take() {
            let Some(mut p) = me.plan() else { break };
            if p.set(new, &codecs.get().0) {
                rest = None; // 새 코덱·fps는 쉬지 않고 바로
            }
            let mut new = p.s.clone();
            drop(p);
            if multi {
                new.monitor = s.monitor; // 모니터는 바뀌지 않는다 (여기 번호는 지금 목록에서의 자리)
            }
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
            sh.link.lock().unwrap().set_max(new.bitrate_mbps * 1e6);
            s = new;
            mon.want_key.store(true, Ordering::Relaxed);
            need_info = true;
            if have_frame {
                repeat_left = repeat_left.max(1);
            }
        }
        let acked = sh.acked.load(Ordering::Relaxed);
        let mut link = sh.link.lock().unwrap();
        let oldest = link.acks(acked, &sh.ack_times);
        link.ctl.update(oldest);
        let base = link.ctl.base().unwrap_or(f64::MAX);
        // 뷰어가 못 받은 프레임이 많거나, 가장 오래된 것이 평소보다 많이 늦으면(=대기열이 쌓임) 새 프레임은 건너뛰고 기다림.
        // 여러 대면 못 받은 수는 모니터마다 센다 (모두 합쳐 MAX_INFLIGHT × 모니터 수). 늦은 것은 회선 일이라 같이 기다린다
        let inflight = if multi { link.unacked(mon.key) } else { sh.produced.load(Ordering::Relaxed).wrapping_sub(acked) };
        let late = base < f64::MAX && oldest > base + link.ctl.queue_ms();
        // 이 모니터가 쓸 화질과 그 최대값
        let (mut bps, mut bps_max) = link.rate(mon.key);
        if let Some(n) = link.ctl.note.take() {
            info!("화질 자동 조절: {n}");
        }
        link.q_age = link.q_age.max(oldest);
        if link.q_t.elapsed() >= Duration::from_secs(5) {
            let l = &mut *link;
            let ctl = &mut l.ctl;
            let applied = if multi { ctl.rate } else { applied };
            // 지난 5초 동안 화질을 전달 속도로 내린 횟수, 10% 내린 횟수, 이미 실어 나른 속도라 넘긴 튐, 가장 길었던 밀림, 막힘 기준
            let adj = format!(
                "내림 {}번, 조금 내림 {}번, 넘긴 튐 {}번, 가장 긴 밀림 {:.0}ms, 막힘 기준 {:.0}ms",
                ctl.cuts, ctl.trims, ctl.ignored, ctl.longest, ctl.target
            );
            if l.q_waits > 0 {
                info!(
                    "영상 대기열 제한 (지난 5초): {}번 기다림, 보냄 {}장, 평소 확인 {:.0}ms, 가장 늦은 확인 {:.0}ms, 화질 {:.1}Mbps, {adj}",
                    l.q_waits, l.q_frames,
                    if base < f64::MAX { base } else { -1.0 },
                    l.q_age,
                    applied / 1e6
                );
            } else if applied < ctl.max {
                info!("화질 자동 조절: {:.1}Mbps (설정 {:.0}Mbps), 평소 확인 {:.0}ms, {adj}", applied / 1e6, ctl.max / 1e6, base.min(9999.0));
            }
            (ctl.cuts, ctl.trims, ctl.ignored, ctl.longest) = (0, 0, 0, 0.0);
            (l.q_waits, l.q_frames, l.q_age, l.q_t) = (0, 0, 0.0, Instant::now());
        }
        if inflight >= MAX_INFLIGHT || (late && (multi || inflight > 0)) {
            link.ctl.on_wait();
            link.split.hold(mon.key, Instant::now());
            if !waiting {
                stalls += 1;
                waiting = true;
                if inflight < MAX_INFLIGHT {
                    link.q_waits += 1;
                }
            }
            drop(link);
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        drop(link);
        waiting = false;

        // 캡처·변환기 준비
        if stage.is_none() {
            let idx = if let Some(w) = &mon.want {
                // 없어졌으면 다른 모니터를 대신 보내지 않는다 (목록 밖의 번호 → "모니터가 없음")
                find(&mons, w, mon.bound.lock().unwrap().as_deref()).unwrap_or(mons.len())
            } else if s.monitor >= 0 && (s.monitor as usize) < mons.len() {
                s.monitor as usize
            } else {
                mons.iter().position(|o| o.primary).unwrap_or(0)
            };
            s.monitor = idx as i32;
            me.step(AT_CAPTURE);
            let made = mons.get(idx).ok_or(NO_MONITOR.to_string()).and_then(|o| {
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
                    p.card = Some(G::card(&st.cap));
                    crate::encode::own(owner_of(mon, p.card));
                    if multi {
                        *mon.bound.lock().unwrap() = Some(dev_of(G::info(&st.cap)).to_string());
                        sh.link.lock().unwrap().split.set(mon.key, st.out_w as f64 * st.out_h as f64, Instant::now());
                    }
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
                    if !multi && mons.is_empty() {
                        no_cap = None; // 하나도 없는 것은 look이 알린다. 돌아오면 캡처가 되는지 처음부터 다시 본다
                    }
                    let (since, told) = no_cap.get_or_insert((Instant::now(), None));
                    if since.elapsed() >= CAP_TELL
                        && told.as_ref().is_none_or(|(at, why)| *why != e && at.elapsed() >= CAP_TELL_AGAIN)
                    {
                        *told = Some((Instant::now(), e.clone()));
                        let text = no_screen(lang_of(sh), &e);
                        if multi {
                            me.stop(&text);
                        } else {
                            me.tell(&text, 15000);
                        }
                    }
                    mons = me.look(gpu).unwrap_or_default();
                    if !multi {
                        me.tell_list(&mons, &mut list_told);
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        let st = stage.as_mut().unwrap();
        // 여러 대면 다른 모니터들도 준비되어 몫이 정해진 뒤에 연다 (나중에 바꾸는 비트레이트를 듣지 않는 인코더가 전체 화질로 열리지 않게)
        if multi && st.enc.is_none() {
            let n = sh.sending().len();
            let mut link = sh.link.lock().unwrap();
            if link.split.len() < n && all_ready.get_or_insert(Instant::now()).elapsed() < ALL_READY {
                drop(link);
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            (bps, bps_max) = link.rate(mon.key);
        }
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
                    if multi {
                        me.stop(msg);
                    } else {
                        me.tell(msg, 15000);
                    }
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
            let fps = if fixed_rate { t.fps } else { cap.update(bps, st.out_w as f64 * st.out_h as f64, t.fps, Instant::now()) };
            let bitrate = enc_rate(bps, t.fps, fps) as u32;
            let opened = gpu.open(&st.cap, &st.conv, codec_of(&t.codec), st.out_w, st.out_h, t.fps, bitrate, which);
            let Some(mut p) = me.plan() else { break };
            match opened {
                Ok(mut e) => {
                    want = e.fps;
                    (applied, applied_fps) = (bps, cap.fps.min(want));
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
                    all_ready = None;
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
        let fps = if fixed_rate { want } else { cap.update(bps, st.out_w as f64 * st.out_h as f64, want, Instant::now()) };
        if let Some(n) = cap.note.take() {
            info!("{n}");
        }
        // 여러 대면 아래에서 첫 프레임 바로 앞에 (video가 오면 켜진 것으로 보므로, 열렸지만 한 장도 못 내는 인코더로는 알리지 않는다)
        if need_info && !multi {
            need_info = false;
            me.video(video_info(st, &s, want, None));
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
                let (res, samples) = G::bench(&st.cap, st.out_w, st.out_h, s.fps, bitrate, &codecs.get().0, lang);
                if !me.alive() {
                    break;
                }
                mon.slow.store(false, Ordering::Relaxed);
                let mut v = json!({"t": "bench_begin", "host": res, "bitrate": s.bitrate_mbps, "scale": s.scale, "fps": s.fps});
                if let Some(m) = mon.m() {
                    v["m"] = json!(m);
                }
                me.json(v);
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
            if now >= deadline || mon.pending.lock().unwrap().is_some() || mon.over(sh) {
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
                mons = me.look(gpu).unwrap_or(mons);
                // 그 사이 꽂거나 뽑거나 순서·해상도가 바뀌었으면 알린다
                if !multi {
                    me.tell_list(&mons, &mut list_told);
                }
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
        // 여러 대면 키 프레임이 한꺼번에 나가지 않게 차례를 기다린다. 받은 화면은 그대로 있으므로 차례가 오면 그것을 보낸다
        if multi && mon.want_key.load(Ordering::Relaxed) && !sh.link.lock().unwrap().keys.claim(mon.key, Instant::now()) {
            repeat_left = REPEAT_AFTER_CHANGE;
            std::thread::sleep(Duration::from_millis(2));
            continue;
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
        // (NVENC frameRate, Media Foundation 고정 길이 시간표) — 실제로 나가는 양은 화질(bps) 그대로
        if !fixed_rate
            && ((bps - applied).abs() > applied * 0.03 || (bps >= bps_max && applied < bps_max) || fps != applied_fps)
        {
            match G::set_bitrate(&mut enc.0.enc, enc_rate(bps, want, fps) as u32) {
                Ok(()) => (applied, applied_fps) = (bps, fps),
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
                if multi {
                    sh.link.lock().unwrap().keys.done(mon.key, None, Instant::now()); // 다른 모니터가 기다리지 않게
                }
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
        let told = if data.is_empty() { None } else { p.lad.ok(lang_of(sh)) };
        drop(p);
        let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
        frames += 1;
        enc_sum += enc_ms;
        enc_max = enc_max.max(enc_ms);
        if data.is_empty() {
            continue;
        }
        let kind = kind_of(&enc.1);
        if std::mem::take(&mut need_info) {
            me.video(video_info(st, &s, want, mon.m()));
        }
        if let Some(msg) = told {
            me.tell(&msg, 5000);
        }
        pmax = pmax.max(now_ms() - cap_ms);
        if !me.frame(kind, is_key, cap_ms, &data, fps) {
            break;
        }
        if multi && is_key {
            let mut link = sh.link.lock().unwrap();
            let line = link.ctl.rate;
            link.keys.done(mon.key, Some((data.len(), line)), Instant::now());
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
            /// (화면 기다리기) 바뀐 것이 없음
            Still,
        }

        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Op {
            Capture,
            Acquire,
            Open,
            Encode,
        }

        pub type Rule = Arc<dyn Fn(&str, Op, Path) -> Act + Send + Sync>;

        /// 가짜들이 같이 보는 것
        pub struct Rules {
            pub act: Mutex<Rule>,
            pub mons: Mutex<Vec<OutputInfo>>,
            pub cursor: Mutex<(i32, i32, bool, isize)>,
            wake: AtomicBool,
            /// 한 일 (모니터 이름, 일, 경로)
            pub log: Mutex<Vec<(String, Op, Path)>>,
            /// 지금 열려 있는 캡처, 이미 열려 있는 모니터를 또 캡처하려 한 횟수
            pub caps: Mutex<Vec<String>>,
            pub twice: AtomicU32,
            /// 지금 열려 있는 그래픽카드 인코더와 동시에 열 수 있는 수
            pub encs: AtomicUsize,
            pub encs_max: AtomicUsize,
            /// 인코더에 넣은 비트레이트 (모니터 이름, 열면서인지, bps)
            pub rates: Mutex<Vec<(String, bool, u32)>>,
            /// 인코더를 살핀 횟수와 한 번에 걸리는 시간 (ms)
            pub probes: AtomicU32,
            pub probe_ms: AtomicU32,
            /// 지금 살피는 중인지, 풀어 줄 때까지 끝내지 않을지
            pub probing: AtomicBool,
            pub probe_hold: AtomicBool,
            /// 모니터가 하나도 없는 것을 처음 본 때부터 이만큼 지나면 이 목록으로 돌아온다
            pub back: Mutex<Option<(Duration, Vec<OutputInfo>)>>,
            gone: Mutex<Option<Instant>>,
        }

        impl Rules {
            fn go(&self, mon: &str, op: Op, path: Path) -> bool {
                self.ask(mon, op, path) == Act::Go
            }
            fn ask(&self, mon: &str, op: Op, path: Path) -> Act {
                if op != Op::Acquire {
                    self.log.lock().unwrap().push((mon.into(), op, path));
                }
                let rule = self.act.lock().unwrap().clone();
                let act = rule(mon, op, path);
                if act == Act::Hang {
                    while !self.wake.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                act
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
                id: None,
            }
        }

        impl Fake {
            pub fn new(mons: Vec<OutputInfo>, act: impl Fn(&str, Op, Path) -> Act + Send + Sync + 'static) -> Arc<Fake> {
                Arc::new(Fake {
                    r: Arc::new(Rules {
                        act: Mutex::new(Arc::new(act)), mons: Mutex::new(mons), cursor: Mutex::new((10, 10, true, 0)),
                        wake: AtomicBool::new(false), log: Mutex::default(), caps: Mutex::default(),
                        twice: AtomicU32::new(0), encs: AtomicUsize::new(0), encs_max: AtomicUsize::new(usize::MAX),
                        rates: Mutex::default(), probes: AtomicU32::new(0), probe_ms: AtomicU32::new(0),
                        probing: AtomicBool::new(false), probe_hold: AtomicBool::new(false), back: Mutex::default(), gone: Mutex::default(),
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

        impl Drop for Enc {
            fn drop(&mut self) {
                if self.path != Path::Cpu {
                    self.r.encs.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }

        /// 시험받는 스레드(영상, 감시, 관리)와 확인만 보내는 스레드(quick)면 바쁜 PC에서도 제때 깨어나게 한다. 거의 자기만 해서 CPU를
        /// 안 쓰는 것들이다. 받은 것을 살피는 시험 쪽 스레드는 CPU를 쓰므로 그대로 둔다
        pub fn on_time() {
            use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
            if matches!(std::thread::current().name(), Some("capture" | "stream-guard" | "stream" | "viewer")) {
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) }.unwrap();
            }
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
                on_time();
                let (mut mons, mut back, mut gone) = (self.r.mons.lock().unwrap(), self.r.back.lock().unwrap(), self.r.gone.lock().unwrap());
                if !mons.is_empty() {
                    *gone = None;
                } else if gone.get_or_insert_with(Instant::now).elapsed() >= back.as_ref().map_or(Duration::MAX, |b| b.0) {
                    (*mons, *gone) = (back.take().unwrap().1, None);
                }
                Ok(mons.clone())
            }
            fn probe(&self) -> Probed {
                self.r.probing.store(true, Ordering::SeqCst);
                let mons = self.r.mons.lock().unwrap().clone();
                std::thread::sleep(Duration::from_millis(self.r.probe_ms.load(Ordering::SeqCst) as u64));
                let t = Instant::now();
                while self.r.probe_hold.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(30) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                self.r.probing.store(false, Ordering::SeqCst);
                self.r.probes.fetch_add(1, Ordering::SeqCst);
                let card = main_of(&mons).map(card_of);
                Probed { codecs: if card.is_some() { super::some_codecs() } else { Codecs::default() }, card }
            }
            fn capture(&self, o: &OutputInfo) -> windows::core::Result<Cap> {
                if !self.r.go(&o.name, Op::Capture, Path::Cpu) {
                    return Err(fail());
                }
                // 진짜처럼 한 모니터는 한 번만 캡처할 수 있다
                let mut c = self.r.caps.lock().unwrap();
                if c.contains(&o.name) {
                    self.r.twice.fetch_add(1, Ordering::SeqCst);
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
                match cap.r.ask(&cap.info.name, Op::Acquire, Path::Cpu) {
                    Act::Go if *held => Ok(true),
                    Act::Still if *held => Ok(false),
                    _ => Err(DXGI_ERROR_ACCESS_LOST.into()),
                }
            }
            fn converter(_: &Cap, _: u32, _: u32) -> windows::core::Result<()> {
                Ok(())
            }
            fn convert(_: &Cap, _: &mut ()) -> windows::core::Result<()> {
                Ok(())
            }
            /// 진짜(VideoEncoder::open_on)처럼 NVENC → Media Foundation → (H.264면) CPU
            fn open(&self, cap: &Cap, _: &(), codec: Codec, _: u32, _: u32, fps: u32, bps: u32, which: Use) -> Result<Opened<Enc>, NotOpened> {
                let paths: &[Path] = match which {
                    Use::All => &[Path::Nvenc, Path::MediaFoundation, Path::Cpu],
                    Use::NoNvenc => &[Path::MediaFoundation, Path::Cpu],
                    Use::Cpu => &[Path::Cpu],
                };
                for &path in paths {
                    if (path != Path::Cpu || codec == Codec::H264) && self.r.go(&cap.info.name, Op::Open, path) {
                        if path != Path::Cpu && self.r.encs.fetch_add(1, Ordering::SeqCst) >= self.r.encs_max.load(Ordering::SeqCst) {
                            self.r.encs.fetch_sub(1, Ordering::SeqCst);
                            continue;
                        }
                        self.r.rates.lock().unwrap().push((cap.info.name.clone(), true, bps));
                        let enc = Enc { r: self.r.clone(), mon: cap.info.name.clone(), path };
                        return Ok(Opened { enc, name: format!("{path:?}"), fps });
                    }
                }
                Err(NotOpened { why: "가짜".into(), resting: false })
            }
            fn path(enc: &Enc) -> Path {
                enc.path
            }
            fn set_bitrate(enc: &mut Enc, bps: u32) -> Result<(), String> {
                enc.r.rates.lock().unwrap().push((enc.mon.clone(), false, bps));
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
                on_time();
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

    /// step만큼 자고, start부터 지금까지를 기다린 시간(spent)에 더한다. 늦게 깨어난 만큼은 세지 않는다
    /// → 한가한 PC에서는 시계와 같고, 바쁜 PC에서는 시험하는 스레드들이 늦어지는 만큼 이 시간도 천천히 간다
    fn nap(step: Duration, start: Instant, spent: &mut Duration) {
        std::thread::sleep(step);
        *spent += start.elapsed().min(step + Duration::from_millis(4));
    }

    /// done이 true가 될 때까지 기다린 시간 (nap. 20초가 지나도 안 되면 그만 기다린다)
    fn waited(mut done: impl FnMut() -> bool) -> Duration {
        let mut spent = Duration::ZERO;
        while spent < Duration::from_secs(20) {
            let t = Instant::now();
            if done() {
                break;
            }
            nap(WATCH, t, &mut spent);
        }
        spent
    }

    /// 프레임이면 받았다고 확인을 보낸다
    fn ack(sh: &Shared, o: &Out) {
        if let Out::Bin(b) = o {
            sh.acked.fetch_max(u32::from_le_bytes(b[2..6].try_into().unwrap()), Ordering::Relaxed);
        }
    }

    /// 받는 대로 바로 확인을 보내고 넘겨준다: 시험 쪽 스레드가 늦게 돌아도 회선은 멀쩡하게 재어진다 (늦으면 막힌 회선으로 보고 화질을 내린다)
    fn quick(sh: &Arc<Shared>, mut rx: tokio::sync::mpsc::UnboundedReceiver<Out>) -> tokio::sync::mpsc::UnboundedReceiver<Out> {
        let (sh, (tx, passed)) = (sh.clone(), tokio::sync::mpsc::unbounded_channel());
        let h = std::thread::Builder::new().name("viewer".into()).spawn(move || {
            on_time();
            while let Some(o) = rx.blocking_recv() {
                ack(&sh, &o);
                let _ = tx.send(o);
            }
        });
        h.unwrap();
        passed
    }

    /// 뷰어 흉내: 받은 것을 모으고 프레임마다 확인을 보낸다. until이 true가 되거나 max가 지나면(nap) 돌아온다
    fn view(sh: &Shared, rx: &mut tokio::sync::mpsc::UnboundedReceiver<Out>, got: &mut Vec<Out>, max: Duration,
            until: impl Fn(&[Out]) -> bool) -> bool {
        let mut spent = Duration::ZERO;
        while spent < max {
            let t = Instant::now();
            while let Ok(o) = rx.try_recv() {
                ack(sh, &o);
                got.push(o);
            }
            if until(got) {
                return true;
            }
            nap(Duration::from_millis(1), t, &mut spent);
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
            packet(1, true, 0x0403_0201, 1.5, None, &[0xaa, 0xbb]),
            [1, 1, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f, 0xaa, 0xbb]
        );
        assert_eq!(packet(6, false, 7, 0.0, None, &[]), [6, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// 보기 하나가 받는 것의 순서와 모양을 고정한다 (모니터 여러 대 보내기를 넣어도 바이트까지 그대로여야 한다)
    #[test]
    fn single_view_messages_and_packets_stay_the_same() {
        let gpu = Fake::new(two(9101), |_, _, _| Act::Go);
        let (sh, (out, mut rx)) = (Arc::new(Shared::default()), tokio::sync::mpsc::unbounded_channel());
        let first = Settings::from_json(&json!({"monitor": 1, "fps": 60, "bitrate": 20, "codec": "hevc"}), None);
        let rules = gpu.r.clone();
        let h = spawn_on(gpu, first, sh.clone(), out, some_codecs().into());
        rx = quick(&sh, rx);
        let mut got = Vec::new();
        assert!(view(&sh, &mut rx, &mut got, Duration::from_secs(20), |g| bins(g).len() >= 20 && !msgs(g, "hstat").is_empty()));
        // 회선이 좋으면 설정한 화질로 열고 그대로 둔다. 설정한 화질을 바꾸면 그 값으로 새로 연다
        assert_eq!((rules.rates.lock().unwrap().clone(), msgs(&got, "hstat")[0]["rate"].as_f64()), (vec![("B".to_string(), true, 20_000_000)], Some(20.0)));
        sh.set(Settings::from_json(&json!({"monitor": 1, "bitrate": 8, "codec": "hevc"}), None));
        let mut more = Vec::new();
        assert!(view(&sh, &mut rx, &mut more, Duration::from_secs(5), |g| msgs(g, "video").iter().any(|v| v["bitrate"] == 8.0) && bins(g).len() > 20));
        assert_eq!(rules.rates.lock().unwrap()[1..], [("B".to_string(), true, 8_000_000)]);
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

    /// 한 접속을 흉내 낸다: 영상 스레드를 돌리고 받은 것을 모은다
    struct Run {
        sh: Arc<Shared>,
        r: Arc<Rules>,
        left: &'static AtomicUsize,
        rx: tokio::sync::mpsc::UnboundedReceiver<Out>,
        got: Vec<Out>,
        h: std::thread::JoinHandle<()>,
    }

    impl Run {
        fn new(gpu: Arc<Fake>, start: serde_json::Value) -> Run {
            Run::with(gpu, start, some_codecs().into())
        }
        fn with(gpu: Arc<Fake>, start: serde_json::Value, codecs: Arc<Encoders>) -> Run {
            Run::on(Arc::default(), gpu, start, codecs)
        }
        fn on(sh: Arc<Shared>, gpu: Arc<Fake>, start: serde_json::Value, codecs: Arc<Encoders>) -> Run {
            let (out, rx) = tokio::sync::mpsc::unbounded_channel();
            let (r, left) = (gpu.r.clone(), gpu.left());
            sh.codecs_no.store(codecs.get().1, Ordering::Relaxed);
            let h = spawn_on(gpu, Settings::from_json(&start, None), sh.clone(), out, codecs);
            Run { sh, r, left, rx, got: Vec::new(), h }
        }
        /// 확인은 받는 대로 바로 보내게
        fn quick(mut self) -> Run {
            self.rx = quick(&self.sh, self.rx);
            self
        }
        fn until(&mut self, secs: u64, f: impl Fn(&[Out]) -> bool) -> bool {
            self.until_ms(secs * 1000, f)
        }
        fn until_ms(&mut self, ms: u64, f: impl Fn(&[Out]) -> bool) -> bool {
            view(&self.sh, &mut self.rx, &mut self.got, Duration::from_millis(ms), f)
        }
        /// ms 동안 받는다 (이것은 시계로)
        fn go(&mut self, ms: u64) {
            let t = Instant::now();
            view(&self.sh, &mut self.rx, &mut self.got, Duration::MAX, |_| t.elapsed() >= Duration::from_millis(ms));
        }
        /// 이 모니터의 영상 스레드가 n바퀴 더 돌 때까지, 그때까지 보낸 것을 모두 받는다
        fn turns(&mut self, mon: &Mon, n: u32) {
            let from = mon.beat.load(Ordering::Relaxed);
            assert!(self.until(20, |_| mon.beat.load(Ordering::Relaxed).wrapping_sub(from) >= n));
            self.until(1, |_| true);
        }
        /// 접속을 끝내고 모두 끝날 때까지 → 걸린 시간 (waited)
        fn end(self) -> Duration {
            self.sh.closed.store(true, Ordering::Relaxed);
            let t = waited(|| self.h.is_finished());
            self.h.join().unwrap();
            t
        }
    }

    /// 모니터 m의 프레임들
    fn of(got: &[Out], m: u8) -> Vec<&Vec<u8>> {
        bins(got).into_iter().filter(|b| b[1] & MULTI != 0 && b[14] == m).collect()
    }

    /// 보기가 보는 켜짐·꺼짐: (모니터, video면 true / mon_off면 false) 온 순서대로
    fn on_off(got: &[Out]) -> Vec<(u64, bool)> {
        got.iter()
            .filter_map(|o| if let Out::Json(s) = o { serde_json::from_str::<serde_json::Value>(s).ok() } else { None })
            .filter(|v| v["t"] == "video" || v["t"] == "mon_off")
            .map(|v| (v["m"].as_u64().unwrap(), v["t"] == "video"))
            .collect()
    }

    /// 순번이 빠짐없이 1씩 (보낸 순서 = 순번 순서), 모니터마다의 순번도. 내용은 그 모니터의 것
    fn check_order(got: &[Out], names: &[(u8, &str)]) {
        for (i, b) in bins(got).iter().enumerate() {
            assert_eq!(u32::from_le_bytes(b[2..6].try_into().unwrap()), i as u32 + 1);
        }
        for &(m, name) in names {
            for (i, b) in of(got, m).iter().enumerate() {
                assert_eq!((b[15], &b[16..]), ((i + 1) as u8, name.as_bytes()), "모니터 {m}");
            }
        }
    }

    const BOTH: &str = r#"{"fps": 60, "bitrate": 20, "streams": [{"m": 0}, {"m": 1, "fit": [640, 360]}]}"#;

    fn both() -> serde_json::Value {
        serde_json::from_str(BOTH).unwrap()
    }

    #[test]
    fn packet_head_is_16_bytes_for_many_monitors() {
        let one = packet(5, true, 0x0403_0201, 1.5, None, &[0xaa]);
        let many = packet(5, true, 0x0403_0201, 1.5, Some((3, 0xfe)), &[0xaa]);
        assert_eq!(many, [5, 0x81, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f, 3, 0xfe, 0xaa]);
        assert_eq!((one[0], one[1] | MULTI, &one[2..14]), (many[0], many[1], &many[2..14])); // 앞 14바이트는 플래그 하나만 다름
        assert_eq!(packet(1, false, 1, 0.0, Some((0, 0)), &[])[1], 0x80);
    }

    #[test]
    fn streams_from_json() {
        let s = Settings::from_json(&json!({"fit": [2560, 1440], "streams": [
            {"m": 1, "id": "ab", "fit": [1280, 720]}, {"m": 0}, {"m": 1}, {"m": 300}, {"id": "x"}, {"m": 2, "id": "ab"}, {"m": 3, "id": "", "fit": [1, 1]},
        ]}), None);
        let w = |m: u8, id: Option<&str>, fit| Want { m, id: id.map(String::from), fit };
        assert_eq!(s.streams, [w(1, Some("ab"), Some((1280, 720))), w(0, None, None), w(3, None, None)]);
        // 모니터마다의 설정: 칸의 크기, 없으면 전체 크기
        assert_eq!((s.of(Some(&s.streams[0])).fit, s.of(Some(&s.streams[1])).fit), (Some((1280, 720)), Some((2560, 1440))));
        assert!(s.of(Some(&s.streams[0])).streams.is_empty() && s.of(None).fit == s.fit);
        // 이어받지 않는다: 없으면 한 대로
        assert!(Settings::from_json(&json!({"fps": 30}), Some(&s)).streams.is_empty());
        assert!(Settings::from_json(&json!({"streams": []}), Some(&s)).streams.is_empty());
        assert_eq!(Settings::from_json(&json!({"streams": (0..40).map(|m| json!({"m": m})).collect::<Vec<_>>()}), None).streams.len(), MAX_STREAMS);
    }

    #[test]
    fn streams_that_are_too_long_are_cut() {
        // id는 64자까지. 넘으면 없는 것으로 보고 번호로 찾는다 (서로 겹치는 것으로도 보지 않는다)
        let (ok, long) = ("a".repeat(MAX_ID), "a".repeat(MAX_ID + 1));
        let s = Settings::from_json(&json!({"streams": [{"m": 0, "id": ok}, {"m": 1, "id": long}, {"m": 2, "id": long}]}), None);
        assert_eq!(s.streams.iter().map(|w| w.id.as_deref()).collect::<Vec<_>>(), [Some(&*ok), None, None]);
        // 다 차면 바로 멈춘다 (나머지는 들여다보지도 않는다)
        let list: Vec<_> = (0..200).map(|m| json!({"m": m, "id": format!("id{m}")})).collect();
        let seen = std::cell::Cell::new(0);
        let got = wants_of(list.iter().inspect(|_| seen.set(seen.get() + 1)));
        assert_eq!((got.len(), got[15].m, seen.get()), (MAX_STREAMS, 15, MAX_STREAMS));
    }

    /// 멈춘 횟수는 요청이 아니라 장치로 센다
    #[test]
    fn stalls_are_counted_by_the_real_monitor() {
        let (sh, all) = (Shared::default(), Stalls::default());
        let mon = |m: u8, id: Option<&str>| Mon::new(Some(Want { m, id: id.map(String::from), fit: None }));
        // 목록을 받기 전에는 번호로
        assert_eq!(Stalls::key(&sh, &mon(1, Some("bb"))), "#1");
        let mut mons = two(9130);
        (mons[0].id, mons[1].id) = (Some("aa".into()), Some("bb".into()));
        sh.list.lock().unwrap().mons = mons;
        for (m, id, key) in [(1, None, "bb"), (1, Some("bb"), "bb"), (7, Some("bb"), "bb"), (0, None, "aa"), (7, None, "#7"), (3, Some("zz"), "#3")] {
            assert_eq!(Stalls::key(&sh, &mon(m, id)), key);
        }
        // 보내던 장치가 있으면 목록이 바뀌어도 그것으로. 한 대만 보낼 때는 늘 하나로
        let b = mon(1, None);
        *b.bound.lock().unwrap() = Some("bb".into());
        sh.list.lock().unwrap().mons.reverse();
        assert_eq!((Stalls::key(&sh, &b), Stalls::key(&sh, &Mon::new(None))), ("bb".into(), String::new()));
        // 장치를 알기 전에 한 번 멈췄으면 이어서 센다
        assert_eq!((all.add("#1".into(), 0), all.add("bb".into(), 1), all.add("bb".into(), 0), all.times("bb"), all.times("aa")), (1, 2, 3, 3, 0));
    }

    #[test]
    fn slots_go_to_the_mouse_first() {
        let on = [true, true, true, true];
        assert_eq!(choose(&on, 2, 0), [true; 4]);
        assert_eq!(choose(&on, 2, 3), [true, true, true, false]); // 3자리: 마우스(2), 0, 1
        assert_eq!(choose(&on, 2, 5), [false, false, true, false]); // 마지막 한 자리
        assert_eq!(choose(&on, 2, 6), [false, false, true, false]); // 잘 돌고 있는 것은 끊지 않는다
        assert_eq!(choose(&[true, true, false], 2, 6), [false; 3]); // 새로 만들 자리는 없음
        assert_eq!(choose(&[false, false, true], 0, 4), [true, false, true]); // 돌고 있는 것을 요청 순서보다 먼저
        // 한 대만 보낼 때는 예전 그대로 (두고 간 스레드 < 6)
        for left in 0..9 {
            assert_eq!(choose(&[false], 0, left), [left < MAX_LEFT]);
        }
        // 마우스는 잠깐 지나가는 것으로 바뀌지 않는다
        let (mut s, t, ms) = (Slots::default(), Instant::now(), Duration::from_millis);
        s.mouse = Some(1);
        s.mouse_at(Some(2), t);
        s.mouse_at(Some(2), t + ms(1000));
        s.mouse_at(Some(1), t + ms(1200));
        s.mouse_at(Some(2), t + ms(1300));
        s.mouse_at(Some(2), t + ms(2700));
        assert_eq!(s.mouse, Some(1));
        s.mouse_at(Some(2), t + ms(2900));
        assert_eq!(s.mouse, Some(2));
        s.mouse_at(None, t + ms(9000)); // 보내지 않는 모니터로 가면 그대로
        assert_eq!(s.mouse, Some(2));
    }

    #[test]
    fn key_frames_take_turns() {
        let (mut k, t, ms) = (KeyTurn::default(), Instant::now(), Duration::from_millis);
        assert!(k.claim(1, t) && k.claim(1, t + ms(5))); // 쥔 모니터는 다시 물어봐도 된다
        assert!(!k.claim(2, t + ms(6)) && !k.claim(3, t + ms(7)));
        // 100 kB를 20 Mbps로 → 40ms 뒤에 다음 (먼저 기다린 2번)
        k.done(1, Some((100_000, 20e6)), t + ms(10));
        assert!(!k.claim(2, t + ms(40)) && !k.claim(1, t + ms(45)));
        assert!(!k.claim(3, t + ms(51)) && k.claim(2, t + ms(52)));
        // 만들지 못했으면 바로 다음
        k.done(2, None, t + ms(60));
        assert!(!k.claim(1, t + ms(61)) && k.claim(3, t + ms(62)));
        // 멈춰서 돌아오지 않아도 0.4초 뒤에는 다음으로, 늦게 온 done은 지금 차례를 건드리지 않는다
        for i in 1..4 {
            assert!(!k.claim(1, t + ms(62 + i * 100)));
        }
        assert!(k.claim(1, t + ms(470)));
        k.done(3, Some((1, 20e6)), t + ms(480));
        assert!(k.claim(1, t + ms(490)) && !k.claim(3, t + ms(491)));
        // 더 묻지 않는 모니터는 기다리지 않는다. 기다리는 모니터가 없으면 사이를 두지 않는다
        k.done(1, Some((10_000_000, 1e6)), t + ms(500));
        assert!(!k.claim(1, t + ms(510))); // 3번이 기다림, 아무리 커도 300ms까지만
        assert!(k.claim(1, t + ms(1100)));
        k.done(1, Some((100_000, 20e6)), t + ms(2000));
        assert!(k.claim(1, t + ms(2001)));
    }

    #[test]
    fn two_monitors_share_one_line() {
        let mut run = Run::new(Fake::new(two(9110), |_, _, _| Act::Go), both()).quick();
        // 통계는 두 모니터가 모두 든 것이 둘 나올 때까지 (바쁜 PC에서는 한 모니터가 몇 초 늦게 시작하기도 한다)
        let whole = |g: &[Out]| msgs(g, "hstat").iter().filter(|s| s["streams"].as_array().unwrap().len() == 2).count();
        assert!(run.until(20, |g| of(g, 0).len() >= 100 && of(g, 1).len() >= 100 && whole(g) >= 2));
        // 목록은 한 번만, 영상 정보는 모니터마다 (칸의 크기에 맞춤)
        assert_eq!(msgs(&run.got, "monitors").len(), 1);
        let mut video = msgs(&run.got, "video");
        video.sort_by_key(|v| v["m"].as_u64());
        assert_eq!(video, [
            json!({"t": "video", "m": 0, "codec": "h264", "encoder": "Nvenc", "w": 1920, "h": 1080, "srcw": 1920, "srch": 1080,
                "monitor": 0, "fps": 60, "bitrate": 20.0, "scale": 1.0}),
            json!({"t": "video", "m": 1, "codec": "h264", "encoder": "Nvenc", "w": 640, "h": 360, "srcw": 1280, "srch": 720,
                "monitor": 1, "fps": 60, "bitrate": 20.0, "scale": 1.0}),
        ]);
        // 모두 16바이트 머리
        assert!(bins(&run.got).iter().all(|b| b[1] & MULTI != 0));
        check_order(&run.got, &[(0, "A"), (1, "B")]);
        // 통계는 1초에 하나로 합쳐서
        let st = msgs(&run.got, "hstat").pop().unwrap();
        assert_eq!((st["streams"][0]["m"].as_u64(), st["streams"][1]["m"].as_u64(), st["m"].is_null()), (Some(0), Some(1), true));
        assert!((st["rate"].as_f64().unwrap() - 20.0).abs() < 0.3, "{st}"); // 합쳐서 설정한 화질
        assert!(st["streams"][0]["rate"].as_f64().unwrap() > st["streams"][1]["rate"].as_f64().unwrap() * 5.0, "{st}");
        let rate = |name: &str| run.r.rates.lock().unwrap().iter().rev().find(|x| x.0 == name).unwrap().2 as f64;
        assert!((rate("A") + rate("B") - 20e6).abs() < 1e6 && rate("A") > rate("B") * 5.0);
        // 커서는 커서가 있는 모니터만 알린다. 옮겨 가면 그쪽이, 보내지 않는 곳으로 나가면 감춘다
        assert_eq!(msgs(&run.got, "cur"), [json!({"t": "cur", "m": 0, "x": 0.0052, "y": 0.0093, "v": true, "id": 0})]);
        let mons = run.sh.sending();
        let mut cur_at = |x, y| {
            let n = msgs(&run.got, "cur").len();
            *run.r.cursor.lock().unwrap() = (x, y, true, 0);
            assert!(run.until_ms(300, |g| msgs(g, "cur").len() > n));
            mons.iter().for_each(|m| run.turns(m, 3)); // 더 오는 것까지
            msgs(&run.got, "cur").pop().unwrap()
        };
        assert_eq!(cur_at(1920 + 640, 360), json!({"t": "cur", "m": 1, "x": 0.5, "y": 0.5, "v": true, "id": 0}));
        let cur = cur_at(-500, 0);
        assert_eq!((&cur["m"], &cur["v"]), (&json!(1), &json!(false)));
        // 모니터를 골라 입력 좌표와 키 프레임
        assert_eq!(*run.sh.mon(&json!(1)).unwrap().rect.lock().unwrap(), (1920, 0, 1280, 720));
        assert_eq!(*run.sh.mon(&json!(null)).unwrap().rect.lock().unwrap(), (0, 0, 1920, 1080));
        assert!(run.sh.mon(&json!(7)).is_none());
        let keys = |g: &[Out], m| of(g, m).iter().filter(|b| b[1] == 0x81).count();
        assert_eq!((keys(&run.got, 0), keys(&run.got, 1)), (1, 1));
        run.sh.want_key(&json!(1));
        assert!(run.until(5, |g| keys(g, 1) == 2) && keys(&run.got, 0) == 1);
        run.sh.want_key(&json!(null));
        assert!(run.until(5, |g| keys(g, 0) == 2 && keys(g, 1) == 3));
        assert!(run.end() < Duration::from_secs(2));
    }

    /// 인코더는 처음부터 제 몫으로 연다 (나중에 바꾸는 비트레이트를 듣지 않는 인코더가 있다). 가만히 있는 모니터의 몫은 다른 모니터가 쓴다
    #[test]
    fn rate_follows_the_screens_that_change() {
        let (still, sh) = (Arc::new(AtomicBool::new(false)), Arc::new(Shared::default()));
        let (s, h) = (still.clone(), sh.clone());
        let nap_until = |f: &dyn Fn() -> bool| while !f() { std::thread::sleep(Duration::from_millis(1)) };
        let gpu = Fake::new(two(9120), move |m, op, _| {
            if op == Op::Capture {
                // 회선 재기는 여기서 볼 것이 아니다: 확인을 늦게 보내도 (시험 쪽 스레드가 늦게 돌아도) 막힌 회선으로 보지 않게
                h.link.lock().unwrap().ctl.target = f64::INFINITY;
            }
            if op == Op::Capture && m == "B" {
                // B는 A가 준비를 마치고 B를 기다린 지 두 바퀴 뒤에 (0.5초까지만 기다리므로 시험 쪽 스레드에 맡기면 늦을 수 있다)
                let a = h.sending()[0].clone();
                nap_until(&|| a.bound.lock().unwrap().is_some());
                let n = a.beat.load(Ordering::Relaxed);
                nap_until(&|| a.beat.load(Ordering::Relaxed).wrapping_sub(n) >= 2);
            }
            if m == "B" && op == Op::Acquire && s.load(Ordering::SeqCst) { Act::Still } else { Act::Go }
        });
        // 두 모니터를 같은 크기로 보낸다 (1280×720). 10fps면 스레드가 수십 ms 늦게 돌아도 늘 바뀌는 화면으로 재어진다
        let mut run = Run::on(sh, gpu, json!({"fps": 10, "bitrate": 20, "streams": [{"m": 0, "fit": [1280, 720]}, {"m": 1}]}), some_codecs().into());
        let r = run.r.clone();
        assert!(run.until(10, |g| of(g, 0).len() >= 10 && of(g, 1).len() >= 10));
        let opened = || r.rates.lock().unwrap().iter().filter(|x| x.1).map(|x| x.2).collect::<Vec<u32>>();
        assert_eq!(opened(), [10_000_000, 10_000_000]);
        let rate = |name: &str| r.rates.lock().unwrap().iter().rev().find(|x| x.0 == name).unwrap().2 as f64 / 1e6;
        still.store(true, Ordering::SeqCst);
        assert!(run.until_ms(2500, |_| rate("A") > 14.0), "{}", rate("A"));
        let n = msgs(&run.got, "hstat").len();
        assert!(run.until(5, |g| msgs(g, "hstat").len() > n));
        assert_eq!(msgs(&run.got, "hstat").pop().unwrap()["rate"], 20.0);
        let mon = run.sh.mon(&json!(1)).unwrap();
        run.turns(&mon, 5); // 멈춘 화면을 두 번 더 보내는 것까지 끝나게
        let b = of(&run.got, 1).len();
        run.turns(&mon, 10);
        assert_eq!(of(&run.got, 1).len(), b); // 안 바뀌면 보내지 않는다
        still.store(false, Ordering::SeqCst);
        assert!(run.until_ms(700, |_| rate("A") < 11.5 && rate("B") < 11.5), "{} {}", rate("A"), rate("B"));
        assert_eq!(opened().len(), 2); // 다시 연 것이 아니다
        run.end();
    }

    /// 뷰어가 확인을 보내지 않으면 모니터마다 MAX_INFLIGHT장까지만. 그렇게 기다리는 동안에도 화질의 몫은 그대로 (안 바뀌는 화면이 아니다)
    #[test]
    fn each_monitor_waits_for_its_own_frames() {
        let mut run = Run::new(Fake::new(two(9122), |_, _, _| Act::Go), json!({"streams": [{"m": 0, "fit": [1280, 720]}, {"m": 1}]}));
        let n = MAX_INFLIGHT as usize;
        // 될 때까지 받기만 한다 (확인은 보내지 않는다)
        let take = |run: &mut Run, done: &dyn Fn(&Run) -> bool| {
            let t = Instant::now();
            loop {
                while let Ok(o) = run.rx.try_recv() {
                    run.got.push(o);
                }
                if done(run) {
                    return;
                }
                assert!(t.elapsed() < Duration::from_secs(30), "{} {}", of(&run.got, 0).len(), of(&run.got, 1).len());
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        take(&mut run, &|r| of(&r.got, 0).len() >= n && of(&r.got, 1).len() >= n);
        let mons = run.sh.sending();
        // 바쁜 PC에서는 여기까지 60fps로 보내지 못해 덜 바뀌는 화면으로 재어진다. 늘 바뀌던 화면으로 맞춰 놓고 기다리게 한다
        let start = {
            let mut l = run.sh.link.lock().unwrap();
            let now = Instant::now();
            for m in &mons {
                (0..100).for_each(|_| l.split.on_frame(m.key, 60, now));
            }
            now
        };
        // 2초 (안 바뀌는 화면이면 몫을 다 내주고도 남는 시간) 뒤에도 기다리는지: 그때부터 두 모니터가 한 바퀴를 온전히 더 돌 때까지
        let at = start + Duration::from_secs(2);
        take(&mut run, &|_| Instant::now() > at);
        let beat = |m: &Arc<Mon>| m.beat.load(Ordering::Relaxed);
        let from: Vec<u32> = mons.iter().map(beat).collect();
        take(&mut run, &|_| mons.iter().zip(&from).all(|(m, b)| beat(m).wrapping_sub(*b) >= 2));
        assert_eq!((of(&run.got, 0).len(), of(&run.got, 1).len()), (n, n));
        // 그 2초가 된 때의 몫 (지금으로 물으면 스레드가 늦게 돈 만큼 달라진다)
        let share = |m: &Arc<Mon>| run.sh.link.lock().unwrap().split.share(m.key, at).unwrap();
        let (a, b) = (share(&mons[0]), share(&mons[1]));
        assert!((a - 0.5).abs() < 1e-6 && (b - 0.5).abs() < 1e-6, "{a} {b}");
        // 인코더에 줄 화질(rate)도 이 몫대로. 이것은 지금으로 재므로, 늦게 재어져도 같게 기다린 때를 넉넉히 뒤로 해 둔다
        {
            let mut l = run.sh.link.lock().unwrap();
            let later = Instant::now() + Duration::from_secs(60);
            mons.iter().for_each(|m| l.split.hold(m.key, later));
            let (a, b, all) = (l.rate(mons[0].key).0, l.rate(mons[1].key).0, l.ctl.rate);
            assert!((a / all - 0.5).abs() < 1e-6 && (b / all - 0.5).abs() < 1e-6, "{} {}", a / all, b / all);
        }
        // 확인이 오면 이어서
        run.sh.acked.store(2 * n as u32, Ordering::Relaxed);
        assert!(run.until(10, |g| of(g, 0).len() >= n + 20 && of(g, 1).len() >= n + 20));
        check_order(&run.got, &[(0, "A"), (1, "B")]);
        run.end();
    }

    /// 여러 모니터가 함께 시작해도 키 프레임은 하나씩 엇갈려 나간다
    #[test]
    fn first_key_frames_do_not_go_out_together() {
        let mons = (0..4).map(|i| output(&format!("M{i}"), 9111, (i * 1920, 0, 1920, 1080), i == 0)).collect();
        let mut run = Run::new(Fake::new(mons, |_, _, _| Act::Go), json!({"streams": [{"m": 0}, {"m": 1}, {"m": 2}, {"m": 3}]}));
        assert!(run.until(10, |g| (0..4).all(|m| of(g, m).len() >= 20)));
        let mut at: Vec<f64> = (0..4).map(|m| of(&run.got, m)[0]).map(|b| {
            assert_eq!(b[1], 0x81);
            f64::from_le_bytes(b[6..14].try_into().unwrap())
        }).collect();
        at.sort_by(f64::total_cmp);
        assert!(at.windows(2).all(|w| w[1] - w[0] >= KEY_GAP_MIN.as_secs_f64() * 1000.0 - 2.0), "{at:?}");
        run.end();
    }

    #[test]
    fn one_stuck_monitor_does_not_stop_the_other() {
        let gpu = Fake::new(two(9112), |m, op, path| if m == "B" && op == Op::Encode && path == Path::Nvenc { Act::Hang } else { Act::Go });
        let mut run = Run::new(gpu, both());
        assert!(run.until(20, |g| of(g, 1).len() >= 20));
        // (B가 키 프레임 차례를 쥔 채 멈췄으면 A의 첫 프레임은 KEY_HOLD만큼 늦을 수 있다)
        // B가 멈춰 있던 5초 동안에도 A는 끊기지 않고, 처음 그대로 (키 프레임도 한 번)
        let at: Vec<f64> = of(&run.got, 0).iter().map(|b| f64::from_le_bytes(b[6..14].try_into().unwrap())).collect();
        let gap = at.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
        assert!(at.last().unwrap() - at[0] > 4500.0 && gap < 500.0, "{} {gap} {}", at.last().unwrap() - at[0], at.len());
        assert_eq!(of(&run.got, 0).iter().filter(|b| b[1] == 0x81).count(), 1);
        let video: Vec<(u64, String)> = msgs(&run.got, "video").iter().map(|v| (v["m"].as_u64().unwrap(), v["encoder"].as_str().unwrap().into())).collect();
        assert_eq!(video.iter().filter(|v| v.0 == 0).count(), 1);
        assert_eq!(video.last().unwrap(), &(1, "MediaFoundation".to_string()));
        assert_eq!(msgs(&run.got, "error").iter().map(|e| e["m"].as_u64()).collect::<Vec<_>>(), [Some(1)]);
        assert_eq!((run.left.load(Ordering::SeqCst), crate::encode::incidents(run.left)), (1, 1));
        // 멈췄던 스레드가 돌아와도 섞이지 않는다
        run.r.wake();
        run.go(500);
        assert_eq!(run.left.load(Ordering::SeqCst), 0);
        check_order(&run.got, &[(0, "A"), (1, "B")]);
        run.end();
    }

    #[test]
    fn all_monitors_stuck_together_count_as_one_problem() {
        // 멈춘 것은 모니터마다 따로 알아챈다 (저마다 5초를 센다) → B는 A보다 1.5초 뒤에 멈춰서 그만큼 떨어져 알아채게
        let first = std::sync::OnceLock::<Instant>::new();
        let gpu = Fake::new(two(9113), move |m, op, path| match (m, op, path) {
            ("A", Op::Encode, Path::Nvenc) => {
                first.get_or_init(Instant::now);
                Act::Hang
            }
            ("B", Op::Encode, Path::Nvenc) if first.get().is_some_and(|t| t.elapsed() >= Duration::from_millis(1500)) => Act::Hang,
            _ => Act::Go,
        });
        let mut run = Run::new(gpu, both());
        let (r, left) = (run.r.clone(), run.left);
        assert!(run.until(20, |_| left.load(Ordering::SeqCst) == 2));
        let n = of(&run.got, 1).len();
        assert!(run.until(10, |g| of(g, 0).len() >= 20 && of(g, 1).len() >= n + 20));
        // 스레드는 둘을 두고 갔지만 그래픽카드 인코더를 끊을지 정할 때는 한 번, 쉬는 시간도 한 번 몫
        assert_eq!((left.load(Ordering::SeqCst), crate::encode::incidents(left)), (2, 1));
        let hw = Hw { card: 9113, nvenc: true, codec: Codec::H264, fps: 60 };
        assert!(RESTS.lock().unwrap().left(hw, Instant::now()).unwrap() <= REST_FIRST);
        assert!(msgs(&run.got, "mon_off").is_empty()); // 자리는 넉넉하다
        check_order(&run.got, &[(0, "A"), (1, "B")]);
        r.wake();
        assert!(run.until_ms(500, |_| (left.load(Ordering::SeqCst), crate::encode::incidents(left)) == (0, 0)));
        run.end();
    }

    /// 두고 간 스레드가 많으면 마우스가 있는 모니터만 보내고, 줄어들면 다시 모두 보낸다
    #[test]
    fn short_of_slots_the_monitor_with_the_mouse_stays() {
        let gpu = Fake::new(two(9114), |_, _, _| Act::Go);
        let mut run = Run::new(gpu, both());
        assert!(run.until(10, |g| of(g, 0).len() >= 10 && of(g, 1).len() >= 10));
        run.left.store(5, Ordering::SeqCst); // 남은 자리 하나 (다른 접속에서 두고 간 것이라 치고)
        assert!(run.until(5, |g| msgs(g, "mon_off").len() == 1));
        let off = msgs(&run.got, "mon_off").pop().unwrap();
        assert!(off["m"] == 1 && off["msg"].is_string() && off.as_object().unwrap().len() == 3);
        run.go(300);
        let (a, b) = (of(&run.got, 0).len(), of(&run.got, 1).len());
        assert!(run.until_ms(700, |g| of(g, 0).len() > a + 20) && of(&run.got, 1).len() == b);
        // 마우스가 B로 가서 머물면 자리를 바꾼다
        *run.r.cursor.lock().unwrap() = (2000, 100, true, 0);
        assert!(run.until(10, |g| of(g, 1).len() >= b + 20));
        let mut all = on_off(&run.got);
        all[..2].sort(); // 처음 둘은 어느 쪽이 먼저여도 된다
        assert_eq!(all, [(0, true), (1, true), (1, false), (0, false), (1, true)]);
        // 자리가 하나도 없어도 잘 돌고 있는 마우스 쪽은 그대로
        run.left.store(6, Ordering::SeqCst);
        run.go(500);
        let b = of(&run.got, 1).len();
        assert!(run.until_ms(500, |g| of(g, 1).len() > b + 10));
        run.left.store(0, Ordering::SeqCst);
        let a = of(&run.got, 0).len();
        assert!(run.until(5, |g| of(g, 0).len() >= a + 20));
        assert_eq!(on_off(&run.got).last(), Some(&(0, true)));
        // 켜졌다가 또 쉬면 또 알린다
        run.left.store(5, Ordering::SeqCst);
        assert!(run.until(5, |g| on_off(g).last() == Some(&(0, false))));
        check_order(&run.got, &[(0, "A"), (1, "B")]);
        assert_eq!(run.r.twice.load(Ordering::SeqCst), 0);
        run.end();
    }

    /// 드라이버가 계속 멈추면: 두고 간 스레드는 MAX_LEFT를 넘지 않고, 모니터마다 세 번까지만 해 본다
    #[test]
    fn stuck_threads_never_go_over_the_limit() {
        let mons = (0..4).map(|i| output(&format!("M{i}"), 9115, (i * 1920, 0, 1920, 1080), i == 0)).collect();
        let gpu = Fake::new(mons, |_, op, path| if op == Op::Encode && path != Path::Cpu { Act::Hang } else { Act::Go });
        let mut run = Run::new(gpu, json!({"streams": [{"m": 0}, {"m": 1}, {"m": 2}, {"m": 3}]}));
        // 넷이 함께 멈추면 남은 두 자리에서 둘만 다시 해 보고, 그 둘도 멈추면(여섯) 아무도 만들지 않는다
        let (t, mut most) = (Instant::now(), 0);
        while t.elapsed() < Duration::from_secs(14) {
            run.go(50);
            most = most.max(run.left.load(Ordering::SeqCst));
        }
        assert_eq!((most, run.left.load(Ordering::SeqCst)), (MAX_LEFT, MAX_LEFT));
        assert!(bins(&run.got).is_empty());
        let mut off = on_off(&run.got);
        off.sort();
        assert_eq!(off, [(0, false), (1, false), (2, false), (3, false)]); // 한 번씩, 한 장도 못 보냈으므로 켜졌다고 하지 않는다
        // 돌아오면 다시 (모두 CPU나 다음 방법으로)
        run.r.wake();
        assert!(run.until(10, |g| (0..4).all(|m| of(g, m).len() >= 5)));
        assert_eq!(run.left.load(Ordering::SeqCst), 0);
        assert!(run.end() < Duration::from_secs(6));
    }

    /// 동시에 열 수 있는 인코더가 모자라면 그 모니터만 다음 방법으로. 멈춘 것이 아니므로 쉬게 하지 않는다
    #[test]
    fn encoder_that_does_not_open_moves_only_that_monitor() {
        let gpu = Fake::new(two(9116), |_, _, _| Act::Go);
        gpu.r.encs_max.store(1, Ordering::SeqCst);
        let mut start = both();
        start["codec"] = json!("hevc");
        let mut run = Run::new(gpu, start);
        assert!(run.until(10, |g| of(g, 0).len() >= 30 && of(g, 1).len() >= 30));
        let mut enc: Vec<String> = msgs(&run.got, "video").iter().map(|v| format!("{} {}", v["codec"].as_str().unwrap(), v["encoder"].as_str().unwrap())).collect();
        enc.sort();
        assert_eq!(enc, ["h264 Cpu", "hevc Nvenc"]);
        // H.264로 바뀐 모니터만 알린다. 두고 간 것도 쉬는 것도 없음
        let cpu = msgs(&run.got, "video").iter().find(|v| v["encoder"] == "Cpu").unwrap()["m"].as_u64();
        assert_eq!(msgs(&run.got, "error").iter().map(|e| e["m"].as_u64()).collect::<Vec<_>>(), [cpu]);
        assert_eq!(run.left.load(Ordering::SeqCst), 0);
        for (nvenc, codec) in [(true, Codec::Hevc), (false, Codec::Hevc), (true, Codec::H264), (false, Codec::H264)] {
            assert!(RESTS.lock().unwrap().left(Hw { card: 9116, nvenc, codec, fps: 60 }, Instant::now()).is_none());
        }
        check_order(&run.got, &[(0, "A"), (1, "B")]);
        run.end();
    }

    /// 한 모니터의 인코더가 끝내 안 되면 그 모니터만 mon_off를 한 번 보내고, 다시 나올 때 첫 프레임 바로 앞에 video를 보낸다
    #[test]
    fn monitor_without_any_encoder_says_so_once() {
        // 0: 열리지만 한 장도 못 냄, 1: 열리지도 않음, 2: 잘 됨
        let how = Arc::new(AtomicU32::new(0));
        let h = how.clone();
        let gpu = Fake::new(two(9121), move |m, op, _| match (m, op, h.load(Ordering::SeqCst)) {
            ("B", Op::Encode, 0) | ("B", Op::Open, 1) => Act::Fail,
            _ => Act::Go,
        });
        let mut run = Run::new(gpu, both()).quick();
        let r = run.r.clone();
        let tries = |op| r.log.lock().unwrap().iter().filter(|x| x.0 == "B" && x.1 == op).count();
        assert!(run.until(10, |g| on_off(g).contains(&(1, false))));
        let (b, once) = (run.sh.mon(&json!(1)).unwrap(), tries(Op::Encode));
        // RETRY_ALL(5초) 뒤에 처음부터 다시 해 보고 또 안 돼도 조용히. 그동안 A는 그대로 나온다
        assert!(run.until_ms(RETRY_ALL.as_millis() as u64 + 700, |g| tries(Op::Encode) == 2 * once && of(g, 0).len() > 200));
        run.turns(&b, 3);
        assert_eq!(on_off(&run.got).iter().filter(|x| x.0 == 1).collect::<Vec<_>>(), [&(1, false)]);
        assert!(of(&run.got, 1).is_empty());
        assert!(msgs(&run.got, "error").is_empty());
        // start를 다시 받으면 아직 꺼져 있다고 한 번 더 (보기가 상태를 새로 만들었을 수 있다). 새 fps는 바로 해 본다
        how.store(1, Ordering::SeqCst);
        let mut s = both();
        s["fps"] = json!(30);
        let opens = tries(Op::Open);
        run.sh.set(Settings::from_json(&s, None));
        let told = |g: &[Out]| on_off(g).iter().filter(|x| x.0 == 1).count();
        assert!(run.until_ms(700, |g| tries(Op::Open) > opens && told(g) == 2));
        run.turns(&b, 3);
        assert_eq!(told(&run.got), 2);
        how.store(2, Ordering::SeqCst);
        s["fps"] = json!(50);
        run.sh.set(Settings::from_json(&s, None));
        assert!(run.until(10, |g| of(g, 1).len() >= 10));
        assert_eq!(on_off(&run.got).iter().filter(|x| x.0 == 1).map(|x| x.1).collect::<Vec<_>>(), [false, false, false, true]);
        // video 바로 다음에 그 모니터의 키 프레임
        let video = run.got.iter().position(|o| matches!(o, Out::Json(s) if s.contains("\"video\"") && s.contains("\"m\":1"))).unwrap();
        let first = run.got.iter().position(|o| matches!(o, Out::Bin(b) if b[14] == 1)).unwrap();
        assert!(video < first && matches!(&run.got[first], Out::Bin(b) if b[1] == 0x81));
        assert_eq!(run.left.load(Ordering::SeqCst), 0);
        run.end();
    }

    /// 보기를 바꾸는 동안 같은 모니터를 두 번 캡처하려 하지 않는다
    #[test]
    fn views_switch_without_capturing_twice() {
        let mut run = Run::new(Fake::new(two(9117), |_, _, _| Act::Go), json!({"monitor": 1}));
        assert!(run.until(10, |g| bins(g).len() >= 10));
        assert!(bins(&run.got).iter().all(|b| b[1] & MULTI == 0 && &b[14..] == b"B"));
        // 한 대 → 두 대
        run.sh.set(Settings::from_json(&both(), None));
        assert!(run.until(10, |g| of(g, 0).len() >= 10 && of(g, 1).len() >= 10));
        let n = bins(&run.got).iter().position(|b| b[1] & MULTI != 0).unwrap();
        assert!(bins(&run.got)[n..].iter().all(|b| b[1] & MULTI != 0)); // 바뀐 뒤에 옛 모양이 섞이지 않는다
        // 칸 하나의 크기만 바뀜 → 스레드는 그대로 (순번이 이어짐), 그 모니터만 새 크기로
        let mut s = both();
        s["streams"][1]["fit"] = json!([320, 180]);
        run.sh.set(Settings::from_json(&s, None));
        assert!(run.until(10, |g| msgs(g, "video").iter().any(|v| v["m"] == 1 && v["w"] == 320)));
        run.go(200);
        assert_eq!(msgs(&run.got, "video").iter().filter(|v| v["m"] == 0).count(), 1);
        assert_eq!(of(&run.got, 0).iter().filter(|b| b[1] == 0x81).count(), 1);
        check_order(&run.got, &[]);
        assert!(of(&run.got, 1).iter().enumerate().all(|(i, b)| b[15] == (i + 1) as u8));
        // A를 끈다 → B는 끊기지 않는다
        run.sh.set(Settings::from_json(&json!({"streams": [{"m": 1}]}), None));
        run.go(500);
        let a = of(&run.got, 0).len();
        run.go(500);
        assert_eq!(of(&run.got, 0).len(), a);
        assert!(of(&run.got, 1).iter().enumerate().all(|(i, b)| b[15] == (i + 1) as u8));
        // 두 대 → 한 대 → 두 대를 빠르게
        for i in 0..6 {
            run.sh.set(Settings::from_json(&if i % 2 == 0 { json!({"monitor": 0}) } else { both() }, None));
            run.go(60);
        }
        let n = run.got.len();
        assert!(run.until(10, |g| of(&g[n..], 0).len() >= 10 && of(&g[n..], 1).len() >= 10));
        check_order(&run.got, &[]);
        assert_eq!(run.r.twice.load(Ordering::SeqCst), 0);
        let r = run.r.clone();
        run.end();
        assert!(r.caps.lock().unwrap().is_empty());
    }

    /// 모니터가 빠지거나 번호가 바뀌어도 보내던 모니터는 그대로, 빠진 모니터 자리에 다른 화면을 보내지 않는다
    #[test]
    fn monitors_keep_their_number_when_the_list_changes() {
        let lost = Arc::new(AtomicBool::new(false));
        let l = lost.clone();
        let mut mons = two(9118);
        (mons[0].id, mons[1].id) = (Some("aa".into()), Some("bb".into()));
        // lost면 A의 캡처를 잃는다
        let gpu = Fake::new(mons.clone(), move |m, op, _| if m == "A" && op == Op::Acquire && l.swap(false, Ordering::SeqCst) { Act::Fail } else { Act::Go });
        let mut run = Run::new(gpu, json!({"streams": [{"m": 0, "id": "aa"}, {"m": 1}]}));
        assert!(run.until(10, |g| of(g, 0).len() >= 10 && of(g, 1).len() >= 10));
        assert_eq!(msgs(&run.got, "monitors")[0]["list"][1]["id"], "bb");
        // A가 빠지고 B가 0번이 됨
        mons[1].name = "B".into();
        *run.r.mons.lock().unwrap() = vec![mons[1].clone()];
        lost.store(true, Ordering::SeqCst);
        assert!(run.until(10, |g| on_off(g).contains(&(0, false))));
        assert_eq!(msgs(&run.got, "monitors").len(), 2);
        assert!(of(&run.got, 1).iter().enumerate().all(|(i, b)| b[15] == (i + 1) as u8 && &b[16..] == b"B"));
        assert!(of(&run.got, 0).iter().all(|b| &b[16..] == b"A"));
        // 다시 꽂으면 이어서
        *run.r.mons.lock().unwrap() = vec![mons[1].clone(), mons[0].clone()];
        let a = of(&run.got, 0).len();
        assert!(run.until(10, |g| of(g, 0).len() >= a + 10));
        // 번호로만 요청한 것은 새 목록의 번호로 다시 요청하면 그 모니터로
        run.sh.set(Settings::from_json(&json!({"streams": [{"m": 0}, {"m": 1}]}), None));
        let n = run.got.len();
        assert!(run.until(10, |g| of(&g[n..], 0).iter().any(|b| &b[16..] == b"B") && of(&g[n..], 1).iter().any(|b| &b[16..] == b"A")));
        assert_eq!(run.r.twice.load(Ordering::SeqCst), 0);
        run.end();
    }

    /// 한 모니터가 드라이버 안에서 멈춘 채로 접속을 끝내도, 그 모니터만 꺼도 오래 기다리지 않는다
    #[test]
    fn stuck_monitor_does_not_hold_up_the_end() {
        let gpu = Fake::new(two(9119), |m, op, _| if m == "B" && op == Op::Encode { Act::Hang } else { Act::Go });
        let mut run = Run::new(gpu, both());
        let (r, left) = (run.r.clone(), run.left);
        let stuck = |n: usize| r.log.lock().unwrap().iter().filter(|x| x.0 == "B" && x.1 == Op::Encode).count() == n;
        assert!(run.until(10, |g| of(g, 0).len() >= 10 && stuck(1)));
        let b = run.sh.mon(&json!(1)).unwrap();
        run.sh.set(Settings::from_json(&json!({"streams": [{"m": 0}]}), None)); // B를 끔
        assert!(run.until(10, |_| b.off.load(Ordering::Relaxed)));
        // 움직임이 없어서(5초) 두고 가는 것이 아니라 껐기 때문에 두고 간다: 움직이는 것처럼 보이게 해도
        let t = waited(|| {
            b.beat.fetch_add(1, Ordering::Relaxed);
            left.load(Ordering::SeqCst) == 1
        });
        assert!(t < Duration::from_millis(4500), "{t:?}");
        run.sh.set(Settings::from_json(&both(), None)); // 다시 켬 → 또 멈춤
        assert!(run.until(5, |_| stuck(2)));
        assert!(run.end() < Duration::from_secs(6));
        assert_eq!(left.load(Ordering::SeqCst), 2);
        r.wake();
    }

    /// 세 번 멈춘 모니터는 번호나 id를 바꿔 다시 요청해도 더 해 보지 않는다. 다른 모니터는 그대로 나온다
    #[test]
    fn three_stops_are_remembered_whatever_the_request_looks_like() {
        let mut mons = two(9131);
        (mons[0].id, mons[1].id) = (Some("aa".into()), Some("bb".into()));
        let tries = Arc::new(AtomicU32::new(0));
        let t = tries.clone();
        let gpu = Fake::new(mons, move |m, op, _| if m == "B" && op == Op::Encode { t.fetch_add(1, Ordering::SeqCst); Act::Hang } else { Act::Go });
        let mut run = Run::new(gpu, json!({"streams": [{"m": 0}, {"m": 1}]}));
        // 멈출 때마다 요청을 바꾼다 (멈춘 스레드를 두고 가는 것은 5초쯤 걸린다)
        for (n, ask) in [json!([{"m": 0}, {"m": 1, "id": "bb"}]), json!([{"m": 0}, {"m": 5, "id": "bb"}])].into_iter().enumerate() {
            let (left, at) = (run.left, Instant::now());
            while left.load(Ordering::SeqCst) <= n && at.elapsed() < Duration::from_secs(12) {
                run.go(50);
            }
            run.sh.set(Settings::from_json(&json!({"streams": ask}), None));
        }
        assert!(run.until(14, |g| on_off(g).contains(&(5, false))));
        assert_eq!((tries.load(Ordering::SeqCst), run.left.load(Ordering::SeqCst)), (3, 3));
        // 이제 무엇으로 요청해도 바로 꺼졌다고만 한다
        for ask in [json!({"m": 1}), json!({"m": 9, "id": "bb"}), json!({"m": 1, "id": "bb"})] {
            let (n, m) = (run.got.len(), ask["m"].as_u64().unwrap());
            run.sh.set(Settings::from_json(&json!({"streams": [{"m": 0}, ask]}), None));
            assert!(run.until(5, |g| on_off(&g[n..]).contains(&(m, false))));
        }
        let a = of(&run.got, 0).len();
        assert!(run.until(5, |g| of(g, 0).len() >= a + 10));
        assert_eq!((tries.load(Ordering::SeqCst), run.left.load(Ordering::SeqCst)), (3, 3));
        run.r.wake();
        run.end();
    }

    /// 번호는 그대로인데 다른 모니터(id)로 바꾸면 집합이 바뀐 것이다 → 몫이 달라지므로 남은 모니터도 새로 연다. 같은 요청이면 그대로 둔다
    #[test]
    fn another_monitor_under_the_same_number_is_a_new_set() {
        let mut mons = two(9132);
        mons.push(output("C", 9132, (4000, 0, 1920, 1080), false));
        for (o, id) in mons.iter_mut().zip(["aa", "bb", "cc"]) {
            o.id = Some(id.into());
        }
        let ask = |id: &str| Settings::from_json(&json!({"streams": [{"m": 0, "id": "aa"}, {"m": 1, "id": id}]}), None);
        let mut run = Run::new(Fake::new(mons, |_, _, _| Act::Go), json!({"streams": [{"m": 0, "id": "aa"}, {"m": 1, "id": "bb"}]}));
        assert!(run.until(10, |g| of(g, 0).len() >= 10 && of(g, 1).len() >= 10));
        let videos = |g: &[Out], m: u64| msgs(g, "video").iter().filter(|v| v["m"] == m).count();
        run.sh.set(ask("bb"));
        run.go(500);
        assert_eq!((videos(&run.got, 0), videos(&run.got, 1)), (1, 1));
        run.sh.set(ask("cc"));
        assert!(run.until(10, |g| of(g, 1).iter().any(|b| &b[16..] == b"C") && videos(g, 0) == 2));
        assert_eq!(run.r.twice.load(Ordering::SeqCst), 0);
        run.end();
    }

    /// 한 대만 볼 때도 캡처를 잃은 순간 목록이 달라졌으면 알린다. 같은 목록은 두 번 보내지 않는다
    #[test]
    fn single_view_hears_about_a_changed_list() {
        let act = Arc::new(AtomicU32::new(0)); // 1: 캡처를 한 번 잃음, 2: 잃고 다시 못 엶
        let a = act.clone();
        let mons = two(9133);
        let gpu = Fake::new(mons.clone(), move |_, op, _| match op {
            Op::Acquire if a.compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() || a.load(Ordering::SeqCst) == 2 => Act::Fail,
            Op::Capture if a.load(Ordering::SeqCst) == 2 => Act::Fail,
            _ => Act::Go,
        });
        let mut run = Run::new(gpu, json!({"monitor": 0}));
        let names = |g: &[Out]| -> Vec<String> {
            let name = |m: &serde_json::Value| m["name"].as_str().unwrap().to_string();
            msgs(g, "monitors").iter().map(|m| m["list"].as_array().unwrap().iter().map(name).collect()).collect()
        };
        let shows = |g: &[Out], n: usize, mon: i64| msgs(g, "video").len() == n && msgs(g, "video")[n - 1]["monitor"] == mon;
        assert!(run.until(10, |g| bins(g).len() >= 5));
        assert_eq!(names(&run.got), ["AB"]);
        // 목록이 그대로면 (잠금 화면 등) 아무것도 알리지 않는다
        act.store(1, Ordering::SeqCst);
        assert!(run.until(5, |g| shows(g, 2, 0)));
        assert_eq!(names(&run.got), ["AB"]);
        // B를 뽑음 → 다시 꽂음 → 순서가 바뀜: 캡처를 다시 열기 전에 한 번씩
        for (n, (list, want)) in [(vec![0], "A"), (vec![0, 1], "AB"), (vec![1, 0], "BA")].into_iter().enumerate() {
            *run.r.mons.lock().unwrap() = list.iter().map(|&i: &usize| mons[i].clone()).collect();
            act.store(1, Ordering::SeqCst);
            assert!(run.until(5, |g| shows(g, n + 3, 0)));
            assert_eq!(names(&run.got).last().unwrap(), want);
        }
        let at = |g: &[Out], t: &str| g.iter().rposition(|o| matches!(o, Out::Json(s) if s.contains(t))).unwrap();
        assert!(at(&run.got, "\"monitors\"") < at(&run.got, "\"video\""));
        assert_eq!(names(&run.got), ["AB", "A", "AB", "BA"]);
        // 잠깐 하나도 없다가 같은 목록으로 돌아오면 알릴 것이 없다
        let keep = std::mem::take(&mut *run.r.mons.lock().unwrap());
        act.store(1, Ordering::SeqCst);
        run.go(450); // (잃고 나서 0.3초 뒤에 다시 열어 본다 → "모니터가 없음")
        *run.r.mons.lock().unwrap() = keep.clone();
        assert!(run.until(5, |g| shows(g, 6, 0)));
        assert_eq!(names(&run.got), ["AB", "A", "AB", "BA"]);
        // 다시 못 여는 동안 바뀐 것도 한 번만
        act.store(2, Ordering::SeqCst);
        run.go(700);
        *run.r.mons.lock().unwrap() = vec![keep[1].clone()];
        run.go(1200);
        act.store(0, Ordering::SeqCst);
        assert!(run.until(5, |g| shows(g, 7, 0)));
        assert_eq!(names(&run.got), ["AB", "A", "AB", "BA", "A"]);
        run.end();
    }

    /// 온 순서대로 메시지의 종류 (통계·커서 말고, 영상은 이어진 것을 하나로)
    fn kinds(got: &[Out]) -> Vec<String> {
        let mut v: Vec<String> = got.iter().filter_map(|o| match o {
            Out::Json(s) => serde_json::from_str::<serde_json::Value>(s).ok()?["t"].as_str().map(String::from),
            _ => Some("영상".into()),
        }).filter(|t| t != "hstat" && t != "cur").collect();
        v.dedup();
        v
    }

    /// 화면이 없어지면 캡처도 잃는 가짜
    fn gpu_that_follows(mons: Vec<OutputInfo>) -> Arc<Fake> {
        let gpu = Fake::new(mons, |_, _, _| Act::Go);
        let r = Arc::downgrade(&gpu.r);
        *gpu.r.act.lock().unwrap() = Arc::new(move |name, op, _| {
            let on = r.upgrade().is_some_and(|r| r.mons.lock().unwrap().iter().any(|m| m.name == name));
            if on || op != Op::Acquire { Act::Go } else { Act::Fail }
        });
        gpu
    }

    /// 모니터 없이 시작한 호스트: 접속에 한 번 알리고, 모니터가 생기면 영상을 기다리게 하지 않고 인코더 목록을 새로 알린다
    #[test]
    fn host_that_started_without_monitors_finds_its_encoders_later() {
        let gpu = gpu_that_follows(vec![]);
        gpu.r.probe_ms.store(100, Ordering::SeqCst);
        let codecs = Encoders::open_on(gpu.clone(), Duration::from_millis(200));
        assert_eq!(codecs.get(), (Codecs::default(), 0));
        let t = Instant::now();
        let mut run = Run::with(gpu, json!({"codec": "hevc"}), codecs.clone());
        let r = run.r.clone();
        // 2초 안에는 알리지 않고, 5초보다 늦지도 않다 (0.5초마다 한 바퀴 → 10바퀴 안에)
        assert!(run.until(30, |g| !g.is_empty() && kinds(g) != ["monitors"]));
        let mon = run.sh.sending()[0].clone();
        let (t, n) = (t.elapsed(), mon.beat.load(Ordering::Relaxed));
        assert!(t >= Duration::from_secs(2) && n <= 10, "{t:?} {n} {:?}", kinds(&run.got));
        assert!(run.until(3, |g| !msgs(g, "no_display").is_empty()));
        run.turns(&mon, 3);
        // 예전 뷰어가 아는 알림이 먼저, 그다음 no_display. 이어지는 동안 한 번만
        assert_eq!(kinds(&run.got), ["monitors", "error", "no_display"]);
        assert!(msgs(&run.got, "error")[0]["msg"].as_str().unwrap().ends_with("\n모니터가 없음"));
        // 하나 생김: 살피는 것이 끝나지 않아도 영상은 바로 나가고, 로그인에 쓸 목록도 바로 읽힌다
        let users = Arc::strong_count(&codecs);
        r.probe_hold.store(true, Ordering::SeqCst);
        run.got.clear();
        *r.mons.lock().unwrap() = two(9140);
        assert!(run.until(2, |g| bins(g).len() > 20));
        assert!(run.until(20, |_| r.probing.load(Ordering::SeqCst)));
        assert!(codecs.get().0.is_empty() && r.probing.load(Ordering::SeqCst));
        assert_eq!(msgs(&run.got, "video")[0]["codec"], "h264"); // 아직 모르는 코덱
        // 접속도 살피려다가 이미 살피는 중이라 그만둔 다음에 끝내 준다
        assert!(run.until(20, |_| Arc::strong_count(&codecs) == users));
        r.probe_hold.store(false, Ordering::SeqCst);
        assert!(run.until(3, |g| !msgs(g, "codecs").is_empty()));
        assert_eq!(kinds(&run.got)[..3], ["monitors", "video", "영상"]);
        assert_eq!(msgs(&run.got, "codecs"), [json!({"t": "codecs", "codecs": some_codecs().to_json()})]);
        // 이제 고를 수 있다
        run.sh.set(Settings::from_json(&json!({"codec": "hevc"}), None));
        assert!(run.until(3, |g| msgs(g, "video").last().unwrap()["codec"] == "hevc"));
        run.go(500);
        assert_eq!((msgs(&run.got, "codecs").len(), msgs(&run.got, "monitors").len(), codecs.get()), (1, 1, (some_codecs(), 1)));
        assert_eq!(r.probes.load(Ordering::SeqCst), 2); // 시작할 때와 생긴 뒤에 한 번씩
        run.end();
    }

    /// 모니터가 있는 PC: 시작할 때 한 번만 살피고, 지켜보는 스레드도 없다
    #[test]
    fn host_with_monitors_probes_once() {
        let gpu = gpu_that_follows(two(9141));
        let codecs = Encoders::open_on(gpu.clone(), Duration::from_millis(50));
        assert_eq!((codecs.get(), Arc::strong_count(&codecs)), ((some_codecs(), 0), 1));
        let mut run = Run::with(gpu, json!({}), codecs);
        assert!(run.until(5, |g| bins(g).len() > 20));
        run.go(500);
        assert_eq!((kinds(&run.got), run.r.probes.load(Ordering::SeqCst)), (vec!["monitors".into(), "video".into(), "영상".into()], 1));
        run.end();
    }

    /// 접속이 없어도 지켜보던 스레드가 알아내고 끝난다. 접속이 먼저 살폈으면 다시 살피지 않는다
    #[test]
    fn waiting_thread_probes_once_or_leaves_it_to_the_session() {
        let gpu = gpu_that_follows(vec![]);
        let codecs = Encoders::open_on(gpu.clone(), Duration::from_millis(100));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!((codecs.get(), gpu.r.probes.load(Ordering::SeqCst)), ((Codecs::default(), 0), 1));
        *gpu.r.mons.lock().unwrap() = two(9145);
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!((codecs.get(), gpu.r.probes.load(Ordering::SeqCst)), ((some_codecs(), 1), 2));
        assert_eq!(Arc::strong_count(&codecs), 1, "지켜보던 스레드가 끝나지 않음");

        let gpu = gpu_that_follows(vec![]);
        let codecs = Encoders::open_on(gpu.clone(), Duration::from_millis(400));
        std::thread::sleep(Duration::from_millis(100)); // 기다리기 시작한 다음에
        *gpu.r.mons.lock().unwrap() = two(9144);
        codecs.look(&*gpu);
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!((codecs.get(), gpu.r.probes.load(Ordering::SeqCst)), ((some_codecs(), 1), 2));
        assert_eq!(Arc::strong_count(&codecs), 1, "지켜보던 스레드가 끝나지 않음");
    }

    /// 쓰는 중에 모두 없어졌다가 돌아옴: 없어질 때마다 한 번 알리고, 돌아오면 목록이 그대로여도 monitors와 codecs를 보낸다
    #[test]
    fn monitors_that_all_go_away_are_told_once_and_come_back() {
        let gpu = gpu_that_follows(two(9142));
        let codecs = Encoders::open_on(gpu.clone(), Duration::from_millis(50));
        let mut run = Run::with(gpu, json!({}), codecs);
        assert!(run.until(5, |g| bins(g).len() > 20));
        for (card, probes) in [(9142, 1), (9143, 2)] {
            run.r.mons.lock().unwrap().clear();
            run.go(200);
            run.got.clear();
            assert!(run.until(5, |g| !msgs(g, "no_display").is_empty()));
            run.go(1200);
            assert_eq!(kinds(&run.got), ["error", "no_display"]);
            run.got.clear();
            *run.r.mons.lock().unwrap() = two(card);
            assert!(run.until(5, |g| bins(g).len() > 20 && !msgs(g, "codecs").is_empty()));
            run.go(300);
            assert_eq!((msgs(&run.got, "monitors").len(), msgs(&run.got, "codecs").len(), msgs(&run.got, "error").len()), (1, 1, 0));
            assert_eq!(kinds(&run.got)[0], "monitors");
            // 같은 그래픽카드면 다시 살피지 않는다
            assert_eq!(run.r.probes.load(Ordering::SeqCst), probes);
        }
        run.end();
    }

    /// 잠깐 빈 것은 알리지 않는다 (잠금 화면, 해상도 바꾸기). 알리기까지의 시간은 빌 때마다 처음부터
    #[test]
    fn short_gaps_are_not_told() {
        let mut run = Run::new(gpu_that_follows(two(9144)), json!({}));
        let r = run.r.clone();
        assert!(run.until(5, |g| bins(g).len() > 20));
        run.got.clear();
        for _ in 0..2 {
            // 없어진 것을 호스트가 처음 본 때부터 2초 (이 스레드가 재면 늦게 깨어난 만큼 길어진다)
            *r.back.lock().unwrap() = Some((Duration::from_secs(2), two(9144)));
            r.mons.lock().unwrap().clear();
            assert!(run.until(5, |_| r.back.lock().unwrap().is_none()));
            let n = bins(&run.got).len();
            assert!(run.until(3, |g| bins(g).len() > n + 20));
        }
        assert_eq!(kinds(&run.got).into_iter().filter(|k| k != "영상").collect::<Vec<_>>(), ["video", "video"]);
        run.end();
    }

    /// 여러 대를 볼 때도 접속에 한 번만. 칸마다의 mon_off는 예전 그대로이고, 영상 정보에 모니터의 id가 있다
    #[test]
    fn many_views_hear_once_that_no_monitor_is_left() {
        let list = || {
            let mut l = two(9145);
            (l[0].id, l[1].id) = (Some("aa".into()), Some("bb".into()));
            l
        };
        let gpu = gpu_that_follows(list());
        let codecs = Encoders::open_on(gpu.clone(), Duration::from_millis(50));
        let mut run = Run::with(gpu, json!({"streams": [{"m": 0, "id": "aa"}, {"m": 1, "id": "bb"}]}), codecs);
        assert!(run.until(5, |g| of(g, 0).len() > 20 && of(g, 1).len() > 20));
        let mut ids: Vec<_> = msgs(&run.got, "video").iter().map(|v| (v["m"].as_u64(), v["id"].as_str().map(String::from))).collect();
        ids.sort();
        assert_eq!(ids, [(Some(0), Some("aa".into())), (Some(1), Some("bb".into()))]);
        // 한 대만 없어진 것은 no_display가 아니다
        run.got.clear();
        run.r.mons.lock().unwrap().pop();
        run.go(4500);
        assert_eq!((msgs(&run.got, "mon_off").len(), msgs(&run.got, "no_display").len()), (1, 0));
        run.r.mons.lock().unwrap().clear();
        run.go(200);
        run.got.clear();
        run.go(5000);
        assert_eq!((msgs(&run.got, "no_display").len(), on_off(&run.got), msgs(&run.got, "error").len()), (1, vec![(0, false)], 0));
        run.got.clear();
        *run.r.mons.lock().unwrap() = list();
        assert!(run.until(5, |g| of(g, 0).len() > 20 && of(g, 1).len() > 20 && !msgs(g, "codecs").is_empty()));
        assert_eq!((msgs(&run.got, "monitors").len(), msgs(&run.got, "codecs").len(), kinds(&run.got)[0].as_str()), (1, 1, "monitors"));
        run.end();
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
        let h = spawn_on(gpu, settings(None, 1.0), sh.clone(), out, some_codecs().into());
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
        let h = spawn_on(gpu, settings(None, 1.0), sh.clone(), out, some_codecs().into());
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
        Settings { monitor: 0, fps: 60, bitrate_mbps: 20.0, scale, codec: "h264".into(), fit, streams: vec![] }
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
        let (sh, mon) = (Shared::default(), Mon::default());
        let (out, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let old = Turn { plan: &plan, sh: &sh, mon: &mon, out: &out, n: 0 };
        assert!(old.plan().is_some() && old.json(json!({"t": "video"})) && rx.try_recv().is_ok());
        old.step(AT_ENCODE);
        // 바깥에서 버리고 새 스레드를 만듦
        mon.turn.fetch_add(2, Ordering::SeqCst);
        let new = Turn { plan: &plan, sh: &sh, mon: &mon, out: &out, n: 2 };
        new.step(AT_CAPTURE);
        old.step(AT_ENCODE);
        assert_eq!(mon.step.load(Ordering::Relaxed), AT_CAPTURE);
        assert!(!old.alive() && old.plan().is_none());
        assert!(!old.send(Out::Bin(vec![1])) && !old.json(json!({"t": "video"})) && rx.try_recv().is_err());
        assert!(new.send(Out::Bin(vec![2])) && rx.try_recv().is_ok());
        // 영상도: 버려진 스레드는 순번도 쓰지 않는다
        assert!(!old.frame(1, true, 0.0, b"x", 60) && rx.try_recv().is_err() && sh.produced.load(Ordering::Relaxed) == 0);
        assert!(new.frame(1, true, 0.0, b"x", 60) && rx.try_recv().is_ok() && sh.produced.load(Ordering::Relaxed) == 1);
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
        let (sh, mon) = (Shared::default(), Mon::default());
        assert!(matches!(watch(std::thread::spawn(|| false), &sh, &mon), End::Done));
        assert!(matches!(watch(std::thread::spawn(|| true), &sh, &mon), End::Again));
        // 움직임이 없으면 멈춘 것 (STUCK번 × 50ms = 5초)
        let (_tx, rx) = std::sync::mpsc::channel::<()>(); // 시험이 끝날 때까지 돌아오지 않는다
        let h = std::thread::spawn(move || rx.recv().is_ok());
        let (end, t) = watching(h, &Arc::new(sh), &Arc::new(mon)).join().unwrap();
        assert!(matches!(end, End::Stuck) && t >= WATCH * STUCK && t < Duration::from_secs(12), "{t:?}");
    }

    /// 접속에서처럼 지켜보는 스레드를 따로 두고, 걸린 시간도 그 스레드에서 잰다
    fn watching(h: std::thread::JoinHandle<bool>, sh: &Arc<Shared>, mon: &Arc<Mon>) -> std::thread::JoinHandle<(End, Duration)> {
        let (s, m) = (sh.clone(), mon.clone());
        let w = std::thread::Builder::new().name("stream-guard".into()).spawn(move || {
            on_time();
            let t = Instant::now();
            (watch(h, &s, &m), t.elapsed())
        });
        w.unwrap()
    }

    #[test]
    fn closing_does_not_wait_for_a_stuck_thread() {
        let (sh, mon) = (Arc::new(Shared::default()), Arc::new(Mon::default()));
        sh.closed.store(true, Ordering::Relaxed);
        let (_tx, rx) = std::sync::mpsc::channel::<()>(); // 시험이 끝날 때까지 돌아오지 않는다
        let h = std::thread::spawn(move || rx.recv().is_ok());
        let w = watching(h, &sh, &mon);
        // 움직임이 없어서(5초) 두고 가는 것이 아니라 끝났기 때문에 두고 간다: 움직이는 것처럼 보이게 해도
        waited(|| {
            mon.beat.fetch_add(1, Ordering::Relaxed);
            w.is_finished()
        });
        let (end, t) = w.join().unwrap();
        assert!(matches!(end, End::Stuck) && t < Duration::from_secs(6), "{t:?}");
    }
}
