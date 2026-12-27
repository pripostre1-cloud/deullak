//! 메인 창 · 연결 탭: 왼쪽은 저장된 컴퓨터 목록(상태 점, 마지막 접속, 찾기), 오른쪽은 고른 컴퓨터의
//! 이름(바로 바꾸기)·연결 방식(라디오 선택, 실제 왕복 지연 측정, 추천, 지난 기록)·큰 연결 단추.
//! 목록에서 두 번 누르거나 Enter로 바로 연결, ↑↓로 고르기, 오른쪽 단추로 메뉴.

use super::*;
use eframe::egui::{Align, Align2, CornerRadius, FontFamily, FontId, Layout, Margin, Sense, Stroke, StrokeKind, pos2, vec2};
use routes::{Avail, Env, Meas, Reach};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use style::{I_ADD, I_CHECK, I_DELETE, I_DOWN, I_EDIT, I_MONITOR, I_REFRESH, I_RIGHT, I_WARN, Pal, icon_button, pal};
use viewer::lang::Lang;
use viewer::store::{Kind, WolEntry};

/// 깨우기 작업의 시간: 모두 합쳐 이만큼까지, 응답 확인 간격, 신호 다시 보내는 간격
#[derive(Clone, Copy)]
struct WakeTimes {
    limit: Duration,
    poll: Duration,
    resend: Duration,
}

const WAKE_TIMES: WakeTimes =
    WakeTimes { limit: Duration::from_secs(60), poll: Duration::from_millis(2500), resend: Duration::from_secs(10) };

/// 컴퓨터 하나의 깨우기 진행 상태
pub(super) enum WakePhase {
    /// via: 다른 PC가 신호를 보내고 있으면 보내는 PC들의 이름 (이 PC뿐이거나 아직 보내기 전이면 빈 글)
    Waking { cancel: Arc<AtomicBool>, via: String },
    /// 깨어난 뒤 새로 확인해 응답하지 않으면 안내를 치운다. 중계로만 응답을 확인했을 때는 직접 주소 NoAnswer만으로 치우지 않는다.
    Woke { via_relay: bool, after_reach_seq: u64 },
    /// 다른 PC에 부탁하지 못했으면 그 까닭 (없으면 빈 글)
    Timeout(String),
    Failed(String),
}

pub(super) struct WakeJob {
    pub seq: u64,
    pub phase: WakePhase,
}

/// 깨우기 작업 스레드가 돌려주는 결과
#[derive(Debug, PartialEq)]
pub(super) enum WakeOutcome {
    Woke { url: String, reach: Option<Reach> },
    Timeout(String),
    Cancelled,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WakeButton {
    Hidden,
    Ready,
    NotSameNetwork,
}

/// 인증서 지문을 아는 컴퓨터면 응답한 지문이 같아야 같은 PC로 본다
fn pin_matches(pin: &str, fp: Option<[u8; 32]>) -> bool {
    if pin.is_empty() {
        return true;
    }
    let Some(fp) = fp else { return true };
    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
    hex == pin.trim().to_ascii_lowercase()
}

/// 이 컴퓨터가 지금 어떤 길로든 응답하는지
fn host_online(h: &HostEntry, meas: Option<&HashMap<Method, Meas>>, reach: &HashMap<String, Reach>) -> bool {
    if h.routes.iter().any(|r| matches!(reach.get(&r.url), Some(Reach::Ok(_, fp)) if pin_matches(&h.pin, *fp))) {
        return true;
    }
    meas.is_some_and(|map| {
        h.methods().iter().any(|m| match map.get(m) {
            Some(Meas::Ok { fp, .. }) => pin_matches(&h.pin, *fp),
            Some(Meas::NoDirect) => true,
            _ => false,
        })
    })
}

/// "PC 깨우기" 단추 표시 조건: 신호로 깨울 수 있는 카드가 저장되어 있고, 확인이 끝났으며 응답이 없을 때만.
/// 같은 네트워크가 아니면(NotSameNetwork) 대신 깨워 줄 PC가 있어야 누를 수 있다 (helper.rs).
fn wake_button_state(
    h: &HostEntry,
    env: &Env,
    checked: bool,
    meas: Option<&HashMap<Method, Meas>>,
    measuring: bool,
    reach: &HashMap<String, Reach>,
) -> WakeButton {
    let cards = h.wakeable();
    if cards.is_empty() {
        return WakeButton::Hidden;
    }
    if host_online(h, meas, reach) {
        return WakeButton::Hidden;
    }
    if !checked || measuring {
        return WakeButton::Hidden;
    }
    let route_offline = h.routes.iter().any(|r| match reach.get(&r.url) {
        Some(Reach::NoAnswer) => true,
        Some(Reach::Ok(_, fp)) => !pin_matches(&h.pin, *fp),
        None => false,
    });
    let meas_offline = meas.is_some_and(|map| h.methods().iter().any(|m| matches!(map.get(m), Some(Meas::NoAnswer))));
    if !route_offline && !meas_offline {
        return WakeButton::Hidden;
    }
    if routes::on_same_wol_subnet(env, &cards) { WakeButton::Ready } else { WakeButton::NotSameNetwork }
}

/// 직접 주소(non-relay)들의 응답 여부: (하나라도 같은 PC로 응답함, 하나라도 응답 없음/다른 PC)
fn direct_reach_state(h: &HostEntry, reach: &HashMap<String, Reach>) -> (bool, bool) {
    let mut online = false;
    let mut offline = false;
    for r in h.routes.iter().filter(|r| !r.url.starts_with("relay://")) {
        match reach.get(&r.url) {
            Some(Reach::Ok(_, fp)) if pin_matches(&h.pin, *fp) => online = true,
            Some(Reach::NoAnswer) | Some(Reach::Ok(_, _)) => offline = true,
            None => {}
        }
    }
    (online, offline)
}

/// 새 주기 확인(`check_routes`) 결과가 도착했을 때 "켜졌습니다" 안내를 치워야 하면 `true`
fn update_woke_on_reach(phase: &mut WakePhase, h: &HostEntry, reach: &HashMap<String, Reach>, reach_seq: u64) -> bool {
    let WakePhase::Woke { via_relay, after_reach_seq } = phase else { return false };
    if reach_seq <= *after_reach_seq {
        return false;
    }
    let (direct_online, direct_offline) = direct_reach_state(h, reach);
    if direct_online {
        *via_relay = false;
        return false;
    }
    !*via_relay && direct_offline
}

/// 지연 측정(`start_measure`)이 모두 끝났을 때 "켜졌습니다" 안내를 치워야 하면 `true`
fn update_woke_on_meas(
    phase: &mut WakePhase,
    h: &HostEntry,
    meas: &HashMap<Method, Meas>,
    reach: &HashMap<String, Reach>,
) -> bool {
    let WakePhase::Woke { via_relay, .. } = phase else { return false };
    if meas.is_empty() {
        return false;
    }
    if host_online(h, Some(meas), reach) {
        if direct_reach_state(h, reach).0 {
            *via_relay = false;
        }
        return false;
    }
    if *via_relay && h.methods().iter().any(|m| m.url.starts_with("relay://")) && !meas.keys().any(|m| m.url.starts_with("relay://")) {
        return false;
    }
    true
}

/// 신호 전송과 주기적 응답 확인 몸통 (시험에서 루프백 송신·가짜 확인 함수 주입용).
/// 첫 전송이 실패하면 바로 알리고, 기다리는 동안 `resend_gap`마다 다시 보내되 나중 실패는 무시한다.
fn run_wake_loop(
    cancel: &AtomicBool,
    timeout: Duration,
    poll_gap: Duration,
    resend_gap: Duration,
    mut send_fn: impl FnMut() -> Result<(), String>,
    mut probe_fn: impl FnMut() -> Option<(String, Option<Reach>)>,
) -> WakeOutcome {
    if cancel.load(Ordering::Relaxed) {
        return WakeOutcome::Cancelled;
    }
    // 다른 PC에 부탁하면 첫 신호에도 시간이 걸린다 → 그 전부터 잰다
    let started = Instant::now();
    if let Err(e) = send_fn() {
        return if cancel.load(Ordering::Relaxed) { WakeOutcome::Cancelled } else { WakeOutcome::Failed(e) };
    }
    let mut last_send = Instant::now();
    loop {
        let remain = timeout.saturating_sub(started.elapsed());
        let mut waited = Duration::ZERO;
        let target = poll_gap.min(remain);
        while waited < target {
            if cancel.load(Ordering::Relaxed) {
                return WakeOutcome::Cancelled;
            }
            let step = (target - waited).min(Duration::from_millis(50));
            std::thread::sleep(step);
            waited += step;
        }
        if cancel.load(Ordering::Relaxed) {
            return WakeOutcome::Cancelled;
        }
        if let Some((url, reach)) = probe_fn() {
            return if cancel.load(Ordering::Relaxed) { WakeOutcome::Cancelled } else { WakeOutcome::Woke { url, reach } };
        }
        if cancel.load(Ordering::Relaxed) {
            return WakeOutcome::Cancelled;
        }
        if started.elapsed() >= timeout {
            return WakeOutcome::Timeout(String::new());
        }
        if !resend_gap.is_zero() && last_send.elapsed() >= resend_gap {
            let _ = send_fn();
            last_send = Instant::now();
        }
    }
}

/// 답을 end까지만 기다린다. 취소하거나 때가 지나면 stop을 켜고 None
fn wait_answer<T>(rx: &Receiver<T>, end: Instant, cancel: &AtomicBool, stop: &AtomicBool) -> Option<T> {
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(v) => return Some(v),
            Err(RecvTimeoutError::Timeout) if !cancel.load(Ordering::Relaxed) && Instant::now() < end => {}
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                return None;
            }
        }
    }
}

/// 깨우기 작업이 하는 일들 (시험에서는 흉내로 바꾼다). 표시를 받는 것은 그 표시가 켜지면 바로 그만둔다
struct WakeSteps<'a> {
    /// 이 PC에서 신호를 보낸다 (같은 네트워크가 아니면 없음)
    lan: Option<&'a dyn Fn() -> Result<(), String>>,
    /// 다른 PC에 신호를 부탁한다
    ask: &'a (dyn Fn(&helper::Cand, &AtomicBool) -> Result<(), viewer::wake::AskError> + Sync),
    /// 중계로 답하는 PC의 인증서 지문
    look: &'a (dyn Fn(&str, &AtomicBool) -> Option<[u8; 32]> + Sync),
    /// 깨어났는지 본다 (늦어도 이때까지)
    probe: &'a dyn Fn(Instant) -> Option<(String, Option<Reach>)>,
}

/// 깨우기 작업 하나 (막히는 함수). 같은 네트워크면 이 PC에서 보내고, 그래도 답이 없으면 다시 보낼 때부터 다른 PC에도 부탁한다
/// (밖의 네트워크가 집과 같은 주소대일 수 있다). 이 PC에서 보낼 수 없으면 처음부터 부탁한다.
/// 부탁은 따로 돌아서, 오래 걸려도 이 PC의 신호와 깨어났는지 보는 것은 늦어지지 않는다.
/// senders: 신호를 보내고 있는 PC들이 바뀔 때마다 그 이름 (WakePhase의 via)
fn wake_job(asker: helper::Asker, steps: &WakeSteps, t: WakeTimes, cancel: &AtomicBool, lang: Lang, senders: impl Fn(String) + Sync) -> WakeOutcome {
    let end = Instant::now() + t.limit;
    let stop = AtomicBool::new(false);
    // 지난번 신호를 보냈는지: 이 PC, 부탁한 PC의 이름
    let sent = Mutex::new((false, String::new()));
    let note = |set: &dyn Fn(&mut (bool, String))| {
        let names = |s: &(bool, String)| match s {
            (true, b) if !b.is_empty() => format!("{}, {b}", lang.pick("이 PC", "this PC")),
            (_, b) => b.clone(),
        };
        let mut s = sent.lock().unwrap();
        let old = names(&s);
        set(&mut s);
        if names(&s) != old {
            senders(names(&s));
        }
    };
    let trouble = Mutex::new(String::new());
    let ask_around = |mut asker: helper::Asker, look: &dyn Fn(String, Sender<helper::Seen>), first: Sender<Result<String, String>>| {
        let ask = |b: &helper::Cand| (steps.ask)(b, &stop);
        let (mut again, mut any) = (false, false);
        // late: 도중에 새로 찾은 PC에 부탁한 결과. 안 되었어도 이번에 앞서 보낸 PC는 그대로다
        let mut tell = |r: &Result<String, String>, late: bool| {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if r.is_ok() || !late {
                note(&|s| s.1 = r.clone().unwrap_or_default());
            }
            any |= r.is_ok();
            match r {
                _ if any => trouble.lock().unwrap().clear(),
                Err(e) if !e.is_empty() => *trouble.lock().unwrap() = e.clone(),
                _ => {}
            }
        };
        while !stop.load(Ordering::Relaxed) {
            let r = asker.round(again, &stop, lang, ask, look);
            tell(&r, false);
            let _ = first.send(r);
            again = true;
            let next = Instant::now() + t.resend;
            while Instant::now() < next && !stop.load(Ordering::Relaxed) {
                if let Some(r) = asker.late(&stop, lang, ask) {
                    tell(&r, true);
                }
            }
        }
    };
    let out = std::thread::scope(|s| {
        let (mut asker, mut first) = (Some(asker), true);
        // 중계로 보는 것은 하나씩 따로 돈다 (오래 걸리는 PC가 있어도 부탁이 늦어지지 않게)
        let (see, quit) = (steps.look, &stop);
        let look = move |url: String, tx: Sender<helper::Seen>| {
            s.spawn(move || {
                let fp = see(&url, quit);
                let _ = tx.send((url, fp));
            });
        };
        let send = || {
            let lan = steps.lan.map_or(Err(String::new()), |send| send());
            note(&|s| s.0 = lan.is_ok());
            let first = std::mem::take(&mut first);
            if first && lan.is_ok() {
                return lan;
            }
            let Some(asker) = asker.take() else { return lan };
            let (tx, rx) = channel();
            let ask_around = &ask_around;
            s.spawn(move || ask_around(asker, &look, tx));
            if !first {
                return lan;
            }
            // 이 PC에서 보내지 못했다 → 부탁이 되는지 기다려 본다. 그만두게 해도 마지막 까닭은 곧 온다
            let r = wait_answer(&rx, end, cancel, &stop).or_else(|| rx.recv().ok()).unwrap_or(Err(String::new()));
            r.map(drop).map_err(|e| [e, lan.unwrap_err()].into_iter().find(|e| !e.is_empty()).unwrap_or_else(|| helper::Why::Nobody.text(lang)))
        };
        let out = run_wake_loop(cancel, t.limit, t.poll, t.resend, send, || (steps.probe)(end));
        stop.store(true, Ordering::Relaxed);
        out
    });
    match out {
        WakeOutcome::Timeout(_) => WakeOutcome::Timeout(trouble.into_inner().unwrap()),
        out => out,
    }
}

/// 깨울 PC
#[derive(Clone)]
struct WakeTarget {
    urls: Vec<String>,
    pin: String,
    relay: String,
}

/// 깨우기 작업이 도중에 알리는 것
enum WakeNote<'a> {
    Senders(String),
    /// 저장된 로그인이 끝났다고 함
    TokenGone(&'a helper::Cand),
}

