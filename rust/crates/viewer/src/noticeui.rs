//! 원격 화면 창 위쪽의 안내: 한 번에 하나만 나온다.
//! - 같은 네트워크로도 연결할 수 있는데 원격 PC의 네트워크가 공용이라 막혀 있음 (허용 / 다음에)
//! - 이 기기의 중계 서버 설정을 원격 PC에 넘겨주기 (한 번 더 묻고, 기본은 취소)
//!
//! 여기서는 무엇을 보일지와 무엇을 할지만 정한다. 저절로 보내거나 바꾸는 것은 없다: 할 일(Do)은 단추를 눌렀을 때만 나온다.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::lang::{ko, t as tr};
use crate::net::Tls;
use crate::ways::Told;

/// 안내가 나오거나 바뀌고 이만큼은 누른 것을 넘긴다: 두 번 누르기의 두 번째나, 누르려는 사이에 바뀐 단추
const SETTLE: Duration = Duration::from_millis(700);
/// 원격 PC가 이만큼 지나도 답하지 않으면 그렇다고 알린다
const REPLY: Duration = Duration::from_secs(25);

/// 단추를 눌렀거나 원격 PC가 답해서 창이 해야 할 일
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Do {
    /// 이 네트워크를 허용해 달라고 원격 PC에 보낸다
    Allow(String),
    /// 이 네트워크는 다시 묻지 않게 적어 둔다
    SkipNet(String),
    /// 허용한 뒤 이 주소가 정말 응답하는지 본다
    Check(String),
    /// 중계 서버 설정을 보낸다
    Give,
    SkipRelay,
}

/// 로그인한 뒤 뒤에서 알아낸 것
pub(crate) enum Found {
    /// 없어진 길을 정리함
    Removed(Vec<String>),
    /// 같은 네트워크에 있는데 막혀 있음
    Blocked(Told),
    /// 중계 서버 설정을 넘겨주겠냐고 물어볼 차례
    Relay,
    /// 허용한 뒤 그 주소가 응답하는지
    Checked(String, bool),
}

/// 이 기기의 중계 서버 설정을 지금 접속한 PC에 넘겨줄 수 있는지 (열쇠가 들어 있어서 Debug를 두지 않는다)
#[derive(PartialEq)]
pub(crate) enum CanGive {
    /// 그 PC에 이미 있거나, 이 기기에 없거나, 그런 것을 모르는 예전 버전
    Hidden,
    No(&'static str),
    /// 보낼 연결 문자열 (로그에 남기지 않는다)
    Yes(String),
}

/// host_has: 로그인 응답의 relay_set, mine: 이 기기의 연결 문자열, pin: 그 PC의 저장된 인증서 지문.
/// 열쇠를 보내는 것이므로 이 접속이 저장된 지문의 인증서로 암호화돼 있을 때만 된다. 보일 때와 보내기 바로 앞에 모두 본다
pub(crate) fn can_give(host_has: Option<bool>, mine: &str, tls: &Tls, pin: &str) -> CanGive {
    let Ok(cfg) = relay::RelayCfg::parse(mine) else { return CanGive::Hidden };
    if host_has != Some(false) {
        return CanGive::Hidden;
    }
    match tls {
        Tls::Plain => {
            return CanGive::No(tr(
                "암호화하지 않는 연결(http)이라 중계 서버 설정을 넘겨줄 수 없습니다. https 주소로 접속하면 할 수 있습니다.",
                "This connection isn't encrypted (http), so the relay server setting can't be handed over. Connect with an https address instead.",
            ));
        }
        Tls::Pin(fp) if !pin.is_empty() && fp.iter().map(|b| format!("{b:02x}")).collect::<String>() == pin => {}
        _ => {
            return CanGive::No(tr(
                "이 PC의 저장된 인증서 지문으로 확인한 연결이 아니라서 중계 서버 설정을 넘겨줄 수 없습니다.",
                "This connection wasn't checked against the PC's saved certificate fingerprint, so the relay server setting can't be handed over.",
            ));
        }
    }
    let host = cfg.addr.rsplit_once(':').map_or(cfg.addr.as_str(), |(h, _)| h).trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified()) {
        return CanGive::No(tr(
            "이 기기의 중계 서버 주소가 이 기기 자신(127.0.0.1)이라 다른 PC에서는 쓸 수 없습니다. 설정에 밖에서 닿는 주소의 연결 문자열을 넣으세요.",
            "This device's relay server address points to this device itself (127.0.0.1), so another PC can't use it. In Settings, enter a relay string with an address that can be reached from outside.",
        ));
    }
    CanGive::Yes(cfg.string())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    Allow,
    Later,
    Ask,
    Give,
    Close,
}

