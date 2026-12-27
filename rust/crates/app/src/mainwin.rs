//! 메인 창 (Deullak.exe를 인자 없이 실행): 연결 / 이 PC 호스팅 / 설정.
//!
//! - 연결: 저장된 호스트 목록. [연결]을 누르면 인증서 확인과 로그인(토큰 받기)을 이 창에서 하고,
//!   원격 화면 창(Deullak.exe --view --host <id>)을 따로 띄운다.
//! - 이 PC 호스팅: 세 가지
//!   - 설치 없이, 일반 권한: 이 창이 호스트(--agent --owner)를 띄운다. 잠금 화면·UAC 창은 못 다룸
//!   - 설치 없이, 잠금 화면·UAC 포함: 관리자 확인 한 번으로 임시 서비스 (창을 닫으면 스스로 지움)
//!   - 설치: 호스트 서비스와 제어 파이프로 이야기한다 (상태·켜기/끄기·비밀번호·자동 시작·로그, 설치/제거)
//!
//!   설치 없이 호스팅할 때는 임시 비밀번호를 만들어 이 창에만 보여 준다.
//! - 설정: 원격 화면 기본값, 호스트 포트, 로그 폴더.
//!
//! 오래 걸리는 일(인증서 확인·로그인·파이프·설치)은 스레드에서 하고 결과를 통로(Msg)로 받는다.

use std::process::Child;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use serde_json::{Value, json};
use viewer::lang::{self, ko, t as tr};
use viewer::store::{self, HostEntry, Method};

mod connect;
mod helper;
mod hosting;
mod routes;
mod settings;
mod style;
pub use connect::wake_for_view;
use style::{CARD_GAP, card, card_title, hint, primary, setup_style};

const FPS: [u32; 7] = [0, 30, 60, 120, 144, 165, 240];
const BITRATES: [u32; 7] = [5, 10, 20, 35, 50, 80, 120];
const CODECS: [(&str, &str); 3] = [("h264", "H.264"), ("hevc", "H.265 (HEVC)"), ("av1", "AV1")];
const GREEN: Color32 = Color32::from_rgb(0x3f, 0xb9, 0x50);
const ORANGE: Color32 = Color32::from_rgb(0xe0, 0x8a, 0x1e);
const RED: Color32 = Color32::from_rgb(0xe0, 0x4f, 0x4f);

pub fn run() -> i32 {
    store::migrate_legacy();
    let opts = style::native_options();
    match eframe::run_native("들락", opts, Box::new(|cc| Ok(Box::new(Main::new(cc))))) {
        Ok(()) => 0,
        Err(e) => {
            message(&if ko() { format!("메인 창을 열 수 없습니다.\n\n{e}") } else { format!("Could not open the main window.\n\n{e}") });
            1
        }
    }
}

/// 알림 상자 (창이 없을 때의 오류 표시)
pub fn message(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::HSTRING;
    let title = HSTRING::from(tr("들락", "Deullak"));
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), &title, MB_OK | MB_ICONERROR);
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Connect,
    Hosting,
    Settings,
}

/// 연결 단계
enum Flow {
    Idle,
    Busy { what: String },
    Cert { id: String, fp: [u8; 32], changed: bool },
    Password { id: String, tls: viewer::Tls, pw: String, err: Option<String>, busy: bool },
}

/// 스레드에서 온 결과
enum Msg {
    Probed { id: String, r: Result<Result<viewer::Tls, [u8; 32]>, String> },
    LoggedIn { id: String, tls: viewer::Tls, r: Result<String, String> },
    /// svc: 서비스 상태 (없으면 None), temp: 임시 서비스인지
    Status { r: Result<Value, String>, svc: Option<String>, temp: bool },
    /// 설치 없이 호스팅을 시작함 (일반 권한이면 호스트 프로세스) — 비밀번호를 바꿔 다시 시작할 때도
    /// (Ok의 두 번째: 시작은 했지만 알릴 것 — 깨진 설정 파일을 새로 시작함)
    PortableStarted { pw: String, r: Result<(Option<Child>, Option<String>), String> },
    /// 임시 서비스의 비밀번호를 바꿈
    PortablePw { pw: String, r: Result<Value, String> },
    /// 중계 서버 연결 시험 결과 (Ok: 알림 문장)
    RelayTest(Result<String, String>),
    /// 연결 방식 확인: 이 기기 환경 + 주소마다 응답
    Reach { seq: u64, env: routes::Env, res: Vec<(String, routes::Reach)> },
    /// 이 기기의 네트워크 환경만 빠르게 확인 (주소 목록 변화 감지)
    NetEnv(routes::Env),
    /// 고른 컴퓨터의 연결 방식 실제 왕복 지연 측정 결과
    Measured { id: String, seq: u64, m: Method, r: routes::Meas },
    /// 자는 PC 깨우기(WoL) 작업 결과
    WakeDone { id: String, seq: u64, outcome: connect::WakeOutcome },
    /// 깨우기 신호를 보내고 있는 PC들이 바뀜 (이 PC뿐이면 빈 글)
    WakeVia { id: String, seq: u64, name: String },
    /// 중계로 닿는지 본 결과: 답한 인증서 지문
    RelaySeen { seq: u64, url: String, fp: Option<[u8; 32]> },
    /// 저장된 로그인이 끝났다고 함 (보낸 토큰)
    TokenGone { id: String, token: String },
    Action { what: String, r: Result<Value, String> },
    Log(Result<Value, String>),
    /// 이 PC의 공용 네트워크들
    PublicNets(Vec<(std::net::Ipv4Addr, host::nets::Net)>),
    Addrs(Vec<host::addrs::Addr>),
    Installed { what: String, code: i32 },
}

/// 설치 없이 호스팅하는 방식
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// 일반 권한: 이 창이 띄운 호스트 (잠금 화면·UAC 창은 못 다룸)
    User,
    /// 임시 서비스: 관리자 확인 한 번, 잠금 화면·UAC 포함
    System,
}

/// ui_relay_id가 어디서 불렸는지 (휴대폰 브라우저 접속 설정을 어떻게 적용할지)
#[derive(Clone, Copy)]
enum RelayHostKind {
    /// 설치된 호스팅 (제어 파이프 set_relay_web)
    Installed { can: bool },
    /// 설치 없이 · 임시 서비스 (제어 파이프 set_relay_web + 이 기기 설정 저장)
    TempService { can: bool },
    /// 설치 없이 · 일반 권한 호스트 (이 기기 설정 저장 후 다시 띄우기)
    UserHost { can: bool },
}

/// 설치 없이 지금 호스팅 (이 창이 열려 있는 동안만)
struct Portable {
    mode: Mode,
    /// 임시 비밀번호 (이 창에만 있다 — 어디에도 저장하지 않음)
    pw: String,
    /// 일반 권한 호스트 프로세스
    child: Option<Child>,
    /// 시작하는 중 (관리자 확인·서비스 시작·호스트 다시 시작 기다림)
    starting: bool,
    /// 일반 권한 호스트가 쓴 상태 (status.json)
    status: Option<Value>,
    status_at: Instant,
    /// 일반 권한 호스트가 끝나 버렸을 때: 로그 끝부분
    failed: Option<String>,
    /// 비밀번호 직접 정하기 (입력 중인 것)
    custom: Option<String>,
}

/// 컴퓨터 추가/편집 창
struct Editing {
    /// None = 새 컴퓨터
    id: Option<String>,
    name: String,
    /// 이 컴퓨터의 길들 (편집할 때)
    routes: Vec<String>,
    /// 새로 넣는 주소·ID
    addr: String,
    err: Option<String>,
}