/// 진짜로 깨운다 (막히는 함수). lan: 이 PC에서 신호 보내기 (같은 네트워크가 아니면 없음)
fn wake(
    a: &WakeTarget,
    lan: Option<&dyn Fn() -> Result<(), String>>,
    asker: helper::Asker,
    t: WakeTimes,
    cancel: &AtomicBool,
    lang: Lang,
    tell: impl Fn(WakeNote) + Sync,
) -> WakeOutcome {
    let steps = WakeSteps {
        lan,
        ask: &|b, stop| {
            let r = viewer::wake::ask(&b.helper, &a.relay, &b.cards, stop);
            if r == Err(viewer::wake::AskError::Login) {
                tell(WakeNote::TokenGone(b));
            }
            r
        },
        look: &|url, stop| viewer::wake::relay_answers(url, &a.relay, stop),
        probe: &|end| {
            // 확인 하나가 길어져도 때가 되면 끝낸다 (하던 확인은 뒤에서 마저 하고 끝난다)
            let (a, stop, (tx, rx)) = (a.clone(), Arc::new(AtomicBool::new(false)), channel());
            let quit = stop.clone();
            std::thread::spawn(move || tx.send(probe_wake_host(&a.urls, &a.pin, &a.relay, &quit)));
            wait_answer(&rx, end, cancel, &stop).flatten()
        },
    };
    wake_job(asker, &steps, t, cancel, lang, |names| tell(WakeNote::Senders(names)))
}

/// 저장된 컴퓨터 h를 깨운다 (막히는 함수). 들락 창과 원격 화면 창이 같이 쓴다. lan: 이 PC에서도 보낸다 (같은 네트워크)
fn wake_host(h: &HostEntry, relay: &str, lan: bool, asker: helper::Asker, t: WakeTimes, cancel: &AtomicBool, lang: Lang, tell: impl Fn(WakeNote) + Sync) -> WakeOutcome {
    let a = WakeTarget { urls: h.routes.iter().map(|r| r.url.clone()).collect(), pin: h.pin.clone(), relay: relay.to_string() };
    let send = || send_wake_lan(&h.wakeable(), lang);
    wake(&a, lan.then_some(&send), asker, t, cancel, lang, tell)
}

/// 원격 화면 창의 ‘PC 깨우기’ (viewer::Waker). 원격 화면 창은 따로 뜬 프로세스라 저장된 목록을 읽어 들락 창과 같은 일을 한다
pub fn wake_for_view(id: &str, cancel: &AtomicBool, senders: &(dyn Fn(String) + Sync)) -> viewer::Woken {
    let forget = |id: &str, token: &str| drop(store::update(|s| helper::forget_token(s, id, token)));
    wake_saved(&store::load(), id, WAKE_TIMES, cancel, viewer::lang::current(), senders, &forget)
}

fn wake_saved(
    s: &store::Store,
    id: &str,
    t: WakeTimes,
    cancel: &AtomicBool,
    lang: Lang,
    senders: &(dyn Fn(String) + Sync),
    forget: &(dyn Fn(&str, &str) + Sync),
) -> viewer::Woken {
    let Some(h) = s.host(id) else { return viewer::Woken::Cancelled };
    let relay = s.viewer.relay.trim();
    // 들락 창은 목록의 PC들이 답하는지 늘 보고 있지만 여기서는 모르므로, 부탁할 수도 있는 PC만 지금 본다
    let (env, reach) = routes::check(helper::direct_urls(&s.hosts, h), !relay.is_empty());
    let mut seen = helper::RelayCheck::default();
    seen.set_relay(relay);
    let asker = helper::Asker::new(&s.hosts, h, &reach.into_iter().collect(), &seen);
    let r = wake_host(h, relay, routes::on_same_wol_subnet(&env, &h.wakeable()), asker, t, cancel, lang, |n| match n {
        WakeNote::Senders(names) => senders(names),
        WakeNote::TokenGone(b) => forget(&b.id, &b.helper.token),
    });
    match r {
        WakeOutcome::Woke { .. } => viewer::Woken::Woke,
        WakeOutcome::Timeout(why) => viewer::Woken::Timeout(why),
        WakeOutcome::Failed(why) => viewer::Woken::Failed(why),
        WakeOutcome::Cancelled => viewer::Woken::Cancelled,
    }
}

/// 같은 집 네트워크의 일치하는 카드들로 매직 패킷을 보낸다 (MAC은 오류·로그에 남기지 않는다)
fn send_wake_lan(entries: &[WolEntry], lang: Lang) -> Result<(), String> {
    let adapters = host::addrs::wol_adapters();
    let mut sent_any = false;
    let mut last_err: Option<String> = None;
    for e in viewer::store::saved_wol::sanitize(entries) {
        let Ok(mac) = host::wol::parse_mac(&e.mac) else { continue };
        let Ok(ip) = e.ip.parse::<std::net::Ipv4Addr>() else { continue };
        let targets = host::wol::plan_targets_near(&adapters, ip, e.prefix);
        if targets.is_empty() {
            continue;
        }
        match host::wol::send_magic_to(mac, &targets, &host::wol::WOL_PORTS, host::wol::DEFAULT_REPEATS, host::wol::DEFAULT_GAP, lang) {
            Ok(_) => sent_any = true,
            Err(err) => last_err = Some(err),
        }
    }
    if sent_any {
        Ok(())
    } else {
        Err(last_err.unwrap_or_else(|| {
            lang.pick(
                "지금은 같은 집 네트워크에 있는 랜카드가 없어 깨우기 신호를 보내지 못했습니다.",
                "No network adapter is on the same home network, so the wake-up signal couldn't be sent.",
            )
            .to_string()
        }))
    }
}

/// 깨우기 동안 연결 화면과 같은 방식(tcp_probe / measure_rtt_with)으로 대상 하나만 확인한다
fn probe_wake_host(urls: &[String], pin: &str, relay_str: &str, cancel: &AtomicBool) -> Option<(String, Option<Reach>)> {
    let mut direct: Vec<&String> = urls.iter().filter(|u| !u.starts_with("relay://")).collect();
    direct.sort_by_key(|u| u8::from(Method::parse(u).kind() != Kind::Lan));
    for u in direct {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let r = routes::tcp_probe(u);
        if matches!(r, Reach::Ok(_, fp) if pin_matches(pin, fp)) {
            return Some((u.clone(), Some(r)));
        }
    }
    if !relay_str.trim().is_empty() {
        for u in urls.iter().filter(|u| u.starts_with("relay://")) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if matches!(
                viewer::measure_rtt(u, true, relay_str, cancel),
                Meas::Ok { fp, .. } if pin_matches(pin, fp)
            ) {
                return Some((u.clone(), None));
            }
        }
    }
    None
}

/// 2분 캐시 만료 확인과 200ms 전환 지연을 관리:
/// 같은 컴퓨터가 오른쪽 칸에 계속 보이는 동안에는 2분이 지나도 다시 재지 않고,
/// 컴퓨터를 새로 고르거나 다른 탭·최소화에서 돌아올 때만 2분 경과를 따진다.
#[derive(Default)]
pub(super) struct MeasGate {
    /// 지금 오른쪽 칸에 보이고 있는 컴퓨터 (다른 탭·최소화·표시 항목 없음이면 None)
    shown: Option<String>,
    /// 이번 표시에서 2분 캐시 만료를 확인할지 (새로 고르거나 다시 보일 때만 true)
    check_age: bool,
    /// 다른 컴퓨터로 바꾼 시각 (목록을 빠르게 넘길 때 200ms 기다림)
    changed_at: Option<Instant>,
    /// 곧 재려고 기다리는 중 (화면에서는 재는 중과 같다)
    waiting: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MeasAct {
    None,
    Wait,
    Start,
}

impl MeasGate {
    pub(super) fn hide(&mut self) {
        self.shown = None;
        self.check_age = false;
        self.changed_at = None;
        self.waiting = false;
    }

    /// (바뀌었는지, 측정 동작)
    fn decide(&mut self, id: &str, can_run: bool, cached_at: Option<Instant>, pending: bool, now: Instant) -> (bool, MeasAct) {
        let mut switched = false;
        self.waiting = false;
        if self.shown.as_deref() != Some(id) {
            let had_prev = self.shown.is_some();
            self.shown = Some(id.to_string());
            self.check_age = true;
            self.changed_at = had_prev.then_some(now);
            switched = true;
        }
        if !can_run {
            return (switched, MeasAct::None);
        }
        if pending {
            self.check_age = false;
            return (switched, MeasAct::None);
        }
        let need = match cached_at {
            None => true,
            Some(at) => self.check_age && now.saturating_duration_since(at) >= Duration::from_secs(120),
        };
        if !need {
            self.check_age = false;
            return (switched, MeasAct::None);
        }
        if let Some(t) = self.changed_at {
            if now.saturating_duration_since(t) < Duration::from_millis(200) {
                self.waiting = true;
                return (switched, MeasAct::Wait);
            }
        }
        self.check_age = false;
        self.changed_at = None;
        (switched, MeasAct::Start)
    }
}

impl Main {
    /// 연결 방식 확인 결과 (아직이면 막지 않는 기본값), 확인했는지
    fn env_now(&self) -> (Env, bool) {
        let env = self.env.clone().unwrap_or_else(|| Env {
            relay_set: !self.store.viewer.relay.trim().is_empty(),
            tailscale_up: true, // 확인 전에는 막지 않는다
            lan: Vec::new(),
            lan_subnets: Vec::new(),
        });
        (env, self.env.is_some())
    }

