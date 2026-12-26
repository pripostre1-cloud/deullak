//! 보기가 화면을 보는 동안 이 PC의 화면을 켜 둔다.
//!
//! - 로그인한 보기가 화면을 부탁하면(start) Windows에 전원 요청을 건다: 화면이 꺼지지 않고 PC가 저절로 잠들지 않는다.
//!   사람이 직접 절전을 누르는 것은 이 요청으로 막히지 않는다 (PowerSetRequest 문서).
//! - 화면이 이미 꺼져 있으면 켠다. 요청만으로 켜지는지는 문서마다 말이 달라서, 그래도 꺼져 있을 때만 아무 일도 안 하는
//!   입력을 넣는다. 네트워크로 깨어난 PC는 사람의 입력이 있을 때까지 화면을 켜지 않는다 (System Wake-up Events 문서).
//! - 접속이 끝나면 바로 놓는다. 요청은 프로세스의 핸들이라 호스트가 갑자기 죽어도 Windows가 거둔다.
//! - 잠들면 Windows가 요청을 끝내므로, 깨어난 뒤에도 보기가 살아 있으면 다시 건다.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// 상태를 다시 보는 간격
const TICK: Duration = Duration::from_millis(250);
/// 요청을 걸고 이만큼 기다려도 화면이 꺼져 있으면 입력을 넣는다
const FIRST_POKE: Duration = Duration::from_millis(500);
/// 입력을 다시 넣는 간격과 횟수 (모니터가 켜지는 데 몇 초 걸리기도 한다)
const POKE_EVERY: Duration = Duration::from_secs(1);
const POKES: u32 = 8;
/// 보기에서 이만큼 말이 없으면 없어진 것으로 보고 놓는다. 보기는 1초마다 말을 걸지만, 가려진 브라우저 탭은 1분에 한 번까지 뜸해진다
const QUIET: Duration = Duration::from_secs(90);
/// 깨어난 뒤 이만큼 지나 온 말이라야 보기가 살아 있는 것으로 본다 (잠들기 전에 보낸 말이 깨어난 뒤에 읽히기도 한다)
const FRESH: Duration = Duration::from_secs(2);

/// 화면을 켜려고 넣는 입력. 글자가 눌리지 않고 마우스가 움직이지 않는다
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Poke {
    /// 0칸 움직인 마우스
    Mouse,
    /// 아무 일도 안 하는 키
    Key,
}

/// 걸어 둔 전원 요청. 버리면 풀린다
pub type Hold = Box<dyn Send>;

/// 이 PC의 전원 (시험에서는 fake::Fake)
pub trait Power: Send + Sync {
    /// 화면을 켜 두고 저절로 잠들지 않게 하는 요청을 건다
    fn hold(&self) -> Result<Hold, String>;
    /// 화면이 꺼져 있는지 (모르면 None)
    fn off(&self) -> Option<bool>;
    /// 지금까지 깨어난 횟수, 지금 잠드는 중인지
    fn slept(&self) -> (u32, bool);
    /// 입력을 넣는다 (입력 스레드에서 부른다)
    fn poke(&self, how: Poke);
}

/// 이 PC의 전원. 시험 빌드에서는 언제나 가짜를 써서 진짜 요청이 걸리지 않는다
#[cfg(not(any(test, feature = "test-gpu")))]
pub fn power(_port: u16) -> Arc<dyn Power> {
    win::watch();
    Arc::new(win::Windows)
}

#[cfg(any(test, feature = "test-gpu"))]
pub fn power(port: u16) -> Arc<dyn Power> {
    fake::of(port)
}

type Job = Box<dyn FnOnce() + Send>;
/// 입력 스레드에서 실행하게 넘기는 길
type OnInput = Box<dyn Fn(Job) + Send + Sync>;

#[derive(Default)]
struct State {
    /// 접속이 끝남: 다시 걸지 않는다
    done: bool,
    /// 걸어 둠 (요청을 받아 주지 않는 PC면 hold는 None)
    on: bool,
    hold: Option<Hold>,
    /// 마지막으로 본 깨어난 횟수
    woke: Option<u32>,
    /// 깨어난 것을 본 때 (보기가 살아 있는 것을 확인할 때까지)
    saw: Option<Instant>,
    /// 화면이 켜졌는지 보기 시작한 때 (다 봤으면 None)
    light: Option<Instant>,
    pokes: u32,
}