/// 고른 컴퓨터 하나의 실제 왕복 지연 측정 상태 (2분 동안 보관)
struct HostMeas {
    at: Instant,
    net: routes::NetSig,
    relay: String,
    methods: Vec<Method>,
    res: std::collections::HashMap<Method, routes::Meas>,
    pending: std::collections::HashSet<Method>,
    seq: u64,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct Main {
    tab: Tab,
    store: store::Store,
    store_at: Instant,
    flow: Flow,
    /// 지금 연결하는 방식 (연결 단계 동안)
    conn: Option<Method>,
    /// 연결 탭: 컴퓨터마다 고른 연결 방식 (안 고르면 추천)
    pick: std::collections::HashMap<String, Method>,
    /// 연결 방식 확인 결과: 이 기기 환경, 주소마다 응답
    env: Option<routes::Env>,
    net_sig: Option<routes::NetSig>,
    net_at: Instant,
    net_busy: bool,
    meas: std::collections::HashMap<String, HostMeas>,
    meas_seq: u64,
    meas_gate: connect::MeasGate,
    /// 컴퓨터별 깨우기(WoL) 진행 상태
    wake: std::collections::HashMap<String, connect::WakeJob>,
    wake_seq: u64,
    /// 대신 깨워 줄 PC가 중계로 닿는지
    relay_seen: helper::RelayCheck,
    reach: std::collections::HashMap<String, routes::Reach>,
    reach_seq: u64,
    reach_at: Instant,
    reach_busy: bool,
    /// 컴퓨터마다 접어 둔 (지금 안 되는) 연결 방식들과, 펼쳐 놓은 컴퓨터들
    fold: std::collections::HashMap<String, Vec<Method>>,
    fold_open: std::collections::HashSet<String>,
    /// 이름 바꾸는 중 (컴퓨터 id, 넣는 중인 이름)
    rename: Option<(String, String)>,
    /// 연결 탭: 고른 컴퓨터 (없으면 목록 맨 위), 찾기 칸
    sel: Option<String>,
    search: String,
    edit: Option<Editing>,
    delete: Option<String>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    notice: Option<(String, bool, Instant)>,
    // 이 PC 호스팅
    status: Option<Result<Value, String>>,
    svc: Option<String>,
    status_at: Instant,
    polling: bool,
    busy: Option<String>,
    pw_open: bool,
    pw1: String,
    pw2: String,
    log: Option<String>,
    addrs: Vec<host::addrs::Addr>,
    addrs_at: Instant,
    /// 주소와 네트워크 종류를 읽는 스레드가 하나씩 쥐고 있다 (one_at_a_time)
    reading: [std::sync::Arc<()>; 2],
    /// 시험: 서비스에 보내려던 부탁들
    #[cfg(test)]
    sent: Vec<Value>,
    /// 이 PC의 주소 가운데 Windows가 공용으로 보는 네트워크의 것
    public_nets: Vec<(std::net::Ipv4Addr, host::nets::Net)>,
    port: String,
    /// 설치 없이 호스팅 중 (이 창이 시작한 것)
    portable: Option<Portable>,
    /// '잠금 화면·UAC도' 선택
    want_system: bool,
    /// 서비스가 임시 서비스인지 (등록만 남은 것 포함)
    svc_temp: bool,
    /// 창을 닫으면 호스팅이 끝난다고 묻는 중 / 확인하고 닫는 중
    confirm_close: bool,
    closing: bool,
    // 인터넷 너머 연결 (설정 탭)
    relay_edit: String,
    /// 칸에 옮겨 놓은 저장된 설정 (밖에서 바뀌면 칸도 바꾸려고)
    relay_saved: String,
    relay_show: bool,
    relay_testing: bool,
    relay_test: Option<(bool, String)>,
    // 이 PC를 중계 서버로 (설정 탭)
    rs_port: String,
    rs_public: String,
    rs_init: bool,
    // 휴대폰 브라우저 접속 (중계 서버)
    relay_web_domain: String,
    relay_web_domain_init: bool,
    relay_web_domain_edited: bool,
    qr_url: String,
    qr_tex: Option<egui::TextureHandle>,
    qr_zoom: bool,
}

impl Main {
    fn new(cc: &eframe::CreationContext) -> Main {
        setup_style(&cc.egui_ctx);
        let (tx, rx) = channel();
        let long_ago = Instant::now() - Duration::from_secs(3600);
        Main {
            tab: Tab::Connect,
            store: store::load(),
            store_at: Instant::now(),
            flow: Flow::Idle,
            conn: None,
            pick: Default::default(),
            env: None,
            net_sig: None,
            net_at: long_ago,
            net_busy: false,
            meas: Default::default(),
            meas_seq: 0,
            meas_gate: Default::default(),
            wake: Default::default(),
            wake_seq: 0,
            relay_seen: Default::default(),
            reach: Default::default(),
            reach_seq: 0,
            reach_at: long_ago,
            reach_busy: false,
            fold: Default::default(),
            fold_open: Default::default(),
            rename: None,
            sel: None,
            search: String::new(),
            edit: None,
            delete: None,
            tx,
            rx,
            notice: None,
            status: None,
            svc: None,
            status_at: long_ago,
            polling: false,
            busy: None,
            pw_open: false,
            pw1: String::new(),
            pw2: String::new(),
            log: None,
            addrs: Vec::new(),
            addrs_at: long_ago,
            reading: Default::default(),
            #[cfg(test)]
            sent: Vec::new(),
            public_nets: Vec::new(),
            port: String::new(),
            portable: None,
            want_system: false,
            svc_temp: false,
            confirm_close: false,
            closing: false,
            relay_edit: String::new(),
            relay_saved: String::new(),
            relay_show: false,
            relay_testing: false,
            relay_test: None,
            rs_port: String::new(),
            rs_public: String::new(),
            rs_init: false,
            relay_web_domain: String::new(),
            relay_web_domain_init: false,
            relay_web_domain_edited: false,
            qr_url: String::new(),
            qr_tex: None,
            qr_zoom: false,
        }
    }

    fn note(&mut self, s: impl Into<String>, error: bool) {
        let s = s.into();
        // 알림은 이 시각부터 8초 동안 보인다(ui_notice). 긴 안내는 시각을 뒤로 미뤄 읽을 시간을 더 준다
        let at = Instant::now() + notice_extra(&s);
        self.notice = Some((s, error, at));
    }

    fn host(&self, id: &str) -> Option<HostEntry> {
        self.store.hosts.iter().find(|h| h.id == id).cloned()
    }

    fn reload(&mut self) {
        self.store = store::load();
        self.store_at = Instant::now();
    }

