//! 소리 재생: 호스트가 보내는 PCM(48kHz, 16비트, 스테레오) → WASAPI(cpal).
//!
//! 영상이 회선을 거의 채우면 소리 패킷도 늦었다가 몰려서 온다 (13차 시험: 휴대폰 데이터 99fps·21.9Mbps에서 40초에 15번 끊김).
//! 소리 전용 연결(net.rs)로 호스트 쪽 대기열은 건너뛰지만, 회선 안에 쌓이는 것은 남는다 (16차). 그래서 버퍼에 쌓아 둘 양(목표)을
//! 길에 맞춰 스스로 정한다:
//! - 패킷이 '제때'보다 얼마나 늦게 오는지 잰다 (가장 일찍 온 때 기준, 소리 시간으로). 최근 가장 늦었던 만큼 + 25ms가
//!   목표 (40~120ms, 10ms 단위). 조용한 길(같은 집, 유선)에서는 예전처럼 40ms.
//!   가장 늦었던 값은 15초 동안 그대로 두고, 그 뒤로는 15초마다 반씩 줄여서 목표가 천천히 내려온다.
//! - 그래도 버퍼가 비면(끊김) 목표를 20ms 올린다. 호스트가 소리가 없어서 보내지 않았던 것
//!   (다음 패킷에 '다시 시작' 표시)은 끊김으로 세지 않는다.
//! - 접속 직후 10초는 목표를 80ms 아래로 내리지 않는다. 첫 화면·화질이 올라가는 동안 회선이 가장 흔들려서
//!   (16차 시험: 두 접속 모두 시작 2~5초에 끊김), 그 뒤로는 길에 맞춰 내려온다.
//! - 빈틈 감추기: 버퍼가 거의 비면 남은 소리를 FADE_OUT 동안 줄여 가서 빌 때 0이 되게 하고, 다시 나올 때 FADE_IN 동안 키운다.
//!   소리가 늦게 와도 '뚝' 끊기는 소리 대신 잠깐 작아졌다 돌아온다.
//! - 버퍼를 목표에 맞추는 법: 잘라내거나 비워 두지 않고 재생 속도를 2% 바꾼다 (목표보다 15ms 넘게 많은 상태가
//!   1초 → 빠르게, 15ms 넘게 적은 상태가 0.5초 → 느리게). 끊기거나 튀지 않는다. 목표 +80ms 넘게 쌓이면 바로 버린다.
//! - 출력 장치가 48kHz가 아니면 선형 보간으로 맞춘다.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const RATE: f64 = 48000.0;
/// 1ms의 프레임 수
const MS: usize = 48;
const MIN_TARGET: usize = 40 * MS;
const MAX_TARGET: usize = 120 * MS;
/// 접속 직후 START_SECS초 동안의 가장 낮은 목표
const START_TARGET: usize = 80 * MS;
const START_SECS: f64 = 10.0;
/// 버퍼가 이만큼 아래로 줄면 소리를 줄여 간다 (보통은 목표 - 10ms 아래로 내려가지 않음), 다시 나올 때 키우는 길이
const FADE_OUT: usize = 8 * MS;
const FADE_IN: usize = 8 * MS;
/// 목표 = 최근 가장 늦었던 만큼 + 이만큼 (ms)
const MARGIN_MS: f64 = 25.0;
/// 끊기면 목표를 이만큼 올린다 (ms)
const BUMP_MS: f64 = 20.0;
/// 가장 늦었던 값을 그대로 두는 시간, 그 뒤 반으로 줄어드는 시간 (초)
const HOLD: f64 = 15.0;
const HALF_LIFE: f64 = 15.0;
/// '가장 일찍 온 때' 기준이 초당 이만큼(초) 올라갈 수 있다 — 두 기기 시계 차이·길이 바뀐 것을 따라가려고
const CREEP: f64 = 0.002;
/// 목표보다 이만큼 넘게 쌓이면 바로 버린다 (최후의 안전장치)
const OVERFLOW: usize = 80 * MS;
/// 목표에서 이만큼 넘게 벗어난 상태가 이어지면 재생 속도를 바꾸고, 목표 ±SETTLE까지 오면 보통 속도로
const BAND: usize = 15 * MS;
const SETTLE: usize = 5 * MS;
const DRAIN_AFTER: f64 = 1.0;
const FILL_AFTER: f64 = 0.5;
/// 재생 속도를 바꾸는 정도 (2%)
const SPEED: f64 = 0.02;
/// 호스트: 소리가 없어서 쉬었다가 다시 보내는 첫 패킷 (host/audio.rs)
pub const FLAG_RESUMED: u8 = 0x02;

