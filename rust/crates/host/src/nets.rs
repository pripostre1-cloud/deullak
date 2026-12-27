//! 이 PC의 주소마다 그 카드가 붙은 Windows 네트워크가 공용인지 읽고, 사용자가 허용한 네트워크 하나만 개인 네트워크로 바꾼다.
//!
//! 들락의 방화벽 규칙은 개인 네트워크만 연다(install.rs의 firewall_set). 그래서 와이파이가 공용 네트워크면 주소를 알려 줘도
//! 다른 기기는 닿지 못한다. 규칙을 공용까지 넓히면 카페 같은 곳에서도 열리므로, 믿는 네트워크만 개인으로 바꾸게 한다.
//! 읽기는 누구나 되고, 바꾸기는 관리자 권한(서비스)만 된다. 저절로 바꾸는 곳은 없다.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use viewer::lang::Lang;

use crate::addrs::Addr;
use crate::config::HostConfig;
use crate::pipe::{PipeError, PipeErrorKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Public,
    Private,
    /// 회사 도메인 (건드리지 않는다)
    Domain,
}

/// 이 PC가 지금 붙어 있는 네트워크 하나
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Net {
    /// Windows가 이 네트워크에 붙인 GUID로 만든 이름표 (이 PC 안에서만 뜻이 있다)
    pub id: String,
    /// Windows에 보이는 이름 (보통 와이파이 이름)
    pub name: String,
    pub kind: Kind,
}

/// 이 PC의 주소와 네트워크 (시험에서는 fake::Fake)
pub trait Nets: Send + Sync {
    fn addrs(&self) -> Vec<Addr>;
    /// 지금 붙어 있는 네트워크들: (카드 GUID, 네트워크). 알 수 없으면 빈 목록
    fn nets(&self) -> Vec<(String, Net)>;
    /// 이 네트워크를 개인으로 (확인은 `allow`가 한다)
    fn set_private(&self, id: &str) -> Result<(), String>;
    /// 화면 에이전트가 서비스에 `allow`를 부탁한다 → 제어 파이프의 답
    fn ask_service(&self, id: &str, lang: Lang) -> Result<Value, PipeError>;
}

/// 이 PC의 네트워크. 시험 빌드에서는 언제나 가짜를 써서 진짜 설정이 바뀌지 않는다
#[cfg(not(any(test, feature = "test-gpu")))]
pub fn nets(_port: u16) -> Arc<dyn Nets> {
    Arc::new(win::Windows)
}

#[cfg(any(test, feature = "test-gpu"))]
pub fn nets(port: u16) -> Arc<dyn Nets> {
    fake::of(port)
}

/// 개인 네트워크로 바꾸지 못한 이유
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    /// 그 네트워크에 더는 붙어 있지 않다
    Gone,
    /// 이 호스트가 받는 주소가 없는 네트워크
    NotOurs,
    Domain,
    /// 서비스 없이 실행 중이라 권한이 없다
    NoRight,
    /// Windows가 바꿔 주지 않았다 (회사 정책 등)
    Failed,
}

impl Refuse {
    pub fn code(self) -> &'static str {
        match self {
            Refuse::Gone => "gone",
            Refuse::NotOurs => "not_ours",
            Refuse::Domain => "domain",
            Refuse::NoRight => "no_right",
            Refuse::Failed => "failed",
        }
    }

    pub fn text(self, lang: Lang) -> &'static str {
        match self {
            Refuse::Gone => lang.pick(
                "그사이 네트워크가 바뀌어서 그대로 두었습니다.",
                "The network has changed since then, so nothing was changed.",
            ),
            Refuse::NotOurs => lang.pick(
                "들락이 이 네트워크로는 연결을 받지 않으므로 그대로 두었습니다.",
                "Deullak doesn't accept connections over this network, so nothing was changed.",
            ),
            Refuse::Domain => lang.pick(
                "회사 도메인 네트워크라서 바꾸지 않았습니다. 네트워크 관리자에게 물어보세요.",
                "This is a company domain network, so it was not changed. Ask your network administrator.",
            ),
            Refuse::NoRight => lang.pick(
                "호스팅을 설치하지 않고 실행 중이라 들락에는 바꿀 권한이 없습니다. 호스팅하는 PC의 Windows 설정 > 네트워크 및 인터넷에서 연결된 네트워크의 속성을 열고 '개인 네트워크'를 고르세요.",
                "Hosting is running without being installed, so Deullak has no permission to change this. On the hosting PC, open Windows Settings > Network & internet, open the properties of the connected network and choose 'Private network'.",
            ),
            Refuse::Failed => lang.pick(
                "Windows가 바꿔 주지 않았습니다. 호스팅하는 PC의 Windows 설정 > 네트워크 및 인터넷에서 연결된 네트워크의 속성을 열고 '개인 네트워크'를 고르세요.",
                "Windows didn't make the change. On the hosting PC, open Windows Settings > Network & internet, open the properties of the connected network and choose 'Private network'.",
            ),
        }
    }
}

