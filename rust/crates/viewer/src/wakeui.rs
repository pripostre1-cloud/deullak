//! 원격 화면 창의 ‘PC 깨우기’: 보던 PC가 응답하지 않아 다시 연결하는 동안에만, 저장된 깨우기 주소가 있으면 나온다.
//! 신호는 단추를 눌렀을 때만 보낸다. 깨우는 일은 들락 창의 것을 그대로 부른다 (Waker: app의 mainwin/connect.rs).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::lang::t as tr;

/// 끊기고 이만큼 지나도 다시 연결되지 않으면 단추를 보인다 (잠깐 끊긴 것은 대개 바로 이어진다)
const SHOW_AFTER: Duration = Duration::from_secs(3);
/// 켜졌다고 한 뒤 이만큼 지나도 이어지지 않으면 단추를 다시 보인다
const WOKE_FOR: Duration = Duration::from_secs(20);
/// 이 안에 또 누른 것은 두 번 누르기로 보고 넘긴다 (같은 자리에서 깨우기와 취소가 바뀐다)
const DOUBLE: Duration = Duration::from_millis(700);

/// 깨우기가 끝난 까닭. 글은 사람에게 보일 것 (없으면 빈 글)
#[derive(Debug, PartialEq)]
pub enum Woken {
    Woke,
    Timeout(String),
    Failed(String),
    Cancelled,
}

/// 저장된 컴퓨터(id)를 깨운다 (막히는 함수). 표시가 켜지면 그만두고, 신호를 보내는 PC들이 바뀔 때마다 그 이름을 알린다
pub type Waker = fn(id: &str, cancel: &AtomicBool, senders: &(dyn Fn(String) + Sync)) -> Woken;

/// 깨우는 스레드가 창에 알리는 것
pub(crate) enum Said {
    Senders(String),
    Done(Woken),
}

/// 그릴 것: 단추(없을 수도 있음)와 그 아래 글
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WakeView {
    pub button: Option<&'static str>,
    /// 깨우기 단추 (아니면 취소)
    pub main: bool,
    pub hover: bool,
    pub note: String,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Waking {
        cancel: Arc<AtomicBool>,
        senders: String,
    },
    Woke(Instant),
    Timeout(String),
    Failed(String),
}

#[derive(Default)]
pub(crate) struct WakePanel {
    /// 끊긴 때와 깨울 수 있는 컴퓨터의 id (저장된 깨우기 주소가 없으면 None)
    lost: Option<(Instant, Option<String>)>,
    phase: Phase,
    seq: u32,
    pressed: Option<Instant>,
    pub hover: bool,
}

impl WakePanel {
    /// 끊겨서 다시 연결하는 중. id는 끊길 때마다 한 번만 묻는다
    pub fn lost(&mut self, now: Instant, id: impl FnOnce() -> Option<String>) {
        self.lost.get_or_insert_with(|| (now, id()));
    }

    /// 다시 연결됐거나, 다시 연결하지 않게 됨: 깨우던 것도 그만둔다
    pub fn clear(&mut self) {
        self.stop();
        self.lost = None;
        self.hover = false;
    }

    fn stop(&mut self) {
        if let Phase::Waking { cancel, .. } = std::mem::take(&mut self.phase) {
            cancel.store(true, Ordering::Relaxed);
        }
        self.seq = self.seq.wrapping_add(1);
    }

    /// 단추를 누름: 깨우는 중이면 그만두고, 아니면 깨우기 시작한다 (tell: 도중에 알리는 것과 이번 순번)
    pub fn press(&mut self, now: Instant, waker: Waker, tell: impl Fn(u32, Said) + Send + Sync + 'static) {
        let double = self.pressed.is_some_and(|t| now.saturating_duration_since(t) < DOUBLE);
        if double || self.view(now).is_none_or(|v| v.button.is_none()) {
            return;
        }
        self.pressed = Some(now);
        let waking = matches!(self.phase, Phase::Waking { .. });
        self.stop();
        let Some((_, Some(id))) = self.lost.as_ref().filter(|_| !waking) else { return };
        let (id, seq, cancel) = (id.clone(), self.seq, Arc::new(AtomicBool::new(false)));
        self.phase = Phase::Waking { cancel: cancel.clone(), senders: String::new() };
        std::thread::spawn(move || {
            let r = waker(&id, &cancel, &|names| tell(seq, Said::Senders(names)));
            tell(seq, Said::Done(r));
        });
    }

