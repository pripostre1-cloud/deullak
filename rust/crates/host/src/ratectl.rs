//! 화질(비트레이트) 자동 조절 — 회선이 영상 속도를 못 따라가면 낮추고, 여유가 생기면 다시 올린다 (설정값이 최대).
//! 회선마다(같은 PC·집 Wi-Fi·휴대폰 데이터·중계) 성질이 달라서, 정해 둔 기준 대신 접속한 회선을 재면서 스스로 맞춘다.
//! (relay 크레이트 p2p::tests::policer_sim 이 이 파일을 그대로 불러 여러 회선을 흉내 낸다. 그래서 std만 쓴다)
//!
//! 막힘 판단: 뷰어가 프레임을 받자마자 보내는 확인(ack)까지 걸린 시간. 평소 왕복(최근 5~10초의 가장 짧은 값)보다
//! 최근 0.2초 동안 확인된 프레임이 **모두** `target` ms 넘게 늦었으면 막힘 (하나하나의 흔들림은 무시).
//! 뷰어가 ack에 받은 시각을 넣어 주면 왕복 대신 **한 방향 지연**(받은 시각 - 보낸 시각, 두 시계의 차이는 상수라
//! 최솟값을 빼면 사라짐)으로 잰다 → 돌아오는 길(접속 기기 → 호스트)의 흔들림을 막힘으로 오해하지 않는다.
//! 확인이 아예 안 오는 동안(가장 오래된 미확인 프레임)은 왕복으로 잴 수밖에 없다.
//!
//! 회선에 맞추기:
//! - **검증된 속도**: 3초 동안 크게 밀리지 않고 실제로 실어 나른 속도. 그 속도 이하에서 짧게 튀는 것은 회선 탓
//!   (휴대폰 망이 몇 초마다 잠깐 멎는 것 등)이므로 내리지 않는다. 그 위로 올렸다가 튀면 올린 탓 → 10% 내린다.
//! - **내려서 나아지는지 확인**: 내려도 계속 밀리면(5초 안에 세 번, 합쳐서 25% 넘게) 1초쯤 전달 속도의 절반으로
//!   낮춰 본다. 지연 튐이 확 줄면 정말 모자란 것 → 낮춘 채로 다시 조금씩 올린다. 그대로면 회선 자체의 흔들림 →
//!   막힘 기준(`target`)을 낮춘 동안 잰 튐보다 넉넉히 올리고 화질을 되돌린다. 단, 수 초짜리 대기열이 쌓여 있는데
//!   최근 실어 나른 속도가 되돌릴 화질의 절반도 안 되면 (회선이 가득 차 있으니 전달 속도가 곧 회선 속도) 대기열이 아직 안
//!   빠졌을 뿐이므로 흔들림이 아니라 모자란 것으로 본다.
//! - 회선이 조용해지면 막힘 기준은 천천히 처음 값으로 돌아온다.
//! - 오래 밀리면(최근 1.5초 중 0.45초 넘게) 검증된 속도와 상관없이 10%씩, 전달 속도가 한참 못 미치면 그 85%로.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 가장 낮은 비트레이트
pub const MIN_RATE: f64 = 1e6;
/// 확인 안 된 프레임은 이만큼까지만 (그 위로는 새 프레임을 건너뜀). 중계처럼 왕복이 200ms쯤 되는 길에서 60fps를
/// 내려면 12장 넘게 필요하다 (10장일 때 중계가 44fps에서 막혔다). 대기열은 queue_ms()와 화질 조절이 막는다
pub const MAX_INFLIGHT: u32 = 20;
/// 새 프레임을 건너뛰는 기준(가장 오래된 미확인 프레임이 평소 왕복보다 늦은 ms)의 가장 작은 값.
/// 실제 기준은 queue_ms(): 막힘 기준 + 20ms (흔들림이 큰 회선에서 괜히 건너뛰지 않게)
pub const QUEUE_MS: f64 = 60.0;
/// 평소 왕복(가장 짧은 확인 시간)을 다시 재는 간격
const BASE_WINDOW: Duration = Duration::from_secs(5);
/// 막힘 판단 창: 이 동안의 가장 빠른 확인으로 판단
const WINDOW: Duration = Duration::from_millis(200);
/// 막힘 기준(ms)의 처음 값이자 가장 작은 값, 가장 큰 값
const TARGET_MIN: f64 = 30.0;
const TARGET_MAX: f64 = 150.0;
/// 확인이 한동안 하나도 안 올 때: 가장 오래된 미확인 프레임이 평소보다 이만큼(그리고 막힘 기준 + 100ms) 늦으면 막힘
const STALL: f64 = 150.0;
/// 최근 TROUBLE_WINDOW 동안 막힌 시간의 합이 TROUBLE ms를 넘으면 오래 밀림. 한 번 이어진 길이로 보면 안 된다 —
/// 회선이 정말 모자랄 때도 건너뛰기가 대기열을 비워 밀림이 짧게 끊긴다
const TROUBLE_WINDOW: Duration = Duration::from_millis(1500);
const TROUBLE: f64 = 450.0;
/// 한 번에 조금 내리는 비율
const TRIM: f64 = 0.9;
/// 이만큼 오래 밀리지 않고 실어 나르면 검증된 속도
const PROVE: Duration = Duration::from_secs(3);
/// 내려서 나아지는지 확인: 낮춘 뒤 대기열이 빠질 때까지 기다렸다가(평소 왕복 + 0.15초, 적어도 0.3초) 이만큼 잰다
const TEST_MEASURE: Duration = Duration::from_millis(1000);
/// 다음 확인까지: 회선 탓이었으면 짧게(기준을 더 맞춰 가도록), 정말 모자랐으면 길게(속도 제한 길에서 자꾸 낮추지 않게)
const TEST_GAP_NOISE: Duration = Duration::from_secs(4);
const TEST_GAP_SHORT: Duration = Duration::from_secs(15);
/// 빨리 되찾기: 많이 내린 뒤(전달 속도로 내림, 확인 결과 "정말 모자람") 내리기 전 화질까지는 0.5초마다 이만큼씩 올린다
/// (보통은 1.05~1.12배). 휴대폰 망은 잠깐 느려졌다가(접속 직후 길이 열리는 동안, 기지국 사정) 곧 돌아오는데, 그때 잰
/// 전달 속도에서 조금씩 올리면 한참 걸렸다 (12-04 중계 시험: 시작하자마자 1.8 Mbps로 내려가 20 Mbps까지 약 1분).
/// 한 번이라도 막히면(정말 모자란 길이면 넘치는 순간) 그만하고 보통 방식으로. 그렇게 넘친 뒤 FAST_GAP 동안은 다시 안 함
/// (흉내 1: 막혀도 계속 올리게 했더니 10 Mbps 제한 길에서 14 Mbps에 머물렀다)
const FAST_UP: f64 = 1.25;
const FAST_GAP: Duration = Duration::from_secs(30);
/// 전달 속도로 내렸을 때는 접속하고 이만큼 안에서만 (처음엔 길이 덜 열려서 잰 속도를 믿기 어렵다. 그 뒤에는 낮춰서
/// 나아지는지 확인한 경우에만 — 흉내 5·16: 늘 하면 흔들리는 제한 길에서 넘쳐서 소리가 더 늦었다)
const FAST_EARLY: Duration = Duration::from_secs(10);
/// 지연만으로는 "회선이 모자람"을 못 알아보는 경우의 전달 속도 증거: 수 초짜리 대기열이 쌓여 있고(확인 전 튐이 PROOF_QUEUE ms
/// 넘음 — 회선이 가득 차 있으니 전달 속도 = 회선 속도) 최근 3초 동안 가장 잘 실어 나른 속도가 되돌릴 화질의 이 비율 아래.
/// 대기열 조건이 없으면 안 된다: 화질 조절기가 스스로 낮춰 보낸 속도를 회선 속도로 잘못 읽어, 멀쩡한 10 Mbps 회선(흉내 11·12·16)이
/// 2~3 Mbps로 주저앉았다
const SHORT_PROOF: f64 = 0.5;
const PROOF_QUEUE: f64 = 300.0;