/// 그릴 것: 제목, 글, 단추들(이름, 강조)
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NoticeView {
    pub title: String,
    pub text: String,
    pub buttons: Vec<(&'static str, bool)>,
    pub hover: Option<usize>,
    /// 몇 번째로 나온 안내인지. 그려진 것과 지금 것이 같을 때만 누른 것으로 친다
    pub serial: u32,
}

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Lan(Told),
    /// 허용을 부탁했음 (답을 들었는지)
    Allowing(Told, bool),
    Relay,
    /// 정말 넘겨줄지 한 번 더
    Confirm,
    /// 보냈음 (저장했다고 들었는지)
    Giving(bool),
    Done { title: String, text: String },
}

#[derive(Default)]
pub(crate) struct Notices {
    pub host: String,
    now: Option<Phase>,
    /// 지금 것이 끝나면 보일 것
    next: Option<Phase>,
    since: Option<Instant>,
    serial: u32,
    /// 이 창에서 이미 물어보고 답을 들음 (다시 연결될 때마다 또 묻지 않게)
    lan_asked: bool,
    relay_asked: bool,
    pub hover: Option<usize>,
}

impl Notices {
    /// 연결이 끊겼거나 새로 연결함: 묻던 것은 거둔다
    pub fn clear(&mut self) {
        let host = std::mem::take(&mut self.host);
        *self = Notices { host, lan_asked: self.lan_asked, relay_asked: self.relay_asked, serial: self.serial, ..Default::default() };
    }

    /// 막힌 네트워크를 물어볼 수 있는지 (한 번 답했거나 지금 묻고 있으면 아니다)
    pub fn wants_lan(&self) -> bool {
        !self.lan_asked && !matches!(self.now, Some(Phase::Lan(_)))
    }

    fn set(&mut self, p: Option<Phase>, now: Instant) {
        self.now = p.or_else(|| self.next.take());
        self.since = Some(now);
        self.serial = self.serial.wrapping_add(1);
        self.hover = None;
    }

    /// 그려진 안내(`serial`)가 아직 지금 것인지
    pub fn is_current(&self, serial: u32) -> bool {
        self.serial == serial
    }

    /// 겹쳐 뜨지 않게: 나와 있는 것이 있으면 그다음에
    fn show(&mut self, p: Phase, now: Instant) {
        if self.now.is_none() {
            self.set(Some(p), now);
        } else {
            self.next = Some(p);
        }
    }

    pub fn lan(&mut self, t: Told, now: Instant) {
        if !self.wants_lan() {
            return;
        }
        // 네트워크 안내가 먼저다 (중계 안내가 떠 있기만 하면 자리를 바꾼다)
        if self.now == Some(Phase::Relay) {
            self.next = self.now.take();
        }
        self.show(Phase::Lan(t), now);
    }

    pub fn relay(&mut self, now: Instant) {
        if !self.relay_asked && !matches!(self.now, Some(Phase::Relay | Phase::Confirm | Phase::Giving(_))) {
            self.show(Phase::Relay, now);
        }
    }

    /// 메뉴에서 고름: 바로 한 번 더 묻는다
    pub fn ask_give(&mut self, now: Instant) {
        if !self.busy() {
            self.next = self.next.take().filter(|p| *p != Phase::Relay);
            self.set(Some(Phase::Confirm), now);
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.now, Some(Phase::Allowing(..) | Phase::Giving(_)))
    }

    fn done(&mut self, title: &str, text: String, now: Instant) {
        self.set(Some(Phase::Done { title: title.into(), text }), now);
    }

