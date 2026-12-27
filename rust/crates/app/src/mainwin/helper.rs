//! 메인 창 · 대신 깨우기: 자는 PC와 다른 네트워크에 있거나 이 PC가 보낸 신호에 답이 없을 때, 그 PC와 같은 네트워크에
//! 켜져 있는 다른 들락 PC를 찾아 깨우기 신호를 부탁한다. 저장된 것과 인증서 지문이 같은 PC에게만 부탁한다.

use super::*;
use routes::Reach;
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use viewer::lang::Lang;
use viewer::store::WolEntry;
use viewer::wake::{AskError, Helper};

/// 중계로 닿는지 본 것을 기억하는 시간
const RELAY_KEEP: Duration = Duration::from_secs(120);

/// 부탁할 PC
#[derive(Clone)]
pub(super) struct Cand {
    pub id: String,
    pub name: String,
    pub helper: Helper,
    /// 깨울 PC의 카드 가운데 이 PC와 같은 네트워크에 있는 것
    pub cards: Vec<WolEntry>,
}

/// 부탁할 PC가 없는 까닭
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Why {
    /// 중계로 닿는지 아직 보는 중
    Checking,
    /// 켜져 있지만 저장된 로그인이 없음 (PC 이름)
    Login(String),
    /// 켜져 있지만 마지막으로 접속했을 때 예전 버전이었음 (PC 이름)
    Update(String),
    Nobody,
}

pub(super) struct Found {
    /// 부탁할 순서대로: 직접 닿는 것 먼저, 그다음 최근에 쓴 것
    pub ready: Vec<Cand>,
    pub why: Why,
    /// 직접 닿지 않아 중계로 봐야 하는 주소
    pub relays: Vec<String>,
}

impl Found {
    /// 단추 아래 글
    pub fn hint(&self) -> String {
        let n = self.ready.len();
        match self.ready.first().map(|c| &c.name) {
            Some(b) if n == 1 && ko() => format!("‘{b}’에서 깨우기 신호를 대신 보냅니다."),
            Some(b) if n == 1 => format!("‘{b}’ will send the wake-up signal for you."),
            Some(b) if ko() => format!("켜져 있는 PC {n}대에서 차례로 깨우기 신호를 대신 보냅니다. 처음은 ‘{b}’입니다."),
            Some(b) => format!("{n} PCs that are on will take turns sending the wake-up signal for you, starting with ‘{b}’."),
            None => self.why.text(viewer::lang::current()),
        }
    }
}

impl Why {
    pub fn text(&self, lang: Lang) -> String {
        let (k, en) = match self {
            Why::Checking => ("대신 깨워 줄 PC를 찾는 중…".into(), "Looking for a PC that can wake it for you…".into()),
            Why::Login(b) => (
                format!("‘{b}’에 한 번 로그인하면 그 PC에서 깨우기 신호를 대신 보낼 수 있습니다."),
                format!("Sign in to ‘{b}’ once so it can send the wake-up signal for you."),
            ),
            Why::Update(b) => (
                format!("‘{b}’의 들락을 새 버전으로 바꾸고 한 번 접속하면 그 PC에서 깨우기 신호를 대신 보낼 수 있습니다."),
                format!("Update Deullak on ‘{b}’ and connect to it once so it can send the wake-up signal for you."),
            ),
            Why::Nobody => (
                "지금은 깨울 수 없습니다. 밖에서 깨우려면 같은 집에 들락으로 접속해 본 다른 PC가 켜져 있어야 합니다.".into(),
                "It can't be woken right now. To wake it from outside, another PC you have connected to with Deullak must be on at the same home.".into(),
            ),
        };
        if lang == Lang::Ko { k } else { en }
    }
}

/// 두 카드가 같은 사설 네트워크에 있는지 (양쪽의 서브넷 길이로 모두 같아야 함)
fn same_net(a: &WolEntry, b: &WolEntry) -> bool {
    let (Ok(x), Ok(y)) = (a.ip.parse::<Ipv4Addr>(), b.ip.parse::<Ipv4Addr>()) else { return false };
    host::wol::lan_broadcast(x, a.prefix).is_some()
        && host::wol::lan_broadcast(y, b.prefix).is_some()
        && host::wol::same_subnet(x, y, a.prefix)
        && host::wol::same_subnet(x, y, b.prefix)
}

fn parse_pin(hex: &str) -> Option<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// a와 같은 네트워크에 카드가 있는 PC들 (최근에 쓴 순서): 지문, a의 카드 가운데 그 네트워크에 있는 것
fn near<'a>(hosts: &'a [HostEntry], a: &HostEntry) -> Vec<(&'a HostEntry, [u8; 32], Vec<WolEntry>)> {
    let mine = a.wakeable();
    let mut near: Vec<_> = hosts
        .iter()
        .filter(|b| b.id != a.id)
        .filter_map(|b| {
            let cards: Vec<WolEntry> = mine.iter().filter(|x| b.wol.iter().any(|y| same_net(x, y))).cloned().collect();
            Some((b, parse_pin(&b.pin)?, cards)).filter(|n| !n.2.is_empty())
        })
        .collect();
    near.sort_by_key(|(b, ..)| std::cmp::Reverse(b.last));
    near
}