/// 패킷이 '제때'보다 얼마나 늦게 오는지 (시간은 모두 초)
#[derive(Default)]
struct Jitter {
    synced: bool,
    /// 다시 맞춘 뒤 받은 소리의 길이
    media: f64,
    /// (도착 시각 - 소리 시간)의 최솟값 = 가장 일찍 온 때
    base: f64,
    last: f64,
    /// 최근 가장 늦었던 값과 그때
    peak: f64,
    peak_t: f64,
}

impl Jitter {
    /// 패킷 하나가 도착함 (now: 도착 시각, dur: 이 패킷 소리의 길이, resumed: 호스트가 쉬었다가 다시 보냄)
    fn arrive(&mut self, now: f64, dur: f64, resumed: bool) {
        let dt = if self.synced { (now - self.last).max(0.0) } else { 0.0 };
        if !self.synced || resumed || dt > 1.0 {
            // 처음, 또는 쉬었다가 다시: 이 패킷을 '제때'로 본다
            self.synced = true;
            self.media = 0.0;
            self.base = now;
        }
        self.last = now;
        let lag = now - self.media;
        self.media += dur;
        self.base = (self.base + CREEP * dt).min(lag);
        let late = lag - self.base;
        if now - self.peak_t > HOLD {
            self.peak *= 0.5f64.powf(dt / HALF_LIFE);
        }
        if late >= self.peak {
            self.peak = late;
            self.peak_t = now;
        }
    }
}

pub struct Ring {
    q: VecDeque<[f32; 2]>,
    primed: bool,
    pos: f64,
    underruns: u32,
    /// 재생한 시간 (초, 출력 기준)
    clock: f64,
    /// 목표에서 벗어나기 시작한 때 (방향 +1 많음 / -1 적음, 출력 시계)
    off_since: Option<(i8, f64)>,
    /// 재생 속도: +1 빠르게(줄이는 중), -1 느리게(채우는 중), 0 보통
    adjust: i8,
    /// 빠르게 재생해서 줄인 양, 느리게 재생해서 늘린 양 (48kHz 프레임)
    drained: f64,
    filled: f64,
    target: usize,
    max_target: usize,
    /// 버퍼가 비었음 — 다음 패킷을 보고 끊김인지(네트워크) 쉼인지(호스트에 소리 없음) 정한다
    starved: bool,
    jit: Jitter,
    /// 새 접속이 시작됨 (다음 패킷 때 start_at을 잡는다), 이 접속의 첫 패킷 시각 (시작 여유용)
    new_session: bool,
    start_at: Option<f64>,
    /// 지금 소리 크기 (0~1, 빈틈 감추기)
    gain: f32,
    // --- 소리가 캡처된 뒤 몇 ms 만에 들리는지 (영상과의 차이 표시용) ---
    /// q[0]이 받은 소리 전체에서 몇 번째 프레임인지
    head: u64,
    /// 패킷마다 (첫 프레임 번호, 호스트 캡처 시각 ms)
    marks: VecDeque<(u64, f64)>,
    /// (들리는 시각 - 캡처 시각)의 합·횟수 — 이 기기 시계(ms) - 호스트 시계(ms), 시계 차이는 부르는 쪽이 더한다
    lag_sum: f64,
    lag_n: u32,
    // --- 소리가 빈 때를 찾으려는 기록 (14차: 끊김 횟수는 그대로인데 1초 넘게 소리가 없던 때가 있었음) ---
    /// 버퍼가 빈 때 (벽시계 초)와 그 까닭 (다음 패킷을 보고 정함)
    starved_at: Option<f64>,
    starve_why: &'static str,
    /// 출력 콜백이 마지막으로 불린 때 (벽시계 초) — 사이가 길면 이 기기 소리 장치가 소리를 못 받은 것
    last_cb: Option<f64>,
    out_gaps: u32,
    /// UI 스레드가 1초마다 가져가서 로그에 남긴다
    events: Vec<String>,
}