    // ---------------- 스레드 결과 ----------------
    fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::Probed { id, r } => match r {
                Err(e) => {
                    self.flow = Flow::Idle;
                    let how = self.conn.as_ref().map(|m| routes::kind_name(m.kind())).unwrap_or("");
                    if let Some(m) = self.conn.take() {
                        store::record_fail(&id, &m);
                        self.reach_at = Instant::now() - Duration::from_secs(3600); // 연결 방식 다시 확인
                    }
                    let m = if ko() {
                        format!("호스트에 연결할 수 없습니다 ({how}) — 호스트가 켜져 있는지 확인하거나 다른 연결 방식을 골라 보세요.\n{e}")
                    } else {
                        format!("Can't reach the host ({how}) — check that it is running, or pick another way to connect.\n{e}")
                    };
                    self.note(m, true);
                }
                Ok(Ok(tls)) => self.after_cert(&id, tls),
                Ok(Err(fp)) => {
                    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
                    let pin = self.host(&id).map(|h| h.pin).unwrap_or_default();
                    // 이미 목록에 있는 다른 컴퓨터와 같은 인증서 → 같은 컴퓨터 (이미 확인한 지문이라 묻지 않고 하나로 합침)
                    let known = self.store.hosts.iter().find(|h| h.id != id && h.pin == hex).map(|h| h.display_name());
                    if pin == hex {
                        self.after_cert(&id, viewer::Tls::Pin(fp));
                    } else if let (true, Some(other)) = (pin.is_empty(), known) {
                        let id = self.set_pin(&id, hex);
                        self.note(
                            if ko() { format!("‘{other}’와(과) 같은 컴퓨터라 목록에서 하나로 합쳤습니다") } else { format!("It's the same computer as ‘{other}’, so they were merged in the list") },
                            false,
                        );
                        self.after_cert(&id, viewer::Tls::Pin(fp));
                    } else {
                        self.flow = Flow::Cert { id, fp, changed: !pin.is_empty() };
                    }
                }
            },
            Msg::LoggedIn { id, tls, r } => match r {
                Ok(tok) => {
                    self.store = store::update(|s| {
                        if let Some(h) = s.hosts.iter_mut().find(|h| h.id == id) {
                            h.token = tok;
                        }
                    });
                    self.flow = Flow::Idle;
                    self.launch(&id);
                }
                Err(e) => self.flow = Flow::Password { id, tls, pw: String::new(), err: Some(e), busy: false },
            },
            Msg::Status { r, svc, temp } => {
                self.polling = false;
                if let Ok(v) = &r {
                    if self.port.is_empty() {
                        self.port = v["port"].to_string();
                    }
                }
                self.status = Some(r);
                self.svc = svc;
                self.svc_temp = temp;
            }
            Msg::PortableStarted { pw, r } => {
                self.status_at = Instant::now() - Duration::from_secs(60);
                if let Ok((_, Some(w))) = &r {
                    self.note(w.clone(), true);
                }
                match (r.map(|(child, _)| child), self.portable.as_mut()) {
                    (Ok(child), Some(p)) => {
                        p.child = child;
                        p.pw = pw;
                        p.starting = false;
                        p.failed = None;
                        p.status = None;
                    }
                    // 그사이 '끝내기'를 눌렀으면 바로 끝낸다
                    (Ok(child), None) => match child {
                        Some(mut c) => {
                            let _ = c.kill();
                        }
                        None => {
                            let _ = host::pipe::request(&with_lang(json!({"cmd": "stop"})));
                        }
                    },
                    (Err(e), _) => {
                        self.portable = None;
                        self.note(format!("{}: {e}", tr("호스팅을 시작하지 못했습니다", "Couldn't start hosting")), true);
                    }
                }
            }
            Msg::Reach { seq, env, res } => {
                self.reach_busy = false;
                self.apply_env(env);
                self.reach = res.into_iter().collect();
                self.reconcile_wake_after_reach(seq);
            }
            Msg::NetEnv(env) => {
                self.net_busy = false;
                self.apply_env(env);
            }
            Msg::Measured { id, seq, m, r } => {
                if !m.url.starts_with("relay://") {
                    match r {
                        routes::Meas::Ok { median_ms, fp, .. } => {
                            self.reach.insert(m.url.clone(), routes::Reach::Ok(median_ms, fp));
                        }
                        routes::Meas::NoAnswer => {
                            self.reach.insert(m.url.clone(), routes::Reach::NoAnswer);
                        }
                        routes::Meas::NoDirect => {}
                    }
                }
                let mut finished = false;
                if let Some(hm) = self.meas.get_mut(&id).filter(|hm| hm.seq == seq) {
                    hm.pending.remove(&m);
                    hm.res.insert(m, r);
                    if hm.pending.is_empty() {
                        hm.at = Instant::now();
                        finished = true;
                    }
                }
                if finished {
                    self.reconcile_wake_after_meas(&id);
                }
            }
            Msg::WakeDone { id, seq, outcome } => self.on_wake_done(id, seq, outcome),
            Msg::WakeVia { id, seq, name } => self.on_wake_via(&id, seq, name),
            Msg::RelaySeen { seq, url, fp } => self.relay_seen.done(seq, url, fp, Instant::now()),
            Msg::TokenGone { id, token } => self.store = store::update(|s| helper::forget_token(s, &id, &token)),
            Msg::RelayTest(r) => {
                self.relay_testing = false;
                self.relay_test = Some(match r {
                    Ok(t) => (true, t),
                    Err(e) => (false, e),
                });
            }
            Msg::PortablePw { pw, r } => {
                self.busy = None;
                match r {
                    Ok(v) if v["ok"].as_bool() == Some(true) => {
                        if let Some(p) = self.portable.as_mut() {
                            p.pw = pw;
                        }
                        self.note(
                            tr(
                                "비밀번호를 바꿨습니다 — 접속해 있던 기기는 새 비밀번호로 다시 로그인합니다",
                                "Password changed — connected devices have to sign in again",
                            ),
                            false,
                        );
                    }
                    Ok(v) => self.note(v["error"].as_str().unwrap_or(tr("실패", "failed")).to_string(), true),
                    Err(e) => self.note(e, true),
                }
            }
            Msg::PublicNets(list) => self.public_nets = list,
            Msg::Addrs(list) => self.addrs = list,
            Msg::Action { what, r } => {
                self.busy = None;
                self.addrs_at = self.addrs_at.min(Instant::now() - Duration::from_secs(9)); // 네트워크도 곧 다시 (허용했을 수 있다)
                self.status_at = Instant::now() - Duration::from_secs(60); // 상태 바로 다시
                match r {
                    Ok(v) if v["ok"].as_bool() == Some(true) => {
                        let w = v["warning"].as_str().map(|w| format!(" ({w})")).unwrap_or_default();
                        self.note(format!("{what}: {}{w}", tr("완료", "done")), !w.is_empty());
                    }
                    Ok(v) => self.note(format!("{what}: {}", v["error"].as_str().unwrap_or(tr("실패", "failed"))), true),
                    Err(e) => self.note(format!("{what}: {e}"), true),
                }
            }
            Msg::Log(r) => {
                self.busy = None;
                self.log = Some(match r {
                    Ok(v) if v["ok"].as_bool() == Some(true) => format!(
                        "── {} (agent.log) ──\n{}\n\n── {} (service.log) ──\n{}",
                        tr("호스트", "Host"),
                        v["agent"].as_str().unwrap_or(""),
                        tr("서비스", "Service"),
                        v["service"].as_str().unwrap_or("")
                    ),
                    Ok(v) => v["error"].as_str().unwrap_or(tr("로그를 받지 못했습니다", "Couldn't get the log")).to_string(),
                    Err(e) => e,
                });
            }
            Msg::Installed { what, code } => {
                self.busy = None;
                self.status = None;
                self.status_at = Instant::now() - Duration::from_secs(60);
                match code {
                    0 => self.note(format!("{what}: {}", tr("완료", "done")), false),
                    1223 => self.note(format!("{what}: {}", tr("취소했습니다", "cancelled")), true),
                    host::install::EXIT_POLICY_UNKNOWN => {
                        let key = format!(r"HKLM\{}\{}", host::sas::POLICY_SUBKEY, host::sas::POLICY_VALUE);
                        let m = if ko() {
                            format!("{what}: 끝났습니다. 다만 설정 파일이 깨져 있어 Windows 보안 정책의 원래 값을 알 수 없어 그대로 두었습니다. '원격 Ctrl+Alt+Del 허용'을 켠 적이 있고 다른 프로그램이 쓰지 않는다면 관리자가 이 값을 지우면 됩니다: {key}")
                        } else {
                            format!("{what}: done. The settings file was damaged, so the original value of a Windows security policy is unknown and it was left as it is. If you turned on 'Allow remote Ctrl+Alt+Del' and no other program needs it, an administrator can delete this value: {key}")
                        };
                        self.note(m, true)
                    }
                    c => {
                        let log = std::env::temp_dir().join("Deullak-install.log");
                        let m = if ko() {
                            format!("{what}: 실패 (코드 {c}) — 자세한 내용: {}", log.display())
                        } else {
                            format!("{what}: failed (code {c}) — details: {}", log.display())
                        };
                        self.note(m, true)
                    }
                }
            }
        }
    }

    // ---------------- 연결 ----------------
    /// 고른 방식으로 연결: 호스트 확인(인증서) → 로그인(저장된 토큰 또는 비밀번호) → 원격 화면 창
    fn connect(&mut self, ctx: &egui::Context, id: &str, m: Method) {
        let Some(h) = self.host(id) else { return };
        self.cancel_wake(id);
        self.cancel_incomplete_meas();
        let (name, how) = (h.display_name(), routes::kind_name(m.kind()));
        self.flow = Flow::Busy { what: if ko() { format!("{name} 확인 중… ({how})") } else { format!("Checking {name}… ({how})") } };
        let url = m.url.clone();
        self.conn = Some(m);
        let (tx, ctx, id) = (self.tx.clone(), ctx.clone(), id.to_string());
        std::thread::spawn(move || {
            let r = viewer::probe_tls(&url);
            let _ = tx.send(Msg::Probed { id, r });
            ctx.request_repaint();
        });
    }

    /// 이 기기의 네트워크 환경 반영: 주소 목록이 바뀌면 직접 고른 선택과 지연 측정을 비우고 다시 추천·측정
    fn apply_env(&mut self, env: routes::Env) {
        let sig = env.net_sig();
        let changed = self.net_sig.as_ref().is_some_and(|prev| prev != &sig);
        self.net_sig = Some(sig);
        self.env = Some(env);
        if changed {
            self.pick.clear();
            self.cancel_all_meas();
            self.meas.clear();
            self.relay_seen.clear();
            self.reach_at = Instant::now() - Duration::from_secs(3600);
        }
    }

    /// 이 기기 주소 목록·Tailscale 변화 확인 (4초마다, OS 조회만 — 패킷 없음)
    fn check_net(&mut self, ctx: &egui::Context) {
        if self.net_busy || self.net_at.elapsed() < Duration::from_secs(4) {
            return;
        }
        self.net_busy = true;
        self.net_at = Instant::now();
        let relay_set = !self.store.viewer.relay.trim().is_empty();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let env = routes::detect_env(relay_set);
            let _ = tx.send(Msg::NetEnv(env));
            ctx.request_repaint();
        });
    }

    /// 지금 연결하는 길 (연결 단계 밖이면 마지막으로 쓴 길)
    fn conn_url(&self, id: &str) -> String {
        self.conn.as_ref().map(|m| m.url.clone()).or_else(|| self.host(id).map(|h| h.url)).unwrap_or_default()
    }

    /// 인증서 지문을 저장하고 같은 지문의 다른 항목(= 같은 컴퓨터)과 합친다. 남은 항목의 id
    fn set_pin(&mut self, id: &str, hex: String) -> String {
        let mut keep = id.to_string();
        self.store = store::update(|s| {
            if let Some(h) = s.host_mut(id) {
                h.pin = hex;
            }
            keep = s.merge_into(id);
        });
        if self.sel.as_deref() == Some(id) {
            self.sel = Some(keep.clone());
        }
        keep
    }

    /// 연결 방식 확인 (연결 탭을 보는 동안 15초마다): 이 기기 환경, 저장된 주소들이 응답하는지
    fn check_routes(&mut self, ctx: &egui::Context) {
        if self.reach_busy || self.reach_at.elapsed() < Duration::from_secs(15) {
            return;
        }
        self.reach_busy = true;
        self.reach_at = Instant::now();
        self.reach_seq = self.reach_seq.wrapping_add(1);
        let seq = self.reach_seq;
        let urls: Vec<String> = self.store.hosts.iter().flat_map(|h| h.routes.iter().map(|r| r.url.clone())).collect();
        let relay_set = !self.store.viewer.relay.trim().is_empty();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let (env, res) = routes::check(urls, relay_set);
            let _ = tx.send(Msg::Reach { seq, env, res });
            ctx.request_repaint();
        });
    }

    fn after_cert(&mut self, id: &str, tls: viewer::Tls) {
        match self.host(id) {
            Some(h) if !h.token.is_empty() => {
                self.flow = Flow::Idle;
                self.launch(id);
            }
            Some(_) => self.flow = Flow::Password { id: id.to_string(), tls, pw: String::new(), err: None, busy: false },
            None => self.flow = Flow::Idle,
        }
    }

    fn login(&mut self, ctx: &egui::Context) {
        let Flow::Password { id, tls, pw, err, busy } = &mut self.flow else { return };
        if pw.is_empty() || *busy {
            return;
        }
        let url = self.conn.as_ref().map(|m| m.url.clone()).or_else(|| self.store.host(id).map(|h| h.url.clone())).unwrap_or_default();
        *busy = true;
        *err = None;
        let (tx, ctx, id, tls, pw) = (self.tx.clone(), ctx.clone(), id.clone(), tls.clone(), std::mem::take(pw));
        std::thread::spawn(move || {
            let r = viewer::login_token(&url, tls.clone(), &pw);
            let _ = tx.send(Msg::LoggedIn { id, tls, r });
            ctx.request_repaint();
        });
    }

    /// 원격 화면 창을 띄운다 (고른 연결 방식으로 — 성공·지연은 원격 화면 창이 연결 기록에 남긴다)
    fn launch(&mut self, id: &str) {
        let m = self.conn.take().unwrap_or_else(|| Method { url: self.conn_url(id), relay_only: false });
        self.store = store::update(|s| {
            if let Some(h) = s.host_mut(id) {
                h.last = store::unix_now();
                h.url = m.url.clone();
            }
        });
        let name = self.host(id).map(|h| h.display_name()).unwrap_or_default();
        let via = m.key();
        match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).args(["--view", "--host", id, "--via", &via]).spawn()) {
            Ok(_) => self.note(
                if ko() { format!("{name}에 연결합니다 — 원격 화면 창이 열립니다") } else { format!("Connecting to {name} — the remote screen window opens") },
                false,
            ),
            Err(e) => self.note(
                if ko() { format!("원격 화면 창을 열지 못했습니다: {e}") } else { format!("Couldn't open the remote screen window: {e}") },
                true,
            ),
        }
    }

    // ---------------- 이 PC 호스팅 ----------------
    fn poll_status(&mut self, ctx: &egui::Context) {
        if self.polling || self.status_at.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.polling = true;
        self.status_at = Instant::now();
        #[cfg(debug_assertions)]
        if self.fake_host() {
            return;
        }
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = host::pipe::request(&with_lang(json!({"cmd": "status"})));
            let kind = host::install::service_kind();
            let svc = kind.map(|(s, _)| format!("{s:?}"));
            let temp = kind.is_some_and(|(_, t)| t);
            let _ = tx.send(Msg::Status { r, svc, temp });
            ctx.request_repaint();
        });
    }

    fn action(&mut self, ctx: &egui::Context, what: &str, req: Value) {
        #[cfg(debug_assertions)]
        if std::env::var_os("DEULLAK_FAKE_HOST").is_some() {
            self.apply_fake_action(what, &req);
            return;
        }
        self.busy = Some(what.to_string());
        #[cfg(test)]
        self.sent.push(req.clone());
        let (tx, ctx, what) = (self.tx.clone(), ctx.clone(), what.to_string());
        let ask = move || {
            let r = host::pipe::request(&with_lang(req));
            let _ = tx.send(Msg::Action { what, r });
            ctx.request_repaint();
        };
        #[cfg(not(test))]
        std::thread::spawn(ask);
        // 시험은 이 PC에 설치된 서비스에 부탁하지 않고 적어만 둔다
        #[cfg(test)]
        drop(ask);
    }

    fn fetch_log(&mut self, ctx: &egui::Context) {
        #[cfg(debug_assertions)]
        if std::env::var_os("DEULLAK_FAKE_HOST").is_some() {
            self.log = Some("(fake host log — real service was not contacted)".into());
            return;
        }
        self.busy = Some(tr("로그", "Log").into());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = host::pipe::request(&with_lang(json!({"cmd": "log", "lines": 200})));
            let _ = tx.send(Msg::Log(r));
            ctx.request_repaint();
        });
    }

    /// 설치·제거 (Deullak.exe --install-service / --uninstall-service, UAC 확인)
    fn install(&mut self, ctx: &egui::Context, uninstall: bool) {
        let what = if uninstall { tr("호스팅 제거", "Remove hosting") } else { tr("호스팅 설치", "Install hosting") }.to_string();
        #[cfg(debug_assertions)]
        if std::env::var_os("DEULLAK_FAKE_HOST").is_some() {
            self.note(format!("{what}: {}", tr("가짜 화면이라 실행하지 않았습니다", "skipped in fake preview mode")), false);
            return;
        }
        self.busy = Some(what.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let arg = if uninstall { "--uninstall-service" } else { "--install-service" };
            let code = std::env::current_exe()
                .and_then(|exe| std::process::Command::new(exe).arg(arg).status())
                .map(|s| s.code().unwrap_or(1))
                .unwrap_or(1);
            let _ = tx.send(Msg::Installed { what, code });
            ctx.request_repaint();
        });
    }

    // ---------------- 설치 없이 호스팅 ----------------
    /// 시작: 임시 비밀번호를 만들고, 일반 권한이면 호스트를 띄우고 임시 서비스면 관리자 확인을 거쳐 서비스를 시작한다
    fn start_portable(&mut self, ctx: &egui::Context, mode: Mode) {
        self.portable = Some(Portable {
            mode,
            pw: String::new(),
            child: None,
            starting: true,
            status: None,
            status_at: Instant::now(),
            failed: None,
            custom: None,
        });
        self.run_portable(ctx, mode, host::config::temp_password());
    }

    /// (다시) 시작: 일반 권한 호스트를 그 비밀번호로 띄우거나, 임시 서비스를 시작해서 비밀번호를 정한다
    fn run_portable(&mut self, ctx: &egui::Context, mode: Mode, pw: String) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = match mode {
                Mode::User => spawn_user_host(&pw).map(|(c, warn)| (Some(c), warn)),
                Mode::System => start_temp_service(&pw).map(|()| (None, None)),
            };
            let _ = tx.send(Msg::PortableStarted { pw, r });
            ctx.request_repaint();
        });
    }

    /// 비밀번호 바꾸기: 일반 권한 호스트는 새 비밀번호로 다시 띄우고, 임시 서비스는 제어 파이프로
    fn change_portable_pw(&mut self, ctx: &egui::Context, pw: String) {
        let Some(p) = self.portable.as_mut() else { return };
        match p.mode {
            Mode::User => {
                if let Some(mut c) = p.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                p.starting = true;
                p.status = None;
                self.run_portable(ctx, Mode::User, pw);
            }
            Mode::System => {
                self.busy = Some(tr("비밀번호 바꾸기", "Change password").into());
                let (tx, ctx) = (self.tx.clone(), ctx.clone());
                std::thread::spawn(move || {
                    let r = host::pipe::request(&with_lang(json!({"cmd": "set_password", "pw": pw})));
                    let _ = tx.send(Msg::PortablePw { pw, r });
                    ctx.request_repaint();
                });
            }
        }
    }

    /// 끝내기: 일반 권한 호스트를 끝내거나, 임시 서비스에 끝내라고 한다 (서비스는 스스로 등록·방화벽 규칙을 지운다)
    fn stop_portable(&mut self) {
        let Some(mut p) = self.portable.take() else { return };
        if let Some(mut c) = p.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        match p.mode {
            Mode::User => {
                // 비밀번호는 남기지 않는다
                let _ = host::config::update(&host::config::user_host_dir(), |v| {
                    v.remove("password_hash");
                });
            }
            Mode::System => {
                let _ = host::pipe::request(&with_lang(json!({"cmd": "stop"})));
            }
        }
        self.status = None;
        self.status_at = Instant::now() - Duration::from_secs(60);
    }

    /// 화면 확인용 가짜 호스트 상태 (디버그 빌드에서만): DEULLAK_FAKE_HOST=none|stopped|portable|failed|installed|installed-home|installed-broken,
    /// installed-dark|portable-dark(켜진 모니터 없음), installed-public|portable-public(공용 네트워크)
    /// — 이 PC에 실제 호스트가 설치돼 있어도 설치 안 됨·서비스 멈춤·설치 없이 호스팅·설치됨 화면을 볼 수 있게
    #[cfg(debug_assertions)]
    fn fake_host(&mut self) -> bool {
        let Ok(f) = std::env::var("DEULLAK_FAKE_HOST") else { return false };
        self.polling = false;
        // 켜진 모니터가 없는 PC
        let (f, dark) = match f.strip_suffix("-dark") {
            Some(f) => (f.to_string(), true),
            None => (f, false),
        };
        let (f, public) = match f.strip_suffix("-public") {
            Some(f) => (f.to_string(), true),
            None => (f, false),
        };
        if (public || f.starts_with("installed")) && self.addrs.is_empty() {
            let ip = std::net::Ipv4Addr::new(192, 0, 2, 10);
            self.addrs = vec![host::addrs::Addr { ip, prefix: 24, adapter: "Wi-Fi".into(), tailscale: false, mac: None, guid: String::new() }];
            self.addrs_at = Instant::now();
            if public {
                self.public_nets = vec![(ip, host::nets::Net { id: "net".into(), name: "KT_GiGA_5G_0000".into(), kind: host::nets::Kind::Public })];
            }
        }
        if f == "installed" || f == "installed-home" || f == "installed-broken" {
            let home = f == "installed-home";
            if self.status.is_none() {
                self.port = "8450".into();
                self.status = Some(Ok(json!({
                    "ok": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "admin": true,
                    "enabled": true,
                    "running": true,
                    "pid": 1000,
                    "port": 8450,
                    "bind": "0.0.0.0",
                    "tls": true,
                    "has_password": true,
                    "autostart": true,
                    "temporary": false,
                    "relay": { "set": true, "addr": "relay.example:8444", "id": "123456789", "web": false, "web_domain": "" },
                    "agent": {
                        "pid": 1000,
                        "fp": "AA:BB:CC:DD:11:22:33:44:55:66:77:88:99:00:AA:BB:CC:DD:EE:FF:01:02:03:04:05:06:07:08:09:0A:0B:0C",
                        "relay": { "state": "connected", "id": "123456789", "web": false }
                    },
                    "sas": { "enabled": home, "policy": if home { 1 } else { 0 }, "policy_ok": home, "managed": home, "supported": true, "home": home }
                })));
                if let (true, Some(Ok(v))) = (dark, self.status.as_mut()) {
                    v["agent"]["monitors"] = 0.into();
                }
                // 설정 파일이 깨진 호스트: 기본값으로 보이고 접속 비밀번호가 없다
                if let (true, Some(Ok(v))) = (f == "installed-broken", self.status.as_mut()) {
                    let dir = std::env::temp_dir().join(format!("deullak-fake-{}", std::process::id()));
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::write(dir.join("config.json"), "{broken");
                    v["config_error"] = host::config::problem(&dir).map(|e| e.text(viewer::lang::current())).into();
                    let _ = std::fs::remove_dir_all(&dir);
                    v["has_password"] = false.into();
                    v["running"] = false.into();
                    v["note"] = tr("접속 비밀번호가 없습니다", "No connection password yet").into();
                }
            }
            self.svc = Some("Running".into());
            self.svc_temp = false;
            return true;
        }
        self.status = Some(Err(if f == "stopped" { "pipe: os error 2 (fake)".into() } else { String::new() }));
        self.svc = (f == "stopped").then(|| "Stopped".to_string());
        self.svc_temp = false;
        if (f == "portable" || f == "failed") && self.portable.is_none() {
            let status = (f == "portable").then(|| {
                json!({"port": 8447, "monitors": if dark { 0 } else { 1 }, "viewer": {"ip": "192.168.0.23", "since": store::unix_now() - 754,
                    "video": {"codec": "h264", "w": 2560, "h": 1440, "encoder": "NVENC"}, "stat": {"fps": 60.0}}})
            });
            self.portable = Some(Portable {
                mode: Mode::User,
                pw: "k7Qm-2xPa".into(),
                child: None,
                starting: false,
                status,
                status_at: Instant::now(),
                failed: (f == "failed").then(|| "[agent] bind 0.0.0.0:8447: address in use (fake)".into()),
                custom: None,
            });
        }
        true
    }

    #[cfg(debug_assertions)]
    fn apply_fake_action(&mut self, what: &str, req: &Value) {
        if let Some(Ok(v)) = self.status.as_mut() {
            match req["cmd"].as_str().unwrap_or("") {
                "set_sas" => {
                    if let Some(on) = req["on"].as_bool() {
                        v["sas"]["enabled"] = on.into();
                        v["sas"]["policy"] = if on { 1 } else { 0 }.into();
                        v["sas"]["policy_ok"] = on.into();
                        v["sas"]["managed"] = on.into();
                    }
                }
                "set_enabled" => {
                    if let Some(on) = req["on"].as_bool() {
                        v["enabled"] = on.into();
                        v["running"] = on.into();
                    }
                }
                "set_autostart" => {
                    if let Some(on) = req["on"].as_bool() {
                        v["autostart"] = on.into();
                    }
                }
                "allow_net" => self.public_nets.clear(),
                _ => {}
            }
        }
        self.note(
            format!("{what}: {}", tr("가짜 화면이라 실제 서비스에는 보내지 않았습니다", "fake preview — not sent to the real service")),
            false,
        );
    }

    /// 일반 권한 호스트 살피기: 끝나 버렸는지, 상태 파일
    fn poll_user_host(&mut self) {
        let Some(p) = self.portable.as_mut() else { return };
        if p.mode != Mode::User || p.starting || p.status_at.elapsed() < Duration::from_secs(1) {
            return;
        }
        p.status_at = Instant::now();
        let dir = host::config::user_host_dir();
        let Some(c) = p.child.as_mut() else { return };
        if let Ok(Some(_)) = c.try_wait() {
            p.child = None;
            p.status = None;
            p.failed = Some(host::util::tail(&dir.join("agent.log"), 6));
            return;
        }
        let pid = c.id() as u64;
        p.status = std::fs::read_to_string(dir.join("status.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v["pid"].as_u64() == Some(pid));
    }
}

impl Drop for Main {
    fn drop(&mut self) {
        self.cancel_all_wake();
        self.relay_seen.stop();
    }
}

/// 긴 알림을 8초보다 더 띄워 둘 시간: 80자를 넘으면 10자마다 1초, 많아도 50초
fn notice_extra(text: &str) -> Duration {
    Duration::from_secs((text.chars().count().saturating_sub(80) as u64 / 10).min(50))
}

/// 일반 권한 호스트 띄우기: %LOCALAPPDATA%\Deullak\host에 비밀번호(해시)를 쓰고 Deullak.exe --agent --owner <이 창>
/// (두 번째 값: 깨진 설정 파일을 새로 시작했을 때 알릴 문장)
fn spawn_user_host(pw: &str) -> Result<(Child, Option<String>), String> {
    let dir = host::config::user_host_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let hash = host::config::hash_password(pw);
    // 인터넷 너머 연결: 이 기기 설정의 중계 서버·휴대폰 브라우저 접속을 이 호스트도 쓴다
    let st = store::load();
    let relay = st.viewer.relay.trim().to_string();
    let relay_web = st.relay_web;
    let relay_web_domain = st.relay_web_domain.trim().to_string();
    let recovered = host::config::update(&dir, |v| {
        v.insert("password_hash".into(), hash.into());
        if relay.is_empty() {
            v.remove("relay");
        } else {
            v.insert("relay".into(), relay.into());
        }
        v.insert("relay_web".into(), relay_web.into());
        if relay_web_domain.is_empty() {
            v.remove("relay_web_domain");
        } else {
            v.insert("relay_web_domain".into(), relay_web_domain.into());
        }
    })
    .map_err(|e| e.text(viewer::lang::current()))?;
    let _ = std::fs::remove_file(dir.join("status.json"));
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .arg("--agent")
        .arg("--data-dir")
        .arg(&dir)
        .arg("--owner")
        .arg(std::process::id().to_string())
        .spawn()
        .map(|c| (c, recovered.map(|r| r.text(viewer::lang::current()))))
        .map_err(|e| e.to_string())
}

/// 임시 서비스 시작 (관리자 확인) → 제어 파이프가 열리면 임시 비밀번호를 정한다
fn start_temp_service(pw: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let code = std::process::Command::new(exe)
        .args(["--install-service", "--temporary", "--owner", &std::process::id().to_string(), "--cert-from"])
        .arg(host::config::user_host_dir())
        .status()
        .map(|s| s.code().unwrap_or(1))
        .unwrap_or(1);
    match code {
        0 => {}
        1223 => return Err(tr("관리자 확인을 취소했습니다", "administrator approval was cancelled").into()),
        c => {
            let log = std::env::temp_dir().join("Deullak-install.log");
            let tail = host::util::tail(&log, 3);
            return Err(if ko() { format!("코드 {c} — {}\n{tail}", log.display()) } else { format!("code {c} — {}\n{tail}", log.display()) });
        }
    }
    let t0 = Instant::now();
    // 인터넷 너머 연결: 이 기기 설정의 중계 서버·휴대폰 브라우저 접속을 임시 호스트도 쓴다 (비밀번호보다 먼저 — 호스트가 처음부터 등록하게)
    let st = store::load();
    let relay = st.viewer.relay.trim().to_string();
    let relay_web = st.relay_web;
    let relay_web_domain = st.relay_web_domain.trim().to_string();
    if !relay.is_empty() {
        while host::pipe::request(&json!({"cmd": "status"})).is_err() && t0.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(300));
        }
        let _ = host::pipe::request(&with_lang(json!({"cmd": "set_relay", "relay": relay})));
        let _ = host::pipe::request(&with_lang(json!({"cmd": "set_relay_web", "on": relay_web, "domain": relay_web_domain})));
    }
    loop {
        match host::pipe::request(&with_lang(json!({"cmd": "set_password", "pw": pw}))) {
            Ok(v) if v["ok"].as_bool() == Some(true) => return Ok(()),
            Ok(v) => {
                let _ = host::pipe::request(&json!({"cmd": "stop"}));
                return Err(v["error"].as_str().unwrap_or("?").to_string());
            }
            Err(_) if t0.elapsed() < Duration::from_secs(15) => std::thread::sleep(Duration::from_millis(300)),
            Err(e) => return Err(e),
        }
    }
}