/// 켜져 있기만 하면 a를 대신 깨워 줄 수 있는 PC가 목록에 있는지
pub(super) fn any(hosts: &[HostEntry], a: &HostEntry) -> bool {
    near(hosts, a).iter().any(|(b, ..)| !b.token.is_empty() && b.wake)
}

/// 대신 깨워 줄 수 있을지 모르는 PC들의 직접 주소
pub(super) fn direct_urls(hosts: &[HostEntry], a: &HostEntry) -> Vec<String> {
    let urls = near(hosts, a).into_iter().flat_map(|(b, ..)| b.routes.iter().map(|r| r.url.clone()));
    urls.filter(|u| u.starts_with("https://")).collect()
}

/// a를 대신 깨워 줄 수 있는 PC를 저장된 목록에서 찾는다
pub(super) fn find(hosts: &[HostEntry], a: &HostEntry, reach: &HashMap<String, Reach>, relay: &RelayCheck) -> Found {
    let (mut direct, mut relayed, mut relays) = (Vec::new(), Vec::new(), Vec::new());
    let (mut checking, mut login, mut update) = (false, None, None);
    for (b, pin, cards) in near(hosts, a) {
        // 지문까지 맞는 답만 (같은 주소에 다른 PC가 있을 수 있다)
        let near_url = b
            .routes
            .iter()
            .filter(|r| r.url.starts_with("https://"))
            .filter_map(|r| match reach.get(&r.url) {
                Some(Reach::Ok(ms, Some(fp))) if *fp == pin => Some((*ms, &r.url)),
                _ => None,
            })
            .min();
        let mut url = near_url.map(|(_, u)| u);
        if url.is_none() && !relay.relay.is_empty() {
            for r in b.routes.iter().filter(|r| r.url.starts_with("relay://")) {
                relays.push(r.url.clone());
                match relay.seen.get(&r.url) {
                    Some((_, fp)) if *fp == Some(pin) => url = Some(&r.url),
                    Some(_) => {}
                    None => checking = true,
                }
            }
        }
        let Some(url) = url else { continue };
        if b.token.is_empty() {
            login.get_or_insert_with(|| b.display_name());
        } else if !b.wake {
            update.get_or_insert_with(|| b.display_name());
        } else {
            let helper = Helper { url: url.clone(), pin, token: b.token.clone() };
            let c = Cand { id: b.id.clone(), name: b.display_name(), helper, cards };
            if near_url.is_some() { direct.push(c) } else { relayed.push(c) }
        }
    }
    direct.append(&mut relayed);
    let why = match (checking, login, update) {
        (true, ..) => Why::Checking,
        (_, Some(b), _) => Why::Login(b),
        (_, _, Some(b)) => Why::Update(b),
        _ => Why::Nobody,
    };
    Found { ready: direct, why, relays }
}

/// 중계로 닿는지 본 것 (로그인하지 않고 가볍게)
#[derive(Default)]
pub(super) struct RelayCheck {
    /// 그때의 중계 서버 설정 (바뀌면 다시 본다)
    relay: String,
    seq: u64,
    /// 주소마다: 본 때, 답한 인증서 지문 (답이 없으면 None)
    seen: HashMap<String, (Instant, Option<[u8; 32]>)>,
    busy: HashSet<String>,
    /// 켜면 지금 보고 있는 것들이 그만둔다
    cancel: Arc<AtomicBool>,
    /// 화면에 나와 있는 깨울 PC, 나오기 시작한 때
    shown: Option<(String, Instant)>,
    /// 이번에 그린 화면에 나왔는지
    drawn: bool,
}