impl Default for Ring {
    fn default() -> Self {
        Ring {
            q: VecDeque::new(),
            primed: false,
            pos: 0.0,
            underruns: 0,
            clock: 0.0,
            off_since: None,
            adjust: 0,
            drained: 0.0,
            filled: 0.0,
            target: MIN_TARGET,
            max_target: MAX_TARGET,
            starved: false,
            jit: Jitter::default(),
            new_session: true,
            start_at: None,
            gain: 0.0,
            head: 0,
            marks: VecDeque::new(),
            lag_sum: 0.0,
            lag_n: 0,
            starved_at: None,
            starve_why: "",
            last_cb: None,
            out_gaps: 0,
            events: Vec::new(),
        }
    }
}

impl Ring {
    fn event(&mut self, now: f64, what: String) {
        if self.events.len() < 200 {
            self.events.push(format!("t={now:.1}s {what}"));
        }
    }

    /// 앞에서 n프레임을 썼거나 버림
    fn consume(&mut self, n: usize) {
        self.q.drain(..n);
        self.head += n as u64;
        while self.marks.len() > 1 && self.marks[1].0 <= self.head {
            self.marks.pop_front();
        }
    }

    /// 패킷 하나 추가 (네트워크 스레드, now: 초, cap: 호스트가 캡처한 시각 ms)
    fn push(&mut self, pcm: &[[f32; 2]], resumed: bool, now: f64, cap: f64) {
        if std::mem::take(&mut self.new_session) {
            self.start_at = Some(now);
        }
        if self.jit.synced {
            let gap = (now - self.jit.last) * 1000.0;
            if resumed {
                self.event(now, format!("호스트가 소리를 {gap:.0}ms 쉬었다가 다시 보냄"));
            } else if gap > 150.0 {
                self.event(now, format!("소리 패킷이 {gap:.0}ms 동안 안 옴 (버퍼 {}ms)", self.q.len() / MS));
            }
        }
        if std::mem::take(&mut self.starved) {
            if resumed {
                self.starve_why = "호스트 쉼";
            } else {
                // 네트워크가 늦어서 비었음 → 목표를 BUMP_MS 올린다
                self.starve_why = "늦게 옴";
                self.underruns += 1;
                let want = (self.target / MS) as f64 + BUMP_MS - MARGIN_MS;
                self.jit.peak = self.jit.peak.max(want / 1000.0);
                self.jit.peak_t = now;
            }
        }
        self.jit.arrive(now, pcm.len() as f64 / RATE, resumed);
        let want = ((self.jit.peak * 1000.0 + MARGIN_MS) / 10.0).ceil() as usize * 10 * MS;
        // 접속 직후에는 여유를 더 둔다
        let floor = match self.start_at {
            Some(s) if now - s < START_SECS => START_TARGET,
            _ => MIN_TARGET,
        };
        let hi = self.max_target.max(MIN_TARGET);
        self.target = want.clamp(floor.min(hi), hi);
        self.marks.push_back((self.head + self.q.len() as u64, cap));
        self.q.extend(pcm.iter().copied());
        self.consume(0);
        if self.q.len() > self.target + OVERFLOW {
            let d = self.q.len() - self.target;
            self.consume(d);
            self.event(now, format!("너무 쌓여서 {}ms 버림 (목표 {}ms)", d / MS, self.target / MS));
        }
    }