    pub(super) fn cancel_all_meas(&mut self) {
        for hm in self.meas.values() {
            hm.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn cancel_incomplete_meas(&mut self) {
        for hm in self.meas.values() {
            if !hm.pending.is_empty() {
                hm.cancel.store(true, Ordering::Relaxed);
            }
        }
        self.meas.retain(|_, hm| hm.pending.is_empty());
    }

    pub(super) fn drop_host_meas(&mut self, id: &str) {
        if let Some(hm) = self.meas.remove(id) {
            hm.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn cancel_wake(&mut self, id: &str) {
        if let Some(job) = self.wake.remove(id) {
            if let WakePhase::Waking { cancel, .. } = job.phase {
                cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn cancel_all_wake(&mut self) {
        for (_, job) in self.wake.drain() {
            if let WakePhase::Waking { cancel, .. } = job.phase {
                cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    /// lan: 이 PC에서도 신호를 보낸다 (같은 네트워크)
    fn start_wake(&mut self, ctx: &egui::Context, h: &HostEntry, lan: bool) {
        self.cancel_wake(&h.id);
        self.wake_seq = self.wake_seq.wrapping_add(1);
        let seq = self.wake_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        self.wake.insert(h.id.clone(), WakeJob { seq, phase: WakePhase::Waking { cancel: cancel.clone(), via: String::new() } });
        let (id, h) = (h.id.clone(), h.clone());
        let relay = self.store.viewer.relay.trim().to_string();
        self.relay_seen.set_relay(&relay);
        let asker = helper::Asker::new(&self.store.hosts, &h, &self.reach, &self.relay_seen);
        let lang = viewer::lang::current();
        let (tx, c) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let tell = |m: Msg| {
                let _ = tx.send(m);
                c.request_repaint();
            };
            let outcome = wake_host(&h, &relay, lan, asker, WAKE_TIMES, &cancel, lang, |n| {
                tell(match n {
                    WakeNote::Senders(name) => Msg::WakeVia { id: id.clone(), seq, name },
                    WakeNote::TokenGone(b) => Msg::TokenGone { id: b.id.clone(), token: b.helper.token.clone() },
                })
            });
            tell(Msg::WakeDone { id: id.clone(), seq, outcome });
        });
        ctx.request_repaint();
    }

    pub(super) fn on_wake_via(&mut self, id: &str, seq: u64, name: String) {
        if let Some(WakePhase::Waking { via, .. }) = self.wake.get_mut(id).filter(|j| j.seq == seq).map(|j| &mut j.phase) {
            *via = name;
        }
    }

    /// h를 대신 깨워 줄 PC들. look이면 직접 닿지 않는 PC는 중계로 닿는지 뒤에서 보기 시작한다 (RelayCheck::show)
    fn find_helpers(&mut self, ctx: &egui::Context, h: &HostEntry, look: bool) -> helper::Found {
        let relay = self.store.viewer.relay.trim().to_string();
        self.relay_seen.set_relay(&relay);
        let found = helper::find(&self.store.hosts, h, &self.reach, &self.relay_seen);
        if !look {
            return found;
        }
        for url in self.relay_seen.show(&h.id, &found.relays, Instant::now()) {
            let (seq, cancel) = (self.relay_seen.seq(), self.relay_seen.cancel());
            let (tx, c, relay) = (self.tx.clone(), ctx.clone(), relay.clone());
            std::thread::spawn(move || {
                let fp = viewer::wake::relay_answers(&url, &relay, &cancel);
                if !cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(Msg::RelaySeen { seq, url, fp });
                    c.request_repaint();
                }
            });
        }
        found
    }

    pub(super) fn on_wake_done(&mut self, id: String, seq: u64, outcome: WakeOutcome) {
        let Some(job) = self.wake.get(&id) else { return };
        if job.seq != seq {
            return;
        }
        match outcome {
            WakeOutcome::Woke { url, reach } => {
                let via_relay = reach.is_none() || url.starts_with("relay://");
                if let Some(r) = reach {
                    self.reach.insert(url, r);
                }
                self.drop_host_meas(&id);
                if self.sel.as_deref() == Some(id.as_str()) {
                    self.meas_gate.hide();
                }
                if let Some(j) = self.wake.get_mut(&id) {
                    j.phase = WakePhase::Woke { via_relay, after_reach_seq: self.reach_seq };
                }
            }
            WakeOutcome::Timeout(why) => {
                if let Some(j) = self.wake.get_mut(&id) {
                    j.phase = WakePhase::Timeout(why);
                }
            }
            WakeOutcome::Cancelled => {
                self.wake.remove(&id);
            }
            WakeOutcome::Failed(err) => {
                if let Some(j) = self.wake.get_mut(&id) {
                    j.phase = WakePhase::Failed(err);
                }
            }
        }
    }

    pub(super) fn reconcile_wake_after_reach(&mut self, reach_seq: u64) {
        let mut clear_ids = Vec::new();
        for h in &self.store.hosts {
            if let Some(job) = self.wake.get_mut(&h.id) {
                if update_woke_on_reach(&mut job.phase, h, &self.reach, reach_seq) {
                    clear_ids.push(h.id.clone());
                }
            }
        }
        for id in clear_ids {
            self.wake.remove(&id);
            self.drop_host_meas(&id);
            if self.sel.as_deref() == Some(id.as_str()) {
                self.meas_gate.hide();
            }
        }
    }

    pub(super) fn reconcile_wake_after_meas(&mut self, id: &str) {
        let Some(h) = self.store.hosts.iter().find(|h| h.id == id) else { return };
        let Some(hm) = self.meas.get(id).filter(|hm| hm.pending.is_empty()) else { return };
        let clear = self
            .wake
            .get_mut(id)
            .is_some_and(|job| update_woke_on_meas(&mut job.phase, h, &hm.res, &self.reach));
        if clear {
            self.wake.remove(id);
        }
    }

    /// 큰 연결 단추 아래의 "PC 깨우기" 영역
    fn ui_wake_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: Pal, h: &HostEntry, env: &Env, checked: bool, hm_res: &HashMap<Method, Meas>, measuring: bool, bw: f32) {
        let meas_opt = (!hm_res.is_empty()).then_some(hm_res);
        let online = host_online(h, meas_opt, &self.reach);
        if online && matches!(self.wake.get(&h.id).map(|j| &j.phase), Some(WakePhase::Timeout(_) | WakePhase::Failed(_))) {
            self.wake.remove(&h.id);
        }
        let btn = wake_button_state(h, env, checked, meas_opt, measuring, &self.reach);
        // 다른 네트워크에 있으면 대신 보내 줄 PC에게. 최소화했거나 깨우는 중이거나 켜졌으면 새로 찾아보지 않는다
        let look = !matches!(self.wake.get(&h.id).map(|j| &j.phase), Some(WakePhase::Waking { .. } | WakePhase::Woke { .. }))
            && !ctx.input(|i| i.viewport().minimized == Some(true));
        let helpers = (btn == WakeButton::NotSameNetwork).then(|| self.find_helpers(ctx, h, look));
        let ready = helpers.as_ref().map_or(btn == WakeButton::Ready, |f| !f.ready.is_empty());
        let mut do_wake = false;
        let mut do_cancel = false;
        let phase_kind = self.wake.get(&h.id).map(|j| match &j.phase {
            WakePhase::Waking { via, .. } => (0, via.clone()),
            WakePhase::Woke { .. } => (1, String::new()),
            WakePhase::Timeout(why) => (2, why.clone()),
            WakePhase::Failed(e) => (3, e.clone()),
        });
        let wake_btn = |ui: &mut egui::Ui, enabled: bool| -> bool {
            let b = egui::Button::new((
                egui::Atom::grow(),
                RichText::new(tr("PC 깨우기", "Wake PC")).size(14.5),
                egui::Atom::grow(),
            ))
            .corner_radius(CornerRadius::same(10))
            .min_size(vec2(bw, 36.0));
            ui.add_enabled(enabled, b).clicked()
        };
        let draw_box = |ui: &mut egui::Ui, add: Box<dyn FnOnce(&mut egui::Ui) + '_>| {
            ui.allocate_ui(vec2(bw, 0.0), |ui| {
                ui.set_width(bw);
                style::inset_box(ui, add);
            });
        };
        match phase_kind {
            Some((0, via)) => {
                ui.add_space(12.0);
                draw_box(
                    ui,
                    Box::new(|ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.add(egui::Label::new(RichText::new(tr("깨우는 중… (최대 60초)", "Waking up… (up to 60s)")).size(14.0)).wrap());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button(tr("취소", "Cancel")).clicked() {
                                    do_cancel = true;
                                }
                            });
                        });
                        if !via.is_empty() {
                            let who = tr("신호를 보내는 PC", "Signal sent by");
                            ui.add(egui::Label::new(style::hint(format!("{who}: {via}"))).wrap());
                        }
                    }),
                );
                ctx.request_repaint_after(Duration::from_millis(500));
            }
            Some((1, _)) => {
                ui.add_space(12.0);
                draw_box(
                    ui,
                    Box::new(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(style::ico(I_CHECK).color(GREEN).size(16.0));
                            ui.label(RichText::new(tr("켜졌습니다", "PC is awake")).size(14.5).strong().color(GREEN));
                        });
                        ui.add(egui::Label::new(style::hint(tr(
                            "위의 연결 단추를 눌러 원격 화면을 열 수 있습니다.",
                            "Press Connect above to open the remote screen.",
                        ))).wrap());
                    }),
                );
            }
            Some((2, why)) => {
                if btn != WakeButton::Hidden {
                    ui.add_space(12.0);
                    if wake_btn(ui, ready) {
                        do_wake = true;
                    }
                    if let Some(f) = &helpers {
                        ui.add_space(4.0);
                        ui.allocate_ui(vec2(bw, 0.0), |ui| {
                            ui.add(egui::Label::new(style::hint(f.hint())).wrap());
                        });
                    }
                }
                ui.add_space(8.0);
                draw_box(
                    ui,
                    Box::new(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(style::ico(I_WARN).color(ORANGE).size(16.0));
                            ui.label(RichText::new(tr("60초 안에 응답하지 않았습니다", "No response within 60 seconds")).size(14.0).strong().color(ORANGE));
                        });
                        ui.add_space(2.0);
                        if !why.is_empty() {
                            ui.add(egui::Label::new(RichText::new(why).size(12.5)).wrap());
                            ui.add_space(2.0);
                        }
                        ui.add(egui::Label::new(RichText::new(tr(
                            "PC가 완전히 꺼져 있으면 Windows의 ‘빠른 시작’을 끄고 BIOS에서 네트워크 깨우기(Wake-on-LAN)를 켜 두어야 할 수 있습니다. 와이파이보다 유선 랜 연결에서 더 잘 됩니다.",
                            "If the PC was shut down completely, you may need to turn off Windows Fast Startup and enable Wake-on-LAN in BIOS. Wired Ethernet works more reliably than Wi-Fi.",
                        )).size(12.5).color(p.weak)).wrap());
                    }),
                );
            }
            Some((3, err)) => {
                if btn != WakeButton::Hidden {
                    ui.add_space(12.0);
                    if wake_btn(ui, ready) {
                        do_wake = true;
                    }
                }
                ui.add_space(6.0);
                ui.allocate_ui(vec2(bw, 0.0), |ui| {
                    ui.add(egui::Label::new(RichText::new(err).size(13.0).color(RED)).wrap());
                });
            }
            _ => match btn {
                WakeButton::Hidden => {}
                WakeButton::Ready | WakeButton::NotSameNetwork => {
                    ui.add_space(12.0);
                    if wake_btn(ui, ready) {
                        do_wake = true;
                    }
                    ui.add_space(4.0);
                    let hint = helpers.as_ref().map_or_else(
                        || {
                            let here = tr("이 네트워크로 깨우기 신호를 보냅니다.", "Sends a wake-up signal over this network.");
                            let more = tr(
                                "응답이 없으면 켜져 있는 다른 PC에도 신호를 부탁합니다.",
                                "If there is no answer, another PC that is on is asked to send it too.",
                            );
                            if helper::any(&self.store.hosts, h) { format!("{here} {more}") } else { here.into() }
                        },
                        helper::Found::hint,
                    );
                    ui.allocate_ui(vec2(bw, 0.0), |ui| {
                        ui.add(egui::Label::new(style::hint(hint)).wrap());
                    });
                }
            },
        }
        if do_cancel {
            self.cancel_wake(&h.id);
        }
        if do_wake {
            self.start_wake(ctx, h, btn == WakeButton::Ready);
        }
    }

    fn host_meas(&self, h: &HostEntry) -> Option<&HashMap<Method, Meas>> {
        let hm = self.meas.get(&h.id)?;
        let relay = self.store.viewer.relay.trim();
        (hm.relay == relay && hm.methods == h.methods()).then_some(&hm.res)
    }

    fn host_meas_entry(&self, h: &HostEntry) -> Option<&HostMeas> {
        let hm = self.meas.get(&h.id)?;
        let relay = self.store.viewer.relay.trim();
        (hm.relay == relay && hm.methods == h.methods()).then_some(hm)
    }

    /// 고른 컴퓨터의 연결 방식 실제 지연을 잰다 (새로 고르거나 다시 보일 때만 2분 캐시 확인, 고른 컴퓨터 하나만)
    fn maybe_measure_selected(&mut self, ctx: &egui::Context, h: &HostEntry, env: &Env, minimized: bool) {
        if minimized {
            self.meas_gate.hide();
            self.cancel_incomplete_meas();
            return;
        }
        let sig = env.net_sig();
        let entry = self.host_meas_entry(h).filter(|hm| hm.net == sig);
        let pending = entry.is_some_and(|hm| !hm.pending.is_empty());
        let cached_at = entry.map(|hm| hm.at);
        let can_run = self.env.is_some() && matches!(self.flow, Flow::Idle);
        let (switched, act) = self.meas_gate.decide(&h.id, can_run, cached_at, pending, Instant::now());
        if switched {
            self.cancel_incomplete_meas();
        }
        match act {
            MeasAct::None => {}
            MeasAct::Wait => ctx.request_repaint_after(Duration::from_millis(200)),
            MeasAct::Start => self.start_measure(ctx, h, env),
        }
    }

    fn start_measure(&mut self, ctx: &egui::Context, h: &HostEntry, env: &Env) {
        self.cancel_incomplete_meas();
        self.drop_host_meas(&h.id);
        self.meas_seq = self.meas_seq.wrapping_add(1);
        let seq = self.meas_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        let relay_str = self.store.viewer.relay.trim().to_string();
        let methods = h.methods();
        let targets: Vec<Method> = methods
            .iter()
            .filter(|m| match m.kind() {
                Kind::IdDirect | Kind::IdRelay => env.relay_set,
                Kind::Tailscale => env.tailscale_up,
                _ => true,
            })
            .cloned()
            .collect();
        let pending: HashSet<Method> = targets.iter().cloned().collect();
        self.meas.insert(
            h.id.clone(),
            HostMeas {
                at: Instant::now(),
                net: env.net_sig(),
                relay: relay_str.clone(),
                methods,
                res: HashMap::new(),
                pending,
                seq,
                cancel: cancel.clone(),
            },
        );
        for m in targets {
            let (tx, c, id, relay, cancel) = (self.tx.clone(), ctx.clone(), h.id.clone(), relay_str.clone(), cancel.clone());
            std::thread::spawn(move || {
                let r = viewer::measure_rtt(&m.url, m.relay_only, &relay, &cancel);
                if !cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(Msg::Measured { id, seq, m, r });
                    c.request_repaint();
                }
            });
        }
        ctx.request_repaint();
    }

    /// 이 컴퓨터를 지금 어떤 방식으로 연결할지: 고른 것(아직 쓸 수 있으면), 아니면 추천
    fn chosen(&self, h: &HostEntry, env: &Env) -> Option<Method> {
        let methods = h.methods();
        let meas = self.host_meas(h);
        let usable = |m: &Method| {
            let ms = meas.and_then(|map| map.get(m).copied());
            !matches!(routes::avail(m, env, ms, self.reach.get(&m.url).copied(), &h.pin), Avail::Off(_))
        };
        self.pick
            .get(&h.id)
            .filter(|m| methods.contains(m) && usable(m))
            .cloned()
            .or_else(|| routes::recommend(h, env, meas, &self.reach))
    }

    /// 접어 둘 방식들: 지금 안 되는 것. 되는 방식이 하나도 없으면 접지 않는다.
    /// settling(아직 재는 중)이면 지난번에 접은 대로 둔다 (잴 때마다 줄이 오르내리지 않게)
    fn folded(&mut self, h: &HostEntry, env: &Env, settling: bool) -> Vec<Method> {
        let methods = h.methods();
        if !settling {
            let meas = self.host_meas(h);
            let dead = |m: &&Method| {
                routes::dead(&routes::avail(m, env, meas.and_then(|map| map.get(m).copied()), self.reach.get(&m.url).copied(), &h.pin))
            };
            let list: Vec<Method> = methods.iter().filter(dead).cloned().collect();
            self.fold.insert(h.id.clone(), list);
        }
        let mut list = self.fold.get(&h.id).cloned().unwrap_or_default();
        list.retain(|m| methods.contains(m));
        if list.len() == methods.len() { Vec::new() } else { list }
    }

    /// 목록의 상태 점 색과 둘째 줄에 쓸 방식 이름
    fn host_state(&self, h: &HostEntry, env: &Env, p: Pal) -> (Color32, String) {
        let Some(m) = self.chosen(h, env) else {
            return (p.border, tr("연결할 수 있는 방식 없음", "No way to connect").into());
        };
        let reach = self.reach.get(&m.url).copied();
        let ms = self.host_meas(h).and_then(|map| map.get(&m).copied());
        let color = match routes::avail(&m, env, ms, reach, &h.pin) {
            Avail::Ok if matches!(ms, Some(Meas::Ok { .. })) || matches!(reach, Some(Reach::Ok(..))) || m.url.starts_with("relay://") => GREEN,
            Avail::Ok => p.weak,
            Avail::Warn(_) => ORANGE,
            Avail::Off(_) => p.border,
        };
        (color, routes::kind_name(m.kind()).to_string())
    }

    pub(super) fn ui_connect(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let p = pal(ui.visuals());
        if self.store.hosts.is_empty() {
            self.meas_gate.hide();
            self.cancel_incomplete_meas();
            self.ui_connect_empty(ui, p);
            return;
        }
        let (env, checked) = self.env_now();
        // 최근에 연결한 순서, 그다음 이름
        let mut hosts = self.store.hosts.clone();
        hosts.sort_by(|a, b| {
            b.last.cmp(&a.last).then_with(|| a.display_name().to_lowercase().cmp(&b.display_name().to_lowercase()))
        });
        let q = self.search.trim().to_lowercase();
        let shown: Vec<HostEntry> = hosts.iter().filter(|h| q.is_empty() || host_matches(h, &q)).cloned().collect();
        if !shown.iter().any(|h| self.sel.as_deref() == Some(h.id.as_str())) {
            self.sel = shown.first().map(|h| h.id.clone());
        }

        // 키보드: 글 칸에 초점이 없고 대화 상자가 없을 때 ↑↓로 고르고 Enter로 연결
        let mut go: Option<String> = None;
        let typing = ctx.memory(|m| m.focused().is_some());
        let modal = self.edit.is_some() || self.delete.is_some() || !matches!(self.flow, Flow::Idle);
        if !typing && !modal && !shown.is_empty() {
            let at = shown.iter().position(|h| self.sel.as_deref() == Some(h.id.as_str())).unwrap_or(0);
            let (up, down, enter) =
                ctx.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::Enter)));
            if up && at > 0 {
                self.sel = Some(shown[at - 1].id.clone());
            }
            if down && at + 1 < shown.len() {
                self.sel = Some(shown[at + 1].id.clone());
            }
            if enter {
                go = self.sel.clone();
            }
        }

        let list_frame = egui::Frame::NONE.fill(p.surface).inner_margin(Margin { left: 10, right: 10, top: 16, bottom: 10 });
        egui::SidePanel::left("hosts").exact_width(276.0).resizable(false).frame(list_frame).show_inside(ui, |ui| {
            if let Some(id) = self.ui_host_list(ui, p, hosts.len(), &shown, &env) {
                go = Some(id);
            }
        });
        // 목록에서 방금 고른 것까지 본 다음에 정한다 (오른쪽 칸이 처음부터 재는 중으로 나오게)
        let sel_id = self.sel.clone();
        if let Some(h) = shown.iter().find(|h| sel_id.as_deref() == Some(h.id.as_str())) {
            let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
            self.maybe_measure_selected(&ctx, h, &env, minimized);
        } else {
            self.meas_gate.hide();
            self.cancel_incomplete_meas();
        }
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(p.bg)).show_inside(ui, |ui| {
            let sel = self.sel.clone();
            match shown.iter().find(|h| sel.as_deref() == Some(h.id.as_str())) {
                Some(h) => {
                    if self.ui_host_detail(ui, p, h, &env, checked) {
                        go = Some(h.id.clone());
                    }
                }
                None => {
                    ui.add_space(60.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(tr("찾는 컴퓨터가 없습니다", "No matching computer")).size(16.0).color(p.weak));
                    });
                }
            }
        });

        if let Some(id) = go {
            if matches!(self.flow, Flow::Idle) {
                if let Some(h) = self.host(&id) {
                    if let Some(m) = self.chosen(&h, &env) {
                        self.connect(&ctx, &id, m);
                    }
                }
            }
        }
    }

    /// 저장된 컴퓨터가 없을 때: 가운데에 안내와 큰 추가 단추
    fn ui_connect_empty(&mut self, ui: &mut egui::Ui, p: Pal) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(40.0));
            let (rect, _) = ui.allocate_exact_size(vec2(76.0, 76.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 38.0, p.accent_soft);
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, I_MONITOR, FontId::new(32.0, FontFamily::Name("icons".into())), p.accent_text);
            ui.add_space(14.0);
            ui.label(RichText::new(tr("연결할 컴퓨터를 추가하세요", "Add a computer to connect to")).size(21.0).strong());
            ui.add_space(4.0);
            ui.label(RichText::new(tr(
                "원격 PC의 ‘이 PC 호스팅’ 탭에 나오는 주소나 들락 ID를 넣으면 됩니다.",
                "Enter the address or Deullak ID shown on the remote PC's ‘Host this PC’ tab.",
            )).color(p.weak));
            ui.label(RichText::new(tr("예: x.x.x.x:8443 또는 123 456 789", "e.g. x.x.x.x:8443 or 123 456 789")).color(p.weak).size(13.0));
            ui.add_space(16.0);
            if ui.add(style::primary_big(ui, tr("＋  컴퓨터 추가", "＋  Add computer"), 220.0)).clicked() {
                self.open_add();
            }
        });
    }

    fn open_add(&mut self) {
        self.edit = Some(Editing { id: None, name: String::new(), routes: Vec::new(), addr: String::new(), err: None });
    }

    fn open_edit(&mut self, h: &HostEntry) {
        self.edit = Some(Editing {
            id: Some(h.id.clone()),
            name: h.name.clone(),
            routes: h.routes.iter().map(|r| r.url.clone()).collect(),
            addr: String::new(),
            err: None,
        });
    }

    /// 왼쪽 목록. 두 번 누르거나 메뉴의 ‘연결’이면 그 컴퓨터 id를 돌려준다
    fn ui_host_list(&mut self, ui: &mut egui::Ui, p: Pal, total: usize, shown: &[HostEntry], env: &Env) -> Option<String> {
        let mut go = None;
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            ui.label(RichText::new(tr("내 컴퓨터", "My computers")).size(15.5).strong());
            ui.label(RichText::new(total.to_string()).size(13.0).color(p.weak));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, I_ADD, tr("컴퓨터 추가", "Add computer")).clicked() {
                    self.open_add();
                }
            });
        });
        ui.add_space(6.0);
        if total > 3 || !self.search.is_empty() {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text(tr("이름·주소로 찾기", "Search by name or address"))
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 6)),
            );
            if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.search.clear();
                r.surrender_focus();
            }
            ui.add_space(6.0);
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for h in shown {
                let selected = self.sel.as_deref() == Some(h.id.as_str());
                let (dot, way) = self.host_state(h, env, p);
                let when = if h.last == 0 { tr("아직 연결 안 함", "never connected").to_string() } else { ago(h.last) };
                let sub = format!("{when} · {way}");
                let resp = list_item(ui, p, &h.display_name(), &sub, dot, selected);
                if resp.clicked() {
                    self.sel = Some(h.id.clone());
                }
                if resp.double_clicked() {
                    self.sel = Some(h.id.clone());
                    go = Some(h.id.clone());
                }
                resp.context_menu(|ui| {
                    ui.set_min_width(150.0);
                    if ui.button(tr("연결", "Connect")).clicked() {
                        self.sel = Some(h.id.clone());
                        go = Some(h.id.clone());
                        ui.close();
                    }
                    if ui.button(tr("이름 바꾸기", "Rename")).clicked() {
                        self.sel = Some(h.id.clone());
                        self.rename = Some((h.id.clone(), h.name.clone()));
                        ui.close();
                    }
                    if ui.button(tr("편집…", "Edit…")).clicked() {
                        self.open_edit(h);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(tr("삭제…", "Delete…")).clicked() {
                        self.delete = Some(h.id.clone());
                        ui.close();
                    }
                });
            }
            if shown.is_empty() {
                ui.add_space(20.0);
                ui.vertical_centered(|ui| ui.label(RichText::new(tr("찾는 컴퓨터가 없습니다", "No matching computer")).color(p.weak)));
            }
        });
        go
    }

    /// 오른쪽: 고른 컴퓨터. 연결 단추나 방식을 두 번 눌렀으면 true
    fn ui_host_detail(&mut self, ui: &mut egui::Ui, p: Pal, h: &HostEntry, env: &Env, checked: bool) -> bool {
        let ctx = ui.ctx().clone();
        let mut go = false;
        let mut remeasure = false;
        let busy = !matches!(self.flow, Flow::Idle);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::NONE.inner_margin(Margin { left: 28, right: 28, top: 22, bottom: 24 }).show(ui, |ui| {
                let w = ui.available_width().min(680.0);
                ui.set_max_width(w);

                // 이름 (✎ 바로 바꾸기) · 편집 · 삭제
                ui.horizontal(|ui| {
                    let renaming = self.rename.as_ref().is_some_and(|(id, _)| id == &h.id);
                    if renaming {
                        self.ui_rename(ui, h);
                    } else {
                        ui.label(RichText::new(h.display_name()).size(24.0).strong());
                        if icon_button(ui, I_EDIT, tr("이름 바꾸기", "Rename")).clicked() {
                            self.rename = Some((h.id.clone(), h.name.clone()));
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, I_DELETE, tr("목록에서 삭제", "Remove from the list")).clicked() {
                            self.delete = Some(h.id.clone());
                        }
                        let edit = egui::Button::new(tr("편집", "Edit"));
                        if ui
                            .add(edit)
                            .on_hover_text(tr("이름과 연결 방식(주소·ID) 목록을 바꿉니다", "Change the name and the list of addresses and IDs"))
                            .clicked()
                        {
                            self.open_edit(h);
                        }
                    });
                });
                // 컴퓨터 이름 · 마지막 접속 · 연결 횟수
                let mut sub = Vec::new();
                if !h.hostname.is_empty() && h.name.trim() != h.hostname && !h.name.trim().is_empty() {
                    sub.push(h.hostname.clone());
                }
                sub.push(if h.last == 0 {
                    tr("아직 연결한 적 없음", "Never connected").to_string()
                } else {
                    format!("{} {}", tr("마지막 접속", "Last connected"), ago(h.last))
                });
                let n: u32 = h.routes.iter().map(|r| r.st.ok + r.st_relay.ok).sum();
                if n > 0 {
                    sub.push(if ko() { format!("연결 {n}번") } else { format!("{n} connections") });
                }
                ui.label(RichText::new(sub.join("  ·  ")).size(13.0).color(p.weak));

                // 연결 방식: 상태·실제 지연 + 라디오 선택 + 다시 재기(↻)
                ui.add_space(18.0);
                let (hm_res, hm_pending) = self
                    .host_meas_entry(h)
                    .map(|x| (x.res.clone(), x.pending.clone()))
                    .unwrap_or_default();
                let measuring = !hm_pending.is_empty() || self.meas_gate.waiting;
                let has_meas = !hm_res.is_empty() || measuring;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("연결 방식", "How to connect")).size(13.5).strong().color(p.weak));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if measuring || (!checked && !has_meas) {
                            ui.label(RichText::new(tr("측정 중…", "Measuring…")).size(12.5).color(p.weak));
                            ui.spinner();
                        } else if checked && icon_button(ui, I_REFRESH, tr("다시 재기", "Measure again")).clicked() {
                            remeasure = true;
                        }
                    });
                });
                ui.add_space(4.0);
                let methods = h.methods();
                let rec = routes::recommend(h, env, (!hm_res.is_empty()).then_some(&hm_res), &self.reach);
                let sel = self.chosen(h, env);
                let folded = self.folded(h, env, measuring || !checked);
                let open = !folded.is_empty() && self.fold_open.contains(&h.id);
                // 접혀 있어도 사용자가 고른 방식은 보인다
                let (top, rest): (Vec<&Method>, Vec<&Method>) =
                    methods.iter().partition(|m| !folded.contains(m) || (!open && sel.as_ref() == Some(*m)));
                style::group(ui, |ui| {
                    // (None: 접는 줄. 펼쳤을 때만 그 아래에 나머지가 나온다)
                    let mut rows: Vec<Option<&Method>> = top.into_iter().map(Some).collect();
                    if !rest.is_empty() {
                        rows.push(None);
                        rows.extend(rest.iter().filter(|_| open).map(|m| Some(*m)));
                    }
                    for (i, m) in rows.into_iter().enumerate() {
                        if i > 0 {
                            style::row_sep(ui);
                        }
                        let Some(m) = m else {
                            if fold_row(ui, p, rest.len(), open).clicked() && !self.fold_open.remove(&h.id) {
                                self.fold_open.insert(h.id.clone());
                            }
                            continue;
                        };
                        let reach = self.reach.get(&m.url).copied();
                        let ms = hm_res.get(m).copied();
                        let probing = hm_pending.contains(m) || (!checked && !has_meas && !m.url.starts_with("relay://"));
                        let row = method_parts(h, m, env, ms, reach, probing, p);
                        let view = MethodRow {
                            title: routes::kind_name(m.kind()),
                            addr: &row.addr,
                            status: &row.status,
                            status_color: row.status_color,
                            status_dot: row.status_dot,
                            history: &row.history,
                            rec: rec.as_ref() == Some(m) && methods.len() > 1,
                            selected: sel.as_ref() == Some(m) && !row.off,
                            off: row.off,
                        };
                        let resp = method_row(ui, p, &view).on_hover_text(row.tip);
                        if !row.off && resp.clicked() {
                            self.pick.insert(h.id.clone(), m.clone());
                        }
                        if !row.off && !busy && resp.double_clicked() {
                            self.pick.insert(h.id.clone(), m.clone());
                            go = true;
                        }
                    }
                });

                // 큰 연결 단추
                ui.add_space(18.0);
                let bw = ui.available_width().min(420.0);
                if let Flow::Busy { what } = &self.flow {
                    let what = what.clone();
                    ui.horizontal(|ui| {
                        ui.add_enabled(false, style::primary_big(ui, tr("연결하는 중…", "Connecting…"), bw));
                        ui.spinner();
                    });
                    ui.add_space(6.0);
                    ui.label(style::hint(what));
                } else if let Some(m) = &sel {
                    let name = routes::kind_name(m.kind());
                    let label = if ko() { format!("{name}{} 연결", ro(name)) } else { format!("Connect via {name}") };
                    if ui.add_enabled(!busy, style::primary_big(ui, &label, bw)).clicked() {
                        self.pick.insert(h.id.clone(), m.clone());
                        go = true;
                    }
                    if methods.len() > 1 {
                        ui.add_space(6.0);
                        ui.label(style::hint(tr(
                            "방식을 두 번 누르면 바로 연결합니다. 고르지 않으면 추천 방식으로 연결합니다.",
                            "Double-click a way to connect right away. Without a choice, the recommended way is used.",
                        )));
                    }
                } else {
                    ui.add_enabled(false, style::primary_big(ui, tr("연결할 수 있는 방식이 없습니다", "No way to connect"), bw));
                    ui.add_space(6.0);
                    ui.label(style::hint(tr(
                        "‘편집’에서 주소나 ID를 더하거나, 들락 ID로 연결하려면 설정 탭에서 중계 서버를 정하세요.",
                        "Add an address or ID in ‘Edit’, or set a relay server on the Settings tab to connect by Deullak ID.",
                    )));
                }
                self.ui_wake_section(ui, &ctx, p, h, env, checked, &hm_res, measuring, bw);
            });
        });
        if remeasure {
            self.relay_seen.clear();
            self.start_measure(&ctx, h, env);
        }
        go
    }

    /// 이름 바로 바꾸기 칸: Enter·다른 곳 누르면 저장, Esc는 취소, 비우면 컴퓨터 이름으로
    fn ui_rename(&mut self, ui: &mut egui::Ui, h: &HostEntry) {
        let mut done = None;
        if let Some((_, text)) = self.rename.as_mut() {
            let r = ui.add(
                egui::TextEdit::singleline(text)
                    .hint_text(h.hostname.as_str())
                    .desired_width(260.0)
                    .font(FontId::new(18.0, FontFamily::Proportional))
                    .margin(Margin::symmetric(8, 5)),
            );
            if !r.has_focus() && !r.lost_focus() {
                r.request_focus();
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                done = Some(None);
            } else if r.lost_focus() {
                done = Some(Some(text.trim().to_string()));
            }
        }
        if let Some(d) = done {
            if let Some(name) = d {
                let id = h.id.clone();
                self.store = store::update(|s| {
                    if let Some(h) = s.host_mut(&id) {
                        h.name = name;
                    }
                });
            }
            self.rename = None;
        }
    }
}