/// 이름표가 `id`인 네트워크 하나만 개인으로 바꾼다. 지금 붙어 있고 이 설정(`cfg`)이 알려 주는 주소가 있는 공용 네트워크일 때만이고,
/// 바뀐 것을 다시 읽어 확인한다 → 바꾼 네트워크의 이름
pub fn allow(nets: &dyn Nets, cfg: &HostConfig, id: &str) -> Result<String, Refuse> {
    let list = nets.nets();
    let find = |list: Vec<(String, Net)>| list.into_iter().map(|(_, n)| n).find(|n| !id.is_empty() && n.id == id);
    let net = find(list.clone()).ok_or(Refuse::Gone)?;
    if !Told::new(cfg, false, &nets.addrs(), &list).addrs.iter().any(|a| a["net"] == id) {
        return Err(Refuse::NotOurs);
    }
    match net.kind {
        Kind::Private => return Ok(net.name),
        Kind::Domain => return Err(Refuse::Domain),
        Kind::Public => {}
    }
    if let Err(e) = nets.set_private(id) {
        warn!("네트워크를 개인으로 바꾸지 못함: {e}");
        return Err(Refuse::Failed);
    }
    match find(nets.nets()) {
        Some(n) if n.kind == Kind::Private => {
            info!("사용자가 허용해서 네트워크 하나를 공용에서 개인으로 바꿈: {}", net.name);
            Ok(net.name)
        }
        Some(_) => Err(Refuse::Failed),
        None => Err(Refuse::Gone),
    }
}

/// 제어 파이프의 답
pub fn allow_reply(nets: &dyn Nets, cfg: &HostConfig, id: &str, lang: Lang) -> Value {
    match allow(nets, cfg, id) {
        Ok(name) => json!({"ok": true, "name": name}),
        Err(e) => json!({"ok": false, "code": e.code(), "error": e.text(lang)}),
    }
}

/// 보기에서 '허용'을 눌렀을 때의 답 `allow_net_result`. `told`: 이 접속에 공용이라고 알린 네트워크들 —
/// 그 밖의 것은 서비스에 묻지도 않는다
pub fn allow_for_viewer(nets: &dyn Nets, id: &str, told: &HashSet<String>, can_control: bool, lang: Lang) -> Value {
    let reply = |reason: &str, msg: &str| json!({"t": "allow_net_result", "net": id, "ok": reason == "ok", "reason": reason, "msg": msg});
    let refuse = |r: Refuse| reply(r.code(), r.text(lang));
    if !can_control {
        return reply("denied", lang.pick("조작 권한이 없는 접속입니다.", "This connection does not have control permission."));
    }
    if !told.contains(id) {
        return refuse(Refuse::Gone);
    }
    match nets.ask_service(id, lang) {
        Ok(v) if v["ok"] == true => reply("ok", ""),
        Ok(v) => reply(v["code"].as_str().unwrap_or("failed"), v["error"].as_str().unwrap_or(Refuse::Failed.text(lang))),
        Err(e) if e.kind == PipeErrorKind::NoService => refuse(Refuse::NoRight),
        // 부탁은 갔는데 답이 없으면 이미 바뀌었을 수도 있다 → 보기가 응답하는지 다시 확인한다
        Err(e) => {
            warn!("네트워크 허용: 서비스의 답을 받지 못함 ({e})");
            reply("no_reply", &e.msg)
        }
    }
}