    /// 출력 버퍼 하나를 채운다 (소리 장치 스레드). step = 48000 / 장치 샘플레이트, now: 벽시계 초,
    /// dev_lat: 이 버퍼의 첫 샘플이 실제로 스피커에서 나오기까지 남은 시간 (초, 장치가 알려 줌)
    fn render(&mut self, out: &mut [f32], channels: usize, step: f64, dev_rate: f64, now: f64, dev_lat: f64) {
        let ch = channels.max(1);
        let period = (out.len() / ch) as f64 / dev_rate;
        if let Some(prev) = self.last_cb {
            let gap = now - prev;
            if gap > 0.05 && gap > period * 3.0 {
                // 이 기기 소리 장치가 그동안 우리 소리를 받지 못함 (장치·드라이버·블루투스 쪽에서 비었을 수 있음)
                self.out_gaps += 1;
                self.event(now, format!("소리 출력이 {:.0}ms 동안 불리지 않음 (보통 {:.0}ms마다)", gap * 1000.0, period * 1000.0));
            }
        }
        self.last_cb = Some(now);
        if !self.primed && self.q.len() >= self.target {
            self.primed = true;
            self.off_since = None;
            self.adjust = 0;
            if let Some(t) = self.starved_at.take() {
                let why = std::mem::take(&mut self.starve_why);
                self.event(now, format!("버퍼가 비어 {:.0}ms 동안 소리 없었음 ({why}, 목표 {}ms)", (now - t) * 1000.0, self.target / MS));
            }
        }
        // 이 버퍼의 첫 샘플(q[0])이 들리는 때와 그 소리가 캡처된 때
        if self.primed && !self.q.is_empty() {
            if let Some(&(pos, cap)) = self.marks.front().filter(|m| m.0 <= self.head) {
                let cap_now = cap + (self.head - pos) as f64 / MS as f64;
                self.lag_sum += (now + dev_lat) * 1000.0 - cap_now;
                self.lag_n += 1;
            }
        }
        // 버퍼를 목표에 맞추기: 출력 버퍼 하나마다 한 번 판단
        if self.primed {
            let len = self.q.len();
            match self.adjust {
                1 if len <= self.target + SETTLE => self.adjust = 0,
                -1 if len + SETTLE >= self.target => self.adjust = 0,
                0 => {
                    let dir = if len > self.target + BAND {
                        1
                    } else if len + BAND < self.target {
                        -1
                    } else {
                        0
                    };
                    self.off_since = match (dir, self.off_since) {
                        (0, _) => None,
                        (d, Some((pd, t))) if pd == d => {
                            let after = if d > 0 { DRAIN_AFTER } else { FILL_AFTER };
                            if self.clock - t > after {
                                self.adjust = d;
                                None
                            } else {
                                Some((pd, t))
                            }
                        }
                        (d, _) => Some((d, self.clock)),
                    };
                }
                _ => {}
            }
        }
        let st = step * (1.0 + SPEED * self.adjust as f64);
        for frame in out.chunks_mut(ch) {
            let s = if self.primed && self.q.len() >= 2 {
                let i = self.pos.floor() as usize;
                let t = (self.pos - i as f64) as f32;
                let a = self.q[i];
                let b = self.q[(i + 1).min(self.q.len() - 1)];
                self.pos += st;
                if st > step {
                    self.drained += st - step;
                } else {
                    self.filled += step - st;
                }
                let used = self.pos.floor() as usize;
                if used > 0 {
                    let n = used.min(self.q.len());
                    self.consume(n);
                    self.pos -= used as f64;
                }
                // 빈틈 감추기: 다시 나올 때는 키워 가고, 버퍼가 FADE_OUT 아래로 줄면 남은 만큼에 맞춰 줄인다 (빌 때 0)
                let left = self.q.len() as f32 / FADE_OUT as f32;
                self.gain = (self.gain + 1.0 / FADE_IN as f32).min(left).min(1.0);
                let g = self.gain;
                [(a[0] + (b[0] - a[0]) * t) * g, (a[1] + (b[1] - a[1]) * t) * g]
            } else {
                self.gain = 0.0;
                if self.primed {
                    self.primed = false;
                    self.starved = true;
                    self.starved_at = Some(now);
                    self.adjust = 0;
                    self.off_since = None;
                }
                [0.0, 0.0]
            };
            for (c, v) in frame.iter_mut().enumerate() {
                *v = if c % 2 == 0 { s[0] } else { s[1] };
            }
        }
        self.clock += (out.len() / ch) as f64 / dev_rate;
    }
}

/// 원격 화면 창의 통계에 보이는 소리 상태
pub struct Status {
    pub buffer_ms: f64,
    pub target_ms: f64,
    pub underruns: u32,
    /// 빠르게 재생해서 줄인 지연, 느리게 재생해서 늘린 여유 (ms 누계)
    pub drained_ms: f64,
    pub filled_ms: f64,
    /// 이 기기 소리 출력이 밀린 횟수 (출력 콜백 사이가 길었음)
    pub out_gaps: u32,
    /// 지난번 status() 뒤로, 소리가 캡처된 뒤 스피커에서 나오기까지 걸린 평균 시간에서 시계 차이를 뺀 것
    /// (이 기기 시계 ms - 호스트 시계 ms). 호스트 시각 = 이 기기 시각 + offset이므로 지연 = 이 값 + offset
    pub heard_lag: Option<f64>,
}