impl eframe::App for Main {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(m) = self.rx.try_recv() {
            self.on_msg(m);
        }
        // 원격 화면 창이 토큰·마지막 접속을 고치므로 가끔 다시 읽는다
        if self.store_at.elapsed() > Duration::from_secs(3) && self.edit.is_none() {
            self.reload();
        }
        ctx.request_repaint_after(Duration::from_secs(3));
        let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        if self.tab == Tab::Connect && !minimized {
            self.check_net(ctx);
            self.check_routes(ctx);
        } else {
            self.meas_gate.hide();
            self.cancel_incomplete_meas();
        }
        // 호스팅 상태: 왼쪽 메뉴 아래에도 나오므로 늘 읽는다 (연결 탭에서는 덜 자주)
        let every = if self.tab == Tab::Connect { 6 } else { 2 };
        if self.status_at.elapsed() >= Duration::from_secs(every) {
            self.poll_status(ctx);
        }
        ctx.request_repaint_after(Duration::from_secs(2));
        if self.portable.is_some() {
            self.poll_user_host();
            ctx.request_repaint_after(Duration::from_secs(1));
            // 창을 닫으면 호스팅이 끝나므로 먼저 묻는다
            if !self.closing && ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_close = true;
            }
        }

        if let Some(t) = store::take_trouble() {
            self.note(t, true);
        }
        self.ui_sidebar(ctx);
        self.ui_notice(ctx);

        let bg = style::pal(&ctx.style().visuals).bg;
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(bg)).show(ctx, |ui| match self.tab {
            Tab::Connect => self.ui_connect(ui),
            Tab::Hosting => style::page(ui, |ui| self.ui_hosting(ui)),
            Tab::Settings => style::page(ui, |ui| self.ui_settings(ui)),
        });
        self.relay_seen.end_frame();

        self.ui_dialogs(ctx);
    }
}