/// 내려서 나아지는지 확인하는 중
struct Test {
    start: Instant,
    drain: Duration,
    /// 확인이 끝나고 회선 탓이면 되돌릴 화질, 확인하는 동안의 화질
    restore: f64,
    rate: f64,
    /// 확인 전 2초 동안 대기열(0.1초 칸마다 가장 큰 값)의 90%, 확인하는 동안의 0.1초 칸들
    before: f64,
    qs: Vec<(Instant, f64)>,
    /// 확인을 시작할 때 회선 때문에 프레임을 건너뛰었거나 실제로 그만큼 보내고 있었는지 (전달 속도로 회선을 잴 수 있었는지)
    measured: bool,
}

pub struct RateCtl {
    pub max: f64,
    pub rate: f64,
    /// 막힘 기준 (ms) — 회선의 흔들림에 맞춰 바뀜
    pub target: f64,
    /// 뷰어가 확인한 프레임 (확인 시각, 크기), 보낸 프레임 (보낸 시각, 크기) — 최근 1초
    delivered: VecDeque<(Instant, usize)>,
    sent: VecDeque<(Instant, usize)>,
    /// 최근 확인들 (확인 시각, 확인까지 걸린 ms) — 최근 WINDOW
    recent: VecDeque<(Instant, f64)>,
    first_ack: Option<Instant>,
    /// 평소 왕복: 지금 창과 지난 창의 가장 짧은 확인 시간
    win_min: f64,
    prev_min: f64,
    /// 한 방향 지연 (뷰어가 받은 시각을 알려 줄 때): 최근 확인들, 지금 창과 지난 창의 가장 짧은 값 (시계 차이 포함)
    owd_recent: VecDeque<(Instant, f64)>,
    owd_win_min: f64,
    owd_prev_min: f64,
    /// 지금 대기열을 한 방향 지연으로 재고 있는지 (흔들림 확인 뒤 막힘 기준의 여유를 정할 때 씀)
    owd_used: bool,
    win_t: Instant,
    /// 지난번에 밀렸을 때의 속도
    drop_at: f64,
    /// 회선 때문에 새 프레임을 건너뛴 때 — 최근 1초
    waits: VecDeque<Instant>,
    /// 전달 속도(최근 1초)의 0.25초 칸마다 가장 큰 값 — 최근 3초
    got_hist: VecDeque<(Instant, f64)>,
    /// 대기열(q)의 0.1초 칸마다 가장 큰 값 — 최근 10초 (막힘 기준을 되돌릴 때 봄), 지난번에 기준을 줄인 때
    q_hist: VecDeque<(Instant, f64)>,
    last_ease: Instant,
    /// 검증된 속도, 화질의 0.25초 칸마다 가장 작은 값(실제로 그만큼 보내지 않았으면 0) — 최근 PROVE
    proven: f64,
    rate_hist: VecDeque<(Instant, f64)>,
    /// 마지막으로 오래 밀린 때
    last_persistent: Instant,
    /// 최근 5초 동안 내린 때와 내리기 전 화질
    downs: VecDeque<(Instant, f64)>,
    test: Option<Test>,
    next_test: Instant,
    last_down: Instant,
    /// 빨리 되찾을 화질 (0 = 아님), 이미 올리기 시작했는지 (내린 직후 대기열이 빠지는 동안의 막힘은 세지 않게),
    /// 빨리 되찾다가 마지막으로 막힌 때
    fast_to: f64,
    fast_up: bool,
    last_fast: Option<Instant>,
    /// 마지막으로 막힌 때, 마지막으로 올린 때
    calm_since: Instant,
    last_up: Instant,
    /// 막힌 때들 (시각, 길이 ms) — 최근 TROUBLE_WINDOW, 지난번 update 시각
    trouble: VecDeque<(Instant, f64)>,
    last_update: Option<Instant>,
    /// 지금 밀림이 시작된 때, 가라앉기 시작한 때, 이번 밀림을 이미 처리했는지(내렸거나 넘겼거나)
    over_since: Option<Instant>,
    under_since: Option<Instant>,
    handled: bool,
    /// 진단(로그)용: 전달 속도로 내린 횟수, 10% 내린 횟수, 검증된 속도라 넘긴 튐, 확인 결과(회선 탓 / 정말 모자람),
    /// 가장 길었던 밀림 (ms), 확인이 끝났을 때의 설명
    pub cuts: u32,
    pub trims: u32,
    pub ignored: u32,
    pub tests_noise: u32,
    pub tests_short: u32,
    pub longest: f64,
    pub note: Option<String>,
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v.get(((v.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0.0)
}

impl RateCtl {
    pub fn new(max: f64) -> RateCtl {
        let now = Instant::now();
        RateCtl {
            max,
            rate: max,
            target: TARGET_MIN,
            delivered: VecDeque::new(),
            sent: VecDeque::new(),
            recent: VecDeque::new(),
            first_ack: None,
            win_min: f64::MAX,
            prev_min: f64::MAX,
            owd_recent: VecDeque::new(),
            owd_win_min: f64::MAX,
            owd_prev_min: f64::MAX,
            owd_used: false,
            win_t: now,
            drop_at: max,
            waits: VecDeque::new(),
            got_hist: VecDeque::new(),
            q_hist: VecDeque::new(),
            last_ease: now,
            proven: 0.0,
            rate_hist: VecDeque::new(),
            last_persistent: now,
            downs: VecDeque::new(),
            test: None,
            next_test: now,
            last_down: now,
            fast_to: 0.0,
            fast_up: false,
            last_fast: None,
            calm_since: now,
            last_up: now,
            trouble: VecDeque::new(),
            last_update: None,
            over_since: None,
            under_since: None,
            handled: false,
            cuts: 0,
            trims: 0,
            ignored: 0,
            tests_noise: 0,
            tests_short: 0,
            longest: 0.0,
            note: None,
        }
    }

    pub fn on_sent(&mut self, bytes: usize) {
        self.sent.push_back((Instant::now(), bytes));
    }

    /// 회선이 밀려서 새 프레임을 건너뜀 (확인 안 된 프레임이 많거나 늦음)
    pub fn on_wait(&mut self) {
        self.waits.push_back(Instant::now());
    }

    /// 프레임 하나가 확인됨 (크기, 보내고 확인될 때까지 ms, 한 방향 지연 ms — 뷰어 시계라 상수만큼 어긋나 있음)
    pub fn on_ack(&mut self, bytes: usize, delay_ms: f64, owd: Option<f64>) {
        let now = Instant::now();
        self.delivered.push_back((now, bytes));
        self.recent.push_back((now, delay_ms));
        self.first_ack.get_or_insert(now);
        self.win_min = self.win_min.min(delay_ms);
        if let Some(o) = owd {
            self.owd_recent.push_back((now, o));
            self.owd_win_min = self.owd_win_min.min(o);
        }
    }

    /// 평소 왕복 (ms) — 아직 모르면 None
    pub fn base(&self) -> Option<f64> {
        let b = self.win_min.min(self.prev_min);
        (b < f64::MAX).then_some(b)
    }

    /// 새 프레임을 건너뛰는 기준: 가장 오래된 미확인 프레임이 평소 왕복보다 이만큼(ms) 늦으면
    pub fn queue_ms(&self) -> f64 {
        QUEUE_MS.max(self.target + 20.0)
    }

    /// 화질을 내림 (내리기 전 화질을 기억 — 내려서 나아지는지 확인할 때 씀)
    fn down(&mut self, now: Instant, to: f64) {
        self.downs.push_back((now, self.rate));
        self.rate = to.max(MIN_RATE);
        self.last_down = now;
        self.handled = true;
    }

    /// 많이 내렸으면 내리기 전 화질(to)까지 빨리 되찾기 시작 (빨리 되찾다가 막힌 지 FAST_GAP 안이면 안 함)
    fn arm_fast(&mut self, now: Instant, to: f64) -> bool {
        let ok = self.last_fast.is_none_or(|f| now - f > FAST_GAP) && to > self.rate * 1.3;
        if ok {
            (self.fast_to, self.fast_up) = (to, false);
        }
        ok
    }

    /// oldest: 가장 오래된 미확인 프레임이 보낸 지 얼마나 됐는지 (ms, 없으면 0). 지금 비트레이트(bps)를 돌려준다
    pub fn update(&mut self, oldest: f64) -> f64 {
        if self.win_t.elapsed() > BASE_WINDOW {
            (self.prev_min, self.win_min, self.win_t) = (self.win_min, f64::MAX, Instant::now());
            (self.owd_prev_min, self.owd_win_min) = (self.owd_win_min, f64::MAX);
        }
        let Some(base) = self.base() else { return self.rate };
        let now = Instant::now();
        let trim = |v: &mut VecDeque<(Instant, usize)>| {
            while v.front().is_some_and(|(t, _)| now - *t > Duration::from_secs(1)) {
                v.pop_front();
            }
            v.iter().map(|(_, b)| *b).sum::<usize>() as f64 * 8.0
        };
        // 실제로 전달된 속도 (처음 1초는 지난 시간만큼으로 나눔), 보낸 속도
        let span = self.first_ack.map(|t| t.elapsed().as_secs_f64().clamp(0.2, 1.0)).unwrap_or(1.0);
        let got = trim(&mut self.delivered) / span;
        let sent = trim(&mut self.sent);
        // 최근 3초 동안 가장 잘 전달된 속도
        match self.got_hist.back_mut() {
            Some((t, g)) if now - *t < Duration::from_millis(250) => *g = g.max(got),
            _ => self.got_hist.push_back((now, got)),
        }
        while self.got_hist.front().is_some_and(|(t, _)| now - *t > Duration::from_secs(3)) {
            self.got_hist.pop_front();
        }
        let got_best = self.got_hist.iter().map(|(_, g)| *g).fold(got, f64::max);
        while self.recent.front().is_some_and(|(t, _)| now - *t > WINDOW) {
            self.recent.pop_front();
        }
        while self.owd_recent.front().is_some_and(|(t, _)| now - *t > WINDOW) {
            self.owd_recent.pop_front();
        }
        while self.waits.front().is_some_and(|t| now - *t > Duration::from_secs(1)) {
            self.waits.pop_front();
        }
        while self.downs.front().is_some_and(|(t, _)| now - *t > Duration::from_secs(5)) {
            self.downs.pop_front();
        }
        // 대기열: 최근 확인 중 가장 빠른 것이 평소보다 늦은 정도 (한 방향 지연이 있으면 그것으로).
        // 확인이 끊겼으면 가장 오래된 미확인 프레임으로
        let owd_base = self.owd_win_min.min(self.owd_prev_min);
        let owd_fastest = self.owd_recent.iter().map(|(_, d)| *d).fold(f64::MAX, f64::min);
        let fastest = self.recent.iter().map(|(_, d)| *d).fold(f64::MAX, f64::min);
        self.owd_used = owd_fastest < f64::MAX && owd_base < f64::MAX;
        let mut q = if self.owd_used {
            owd_fastest - owd_base
        } else if fastest < f64::MAX {
            fastest - base
        } else {
            0.0
        };
        if oldest - base > STALL.max(self.target + 100.0) {
            q = q.max(oldest - base);
        }
        match self.q_hist.back_mut() {
            Some((t, v)) if now - *t < Duration::from_millis(100) => *v = v.max(q),
            _ => self.q_hist.push_back((now, q)),
        }
        while self.q_hist.front().is_some_and(|(t, _)| now - *t > Duration::from_secs(10)) {
            self.q_hist.pop_front();
        }
        // 처음(느린 시작·첫 키 프레임)은 내리지 않음: 왕복 15번(1~2.5초). 새 TCP 연결은 왕복마다 두 배씩 빨라지므로
        // 왕복이 긴 길일수록 오래 걸린다 — 10차 시험의 중계(왕복 160ms)는 시작하고 1초 넘게 멎었다가 저절로 풀렸는데,
        // 1초에서 내리는 바람에 8초 동안 6.8 Mbps로 시작했다
        let startup = (base * 15.0).clamp(1000.0, 2500.0);
        let warm = self.first_ack.is_some_and(|t| t.elapsed().as_secs_f64() * 1000.0 > startup);
        // 실제로 지금 속도만큼 보내고 있는지 (화면이 거의 안 바뀌면 적게 보냄)
        let loaded = sent >= self.rate * 0.6;

        // 내려서 나아지는지 확인하는 중
        if let Some(t) = self.test.as_mut() {
            let el = now - t.start;
            if el > t.drain {
                match t.qs.last_mut() {
                    Some((bt, v)) if now - *bt < Duration::from_millis(100) => *v = v.max(q),
                    _ => t.qs.push((now, q)),
                }
            }
            if el > t.drain + TEST_MEASURE {
                let t = self.test.take().unwrap();
                self.finish_test(t, now, got_best);
            }
            return self.rate;
        }

        // 막힌 시간 합 (update 사이 간격은 50ms까지만 셈)
        let dt = self.last_update.map_or(0.0, |t| (now - t).as_secs_f64() * 1000.0).min(50.0);
        self.last_update = Some(now);
        let troubled = q > self.target;
        if troubled {
            self.trouble.push_back((now, dt));
            self.calm_since = now;
            // 빨리 올리다가 막힘 → 그만하고 보통 방식으로
            if self.fast_to > 0.0 && self.fast_up {
                (self.fast_to, self.last_fast) = (0.0, Some(now));
            }
        }
        while self.trouble.front().is_some_and(|(t, _)| now - *t > TROUBLE_WINDOW) {
            self.trouble.pop_front();
        }
        let trouble: f64 = self.trouble.iter().map(|(_, d)| d).sum();
        let persistent = troubled && trouble > TROUBLE;
        if persistent {
            self.last_persistent = now;
        }
        // 밀림 한 번: 시작된 때를 기억하고, WINDOW 넘게 가라앉으면 끝
        if troubled {
            self.under_since = None;
            let since = *self.over_since.get_or_insert(now);
            self.longest = self.longest.max((now - since).as_secs_f64() * 1000.0);
        } else if self.over_since.is_some() {
            let u = *self.under_since.get_or_insert(now);
            if now - u > WINDOW {
                (self.over_since, self.under_since, self.handled) = (None, None, false);
            }
        }

        // 검증된 속도: 최근 PROVE 동안 오래 밀리지 않았고 그동안 실제로 보낸 가장 낮은 화질
        // (프레임 건너뛰기가 없어야 한다고 하면 무작위 손실이 있는 길에서는 검증이 안 되어 튈 때마다 내려간다)
        let held = if loaded { self.rate } else { 0.0 };
        match self.rate_hist.back_mut() {
            Some((t, r)) if now - *t < Duration::from_millis(250) => *r = r.min(held),
            _ => self.rate_hist.push_back((now, held)),
        }
        while self.rate_hist.front().is_some_and(|(t, _)| now - *t > PROVE) {
            self.rate_hist.pop_front();
        }
        if warm
            && now - self.last_persistent > PROVE
            && self.rate_hist.front().is_some_and(|(t, _)| now - *t > PROVE - Duration::from_millis(300))
        {
            let low = self.rate_hist.iter().map(|(_, r)| *r).fold(f64::MAX, f64::min);
            self.proven = self.proven.max(low);
        }

        // 막힘 기준 되돌리기: 최근 10초 동안 대기열이 기준의 40%도 안 됐으면 1초에 3ms씩 처음 값 쪽으로
        if self.target > TARGET_MIN && now - self.last_ease > Duration::from_secs(1) && self.q_hist.len() >= 50 {
            let mut v: Vec<f64> = self.q_hist.iter().map(|(_, q)| *q).collect();
            if pct(&mut v, 0.9) < self.target * 0.4 {
                self.target = (self.target - 3.0).max(TARGET_MIN);
            }
            self.last_ease = now;
        }

        // 한 번 내린 뒤에는 그 효과가 보일 때까지(평소 왕복 + 0.1초) 다시 내리지 않음 — 같은 밀림을 여러 번 세면
        // 몇 초 만에 바닥까지 내려간다 (7차 재시험: 20 → 8.5 → 4.3 → 1.9 를 3초 안에)
        let settle = Duration::from_secs_f64(((base + 100.0) / 1000.0).max(WINDOW.as_secs_f64()));
        let can_down = warm && now - self.last_down > settle;
        // 회선 때문에 프레임을 건너뛰었거나 지금 속도만큼 보내고 있었으면 전달 속도로 회선을 잴 수 있음
        let measured = !self.waits.is_empty() || sent >= self.rate * 0.7;
        if persistent && can_down && (!measured || got_best < self.rate * 0.7) {
            // 회선이 정말 모자람: 최근 3초 동안 가장 잘 전달된 속도도 지금 속도에 한참 못 미침 → 그 85%로.
            // 잴 수 없으면(화면이 거의 안 바뀜) 지금 속도에서 15%만
            self.drop_at = if measured { self.rate.min(got_best.max(self.rate * 0.4)) } else { self.rate };
            self.down(now, self.drop_at * 0.85);
            self.proven = self.proven.min(self.rate);
            self.cuts += 1;
            self.trouble.clear();
            if self.first_ack.is_some_and(|t| now - t < FAST_EARLY) {
                let before = self.downs.iter().map(|(_, r)| *r).fold(0.0, f64::max);
                self.arm_fast(now, before);
            }
        } else if persistent || troubled {
            if can_down && persistent {
                // 오래 밀림: 검증된 속도와 상관없이 10%씩 (회선이 나빠졌거나 속도 제한 위에 머무름)
                self.drop_at = self.rate;
                self.down(now, self.rate * TRIM);
                self.proven = self.proven.min(self.rate);
                self.trims += 1;
                self.trouble.clear();
            } else if can_down && !self.handled {
                if measured && self.rate > self.proven * 1.01 {
                    // 검증된 속도보다 위로 올린 뒤 튐 → 올린 탓일 수 있으므로 10%
                    self.drop_at = self.rate;
                    self.down(now, self.rate * TRIM);
                    self.trims += 1;
                } else {
                    // 이미 실어 나른 속도(또는 화면이 거의 안 바뀌어 적게 보냄)에서 짧게 튐 → 회선 탓, 그대로
                    self.ignored += 1;
                    self.handled = true;
                }
            }
            // 내려도 계속 밀리면(5초 안에 세 번, 합쳐서 25% 넘게) 내려서 나아지는지 확인
            if warm
                && self.downs.len() >= 3
                && self.downs.front().is_some_and(|(_, r)| self.rate < r * 0.75)
                && now >= self.next_test
            {
                let restore = self.downs.iter().map(|(_, r)| *r).fold(0.0, f64::max);
                let rate = (got.min(self.rate) * 0.5).max(MIN_RATE);
                let drain = Duration::from_secs_f64(((base + 150.0) / 1000.0).max(0.3));
                let mut v: Vec<f64> =
                    self.q_hist.iter().filter(|(t, _)| now - *t < Duration::from_secs(2)).map(|(_, q)| *q).collect();
                let before = pct(&mut v, 0.9);
                self.test = Some(Test { start: now, drain, restore, rate, before, qs: Vec::new(), measured });
                self.rate = rate;
                self.downs.clear();
            }
        } else if q < self.target * 0.5 {
            // 올리기 (0.5초마다): 1초 넘게 막히지 않았고 지금 속도의 절반 넘게 실제로 보내고 있으면 — 지난번에 밀린 속도보다
            // 아래면 빨리, 그 위 1.3배까지는 조금씩, 그보다 위면 중간으로. 10초 넘게 조용하면 지난번 밀린 속도는 잊는다.
            // 화면이 거의 안 바뀌어 보낼 게 적으면 (올려도 확인할 길이 없으므로) 5초 넘게 조용할 때만
            let calm = now - self.calm_since;
            if calm > Duration::from_secs(10) {
                self.drop_at = self.max;
            }
            let limited = sent < self.rate * 0.5;
            // 빨리 되찾는 중이면 화면이 거의 안 바뀌어도 (내리기 전에 이미 보내던 화질이므로)
            let fast = self.rate < self.fast_to;
            if self.rate < self.max
                && now - self.last_up > Duration::from_millis(500)
                && (calm > Duration::from_secs(1) && (!limited || fast) || calm > Duration::from_secs(5))
            {
                let k = if fast {
                    FAST_UP
                } else if limited {
                    1.12
                } else if self.rate < self.drop_at * 0.95 {
                    1.1
                } else if self.rate < self.drop_at * 1.3 {
                    1.05
                } else {
                    1.12
                };
                let up = if fast { (self.rate * k).min(self.fast_to) } else { self.rate * k };
                self.fast_up |= fast;
                self.rate = up.min(self.max);
                self.last_up = now;
                if self.rate >= self.fast_to {
                    self.fast_to = 0.0;
                }
            }
        }
        self.rate
    }

    /// 확인 끝 (대기열은 0.1초 칸마다 가장 큰 값의 90%):
    /// - 낮춘 동안에도 막힘 기준의 60% 넘게 튐 → 회선 자체의 흔들림: 막힘 기준을 그 튐(95%)보다 넉넉히 올리고 화질을 되돌림
    /// - 확인 전에는 기준의 80% 넘게 튀었는데 낮추자 가라앉음(또는 절반 아래로 줄어듦) → 회선이 모자람: 최근 가장 잘
    ///   전달된 속도의 85%로. 줄었어도 남은 튐이 크면 막힘 기준도 그만큼 올림
    /// - 확인 전에도 대체로 조용했음 → 알 수 없음: 내리기 전 화질의 90%로, 단 최근 가장 잘 전달된 속도까지만
    /// (낮춘 동안은 우리 대기열이 비므로 그때 잰 튐은 회선 몫 — 정말 모자랐다면 작게 재져서 기준이 거의 안 오른다)
    fn finish_test(&mut self, t: Test, now: Instant, got_best: f64) {
        let mut qs: Vec<f64> = t.qs.iter().map(|(_, q)| *q).collect();
        let (p90, p95) = (pct(&mut qs, 0.9), pct(&mut qs, 0.95));
        let old = self.target;
        let calm = qs.len() < 3 || p90 < old * 0.6;
        // 낮추자 절반 아래로 줄었으면 우리가 쌓은 대기열이 있었던 것 (남은 튐은 회선 몫). 예: 2 Mbps 회선에 20 Mbps로
        // 막 접속했을 때 2719 → 573ms를 "흔들림"으로 보고 20 Mbps로 되돌려 10초쯤 화면이 멎었다
        let fell_q = t.before > old * 0.8 && p90 < t.before * 0.5;
        // 대기열이 아주 깊으면(수 초) 낮춰도 그 사이에 안 빠져서 그대로인 것처럼 보인다 (대기열이 빠지는 속도는 회선 속도와
        // 보내는 속도의 차이뿐). 12-05 밤 중계(1~2 Mbps, 대기열 4~6초): 3197 → 4752ms, 3592 → 4855ms를 "흔들림"으로
        // 보고 20 Mbps로 되돌려 몇 초씩 멎었다. 그래서 그런 때는 지연이 아니라 전달 속도로도 본다 (SHORT_PROOF)
        let proof = t.measured && t.before > PROOF_QUEUE && got_best < t.restore * SHORT_PROOF;
        let fell = fell_q || proof;
        // 흔들림 확인 뒤 막힘 기준의 여유: 한 방향 지연은 흔들림이 고르게 퍼져서(왕복은 두 방향이 더해져 끝이 드묾)
        // 1초 동안 잰 95%가 실제 끝과 거의 같다 → 더 넉넉히 (흉내 11: 1.2배면 막힘 없는 60 Mbps 회선에서도 7~18로 내려갔다)
        let noise_target = (p95 * if self.owd_used { 1.5 } else { 1.2 } + 10.0).clamp(old, TARGET_MAX);
        if calm && t.before <= old * 0.8 {
            self.rate = (t.restore * TRIM).min(got_best).max(t.rate);
            self.next_test = now + TEST_GAP_NOISE;
            self.note = Some(format!(
                "화질을 낮춰 봤지만 그 전에도 대체로 조용했음 (튐 {:.0} → {p90:.0}ms): 화질 {:.1}Mbps",
                t.before,
                self.rate / 1e6
            ));
        } else if !calm && !fell {
            self.target = noise_target;
            self.next_test = now + TEST_GAP_NOISE;
            self.rate = t.restore;
            self.drop_at = self.drop_at.max(t.restore);
            self.tests_noise += 1;
            self.note = Some(format!(
                "화질을 낮춰도 지연이 그대로 튐 ({:.0} → {p90:.0}ms) → 회선 자체의 흔들림: 막힘 기준 {old:.0} → {:.0}ms, 화질 {:.1}Mbps로 되돌림",
                t.before,
                self.target,
                self.rate / 1e6
            ));
        } else {
            self.drop_at = got_best.min(t.restore);
            self.rate = (self.drop_at * 0.85).max(t.rate);
            self.proven = self.proven.min(self.rate);
            self.next_test = now + TEST_GAP_SHORT;
            self.tests_short += 1;
            // 줄었어도 기준보다 높게 남은 튐은 회선 몫 → 막힘 기준을 그만큼 (안 그러면 그 튐 때문에 계속 내린다 — 흉내 12)
            // (전달 속도만으로 모자라다고 본 때는 남은 튐이 아직 안 빠진 우리 대기열이라 기준을 올리지 않는다.
            // 올려도 TARGET_MAX에 닿을 뿐이고, 흉내 20은 기준을 30에 둘 때 훨씬 나았다)
            if !calm && fell_q {
                self.target = noise_target;
            }
            let fast = self.arm_fast(now, t.restore);
            self.note = Some(format!(
                "{}: 화질 {:.1}Mbps에서 다시 {} (튐 {:.0} → {p90:.0}ms, 막힘 기준 {old:.0} → {:.0}ms)",
                if fell_q {
                    "화질을 낮추자 지연이 줄어듦 → 회선이 모자람".to_string()
                } else {
                    format!(
                        "대기열이 아직 안 빠졌지만 최근 실어 나른 속도가 {:.1}Mbps뿐 (되돌릴 화질 {:.1}Mbps) → 회선이 모자람",
                        got_best / 1e6,
                        t.restore / 1e6
                    )
                },
                self.rate / 1e6,
                if fast { format!("{:.1}Mbps까지 빨리 올려 봄", t.restore / 1e6) } else { "조금씩 올림".to_string() },
                t.before,
                self.target
            ));
        }
        self.last_down = now;
        self.calm_since = now;
        self.trouble.clear();
        (self.over_since, self.under_since, self.handled) = (None, None, false);
    }
}

/// 아주 느린 회선: 화질(비트레이트)이 화면 크기·fps에 비해 너무 낮으면 프레임이 뭉개진다. 그때는 fps를 줄여
/// 프레임마다 쓸 비트를 지킨다 (화질 = 프레임당 비트 × fps). 기준: 화소마다 프레임당 BPP_MIN 비트.
/// 1920×1080·60fps면 약 5 Mbps 아래부터, 1 Mbps면 15fps.
pub const BPP_MIN: f64 = 0.04;
/// 이보다는 줄이지 않는다 (조작이 너무 끊겨 보임)
pub const MIN_FPS: u32 = 15;
/// 바꾼 뒤 이만큼은 그대로 (왔다 갔다 하지 않게)
const CAP_HOLD: Duration = Duration::from_secs(2);
/// 올릴 때는 여유가 이만큼 이어져야 (화질 자동 조절이 몇 초마다 조금씩 올렸다 내렸다 하는 것을 따라 fps가 50 ↔ 60을
/// 2~5초마다 오갔다 — H2 측정, 2560×1440 10 Mbps)
const UP_HOLD: Duration = Duration::from_secs(5);

pub struct FpsCap {
    /// 지금 쓰는 fps
    pub fps: u32,
    want: u32,
    changed: Option<Instant>,
    /// 올릴 만큼 여유가 생긴 때 (여유가 끊기면 None)
    room_since: Option<Instant>,
    /// 바뀌었을 때 로그 한 줄
    pub note: Option<String>,
}

impl FpsCap {
    pub fn new(want: u32) -> FpsCap {
        FpsCap { fps: want, want, changed: None, room_since: None, note: None }
    }

    /// rate: 화질 (bps), px: 보내는 화소 수, want: 요청 fps. 지금 쓸 fps를 돌려준다
    pub fn update(&mut self, rate: f64, px: f64, want: u32, now: Instant) -> u32 {
        if want != self.want {
            // 요청이 바뀌면 처음부터
            (self.want, self.fps, self.changed, self.room_since) = (want, want, None, None);
        }
        let floor = MIN_FPS.min(want);
        let ideal = rate / (BPP_MIN * px.max(1.0));
        let target = if ideal >= want as f64 { want } else { ((ideal / 5.0).floor() as u32 * 5).clamp(floor, want) };
        let held = self.changed.is_some_and(|t| now - t < CAP_HOLD);
        // 올릴 때는 지금보다 20% 넘게 여유가 UP_HOLD 동안 이어졌을 때만
        let room = target > self.fps && ideal >= self.fps as f64 * 1.2;
        if !room {
            self.room_since = None;
        }
        let roomy = room && now - *self.room_since.get_or_insert(now) >= UP_HOLD;
        let next = if target < self.fps && !held {
            target
        } else if roomy && !held {
            target
        } else {
            self.fps
        };
        if next != self.fps {
            self.note = Some(if next < want {
                format!("회선이 느려서 fps {} → {next} (화질 {:.1}Mbps, 프레임마다 화질을 지키려고)", self.fps, rate / 1e6)
            } else {
                format!("회선이 나아져서 fps {} → {next} (화질 {:.1}Mbps)", self.fps, rate / 1e6)
            });
            (self.fps, self.changed, self.room_since) = (next, Some(now), None);
        }
        self.fps
    }
}

/// 자주 바뀌지 않던 모니터가 갑자기 바뀌기 시작할 때를 위해 남겨 두는 여유 (쓰고 있는 몫의 이만큼)
const SPARE: f64 = 0.25;
/// 몫을 다시 정하는 간격 (갑자기 늘면 바로)
const SPLIT_EVERY: Duration = Duration::from_millis(200);
/// 덜 바뀐다고 볼 때는 이만큼에 걸쳐 천천히 (늘 때는 바로)
const CALM_DOWN: f64 = 1.0;

/// 모니터 여러 대를 따로 보낼 때 회선의 화질(RateCtl::rate)을 나누는 몫.
///
/// 인코더는 받은 비트레이트를 정해 둔 fps로 나눠 프레임마다 쓰고, 화면이 바뀔 때만 프레임을 보낸다. 그래서 비트레이트를 그냥
/// 화소 수대로 나누면 가만히 있는 모니터의 몫은 버려진다. 여기서는 화소당 프레임당 비트를 모든 모니터에 똑같이 주고, 실제로
/// 나가는 양의 합이 회선의 화질이 되게 한다: 몫 = 내 화소 ÷ Σ(화소 × 얼마나 자주 바뀌는지) — 모두 늘 바뀌면 화소 수대로다.
/// 가만히 있는 모니터도 어쩌다 바뀌면 다른 모니터와 같은 화질로 나간다 (몫의 합이 1을 넘을 수 있지만 거의 보내지 않는다).
#[derive(Default)]
pub struct Split {
    mons: Vec<Part>,
    /// 몫을 정할 때 쓴 값 (화소 × 바뀌는 정도의 합 + 여유)과 정한 때
    sum: f64,
    at: Option<Instant>,
}

struct Part {
    mon: u32,
    /// 보내는 화소 수
    px: f64,
    /// 얼마나 자주 바뀌는지: 목표 fps만큼 보내면 1
    busy: f64,
    /// 마지막 프레임(또는 회선 때문에 기다린 때)과 그때의 프레임 간격 목표 (초)
    last: Instant,
    gap: f64,
    /// 몫을 정할 때 쓴 바뀌는 정도 (천천히 줄어든다)
    held: f64,
}

impl Split {
    /// 모니터를 보내기 시작했거나 크기가 바뀜. 얼마나 바뀌는지 모르는 동안은 늘 바뀐다고 본다
    pub fn set(&mut self, mon: u32, px: f64, now: Instant) {
        self.remove(mon);
        self.mons.push(Part { mon, px: px.max(1.0), busy: 1.0, last: now, gap: 1.0 / 60.0, held: 1.0 });
    }

    pub fn remove(&mut self, mon: u32) {
        self.mons.retain(|m| m.mon != mon);
        self.at = None;
    }

    pub fn len(&self) -> usize {
        self.mons.len()
    }

    /// 프레임 하나를 보냄 (fps: 지금 목표)
    pub fn on_frame(&mut self, mon: u32, fps: u32, now: Instant) {
        if let Some(m) = self.mons.iter_mut().find(|m| m.mon == mon) {
            let gap = 1.0 / fps.max(1) as f64;
            let dt = (now - m.last).as_secs_f64();
            // 몇 장이면 따라잡게 (프레임 간격은 조금씩 흔들리므로 한 장으로 정하지 않는다)
            m.busy += ((gap / dt.max(gap)) - m.busy) * 0.3;
            (m.last, m.gap) = (now, gap);
        }
    }

    /// 회선 때문에 기다리는 중: 화면이 안 바뀐 것이 아니므로 바뀌는 정도를 줄이지 않는다 (줄이면 막힌 회선에서 몫이 도로 커진다)
    pub fn hold(&mut self, mon: u32, now: Instant) {
        if let Some(m) = self.mons.iter_mut().find(|m| m.mon == mon) {
            m.last = now;
        }
    }

    /// 이 모니터의 몫 (0~1, 모르는 모니터면 None)
    pub fn share(&mut self, mon: u32, now: Instant) -> Option<f64> {
        let me = self.mons.iter().find(|m| m.mon == mon)?.px;
        let dt = self.at.map(|t| now - t);
        // 지금 바뀌는 정도 (한동안 안 보냈으면 그만큼 낮게)
        let busy = |m: &Part| m.busy.min(m.gap * 2.0 / (now - m.last).as_secs_f64().max(m.gap * 2.0));
        let (all, used) = self.mons.iter().fold((0.0, 0.0), |s, m| (s.0 + m.px, s.1 + m.px * busy(m)));
        let due = dt.is_none_or(|d| d >= SPLIT_EVERY);
        if due || used > self.sum {
            let fall = dt.map_or(0.0, |d| d.as_secs_f64() / CALM_DOWN);
            let mut held = 0.0;
            for m in &mut self.mons {
                m.held = (m.held - fall).max(busy(m)).clamp(0.0, 1.0);
                held += m.px * m.held;
            }
            self.sum = (held * (1.0 + SPARE)).min(all).max(1.0);
            self.at = Some(now);
        }
        Some((me / self.sum).min(1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 60fps로 한 모니터는 늘, 다른 모니터는 on일 때만 프레임을 보낸다 → 마지막 몫들
    fn play(s: &mut Split, t: &mut Instant, secs: f64, on: impl Fn(u32, usize) -> bool) -> (f64, f64) {
        for i in 0..(secs * 60.0) as usize {
            *t += Duration::from_micros(16_667);
            for m in [1, 2] {
                if on(m, i) {
                    s.on_frame(m, 60, *t);
                }
                s.share(m, *t);
            }
        }
        (s.share(1, *t).unwrap(), s.share(2, *t).unwrap())
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.03
    }

    #[test]
    fn busy_monitors_split_by_pixels() {
        let (mut s, mut t) = (Split::default(), Instant::now());
        assert_eq!(s.share(1, t), None); // 한 대만 보낼 때는 나누지 않는다
        s.set(1, 3.0 * PX, t);
        assert_eq!(s.share(1, t), Some(1.0));
        s.set(2, PX, t);
        assert_eq!((s.share(1, t), s.share(2, t), s.share(3, t)), (Some(0.75), Some(0.25), None)); // 아직 모르면 늘 바뀐다고
        let (a, b) = play(&mut s, &mut t, 3.0, |_, _| true);
        assert!(near(a, 0.75) && near(b, 0.25), "{a} {b}");
        s.remove(1);
        assert_eq!(s.share(2, t), Some(1.0));
    }

    #[test]
    fn quiet_monitor_leaves_its_part_to_the_other() {
        let (mut s, mut t) = (Split::default(), Instant::now());
        s.set(1, PX, t);
        s.set(2, PX, t);
        // 2번이 가만히 있으면 1번이 여유(25%)만 남기고 다 쓴다. 2번도 어쩌다 바뀌면 같은 화질로
        let (a, b) = play(&mut s, &mut t, 3.0, |m, _| m == 1);
        assert!(near(a, 0.8) && near(b, 0.8), "{a} {b}");
        // 30fps 동영상이면 절반만 쓴다고 본다: 1 / (1.5 × 1.25)
        let (a, _) = play(&mut s, &mut t, 3.0, |m, i| m == 1 || i % 2 == 0);
        assert!(near(a, 1.0 / 1.875), "{a}");
        // 2번이 다시 바뀌기 시작하면 0.2초 안에 반씩
        play(&mut s, &mut t, 3.0, |m, _| m == 1);
        let (a, b) = play(&mut s, &mut t, 0.2, |_, _| true);
        assert!(a < 0.55 && b < 0.55, "{a} {b}");
        // 잠깐(0.3초) 멈춘 것으로 크게 바뀌지 않는다
        play(&mut s, &mut t, 2.0, |_, _| true);
        let (a, _) = play(&mut s, &mut t, 0.3, |m, _| m == 1);
        assert!(a < 0.6, "{a}");
        // 둘 다 가만히 있으면 각자 설정한 화질까지
        let (a, b) = play(&mut s, &mut t, 3.0, |_, _| false);
        assert_eq!((a, b), (1.0, 1.0));
    }

    #[test]
    fn waiting_for_the_line_is_not_being_quiet() {
        let (mut s, mut t) = (Split::default(), Instant::now());
        s.set(1, PX, t);
        s.set(2, PX, t);
        play(&mut s, &mut t, 1.0, |_, _| true);
        // 회선이 막혀 네 번에 한 번만 보낸다 (나머지는 기다림)
        for i in 0..240 {
            t += Duration::from_micros(16_667);
            for m in [1, 2] {
                if i % 4 == 0 { s.on_frame(m, 60, t) } else { s.hold(m, t) }
                assert!(near(s.share(m, t).unwrap(), 0.5), "{i}");
            }
        }
    }

    const PX: f64 = 1920.0 * 1080.0;

    #[test]
    fn fps_cap_lowers_on_slow_lines_and_recovers_slowly() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut c = FpsCap::new(60);
        // 넉넉하면 그대로
        assert_eq!(c.update(20e6, PX, 60, at(0)), 60);
        assert_eq!(c.update(5.2e6, PX, 60, at(100)), 60);
        // 2 Mbps: 2e6 / (0.04 × 2.07M) = 24 → 20 (5 단위로 내림)
        assert_eq!(c.update(2e6, PX, 60, at(200)), 20);
        assert!(c.note.take().unwrap().contains("60 → 20"));
        // 바꾼 뒤 2초는 그대로 (더 느려져도)
        assert_eq!(c.update(1e6, PX, 60, at(1000)), 20);
        // 그 뒤 1 Mbps → 12 → 가장 낮은 15
        assert_eq!(c.update(1e6, PX, 60, at(2300)), 15);
        // 나아져도 5초 동안 이어져야 올림 (3 Mbps → 36 → 35). 중간에 여유가 끊기면 처음부터
        assert_eq!(c.update(3e6, PX, 60, at(5100)), 15);
        assert_eq!(c.update(1e6, PX, 60, at(7000)), 15);
        assert_eq!(c.update(3e6, PX, 60, at(8000)), 15);
        assert_eq!(c.update(3e6, PX, 60, at(12000)), 15);
        assert_eq!(c.update(3e6, PX, 60, at(13100)), 35);
        // 조금 나아진 것(41: 35 × 1.2 = 42 미만)으로는 안 올림
        assert_eq!(c.update(3.4e6, PX, 60, at(15200)), 35);
        assert_eq!(c.update(3.4e6, PX, 60, at(21000)), 35);
        // 넉넉하면 (5초 뒤) 요청 fps로
        assert_eq!(c.update(20e6, PX, 60, at(21100)), 35);
        assert_eq!(c.update(20e6, PX, 60, at(26200)), 60);
        // 요청이 15보다 작으면 그 아래로는 안 내림
        let mut c = FpsCap::new(10);
        assert_eq!(c.update(0.2e6, PX, 10, at(0)), 10);
        // 요청을 바꾸면 처음부터
        let mut c = FpsCap::new(60);
        assert_eq!(c.update(2e6, PX, 60, at(0)), 20);
        assert_eq!(c.update(20e6, PX, 90, at(100)), 90);
    }
}