    fn acts(&self) -> &'static [Act] {
        match self.now {
            Some(Phase::Lan(_)) => &[Act::Later, Act::Allow],
            Some(Phase::Relay) => &[Act::Later, Act::Ask],
            Some(Phase::Confirm) => &[Act::Give, Act::Close],
            Some(Phase::Done { .. }) => &[Act::Close],
            _ => &[],
        }
    }

    pub fn press(&mut self, i: usize, now: Instant) -> Option<Do> {
        let act = *self.acts().get(i)?;
        if self.since.is_some_and(|t| now.saturating_duration_since(t) < SETTLE) {
            return None;
        }
        self.lan_asked |= matches!(self.now, Some(Phase::Lan(_)));
        self.relay_asked |= matches!(self.now, Some(Phase::Relay | Phase::Confirm));
        match (act, self.now.take()?) {
            (Act::Allow, Phase::Lan(t)) => {
                let id = t.net.clone();
                self.set(Some(Phase::Allowing(t, false)), now);
                Some(Do::Allow(id))
            }
            (Act::Later, Phase::Lan(t)) => {
                self.set(None, now);
                Some(Do::SkipNet(t.net))
            }
            (Act::Later, _) => {
                self.set(None, now);
                Some(Do::SkipRelay)
            }
            (Act::Ask, _) => {
                self.set(Some(Phase::Confirm), now);
                None
            }
            (Act::Give, _) => {
                self.set(Some(Phase::Giving(false)), now);
                Some(Do::Give)
            }
            _ => {
                self.set(None, now);
                None
            }
        }
    }

    /// 원격 PC의 답 (allow_net_result). 됐다고 하거나 답이 늦었으면 정말 응답하는지 본다
    pub fn allowed(&mut self, m: &Value, now: Instant) -> Option<Do> {
        let Some(Phase::Allowing(t, false)) = &self.now else { return None };
        if m["net"] != t.net.as_str() {
            return None;
        }
        if m["ok"] == true || m["reason"] == "no_reply" {
            let t = t.clone();
            let url = t.url.clone();
            self.set(Some(Phase::Allowing(t, true)), now);
            return Some(Do::Check(url));
        }
        self.done(tr("허용하지 못했습니다", "Couldn't allow it"), text_of(m), now);
        None
    }

    /// 허용한 뒤 그 주소가 응답하는지 본 결과
    pub fn checked(&mut self, url: &str, up: bool, now: Instant) {
        if !matches!(&self.now, Some(Phase::Allowing(t, true)) if t.url == url) {
            return;
        }
        if up {
            self.done(
                tr("이제 같은 네트워크로도 연결됩니다", "The same network works now"),
                tr(
                    "다음부터 들락 창에서 '같은 네트워크'로 연결할 수 있습니다.",
                    "Next time you can choose 'Same network' in the Deullak window.",
                )
                .into(),
                now,
            );
        } else {
            self.done(
                tr("아직 응답하지 않습니다", "No answer yet"),
                tr(
                    "개인 네트워크로 바꿔 달라고 했지만 이 기기에서는 아직 닿지 않습니다. 공유기가 기기끼리의 연결을 막거나 다른 보안 프로그램이 막고 있을 수 있습니다.",
                    "The change to a private network was requested, but this device still can't reach it. The router may be blocking connections between devices, or other security software may be in the way.",
                )
                .into(),
                now,
            );
        }
    }

    /// 넘겨주기의 답 (give_relay_result): 저장했다는 것 먼저, 등록 결과는 나중에.
    /// listed: 그 들락 ID가 이 컴퓨터의 연결 방식 목록에 정말 들어갔는지
    pub fn given(&mut self, m: &Value, listed: bool, now: Instant) {
        if !matches!(self.now, Some(Phase::Giving(_))) {
            return;
        }
        if m["saved"] != true {
            return self.done(tr("저장하지 못했습니다", "It was not saved"), text_of(m), now);
        }
        match m["state"].as_str() {
            Some("connected") => {
                let id = m["id"].as_str().map(relay::proto::format_id).unwrap_or_default();
                let mut text = if ko() {
                    format!("이제 들락 ID({id})로 어디서나 연결할 수 있습니다.")
                } else {
                    format!("You can now connect from anywhere with Deullak ID {id}.")
                };
                if listed {
                    text += tr(" 연결 방식 목록에 넣었습니다.", " It was added to the connection methods.");
                }
                self.done(tr("중계 서버에 등록됐습니다", "Registered with the relay server"), text, now);
            }
            Some("connecting") => self.set(Some(Phase::Giving(true)), now),
            _ => {
                let why = m["msg"].as_str().unwrap_or("");
                let text = if ko() {
                    format!("{why}\n설정은 저장했습니다. 원격 PC가 계속 다시 시도하고, 등록되면 들락 ID가 목록에 생깁니다.")
                } else {
                    format!("{why}\nThe setting was saved. The remote PC keeps trying, and its Deullak ID appears in the list once it's registered.")
                };
                self.done(tr("저장했지만 아직 등록되지 않았습니다", "Saved, but not registered yet"), text.trim_start().to_string(), now);
            }
        }
    }

    /// 보내지 않았음 (암호화하지 않는 연결 등)
    pub fn not_given(&mut self, why: String, now: Instant) {
        self.done(tr("넘겨주지 않았습니다", "Nothing was handed over"), why, now);
    }

    /// 답이 너무 늦음
    pub fn tick(&mut self, now: Instant) {
        if !self.since.is_some_and(|t| now.saturating_duration_since(t) > REPLY) {
            return;
        }
        match self.now {
            Some(Phase::Giving(true)) => self.given(&serde_json::json!({"saved": true, "state": "error"}), false, now),
            Some(Phase::Giving(false) | Phase::Allowing(..)) => self.done(
                tr("원격 PC가 답하지 않습니다", "The remote PC didn't answer"),
                tr("잠시 뒤 다시 해 보세요.", "Try again in a moment.").into(),
                now,
            ),
            _ => {}
        }
    }

    pub fn view(&self) -> Option<NoticeView> {
        let host = if self.host.is_empty() { tr("원격 PC", "The remote PC") } else { &self.host };
        let (title, text) = match self.now.as_ref()? {
            Phase::Lan(t) => {
                let net = if t.name.is_empty() { String::new() } else { format!("({})", t.name) };
                let text = if ko() {
                    format!("지금은 {host}에서 이 네트워크{net}를 공용으로 보고 있어 막혀 있습니다. 집이나 사무실처럼 믿을 수 있는 네트워크일 때만 허용하세요.")
                } else {
                    format!("It's blocked because {host} treats this network {net} as public. Allow it only on a network you trust, such as your home or office.").replace("  ", " ")
                };
                (tr("같은 네트워크로도 연결할 수 있습니다", "You can also connect over the same network").to_string(), text)
            }
            Phase::Allowing(_, false) => (tr("허용하는 중…", "Allowing…").into(), String::new()),
            Phase::Allowing(_, true) => (tr("이제 연결되는지 확인하는 중…", "Checking that it works now…").into(), String::new()),
            Phase::Relay => {
                let text = if ko() {
                    format!("{host}에는 중계 서버가 설정돼 있지 않습니다. 이 기기의 설정을 넘겨주면 Tailscale이나 같은 네트워크가 아니어도 들락 ID로 연결할 수 있습니다. 내 PC일 때만 넘겨주세요.")
                } else {
                    format!("{host} has no relay server set up. If you hand over this device's setting, you can connect with a Deullak ID even without Tailscale or the same network. Do this only for your own PC.")
                };
                (tr("밖에서도 연결할 수 있게 할까요?", "Connect from anywhere?").into(), text)
            }
            Phase::Confirm => {
                let text = if ko() {
                    format!("{host}에 이 기기의 중계 서버 설정을 넘겨줍니다. 이 설정은 내 중계 서버의 열쇠입니다. 내 PC에만 넘겨주세요.")
                } else {
                    format!("This hands over this device's relay server setting to {host}. The setting is the key to your relay server. Give it only to your own PCs.")
                };
                (tr("정말 넘겨줄까요?", "Hand it over?").into(), text)
            }
            Phase::Giving(false) => (tr("넘겨주는 중…", "Handing it over…").into(), String::new()),
            Phase::Giving(true) => (tr("저장했습니다. 중계 서버에 등록하는 중…", "Saved. Registering with the relay server…").into(), String::new()),
            Phase::Done { title, text } => (title.clone(), text.clone()),
        };
        let buttons = self.acts().iter().map(|a| match a {
            Act::Allow => (tr("허용", "Allow"), true),
            Act::Later => (tr("다음에", "Not now"), false),
            Act::Ask => (tr("넘겨주기…", "Hand over…"), true),
            Act::Give => (tr("넘겨주기", "Hand over"), false),
            // 정말 넘겨줄지 물을 때는 취소가 기본이다
            Act::Close if self.now == Some(Phase::Confirm) => (tr("취소", "Cancel"), true),
            Act::Close => (tr("닫기", "Close"), true),
        });
        Some(NoticeView { title, text, buttons: buttons.collect(), hover: self.hover, serial: self.serial })
    }
}

