//! 소리 재생: 호스트가 보내는 PCM(48kHz, 16비트, 스테레오) → WASAPI(cpal).
//!
//! 와이파이처럼 패킷이 들쭉날쭉 오면 잠깐 비는 일이 생기므로 시작할 때(그리고 끊긴 뒤) 조금 채워 두고,
//! 출력 장치가 48kHz가 아니면 선형 보간으로 맞춘다.
//! 끊김 뒤 밀린 소리가 한꺼번에 도착하면 버퍼가 목표보다 많아져서 소리가 계속 늦게 들린다.
//! 목표보다 15ms 넘게 많은 상태가 1초 넘게 이어지면 약 2% 빠르게 재생해서 목표+5ms까지 되돌린다
//! (브라우저 뷰어와 같은 방식, 잘라내지 않으므로 끊기거나 튀지 않음). +80ms 넘게 쌓이면 바로 버린다.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const RATE: f64 = 48000.0;
const TARGET_FRAMES: usize = 1920; // 40ms
const MAX_FRAMES: usize = TARGET_FRAMES + 3840; // +80ms 넘게 쌓이면 버린다 (최후의 안전장치)
const DRAIN_START: usize = 720; // 목표보다 15ms 넘게 많은 상태가
const DRAIN_AFTER: f64 = 1.0; //   1초 넘게 이어지면 빠르게 재생
const DRAIN_STOP: usize = 240; // 목표 + 5ms까지 줄면 보통 속도로
const DRAIN_RATE: f64 = 0.02; // 2% 빠르게

#[derive(Default)]
pub struct Ring {
    q: VecDeque<[f32; 2]>,
    primed: bool,
    pos: f64,
    pub underruns: u32,
    /// 재생한 시간 (초, 출력 기준)
    clock: f64,
    over_since: Option<f64>,
    draining: bool,
    /// 빠르게 재생해서 줄인 양 (48kHz 프레임)
    drained: f64,
}

impl Ring {
    /// 출력 버퍼 하나를 채운다 (소리 장치 스레드). step = 48000 / 장치 샘플레이트
    fn render(&mut self, out: &mut [f32], channels: usize, step: f64, dev_rate: f64) {
        if !self.primed && self.q.len() >= TARGET_FRAMES * 3 / 4 {
            self.primed = true;
        }
        let frames = out.len() / channels.max(1);
        // 쌓인 지연 되돌리기: 버퍼 하나마다 한 번 판단
        let excess = self.q.len() as i64 - TARGET_FRAMES as i64;
        if !self.primed {
            self.over_since = None;
            self.draining = false;
        } else if self.draining {
            if excess <= DRAIN_STOP as i64 {
                self.draining = false;
                self.over_since = None;
            }
        } else if excess > DRAIN_START as i64 {
            match self.over_since {
                None => self.over_since = Some(self.clock),
                Some(t) if self.clock - t > DRAIN_AFTER => self.draining = true,
                _ => {}
            }
        } else {
            self.over_since = None;
        }
        let st = if self.draining { step * (1.0 + DRAIN_RATE) } else { step };
        for frame in out.chunks_mut(channels.max(1)) {
            let s = if self.primed && self.q.len() >= 2 {
                let i = self.pos.floor() as usize;
                let t = (self.pos - i as f64) as f32;
                let a = self.q[i];
                let b = self.q[(i + 1).min(self.q.len() - 1)];
                self.pos += st;
                if self.draining {
                    self.drained += st - step;
                }
                let used = self.pos.floor() as usize;
                if used > 0 {
                    let n = used.min(self.q.len());
                    self.q.drain(..n);
                    self.pos -= used as f64;
                }
                [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
            } else {
                if self.primed {
                    self.primed = false;
                    self.underruns += 1;
                }
                [0.0, 0.0]
            };
            for (c, v) in frame.iter_mut().enumerate() {
                *v = if c % 2 == 0 { s[0] } else { s[1] };
            }
        }
        self.clock += frames as f64 / dev_rate;
    }
}

#[derive(Clone)]
pub struct Sink(Arc<Mutex<Ring>>);

impl Sink {
    /// 16비트 스테레오 PCM 추가 (네트워크 스레드)
    pub fn push_pcm(&self, data: &[u8]) {
        let mut r = self.0.lock().unwrap();
        for ch in data.chunks_exact(4) {
            let l = i16::from_le_bytes([ch[0], ch[1]]) as f32 / 32768.0;
            let rr = i16::from_le_bytes([ch[2], ch[3]]) as f32 / 32768.0;
            r.q.push_back([l, rr]);
        }
        if r.q.len() > MAX_FRAMES {
            let drop_n = r.q.len() - TARGET_FRAMES;
            r.q.drain(..drop_n);
        }
    }

    /// (버퍼 ms, 끊김 횟수, 빠른 재생으로 줄인 지연 ms 누계)
    pub fn status(&self) -> (f64, u32, f64) {
        let r = self.0.lock().unwrap();
        (r.q.len() as f64 / RATE * 1000.0, r.underruns, r.drained / RATE * 1000.0)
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
        let stream = dev
            .build_output_stream(
                cfg.clone(),
                move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    r2.lock().unwrap().render(out, channels, step, dev_rate);
                },
                |e| crate::log!("소리 출력 오류: {e}"),
                None,
            )
            .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        crate::log!("소리: {} Hz {}채널", cfg.sample_rate, channels);
        Ok(Audio { sink: Sink(ring), _stream: stream })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 48kHz 장치, 10ms마다 10ms씩 도착하는 소리를 재생하며 버퍼(ms)를 돌려준다
    fn run(r: &mut Ring, secs: f64, mut extra: impl FnMut(usize) -> usize) -> f64 {
        let mut out = vec![0f32; 480 * 2];
        let steps = (secs * 100.0) as usize;
        for k in 0..steps {
            let n = 480 + extra(k);
            for _ in 0..n {
                r.q.push_back([0.1, -0.1]);
            }
            if r.q.len() > MAX_FRAMES {
                let d = r.q.len() - TARGET_FRAMES;
                r.q.drain(..d);
            }
            r.render(&mut out, 2, 1.0, 48000.0);
        }
        r.q.len() as f64 / 48.0
    }

    #[test]
    fn drains_backlog_after_burst() {
        let mut r = Ring::default();
        run(&mut r, 2.0, |k| if k == 0 { 1440 } else { 0 }); // 처음에 채워 두기
        let before = r.q.len() as f64 / 48.0;
        // 와이파이 끊김 뒤 밀린 50ms가 한꺼번에 도착
        run(&mut r, 0.01, |_| 2400);
        let peak = r.q.len() as f64 / 48.0;
        let after = run(&mut r, 6.0, |_| 0);
        println!("처음 {before:.0}ms, 몰림 {peak:.0}ms, 6초 뒤 {after:.0}ms, 보정 {:.0}ms", r.drained / 48.0);
        assert!(peak - before > 40.0);
        assert!(after <= TARGET_FRAMES as f64 / 48.0 + 6.0, "after={after}");
        assert_eq!(r.underruns, 0);
    }

    #[test]
    fn steady_stream_is_untouched() {
        let mut r = Ring::default();
        run(&mut r, 10.0, |k| if k == 0 { 1920 } else { 0 });
        assert_eq!(r.drained, 0.0);
        assert_eq!(r.underruns, 0);
    }
}