// ======================= 화면 =======================
impl Main {
    /// 대화 상자: 닫기 확인, 컴퓨터 추가/편집, 삭제 확인, 인증서 확인, 비밀번호
    fn ui_dialogs(&mut self, ctx: &egui::Context) {
        let p = style::pal(&ctx.style().visuals);
        // 설치 없이 호스팅 중에 창을 닫으려 할 때
        if self.confirm_close {
            let mut answer = None;
            style::dialog(ctx, "close", 400.0, |ui| {
                style::dialog_title(ui, Some((style::I_WARN, ORANGE)), tr("창을 닫으면 이 PC 호스팅이 끝납니다", "Closing the window ends hosting"));
                ui.label(RichText::new(tr("접속해 있는 기기는 연결이 끊깁니다.", "Any connected device is disconnected.")).color(p.weak));
                style::dialog_buttons(ui, |ui| {
                    if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        answer = Some(false);
                    }
                    if ui.add(style::danger_button(ui, tr("호스팅 끝내고 닫기", "Stop hosting and close"))).clicked() {
                        answer = Some(true);
                    }
                });
            });
            match answer {
                Some(true) => {
                    self.confirm_close = false;
                    self.stop_portable();
                    self.closing = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Some(false) => self.confirm_close = false,
                None => {}
            }
        }
        // 컴퓨터 추가/편집
        if let Some(mut e) = self.edit.take() {
            let mut close = false;
            let mut save = false;
            let h = e.id.as_deref().and_then(|id| self.host(id));
            style::dialog(ctx, "edit", 460.0, |ui| {
                let title = if e.id.is_some() { tr("컴퓨터 편집", "Edit computer") } else { tr("컴퓨터 추가", "Add computer") };
                style::dialog_title(ui, None, title);
                let hostname = h.as_ref().map(|h| h.hostname.clone()).unwrap_or_default();
                let name_hint = if hostname.is_empty() { tr("비워 두면 그 컴퓨터 이름을 씁니다", "Leave empty to use the computer's name").to_string() } else { hostname };
                let field = |ui: &mut egui::Ui, label: &str| {
                    ui.add_space(4.0);
                    ui.label(RichText::new(label).size(13.5).strong().color(p.weak));
                };
                if e.id.is_none() {
                    field(ui, tr("주소 또는 ID", "Address or ID"));
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut e.addr)
                            .hint_text(tr("x.x.x.x:8443 또는 123 456 789", "x.x.x.x:8443 or 123 456 789"))
                            .desired_width(f32::INFINITY)
                            .margin(egui::Margin::symmetric(10, 7)),
                    );
                    if e.addr.is_empty() && e.name.is_empty() && !r.has_focus() && ui.memory(|m| m.focused().is_none()) {
                        r.request_focus();
                    }
                    ui.label(hint(tr(
                        "같은 네트워크면 그 PC의 주소, Tailscale이면 Tailscale 주소, 인터넷 너머면 그 PC의 ‘이 PC 호스팅’ 탭에 나오는 들락 ID (중계 서버 필요).",
                        "On the same network use the PC's address, with Tailscale its Tailscale address, and over the internet the Deullak ID shown on that PC's ‘Host this PC’ tab (needs a relay server).",
                    )).size(12.5));
                    ui.add_space(8.0);
                }
                field(ui, tr("이름", "Name"));
                ui.add(egui::TextEdit::singleline(&mut e.name).hint_text(name_hint).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(10, 7)));
                if e.id.is_none() {
                    ui.add_space(10.0);
                    style::inset_box(ui, |ui| {
                        ui.horizontal_top(|ui| {
                            ui.label(style::ico(style::I_INFO).color(style::accent_text(ui)));
                            ui.add(egui::Label::new(hint(tr(
                                "한 번 연결하면 그 컴퓨터의 다른 연결 방식(같은 네트워크·Tailscale·들락 ID)은 저절로 더해집니다.",
                                "After the first connection, the computer's other ways to connect (same network, Tailscale, Deullak ID) are added automatically.",
                            )).size(12.5)).wrap());
                        });
                    });
                } else {
                    ui.add_space(10.0);
                    field(ui, tr("연결 방식 (주소·ID)", "Ways to connect (addresses and IDs)"));
                    let mut remove = None;
                    let n = e.routes.len();
                    egui::ScrollArea::vertical().max_height(250.0).auto_shrink([false, true]).show(ui, |ui| style::group(ui, |ui| {
                        for (i, u) in e.routes.iter().enumerate() {
                            if i > 0 {
                                style::row_sep(ui);
                            }
                            let m = Method { url: u.clone(), relay_only: false };
                            let auto = h.as_ref().and_then(|h| h.route(u)).is_some_and(|r| r.auto);
                            let kind = match m.kind() {
                                store::Kind::IdDirect => tr("들락 ID", "Deullak ID"),
                                k => routes::kind_name(k),
                            };
                            style::row_with(
                                ui,
                                |ui| {
                                    ui.label(kind);
                                    let mut sub = routes::method_addr(&m);
                                    if auto {
                                        sub = format!("{sub} · {}", tr("호스트가 알려 줌", "reported by the host"));
                                    }
                                    ui.label(hint(sub).size(12.5));
                                },
                                |ui| {
                                    if n > 1 && style::icon_button(ui, style::I_DELETE, tr("이 방식 지우기", "Remove this one")).clicked() {
                                        remove = Some(i);
                                    }
                                },
                            );
                        }
                    }));
                    if let Some(i) = remove {
                        e.routes.remove(i);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let w = ui.available_width() - 80.0;
                        ui.add(
                            egui::TextEdit::singleline(&mut e.addr)
                                .hint_text(tr("주소나 ID 더하기", "Add an address or ID"))
                                .desired_width(w)
                                .margin(egui::Margin::symmetric(10, 7)),
                        );
                        if ui.add_enabled(!e.addr.trim().is_empty(), egui::Button::new(tr("더하기", "Add"))).clicked() {
                            let u = store::norm_route(&e.addr);
                            if !e.routes.contains(&u) {
                                e.routes.push(u);
                            }
                            e.addr.clear();
                        }
                    });
                    ui.label(hint(tr(
                        "호스트가 알려 준 연결 방식은 지워도 다음에 연결할 때 다시 생길 수 있습니다.",
                        "Ones reported by the host may come back after the next connection.",
                    )).size(12.5));
                }
                if let Some(err) = &e.err {
                    ui.add_space(4.0);
                    ui.label(RichText::new(err).color(RED));
                }
                style::dialog_buttons(ui, |ui| {
                    if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        close = true;
                    }
                    if ui.add(primary(ui, tr("저장", "Save"))).clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        save = true;
                    }
                });
            });
            if save {
                // 넣는 중인 주소도 같이
                let pending = store::norm_route(&e.addr);
                let mut list = e.routes.clone();
                if !pending.is_empty() && !list.contains(&pending) {
                    list.push(pending);
                }
                // (같은 주소가 다른 컴퓨터에 있어도 막지 않는다 — 집과 회사가 둘 다 192.168.0.5일 수 있고,
                //  같은 컴퓨터를 또 넣은 것이면 첫 연결 때 인증서 지문으로 하나로 합쳐진다)
                if list.is_empty() {
                    e.err = Some(tr("주소나 ID를 넣으세요", "Enter an address or ID").into());
                } else {
                    let (id, name) = (e.id.clone(), e.name.trim().to_string());
                    let new_id = store::new_id();
                    self.sel = Some(id.clone().unwrap_or_else(|| new_id.clone()));
                    self.store = store::update(|s| match id.as_deref().and_then(|id| s.host_mut(id)) {
                        Some(h) => {
                            h.name = name.clone();
                            h.routes.retain(|r| list.contains(&r.url));
                            for u in &list {
                                if h.route(u).is_none() {
                                    h.routes.push(store::Route { url: u.clone(), ..Default::default() });
                                }
                            }
                            if h.route(&h.url).is_none() {
                                h.url = list[0].clone();
                            }
                        }
                        None => s.hosts.push(HostEntry {
                            id: new_id.clone(),
                            name: name.clone(),
                            url: list[0].clone(),
                            routes: list.iter().map(|u| store::Route { url: u.clone(), ..Default::default() }).collect(),
                            ..Default::default()
                        }),
                    });
                    if let Some(id) = &e.id {
                        self.pick.remove(id);
                        self.drop_host_meas(id);
                    }
                    self.reach_at = Instant::now() - Duration::from_secs(3600);
                    close = true;
                }
            }
            if !close {
                self.edit = Some(e);
            }
        }

        // 삭제 확인
        if let Some(id) = self.delete.clone() {
            let name = self.host(&id).map(|h| h.display_name()).unwrap_or_default();
            let mut answer = None;
            style::dialog(ctx, "delete", 400.0, |ui| {
                let title = if ko() { format!("‘{name}’을(를) 목록에서 지울까요?") } else { format!("Remove ‘{name}’ from the list?") };
                style::dialog_title(ui, Some((style::I_DELETE, RED)), &title);
                ui.label(RichText::new(tr("저장된 로그인과 인증서 확인도 지워집니다.", "Its saved sign-in and certificate confirmation are removed too.")).color(p.weak));
                style::dialog_buttons(ui, |ui| {
                    if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        answer = Some(false);
                    }
                    if ui.add(style::danger_button(ui, tr("지우기", "Remove"))).clicked() {
                        answer = Some(true);
                    }
                });
            });
            match answer {
                Some(true) => {
                    self.store = store::update(|s| s.hosts.retain(|h| h.id != id));
                    self.cancel_wake(&id);
                    self.pick.remove(&id);
                    self.drop_host_meas(&id);
                    if self.sel.as_deref() == Some(id.as_str()) {
                        self.sel = None;
                    }
                    self.delete = None;
                }
                Some(false) => self.delete = None,
                None => {}
            }
        }

        // 인증서 확인
        if let Flow::Cert { id, fp, changed } = &self.flow {
            let (id, fp, changed) = (id.clone(), *fp, *changed);
            let conn_url = self.conn_url(&id);
            let short: Vec<String> = fp[..8].iter().map(|b| format!("{b:02X}")).collect();
            let mut answer = None;
            style::dialog(ctx, "cert", 460.0, |ui| {
                let key = store::pin_key(&conn_url);
                if changed {
                    style::dialog_title(ui, Some((style::I_WARN, ORANGE)), tr("인증서가 전과 다릅니다", "The certificate has changed"));
                    ui.add(egui::Label::new(if ko() { format!("{key}의 인증서가 저장된 것과 다릅니다.") } else { format!("{key}'s certificate differs from the saved one.") }).wrap());
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(tr(
                        "호스트를 다시 설치했거나 인증서를 새로 만들었다면 정상입니다. 그런 적이 없다면 다른 PC일 수 있으니 접속하지 마세요.",
                        "That's expected if the host was reinstalled or its certificate renewed. Otherwise it may be a different PC — don't connect.",
                    )).color(p.weak)).wrap());
                } else {
                    style::dialog_title(ui, Some((style::I_SHIELD, style::accent_text(ui))), tr("처음 접속하는 호스트입니다", "First connection to this host"));
                    ui.add(egui::Label::new(if ko() {
                        format!("{key}는 자체 서명 인증서를 씁니다 (호스트가 직접 만든 인증서).")
                    } else {
                        format!("{key} uses a self-signed certificate (made by the host itself).")
                    }).wrap());
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(tr(
                        "내 호스트가 맞으면 ‘접속’을 누르세요. 다음부터는 이 인증서일 때만 접속합니다.",
                        "If this is your host, press ‘Connect’. From then on only this certificate is accepted.",
                    )).color(p.weak)).wrap());
                }
                ui.add_space(12.0);
                style::inset_box(ui, |ui| {
                    ui.label(RichText::new(tr("인증서 지문", "Certificate fingerprint")).size(12.5).color(p.weak));
                    ui.label(RichText::new(format!("{}…", short.join(":"))).monospace().size(15.0).strong());
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(hint(tr(
                        "원격 PC의 들락 창 ‘이 PC 호스팅’ 탭에 나오는 지문과 같은지 보세요.",
                        "Check that it matches the fingerprint on the remote PC's ‘Host this PC’ tab in Deullak.",
                    )).size(12.5)).wrap());
                });
                style::dialog_buttons(ui, |ui| {
                    if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        answer = Some(false);
                    }
                    // 지문이 바뀐 경우엔 접속을 권하지 않는다 (빨간 단추)
                    let go = if changed { style::danger_button(ui, tr("그래도 접속", "Connect anyway")) } else { primary(ui, tr("접속", "Connect")) };
                    if ui.add(go).clicked() {
                        answer = Some(true);
                    }
                });
            });
            match answer {
                Some(true) => {
                    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
                    let id = self.set_pin(&id, hex);
                    self.after_cert(&id, viewer::Tls::Pin(fp));
                }
                Some(false) => {
                    self.flow = Flow::Idle;
                    self.conn = None;
                }
                None => {}
            }
        }

        // 비밀번호
        let mut submit = false;
        let mut cancel = false;
        let conn_label = self.conn.as_ref().map(|m| format!("{} · {}", routes::kind_name(m.kind()), routes::method_addr(m))).unwrap_or_default();
        if let Flow::Password { id, pw, err, busy, .. } = &mut self.flow {
            let name = self.store.host(id).map(|h| h.display_name()).unwrap_or_default();
            style::dialog(ctx, "password", 400.0, |ui| {
                let title = if ko() { format!("{name}에 로그인") } else { format!("Sign in to {name}") };
                style::dialog_title(ui, Some((style::I_LOCK, style::accent_text(ui))), &title);
                ui.label(RichText::new(&conn_label).color(p.weak).size(13.0));
                ui.add_space(12.0);
                let r = ui.add_enabled(
                    !*busy,
                    egui::TextEdit::singleline(pw)
                        .password(true)
                        .hint_text(tr("호스트 접속 비밀번호", "Host connection password"))
                        .desired_width(f32::INFINITY)
                        .margin(egui::Margin::symmetric(10, 8)),
                );
                if !*busy && !r.has_focus() && pw.is_empty() {
                    r.request_focus();
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                if let Some(e) = err {
                    ui.add_space(2.0);
                    ui.label(RichText::new(e.as_str()).color(RED));
                }
                ui.add_space(4.0);
                ui.label(hint(tr("한 번 로그인하면 7일 동안 다시 묻지 않습니다.", "After signing in once, you won't be asked again for 7 days.")).size(12.5));
                style::dialog_buttons(ui, |ui| {
                    if *busy {
                        ui.label(RichText::new(tr("로그인 중…", "Signing in…")).color(p.weak));
                        ui.spinner();
                    } else {
                        if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            cancel = true;
                        }
                        if ui.add(primary(ui, tr("로그인", "Sign in"))).clicked() {
                            submit = true;
                        }
                    }
                });
            });
        }
        if submit {
            self.login(ctx);
        }
        if cancel {
            self.flow = Flow::Idle;
            self.conn = None;
        }

        // 휴대폰 브라우저 접속 QR 크게 보기
        if self.qr_zoom {
            if let Some(tex) = self.qr_tex.clone() {
                let url = self.qr_url.clone();
                let mut close = false;
                let mut copied = false;
                let resp = style::dialog(ctx, "qr_zoom", 400.0, |ui| {
                    style::dialog_title(ui, Some((style::I_PHONE, style::accent_text(ui))), tr("휴대폰으로 찍어서 열기", "Scan with your phone"));
                    ui.vertical_centered(|ui| {
                        egui::Frame::NONE.fill(Color32::WHITE).corner_radius(egui::CornerRadius::same(12)).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                            ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(260.0, 260.0)));
                        });
                    });
                    ui.add_space(12.0);
                    style::inset_box(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(&url).monospace().size(13.0)).wrap());
                    });
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(hint(tr(
                        "처음 열면 경고 화면이 나옵니다 — 계속한 뒤 인증서 지문이 ‘이 PC 호스팅’ 탭의 지문과 같은지 확인하세요.",
                        "The first time, a warning page appears — continue, then check that the certificate fingerprint matches the one on the ‘Host this PC’ tab.",
                    )).size(12.5)).wrap());
                    style::dialog_buttons(ui, |ui| {
                        if ui.button(tr("닫기", "Close")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            close = true;
                        }
                        if ui.button(tr("주소 복사", "Copy address")).clicked() {
                            ui.ctx().copy_text(url.clone());
                            copied = true;
                        }
                    });
                });
                if resp.should_close() {
                    close = true;
                }
                if copied {
                    self.note(format!("{}: {url}", tr("복사했습니다", "Copied")), false);
                }
                if close {
                    self.qr_zoom = false;
                }
            } else {
                self.qr_zoom = false;
            }
        }
    }
}

