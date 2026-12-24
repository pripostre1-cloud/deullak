//! 여러 대 보기에서 모니터마다 하나씩 도는 디코딩 스레드.
//!
//! 한 모니터의 디코더가 느리거나 만들어지지 않아도 다른 모니터와 그리기가 멈추지 않게 따로 돌린다.
//! 순번 확인, 키 프레임 다시 받기, 디코더 다시 만들기를 모두 이 스레드가 맡고, 그리기 스레드는 가장 새 그림만
//! 가져간다 (`Out`). 한 대만 볼 때는 쓰지 않는다 — 그때는 그리기 스레드가 바로 디코딩한다.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::decode::Codec;
use crate::log;
use crate::render::{PacketDecision, SeqTracker};

/// 디코딩이 이만큼 밀리면 따라잡으려 하지 않고 다음 키 프레임으로 건너뛴다
const LATE: Duration = Duration::from_millis(500);
/// 디코더를 못 만들었을 때 다시 해 보는 간격 (실패할 때마다 두 배)
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// 잇달아 이만큼 디코딩에 실패하면 디코더가 안 되는 것으로 본다 (GPU 디코더는 첫 장에서야 실패하기도 한다)
const MAX_ERRORS: u32 = 3;
/// 스레드가 멈춰 버려도 메모리가 끝없이 늘지 않게
const QUEUE: usize = 512;

/// 디코더 하나 (시험에서는 가짜)
pub(crate) trait Dec {
    type Pic;
    fn decode(&mut self, data: &[u8]) -> Result<Vec<Self::Pic>, String>;
    fn bt709(&self) -> bool;
}

pub(crate) struct Packet {
    pub codec: Codec,
    pub key: bool,
    pub lo: Option<u8>,
    /// 호스트가 알려 준 화면 크기
    pub size: (u32, u32),
    pub data: Vec<u8>,
    pub cap: f64,
    pub at: Instant,
    /// 멈췄다가 다시 나올 때마다 달라지는 번호 (멈추기 전의 그림이 뒤늦게 나오지 않게)
    pub turn: u32,
}

enum Job {
    /// bool: 이 앞에서 버린 패킷이 있음
    Packet(Packet, bool),
    /// 이 모니터가 멈춤: 디코더를 놓는다
    Off,
}

/// 디코딩된 그림 한 장
pub(crate) struct Pic<P> {
    pub frame: P,
    pub size: (u32, u32),
    pub bt709: bool,
    pub cap: f64,
    pub turn: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Fail {
    pub codec: Codec,
    pub since: Instant,
}

/// 디코딩 스레드가 그리기 스레드에 남겨 두는 것
pub(crate) struct Out<P> {
    /// 아직 가져가지 않은 가장 새 그림
    pub pic: Option<Pic<P>>,
    pub dec_ms: Vec<f64>,
    /// 가져가기 전에 다음 그림이 덮어쓴 수
    pub overwritten: u32,
    /// 지금 쓰는 디코더
    pub dec: Option<Codec>,
    /// 디코더가 안 됨 (다시 되면 None)
    pub fail: Option<Fail>,
}

pub(crate) struct Worker<P> {
    tx: Option<SyncSender<Job>>,
    out: Arc<Mutex<Out<P>>>,
    busy: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    turn: Arc<AtomicU32>,
    lost: bool,
    thread: Option<JoinHandle<()>>,
}

impl<P: Send + 'static> Worker<P> {
    /// label: 로그에 쓸 모니터 번호 (1부터). open: 디코더 만들기, kf: 키 프레임 요청, wake: 그리기 스레드 깨우기
    pub fn start<D: Dec<Pic = P>>(
        label: usize,
        open: impl FnMut(Codec, (u32, u32)) -> Result<D, String> + Send + 'static,
        kf: impl FnMut() + Send + 'static,
        wake: impl FnMut() + Send + 'static,
    ) -> Worker<P> {
        let out = Arc::new(Mutex::new(Out { pic: None, dec_ms: Vec::new(), overwritten: 0, dec: None, fail: None }));
        let (busy, closed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let turn = Arc::new(AtomicU32::new(0));
        let (tx, rx) = sync_channel(QUEUE);
        let (o, b, c, t) = (out.clone(), busy.clone(), closed.clone(), turn.clone());
        let thread = std::thread::Builder::new()
            .name(format!("decode-{label}"))
            .spawn(move || run(Core::new(label, open, kf, wake, o, t), rx, &b, &c))
            .expect("decode thread");
        Worker { tx: Some(tx), out, busy, closed, turn, lost: false, thread: Some(thread) }
    }

    pub fn send(&mut self, p: Packet) {
        let lost = self.lost;
        self.lost = !self.push(Job::Packet(p, lost));
    }

    /// 모니터가 멈춤: 디코더와 아직 안 가져간 그림·상태를 놓는다 (큐가 가득 차도 기다리지 않는다)
    pub fn off(&mut self) -> u32 {
        let mut o = self.out.lock().unwrap();
        let next = self.turn.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        (o.pic, o.dec, o.fail) = (None, None, None);
        drop(o);
        self.lost = false;
        // 스레드가 쉬고 있으면 깨운다 (큐가 가득 차 있으면 이미 돌고 있으므로 세대 변화를 바로 본다)
        let _ = self.push(Job::Off);
        next
    }

    fn push(&self, j: Job) -> bool {
        self.busy.fetch_add(1, Ordering::SeqCst);
        let ok = self.tx.as_ref().is_some_and(|tx| tx.try_send(j).is_ok());
        if !ok {
            self.busy.fetch_sub(1, Ordering::SeqCst);
        }
        ok
    }

    /// 넘긴 패킷 가운데 아직 끝나지 않은 것이 있는지
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst) > 0
    }

    pub fn out(&self) -> std::sync::MutexGuard<'_, Out<P>> {
        self.out.lock().unwrap()
    }
}