/// 접속 하나가 화면을 켜 두는 일. 화면을 부탁하기 전에는 아무것도 하지 않는다
pub struct Awake {
    power: Arc<dyn Power>,
    state: Mutex<State>,
    wake: Condvar,
    born: Instant,
    /// 보기에서 마지막으로 말이 온 때 (born부터 ms)
    heard: AtomicU64,
}

impl Awake {
    pub fn new(power: Arc<dyn Power>) -> Arc<Awake> {
        Arc::new(Awake { power, state: Default::default(), wake: Condvar::new(), born: Instant::now(), heard: AtomicU64::new(0) })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 보기에서 말이 옴
    pub fn heard(&self) {
        self.heard.store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// 보기가 화면을 보기 시작함: 바로 걸고, 끝날 때까지 지켜본다. 한 접속에서 한 번만 부른다
    pub fn start(self: &Arc<Self>, on_input: OnInput) {
        self.heard();
        self.turn(&on_input);
        let me = self.clone();
        let r = std::thread::Builder::new().name("awake".into()).spawn(move || {
            while !me.wait() {
                me.turn(&on_input);
            }
        });
        if let Err(e) = r {
            warn!("화면을 켜 두는 스레드를 시작하지 못함: {e}");
        }
    }

    /// 놓는다. 돌아오면 이미 풀려 있고, 그 뒤로는 다시 걸거나 입력을 넣지 않는다
    pub fn release(&self) {
        let mut s = self.lock();
        s.done = true;
        s.drop_hold("접속이 끝남");
        self.wake.notify_all();
    }

    /// 다음 차례까지 기다린다 → 끝났는지
    fn wait(&self) -> bool {
        self.wake.wait_timeout_while(self.lock(), TICK, |s| !s.done).unwrap_or_else(|e| e.into_inner()).0.done
    }

    fn turn(self: &Arc<Self>, on_input: &OnInput) {
        let heard = self.born + Duration::from_millis(self.heard.load(Ordering::Relaxed));
        let Some(how) = self.lock().turn(&*self.power, Instant::now(), heard) else { return };
        let me = self.clone();
        on_input(Box::new(move || {
            // 입력 스레드가 바빠 늦어졌을 수 있다: 그사이 켜졌거나, 끝났거나, 잠드는 중이면 넣지 않는다
            let s = me.lock();
            if !s.done && !me.power.slept().1 && me.power.off() == Some(true) {
                me.power.poke(how);
            }
        }));
    }
}

/// 접속이 어떻게 끝나도 놓이게 한다
pub struct Guard(pub Arc<Awake>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl State {
    fn drop_hold(&mut self, why: &str) {
        self.hold = None;
        self.light = None;
        if std::mem::take(&mut self.on) {
            info!("화면을 켜 두던 것을 놓음 ({why})");
        }
    }

    /// 지금 할 일을 하고, 넣어야 할 입력이 있으면 돌려준다 (heard: 보기에서 마지막으로 말이 온 때)
    fn turn(&mut self, power: &dyn Power, now: Instant, heard: Instant) -> Option<Poke> {
        let (woke, going) = power.slept();
        // 잠드는 중에는 아무것도 하지 않는다 (사람이 누른 절전을 방해하지 않게)
        if self.done || going {
            return None;
        }
        if *self.woke.get_or_insert(woke) != woke {
            // 잠들 때 Windows가 요청을 끝냈다. 놓고, 보기가 살아 있는 것을 본 다음에 새로 건다
            (self.woke, self.saw) = (Some(woke), Some(now));
            self.drop_hold("PC가 잠들었다 깨어남");
        }
        if self.saw.is_some_and(|at| heard < at + FRESH) {
            return None;
        }
        self.saw = None;
        if now.saturating_duration_since(heard) >= QUIET {
            self.drop_hold("보기에서 말이 없음");
            return None;
        }
        if !self.on {
            (self.on, self.light, self.pokes) = (true, Some(now), 0);
            match power.hold() {
                Ok(h) => {
                    self.hold = Some(h);
                    info!("보기가 화면을 봄: 화면을 켜 두고 저절로 잠들지 않게 함");
                }
                Err(e) => warn!("화면을 켜 두지 못함: {e}"),
            }
        }
        if now < self.light? + FIRST_POKE + POKE_EVERY * self.pokes {
            return None;
        }
        if power.off() != Some(true) {
            if self.pokes > 0 {
                info!("꺼져 있던 화면이 켜짐 (입력 {}번)", self.pokes);
            }
            self.light = None;
            return None;
        }
        if self.pokes == POKES {
            warn!("화면이 켜지지 않음 (입력 {POKES}번)");
            self.light = None;
            return None;
        }
        let how = if self.pokes.is_multiple_of(2) { Poke::Mouse } else { Poke::Key };
        self.pokes += 1;
        info!("화면이 꺼져 있음 → 켜려고 빈 입력을 넣음 ({how:?})");
        Some(how)
    }
}

/// 진짜 Windows
pub mod win {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use windows::Win32::Foundation::{HANDLE, WIN32_ERROR};
    use windows::Win32::System::Power::*;
    use windows::Win32::System::SystemServices::{GUID_CONSOLE_DISPLAY_STATE, POWER_REQUEST_CONTEXT_VERSION};
    use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
    use windows::Win32::UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE,
    };
    use windows::core::PWSTR;

    use super::{Hold, Poke, Power};

    const UNKNOWN: u32 = u32::MAX;
    /// 콘솔 화면의 상태 (GUID_CONSOLE_DISPLAY_STATE): 0 꺼짐, 1 켜짐, 2 어두워짐
    static DISPLAY: AtomicU32 = AtomicU32::new(UNKNOWN);
    static WOKE: AtomicU32 = AtomicU32::new(0);
    static GOING: AtomicBool = AtomicBool::new(false);

    pub struct Windows;

    /// 건 요청. 닫으면 풀린다 (프로세스가 죽으면 Windows가 닫는다)
    struct Request(OwnedHandle);

    impl Request {
        /// 아직 걸지 않은 요청
        fn new() -> windows::core::Result<Request> {
            // powercfg /requests에 보이는 까닭
            let mut why: Vec<u16> = "들락: 다른 기기가 이 PC의 화면을 보고 있음 (Deullak remote session)\0".encode_utf16().collect();
            let ctx = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(why.as_mut_ptr()) },
            };
            Ok(Request(unsafe { OwnedHandle::from_raw_handle(PowerCreateRequest(&ctx)?.0) }))
        }

        fn set(&self) -> windows::core::Result<()> {
            let h = HANDLE(self.0.as_raw_handle());
            // 화면 요청은 시스템 요청과 같이 걸어야 한다 (PowerSetRequest 문서)
            unsafe {
                PowerSetRequest(h, PowerRequestSystemRequired)?;
                PowerSetRequest(h, PowerRequestDisplayRequired)
            }
        }
    }