/// 호스트의 중계 등록 상태: 호스트가 쓴 상태(agent.relay)가 있으면 그것, 호스트가 아직 안 돌면 설정만 보고
fn relay_state(agent: &Value, cfg: &Value) -> Value {
    if agent["relay"].is_object() {
        return agent["relay"].clone();
    }
    if cfg["set"].as_bool() == Some(true) {
        return json!({
            "id": cfg["id"],
            "state": "connecting",
            "web": cfg["web"],
            "web_domain": cfg["web_domain"],
        });
    }
    json!({"id": cfg["id"], "state": "off"})
}

/// QR 코드 모듈을 egui ColorImage로 변환 (여백 4칸, 검정/흰색)
fn make_qr_image(text: &str) -> Option<egui::ColorImage> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let w = code.width();
    let quiet = 4;
    let n = w + quiet * 2;
    let mut img = egui::ColorImage::filled([n, n], Color32::WHITE);
    for y in 0..w {
        for x in 0..w {
            if code[(x, y)] == qrcode::Color::Dark {
                img[(x + quiet, y + quiet)] = Color32::BLACK;
            }
        }
    }
    Some(img)
}

/// web_url("https://<id>-<tag>.<base>:<port>")에서 sslip.io가 아닌 내 도메인만 꺼낸다
fn custom_domain_from_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let host_port = rest.split('/').next()?;
    let host = host_port.rsplit_once(':').map(|(h, _)| h).unwrap_or(host_port);
    let (_, base) = host.split_once('.')?;
    if base.is_empty() || base.eq_ignore_ascii_case("sslip.io") || base.to_ascii_lowercase().ends_with(".sslip.io") {
        return None;
    }
    Some(base.to_string())
}