#[derive(Clone)]
pub struct Sink {
    ring: Arc<Mutex<Ring>>,
}

/// 소리 쪽 시계 (초): 네트워크 시계 맞춤(net.rs offset)과 같은 crate::now_ms 기준
fn clock() -> f64 {
    crate::now_ms() / 1000.0
}

impl Sink {
    /// 16비트 스테레오 PCM 추가 (네트워크 스레드). flags: 호스트 패킷의 표시 (FLAG_RESUMED), cap: 호스트 캡처 시각 ms
    pub fn push_pcm(&self, data: &[u8], flags: u8, cap: f64) {
        let pcm: Vec<[f32; 2]> = data
            .chunks_exact(4)
            .map(|c| [i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0, i16::from_le_bytes([c[2], c[3]]) as f32 / 32768.0])
            .collect();
        self.ring.lock().unwrap().push(&pcm, flags & FLAG_RESUMED != 0, clock(), cap);
    }

    /// 호스트에 (다시) 접속함 — 다음 소리부터 START_SECS 동안 여유를 더 둔다
    pub fn session_start(&self) {
        self.ring.lock().unwrap().new_session = true;
    }

    /// 지금 상태 (UI 스레드가 1초마다 — 평균 지연은 부를 때마다 새로 모은다)
    pub fn status(&self) -> Status {
        let mut r = self.ring.lock().unwrap();
        let ms = |frames: f64| frames / RATE * 1000.0;
        let heard_lag = (r.lag_n > 0).then(|| r.lag_sum / r.lag_n as f64);
        r.lag_sum = 0.0;
        r.lag_n = 0;
        Status {
            buffer_ms: ms(r.q.len() as f64),
            target_ms: ms(r.target as f64),
            underruns: r.underruns,
            drained_ms: ms(r.drained),
            filled_ms: ms(r.filled),
            out_gaps: r.out_gaps,
            heard_lag,
        }
    }

    /// 쌓인 소리 사건 (로그용, UI 스레드가 1초마다)
    pub fn take_events(&self) -> Vec<String> {
        std::mem::take(&mut self.ring.lock().unwrap().events)
    }
}

pub struct Audio {
    pub sink: Sink,
    _stream: cpal::Stream,
}

impl Audio {
    pub fn new() -> Result<Audio, String> {
        let host = cpal::default_host();
        let dev = host.default_output_device().ok_or(crate::lang::t("소리 출력 장치 없음", "no sound output device"))?;
        let sup = dev.default_output_config().map_err(|e| e.to_string())?;
        let channels = sup.channels() as usize;
        let cfg: cpal::StreamConfig = sup.config();
        let dev_rate = cfg.sample_rate as f64;
        let ring = Arc::new(Mutex::new(Ring::default()));
        let r2 = ring.clone();
        let step = RATE / dev_rate;
        // 시험용 (RD_TEST + RD_TEST_MUTE): 받아서 버퍼·통계는 그대로 돌리되 소리는 내지 않는다
        // (같은 PC의 호스트가 이 소리를 다시 잡아 보내면 울림이 커진다)
        let mute = std::env::var_os("RD_TEST").is_some() && std::env::var_os("RD_TEST_MUTE").is_some();
        let stream = dev
            .build_output_stream(
                cfg.clone(),
                move |out: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    // 이 버퍼가 스피커에서 나오기까지 남은 시간 (장치 버퍼 + 장치 지연, WASAPI가 알려 줌)
                    let ts = info.timestamp();
                    let dev_lat = ts.playback.duration_since(ts.callback).as_secs_f64().min(0.5);
                    r2.lock().unwrap().render(out, channels, step, dev_rate, clock(), dev_lat);
                    if mute {
                        out.fill(0.0);
                    }
                },
                |e| crate::log!("소리 출력 오류: {e}"),
                None,
            )
            .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        crate::log!("소리: {} Hz {}채널", cfg.sample_rate, channels);
        Ok(Audio { sink: Sink { ring }, _stream: stream })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 시험용 길: 호스트가 10ms마다 만든 소리 패킷이 `delay(만든 시각 ms)` 뒤에 (스트림이므로 순서대로) 도착하고,
    /// 뷰어는 10ms마다 480프레임(48kHz 장치)을 재생한다. silent(시각)이면 호스트는 그 패킷을 보내지 않는다(소리 없음).
    struct Sim {
        r: Ring,
        t: u64,
        last_arrive: u64,
        resume_next: bool,
        /// (도착 시각, 다시 시작 표시, 만든 시각) — 호스트 시계 = 시험 시계
        flight: VecDeque<(u64, bool, u64)>,
        /// 재생할 때마다 잰 버퍼 (ms)
        levels: Vec<f64>,
        /// 재생한 소리 (왼쪽 채널)
        played: Vec<f32>,
    }