impl<P> Worker<P> {
    /// 그만두게 하고, 끝나기를 기다릴 수 있게 스레드를 돌려준다
    pub fn close(mut self) -> Option<JoinHandle<()>> {
        self.thread.take()
    }
}

/// 버리면 스레드는 하던 한 장만 마치고 디코더를 놓고 끝난다 (여기서 기다리지는 않는다)
impl<P> Drop for Worker<P> {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.tx = None;
    }
}

fn run<D: Dec, O, K, W>(mut c: Core<D, O, K, W>, rx: Receiver<Job>, busy: &AtomicUsize, closed: &AtomicBool)
where
    O: FnMut(Codec, (u32, u32)) -> Result<D, String>,
    K: FnMut(),
    W: FnMut(),
{
    use windows::Win32::Media::MediaFoundation::{MFSTARTUP_NOSOCKET, MFShutdown, MFStartup};
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let _ = MFStartup(crate::decode::MF_VERSION, MFSTARTUP_NOSOCKET);
    }
    let mut q: VecDeque<Job> = VecDeque::new();
    while !closed.load(Ordering::SeqCst) {
        if q.is_empty() {
            let r = if c.waiting() {
                rx.recv_timeout(Duration::from_millis(100))
            } else {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match r {
                Ok(j) => q.push_back(j),
                Err(RecvTimeoutError::Timeout) => {
                    c.tick(Instant::now());
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        q.extend(rx.try_iter());
        let before = q.len();
        c.sync_off();
        c.trim(&mut q, Instant::now());
        if let Some(j) = q.pop_front() {
            c.job(j);
        }
        busy.fetch_sub(before - q.len(), Ordering::SeqCst);
        c.tell();
    }
    drop(c);
    unsafe {
        let _ = MFShutdown();
        windows::Win32::System::Com::CoUninitialize();
    }
}

struct Core<D: Dec, O, K, W> {
    label: usize,
    open: O,
    kf: K,
    wake: W,
    out: Arc<Mutex<Out<D::Pic>>>,
    turn: Arc<AtomicU32>,
    seen_turn: u32,
    dec: Option<D>,
    shape: Option<(Codec, (u32, u32))>,
    seq: SeqTracker,
    /// 디코더를 다 만든 때 (만드는 동안 쌓인 것은 밀린 것으로 치지 않는다)
    ready_at: Option<Instant>,
    /// 키 프레임이 필요한데 너무 잦아서 아직 요청하지 않음 (화면이 안 바뀌어 다음 패킷이 없어도 잊지 않게)
    want: bool,
    /// 디코더를 못 만듦: 다시 해 볼 때와 그다음 간격
    retry: Option<Instant>,
    wait: Duration,
    errors: u32,
    /// 그리기 스레드에 알릴 것이 있음
    news: bool,
}

impl<D: Dec, O, K, W> Core<D, O, K, W>
where
    O: FnMut(Codec, (u32, u32)) -> Result<D, String>,
    K: FnMut(),
    W: FnMut(),
{
    fn new(label: usize, open: O, kf: K, wake: W, out: Arc<Mutex<Out<D::Pic>>>, turn: Arc<AtomicU32>) -> Self {
        let seen_turn = turn.load(Ordering::SeqCst);
        Core {
            label, open, kf, wake, out, turn, seen_turn,
            dec: None, shape: None, seq: SeqTracker::new(), ready_at: None, want: false,
            retry: None, wait: RETRY_MIN, errors: 0, news: false,
        }
    }

    fn reset_off(&mut self) {
        (self.dec, self.shape, self.ready_at, self.retry, self.want) = (None, None, None, None, false);
        (self.wait, self.errors) = (RETRY_MIN, 0);
        self.seq.reset();
    }

    /// 멈춤 세대가 바뀌었으면(큐가 차서 Job::Off가 버려졌을 때도) 디코더·상태를 바로 놓는다
    fn sync_off(&mut self) {
        let cur = self.turn.load(Ordering::SeqCst);
        if cur != self.seen_turn {
            self.seen_turn = cur;
            self.reset_off();
        }
    }

    /// 패킷이 없어도 때가 되면 할 일이 있는지
    fn waiting(&self) -> bool {
        self.want || self.retry.is_some()
    }

    fn tick(&mut self, now: Instant) {
        self.sync_off();
        if self.retry.is_some_and(|t| now >= t) {
            // 디코더를 다시 만들어 볼 때: 키 프레임부터 받아야 한다
            self.retry = None;
            self.want = true;
        }
        if self.want && self.retry.is_none() {
            self.ask(now);
        }
    }

    fn ask(&mut self, now: Instant) {
        self.want = !self.seq.on_decode_error(now);
        if !self.want {
            (self.kf)();
        }
    }

    fn tell(&mut self) {
        if std::mem::take(&mut self.news) {
            (self.wake)();
        }
    }

    /// 밀린 것 버리기: 지난 세대와 멈춤 앞의 것은 모두, 너무 늦었으면 가장 새 키 프레임 앞까지
    fn trim(&mut self, q: &mut VecDeque<Job>, now: Instant) {
        let turn = self.seen_turn;
        q.retain(|j| !matches!(j, Job::Packet(p, _) if p.turn != turn));
        if let Some(i) = q.iter().rposition(|j| matches!(j, Job::Off)) {
            q.drain(..i);
            return;
        }
        let Some(Job::Packet(first, _)) = q.front() else { return };
        let from = self.ready_at.map_or(first.at, |t| t.max(first.at));
        if self.dec.is_none() || now.saturating_duration_since(from) <= LATE {
            return;
        }
        match q.iter().rposition(|j| matches!(j, Job::Packet(p, _) if p.key)) {
            Some(i) => {
                q.drain(..i);
            }
            None => {
                q.clear();
                self.ask(now);
            }
        }
    }

    fn job(&mut self, j: Job) {
        match j {
            Job::Packet(p, lost) => self.packet(p, lost, Instant::now()),
            Job::Off => {
                self.sync_off();
                self.reset_off();
                let mut o = self.out.lock().unwrap();
                if self.turn.load(Ordering::SeqCst) == self.seen_turn {
                    (o.pic, o.dec, o.fail) = (None, None, None);
                }
            }
        }
    }

    fn packet(&mut self, p: Packet, lost: bool, now: Instant) {
        self.sync_off();
        if p.turn != self.seen_turn {
            return;
        }
        if self.shape != Some((p.codec, p.size)) {
            // 코덱이나 화면 크기가 바뀜: 디코더를 새로 만든다 (호스트도 키 프레임부터 다시 보낸다)
            self.shape = Some((p.codec, p.size));
            (self.dec, self.retry, self.wait, self.errors) = (None, None, RETRY_MIN, 0);
            self.seq.reset();
            let mut o = self.out.lock().unwrap();
            if self.turn.load(Ordering::SeqCst) == p.turn {
                (o.dec, o.fail) = (None, None);
            }
        }
        if lost {
            self.seq.reset();
        }
        match self.retry {
            Some(t) if now < t => return,
            Some(_) => self.retry = None,
            None => {}
        }
        match self.seq.on_packet(p.key, p.lo, now) {
            PacketDecision::Decode => {}
            PacketDecision::Drop => {
                self.want = true;
                return;
            }
            PacketDecision::DropAndKf => {
                self.want = false;
                (self.kf)();
                return;
            }
        }
        self.want = false;
        if self.dec.is_none() {
            match (self.open)(p.codec, p.size) {
                Ok(d) => {
                    let mut o = self.out.lock().unwrap();
                    if self.turn.load(Ordering::SeqCst) != p.turn {
                        drop(o);
                        drop(d);
                        return;
                    }
                    o.dec = Some(p.codec);
                    drop(o);
                    self.dec = Some(d);
                    self.ready_at = Some(Instant::now());
                }
                Err(e) => return self.failed(p.codec, p.turn, now, &e),
            }
        }
        let Some(d) = self.dec.as_mut() else { return };
        let t0 = Instant::now();
        match d.decode(&p.data) {
            Ok(pics) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let bt709 = d.bt709();
                let n = pics.len() as u32;
                let mut o = self.out.lock().unwrap();
                if self.turn.load(Ordering::SeqCst) != p.turn {
                    return;
                }
                self.errors = 0;
                o.dec_ms.push(ms);
                if let Some(frame) = pics.into_iter().last() {
                    self.wait = RETRY_MIN;
                    o.fail = None;
                    o.overwritten += n - 1 + u32::from(o.pic.is_some());
                    self.news |= o.pic.is_none();
                    o.pic = Some(Pic { frame, size: p.size, bt709, cap: p.cap, turn: p.turn });
                }
            }
            Err(e) => {
                if self.turn.load(Ordering::SeqCst) != p.turn {
                    return;
                }
                log!("디코딩 오류 (모니터 {}): {e}", self.label);
                self.errors += 1;
                if self.errors >= MAX_ERRORS {
                    self.failed(p.codec, p.turn, now, &e);
                } else {
                    self.ask(now);
                }
            }
        }
    }

    /// 디코더가 안 됨: 놓고, 한참 뒤에 다시 해 본다 (그동안 키 프레임을 조르지 않는다)
    fn failed(&mut self, codec: Codec, turn: u32, now: Instant, why: &str) {
        if self.turn.load(Ordering::SeqCst) != turn {
            return;
        }
        log!("디코더를 쓰지 못함 (모니터 {}, {}): {why} — {}초 뒤에 다시", self.label, codec.name(), self.wait.as_secs());
        (self.dec, self.ready_at, self.errors, self.want) = (None, None, 0, false);
        self.retry = Some(now + self.wait);
        self.wait = (self.wait * 2).min(RETRY_MAX);
        self.seq.reset();
        let mut o = self.out.lock().unwrap();
        if self.turn.load(Ordering::SeqCst) != turn {
            return;
        }
        (o.pic, o.dec) = (None, None);
        o.fail.get_or_insert(Fail { codec, since: now });
        self.news = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 가짜 디코더: 첫 바이트를 그림으로 돌려준다. 0xEE면 오류
    struct Fake {
        slow: Duration,
    }
    impl Dec for Fake {
        type Pic = u8;
        fn decode(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
            std::thread::sleep(self.slow);
            if data[0] == 0xEE { Err("시험".into()) } else { Ok(vec![data[0]]) }
        }
        fn bt709(&self) -> bool {
            false
        }
    }

    fn pkt(key: bool, lo: u8, v: u8, at: Instant) -> Packet {
        Packet { codec: Codec::H264, key, lo: Some(lo), size: (64, 64), data: vec![v], cap: 0.0, at, turn: 0 }
    }

    type Counts = Arc<(AtomicU32, AtomicU32)>;

    /// 스레드 없이 시험하는 알맹이. bad: 디코더를 못 만드는 동안 true. 돌려주는 것: (만든 횟수, 키 프레임 요청 횟수)
    #[allow(clippy::type_complexity)]
    fn core(bad: Arc<AtomicBool>) -> (Core<Fake, impl FnMut(Codec, (u32, u32)) -> Result<Fake, String>, impl FnMut(), impl FnMut()>, Counts) {
        let n: Counts = Arc::default();
        let (a, b) = (n.clone(), n.clone());
        let out = Arc::new(Mutex::new(Out { pic: None, dec_ms: vec![], overwritten: 0, dec: None, fail: None }));
        let open = move |_, _| {
            a.0.fetch_add(1, Ordering::SeqCst);
            if bad.load(Ordering::SeqCst) { Err("시험".to_string()) } else { Ok(Fake { slow: Duration::ZERO }) }
        };
        let kf = move || {
            b.1.fetch_add(1, Ordering::SeqCst);
        };
        (Core::new(1, open, kf, || {}, out, Arc::new(AtomicU32::new(0))), n)
    }

    fn opened(n: &Counts) -> u32 {
        n.0.load(Ordering::SeqCst)
    }
    fn asked(n: &Counts) -> u32 {
        n.1.load(Ordering::SeqCst)
    }

    #[test]
    fn failed_decoder_waits_quietly_and_comes_back() {
        let bad = Arc::new(AtomicBool::new(true));
        let (mut c, n) = core(bad.clone());
        let t = Instant::now();
        let ms = Duration::from_millis;
        c.packet(pkt(true, 1, 1, t), false, t);
        assert_eq!(opened(&n), 1);
        assert!(c.out.lock().unwrap().fail.is_some());
        // 다시 해 볼 때까지는 60fps로 와도 디코더를 만들지도, 키 프레임을 조르지도 않는다
        for i in 0..290u64 {
            let now = t + ms(i * 17);
            c.packet(pkt(i % 60 == 0, i as u8, 2, now), false, now);
            c.tick(now);
        }
        assert_eq!((opened(&n), asked(&n)), (1, 0));
        // 5초 뒤 한 번 달라고 하고, 온 키 프레임으로 한 번 만들어 본다. 또 안 되면 10초
        let now = t + ms(5000);
        c.tick(now);
        assert_eq!(asked(&n), 1);
        c.packet(pkt(true, 9, 3, now), false, now);
        assert_eq!(opened(&n), 2);
        c.tick(now + ms(9000));
        assert_eq!((opened(&n), asked(&n)), (2, 1));
        // 되기 시작하면 그림이 나오고 실패 표시가 사라진다
        bad.store(false, Ordering::SeqCst);
        let now = now + ms(10_000);
        c.tick(now);
        c.packet(pkt(true, 20, 7, now), false, now);
        let o = c.out.lock().unwrap();
        assert_eq!((o.pic.as_ref().map(|p| p.frame), o.fail, o.dec), (Some(7), None, Some(Codec::H264)));
        assert_eq!((opened(&n), asked(&n)), (3, 2));
    }

    #[test]
    fn repeated_decode_errors_count_as_a_failed_decoder() {
        let (mut c, n) = core(Arc::default());
        let mut now = Instant::now();
        for i in 0..MAX_ERRORS {
            assert!(c.out.lock().unwrap().fail.is_none());
            c.packet(pkt(true, i as u8, 0xEE, now), false, now);
            now += Duration::from_millis(600);
        }
        assert_eq!((opened(&n), asked(&n)), (1, MAX_ERRORS - 1));
        assert!(c.dec.is_none() && c.out.lock().unwrap().fail.is_some());
    }

    #[test]
    fn late_backlog_skips_to_the_newest_key_frame() {
        let (mut c, n) = core(Arc::default());
        let t = Instant::now();
        c.packet(pkt(true, 0, 1, t), false, t);
        c.ready_at = Some(t);
        let q = |keys: &[u8]| -> VecDeque<Job> {
            (1..=40u8).map(|i| Job::Packet(pkt(keys.contains(&i), i, i, t + Duration::from_millis(i as u64 * 16)), false)).collect()
        };
        let head = |q: &VecDeque<Job>| match q.front() {
            Some(Job::Packet(p, _)) => p.lo,
            _ => None,
        };
        // 조금 밀린 것은 그대로 따라잡는다
        let mut a = q(&[]);
        c.trim(&mut a, t + Duration::from_millis(400));
        assert_eq!((a.len(), asked(&n)), (40, 0));
        // 많이 밀리면 가장 새 키 프레임부터
        let mut a = q(&[10, 30]);
        c.trim(&mut a, t + Duration::from_millis(700));
        assert_eq!((head(&a), asked(&n)), (Some(30), 0));
        // 키 프레임이 없으면 비우고 달라고 한다. 그 뒤 키 프레임이 아닌 것은 디코딩하지 않는다
        let mut a = q(&[]);
        let now = t + Duration::from_millis(700);
        c.trim(&mut a, now);
        assert_eq!((a.len(), asked(&n)), (0, 1));
        c.out.lock().unwrap().pic = None;
        c.packet(pkt(false, 41, 41, now), false, now);
        assert!(c.out.lock().unwrap().pic.is_none());
        c.packet(pkt(true, 42, 42, now), false, now);
        assert_eq!(c.out.lock().unwrap().pic.as_ref().map(|p| p.frame), Some(42));
        // 디코더를 만드느라 걸린 시간은 밀린 것으로 치지 않는다
        c.ready_at = Some(t + Duration::from_millis(600));
        let mut a = q(&[]);
        c.trim(&mut a, t + Duration::from_millis(900));
        assert_eq!(a.len(), 40);
        // 멈췄다는 알림 앞의 것은 디코딩하지 않는다
        a.insert(35, Job::Off);
        c.trim(&mut a, t + Duration::from_millis(900));
        assert!(matches!(a.front(), Some(Job::Off)) && a.len() == 6);
    }

    #[test]
    fn owed_key_request_is_not_forgotten_on_a_still_screen() {
        let (mut c, n) = core(Arc::default());
        let t = Instant::now();
        let ms = Duration::from_millis;
        c.packet(pkt(true, 1, 1, t), false, t);
        c.packet(pkt(false, 3, 3, t), false, t); // 2번이 빠짐 → 요청
        c.packet(pkt(true, 4, 4, t + ms(50)), false, t + ms(50));
        c.packet(pkt(false, 6, 6, t + ms(60)), false, t + ms(60)); // 또 빠졌는데 방금 요청해서 미룸
        assert_eq!(asked(&n), 1);
        assert!(c.waiting());
        c.tick(t + ms(300));
        assert_eq!(asked(&n), 1);
        c.tick(t + ms(600)); // 뒤따르는 패킷이 없어도 요청한다
        assert_eq!(asked(&n), 2);
        assert!(!c.waiting());
    }

    #[test]
    fn slow_worker_never_blocks_the_sender_or_other_workers() {
        let start = |slow: u64| {
            Worker::start(1, move |_, _| Ok(Fake { slow: Duration::from_millis(slow) }), || {}, || {})
        };
        let (mut slow, mut fast) = (start(300), start(0));
        let t = Instant::now();
        for i in 0..100u8 {
            slow.send(pkt(i == 0, i, i, t));
            fast.send(pkt(i == 0, i, i, t));
        }
        assert!(t.elapsed() < Duration::from_millis(250), "{:?}", t.elapsed());
        while fast.busy() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fast.out().pic.as_ref().map(|p| p.frame), Some(99));
        assert!(slow.busy());
        // 버리면 남은 99장을 다 하지 않고 하던 한 장만 마친다
        let h = slow.close().unwrap();
        let t = Instant::now();
        h.join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn full_queue_drops_and_restarts_from_a_key_frame() {
        let gate = Arc::new(AtomicBool::new(false));
        let g = gate.clone();
        struct Stuck(Arc<AtomicBool>);
        impl Dec for Stuck {
            type Pic = u8;
            fn decode(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
                while !self.0.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(vec![data[0]])
            }
            fn bt709(&self) -> bool {
                false
            }
        }
        let mut w = Worker::start(1, move |_, _| Ok(Stuck(g.clone())), || {}, || {});
        let far = Instant::now() + Duration::from_secs(60); // 밀린 것으로 치지 않게
        for i in 0..(QUEUE as u32 * 3) {
            w.send(pkt(i == 0, i as u8, 1, far));
        }
        assert!(w.lost);
        gate.store(true, Ordering::SeqCst);
        while w.busy() {
            std::thread::sleep(Duration::from_millis(1));
        }
        w.out().pic = None;
        // 순번이 우연히 이어져도 버린 뒤의 첫 패킷은 디코딩하지 않는다
        w.send(pkt(false, 0, 2, far));
        w.send(pkt(true, 1, 3, far));
        while w.busy() {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(w.out().pic.as_ref().map(|p| p.frame), Some(3));
    }

    #[test]
    fn full_queue_off_and_resume_drops_old_decoder_and_stale_state() {
        let gate = Arc::new(AtomicBool::new(false));
        let opens = Arc::new(AtomicU32::new(0));
        let drops = Arc::new(AtomicU32::new(0));
        let decodes = Arc::new(AtomicU32::new(0));
        struct Tracked {
            gate: Arc<AtomicBool>,
            drops: Arc<AtomicU32>,
            decodes: Arc<AtomicU32>,
        }
        impl Dec for Tracked {
            type Pic = u8;
            fn decode(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
                self.decodes.fetch_add(1, Ordering::SeqCst);
                while !self.gate.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if data[0] == 0xEE { Err("옛 오류".into()) } else { Ok(vec![data[0]]) }
            }
            fn bt709(&self) -> bool {
                false
            }
        }
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        let (g, op, dr, dc) = (gate.clone(), opens.clone(), drops.clone(), decodes.clone());
        let mut w = Worker::start(
            1,
            move |_, _| {
                op.fetch_add(1, Ordering::SeqCst);
                Ok(Tracked { gate: g.clone(), drops: dr.clone(), decodes: dc.clone() })
            },
            || {},
            || {},
        );
        let far = Instant::now() + Duration::from_secs(60);
        // 첫 장(0xEE)에서 멈춰 둔 채 큐를 가득 채운다
        for i in 0..(QUEUE as u32 * 2) {
            w.send(Packet { codec: Codec::H264, key: i == 0, lo: Some(i as u8), size: (64, 64), data: vec![0xEE], cap: 0.0, at: far, turn: 0 });
        }
        while decodes.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }

        // 큐가 가득 차도 off()는 기다리지 않고 바로 돌아오며 그림·디코더·실패 상태를 비운다
        let t0 = Instant::now();
        let next_turn = w.off();
        assert!(t0.elapsed() < Duration::from_millis(100), "{:?}", t0.elapsed());
        {
            let o = w.out();
            assert!(o.pic.is_none() && o.dec.is_none() && o.fail.is_none());
        }

        // 멈춰 있던 옛 패킷이 오류로 끝나도 버려진 디코더가 놓이고, 쌓인 패킷과 옛 상태가 섞이지 않는다
        gate.store(true, Ordering::SeqCst);
        while w.busy() {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!((opens.load(Ordering::SeqCst), drops.load(Ordering::SeqCst), decodes.load(Ordering::SeqCst)), (1, 1, 1));
        {
            let o = w.out();
            assert!(o.pic.is_none() && o.dec.is_none() && o.fail.is_none());
        }

        // 새 세대 키 프레임으로 다시 시작하면 디코더가 새로 열리고 그림이 나온다
        w.send(Packet { codec: Codec::H264, key: true, lo: Some(0), size: (64, 64), data: vec![7], cap: 0.0, at: far, turn: next_turn });
        while w.busy() {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        let o = w.out();
        assert_eq!((o.pic.as_ref().map(|p| p.frame), o.dec, o.fail), (Some(7), Some(Codec::H264), None));
    }
}