fn text_of(m: &Value) -> String {
    let s = m["msg"].as_str().unwrap_or("").trim();
    if s.is_empty() { tr("이유를 알 수 없습니다.", "The reason is unknown.").into() } else { s.chars().take(400).collect() }
}

/// 나올 수 있는 모양들 (그림을 그려 보는 시험용, render.rs)
#[cfg(test)]
pub(crate) fn samples() -> Vec<(&'static str, NoticeView)> {
    let t = Instant::now();
    let told = Told { url: "https://192.0.2.5:8443".into(), net: "n".into(), name: "KT_GiGA_5G_0000".into(), public: true, ..Default::default() };
    let mut out = Vec::new();
    let mut add = |name, f: &dyn Fn(&mut Notices)| {
        let mut n = Notices { host: tr("거실 노트북", "LIVING-ROOM").into(), ..Default::default() };
        f(&mut n);
        out.push((name, n.view().unwrap()));
    };
    let later = |i: u32| t + SETTLE * 2 * i;
    let sorry = tr(
        "Windows가 바꿔 주지 않았습니다. 호스팅하는 PC의 Windows 설정 > 네트워크 및 인터넷에서 연결된 네트워크의 속성을 열고 '개인 네트워크'를 고르세요.",
        "Windows didn't make the change. On the hosting PC, open Windows Settings > Network & internet, open the properties of the connected network and choose 'Private network'.",
    );
    add("lan", &|n| n.lan(told.clone(), t));
    let allowing = |n: &mut Notices| {
        n.lan(told.clone(), t);
        n.press(1, later(1));
    };
    add("allowing", &allowing);
    for (name, up) in [("lanok", true), ("lanno", false)] {
        add(name, &|n| {
            allowing(n);
            n.allowed(&serde_json::json!({"net": "n", "ok": true}), t);
            n.checked(&told.url, up, t);
        });
    }
    add("lanfail", &|n| {
        allowing(n);
        n.allowed(&serde_json::json!({"net": "n", "ok": false, "reason": "failed", "msg": sorry}), t);
    });
    add("relay", &|n| n.relay(t));
    add("confirm", &|n| n.ask_give(t));
    let giving = |n: &mut Notices| {
        n.ask_give(t);
        n.press(0, later(1));
    };
    add("given", &|n| {
        giving(n);
        n.given(&serde_json::json!({"saved": true, "state": "connected", "id": "123456789"}), true, t);
    });
    add("notyet", &|n| {
        giving(n);
        n.given(&serde_json::json!({"saved": true, "state": "error", "msg": relay::RelayError::Denied.text(ko())}), false, t);
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const URL: &str = "https://192.0.2.5:8443";

    fn told() -> Told {
        Told { url: URL.into(), net: "home".into(), public: true, ..Default::default() }
    }

    fn at(i: u32) -> Instant {
        static T: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *T.get_or_init(Instant::now) + Duration::from_secs(i as u64)
    }

    /// 지금 나와 있는 단추들 (강조된 것은 *)
    fn buttons(n: &Notices) -> String {
        n.view().map(|v| v.buttons.iter().map(|(b, main)| format!("{}{b} ", if *main { "*" } else { "" })).collect()).unwrap_or_default()
    }

    /// 다른 창에서 새로 본 것처럼: 이미 물어본 것을 잊는다
    fn forget(n: &mut Notices) {
        (n.lan_asked, n.relay_asked) = (false, false);
    }

    /// 중계 서버의 열쇠는 저장된 지문의 인증서로 암호화한 연결에만, 없다고 알린 PC에만 보낸다
    #[test]
    fn the_relay_string_is_only_for_a_pinned_connection_and_a_host_without_one() {
        let key = relay::proto::new_key();
        let s = format!("relay.example.com:8444#{key}");
        let (fp, pin) = ([0xabu8; 32], "ab".repeat(32));
        let yes = CanGive::Yes(s.clone());
        assert!(can_give(Some(false), &s, &Tls::Pin(fp), &pin) == yes);
        // 이미 있음, 알려 주지 않는 예전 버전, 이 기기에 설정이 없거나 틀림
        for (has, mine) in [(Some(true), s.as_str()), (None, &s), (Some(false), ""), (Some(false), "relay.example.com:8444")] {
            assert!(can_give(has, mine, &Tls::Pin(fp), &pin) == CanGive::Hidden);
        }
        // http, 정식 인증서(저장된 지문이 없음), 지문이 없거나 다름: 까닭만 보인다
        for (tls, pin) in [(Tls::Plain, pin.as_str()), (Tls::Verify, ""), (Tls::Pin(fp), ""), (Tls::Pin([0xac; 32]), &pin)] {
            assert!(matches!(can_give(Some(false), &s, &tls, pin), CanGive::No(_)));
        }
        // 이 기기 자신을 가리키는 주소는 다른 PC에서 쓸 수 없다
        for host in ["127.0.0.1:8444", "localhost:8444", "[::1]:8444"] {
            assert!(matches!(can_give(Some(false), &format!("{host}#{key}"), &Tls::Pin(fp), &pin), CanGive::No(_)), "{host}");
        }
    }

    #[test]
    fn allowing_asks_first_and_then_checks() {
        let mut n = Notices::default();
        assert_eq!(n.view(), None);
        n.lan(told(), at(0));
        assert_eq!(buttons(&n), format!("{} *{} ", tr("다음에", "Not now"), tr("허용", "Allow")));
        // 다음에: 그 네트워크를 적어 두고 닫는다
        assert_eq!((n.press(0, at(1)), n.view()), (Some(Do::SkipNet("home".into())), None));
        n.clear();
        n.lan(told(), at(2));
        assert_eq!(n.view(), None, "다시 연결돼도 같은 창에서 또 묻지 않는다");
        forget(&mut n);
        n.lan(told(), at(2));
        assert_eq!(n.press(1, at(3)), Some(Do::Allow("home".into())));
        // 묻지 않은 네트워크의 답, 두 번 온 답은 넘긴다
        assert_eq!(n.allowed(&json!({"net": "other", "ok": true}), at(4)), None);
        assert_eq!(n.allowed(&json!({"net": "home", "ok": true}), at(4)), Some(Do::Check(URL.into())));
        assert_eq!(n.allowed(&json!({"net": "home", "ok": true}), at(4)), None);
        n.checked("https://192.0.2.9:8443", true, at(5));
        assert!(n.busy());
        n.checked(URL, true, at(5));
        assert_eq!(n.view().unwrap().title, tr("이제 같은 네트워크로도 연결됩니다", "The same network works now"));
        assert_eq!((n.press(0, at(6)), n.view()), (None, None));
        // 바꿔 달라고는 했지만 응답하지 않으면 됐다고 하지 않는다. 답이 늦은 것도 확인해 본다
        forget(&mut n);
        n.lan(told(), at(7));
        n.press(1, at(8));
        assert_eq!(n.allowed(&json!({"net": "home", "ok": false, "reason": "no_reply"}), at(9)), Some(Do::Check(URL.into())));
        n.checked(URL, false, at(10));
        assert_eq!(n.view().unwrap().title, tr("아직 응답하지 않습니다", "No answer yet"));
        // 할 수 없다고 하면 그 까닭을 보인다
        n.press(0, at(11));
        forget(&mut n);
        n.lan(told(), at(12));
        n.press(1, at(13));
        assert_eq!(n.allowed(&json!({"net": "home", "ok": false, "reason": "no_right", "msg": "까닭"}), at(14)), None);
        assert_eq!(n.view().unwrap().text, "까닭");
    }

    #[test]
    fn handing_over_the_relay_takes_two_presses_and_cancel_is_the_default() {
        let mut n = Notices::default();
        n.relay(at(0));
        assert_eq!(n.press(1, at(1)), None, "첫 단추는 묻기만 한다");
        assert_eq!(buttons(&n), format!("{} *{} ", tr("넘겨주기", "Hand over"), tr("취소", "Cancel")));
        // 두 번 누르기의 두 번째가 넘겨주기를 누르지 않는다
        assert_eq!(n.press(0, at(1) + SETTLE / 2), None);
        assert_eq!((n.press(1, at(2)), n.view()), (None, None));
        n.ask_give(at(3));
        assert_eq!(n.press(0, at(4)), Some(Do::Give));
        // 저장했다는 것과 등록됐다는 것은 다르다
        n.given(&json!({"saved": true, "state": "connecting"}), false, at(5));
        assert!(n.busy() && buttons(&n).is_empty());
        n.given(&json!({"saved": true, "state": "error", "msg": "까닭"}), false, at(6));
        let v = n.view().unwrap();
        assert!(v.title == tr("저장했지만 아직 등록되지 않았습니다", "Saved, but not registered yet") && v.text.contains("까닭"));
        n.given(&json!({"saved": false}), false, at(7));
        assert_eq!(n.view().unwrap(), v, "끝난 뒤의 답");
        n.ask_give(at(8));
        n.press(0, at(9));
        n.given(&json!({"saved": false, "msg": "이미 있음"}), false, at(10));
        assert_eq!(n.view().unwrap().title, tr("저장하지 못했습니다", "It was not saved"));
        n.ask_give(at(11));
        n.press(0, at(12));
        // 목록에 정말 들어갔을 때만 넣었다고 한다
        let added = tr("연결 방식 목록에 넣었습니다", "added to the connection methods");
        for listed in [false, true] {
            n.now = Some(Phase::Giving(true));
            n.given(&json!({"saved": true, "state": "connected", "id": "123456789"}), listed, at(13));
            let text = n.view().unwrap().text;
            assert!(text.contains("123 456 789") && text.contains(added) == listed, "{text}");
        }
        // 이미 답했으면 다시 묻지 않는다. 다음에
        n.press(0, at(14));
        n.relay(at(15));
        assert_eq!(n.view(), None);
        forget(&mut n);
        n.relay(at(15));
        assert_eq!((n.press(0, at(16)), n.view()), (Some(Do::SkipRelay), None));
    }

    #[test]
    fn one_notice_at_a_time_and_no_answer_is_told() {
        let mut n = Notices::default();
        let title = |n: &Notices| n.view().map(|v| v.title);
        let lan = Some(tr("같은 네트워크로도 연결할 수 있습니다", "You can also connect over the same network").to_string());
        let relay = Some(tr("밖에서도 연결할 수 있게 할까요?", "Connect from anywhere?").to_string());
        // 중계 안내가 먼저 떠 있어도 네트워크 안내가 앞선다. 끝나면 이어서 나온다
        for relay_first in [true, false] {
            n.clear();
            forget(&mut n);
            if relay_first {
                n.relay(at(0));
            }
            n.lan(told(), at(0));
            if !relay_first {
                n.relay(at(0));
            }
            assert_eq!(title(&n), lan);
            n.press(0, at(1 + u32::from(!relay_first) * 2));
            assert_eq!(title(&n), relay);
        }
        // 누르려는 사이에 바뀌었으면 누르지 않은 것이다 ('넘겨주기…'를 누르려다 '허용'을 누르지 않게)
        n.clear();
        forget(&mut n);
        n.relay(at(5));
        let drawn = n.view().unwrap().serial;
        assert!(n.is_current(drawn));
        n.lan(told(), at(8));
        assert!(!n.is_current(drawn));
        assert_eq!((n.press(1, at(8) + SETTLE / 2), title(&n)), (None, lan));
        assert_eq!(n.press(1, at(9)), Some(Do::Allow("home".into())));
        // 하던 일이 있으면 메뉴에서 골라도 끼어들지 않는다
        n.clear();
        forget(&mut n);
        n.lan(told(), at(10));
        n.press(1, at(11));
        n.ask_give(at(12));
        assert!(n.busy());
        // 답이 없으면 그렇다고 알린다. 저장은 했다고 들었으면 저장했다고 말한다
        n.tick(at(11) + REPLY);
        assert!(n.busy());
        n.tick(at(12) + REPLY);
        assert_eq!(title(&n).unwrap(), tr("원격 PC가 답하지 않습니다", "The remote PC didn't answer"));
        n.ask_give(at(50));
        n.press(0, at(51));
        n.given(&json!({"saved": true, "state": "connecting"}), false, at(52));
        n.tick(at(53) + REPLY);
        assert_eq!(title(&n).unwrap(), tr("저장했지만 아직 등록되지 않았습니다", "Saved, but not registered yet"));
        // 끊기면 거둔다
        n.host = "PC".into();
        n.clear();
        assert_eq!((n.view(), n.host.as_str()), (None, "PC"));
    }
}