    impl Sim {
        fn new(r: Ring) -> Sim {
            Sim { r, t: 0, last_arrive: 0, resume_next: false, flight: VecDeque::new(), levels: Vec::new(), played: Vec::new() }
        }

        fn run(&mut self, until: u64, delay: &dyn Fn(u64) -> u64, silent: &dyn Fn(u64) -> bool) {
            let pkt = vec![[0.1f32, -0.1f32]; 480];
            let mut out = vec![0f32; 480 * 2];
            while self.t < until {
                let t = self.t;
                if t % 10 == 0 {
                    if silent(t) {
                        self.resume_next = true;
                    } else {
                        let at = (t + delay(t)).max(self.last_arrive);
                        self.last_arrive = at;
                        self.flight.push_back((at, std::mem::take(&mut self.resume_next), t));
                    }
                }
                while self.flight.front().is_some_and(|&(at, _, _)| at <= t) {
                    let (_, resumed, made) = self.flight.pop_front().unwrap();
                    self.r.push(&pkt, resumed, t as f64 / 1000.0, made as f64);
                }
                if t % 10 == 5 {
                    self.r.render(&mut out, 2, 1.0, 48000.0, t as f64 / 1000.0, 0.0);
                    self.levels.push(self.r.q.len() as f64 / 48.0);
                    self.played.extend(out.iter().step_by(2));
                }
                self.t += 1;
            }
        }

        fn avg_level(&self, from: usize) -> f64 {
            let v = &self.levels[from.min(self.levels.len())..];
            v.iter().sum::<f64>() / v.len().max(1) as f64
        }
    }

    /// 간단한 의사 난수 (시험을 늘 같게)
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// 영상 뒤에 밀리는 길: 기본 30ms + 작은 흔들림(0~4ms), 2~4초마다 lo~hi ms 동안 막혔다가 한꺼번에 도착
    fn stalls(secs: u64, lo: u64, hi: u64, seed: u64) -> impl Fn(u64) -> u64 {
        let mut rng = Rng(seed);
        let mut ep = Vec::new();
        let mut t = 1000;
        while t < secs * 1000 {
            t += 2000 + rng.next(2000);
            ep.push((t, lo + rng.next(hi - lo + 1)));
        }
        let mut wig = Rng(seed ^ 0x9e37);
        let jitter: Vec<u64> = (0..secs * 100 + 1).map(|_| wig.next(5)).collect();
        move |g| {
            let stuck = ep.iter().find(|&&(t0, s)| g >= t0 && g < t0 + s).map(|&(t0, s)| t0 + s - g).unwrap_or(0);
            30 + jitter[(g / 10) as usize % jitter.len()] + stuck
        }
    }

    fn calm(_: u64) -> u64 {
        30
    }

    fn never(_: u64) -> bool {
        false
    }

    #[test]
    fn steady_stream_is_untouched() {
        // 처음 10초는 시작 여유(80ms), 그 뒤 40ms로 내려와서 그대로
        let mut s = Sim::new(Ring::default());
        s.run(5_000, &calm, &never);
        assert_eq!(s.r.target, START_TARGET);
        let start = s.avg_level(100);
        s.run(20_000, &calm, &never);
        assert_eq!(s.r.underruns, 0);
        assert_eq!(s.r.target, MIN_TARGET);
        assert_eq!(s.r.filled, 0.0);
        // 재생 직후에 재므로 목표 - 10ms(방금 재생한 몫)
        let avg = s.avg_level(1500);
        println!("시작 버퍼 {start:.0}ms → 15초 뒤 {avg:.0}ms, 줄임 {:.0}ms", s.r.drained / 48.0);
        assert!((65.0..=85.0).contains(&start), "start={start}");
        assert!((25.0..=45.0).contains(&avg), "avg={avg}");
        // 소리 크기는 시작할 때 키운 뒤로 그대로 (빈틈 감추기가 끼어들지 않음)
        let first = s.played.iter().position(|v| *v != 0.0).unwrap();
        assert!(s.played[first + FADE_IN..].iter().all(|v| (*v - 0.1).abs() < 1e-6));
    }