/// 찾기: 이름, 컴퓨터 이름, 주소·ID
fn host_matches(h: &HostEntry, q: &str) -> bool {
    let q_digits: String = q.chars().filter(|c| !c.is_whitespace()).collect();
    h.display_name().to_lowercase().contains(q)
        || h.hostname.to_lowercase().contains(q)
        || h.routes.iter().any(|r| r.url.to_lowercase().contains(q) || (!q_digits.is_empty() && r.url.contains(&q_digits)))
}

/// 접어 둔 방식들 한 줄: 누르면 까닭과 함께 펼치거나 다시 접는다
fn fold_row(ui: &mut egui::Ui, p: Pal, n: usize, open: bool) -> egui::Response {
    let text = if ko() { format!("지금 안 되는 방식 {n}개") } else { format!("{n} way{} not working right now", if n == 1 { "" } else { "s" }) };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::CollapsingHeader, true, open, &text));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if resp.hovered() {
            painter.rect_filled(rect.shrink2(vec2(1.0, 0.0)), CornerRadius::ZERO, p.hover);
        }
        let icon = ui.painter().layout_no_wrap(if open { I_DOWN } else { I_RIGHT }.to_string(), FontId::new(11.0, style::icon_family()), p.weak);
        painter.galley(pos2(rect.left() + 22.0 - icon.size().x / 2.0, rect.center().y - icon.size().y / 2.0), icon, p.weak);
        let g = elided(painter, &text, FontId::new(13.5, FontFamily::Proportional), p.weak, rect.width() - 60.0);
        painter.galley(pos2(rect.left() + 44.0, rect.center().y - g.size().y / 2.0), g, p.weak);
    }
    resp
}

/// 연결 방식 한 줄에 들어갈 문장·상태 계산
struct RowParts {
    addr: String,
    status: String,
    status_color: Color32,
    status_dot: Option<Color32>,
    history: String,
    off: bool,
    tip: String,
}