impl RelayCheck {
    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn cancel(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// 모두 잊는다
    pub fn clear(&mut self) {
        self.stop();
        self.seen.clear();
    }

    /// 보고 있던 것을 그만둔다. 그 결과가 늦게 와도 버린다
    pub fn stop(&mut self) {
        std::mem::take(&mut self.cancel).store(true, Ordering::Relaxed);
        self.seq = self.seq.wrapping_add(1);
        self.busy.clear();
        self.shown = None;
    }

    pub fn set_relay(&mut self, relay: &str) {
        if self.relay != relay {
            self.relay = relay.to_string();
            self.clear();
        }
    }

    /// 깨울 PC가 화면에 나와 있는 동안 그릴 때마다 부른다 → 이 가운데 지금 볼 것.
    /// 계속 나와 있으면 한 번만 보고, 다시 골랐거나 창이 다시 나왔을 때 2분이 지났으면 또 본다 (지연 측정의 MeasGate와 같음).
    /// 다시 보는 동안에는 전에 본 것을 그대로 쓴다
    pub fn show(&mut self, id: &str, urls: &[String], now: Instant) -> Vec<String> {
        self.drawn = true;
        let since = match &self.shown {
            Some((s, at)) if s == id => *at,
            _ => {
                self.stop();
                self.shown = Some((id.into(), now));
                now
            }
        };
        let fresh = |s: &Self, u: &String| s.seen.get(u).is_some_and(|(at, _)| since.saturating_duration_since(*at) < RELAY_KEEP);
        urls.iter().filter(|u| !fresh(self, u) && self.busy.insert((*u).clone())).cloned().collect()
    }

    /// 화면을 다 그린 다음 부른다. 이번에 show가 없었으면 (다른 탭, 최소화, 깨우는 중, 켜짐) 보고 있던 것을 그만둔다
    pub fn end_frame(&mut self) {
        if !std::mem::take(&mut self.drawn) && self.shown.is_some() {
            self.stop();
        }
    }

    pub fn done(&mut self, seq: u64, url: String, fp: Option<[u8; 32]>, now: Instant) {
        if seq == self.seq {
            self.busy.remove(&url);
            self.seen.insert(url, (now, fp));
        }
    }
}

/// 중계로 본 결과: 주소, 답한 인증서 지문 (답이 없으면 None)
pub(super) type Seen = (String, Option<[u8; 32]>);

/// 깨우기 작업 하나에서 다른 PC에 부탁하는 쪽 (누를 때 알던 것으로 시작한다)
pub(super) struct Asker {
    hosts: Vec<HostEntry>,
    a: HostEntry,
    reach: HashMap<String, Reach>,
    relay: RelayCheck,
    rounds: Rounds,
    why: Why,
    /// 중계로도 찾아보기 시작했는지 (작업마다 한 번)
    looked: bool,
    /// 뒤에서 보고 있는 수와 그 결과
    looking: usize,
    news: (Sender<Seen>, Receiver<Seen>),
}

impl Asker {
    pub fn new(hosts: &[HostEntry], a: &HostEntry, reach: &HashMap<String, Reach>, relay: &RelayCheck) -> Asker {
        let found = find(hosts, a, reach, relay);
        let mut rounds = Rounds::default();
        rounds.add(found.ready);
        // 방금(2분 안에) 본 것은 넘겨받아 또 보지 않는다
        let now = Instant::now();
        let seen = relay.seen.iter().filter(|(_, (at, _))| now.saturating_duration_since(*at) < RELAY_KEEP);
        let relay = RelayCheck { relay: relay.relay.clone(), seen: seen.map(|(u, s)| (u.clone(), *s)).collect(), ..Default::default() };
        let (hosts, a, reach) = (hosts.to_vec(), a.clone(), reach.clone());
        Asker { hosts, a, reach, relay, rounds, why: found.why, looked: false, looking: 0, news: channel() }
    }

    /// 신호 한 번 → 보낸 PC의 이름, 모두 안 되면 까닭 (부탁할 PC가 없으면 빈 글).
    /// 두 번째(again)거나 알던 PC가 모두 안 되면, 누를 때 몰랐던 PC도 뒤에서 중계로 찾기 시작한다 (look: 주소 하나를 보고 결과를 보낸다).
    /// 알던 PC가 하나라도 되면 찾는 것을 기다리지 않고, 모두 안 되면 찾는 대로 부탁한다.
    /// 같은 주소대를 쓰는 다른 집의 PC에 먼저 부탁했더라도 맞는 집의 PC로 넘어간다
    pub fn round(
        &mut self,
        again: bool,
        stop: &AtomicBool,
        lang: Lang,
        mut ask: impl FnMut(&Cand) -> Result<(), AskError>,
        look: &dyn Fn(String, Sender<Seen>),
    ) -> Result<String, String> {
        if again {
            self.look(stop, look);
        }
        let mut r = self.rounds.send(self.rounds.list.len(), stop, lang, &mut ask);
        if r.is_err() {
            self.look(stop, look);
        }
        while r.is_err() && self.looking > 0 && !stop.load(Ordering::Relaxed) {
            if let Some(new) = self.late(stop, lang, &mut ask) {
                r = new.or_else(|e| if e.is_empty() { r } else { Err(e) });
            }
        }
        r.map_err(|e| match self.why {
            Why::Login(_) | Why::Update(_) if e.is_empty() && self.rounds.asked.is_empty() => self.why.text(lang),
            _ => e,
        })
    }