/// 로그인한 기기에 알려 주는 길들: `auth_ok`와 `routes` 메시지에 싣는다
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Told {
    pub routes: Vec<String>,
    /// 주소마다 덧붙이는 것 (예전 보기는 이 칸을 보지 않는다):
    /// - place: 그 주소의 자리(카드 + 네트워크). 같은 자리의 주소가 바뀌면 예전 주소는 없어진 길이다
    /// - mac, prefix: 보는 기기가 정말 같은 네트워크에 있는지 확인할 때 쓴다
    /// - net, name, public: 붙어 있는 네트워크와 그것이 공용인지 (모르면 없음)
    addrs: Vec<Value>,
    /// 이 PC가 공용이라고 알린 네트워크들
    pub public: Vec<String>,
}

impl Told {
    pub fn new(cfg: &HostConfig, relay: bool, addrs: &[Addr], nets: &[(String, Net)]) -> Told {
        let ips: Vec<_> = addrs.iter().map(|a| a.ip).collect();
        let mut t = Told { routes: crate::server::routes_from(cfg, relay, &ips), ..Default::default() };
        let scheme = if cfg.tls { "https" } else { "http" };
        for a in addrs {
            let url = format!("{scheme}://{}:{}", a.ip, cfg.port);
            if !t.routes.contains(&url) {
                continue;
            }
            let mut v = json!({"url": url});
            match a.mac {
                Some(mac) if !a.tailscale => {
                    let net = nets.iter().find(|(guid, _)| guid.eq_ignore_ascii_case(&a.guid)).map(|(_, n)| n);
                    v["mac"] = mac.to_string().into();
                    v["prefix"] = a.prefix.into();
                    if let Some(n) = net {
                        v["place"] = tag(&format!("{mac}|{}", n.id)).into();
                        v["net"] = n.id.clone().into();
                        v["name"] = n.name.clone().into();
                        v["public"] = (n.kind == Kind::Public).into();
                        if n.kind == Kind::Public && !t.public.contains(&n.id) {
                            t.public.push(n.id.clone());
                        }
                    }
                }
                // Tailscale 카드에는 MAC이 없다 (통신사가 같은 대역을 쓰는 휴대폰 회선과 구분한다)
                None if a.tailscale => v["place"] = "tailscale".into(),
                _ => continue,
            }
            t.addrs.push(v);
        }
        t
    }

    /// `auth_ok`나 `routes` 메시지에 싣는다
    pub fn put(&self, msg: &mut Value) {
        msg["routes"] = self.routes.clone().into();
        if !self.addrs.is_empty() {
            msg["addrs"] = self.addrs.clone().into();
        }
    }
}

/// 막힐 수 있는 읽기 하나. 앞에서 시작한 것이 끝나지 않았으면 새로 시작하지 않고 그것을 같이 기다린다
/// (Windows가 답하지 않을 때 다시 읽을 때마다 스레드가 쌓이지 않게)
#[derive(Default)]
struct Single<T>(Mutex<Reading<T>>);

#[derive(Default)]
struct Reading<T> {
    now: Option<watch::Receiver<Option<T>>>,
    /// 그 앞에 마지막으로 읽은 것
    before: Option<T>,
}

impl<T: Clone + Send + Sync + 'static> Single<T> {
    /// `wait`까지 읽지 못하면 Err(전에 읽은 것). 시작한 읽기는 뒤에서 이어진다
    async fn read(&self, wait: Duration, f: impl FnOnce() -> T + Send + 'static) -> Result<T, Option<T>> {
        let mut rx = {
            let mut r = self.0.lock().unwrap_or_else(|e| e.into_inner());
            // (읽다가 죽었으면 보내는 쪽이 사라져 has_changed가 오류다)
            match r.now.as_ref().filter(|rx| rx.borrow().is_none() && rx.has_changed().is_ok()) {
                Some(rx) => rx.clone(),
                None => {
                    let last = r.now.take().and_then(|rx| rx.borrow().clone());
                    r.before = last.or(r.before.take());
                    let (tx, rx) = watch::channel(None);
                    tokio::task::spawn_blocking(move || tx.send(Some(f())));
                    r.now.insert(rx).clone()
                }
            }
        };
        let got = tokio::time::timeout(wait, rx.wait_for(Option::is_some)).await.ok().and_then(|r| r.ok()?.clone());
        got.ok_or_else(|| self.0.lock().unwrap_or_else(|e| e.into_inner()).before.clone())
    }
}