fn method_parts(h: &HostEntry, m: &Method, env: &Env, meas: Option<Meas>, reach: Option<Reach>, probing: bool, p: Pal) -> RowParts {
    let av = routes::avail(m, env, meas, reach, &h.pin);
    let off = matches!(av, Avail::Off(_));
    let blocked = routes::blocked(h, m, &av);
    let st = h.stats(m);
    let (status, status_color, status_dot) = match &av {
        Avail::Off(why) => (why.to_string(), p.weak, None),
        Avail::Warn(_) if blocked => (tr("공용 네트워크라 막혔을 수 있음", "may be blocked (public network)").to_string(), ORANGE, None),
        Avail::Warn(why) => (why.to_string(), ORANGE, None),
        Avail::Ok => {
            if probing {
                (tr("측정 중…", "measuring…").to_string(), p.weak, None)
            } else {
                match (meas, reach) {
                    (Some(Meas::Ok { median_ms, jitter_ms, .. }), _) => {
                        let s = if ko() {
                            format!("왕복 {median_ms} ms (±{jitter_ms})")
                        } else {
                            format!("RTT {median_ms} ms (±{jitter_ms})")
                        };
                        (s, p.text, Some(GREEN))
                    }
                    (_, Some(Reach::Ok(ms, _))) if !m.url.starts_with("relay://") => (
                        if ko() { format!("응답 {ms} ms") } else { format!("responds in {ms} ms") },
                        p.weak,
                        Some(GREEN),
                    ),
                    _ => (String::new(), p.weak, None),
                }
            }
        }
    };
    let history = if st.last_fail > st.last_ok {
        tr("지난번 실패", "failed last time").to_string()
    } else {
        String::new()
    };
    let addr = match m.kind() {
        Kind::IdRelay => tr("늘 중계 서버를 거칩니다", "Always through the relay server").to_string(),
        Kind::IdDirect => {
            format!("{} · {}", routes::method_addr(m), tr("직접 먼저, 안 되면 중계", "direct first, relay if needed"))
        }
        _ => routes::method_addr(m),
    };
    let mut tip = if st.ok + st.fail > 0 {
        if ko() {
            format!("성공 {}번 · 실패 {}번", st.ok, st.fail)
        } else {
            format!("{} succeeded · {} failed", st.ok, st.fail)
        }
    } else {
        tr("아직 이 방식으로 연결한 적이 없습니다", "Not used yet").to_string()
    };
    if let Some(Meas::Ok { median_ms, jitter_ms, min_ms, max_ms, .. }) = meas {
        let range = if ko() {
            format!("방금 잰 왕복 시간: 중앙값 {median_ms} ms (±{jitter_ms}) · 전체 {min_ms}~{max_ms} ms")
        } else {
            format!("Measured RTT: median {median_ms} ms (±{jitter_ms}) · range {min_ms}–{max_ms} ms")
        };
        tip = format!("{range}\n{tip}");
    }
    if blocked {
        let pc = h.display_name();
        let why = if ko() {
            format!("{pc}의 Windows가 이 네트워크를 공용으로 보고 있어 들락의 방화벽 규칙에 막혀 있을 수 있습니다.\n집이나 사무실처럼 믿을 수 있는 네트워크라면, 다른 방식으로 접속했을 때 나오는 안내나\n{pc}의 들락 → 이 PC 호스팅에서 허용할 수 있습니다.")
        } else {
            format!("Windows on {pc} treats this network as public, so Deullak's firewall rule may be blocking it.\nIf it's a network you trust, such as your home or office, you can allow it in the notice shown when you\nconnect another way, or on {pc} in Deullak → Host this PC.")
        };
        tip = format!("{why}\n{tip}");
    }
    RowParts { addr, status, status_color, status_dot, history, off, tip }
}

/// 받침에 맞는 조사: "같은 네트워크로", "주소 (인터넷)으로"
fn ro(word: &str) -> &'static str {
    let last = word.trim_end_matches(|c: char| c == ')' || c.is_whitespace()).chars().last();
    match last {
        Some(c) if ('가'..='힣').contains(&c) => {
            let jong = (c as u32 - 0xAC00) % 28;
            if jong == 0 || jong == 8 { "로" } else { "으로" }
        }
        _ => "로",
    }
}

/// 한 줄로 그리되 넘치면 … 로 줄인 글
fn elided(painter: &egui::Painter, text: &str, font: FontId, color: Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(text.to_string(), egui::TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping { max_width: max_w.max(10.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    painter.layout_job(job)
}

/// 목록 한 칸: 상태 점, 이름, 둘째 줄(마지막 접속 · 방식). 고르면 옅은 강조 바탕과 왼쪽 막대
fn list_item(ui: &mut egui::Ui, p: Pal, name: &str, sub: &str, dot: Color32, selected: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, name));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if selected {
            painter.rect_filled(rect, CornerRadius::same(10), p.accent_soft);
            let bar = egui::Rect::from_min_size(pos2(rect.left(), rect.center().y - 12.0), vec2(3.0, 24.0));
            painter.rect_filled(bar, CornerRadius::same(2), p.accent);
        } else if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::same(10), p.hover);
        }
        let x = rect.left() + 16.0;
        let y1 = rect.top() + 19.0;
        painter.circle_filled(pos2(x, y1), 4.5, dot);
        let tx = x + 13.0;
        let max_w = rect.right() - tx - 10.0;
        let g = elided(painter, name, FontId::new(14.5, FontFamily::Proportional), p.text, max_w);
        let gp = pos2(tx, y1 - g.size().y / 2.0);
        painter.galley(gp, g.clone(), p.text);
        if selected {
            painter.galley(gp + vec2(0.4, 0.0), g, p.text);
        }
        let g2 = elided(painter, sub, FontId::new(12.5, FontFamily::Proportional), p.weak, max_w);
        painter.galley(pos2(tx, rect.top() + 31.0), g2, p.weak);
    }
    resp
}

/// 연결 방식 한 줄 (그리기만 — 누르기는 부르는 쪽)
struct MethodRow<'a> {
    title: &'a str,
    addr: &'a str,
    status: &'a str,
    status_color: Color32,
    status_dot: Option<Color32>,
    history: &'a str,
    rec: bool,
    selected: bool,
    off: bool,
}