    impl Power for Windows {
        fn hold(&self) -> Result<Hold, String> {
            let r = Request::new().map_err(|e| e.to_string())?;
            r.set().map_err(|e| e.to_string())?;
            Ok(Box::new(r))
        }

        fn off(&self) -> Option<bool> {
            Some(DISPLAY.load(Ordering::Relaxed)).filter(|s| *s != UNKNOWN).map(|s| s == 0)
        }

        fn slept(&self) -> (u32, bool) {
            (WOKE.load(Ordering::Relaxed), GOING.load(Ordering::Relaxed))
        }

        fn poke(&self, how: Poke) {
            crate::input::nudge(how);
        }
    }

    unsafe extern "system" fn on_power(_: *const c_void, kind: u32, data: *const c_void) -> u32 {
        match kind {
            PBT_POWERSETTINGCHANGE if !data.is_null() => {
                let s = unsafe { &*(data as *const POWERBROADCAST_SETTING) };
                if s.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && s.DataLength >= 4 {
                    let now = unsafe { (s.Data.as_ptr() as *const u32).read_unaligned() };
                    if DISPLAY.swap(now, Ordering::Relaxed) != now {
                        info!("화면 상태: {}", ["꺼짐", "켜짐", "어두워짐"].get(now as usize).unwrap_or(&"모름"));
                    }
                }
            }
            PBT_APMSUSPEND => {
                GOING.store(true, Ordering::Relaxed);
                info!("PC가 잠든다는 알림");
            }
            // 깨어나면 AUTOMATIC이 오고, 사람이 깨웠으면 SUSPEND도 온다. 어느 것만 와도 깨어난 것으로 보고 한 번만 센다
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                let slept = GOING.swap(false, Ordering::Relaxed);
                if slept || kind == PBT_APMRESUMEAUTOMATIC {
                    WOKE.fetch_add(1, Ordering::Relaxed);
                    info!("PC가 깨어났다는 알림 ({kind})");
                }
            }
            _ => {}
        }
        0
    }

    /// 최신 대기 모드(S0 저전원 유휴)를 쓰는 PC인지. 알 수 없으면 아니라고 본다
    pub fn modern_standby() -> bool {
        let mut c = SYSTEM_POWER_CAPABILITIES::default();
        unsafe { GetPwrCapabilities(&mut c) && c.AoAc }
    }

    /// 화면이 켜지고 꺼지는 것과, PC가 잠들고 깨는 것을 알려 달라고 한다 (읽기만 한다. 프로세스가 끝날 때까지)
    pub fn watch() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // Windows가 이 주소를 계속 쓰므로 놓지 않는다
            let to = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS { Callback: Some(on_power), Context: std::ptr::null_mut() }));
            let to = HANDLE(to as *mut _ as *mut c_void);
            let (mut a, mut b) = (std::ptr::null_mut(), std::ptr::null_mut());
            let said = |what: &str, r: WIN32_ERROR| {
                if let Err(e) = r.ok() {
                    warn!("{what} 알림을 받을 수 없음: {e}");
                }
            };
            unsafe {
                said("화면 상태", PowerSettingRegisterNotification(&GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_CALLBACK, to, &mut a));
                said("절전", PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK, to, &mut b));
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// 요청을 만들어 보기만 한다 (걸지는 않는다)
        #[test]
        fn windows_accepts_our_request() {
            Request::new().unwrap();
        }

        #[test]
        fn display_and_sleep_notices_are_understood() {
            let tell = |kind, data: *const c_void| unsafe { on_power(std::ptr::null(), kind, data) };
            // 문서의 모양 그대로: GUID, 길이 4, 값
            #[repr(C)]
            struct Setting(windows::core::GUID, u32, u32);
            let show = |guid, v| {
                let s = Setting(guid, 4, v);
                tell(PBT_POWERSETTINGCHANGE, &s as *const _ as *const c_void);
                Windows.off()
            };
            assert_eq!(Windows.off(), None);
            assert_eq!(show(GUID_CONSOLE_DISPLAY_STATE, 0), Some(true));
            assert_eq!(show(windows::core::GUID::from_u128(1), 1), Some(true), "다른 알림");
            assert_eq!(show(GUID_CONSOLE_DISPLAY_STATE, 1), Some(false));
            assert_eq!(show(GUID_CONSOLE_DISPLAY_STATE, 2), Some(false), "어두워진 화면은 켜져 있는 것");
            tell(PBT_POWERSETTINGCHANGE, std::ptr::null());
            assert_eq!(Windows.slept(), (0, false));
            tell(PBT_APMSUSPEND, std::ptr::null());
            assert_eq!(Windows.slept(), (0, true));
            tell(PBT_APMRESUMEAUTOMATIC, std::ptr::null());
            assert_eq!(Windows.slept(), (1, false));
            tell(PBT_APMRESUMESUSPEND, std::ptr::null());
            assert_eq!(Windows.slept(), (1, false), "한 번 깨어난 것을 두 번 셈");
            tell(PBT_APMSUSPEND, std::ptr::null());
            tell(PBT_APMRESUMESUSPEND, std::ptr::null());
            assert_eq!(Windows.slept(), (2, false));
        }
    }
}