    /// 깨우는 스레드가 알려 옴. 그만둔 것의 늦은 소식은 버린다
    pub fn said(&mut self, now: Instant, seq: u32, s: Said) {
        let Phase::Waking { senders, .. } = &mut self.phase else { return };
        if seq != self.seq {
            return;
        }
        match s {
            Said::Senders(names) => *senders = names,
            Said::Done(Woken::Woke) => self.phase = Phase::Woke(now),
            Said::Done(Woken::Timeout(why)) => self.phase = Phase::Timeout(why),
            Said::Done(Woken::Failed(why)) => self.phase = Phase::Failed(why),
            Said::Done(Woken::Cancelled) => self.phase = Phase::Idle,
        }
    }

    pub fn view(&self, now: Instant) -> Option<WakeView> {
        let (at, Some(_)) = self.lost.as_ref()? else { return None };
        let wake = Some(tr("PC 깨우기", "Wake PC"));
        let (button, note) = match &self.phase {
            Phase::Idle if now.saturating_duration_since(*at) < SHOW_AFTER => return None,
            Phase::Woke(at) if now.saturating_duration_since(*at) < WOKE_FOR => {
                (None, tr("PC가 켜졌습니다. 다시 연결하는 중…", "The PC is awake. Reconnecting…").to_string())
            }
            Phase::Idle | Phase::Woke(_) => {
                (wake, tr("PC가 잠들어 있으면 깨우기 신호를 보냅니다.", "If the PC is asleep, this sends it a wake-up signal.").to_string())
            }
            Phase::Waking { senders, .. } => {
                let mut s = tr("깨우는 중… (최대 60초)", "Waking up… (up to 60s)").to_string();
                if !senders.is_empty() {
                    s += &format!("\n{}: {senders}", tr("신호를 보내는 PC", "Signal sent by"));
                }
                (Some(tr("취소", "Cancel")), s)
            }
            Phase::Timeout(why) => {
                let s = tr("60초 안에 응답하지 않았습니다.", "No response within 60 seconds.");
                (wake, if why.is_empty() { s.to_string() } else { format!("{s}\n{why}") })
            }
            Phase::Failed(why) => (wake, why.clone()),
        };
        let main = !matches!(self.phase, Phase::Waking { .. });
        Some(WakeView { button, main, hover: self.hover && button.is_some(), note })
    }
}