fn method_row(ui: &mut egui::Ui, p: Pal, v: &MethodRow) -> egui::Response {
    let sense = if v.off { Sense::hover() } else { Sense::click() };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 58.0), sense);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::RadioButton, !v.off, v.selected, v.title));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let inner = rect.shrink2(vec2(1.0, 0.0));
        if v.selected {
            painter.rect_filled(inner, CornerRadius::ZERO, p.accent_soft.gamma_multiply(if ui.visuals().dark_mode { 0.8 } else { 0.7 }));
        } else if resp.hovered() && !v.off {
            painter.rect_filled(inner, CornerRadius::ZERO, p.hover);
        }
        let dim = |c: Color32| if v.off { c.gamma_multiply(0.45) } else { c };
        // 왼쪽 동그라미
        let c = pos2(rect.left() + 22.0, rect.center().y);
        if v.selected {
            painter.circle(c, 8.0, p.accent, Stroke::NONE);
            painter.circle_filled(c, 3.5, Color32::WHITE);
        } else {
            painter.circle(c, 7.5, Color32::TRANSPARENT, Stroke::new(1.5_f32, dim(p.weak)));
        }

        // 오른쪽: 위 = 지금 상태 (+ 초록 점), 아래 = 지난 기록
        let rx = rect.right() - 16.0;
        let right_max_w = (rect.width() * 0.44).max(110.0);
        let dot_gap = if v.status_dot.is_some() { 13.0 } else { 0.0 };
        let g_status = (!v.status.is_empty()).then(|| {
            elided(painter, v.status, FontId::new(12.5, FontFamily::Proportional), dim(v.status_color), (right_max_w - dot_gap).max(50.0))
        });
        let g_hist = (!v.history.is_empty()).then(|| {
            elided(painter, v.history, FontId::new(12.0, FontFamily::Proportional), dim(p.weak), right_max_w)
        });
        let status_w = g_status.as_ref().map_or(0.0, |g| g.size().x + dot_gap);
        let hist_w = g_hist.as_ref().map_or(0.0, |g| g.size().x);
        let right_w = status_w.max(hist_w);
        let two_right = g_status.is_some() && g_hist.is_some();
        if let Some(g) = g_status {
            let sx = rx - g.size().x;
            let sy = if two_right { rect.top() + 11.0 } else { rect.center().y - g.size().y / 2.0 };
            if let Some(dc) = v.status_dot {
                painter.circle_filled(pos2(sx - 9.5, sy + g.size().y / 2.0), 3.5, dim(dc));
            }
            painter.galley(pos2(sx, sy), g, v.status_color);
        }
        if let Some(g) = g_hist {
            let hx = rx - g.size().x;
            let hy = if two_right { rect.top() + 33.0 } else { rect.center().y - g.size().y / 2.0 };
            painter.galley(pos2(hx, hy), g, p.weak);
        }

        // 왼쪽: 위 = 방식 이름 + 추천 알약, 아래 = 주소/ID
        let tx = rect.left() + 44.0;
        let gap = if right_w > 0.0 { 12.0 } else { 0.0 };
        let left_max_w = (rx - right_w - gap - tx).max(60.0);
        let g_rec = v.rec.then(|| {
            painter.layout_no_wrap(tr("추천", "Recommended").to_string(), FontId::new(11.5, FontFamily::Proportional), dim(p.accent_text))
        });
        let pill_pad_x = 14.0;
        let rec_space = g_rec.as_ref().map_or(0.0, |g| g.size().x + pill_pad_x + 8.0);
        let title_max_w = (left_max_w - rec_space).max(30.0);
        let g_title = elided(painter, v.title, FontId::new(14.5, FontFamily::Proportional), dim(p.text), title_max_w);
        let title_y = rect.top() + 10.0;
        let title_w = g_title.size().x;
        let title_h = g_title.size().y;
        painter.galley(pos2(tx, title_y), g_title, p.text);
        if let Some(g) = g_rec {
            let pw = g.size().x + pill_pad_x;
            let ph = 20.0;
            let py = title_y + (title_h - ph) / 2.0;
            let pill = egui::Rect::from_min_size(pos2(tx + title_w + 8.0, py), vec2(pw, ph));
            painter.rect(
                pill,
                CornerRadius::same(10),
                dim(p.accent_soft),
                Stroke::new(1.0_f32, dim(p.accent).gamma_multiply(0.35)),
                StrokeKind::Inside,
            );
            painter.galley(pos2(pill.left() + pill_pad_x / 2.0, pill.center().y - g.size().y / 2.0), g, dim(p.accent_text));
        }
        let g_addr = elided(painter, v.addr, FontId::new(12.5, FontFamily::Proportional), dim(p.weak), left_max_w);
        painter.galley(pos2(tx, rect.top() + 33.0), g_addr, p.weak);
    }
    resp
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn measure_gate_checks_ttl_only_on_select_or_reshow() {
        let mut gate = MeasGate::default();
        let t0 = Instant::now();

        // 처음 보임 (측정 결과 없음) → 곧바로 재기 시작
        assert_eq!(gate.decide("a", true, None, false, t0), (true, MeasAct::Start));
        let done_a = t0 + Duration::from_secs(2);

        // 같은 컴퓨터가 계속 보이는 동안에는 2분(120초)이 훨씬 지나도 다시 재지 않는다
        assert_eq!(gate.decide("a", true, Some(done_a), false, t0 + Duration::from_secs(60)), (false, MeasAct::None));
        assert_eq!(gate.decide("a", true, Some(done_a), false, t0 + Duration::from_secs(180)), (false, MeasAct::None));
        assert_eq!(gate.decide("a", true, Some(done_a), false, t0 + Duration::from_secs(600)), (false, MeasAct::None));

        // 다른 컴퓨터로 잠깐 갔다가 2분 전에 돌아오면 잰 값을 그대로 쓴다
        let sw1 = t0 + Duration::from_secs(30);
        assert_eq!(gate.decide("b", true, Some(sw1), false, sw1), (true, MeasAct::None));
        let sw2 = t0 + Duration::from_secs(31);
        assert_eq!(gate.decide("a", true, Some(done_a), false, sw2), (true, MeasAct::None));

        // 다른 컴퓨터를 보다가 2분이 지난 뒤 다시 고르면 전환 지연(200ms) 후 다시 잰다
        let sw3 = t0 + Duration::from_secs(200);
        assert_eq!(gate.decide("b", true, Some(sw3), false, sw3), (true, MeasAct::None));
        let sw4 = t0 + Duration::from_secs(201);
        assert_eq!(gate.decide("a", true, Some(done_a), false, sw4), (true, MeasAct::Wait));
        assert_eq!(gate.decide("a", true, Some(done_a), false, sw4 + Duration::from_millis(250)), (false, MeasAct::Start));

        // 다른 탭이나 최소화(hide)에서 돌아올 때도: 2분 안이면 재사용, 2분 지났으면 다시 잰다
        let done_a2 = sw4 + Duration::from_secs(3);
        gate.hide();
        assert_eq!(gate.decide("a", true, Some(done_a2), false, done_a2 + Duration::from_secs(50)), (true, MeasAct::None));
        gate.hide();
        assert_eq!(gate.decide("a", true, Some(done_a2), false, done_a2 + Duration::from_secs(180)), (true, MeasAct::Start));

        // 계속 보이는 중에 네트워크가 바뀌어 캐시가 비워지면(cached_at = None) 바로 다시 잰다
        assert_eq!(gate.decide("a", true, None, false, done_a2 + Duration::from_secs(185)), (false, MeasAct::Start));
    }

    #[test]
    fn wake_button_visibility_and_subnet_conditions() {
        use viewer::store::Route;
        let wol = vec![WolEntry { mac: "02:AA:BB:CC:DD:01".into(), ip: "192.168.50.10".into(), prefix: 24, kind: "eth".into() }];
        let lan_url = "https://192.168.50.10:8443".to_string();
        let make_host = |wol: Vec<WolEntry>| HostEntry {
            id: "home".into(),
            url: lan_url.clone(),
            routes: vec![Route { url: lan_url.clone(), ..Default::default() }],
            pin: "ab".repeat(32),
            wol,
            ..Default::default()
        };
        let same_env = Env {
            relay_set: false,
            tailscale_up: false,
            lan: vec!["192.168.50.20".parse().unwrap()],
            lan_subnets: vec![("192.168.50.20".parse().unwrap(), 24)],
        };
        let other_env = Env {
            relay_set: false,
            tailscale_up: false,
            lan: vec!["192.168.99.20".parse().unwrap()],
            lan_subnets: vec![("192.168.99.20".parse().unwrap(), 24)],
        };
        let mut offline = HashMap::new();
        offline.insert(lan_url.clone(), Reach::NoAnswer);
        let mut online = HashMap::new();
        online.insert(lan_url.clone(), Reach::Ok(3, Some([0xab; 32])));
        let mut wrong_pc = HashMap::new();
        wrong_pc.insert(lan_url.clone(), Reach::Ok(3, Some([0xcd; 32])));

        // 자는 동안 깨울 수 없는 카드뿐 -> 숨김. 유선도 있으면 유선 쪽 네트워크만 본다
        let net = WolEntry { kind: "net".into(), ..wol[0].clone() };
        let eth = WolEntry { mac: "02:AA:BB:CC:DD:02".into(), ip: "192.168.99.10".into(), ..wol[0].clone() };
        assert_eq!(wake_button_state(&make_host(vec![net.clone()]), &same_env, true, None, false, &offline), WakeButton::Hidden);
        let both = make_host(vec![eth, net]);
        assert_eq!(wake_button_state(&both, &same_env, true, None, false, &offline), WakeButton::NotSameNetwork);
        assert_eq!(wake_button_state(&both, &other_env, true, None, false, &offline), WakeButton::Ready);
        // MAC 없음 -> 숨김
        assert_eq!(wake_button_state(&make_host(Vec::new()), &same_env, true, None, false, &offline), WakeButton::Hidden);
        // 확인 전 / 측정 중 -> 숨김
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, false, None, false, &offline), WakeButton::Hidden);
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, true, None, true, &offline), WakeButton::Hidden);
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, true, None, false, &HashMap::new()), WakeButton::Hidden);
        // 응답 중 -> 숨김 (Reach 또는 Meas)
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, true, None, false, &online), WakeButton::Hidden);
        let mut meas_ok = HashMap::new();
        meas_ok.insert(Method { url: lan_url.clone(), relay_only: false }, Meas::Ok { median_ms: 2, jitter_ms: 1, min_ms: 2, max_ms: 3, fp: Some([0xab; 32]) });
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, true, Some(&meas_ok), false, &offline), WakeButton::Hidden);
        // 응답 안 함 + 같은 네트워크 -> 활성 단추
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, true, None, false, &offline), WakeButton::Ready);
        // 같은 주소에 다른 PC 인증서가 응답함 -> 대상 PC는 꺼진 것으로 본다
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, true, None, false, &wrong_pc), WakeButton::Ready);
        // 응답 안 함 + 다른 네트워크 -> 흐리게(NotSameNetwork)
        assert_eq!(wake_button_state(&make_host(wol.clone()), &other_env, true, None, false, &offline), WakeButton::NotSameNetwork);
        // 릴레이 전용 항목도 측정 결과 NoAnswer면 표시, NoDirect(켜져 있음)면 숨김
        let mut meas_nd = HashMap::new();
        meas_nd.insert(Method { url: lan_url.clone(), relay_only: false }, Meas::NoDirect);
        assert_eq!(wake_button_state(&make_host(wol.clone()), &same_env, true, Some(&meas_nd), false, &offline), WakeButton::Hidden);
        let mut meas_na = HashMap::new();
        meas_na.insert(Method { url: lan_url.clone(), relay_only: false }, Meas::NoAnswer);
        assert_eq!(wake_button_state(&make_host(wol), &same_env, true, Some(&meas_na), false, &HashMap::new()), WakeButton::Ready);
    }

    #[test]
    fn wake_flow_success_timeout_cancel_and_loopback_packet() {
        use std::net::{Ipv4Addr, TcpListener, UdpSocket};
        let mac = host::wol::Mac::parse("02:AA:BB:CC:DD:01").unwrap();

        // 1. 주기적 재전송(중간 실패 무시) + 127.0.0.1 매직 패킷 102B 수신 + TCP 응답 성공
        let recv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        recv.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let udp_port = recv.local_addr().unwrap().port();
        let tcp_opt: std::sync::Arc<std::sync::Mutex<Option<TcpListener>>> = Default::default();
        let sends = std::sync::atomic::AtomicUsize::new(0);
        let cancel = AtomicBool::new(false);
        let out = run_wake_loop(
            &cancel,
            Duration::from_secs(5),
            Duration::from_millis(10),
            Duration::from_millis(25),
            || {
                let n = sends.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 2 {
                    return Err("transient".into());
                }
                let target = host::wol::SendTarget { bind_ip: Ipv4Addr::LOCALHOST, dest_ip: Ipv4Addr::LOCALHOST };
                host::wol::send_magic_to(mac, &[target], &[udp_port], 1, Duration::ZERO, Lang::Ko).map(|_| ())
            },
            || {
                if sends.load(Ordering::Relaxed) >= 3 {
                    *tcp_opt.lock().unwrap() = Some(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
                }
                let port = tcp_opt.lock().unwrap().as_ref().map(|l| l.local_addr().unwrap().port())?;
                let url = format!("http://127.0.0.1:{port}");
                let r = routes::tcp_probe(&url);
                matches!(r, Reach::Ok(..)).then_some((url, Some(r)))
            },
        );
        assert_eq!(sends.load(Ordering::Relaxed), 3);
        for _ in 0..2 {
            let mut buf = [0u8; 128];
            let (n, _) = recv.recv_from(&mut buf).unwrap();
            assert_eq!(n, host::wol::MAGIC_PACKET_LEN);
            assert_eq!(&buf[..n], &mac.magic_packet());
        }
        assert!(matches!(out, WakeOutcome::Woke { reach: Some(Reach::Ok(..)), .. }), "{out:?}");

        // 2. 첫 전송이 실패하면 바로 실패로 끝난다
        let mut f_sends = 0usize;
        let mut f_polls = 0usize;
        let f_out = run_wake_loop(
            &cancel,
            Duration::from_secs(1),
            Duration::from_millis(10),
            Duration::from_millis(10),
            || {
                f_sends += 1;
                Err("first fail".into())
            },
            || {
                f_polls += 1;
                None
            },
        );
        assert_eq!(f_out, WakeOutcome::Failed("first fail".into()));
        assert_eq!((f_sends, f_polls), (1, 0));

        // 3. 시간 지남 (기다리는 동안 여러 번 다시 보낸다)
        let mut t_sends = 0usize;
        let t_out = run_wake_loop(
            &cancel,
            Duration::from_millis(200),
            Duration::from_millis(10),
            Duration::from_millis(30),
            || {
                t_sends += 1;
                Ok(())
            },
            || None,
        );
        assert_eq!(t_out, WakeOutcome::Timeout(String::new()));
        assert!(t_sends >= 2, "expected resend before timeout, got {t_sends}");

        // 4a. 확인 중 취소되면 resend_gap이 지났어도 더 보내지 않는다
        let cancel_mid = AtomicBool::new(false);
        let mut c_sends = 0usize;
        let c_out = run_wake_loop(
            &cancel_mid,
            Duration::from_secs(5),
            Duration::from_millis(30),
            Duration::from_millis(10),
            || {
                c_sends += 1;
                Ok(())
            },
            || {
                cancel_mid.store(true, Ordering::Relaxed);
                None
            },
        );
        assert_eq!(c_out, WakeOutcome::Cancelled);
        assert_eq!(c_sends, 1);

        // 4b. 대기 중 취소
        let cancel2 = Arc::new(AtomicBool::new(false));
        let c_bg = cancel2.clone();
        let mut c2_sends = 0usize;
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            c_bg.store(true, Ordering::Relaxed);
        });
        let c2_out = run_wake_loop(
            &cancel2,
            Duration::from_secs(5),
            Duration::from_millis(500),
            Duration::from_millis(10),
            || {
                c2_sends += 1;
                Ok(())
            },
            || None,
        );
        t.join().unwrap();
        assert_eq!(c2_out, WakeOutcome::Cancelled);
        assert_eq!(c2_sends, 1);
    }

    #[test]
    fn wake_woke_clears_when_offline_and_keeps_relay_only_wake() {
        use viewer::store::Route;
        let lan_url = "https://192.168.50.10:8443".to_string();
        let relay_url = "relay://123456789".to_string();
        let h = HostEntry {
            id: "home".into(),
            url: lan_url.clone(),
            routes: vec![
                Route { url: lan_url.clone(), ..Default::default() },
                Route { url: relay_url.clone(), ..Default::default() },
            ],
            pin: "ab".repeat(32),
            wol: vec![WolEntry { mac: "02:AA:BB:CC:DD:01".into(), ip: "192.168.50.10".into(), prefix: 24, kind: "eth".into() }],
            ..Default::default()
        };
        let env = Env {
            relay_set: true,
            tailscale_up: false,
            lan: vec!["192.168.50.20".parse().unwrap()],
            lan_subnets: vec![("192.168.50.20".parse().unwrap(), 24)],
        };
        let mut reach_off = HashMap::new();
        reach_off.insert(lan_url.clone(), Reach::NoAnswer);
        let mut reach_on = HashMap::new();
        reach_on.insert(lan_url.clone(), Reach::Ok(3, Some([0xab; 32])));

        // 1. 직접 주소로 깨운 경우: 이전 확인(seq <= after_reach_seq)과 온라인 응답은 유지하고, 새 NoAnswer가 오면 치운다
        let mut direct_phase = WakePhase::Woke { via_relay: false, after_reach_seq: 5 };
        assert!(!update_woke_on_reach(&mut direct_phase, &h, &reach_off, 5));
        assert!(!update_woke_on_reach(&mut direct_phase, &h, &reach_on, 6));
        assert!(update_woke_on_reach(&mut direct_phase, &h, &reach_off, 7));
        assert_eq!(wake_button_state(&h, &env, true, None, false, &reach_off), WakeButton::Ready);

        // 지연 측정에서 응답 없음으로 끝나도 안내를 치운다
        let mut meas_off = HashMap::new();
        meas_off.insert(Method { url: lan_url.clone(), relay_only: false }, Meas::NoAnswer);
        assert!(update_woke_on_meas(&mut direct_phase, &h, &meas_off, &reach_off));
        assert_eq!(wake_button_state(&h, &env, true, Some(&meas_off), false, &reach_off), WakeButton::Ready);

        // 2. 중계로만 깨어난 경우(직접 주소는 아직 NoAnswer): 직접 주소 확인만으로 안내가 사라지지 않는다
        let mut relay_phase = WakePhase::Woke { via_relay: true, after_reach_seq: 5 };
        assert!(!update_woke_on_reach(&mut relay_phase, &h, &reach_off, 6));
        assert!(!update_woke_on_meas(&mut relay_phase, &h, &meas_off, &reach_off));

        let mut meas_relay_ok = meas_off.clone();
        meas_relay_ok.insert(
            Method { url: relay_url.clone(), relay_only: false },
            Meas::Ok { median_ms: 40, jitter_ms: 2, min_ms: 38, max_ms: 42, fp: Some([0xab; 32]) },
        );
        assert!(!update_woke_on_meas(&mut relay_phase, &h, &meas_relay_ok, &reach_off));

        // 중계 측정까지 NoAnswer면(다시 잠든 경우) 안내를 치우고 단추로 돌아간다
        let mut meas_both_off = meas_off;
        meas_both_off.insert(Method { url: relay_url, relay_only: false }, Meas::NoAnswer);
        assert!(update_woke_on_meas(&mut relay_phase, &h, &meas_both_off, &reach_off));
        assert_eq!(wake_button_state(&h, &env, true, Some(&meas_both_off), false, &reach_off), WakeButton::Ready);

        // 중계로 깨어난 뒤 직접 주소가 나중에 응답하면 이후 직접 주소 NoAnswer에서도 치운다
        assert!(!update_woke_on_reach(&mut relay_phase, &h, &reach_on, 6));
        assert!(update_woke_on_reach(&mut relay_phase, &h, &reach_off, 7));
    }

    /// 바쁜 PC에서도 이 안에는 되어야 한다
    const SOON: Duration = Duration::from_secs(40);
    const RELAY_B: &str = "relay://123456789";

    fn wol(tail: u8) -> WolEntry {
        WolEntry { mac: format!("02:AA:BB:CC:DD:{tail:02X}"), ip: format!("192.168.77.{tail}"), prefix: 24, kind: "eth".into() }
    }

    /// 192.168.77.x에 있고 로그인해 둔 PC. 지문은 tail을 되풀이한 것
    fn pc(id: &str, tail: u8, url: &str) -> HostEntry {
        HostEntry {
            id: id.into(),
            name: format!("PC-{id}"),
            routes: vec![viewer::store::Route { url: url.into(), ..Default::default() }],
            token: "token".into(),
            pin: format!("{tail:02x}").repeat(32),
            wol: vec![wol(tail)],
            wake: true,
            ..Default::default()
        }
    }

    /// 이 PC의 물리 카드가 이 주소일 때의 환경
    fn at(ip: [u8; 4]) -> Env {
        Env { lan_subnets: vec![(ip.into(), 24)], ..Default::default() }
    }

    fn asker(a: &HostEntry, others: &[HostEntry], direct: &[&HostEntry]) -> helper::Asker {
        let up = |h: &&HostEntry| (h.routes[0].url.clone(), Reach::Ok(3, Some([h.wol[0].ip.rsplit('.').next().unwrap().parse().unwrap(); 32])));
        let mut relay = helper::RelayCheck::default();
        relay.set_relay("x");
        let hosts: Vec<_> = others.iter().chain([a]).cloned().collect();
        helper::Asker::new(&hosts, a, &direct.iter().map(up).collect(), &relay)
    }

    /// 흉내 내어 깨운 결과와 있었던 일들
    struct Ran {
        out: WakeOutcome,
        /// 이 PC에서 보냄 "lan", 중계로 찾아봄 "look", 부탁한 PC의 이름
        did: Vec<String>,
        /// 화면에 나온 보내는 PC들
        shown: Vec<String>,
    }

    /// waker에게 부탁해야만 깨어나는 PC를 깨운다. deny: 부탁을 거절하는 PC
    fn act(asker: helper::Asker, lan: Option<Result<(), String>>, waker: &str, deny: &[(&str, viewer::wake::AskError)], limit: Duration) -> Ran {
        let (did, shown, on) = (Mutex::new(vec![]), Mutex::new(vec![]), AtomicBool::new(false));
        let add = |s: &str| did.lock().unwrap().push(s.to_string());
        let send = || {
            add("lan");
            lan.clone().unwrap()
        };
        let steps = WakeSteps {
            lan: lan.is_some().then_some(&send),
            ask: &|b, _| {
                add(&b.name);
                on.fetch_or(b.name == waker, Ordering::Relaxed);
                deny.iter().find(|d| d.0 == b.name).map_or(Ok(()), |d| Err(d.1))
            },
            look: &|url, _| {
                add("look");
                (url == RELAY_B).then_some([20; 32])
            },
            // 보내는 PC가 화면에 나온 다음에 깨어난 것으로 한다
            probe: &|_| (on.load(Ordering::Relaxed) && !shown.lock().unwrap().is_empty()).then(|| (String::new(), None)),
        };
        let t = WakeTimes { limit, poll: Duration::from_millis(10), resend: Duration::from_millis(100) };
        let out = wake_job(asker, &steps, t, &AtomicBool::new(false), Lang::Ko, |s| shown.lock().unwrap().push(s));
        Ran { out, did: did.into_inner().unwrap(), shown: shown.into_inner().unwrap() }
    }

    const AWAKE: fn() -> WakeOutcome = || WakeOutcome::Woke { url: String::new(), reach: None };

    /// 카페의 주소대가 집과 같음: 이 PC에서 먼저 보내 보고, 답이 없으면 집에 켜져 있는 PC에 부탁한다
    #[test]
    fn same_address_range_away_from_home_asks_another_pc() {
        let (a, b) = (pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, RELAY_B));
        let off = HashMap::from([(a.routes[0].url.clone(), Reach::NoAnswer)]);
        assert_eq!(wake_button_state(&a, &at([192, 168, 77, 5]), true, None, false, &off), WakeButton::Ready);
        let r = act(asker(&a, &[b], &[]), Some(Ok(())), "PC-b", &[], SOON);
        assert_eq!(r.out, AWAKE());
        let first = |s: &str| r.did.iter().position(|d| d == s).unwrap();
        // 누르자마자는 이 PC에서만, 다시 보낼 때부터 중계로 한 번 찾아서 부탁한다
        assert_eq!(r.did[..2], ["lan", "lan"], "{:?}", r.did);
        assert!(first("look") < first("PC-b"), "{:?}", r.did);
        assert_eq!(r.did.iter().filter(|d| *d == "look").count(), 1);
        assert_eq!(r.shown[0], "이 PC, PC-b");
    }

    /// 집에서 바로 깨어나면 다른 PC는 찾지도 부탁하지도 않고, 화면에도 나오지 않는다
    #[test]
    fn at_home_nobody_else_is_asked_when_the_first_signal_works() {
        let (a, b) = (pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, "https://192.168.77.20:8443"));
        let steps = WakeSteps {
            lan: Some(&|| Ok(())),
            ask: &|_, _| panic!("부탁함"),
            look: &|_, _| panic!("찾아봄"),
            probe: &|_| Some((String::new(), None)),
        };
        let t = WakeTimes { limit: SOON, poll: Duration::from_millis(10), resend: SOON };
        let asker = asker(&a, &[b.clone()], &[&b]);
        assert_eq!(wake_job(asker, &steps, t, &AtomicBool::new(false), Lang::Ko, |s| panic!("{s}")), AWAKE());
    }

    /// 물리 카드가 없고 VPN만 있음, 또는 이 PC에서 보내지 못함: 바로 부탁한다
    #[test]
    fn without_a_card_another_pc_is_asked_at_once() {
        let (a, b) = (pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, RELAY_B));
        let off = HashMap::from([(a.routes[0].url.clone(), Reach::NoAnswer)]);
        let vpn = Env { lan: vec![[192, 168, 77, 5].into()], ..Default::default() };
        assert_eq!(wake_button_state(&a, &vpn, true, None, false, &off), WakeButton::NotSameNetwork);
        let no_card = || Some(Err("카드 없음".to_string()));
        for lan in [None, no_card()] {
            let r = act(asker(&a, &[b.clone()], &[]), lan.clone(), "PC-b", &[], SOON);
            assert_eq!(r.out, AWAKE());
            let want: &[&str] = if lan.is_some() { &["lan", "look", "PC-b"] } else { &["look", "PC-b"] };
            assert_eq!((&r.did[..want.len()], &r.shown[0]), (&want.iter().map(|s| s.to_string()).collect::<Vec<_>>()[..], &"PC-b".to_string()));
        }
        // 부탁할 PC가 없으면 이 PC에서 보내지 못한 까닭을, 로그인만 하면 되는 PC가 있으면 그것을 알린다
        let r = act(asker(&a, &[], &[]), no_card(), "", &[], SOON);
        assert_eq!((r.out, r.did), (WakeOutcome::Failed("카드 없음".into()), vec!["lan".to_string()]));
        let out = HostEntry { token: String::new(), ..b.clone() };
        let r = act(asker(&a, &[out], &[]), no_card(), "", &[], SOON);
        assert_eq!(r.out, WakeOutcome::Failed(helper::Why::Login("PC-b".into()).text(Lang::Ko)));
    }

    /// 같은 주소대를 쓰는 다른 집의 PC가 먼저 부탁받아도, 다음 차례에는 맞는 집의 PC로 넘어간다
    #[test]
    fn a_pc_in_the_wrong_home_does_not_keep_the_right_one_from_being_asked() {
        let (a, b) = (pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, RELAY_B));
        let c = HostEntry { last: 9, ..pc("c", 30, "https://100.101.102.103:8443") };
        for lan in [None, Some(Ok(()))] {
            let r = act(asker(&a, &[b.clone(), c.clone()], &[&c]), lan, "PC-b", &[], SOON);
            assert_eq!(r.out, AWAKE());
            let mut asked: Vec<_> = r.did.iter().filter(|d| d.starts_with("PC")).collect();
            asked.dedup();
            assert_eq!(asked[..2], ["PC-c", "PC-b"]);
        }
    }

    /// 누르기 직전에 중계로 본 PC는 또 보지 않는다. 답이 늦는 PC가 있어도 이미 되는 PC에는 제때 다시 부탁한다
    #[test]
    fn what_was_just_seen_is_kept_and_a_slow_pc_holds_nobody_up() {
        let [no, slow] = ["relay://333333333", "relay://444444444"];
        let hosts = [pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, RELAY_B), pc("c", 30, no), pc("d", 40, slow)];
        let mut seen = helper::RelayCheck::default();
        seen.set_relay("x");
        seen.done(seen.seq(), RELAY_B.into(), Some([20; 32]), Instant::now());
        seen.done(seen.seq(), no.into(), None, Instant::now());
        let (asked, looked) = (Mutex::new(vec![]), Mutex::new(vec![]));
        let steps = WakeSteps {
            lan: None,
            ask: &|b, _| {
                asked.lock().unwrap().push(b.name.clone());
                Ok(())
            },
            look: &|url, stop| {
                looked.lock().unwrap().push(url.to_string());
                // 그만두게 할 때까지 답이 없다
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                None
            },
            probe: &|_| (asked.lock().unwrap().len() >= 4).then(|| (String::new(), None)),
        };
        let t = WakeTimes { limit: SOON, poll: Duration::from_millis(10), resend: Duration::from_millis(100) };
        let asker = helper::Asker::new(&hosts, &hosts[0], &HashMap::new(), &seen);
        let out = wake_job(asker, &steps, t, &AtomicBool::new(false), Lang::Ko, |_| {});
        assert_eq!(*looked.lock().unwrap(), [slow]);
        assert_eq!(out, AWAKE());
        assert!(asked.lock().unwrap().iter().all(|b| b == "PC-b"));
    }

    /// 중계로 찾는 PC들은 나머지를 기다리지 않고 찾는 대로 부탁받는다
    #[test]
    fn pcs_are_asked_as_soon_as_they_are_found() {
        use viewer::wake::AskError;
        let slow = "relay://444444444";
        let (a, b, d) = (pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, RELAY_B), pc("d", 40, slow));
        let c = pc("c", 30, "https://100.101.102.103:8443");
        // 아는 PC(C)가 되는지에 따라 부탁받은 PC들과 화면에 나온 이름
        let run = |c_ok: bool, b_ok: bool| {
            let (asked, shown) = (Mutex::new(vec![]), Mutex::new(vec![]));
            let count = |name: &str| asked.lock().unwrap().iter().filter(|n| *n == name).count();
            let steps = WakeSteps {
                lan: None,
                ask: &|b, _| {
                    asked.lock().unwrap().push(b.name.clone());
                    let ok = if b.name == "PC-c" { c_ok } else { b_ok };
                    if ok { Ok(()) } else { Err(AskError::Login) }
                },
                look: &|url, stop| {
                    // D는 끝까지 답이 없고, B는 아는 PC가 되면 몇 번 부탁한 다음에야 찾는다
                    while !stop.load(Ordering::Relaxed) && (url == slow || (c_ok && count("PC-c") < 3)) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    (url == RELAY_B).then_some([20; 32])
                },
                probe: &|_| {
                    let shown = || shown.lock().unwrap().iter().any(|s: &String| s == "PC-b");
                    let done = if b_ok { shown() } else { count("PC-b") > 0 && count("PC-c") >= 5 };
                    done.then(|| (String::new(), None))
                },
            };
            let t = WakeTimes { limit: SOON, poll: Duration::from_millis(10), resend: Duration::from_millis(100) };
            let asker = asker(&a, &[b.clone(), c.clone(), d.clone()], &[&c]);
            let out = wake_job(asker, &steps, t, &AtomicBool::new(false), Lang::Ko, |s| shown.lock().unwrap().push(s));
            assert_eq!(out, AWAKE());
            (asked.into_inner().unwrap(), shown.into_inner().unwrap())
        };
        let (asked, shown) = run(false, true);
        assert_eq!((&asked[..2], &shown[0]), (&["PC-c".to_string(), "PC-b".into()][..], &"PC-b".to_string()));
        assert!(run(true, true).1.contains(&"PC-b".to_string()));
        // 새로 찾은 PC가 보내지 못해도, 앞서 보낸 PC의 이름은 그대로다
        assert_eq!(run(true, false).1, ["PC-c"]);
    }

    /// 60초가 지났을 때: 다른 PC에 한 번도 부탁하지 못했으면 그 까닭도 알린다
    #[test]
    fn timeout_tells_why_nobody_else_could_help() {
        use viewer::wake::AskError;
        let (a, b) = (pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, "https://100.101.102.103:8443"));
        let limit = Duration::from_millis(800);
        let r = act(asker(&a, &[b.clone()], &[&b]), Some(Ok(())), "", &[("PC-b", AskError::Login)], limit);
        assert!(matches!(&r.out, WakeOutcome::Timeout(e) if e.contains("PC-b")), "{:?}", r.out);
        assert!(r.shown.is_empty(), "보내지 않은 PC가 보낸다고 나옴: {:?}", r.shown);
        let r = act(asker(&a, &[b.clone()], &[&b]), Some(Ok(())), "", &[], limit);
        assert_eq!((r.out, r.shown), (WakeOutcome::Timeout(String::new()), vec!["이 PC, PC-b".to_string()]));
        let r = act(asker(&a, &[], &[]), Some(Ok(())), "", &[], limit);
        assert_eq!((r.out, r.shown), (WakeOutcome::Timeout(String::new()), vec![]));
    }

    /// 받아 주기만 하고 답하지 않는 주소들: 부탁 하나에 15초, 확인 하나에 10초가 걸린다. 그래도 정해진 시간에 끝난다
    #[test]
    fn silent_pcs_do_not_stretch_the_time_limit() {
        let silent = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listeners: Vec<_> = (0..5).map(|_| silent()).collect();
        let url = |l: &std::net::TcpListener| format!("https://{}", l.local_addr().unwrap());
        let a = pc("a", 10, &url(&listeners[0]));
        let helpers: Vec<_> = (1..5).map(|i| pc(&format!("h{i}"), 20 + i as u8, &url(&listeners[i]))).collect();
        let target = WakeTarget { urls: vec![a.routes[0].url.clone()], pin: a.pin.clone(), relay: String::new() };
        let run = |limit: u64, lan: Option<&dyn Fn() -> Result<(), String>>, cancel: &AtomicBool| {
            let t = WakeTimes { limit: Duration::from_secs(limit), poll: Duration::from_millis(50), resend: Duration::from_millis(200) };
            let t0 = Instant::now();
            let out = wake(&target, lan, asker(&a, &helpers, &helpers.iter().collect::<Vec<_>>()), t, cancel, Lang::Ko, |_| {});
            assert!(t0.elapsed() < Duration::from_secs(8), "늦게 끝남: {:?}", t0.elapsed());
            out
        };
        let go = AtomicBool::new(false);
        assert!(matches!(run(1, None, &go), WakeOutcome::Failed(e) if e.contains("PC-h1")));
        assert!(matches!(run(1, Some(&|| Ok(())), &go), WakeOutcome::Timeout(_)));
        // 다른 PC의 답을 기다리는 도중에 취소해도 바로 끝난다
        let cancel = AtomicBool::new(false);
        let press = || {
            cancel.store(true, Ordering::Relaxed);
            Err(String::new())
        };
        assert_eq!(run(60, Some(&press), &cancel), WakeOutcome::Cancelled);
    }

    /// 최신 대기 모드로 자는 노트북: 접속은 Windows가 받아 주지만 들락은 멈춰 있어 답하지 않는다. 켜진 PC로 보지 않는다
    #[test]
    fn a_pc_that_accepts_but_never_answers_is_not_on() {
        let asleep = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = pc("a", 10, &format!("https://{}", asleep.local_addr().unwrap()));
        let urls = vec![a.routes[0].url.clone()];
        std::thread::scope(|s| {
            // 깨우는 동안의 확인: 깨어났다고 하지 않는다
            s.spawn(|| assert_eq!(probe_wake_host(&urls, &a.pin, "", &AtomicBool::new(false)), None));
            // 15초마다 하는 확인: 지연 측정과 말이 같아야 단추가 나왔다 숨었다 하지 않는다
            let reach: HashMap<_, _> = routes::check(urls.clone(), false).1.into_iter().collect();
            assert_eq!(wake_button_state(&a, &at([192, 168, 77, 5]), true, None, false, &reach), WakeButton::Ready, "{reach:?}");
            assert!(!host_online(&a, None, &reach));
        });
    }

    /// 받기만 하고 답하지 않는 중계 서버: 연결은 보는 쪽이 그만둘 때 닫힌다. (설정에 쓸 글, 열리고 닫힌 수가 이렇게 되기를 기다리기)
    fn silent_relay() -> (String, impl Fn(&str, usize, usize)) {
        use std::io::Read;
        use std::sync::atomic::AtomicUsize;
        let relay = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = format!("{}#{}", relay.local_addr().unwrap(), relay::proto::new_key());
        let count = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let c = count.clone();
        std::thread::spawn(move || {
            for mut s in relay.incoming().flatten() {
                c.0.fetch_add(1, Ordering::Relaxed);
                let c = c.clone();
                std::thread::spawn(move || {
                    let _ = s.read_to_end(&mut Vec::new());
                    c.1.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        let until = move |what: &str, opened: usize, closed: usize| {
            let end = Instant::now() + SOON;
            while (count.0.load(Ordering::Relaxed), count.1.load(Ordering::Relaxed)) != (opened, closed) {
                assert!(Instant::now() < end, "{what}: {opened}번 열리고 {closed}번 닫혀야 하는데 {count:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        (cfg, until)
    }

    /// 밖에서 이 PC들이 저장된 진짜 메인 창. 모두 꺼져 있고, 지연도 이미 재 보았다. 첫 번째가 골라져 있다
    pub(in crate::mainwin) fn main_with(ctx: &egui::Context, hosts: Vec<HostEntry>, relay: String) -> Main {
        let mut main = Main::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        // 저장된 설정을 다시 읽거나, 네트워크와 이 PC의 호스트를 보지 않게 한다
        let later = Instant::now() + Duration::from_secs(3600);
        (main.store_at, main.status_at, main.net_busy, main.reach_busy) = (later, later, true, true);
        main.sel = Some(hosts[0].id.clone());
        main.store = store::Store { hosts, ..Default::default() };
        main.store.viewer.relay = relay;
        let env = at([10, 0, 0, 5]);
        for h in &main.store.hosts {
            main.reach.insert(h.routes[0].url.clone(), Reach::NoAnswer);
            let hm = HostMeas {
                at: later,
                net: env.net_sig(),
                relay: main.store.viewer.relay.clone(),
                methods: h.methods(),
                res: h.methods().into_iter().map(|m| (m, Meas::NoAnswer)).collect(),
                pending: HashSet::new(),
                seq: 0,
                cancel: Default::default(),
            };
            main.meas.insert(h.id.clone(), hm);
        }
        (main.net_sig, main.env) = (Some(env.net_sig()), Some(env));
        main
    }

    /// 화면 없이 한 번 그린다 → 그려진 글과 그 자리
    pub(in crate::mainwin) fn draw_once(main: &mut Main, ctx: &egui::Context, minimized: bool, events: Vec<egui::Event>) -> Vec<(String, egui::Pos2)> {
        fn texts(s: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| texts(s, out)),
                egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos)),
                _ => {}
            }
        }
        // (설정 탭은 길어서 다 보이게 크게 그린다)
        let size = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, if main.tab == Tab::Settings { 3000.0 } else { 800.0 }));
        let mut input = egui::RawInput { screen_rect: Some(size), events, ..Default::default() };
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().minimized = Some(minimized);
        let mut frame = eframe::Frame::_new_kittest();
        let mut out = Vec::new();
        ctx.run(input, |ctx| eframe::App::update(main, ctx, &mut frame)).shapes.iter().for_each(|s| texts(&s.shape, &mut out));
        out
    }

    /// 그려진 글 가운데 이것을 누른다 → 그다음에 그려진 글들
    pub(in crate::mainwin) fn click(main: &mut Main, ctx: &egui::Context, text: &str) -> Vec<(String, egui::Pos2)> {
        let all = draw_once(main, ctx, false, vec![]);
        let pos = all.iter().find(|(s, _)| s == text).unwrap_or_else(|| panic!("{text}이(가) 없음: {all:?}")).1 + vec2(3.0, 3.0);
        let press = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        for e in [egui::Event::PointerMoved(pos), press(true), press(false), egui::Event::PointerGone] {
            draw_once(main, ctx, false, vec![e]);
        }
        draw_once(main, ctx, false, vec![])
    }

    /// 지금 안 되는 방식은 한 줄로 접고 누르면 까닭과 함께 나온다. 되는 방식이 없으면 접지 않는다
    #[test]
    fn ways_that_do_not_work_now_are_folded_into_one_line() {
        use viewer::store::Route;
        let ctx = egui::Context::default();
        let (lan, away) = ("https://10.0.0.7:8443", "https://192.168.78.10:8443");
        let mut h = pc("a", 10, lan);
        h.routes = [lan, away, RELAY_B].map(|u| Route { url: u.into(), public: u == lan, ..Default::default() }).to_vec();
        let mut main = main_with(&ctx, vec![h.clone()], "relay".into());
        // 이 기기는 10.0.0.5
        let env = Env { relay_set: true, lan: vec![[10, 0, 0, 5].into()], ..at([10, 0, 0, 5]) };
        main.meas.get_mut("a").unwrap().net = env.net_sig();
        (main.net_sig, main.env) = (Some(env.net_sig()), Some(env));
        main.reach.insert(away.into(), Reach::NoAnswer);
        let set = |main: &mut Main, url: &str, ms: Meas| {
            let hm = main.meas.get_mut("a").unwrap();
            hm.res.iter_mut().filter(|(m, _)| m.url == url).for_each(|(_, v)| *v = ms);
        };
        let ok = |fp| Meas::Ok { median_ms: 20, jitter_ms: 1, min_ms: 20, max_ms: 21, fp };
        let line = |n: u32| match (ko(), n) {
            (true, _) => format!("지금 안 되는 방식 {n}개"),
            (false, 1) => "1 way not working right now".to_string(),
            _ => format!("{n} ways not working right now"),
        };
        let shown = |t: &[(String, egui::Pos2)], what: &str| t.iter().any(|(s, _)| s.contains(what));
        let why = tr("공용 네트워크라 막혔을 수 있음", "may be blocked (public network)");
        let folds = |t: &[(String, egui::Pos2)]| shown(t, tr("지금 안 되는 방식", "not working right now"));

        // 하나도 안 되면 모두 까닭과 함께 보인다
        let t = draw_once(&mut main, &ctx, false, vec![]);
        assert!(!folds(&t) && shown(&t, "10.0.0.7") && shown(&t, "192.168.78.10") && shown(&t, why), "{t:?}");

        // 중계로는 된다 → 나머지 둘은 한 줄로
        set(&mut main, RELAY_B, ok(None));
        let t = draw_once(&mut main, &ctx, false, vec![]);
        assert!(shown(&t, &line(2)) && !shown(&t, "10.0.0.7") && !shown(&t, "192.168.78.10") && !shown(&t, why), "{t:?}");
        let t = click(&mut main, &ctx, &line(2));
        assert!(shown(&t, &line(2)) && shown(&t, "10.0.0.7") && shown(&t, "192.168.78.10") && shown(&t, why), "{t:?}");
        let t = click(&mut main, &ctx, &line(2));
        assert!(shown(&t, &line(2)) && !shown(&t, "10.0.0.7"), "{t:?}");

        // 다시 재는 동안에는 접은 대로 둔다
        let hm = main.meas.get_mut("a").unwrap();
        let res = std::mem::take(&mut hm.res);
        hm.pending = h.methods().into_iter().collect();
        let reach = std::mem::take(&mut main.reach);
        let t = draw_once(&mut main, &ctx, false, vec![]);
        assert!(folds(&t) && !shown(&t, "192.168.78.10"), "{t:?}");
        main.reach = reach;
        let hm = main.meas.get_mut("a").unwrap();
        (hm.res, hm.pending) = (res, HashSet::new());

        // 접힌 방식을 고르면 그것은 보인다
        main.pick.insert("a".into(), Method { url: lan.into(), relay_only: false });
        let t = draw_once(&mut main, &ctx, false, vec![]);
        assert!(shown(&t, &line(1)) && shown(&t, "10.0.0.7") && !shown(&t, "192.168.78.10"), "{t:?}");
        main.pick.clear();

        // 다른 인증서로 응답하는 주소는 연결하면 확인 창이 나오므로 접지 않는다. 응답하면 막혔다고 하지 않는다
        for fp in [Some([9; 32]), Some([10; 32])] {
            set(&mut main, lan, ok(fp));
            let t = draw_once(&mut main, &ctx, false, vec![]);
            assert!(shown(&t, &line(1)) && shown(&t, "10.0.0.7") && !shown(&t, why), "{t:?}");
        }
    }

    /// 꺼진 다른 PC로 바꿔 고름: 지연을 다 잰 다음에야 단추가 나오고(깜빡이지 않음), 중계로는 그때 한 번만 찾아본다
    #[test]
    fn switching_to_another_sleeping_pc_looks_over_the_relay_once() {
        // 붙자마자 끊는 주소: 재면 바로 답이 없다고 나온다
        let shut = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", shut.local_addr().unwrap());
        std::thread::spawn(move || shut.incoming().for_each(drop));
        let (cfg, until) = silent_relay();
        let ctx = egui::Context::default();
        let hosts = vec![HostEntry { last: 3, ..pc("a", 10, &url) }, HostEntry { last: 2, ..pc("c", 30, &url) }, pc("b", 20, RELAY_B)];
        let mut main = main_with(&ctx, hosts, cfg);
        let button = |t: &[(String, egui::Pos2)]| t.iter().any(|(s, _)| s == tr("PC 깨우기", "Wake PC"));
        assert!(button(&draw_once(&mut main, &ctx, false, vec![])));
        until("처음", 1, 0);
        for (n, (how, to)) in [("고름", "c"), ("방향키", "a"), ("마우스", "c")].into_iter().enumerate() {
            main.meas.remove(to);
            let mut events = Vec::new();
            match how {
                "고름" => main.sel = Some(to.into()),
                "방향키" => {
                    let modifiers = Default::default();
                    events.push(vec![egui::Event::Key { key: egui::Key::ArrowUp, physical_key: None, pressed: true, repeat: false, modifiers }]);
                }
                _ => {
                    let all = draw_once(&mut main, &ctx, false, vec![]);
                    let pos = all.iter().find(|(s, _)| *s == format!("PC-{to}")).unwrap().1 + vec2(3.0, 3.0);
                    let press = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
                    events = vec![vec![press(false)], vec![press(true)], vec![egui::Event::PointerMoved(pos)]];
                }
            }
            let end = Instant::now() + SOON;
            loop {
                let drawn = button(&draw_once(&mut main, &ctx, false, events.pop().unwrap_or_default()));
                if main.sel.as_deref() == Some(to) && drawn {
                    let done = main.meas.get(to).is_some_and(|m| m.pending.is_empty() && !m.res.is_empty());
                    assert!(done, "{how}: 재기 전이나 재는 중에 단추가 나옴");
                    break;
                }
                assert!(Instant::now() < end, "{how}: 단추가 나오지 않음");
                std::thread::sleep(Duration::from_millis(10));
            }
            until(how, n + 2, n + 1);
        }
    }

    /// 진짜 메인 창을 화면 없이 그리며, 중계로 찾아보는 연결이 언제 열리고 닫히는지 본다
    #[test]
    fn looking_over_the_relay_stops_when_it_is_not_needed() {
        let (cfg, until) = silent_relay();
        let ctx = egui::Context::default();
        let other = HostEntry { wol: vec![], ..pc("c", 30, "https://192.168.88.30:8443") };
        let mut main = main_with(&ctx, vec![pc("a", 10, "https://192.168.77.10:8443"), pc("b", 20, RELAY_B), other], cfg);
        // 몇 번 그린다 → 앞에서 시작한 확인을 그만두게 했는지
        let draw = |main: &mut Main, minimized: bool| {
            let before = main.relay_seen.cancel();
            for _ in 0..5 {
                draw_once(main, &ctx, minimized, vec![]);
            }
            before.load(Ordering::Relaxed)
        };
        draw(&mut main, false);
        until("고름", 1, 0);
        assert!(!draw(&mut main, false), "보고 있는 동안에는 그대로 둔다");
        assert!(draw(&mut main, true));
        until("최소화", 1, 1);
        draw(&mut main, false);
        until("창이 다시 나옴", 2, 1);
        main.sel = Some("c".into());
        assert!(draw(&mut main, false));
        until("다른 PC를 고름", 2, 2);
        main.sel = Some("a".into());
        draw(&mut main, false);
        until("다시 고름", 3, 2);
        main.tab = Tab::Settings;
        assert!(draw(&mut main, false));
        until("다른 탭", 3, 3);
        main.tab = Tab::Connect;
        for (n, phase) in [
            WakePhase::Waking { cancel: Default::default(), via: String::new() },
            WakePhase::Woke { via_relay: true, after_reach_seq: 0 },
        ]
        .into_iter()
        .enumerate()
        {
            draw(&mut main, false);
            until("깨우기 전", 4 + n, 3 + n);
            main.wake.insert("a".into(), WakeJob { seq: 0, phase });
            assert!(draw(&mut main, false));
            until("깨우는 중이거나 켜짐", 4 + n, 4 + n);
            main.wake.clear();
        }
        draw(&mut main, false);
        until("창을 닫기 전", 6, 5);
        let look = main.relay_seen.cancel();
        drop(main);
        assert!(look.load(Ordering::Relaxed));
        until("창을 닫음", 6, 6);
    }

    /// 밖에서: 목록에서 B를 찾아 진짜 호스트에 부탁하고, A가 신호를 받아 켜진 것을 안다. 신호는 127.0.0.1로만 나간다
    #[cfg(feature = "test-gpu")]
    #[test]
    fn another_pc_wakes_it_from_outside() {
        use std::net::{Ipv4Addr, TcpListener, UdpSocket};
        // 이 시험만 쓰는 주소 (받아 둔 포트를 그사이 다른 프로그램이 열면 꺼진 A가 켜진 것으로 보이거나 B 대신 답한다)
        let [_, x, y, z] = (std::process::id() / 4).to_be_bytes();
        let home = Ipv4Addr::new(127, x | 1, y, z);
        let free = || TcpListener::bind((home, 0)).unwrap().local_addr().unwrap().port();
        let off = |id: &str, tail, port: u16| HostEntry { pin: String::new(), ..pc(id, tail, &format!("http://{home}:{port}")) };

        // A들은 자기 신호를 받으면 켜진다
        let (udp, ports) = (UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(), [free(), free(), free()]);
        let udp_port = udp.local_addr().unwrap().port();
        let [a, a2, a3] = [off("a", 10, ports[0]), off("a2", 11, ports[1]), off("a3", 12, ports[2])];
        std::thread::spawn(move || {
            let (mut buf, mut on) = ([0; 128], [None, None, None]);
            while let Ok(n) = udp.recv(&mut buf) {
                assert!(buf[..n].ends_with(&[0x02, 0xAA, 0xBB, 0xCC, 0xDD, buf[n - 1]]));
                let i = buf[n - 1] as usize - 10;
                on[i].get_or_insert_with(|| TcpListener::bind((home, ports[i])).unwrap());
            }
        });

        // B: 같은 네트워크에 켜져 있는 진짜 호스트
        let hash = "scrypt$bXVsdGlfdmlldy10ZXN0IQ==$yjj2UrKTn/HH4q/ZQTx4zwhSkMt0vzC84GR8sjrdgjE=";
        let dir = std::env::temp_dir().join(format!("deullak-wake-{}", host::config::token(6)));
        std::fs::create_dir_all(&dir).unwrap();
        host::config::update(&dir, |m| drop(m.insert("password_hash".into(), hash.into()))).unwrap();
        let nic = host::addrs::WolAdapter {
            mac: host::wol::Mac::parse(&wol(20).mac).unwrap(),
            ip: [192, 168, 77, 20].into(),
            prefix: 24,
            kind: host::addrs::NicKind::Eth,
            name: String::new(),
        };
        host::testgpu::set(&[]);
        host::wake::net::set(vec![nic], udp_port);
        let port = free();
        let mut b = pc("b", 20, &format!("https://{home}:{port}"));
        b.token = host::auth::Auth::load(&dir, hash).issue("");
        let args = host::server::Args { data_dir: dir.clone(), port: Some(port), bind: Some(home.to_string()), no_tls: false, status: None };
        std::thread::spawn(move || tokio::runtime::Runtime::new().unwrap().block_on(host::server::run(args)));
        let mut reach: HashMap<_, _> = [&a, &a2].map(|a| (a.routes[0].url.clone(), Reach::NoAnswer)).into();
        let end = Instant::now() + SOON;
        let fp = loop {
            assert!(Instant::now() < end, "호스트가 열리지 않음");
            let r = routes::tcp_probe(&b.routes[0].url);
            reach.insert(b.routes[0].url.clone(), r);
            if let Reach::Ok(_, Some(fp)) = r {
                break fp;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        b.pin = fp.iter().map(|b| format!("{b:02x}")).collect();

        // 부탁한 결과, 화면에 나온 보내는 PC들, 로그인이 끝났다고 한 PC들
        let run = |a: &HostEntry, b: &HostEntry, lan: Option<&dyn Fn() -> Result<(), String>>| {
            let asker = helper::Asker::new(&[a.clone(), b.clone()], a, &reach, &Default::default());
            let target = WakeTarget { urls: vec![a.routes[0].url.clone()], pin: String::new(), relay: String::new() };
            let (shown, gone) = (Mutex::new(vec![]), Mutex::new(vec![]));
            let t = WakeTimes { resend: Duration::from_millis(500), ..WAKE_TIMES };
            let r = wake(&target, lan, asker, t, &AtomicBool::new(false), Lang::Ko, |n| match n {
                WakeNote::Senders(s) => shown.lock().unwrap().push(s),
                WakeNote::TokenGone(b) => gone.lock().unwrap().push(b.name.clone()),
            });
            (r, shown.into_inner().unwrap(), gone.into_inner().unwrap())
        };
        let woke = |r: &WakeOutcome, a: &HostEntry| matches!(r, WakeOutcome::Woke { url, .. } if *url == a.routes[0].url);
        let button = |a: &HostEntry, ip| wake_button_state(a, &at(ip), true, None, false, &reach);
        assert_eq!(button(&a, [10, 0, 0, 5]), WakeButton::NotSameNetwork);
        // 끝난 로그인: 바로 알리고, 저장된 것을 지우라고 한다
        let (r, shown, gone) = run(&a, &HostEntry { token: "old".into(), ..b.clone() }, None);
        assert!(matches!(&r, WakeOutcome::Failed(e) if e.contains("PC-b")), "{r:?}");
        assert_eq!((shown, gone), (vec![], vec!["PC-b".to_string()]));
        let (r, shown, gone) = run(&a, &b, None);
        assert!(woke(&r, &a), "{r:?}");
        assert_eq!((shown, gone), (vec!["PC-b".to_string()], vec![]));
        // 밖의 주소대가 집과 같음: 이 PC의 신호는 그곳에만 가고, 다시 보낼 때 B에 부탁한 것으로 켜진다
        assert_eq!(button(&a2, [192, 168, 77, 5]), WakeButton::Ready);
        let (r, shown, _) = run(&a2, &b, Some(&|| Ok(())));
        assert!(woke(&r, &a2), "{r:?}");
        assert_eq!(shown, ["이 PC, PC-b"]);

        // 원격 화면 창에서: 저장된 목록만 보고 B가 켜져 있는 것부터 스스로 알아낸다
        let view = |id: &str, b: &HostEntry| {
            let s = store::Store { hosts: vec![a3.clone(), b.clone()], ..Default::default() };
            let (shown, gone) = (Mutex::new(vec![]), Mutex::new(vec![]));
            let forget = |id: &str, token: &str| gone.lock().unwrap().push((id.to_string(), token.to_string()));
            let r = wake_saved(&s, id, WAKE_TIMES, &AtomicBool::new(false), Lang::Ko, &|n| shown.lock().unwrap().push(n), &forget);
            (r, shown.into_inner().unwrap(), gone.into_inner().unwrap())
        };
        let (r, shown, gone) = view("a3", &HostEntry { token: "old".into(), ..b.clone() });
        assert!(matches!(&r, viewer::Woken::Failed(e) if e.contains("PC-b")), "{r:?}");
        assert_eq!((shown, gone), (vec![], vec![("b".to_string(), "old".to_string())]));
        assert_eq!(view("a3", &b), (viewer::Woken::Woke, vec!["PC-b".to_string()], vec![]));
        assert_eq!(view("지운 PC", &b), (viewer::Woken::Cancelled, vec![], vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