    #[test]
    fn measures_when_sound_is_heard() {
        // 길 30ms + 버퍼. 재생 직전 버퍼는 목표(시작 80 → 40)쯤이고, 그 맨 앞 소리는 버퍼만큼 기다린 것
        let mut s = Sim::new(Ring::default());
        let lag = |s: &mut Sim| {
            let v = s.r.lag_sum / s.r.lag_n as f64;
            s.r.lag_sum = 0.0;
            s.r.lag_n = 0;
            v
        };
        s.run(2_000, &calm, &never);
        lag(&mut s);
        s.run(9_000, &calm, &never);
        let start = lag(&mut s);
        s.run(15_000, &calm, &never);
        lag(&mut s);
        s.run(20_000, &calm, &never);
        let later = lag(&mut s);
        println!("소리가 들리기까지: 시작 여유 동안 {start:.1}ms, 그 뒤 {later:.1}ms");
        assert!((30.0 + 70.0..=30.0 + 90.0).contains(&start), "start={start}");
        assert!((30.0 + 30.0..=30.0 + 50.0).contains(&later), "later={later}");
        // 장치가 알려 준 출력 지연도 더해진다 (다음 재생 차례인 20.005초에)
        let mut out = vec![0f32; 960];
        s.r.render(&mut out, 2, 1.0, 48000.0, 20.005, 0.025);
        let with_dev = lag(&mut s);
        assert!((later + 20.0..=later + 30.0).contains(&with_dev), "with_dev={with_dev}");
    }

    #[test]
    fn cushion_again_after_reconnect() {
        let mut s = Sim::new(Ring::default());
        s.run(15_000, &calm, &never);
        assert_eq!(s.r.target, MIN_TARGET);
        s.r.new_session = true; // Sink::session_start
        s.run(16_000, &calm, &never);
        assert_eq!(s.r.target, START_TARGET);
        s.run(30_000, &calm, &never);
        assert_eq!(s.r.target, MIN_TARGET);
    }

    #[test]
    fn gaps_fade_out_and_in() {
        let mut s = Sim::new(Ring::default());
        // 15.0초에 만든 패킷부터 150ms 막혔다가 한꺼번에 도착 → 버퍼(40ms)가 빈다
        s.run(18_000, &|g| if (15_000..15_150).contains(&g) { 30 + 15_150 - g } else { 30 }, &never);
        assert_eq!(s.r.underruns, 1);
        // 뚝 끊기거나 갑자기 나오지 않는다: 이웃한 두 샘플의 차이가 한 번에 0.1(소리 크기)만큼 뛰지 않음
        let step = s.played.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        let silent = s.played.iter().filter(|v| **v == 0.0).count() as f64 / 48.0;
        println!("가장 큰 샘플 차이 {step:.5} (예전 0.1), 소리 없던 시간 {silent:.0}ms");
        assert!(step <= 0.1 / FADE_OUT.min(FADE_IN) as f32 * 1.5, "step={step}");
        assert!(silent > 50.0);
    }