/// 걸고 푸는 것을 세기만 하는 전원 (시험 전용)
#[cfg(any(test, feature = "test-gpu"))]
pub mod fake {
    use super::*;

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Seen {
        /// 요청을 건 횟수와 푼 횟수
        pub held: u32,
        pub freed: u32,
        pub pokes: Vec<Poke>,
        pub off: Option<bool>,
        /// 입력을 이만큼 더 넣으면 화면이 켜진다 (0이면 켜지지 않음)
        pub lights_after: u32,
        pub woke: u32,
        pub going: bool,
        /// 요청을 받아 주지 않는 PC
        pub refuses: bool,
    }

    #[derive(Default)]
    pub struct Fake(Arc<Mutex<Seen>>);

    struct Held(Arc<Mutex<Seen>>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.lock().unwrap().freed += 1;
        }
    }

    impl Fake {
        pub fn seen(&self) -> Seen {
            self.0.lock().unwrap().clone()
        }

        pub fn change(&self, f: impl FnOnce(&mut Seen)) {
            f(&mut self.0.lock().unwrap());
        }
    }

    impl Power for Fake {
        fn hold(&self) -> Result<Hold, String> {
            let mut s = self.0.lock().unwrap();
            if s.refuses {
                return Err("시험".into());
            }
            s.held += 1;
            Ok(Box::new(Held(self.0.clone())))
        }

        fn off(&self) -> Option<bool> {
            self.0.lock().unwrap().off
        }

        fn slept(&self) -> (u32, bool) {
            let s = self.0.lock().unwrap();
            (s.woke, s.going)
        }

        fn poke(&self, how: Poke) {
            let mut s = self.0.lock().unwrap();
            s.pokes.push(how);
            if s.lights_after > 0 {
                s.lights_after -= 1;
                s.off = Some(s.lights_after > 0);
            }
        }
    }

    /// 이 포트로 연 호스트의 전원
    pub fn of(port: u16) -> Arc<Fake> {
        static ALL: Mutex<Vec<(u16, Arc<Fake>)>> = Mutex::new(Vec::new());
        let mut all = ALL.lock().unwrap();
        if let Some(f) = all.iter().find(|f| f.0 == port) {
            return f.1.clone();
        }
        all.push((port, Default::default()));
        all.last().unwrap().1.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Fake;
    use super::*;

    /// 바쁜 PC에서도 이 안에는 되어야 한다
    const SOON: Duration = Duration::from_secs(40);

    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + SOON;
        while !ok() {
            assert!(Instant::now() < end, "{what}: {SOON:?} 안에 안 됨");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 시계를 손으로 돌리는 접속: 보기는 now까지 계속 말을 건다
    struct Hand {
        f: Fake,
        s: State,
        now: Instant,
        heard: Instant,
    }

    impl Hand {
        fn new(set: impl FnOnce(&mut fake::Seen)) -> Hand {
            let f = Fake::default();
            f.change(set);
            let now = Instant::now();
            Hand { f, s: State::default(), now, heard: now }
        }

        /// 이만큼 지나는 동안 (talk: 보기가 말을 거는지). 부탁받은 입력은 바로 넣는다
        fn run(&mut self, d: Duration, talk: bool) -> &mut Hand {
            let end = self.now + d;
            loop {
                if talk {
                    self.heard = self.now;
                }
                if let Some(how) = self.s.turn(&self.f, self.now, self.heard) {
                    self.f.poke(how);
                }
                if self.now >= end {
                    return self;
                }
                self.now += TICK;
            }
        }

        /// (건 횟수, 푼 횟수, 넣은 입력 수)
        fn counts(&self) -> (u32, u32, usize) {
            let s = self.f.seen();
            (s.held, s.freed, s.pokes.len())
        }
    }

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn a_lit_screen_gets_no_input() {
        for off in [Some(false), None] {
            let mut h = Hand::new(|s| s.off = off);
            h.run(HOUR, true);
            assert_eq!(h.counts(), (1, 0, 0), "{off:?}");
        }
    }

    #[test]
    fn a_dark_screen_is_lit_and_then_left_alone() {
        let mut h = Hand::new(|s| (s.off, s.lights_after) = (Some(true), 2));
        // 요청만으로 켜질 틈을 먼저 준다
        h.run(FIRST_POKE - TICK, true);
        assert_eq!(h.counts(), (1, 0, 0));
        h.run(HOUR, true);
        assert_eq!(h.f.seen().pokes, [Poke::Mouse, Poke::Key]);
        assert_eq!(h.counts(), (1, 0, 2));
        // 보는 동안 꺼지는 것은 사람이 절전을 눌렀을 때이기도 해서, 다시 켜려 들지 않는다
        h.f.change(|s| s.off = Some(true));
        h.run(HOUR, true);
        assert_eq!(h.counts(), (1, 0, 2));
    }

    #[test]
    fn a_request_that_lights_the_screen_needs_no_input() {
        let mut h = Hand::new(|s| s.off = Some(true));
        h.run(TICK, true);
        h.f.change(|s| s.off = Some(false));
        h.run(HOUR, true);
        assert_eq!(h.counts(), (1, 0, 0));
    }

    #[test]
    fn a_screen_that_stays_dark_is_not_poked_forever() {
        let mut h = Hand::new(|s| (s.off, s.refuses) = (Some(true), true));
        h.run(HOUR, true);
        assert_eq!(h.counts(), (0, 0, POKES as usize));
    }

    #[test]
    fn sleep_is_not_fought_and_ends_the_request() {
        let mut h = Hand::new(|s| s.off = Some(false));
        h.run(HOUR, true);
        // 사람이 절전을 누름: 화면이 꺼지고 잠든다
        h.f.change(|s| (s.going, s.off) = (true, Some(true)));
        h.run(HOUR, true);
        assert_eq!(h.counts(), (1, 0, 0));
        // 깨어났지만 잠들기 전에 보낸 말만 읽힌다
        h.f.change(|s| (s.going, s.woke, s.lights_after) = (false, 1, 1));
        h.run(TICK, true);
        h.run(HOUR, false);
        assert_eq!(h.counts(), (1, 1, 0));
        // 보기가 살아 있다: 새로 걸고 켠다
        h.run(HOUR, true);
        assert_eq!(h.counts(), (2, 1, 1));
        // 또 잠들었다 깨어남
        h.f.change(|s| s.woke = 2);
        h.run(HOUR, true);
        assert_eq!(h.counts(), (3, 2, 1));
    }

    #[test]
    fn going_to_sleep_while_lighting_the_screen_stops_the_input() {
        let mut h = Hand::new(|s| s.off = Some(true));
        h.run(FIRST_POKE + POKE_EVERY, true);
        let before = h.counts();
        assert_eq!(before, (1, 0, 2));
        h.f.change(|s| s.going = true);
        h.run(HOUR, true);
        assert_eq!(h.counts(), before);
    }

    #[test]
    fn a_viewer_that_vanished_does_not_keep_the_screen_on() {
        let mut h = Hand::new(|s| s.off = Some(false));
        // 가려진 브라우저 탭은 1분에 한 번 말을 건다
        for _ in 0..10 {
            h.run(Duration::from_secs(60), false).run(TICK, true);
        }
        assert_eq!(h.counts(), (1, 0, 0));
        h.run(QUIET, false);
        assert_eq!(h.counts(), (1, 1, 0));
        h.f.change(|s| (s.off, s.lights_after) = (Some(true), 1));
        h.run(HOUR, false);
        assert_eq!(h.counts(), (1, 1, 0));
        // 다시 말을 걸면 처음처럼
        h.run(HOUR, true);
        assert_eq!(h.counts(), (2, 1, 1));
    }

    /// 진짜 스레드로: 부탁하자마자 걸리고, 놓으면 바로 풀리고, 그 뒤로는 늦게 도착한 입력도 넣지 않는다
    #[test]
    fn starts_at_once_and_ends_at_once() {
        let f = Arc::new(Fake::default());
        f.change(|s| (s.off, s.lights_after) = (Some(true), 0));
        let a = Awake::new(f.clone());
        assert_eq!(f.seen().held, 0, "부탁하기 전");
        let jobs: Arc<Mutex<Vec<Job>>> = Default::default();
        let to = jobs.clone();
        a.start(Box::new(move |j| to.lock().unwrap().push(j)));
        assert_eq!((f.seen().held, f.seen().freed), (1, 0));
        until("입력 부탁 둘", || jobs.lock().unwrap().len() >= 2);
        let take = || jobs.lock().unwrap().remove(0);
        take()();
        assert_eq!(f.seen().pokes, [Poke::Mouse]);
        drop(Guard(a.clone()));
        assert_eq!((f.seen().held, f.seen().freed), (1, 1));
        take()();
        assert_eq!(f.seen().pokes, [Poke::Mouse], "끝난 뒤에 넣음");
        // 지켜보던 스레드도 끝난다 (Awake와 넘긴 길을 놓는다)
        jobs.lock().unwrap().clear();
        until("스레드가 끝남", || Arc::strong_count(&a) == 1 && Arc::strong_count(&jobs) == 1);
        assert_eq!((f.seen().held, f.seen().freed), (1, 1));
        // 내보내진 접속이 뒤늦게 화면을 부탁해도 걸지 않는다
        a.start(Box::new(|_| panic!("끝난 접속의 입력")));
        assert_eq!(f.seen().held, 1);
    }
}