/// "1 day ago" / "3 days ago"
fn en_ago(n: u64, unit: &str) -> String {
    if n == 1 { format!("1 {unit} ago") } else { format!("{n} {unit}s ago") }
}

/// "3분 전" 같은 표시
fn ago(t: u64) -> String {
    if t == 0 {
        return tr("아직 없음", "never").into();
    }
    let d = store::unix_now().saturating_sub(t);
    let k = ko();
    match d {
        0..60 => tr("방금", "just now").into(),
        60..3600 => if k { format!("{}분 전", d / 60) } else { format!("{} min ago", d / 60) },
        3600..86400 => if k { format!("{}시간 전", d / 3600) } else { format!("{} h ago", d / 3600) },
        86400..5_184_000 => if k { format!("{}일 전", d / 86400) } else { en_ago(d / 86400, "day") },
        5_184_000..31_536_000 => if k { format!("{}개월 전", d / 2_592_000) } else { en_ago(d / 2_592_000, "month") },
        _ => if k { format!("{}년 전", d / 31_536_000) } else { en_ago(d / 31_536_000, "year") },
    }
}

/// t부터 지금까지: "1분 미만", "12분", "3시간", "2일"
fn duration(t: u64) -> String {
    let d = store::unix_now().saturating_sub(t);
    let k = ko();
    match d {
        0..60 => tr("1분 미만", "under a minute").into(),
        60..3600 => if k { format!("{}분", d / 60) } else { format!("{} min", d / 60) },
        3600..86400 => if k { format!("{}시간 {}분", d / 3600, d % 3600 / 60) } else { format!("{} h {} min", d / 3600, d % 3600 / 60) },
        _ => if k { format!("{}일", d / 86400) } else { format!("{} days", d / 86400) },
    }
}