    #[test]
    fn adapts_to_stalls_behind_video() {
        let secs = 60;
        // (막히는 길이 ms 범위, 고정 40ms일 때 최소 끊김)
        for (lo, hi, fixed_min) in [(40, 90, 10), (20, 60, 5)] {
            for seed in [7, 21, 99] {
                let net = stalls(secs, lo, hi, seed);
                // 예전처럼 목표 40ms 고정
                let mut fixed = Sim::new(Ring { max_target: MIN_TARGET, ..Ring::default() });
                fixed.run(secs * 1000, &net, &never);
                let mut adaptive = Sim::new(Ring::default());
                adaptive.run(secs * 1000, &net, &never);
                println!(
                    "막힘 {lo}~{hi}ms 시드 {seed}: 고정 40ms 끊김 {} (평균 버퍼 {:.0}ms) / 스스로 맞춤 끊김 {}, 목표 {}ms, 평균 버퍼 {:.0}ms, 늘림 {:.0}ms 줄임 {:.0}ms",
                    fixed.r.underruns,
                    fixed.avg_level(0),
                    adaptive.r.underruns,
                    adaptive.r.target / MS,
                    adaptive.avg_level(0),
                    adaptive.r.filled / 48.0,
                    adaptive.r.drained / 48.0
                );
                assert!(fixed.r.underruns >= fixed_min, "fixed={}", fixed.r.underruns);
                assert!(adaptive.r.underruns <= 2, "adaptive={}", adaptive.r.underruns);
                assert!(adaptive.r.target <= MAX_TARGET);
            }
        }
    }

    #[test]
    fn small_jitter_keeps_low_latency() {
        // 막힘 없이 0~4ms만 흔들리는 길에서는 목표가 거의 그대로
        let net = stalls(30, 0, 0, 3);
        let mut s = Sim::new(Ring::default());
        s.run(30_000, &net, &never);
        assert_eq!(s.r.underruns, 0);
        assert!(s.r.target <= 40 * MS, "target={}", s.r.target / MS);
    }

    #[test]
    fn target_comes_back_down_when_calm() {
        let net = stalls(20, 60, 80, 11);
        let mut s = Sim::new(Ring::default());
        s.run(20_000, &net, &never);
        let high = s.r.target / MS;
        s.run(80_000, &calm, &never);
        let n = s.levels.len();
        println!("막힐 때 목표 {high}ms → 조용해진 뒤 {}ms, 버퍼 {:.0}ms", s.r.target / MS, s.avg_level(n - 500));
        assert!(high >= 90, "high={high}");
        assert_eq!(s.r.target, MIN_TARGET);
        assert!(s.avg_level(n - 500) <= 40.0 + 20.0);
    }

    #[test]
    fn silence_is_not_an_underrun() {
        // 1초 소리, 2초 조용(호스트가 안 보냄), 다시 소리
        let mut s = Sim::new(Ring::default());
        s.run(15_000, &calm, &|t| (1000..3000).contains(&t) || (12_000..13_000).contains(&t));
        assert_eq!(s.r.underruns, 0);
        assert_eq!(s.r.target, MIN_TARGET);
    }

    #[test]
    fn records_where_sound_went_missing() {
        let mut s = Sim::new(Ring::default());
        // 3.0초에 만든 패킷부터 400ms 막혔다가 한꺼번에 도착
        s.run(5_000, &|g| if (3000..3400).contains(&g) { 30 + 3400 - g } else { 30 }, &never);
        // 이 기기 소리 장치가 300ms 동안 콜백을 부르지 못함
        let mut out = vec![0f32; 960];
        s.r.render(&mut out, 2, 1.0, 48000.0, 5.3, 0.0);
        let ev = s.r.events.join("\n");
        println!("{ev}");
        assert!(ev.contains("동안 안 옴"), "{ev}");
        assert!(ev.contains("소리 없었음 (늦게 옴"), "{ev}");
        assert!(ev.contains("소리 출력이"), "{ev}");
        assert_eq!(s.r.out_gaps, 1);
        assert_eq!(s.r.underruns, 1);
    }

    #[test]
    fn drains_backlog_after_burst() {
        let mut s = Sim::new(Ring::default());
        s.run(12_000, &calm, &never);
        let before = s.r.q.len() as f64 / 48.0;
        // 밀린 50ms가 한꺼번에 들어옴 (목표를 넘는 몫)
        s.r.q.extend(std::iter::repeat_n([0.1f32, -0.1f32], 2400));
        let peak = s.r.q.len() as f64 / 48.0;
        s.run(18_000, &calm, &never);
        let after = s.r.q.len() as f64 / 48.0;
        println!("처음 {before:.0}ms, 몰림 {peak:.0}ms, 6초 뒤 {after:.0}ms, 보정 {:.0}ms", s.r.drained / 48.0);
        assert!(peak - before > 40.0);
        assert!(after <= 40.0 + 6.0 + 10.0, "after={after}");
        assert_eq!(s.r.underruns, 0);
    }
}