/// 나올 수 있는 모양들 (그림을 그려 보는 시험용, render.rs)
#[cfg(test)]
pub(crate) fn samples() -> Vec<(&'static str, WakeView)> {
    let waking = |s: &str| Phase::Waking { cancel: Default::default(), senders: s.into() };
    let nobody = tr(
        "지금은 깨울 수 없습니다. 밖에서 깨우려면 같은 집에 들락으로 접속해 본 다른 PC가 켜져 있어야 합니다.",
        "It can't be woken right now. To wake it from outside, another PC you have connected to with Deullak must be on at the same home.",
    );
    let now = Instant::now();
    let list = [
        ("ready", Phase::Idle),
        ("waking", waking("")),
        ("senders", waking(tr("이 PC, 거실 컴퓨터", "this PC, LIVING-ROOM"))),
        ("woke", Phase::Woke(now + SHOW_AFTER)),
        ("timeout", Phase::Timeout(String::new())),
        ("timeoutwhy", Phase::Timeout(nobody.into())),
        ("failed", Phase::Failed(nobody.into())),
    ];
    let view = |phase| WakePanel { lost: Some((now, Some("a".into()))), phase, ..Default::default() }.view(now + SHOW_AFTER).unwrap();
    list.into_iter().map(|(name, phase)| (name, view(phase))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, channel};

    /// 바쁜 PC에서도 이 안에는 되어야 한다
    const SOON: Duration = Duration::from_secs(40);

    fn id() -> Option<String> {
        Some("a".into())
    }

    fn press(p: &mut WakePanel, now: Instant, waker: Waker) -> Receiver<(u32, Said)> {
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        p.press(now, waker, move |seq, s| drop(tx.lock().unwrap().send((seq, s))));
        rx
    }

    /// 다음 소식을 넘겨준다
    fn next(p: &mut WakePanel, now: Instant, rx: &Receiver<(u32, Said)>) {
        let (seq, s) = rx.recv_timeout(SOON).expect("깨우는 스레드의 소식");
        p.said(now, seq, s);
    }

    fn button(p: &WakePanel, now: Instant) -> Option<bool> {
        p.view(now).and_then(|v| v.button.map(|_| v.main))
    }

    fn never(_: &str, _: &AtomicBool, _: &(dyn Fn(String) + Sync)) -> Woken {
        panic!("누르지 않았는데 신호를 보냄")
    }

    #[test]
    fn shown_only_while_reconnecting_to_a_pc_that_can_be_woken() {
        let t = Instant::now();
        let late = t + SHOW_AFTER;
        let mut p = WakePanel::default();
        assert_eq!(p.view(late), None, "연결되어 있음");
        p.lost(t, id);
        assert_eq!(p.view(late - Duration::from_millis(1)), None, "잠깐 끊김");
        assert_eq!(button(&p, late), Some(true));
        // 다시 연결하지 못했다는 소식이 거듭 와도 처음 끊긴 때부터 잰다
        p.lost(late, || panic!("다시 물음"));
        assert_eq!(button(&p, late), Some(true));
        // 다시 연결됐거나, 다른 기기가 가져갔거나, 로그인을 다시 해야 함
        p.clear();
        assert_eq!(p.view(late + SOON), None);
        drop(press(&mut p, late, never));
        assert_eq!(p.view(late + SOON), None);
        // 저장된 깨우기 주소가 없음
        p.lost(t, || None);
        assert_eq!(p.view(late + SOON), None);
        drop(press(&mut p, late, never));
        assert_eq!(p.view(late + SOON), None);
    }

    #[test]
    fn a_press_wakes_the_saved_pc_and_tells_how_it_goes() {
        let t = Instant::now();
        let now = t + SHOW_AFTER;
        let mut p = WakePanel::default();
        p.lost(t, id);
        let rx = press(&mut p, now, |id, _, senders| {
            assert_eq!(id, "a");
            senders("거실 PC".into());
            Woken::Timeout("까닭".into())
        });
        assert_eq!(button(&p, now), Some(false), "깨우는 중에는 취소");
        next(&mut p, now, &rx);
        assert!(p.view(now).unwrap().note.contains("거실 PC"));
        next(&mut p, now, &rx);
        assert!(p.view(now).unwrap().note.ends_with("\n까닭"));
        assert_eq!(button(&p, now), Some(true));
        for (i, (waker, note)) in (1..).zip([
            ((|_, _, _| Woken::Failed("안 됨".into())) as Waker, "안 됨"),
            (|_, _, _| Woken::Cancelled, tr("PC가 잠들어 있으면 깨우기 신호를 보냅니다.", "If the PC is asleep, this sends it a wake-up signal.")),
        ]) {
            let now = now + DOUBLE * i;
            let rx = press(&mut p, now, waker);
            next(&mut p, now, &rx);
            assert_eq!((p.view(now).unwrap().note.as_str(), button(&p, now)), (note, Some(true)));
        }
        // 켜지면 이어지기를 기다리고, 이어지지 않으면 다시 누를 수 있다
        let now = now + DOUBLE * 3;
        let rx = press(&mut p, now, |_, _, _| Woken::Woke);
        next(&mut p, now, &rx);
        assert_eq!((p.view(now).is_some(), button(&p, now)), (true, None));
        assert_eq!(button(&p, now + WOKE_FOR), Some(true));
    }

    #[test]
    fn cancelling_or_reconnecting_stops_it_and_late_news_is_dropped() {
        // 그만두라고 할 때까지 깨운다
        let slow: Waker = |_, cancel, _| {
            let end = Instant::now() + SOON;
            while !cancel.load(Ordering::Relaxed) {
                assert!(Instant::now() < end, "그만두지 않음");
                std::thread::sleep(Duration::from_millis(5));
            }
            Woken::Woke
        };
        let t = Instant::now();
        let now = t + SHOW_AFTER;
        let mut p = WakePanel::default();
        p.lost(t, id);
        let old = press(&mut p, now, slow);
        drop(press(&mut p, now + DOUBLE / 2, never));
        assert_eq!(button(&p, now), Some(false), "두 번 누르기는 한 번으로");
        let now = now + DOUBLE;
        drop(press(&mut p, now, never));
        assert_eq!(button(&p, now), Some(true), "취소");
        drop(press(&mut p, now + DOUBLE / 2, never));
        assert_eq!(button(&p, now), Some(true), "두 번 누른 취소");
        // 다시 누른 뒤에 앞의 것이 끝났다고 해도 그대로
        let now = now + DOUBLE;
        let new = press(&mut p, now, slow);
        next(&mut p, now, &old);
        assert_eq!(button(&p, now), Some(false));
        // 다시 연결됨
        p.clear();
        next(&mut p, now, &new);
        assert_eq!(p.view(now), None);
        p.lost(t, id);
        assert_eq!(button(&p, now), Some(true));
    }
}