    /// 뒤에서 보던 것의 결과를 잠깐 기다린다. 새로 찾은 PC가 있으면 바로 부탁한다 → 그 결과
    pub fn late(&mut self, stop: &AtomicBool, lang: Lang, ask: impl FnMut(&Cand) -> Result<(), AskError>) -> Option<Result<String, String>> {
        let (url, fp) = self.news.1.recv_timeout(Duration::from_millis(50)).ok()?;
        self.looking -= 1;
        self.relay.done(self.relay.seq(), url, fp, Instant::now());
        let found = find(&self.hosts, &self.a, &self.reach, &self.relay);
        self.why = found.why;
        let new = self.rounds.add(found.ready);
        (new > 0).then(|| {
            self.rounds.next = self.rounds.list.len() - new;
            self.rounds.send(new, stop, lang, ask)
        })
    }

    /// 직접 닿지 않는 PC들 가운데 아직 모르는 것을 중계로 한꺼번에 보기 시작한다
    fn look(&mut self, stop: &AtomicBool, look: &dyn Fn(String, Sender<Seen>)) {
        if stop.load(Ordering::Relaxed) || std::mem::replace(&mut self.looked, true) {
            return;
        }
        for url in find(&self.hosts, &self.a, &self.reach, &self.relay).relays {
            if !self.relay.seen.contains_key(&url) && !self.rounds.list.iter().any(|c| c.helper.url == url) {
                self.looking += 1;
                look(url, self.news.0.clone());
            }
        }
    }
}

/// 차례로 부탁하기: 신호를 보낼 때마다 지난번 다음 PC부터, 될 때까지. 다시 해도 안 될 PC는 뺀다
#[derive(Default)]
struct Rounds {
    list: Vec<Cand>,
    next: usize,
    /// 한 번이라도 목록에 있던 PC의 id
    asked: HashSet<String>,
}

impl Rounds {
    /// 처음 보는 PC만 끝에 끼운다 → 끼운 수
    fn add(&mut self, more: Vec<Cand>) -> usize {
        let before = self.list.len();
        self.list.extend(more.into_iter().filter(|c| self.asked.insert(c.id.clone())));
        self.list.len() - before
    }