/// 이 PC에 닿는 길들을 비동기로 읽는다. 기다리는 동안 다른 접속을 막지 않는다
#[derive(Default)]
pub struct Reader {
    addrs: Single<Vec<Addr>>,
    kinds: Single<Vec<(String, Net)>>,
}

impl Reader {
    /// `wait`까지 네트워크 종류를 읽지 못하면 주소만 (예전 종류를 말하면 이미 허용한 것을 또 묻게 된다).
    /// 주소도 읽지 못하면 전에 읽은 주소로, 그것도 없으면 빈 것 (보기는 빈 목록이면 아무것도 지우지 않는다)
    pub async fn told(&self, nets: &Arc<dyn Nets>, cfg: &HostConfig, relay: bool, wait: Duration) -> Told {
        let (a, k) = (nets.clone(), nets.clone());
        let (addrs, kinds) = tokio::join!(self.addrs.read(wait, move || a.addrs()), self.kinds.read(wait, move || k.nets()));
        match addrs.or_else(|before| before.ok_or(())) {
            Ok(addrs) => Told::new(cfg, relay, &addrs, &kinds.unwrap_or_default()),
            Err(()) => Told::default(),
        }
    }
}

/// 짧은 이름표 (GUID나 MAC을 그대로 쓰지 않게)
fn tag(s: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("deullak-net|{s}").as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// 네트워크 이름을 보여 줄 수 있는 모양으로
fn clean_name(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string()
}

/// 이 PC의 호스팅 탭에 보여 줄 공용 네트워크들: (주소, 네트워크)
pub fn public_here(nets: &dyn Nets) -> Vec<(std::net::Ipv4Addr, Net)> {
    let list = nets.nets();
    let net = |a: &Addr| list.iter().find(|(g, n)| n.kind == Kind::Public && g.eq_ignore_ascii_case(&a.guid)).map(|(_, n)| n.clone());
    nets.addrs().iter().filter(|a| !a.tailscale).filter_map(|a| Some((a.ip, net(a)?))).collect()
}

pub mod win {
    use super::*;
    use windows::Win32::Networking::NetworkListManager::*;
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};

    pub struct Windows;

    struct Com(bool);

    impl Com {
        fn enter() -> Com {
            // (다른 방식으로 이미 연 스레드여도 쓸 수 있다. 그때는 닫지 않는다)
            Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// 지금 붙어 있는 네트워크들. `f`가 돌려준 것만 모은다
    fn each<T>(mut f: impl FnMut(&INetworkConnection, &INetwork, String) -> windows::core::Result<T>) -> windows::core::Result<Vec<T>> {
        let mut out = Vec::new();
        unsafe {
            let m: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
            let list = m.GetNetworkConnections()?;
            // (고장 난 드라이버가 끝없이 돌려주더라도 멈추게)
            for _ in 0..64 {
                let mut one = [None];
                let mut n = 0;
                let _ = list.Next(&mut one, Some(&mut n));
                let [Some(c)] = one else { break };
                if !c.IsConnected().is_ok_and(|b| b.as_bool()) {
                    continue;
                }
                let Ok(net) = c.GetNetwork() else { continue };
                let Ok(id) = net.GetNetworkId() else { continue };
                out.extend(f(&c, &net, tag(&format!("{id:?}"))));
            }
        }
        Ok(out)
    }

    impl Nets for Windows {
        fn addrs(&self) -> Vec<Addr> {
            crate::addrs::local_ipv4s()
        }

        fn nets(&self) -> Vec<(String, Net)> {
            let _com = Com::enter();
            each(|c, net, id| unsafe {
                let kind = match net.GetCategory()? {
                    NLM_NETWORK_CATEGORY_PUBLIC => Kind::Public,
                    NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED => Kind::Domain,
                    _ => Kind::Private,
                };
                let name = net.GetName().map(|n| clean_name(&n.to_string())).unwrap_or_default();
                Ok((format!("{{{:?}}}", c.GetAdapterId()?), Net { id, name, kind }))
            })
            .unwrap_or_default()
        }

        fn set_private(&self, id: &str) -> Result<(), String> {
            let _com = Com::enter();
            let done = each(|_, net, got| {
                let public = got == id && unsafe { net.GetCategory() }? == NLM_NETWORK_CATEGORY_PUBLIC;
                Ok(public.then(|| unsafe { net.SetCategory(NLM_NETWORK_CATEGORY_PRIVATE) }))
            });
            // (카드 두 개가 같은 네트워크에 붙어 있으면 처음 것에서 이미 바뀌어 하나만 남는다)
            match done.map_err(|e| e.to_string())?.into_iter().flatten().next() {
                Some(r) => r.map_err(|e| e.to_string()),
                None => Err("그 네트워크가 없음".into()),
            }
        }

        fn ask_service(&self, id: &str, lang: Lang) -> Result<Value, PipeError> {
            if !crate::user::is_system() {
                return Err(PipeError { kind: PipeErrorKind::NoService, msg: String::new() });
            }
            let req = json!({"cmd": "allow_net", "net": id, "lang": lang.code()});
            crate::pipe::request_timeout(&req, Duration::from_secs(10))
        }
    }
}

/// 시험용: 지어낸 주소와 네트워크. 바꾸라고 한 것을 적어 둔다
#[cfg(any(test, feature = "test-gpu"))]
pub mod fake {
    use super::*;

    #[derive(Clone, Debug, Default)]
    pub struct Seen {
        pub addrs: Vec<Addr>,
        pub nets: Vec<(String, Net)>,
        /// 개인으로 바꾸라고 한 네트워크들
        pub set: Vec<String>,
        /// 바꿔 주지 않는 Windows (정책)
        pub refuses: bool,
        /// 바꿨다고 하고 그대로인 Windows
        pub lies: bool,
        /// 호스팅이 설치돼 있어 서비스가 바꿔 줄 수 있음
        pub service: bool,
        /// 주소가 바뀌는 도중: 읽을 때마다 마지막 주소가 있다가 없다가 한다
        pub flicker: bool,
        off: bool,
    }

    #[derive(Default)]
    pub struct Fake(Mutex<Seen>);

    impl Fake {
        pub fn seen(&self) -> Seen {
            self.0.lock().unwrap().clone()
        }

        pub fn change(&self, f: impl FnOnce(&mut Seen)) {
            f(&mut self.0.lock().unwrap());
        }
    }

    impl Nets for Fake {
        fn addrs(&self) -> Vec<Addr> {
            let mut s = self.0.lock().unwrap();
            let last = if s.flicker && s.off { s.addrs.len() - 1 } else { s.addrs.len() };
            s.off = !s.off;
            s.addrs[..last].to_vec()
        }

        fn nets(&self) -> Vec<(String, Net)> {
            self.seen().nets
        }

        fn set_private(&self, id: &str) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.set.push(id.to_string());
            if s.refuses {
                return Err("시험".into());
            }
            if !s.lies {
                s.nets.iter_mut().filter(|(_, n)| n.id == id).for_each(|(_, n)| n.kind = Kind::Private);
            }
            Ok(())
        }

        fn ask_service(&self, id: &str, lang: Lang) -> Result<Value, PipeError> {
            if !self.seen().service {
                return Err(PipeError { kind: PipeErrorKind::NoService, msg: String::new() });
            }
            // (없는 폴더의 설정 = 모든 주소에서 받음)
            Ok(allow_reply(self, &crate::config::load(std::path::Path::new("없음")), id, lang))
        }
    }

    /// 이 포트로 연 호스트의 네트워크
    pub fn of(port: u16) -> Arc<Fake> {
        static ALL: Mutex<Vec<(u16, Arc<Fake>)>> = Mutex::new(Vec::new());
        let mut all = ALL.lock().unwrap();
        if let Some((_, f)) = all.iter().find(|(p, _)| *p == port) {
            return f.clone();
        }
        let f = Arc::new(Fake::default());
        all.push((port, f.clone()));
        f
    }

    /// 카드 하나와 그 네트워크 (192.0.2.0/24는 문서용 주소라 아무 데도 닿지 않는다)
    pub fn card(n: u8, ip: &str, net: &str, kind: Kind) -> (Addr, (String, Net)) {
        let guid = format!("{{card-{n}}}");
        let mac = crate::wol::Mac::from_bytes(&[2, 0, 0, 0, 0, n]).ok();
        let addr = Addr { ip: ip.parse().unwrap(), prefix: 24, adapter: format!("카드 {n}"), tailscale: false, mac, guid: guid.clone() };
        (addr, (guid.to_uppercase(), Net { id: net.into(), name: format!("이름 {net}"), kind }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(bind: &str) -> HostConfig {
        HostConfig {
            bind: bind.into(),
            port: 8443,
            tls: true,
            password_hash: None,
            relay: None,
            relay_id: "123456789".into(),
            relay_web: false,
            relay_web_domain: String::new(),
        }
    }

    fn pc(cards: &[(&str, &str, Kind)]) -> fake::Fake {
        let f = fake::Fake::default();
        f.change(|s| {
            for (i, (ip, net, kind)) in cards.iter().enumerate() {
                let (a, n) = fake::card(i as u8 + 1, ip, net, *kind);
                s.addrs.push(a);
                s.nets.push(n);
            }
        });
        f
    }

    #[test]
    fn only_the_allowed_public_network_becomes_private() {
        use Kind::*;
        let f = pc(&[("192.0.2.5", "home", Public), ("198.51.100.5", "cafe", Public), ("203.0.113.5", "corp", Domain), ("192.0.2.6", "office", Private)]);
        // 이 호스트가 받지 않는 주소의 네트워크는 관리자가 부탁해도 바꾸지 않는다
        for bind in ["127.0.0.1", "198.51.100.5"] {
            assert_eq!((allow(&f, &cfg(bind), "home"), f.seen().set.len()), (Err(Refuse::NotOurs), 0), "{bind}");
        }
        let allow = |f: &fake::Fake, id: &str| allow(f, &cfg("0.0.0.0"), id);
        assert_eq!(allow(&f, "home"), Ok("이름 home".into()));
        let kinds = || f.seen().nets.iter().map(|(_, n)| n.kind).collect::<Vec<_>>();
        assert_eq!((kinds(), f.seen().set), (vec![Private, Public, Domain, Private], vec!["home".to_string()]));
        // 도메인, 모르는 이름표, 빈 이름표, 이미 개인: 아무것도 바꾸라고 하지 않는다
        for (id, want) in [("corp", Err(Refuse::Domain)), ("zzz", Err(Refuse::Gone)), ("", Err(Refuse::Gone)), ("office", Ok("이름 office".into()))] {
            assert_eq!(allow(&f, id), want, "{id}");
        }
        assert_eq!(f.seen().set, ["home"]);
        // Windows가 거절하거나, 됐다고 하고 그대로이면 됐다고 하지 않는다
        f.change(|s| s.lies = true);
        assert_eq!(allow(&f, "cafe"), Err(Refuse::Failed));
        f.change(|s| s.refuses = true);
        assert_eq!((allow(&f, "cafe"), kinds()[1]), (Err(Refuse::Failed), Public));
    }

    #[test]
    fn the_viewer_can_only_allow_what_it_was_told() {
        let f = pc(&[("192.0.2.5", "home", Kind::Public), ("198.51.100.5", "cafe", Kind::Public)]);
        f.change(|s| s.service = true);
        let told = HashSet::from(["home".to_string()]);
        let ask = |id: &str, control| allow_for_viewer(&f, id, &told, control, Lang::Ko)["reason"].as_str().unwrap().to_string();
        // 조작 권한이 없는 접속, 이 접속에 알리지 않은 네트워크: 서비스에 묻지 않는다
        assert_eq!((ask("home", false), ask("cafe", true), ask("", true)), ("denied".into(), "gone".into(), "gone".into()));
        assert_eq!(f.seen().set, Vec::<String>::new());
        assert_eq!((ask("home", true), f.seen().set), ("ok".into(), vec!["home".to_string()]));
        // 설치하지 않고 호스팅 중: 할 수 없다고 하고 Windows에서 바꾸는 곳을 알려 준다
        let f = pc(&[("192.0.2.5", "home", Kind::Public)]);
        for (lang, place) in [(Lang::Ko, "Windows 설정 > 네트워크 및 인터넷"), (Lang::En, "Windows Settings > Network & internet")] {
            let v = allow_for_viewer(&f, "home", &told, true, lang);
            assert_eq!((v["ok"].as_bool(), v["reason"].as_str()), (Some(false), Some("no_right")));
            assert!(v["msg"].as_str().unwrap().contains(place));
        }
        assert_eq!(f.seen().set, Vec::<String>::new());
    }

    /// Windows가 답하지 않는 PC: 읽을 때마다 멈췄다가 문이 열리면 답한다
    #[derive(Default)]
    struct Stuck {
        pc: fake::Fake,
        /// (멈춘 읽기의 수, 주소도 멈추는지, 문이 열렸는지)
        at: Mutex<(usize, bool, bool)>,
        open: std::sync::Condvar,
    }

    impl Stuck {
        fn stop(&self) {
            let mut g = self.at.lock().unwrap();
            g.0 += 1;
            drop(self.open.wait_timeout_while(g, Duration::from_secs(20), |g| !g.2).unwrap());
        }
    }

    impl Nets for Stuck {
        fn addrs(&self) -> Vec<Addr> {
            if self.at.lock().unwrap().1 {
                self.stop();
            }
            self.pc.addrs()
        }
        fn nets(&self) -> Vec<(String, Net)> {
            self.stop();
            self.pc.nets()
        }
        fn set_private(&self, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn ask_service(&self, _: &str, _: Lang) -> Result<Value, PipeError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_stuck_read_is_joined_and_never_piles_up() {
        let pc = Arc::new(Stuck { pc: pc(&[("192.0.2.5", "home", Kind::Public)]), ..Default::default() });
        let nets: Arc<dyn Nets> = pc.clone();
        let (cfg, r) = (cfg("0.0.0.0"), Reader::default());
        let told = |ms| r.told(&nets, &cfg, false, Duration::from_millis(ms));
        // 종류를 읽지 못하면 주소만. 몇 번을 다시 읽어도 멈춘 스레드는 하나다. 기다리는 동안 다른 일도 돈다 (이 시험의 스레드는 하나)
        for _ in 0..5 {
            let mut other = 0;
            let t = tokio::select! {
                biased;
                t = told(60) => t,
                _ = async { loop { tokio::time::sleep(Duration::from_millis(5)).await; other += 1; } } => unreachable!(),
            };
            assert_eq!((t.routes.len(), t.public.len(), other > 2), (1, 0, true));
        }
        assert_eq!(pc.at.lock().unwrap().0, 1);
        // 주소도 멈추면 전에 읽은 주소로. 한 번도 읽지 못했으면 빈 것
        pc.at.lock().unwrap().1 = true;
        for _ in 0..3 {
            assert_eq!(told(30).await.routes, ["https://192.0.2.5:8443"]);
            assert_eq!(Reader::default().told(&nets, &cfg, true, Duration::from_millis(1)).await, Told::default());
        }
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(10)).await; // (막 시작한 읽기가 멈추는 곳까지 갈 틈)
            if pc.at.lock().unwrap().0 >= 1 + 1 + 3 * 2 {
                break;
            }
        }
        assert_eq!(pc.at.lock().unwrap().0, 1 + 1 + 3 * 2);
        // 풀리면 다시 다 읽는다
        pc.at.lock().unwrap().2 = true;
        pc.open.notify_all();
        assert_eq!(told(5000).await.public, ["home"]);
        // 또 멈추면 예전에 읽은 종류를 지금 것처럼 말하지 않는다
        pc.at.lock().unwrap().2 = false;
        let t = told(60).await;
        assert_eq!((t.routes.len(), t.public.len()), (1, 0));
        pc.at.lock().unwrap().2 = true;
        pc.open.notify_all();
    }

    #[test]
    fn told_addresses_carry_their_place_and_network() {
        use Kind::*;
        let read = |cfg: &HostConfig, relay, f: &fake::Fake| Told::new(cfg, relay, &f.addrs(), &f.nets());
        let f = pc(&[("192.0.2.5", "home", Public), ("198.51.100.5", "office", Private)]);
        // 네트워크를 모르는 카드, Tailscale, 통신사 회선(같은 대역이지만 MAC이 있다)
        f.change(|s| {
            s.addrs.push(Addr { guid: "{?}".into(), ip: "203.0.113.5".parse().unwrap(), ..s.addrs[0].clone() });
            let ts = Addr { tailscale: true, mac: None, ip: "100.101.102.103".parse().unwrap(), ..s.addrs[0].clone() };
            s.addrs.push(Addr { mac: s.addrs[0].mac, ip: "100.64.1.2".parse().unwrap(), ..ts.clone() });
            s.addrs.push(ts);
        });
        let t = read(&cfg("0.0.0.0"), true, &f);
        let mut msg = json!({});
        t.put(&mut msg);
        assert_eq!(t.routes.len(), 6);
        assert_eq!((msg["routes"][5].as_str(), &t.public), (Some("relay://123456789"), &vec!["home".to_string()]));
        let by = |ip: &str| msg["addrs"].as_array().unwrap().iter().find(|v| v["url"] == format!("https://{ip}:8443")).cloned().unwrap_or(Value::Null);
        let (home, office) = (by("192.0.2.5"), by("198.51.100.5"));
        assert_eq!((&home["public"], &home["net"], &home["name"], &home["prefix"], &home["mac"]), (&json!(true), &json!("home"), &json!("이름 home"), &json!(24), &json!("02:00:00:00:00:01")));
        assert_eq!(office["public"], false);
        assert!(home["place"].is_string() && home["place"] != office["place"]);
        assert_eq!(by("203.0.113.5"), json!({"url": "https://203.0.113.5:8443", "mac": "02:00:00:00:00:01", "prefix": 24}), "모르면 말하지 않는다");
        assert_eq!((by("100.101.102.103")["place"].clone(), by("100.64.1.2")), (json!("tailscale"), Value::Null));

        // 주소가 바뀌어도 같은 카드가 같은 네트워크에 있으면 같은 자리, 다른 네트워크로 가면 다른 자리
        let place = |ip: &str, net: &str| {
            let f = pc(&[(ip, net, Public)]);
            read(&cfg(""), false, &f).addrs[0]["place"].clone()
        };
        assert_eq!(place("192.0.2.77", "home"), home["place"]);
        assert_ne!(place("192.0.2.5", "cafe"), home["place"]);

        // 이 PC 안에서만 받거나 한 주소로만 받으면 나머지는 말하지 않는다
        assert_eq!(read(&cfg("127.0.0.1"), false, &f), Told::default());
        let one = read(&cfg("198.51.100.5"), false, &f);
        assert_eq!((one.routes.len(), one.addrs.len(), one.public.len()), (1, 1, 0));
    }

    #[test]
    fn hosting_tab_lists_only_public_addresses() {
        let f = pc(&[("192.0.2.5", "home", Kind::Public), ("198.51.100.5", "office", Kind::Private)]);
        let got = public_here(&f);
        assert_eq!(got.iter().map(|(ip, n)| (ip.to_string(), n.id.as_str())).collect::<Vec<_>>(), [("192.0.2.5".to_string(), "home")]);
    }

    /// 이 PC의 진짜 네트워크를 읽기만 한다 (바꾸는 함수는 부르지 않는다). 주소마다 붙은 네트워크를 찾는지만 보고, 이름은 찍지 않는다
    #[test]
    fn reads_this_pc_without_changing_anything() {
        let w = win::Windows;
        let (addrs, nets) = (w.addrs(), w.nets());
        let paired = addrs.iter().filter(|a| nets.iter().any(|(g, _)| g.eq_ignore_ascii_case(&a.guid))).count();
        println!("주소 {}개, 네트워크 {}개, 짝지은 주소 {paired}개", addrs.len(), nets.len());
        assert_eq!(nets, w.nets());
        assert!(nets.iter().all(|(g, n)| g.starts_with('{') && g.len() == 38 && n.id.len() == 16));
    }
}