fn svc_state(s: &str) -> &'static str {
    match s {
        "Stopped" => tr("멈춤", "stopped"),
        "StartPending" => tr("시작하는 중", "starting"),
        "StopPending" => tr("멈추는 중", "stopping"),
        "Running" => tr("실행 중 — 응답 없음", "running but not responding"),
        _ => tr("알 수 없음", "unknown"),
    }
}

/// 제어 파이프 요청에 화면 언어를 붙인다 (서비스가 오류 문장을 그 언어로)
fn with_lang(mut v: Value) -> Value {
    v["lang"] = json!(lang::current().code());
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_image_has_quiet_zone_and_modules() {
        let img = make_qr_image("https://123456789-abcdef.1-2-3-4.sslip.io:8444").expect("QR 생성");
        let [w, h] = img.size;
        assert_eq!(w, h);
        assert!(w >= 21 + 8);
        // 바깥 여백 4칸은 모두 흰색
        for y in 0..w {
            for x in 0..w {
                if x < 4 || y < 4 || x >= w - 4 || y >= w - 4 {
                    assert_eq!(img[(x, y)], Color32::WHITE);
                }
            }
        }
        // 안쪽에는 검정 모듈이 있어야 함 (찾기 무늬 모서리 (4, 4)는 늘 검정)
        assert_eq!(img[(4, 4)], Color32::BLACK);
    }

    #[test]
    fn long_notices_stay_longer() {
        assert_eq!(notice_extra("비밀번호 바꾸기: 완료"), Duration::ZERO);
        assert_eq!(notice_extra(&"가".repeat(280)), Duration::from_secs(20));
        assert_eq!(notice_extra(&"가".repeat(9999)), Duration::from_secs(50));
        // ui_notice는 지난 시간으로 판단한다: 뒤로 미룬 시각은 아직 0초 지난 것
        assert_eq!((Instant::now() + Duration::from_secs(20)).elapsed(), Duration::ZERO);
    }

    #[test]
    fn custom_domain_extracts_non_sslip_only() {
        assert_eq!(custom_domain_from_url("https://123456789-abcdef.1-2-3-4.sslip.io:8444"), None);
        assert_eq!(
            custom_domain_from_url("https://123456789-abcdef.myhome.duckdns.org:8444").as_deref(),
            Some("myhome.duckdns.org")
        );
        assert_eq!(
            custom_domain_from_url("https://123456789-abcdef.home.example.com").as_deref(),
            Some("home.example.com")
        );
    }
}