    /// 신호 한 번, n대까지 부탁해 본다 → 보낸 PC의 이름. 모두 안 되면 마지막 까닭
    fn send(&mut self, n: usize, cancel: &AtomicBool, lang: Lang, mut ask: impl FnMut(&Cand) -> Result<(), AskError>) -> Result<String, String> {
        let mut last = String::new();
        for _ in 0..n {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            self.next %= self.list.len();
            let c = &self.list[self.next];
            let Err(e) = ask(c) else {
                self.next += 1;
                return Ok(c.name.clone());
            };
            last = error_text(&c.name, e, lang);
            match e {
                AskError::Busy | AskError::Send | AskError::Connect => self.next += 1,
                AskError::Login | AskError::Locked | AskError::Old | AskError::NoCard | AskError::Cert => {
                    self.list.remove(self.next);
                }
            }
        }
        Err(last)
    }
}

fn error_text(b: &str, e: AskError, lang: Lang) -> String {
    let (k, en) = match e {
        AskError::Login => (
            format!("‘{b}’의 저장된 로그인이 끝났습니다. 그 PC에 다시 로그인한 뒤 깨워 주세요."),
            format!("The saved sign-in for ‘{b}’ has ended. Sign in to that PC again, then try waking."),
        ),
        AskError::Locked => (
            format!("‘{b}’의 로그인이 잠겨 있습니다. 10분 뒤에 다시 해 보세요."),
            format!("Sign-in to ‘{b}’ is locked. Try again in 10 minutes."),
        ),
        AskError::Old => (
            format!("‘{b}’의 들락이 예전 버전이라 대신 깨울 수 없습니다. 새 버전으로 바꿔 주세요."),
            format!("Deullak on ‘{b}’ is an older version that can't wake other PCs. Please update it."),
        ),
        AskError::NoCard => (
            format!("‘{b}’의 네트워크가 바뀌어 깨우기 신호를 대신 보낼 수 없습니다. 깨울 PC와 같은 네트워크에 연결되어 있는지 확인해 주세요."),
            format!("‘{b}’ is no longer on the same network as the PC to wake, so it can't send the signal. Check its network connection."),
        ),
        AskError::Busy => (
            format!("‘{b}’에 깨우기 부탁이 너무 많이 왔습니다. 1분 뒤에 다시 해 보세요."),
            format!("‘{b}’ got too many wake-up requests. Try again in a minute."),
        ),
        AskError::Send => (format!("‘{b}’에서 깨우기 신호를 보내지 못했습니다."), format!("‘{b}’ couldn't send the wake-up signal.")),
        AskError::Cert => (
            format!("‘{b}’의 인증서가 저장된 것과 다릅니다. 그 PC에 한 번 접속해서 확인해 주세요."),
            format!("The certificate of ‘{b}’ differs from the saved one. Connect to that PC once to check it."),
        ),
        AskError::Connect => (
            format!("‘{b}’에 연결하지 못했습니다. 켜져 있는지 확인해 주세요."),
            format!("Couldn't connect to ‘{b}’. Check that it is on."),
        ),
    };
    if lang == Lang::Ko { k } else { en }
}

/// 끝난 로그인을 지운다. 그사이 새로 로그인했으면 그대로 둔다
pub(super) fn forget_token(s: &mut store::Store, id: &str, token: &str) {
    if let Some(h) = s.host_mut(id).filter(|h| h.token == token) {
        h.token.clear();
    }
}

/// 뒤에서 한 번에 하나만: 앞에서 시작한 것이 끝나지 않았으면 시작하지 않는다 (답하지 않는 Windows에 물을 때마다 스레드가 쌓이지 않게)
pub(super) fn one_at_a_time(running: &Arc<()>, f: impl FnOnce() + Send + 'static) {
    if Arc::strong_count(running) == 1 {
        let held = running.clone();
        std::thread::spawn(move || {
            f();
            drop(held);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stuck_read_is_not_started_again() {
        let (running, (open, gate)) = (Arc::new(()), std::sync::mpsc::channel::<()>());
        let (tx, started) = std::sync::mpsc::channel();
        let (one, two) = (tx.clone(), tx.clone());
        one_at_a_time(&running, move || {
            one.send(1).unwrap();
            let _ = gate.recv();
        });
        for _ in 0..5 {
            let two = two.clone();
            one_at_a_time(&running, move || two.send(2).unwrap());
        }
        assert_eq!(started.recv_timeout(Duration::from_secs(5)), Ok(1));
        assert!(started.recv_timeout(Duration::from_millis(100)).is_err());
        // 끝나면 다시 시작한다
        drop(open);
        while Arc::strong_count(&running) > 1 {
            std::thread::sleep(Duration::from_millis(1));
        }
        one_at_a_time(&running, move || tx.send(3).unwrap());
        assert_eq!(started.recv_timeout(Duration::from_secs(5)), Ok(3));
    }
    use viewer::store::Route;

    const RELAY: &str = "relay://123456789";
    const DIRECT: &str = "https://192.168.50.20:8443";

    fn card(ip: &str, prefix: u8) -> WolEntry {
        WolEntry { mac: "02:AA:BB:CC:DD:01".into(), ip: ip.into(), prefix, kind: "eth".into() }
    }

    fn pc(id: &str, pin: u8, urls: &[&str], cards: &[WolEntry]) -> HostEntry {
        HostEntry {
            id: id.into(),
            name: format!("PC-{id}"),
            routes: urls.iter().map(|u| Route { url: u.to_string(), ..Default::default() }).collect(),
            token: format!("token-{id}"),
            pin: format!("{pin:02x}").repeat(32),
            wol: cards.to_vec(),
            wake: true,
            ..Default::default()
        }
    }

    fn a() -> HostEntry {
        pc("a", 0xaa, &["https://192.168.50.10:8443"], &[card("192.168.50.10", 24)])
    }

    fn b() -> HostEntry {
        pc("b", 0xbb, &[DIRECT, RELAY], &[card("192.168.50.20", 24)])
    }

    fn on(url: &str, fp: Option<u8>) -> HashMap<String, Reach> {
        HashMap::from([(url.to_string(), Reach::Ok(3, fp.map(|b| [b; 32])))])
    }

    fn relay(seen: &[(&str, Option<u8>)]) -> RelayCheck {
        let mut r = RelayCheck::default();
        r.set_relay("x");
        for (u, fp) in seen {
            r.done(r.seq(), u.to_string(), fp.map(|b| [b; 32]), Instant::now());
        }
        r
    }

    /// 찾은 PC와 부탁할 주소, 없으면 그 까닭
    fn look(hosts: &[HostEntry], reach: &HashMap<String, Reach>, relay: &RelayCheck) -> Result<Vec<(String, String)>, Why> {
        let f = find(hosts, &a(), reach, relay);
        if f.ready.is_empty() { Err(f.why) } else { Ok(f.ready.into_iter().map(|c| (c.id, c.helper.url)).collect()) }
    }

    #[test]
    fn helper_must_meet_every_condition() {
        let off = RelayCheck::default();
        let up = on(DIRECT, Some(0xbb));
        let ok = |u: &str| Ok(vec![("b".to_string(), u.to_string())]);
        assert_eq!(look(&[a(), b()], &up, &off), ok(DIRECT));
        // 하나씩 빼 본다
        let but = |f: fn(&mut HostEntry)| {
            let mut b = b();
            f(&mut b);
            look(&[a(), b], &up, &off)
        };
        assert_eq!(but(|b| b.id = "a".into()), Err(Why::Nobody), "깨울 PC 자신");
        assert_eq!(but(|b| b.token.clear()), Err(Why::Login("PC-b".into())));
        assert_eq!(but(|b| b.wake = false), Err(Why::Update("PC-b".into())));
        assert_eq!(but(|b| b.pin.clear()), Err(Why::Nobody), "지문을 모름");
        assert_eq!(but(|b| b.pin = "cc".repeat(32)), Err(Why::Nobody), "다른 PC가 답함");
        assert_eq!(but(|b| b.wol.clear()), Err(Why::Nobody));
        assert_eq!(but(|b| b.wol[0].ip = "192.168.51.20".into()), Err(Why::Nobody), "다른 네트워크");
        // 자는 동안 깨울 수 없는 노트북: 켜져 있으면 다른 PC는 깨워 줄 수 있지만, 자신을 깨워 달라고 부탁하지는 않는다
        assert_eq!(but(|b| b.wol[0].kind = "net".into()), ok(DIRECT));
        let mut laptop = a();
        laptop.wol[0].kind = "net".into();
        assert!(near(&[laptop.clone(), b()], &laptop).is_empty());
        assert_eq!(but(|b| (b.wol[0].ip, b.wol[0].prefix) = ("192.168.51.20".into(), 22)), Err(Why::Nobody), "한쪽에서만 같은 네트워크");
        assert_eq!(but(|b| b.wol[0].ip = "203.0.113.20".into()), Err(Why::Nobody));
        // 답하지 않거나 지문을 보지 못함
        assert_eq!(look(&[a(), b()], &HashMap::new(), &off), Err(Why::Nobody));
        assert_eq!(look(&[a(), b()], &HashMap::from([(DIRECT.into(), Reach::NoAnswer)]), &off), Err(Why::Nobody));
        assert_eq!(look(&[a(), b()], &on(DIRECT, None), &off), Err(Why::Nobody));
        // 암호화하지 않는 주소로는 부탁하지 않는다
        let plain = "http://192.168.50.20:8443";
        let mut h = b();
        h.routes[0].url = plain.into();
        assert_eq!(look(&[a(), h], &on(plain, Some(0xbb)), &off), Err(Why::Nobody));
    }

    #[test]
    fn relay_is_checked_first_and_needs_the_same_certificate() {
        let none = HashMap::new();
        let hosts = [a(), b()];
        assert_eq!(look(&hosts, &none, &relay(&[])), Err(Why::Checking));
        assert_eq!(find(&hosts, &a(), &none, &relay(&[])).relays, [RELAY]);
        assert_eq!(look(&hosts, &none, &relay(&[(RELAY, Some(0xbb))])), Ok(vec![("b".into(), RELAY.into())]));
        assert_eq!(look(&hosts, &none, &relay(&[(RELAY, Some(0xcc))])), Err(Why::Nobody));
        assert_eq!(look(&hosts, &none, &relay(&[(RELAY, None)])), Err(Why::Nobody));
        // 직접 닿으면 중계로는 보지 않고, 중계 서버를 정하지 않았으면 볼 것이 없다
        assert!(find(&hosts, &a(), &on(DIRECT, Some(0xbb)), &relay(&[])).relays.is_empty());
        assert!(find(&hosts, &a(), &none, &RelayCheck::default()).relays.is_empty());
        // 다른 집의 PC는 볼 필요가 없다
        let far = pc("c", 0xcc, &["relay://987654321"], &[card("192.168.99.20", 24)]);
        assert!(find(&[a(), far], &a(), &none, &relay(&[])).relays.is_empty());
    }

    #[test]
    fn several_helpers_direct_first_and_only_matching_cards() {
        let mut a = a();
        a.wol.push(WolEntry { mac: "02:AA:BB:CC:DD:02".into(), ..card("10.0.0.10", 24) });
        let mut c = pc("c", 0xcc, &["relay://987654321"], &[card("192.168.50.30", 24)]);
        let mut d = pc("d", 0xdd, &["relay://555555555"], &[card("10.0.0.30", 24)]);
        (c.last, d.last) = (10, 20);
        let seen = relay(&[("relay://987654321", Some(0xcc)), ("relay://555555555", Some(0xdd))]);
        let f = find(&[c, a.clone(), d, b()], &a, &on(DIRECT, Some(0xbb)), &seen);
        let got: Vec<(&str, &str)> = f.ready.iter().map(|c| (c.id.as_str(), c.cards[0].ip.as_str())).collect();
        assert_eq!(got, [("b", "192.168.50.10"), ("d", "10.0.0.10"), ("c", "192.168.50.10")]);
        assert!(f.ready.iter().all(|c| c.cards.len() == 1));
    }

    #[test]
    fn relay_is_looked_at_once_while_shown_and_again_after_two_minutes() {
        let mut r = relay(&[]);
        let (t0, urls) = (Instant::now(), [RELAY.to_string()]);
        let at = |s| t0 + Duration::from_secs(s);
        // 한 번 그리기: 볼 것
        let draw = |r: &mut RelayCheck, id: &str, s| {
            let due = r.show(id, &urls, at(s));
            r.end_frame();
            due
        };
        assert_eq!(draw(&mut r, "a", 0), urls);
        assert!(draw(&mut r, "a", 300).is_empty(), "보고 있는 동안에는 또 보지 않는다");
        r.done(r.seq(), RELAY.into(), Some([0xbb; 32]), at(301));
        // 창을 켜 둔 채로는 몇 시간이 지나도 다시 보지 않는다
        assert!(draw(&mut r, "a", 9000).is_empty());
        // 다시 골랐거나 다시 나왔을 때 2분이 지났으면 다시 본다
        r.end_frame();
        assert!(draw(&mut r, "a", 301 + 119).is_empty());
        r.end_frame();
        assert_eq!(draw(&mut r, "a", 301 + 120), urls);
        assert_eq!(look(&[a(), b()], &HashMap::new(), &r).unwrap().len(), 1, "다시 보는 동안 전에 본 것을 쓴다");
        // 네트워크나 중계 서버가 바뀌면 전에 보기 시작한 결과는 버린다
        let old = r.seq();
        r.clear();
        r.done(old, RELAY.into(), Some([0xbb; 32]), at(500));
        assert_eq!(look(&[a(), b()], &HashMap::new(), &r), Err(Why::Checking));
        r.done(r.seq(), RELAY.into(), Some([0xbb; 32]), at(500));
        r.set_relay("x");
        assert!(draw(&mut r, "a", 501).is_empty());
        r.set_relay("y");
        assert_eq!(draw(&mut r, "a", 501), urls);
    }

    #[test]
    fn looking_stops_when_no_longer_shown() {
        let (mut r, now, urls) = (relay(&[]), Instant::now(), [RELAY.to_string()]);
        let start = |r: &mut RelayCheck, id: &str| {
            assert_eq!(r.show(id, &urls, now), urls);
            r.end_frame();
            r.cancel()
        };
        let stopped = |c: &AtomicBool| c.load(Ordering::Relaxed);
        let c = start(&mut r, "a");
        r.show("a", &urls, now);
        r.end_frame();
        assert!(!stopped(&c), "계속 나와 있음");
        r.end_frame();
        assert!(stopped(&c), "나오지 않음");
        let c = start(&mut r, "a");
        let other = start(&mut r, "c");
        assert!(stopped(&c) && !stopped(&other), "다른 PC를 고름");
        r.clear();
        assert!(stopped(&other), "네트워크가 바뀜");
        let c = start(&mut r, "a");
        r.stop();
        assert!(stopped(&c), "창을 닫음");
    }

    /// 그만둔 조회의 결과가 늦게 와도, 같은 PC를 새로 보는 것과 섞이지 않는다
    #[test]
    fn late_results_of_a_stopped_look_are_dropped() {
        let (now, urls) = (Instant::now(), [RELAY.to_string()]);
        let leave: [fn(&mut RelayCheck); 3] = [|r| drop(r.show("c", &[], Instant::now())), |r| (r.end_frame(), r.end_frame()).0, |r| r.stop()];
        for (i, leave) in leave.into_iter().enumerate() {
            let mut r = relay(&[]);
            assert_eq!(r.show("a", &urls, now), urls);
            let old = r.seq();
            leave(&mut r);
            assert_eq!(r.show("a", &urls, now), urls, "{i}: 다시 본다");
            r.done(old, RELAY.into(), None, now);
            assert!(r.show("a", &urls, now).is_empty(), "{i}");
            assert_eq!(look(&[a(), b()], &HashMap::new(), &r), Err(Why::Checking), "{i}: 새로 보는 중인 것을 끝난 것으로 여김");
            r.done(r.seq(), RELAY.into(), Some([0xbb; 32]), now);
            r.done(old, RELAY.into(), None, now);
            assert_eq!(look(&[a(), b()], &HashMap::new(), &r).unwrap().len(), 1, "{i}: 새 결과를 덮어씀");
        }
    }

    /// 도중에 새로 찾은 PC에 먼저 부탁하고, 그다음에 전의 차례를 잇는다
    #[test]
    fn a_newly_found_pc_is_asked_first() {
        let far = "https://192.168.50.40:8443";
        let c = pc("c", 0xcc, &["relay://987654321"], &[card("192.168.50.30", 24)]);
        let d = pc("d", 0xdd, &[far], &[card("192.168.50.40", 24)]);
        let up = on(DIRECT, Some(0xbb)).into_iter().chain(on(far, Some(0xdd))).collect();
        let mut asker = Asker::new(&[a(), b(), c, d], &a(), &up, &relay(&[]));
        let (go, mut asked) = (AtomicBool::new(false), String::new());
        let mut ask = |c: &Cand| {
            asked += &c.id;
            Ok(())
        };
        let found = |url: String, tx: Sender<Seen>| tx.send((url, Some([0xcc; 32]))).unwrap();
        assert!(asker.round(true, &go, Lang::Ko, &mut ask, &found).is_ok());
        assert_eq!(asker.late(&go, Lang::Ko, &mut ask), Some(Ok("PC-c".into())));
        assert_eq!(asker.late(&go, Lang::Ko, &mut ask), None);
        for _ in 0..3 {
            assert!(asker.round(true, &go, Lang::Ko, &mut ask, &found).is_ok());
        }
        assert_eq!(asked, "bcbdc");
    }

    /// 그만두게 한 다음에는 부탁하지도 찾아보지도 않는다. 까닭은 넘겨받은 언어로 쓴다
    #[test]
    fn nothing_starts_after_stop_and_reasons_use_the_given_language() {
        let round = |b: HostEntry, stop: bool| {
            let mut asker = Asker::new(&[a(), b], &a(), &on(DIRECT, Some(0xbb)), &relay(&[]));
            asker.round(true, &AtomicBool::new(stop), Lang::En, |_| panic!("부탁함"), &|_, _| panic!("찾아봄"))
        };
        assert_eq!(round(b(), true), Err(String::new()));
        assert_eq!(round(pc("b", 0xbb, &[RELAY], &b().wol), true), Err(String::new()));
        let e = round(HostEntry { token: String::new(), ..b() }, false).unwrap_err();
        assert_eq!(e, "Sign in to ‘PC-b’ once so it can send the wake-up signal for you.");
    }

    #[test]
    fn rounds_take_turns_and_drop_those_that_cannot() {
        let cand = |id: &str| Cand {
            id: id.into(),
            name: format!("PC-{id}"),
            helper: Helper { url: String::new(), pin: [0; 32], token: String::new() },
            cards: vec![],
        };
        let go = AtomicBool::new(false);
        let rounds = |list| {
            let mut r = Rounds::default();
            r.add(list);
            r
        };
        let mut r = rounds(vec![cand("b"), cand("c"), cand("d")]);
        // 한 번 부르면 부탁한 PC들
        let mut round = |bad: &[(&str, AskError)]| {
            let mut asked = String::new();
            let res = r.send(r.list.len(), &go, Lang::Ko, |c| {
                asked += &c.id;
                bad.iter().find(|(id, _)| *id == c.id).map_or(Ok(()), |(_, e)| Err(*e))
            });
            (asked, res)
        };
        // 보낸 것은 마지막에 부탁한 PC다
        let ok = |s: &str| (s.to_string(), Ok(format!("PC-{}", &s[s.len() - 1..])));
        assert_eq!(round(&[]), ok("b"));
        assert_eq!(round(&[]), ok("c"));
        assert_eq!(round(&[]), ok("d"));
        // 잠깐 안 되는 PC는 건너뛰고 다음 차례에 다시
        assert_eq!(round(&[("b", AskError::Connect)]), ok("bc"));
        assert_eq!(round(&[]), ok("d"));
        assert_eq!(round(&[]), ok("b"));
        // 로그인이 끝난 PC는 다시 부탁하지 않는다
        assert_eq!(round(&[("c", AskError::Login)]), ok("cd"));
        assert_eq!(round(&[]), ok("b"));
        assert_eq!(round(&[]), ok("d"));
        let (asked, res) = round(&[("b", AskError::Busy), ("d", AskError::Old)]);
        assert_eq!((asked.as_str(), res), ("bd", Err(error_text("PC-d", AskError::Old, Lang::Ko))));
        assert_eq!(round(&[]), ok("b"));
        assert_eq!(round(&[("b", AskError::Cert)]).0, "b");
        assert_eq!(round(&[]).0, "", "남은 PC가 없음");
        // 취소하면 더 부탁하지 않는다
        let stop = AtomicBool::new(false);
        let mut asked = 0;
        let _ = rounds(vec![cand("b"), cand("c")]).send(2, &stop, Lang::Ko, |_| {
            asked += 1;
            stop.store(true, Ordering::Relaxed);
            Err(AskError::Connect)
        });
        assert_eq!(asked, 1);
    }

    #[test]
    fn only_the_token_that_was_refused_is_forgotten() {
        let mut s = store::Store { hosts: vec![a(), b()], ..Default::default() };
        forget_token(&mut s, "b", "token-old");
        assert_eq!(s.host("b").unwrap().token, "token-b", "그사이 새로 로그인함");
        forget_token(&mut s, "b", "token-b");
        assert_eq!((s.host("a").unwrap().token.as_str(), s.host("b").unwrap().token.as_str()), ("token-a", ""));
    }
}
