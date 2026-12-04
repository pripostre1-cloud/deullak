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
use viewer::store::{self, HostEntry};

const FPS: [u32; 7] = [0, 30, 60, 120, 144, 165, 240];
const BITRATES: [u32; 7] = [5, 10, 20, 35, 50, 80, 120];
const CODECS: [(&str, &str); 3] = [("h264", "H.264"), ("hevc", "H.265 (HEVC)"), ("av1", "AV1")];
const GREEN: Color32 = Color32::from_rgb(0x3f, 0xb9, 0x50);
const ORANGE: Color32 = Color32::from_rgb(0xe0, 0x8a, 0x1e);
const RED: Color32 = Color32::from_rgb(0xe0, 0x4f, 0x4f);

pub fn run() -> i32 {
    store::migrate_legacy();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(tr("들락", "Deullak"))
            .with_inner_size([760.0, 600.0])
            .with_min_inner_size([560.0, 440.0])
            .with_icon(std::sync::Arc::new(icon())),
        ..Default::default()
    };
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
    PortableStarted { pw: String, r: Result<Option<Child>, String> },
    /// 임시 서비스의 비밀번호를 바꿈
    PortablePw { pw: String, r: Result<Value, String> },
    /// 중계 서버 연결 시험 결과 (Ok: 알림 문장)
    RelayTest(Result<String, String>),
    Action { what: String, r: Result<Value, String> },
    Log(Result<Value, String>),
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

/// 호스트 추가/편집 창
struct Editing {
    id: Option<String>,
    name: String,
    addr: String,
    err: Option<String>,
}

struct Main {
    tab: Tab,
    store: store::Store,
    store_at: Instant,
    flow: Flow,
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
    relay_init: bool,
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
            port: String::new(),
            portable: None,
            want_system: false,
            svc_temp: false,
            confirm_close: false,
            closing: false,
            relay_edit: String::new(),
            relay_init: false,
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
        self.notice = Some((s.into(), error, Instant::now()));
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
                    let m = if ko() {
                        format!("호스트에 연결할 수 없습니다 — 호스트가 켜져 있는지, 주소가 맞는지 확인하세요.\n{e}")
                    } else {
                        format!("Can't reach the host — check that it is running and the address is right.\n{e}")
                    };
                    self.note(m, true);
                }
                Ok(Ok(tls)) => self.after_cert(&id, tls),
                Ok(Err(fp)) => {
                    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
                    let pin = self.host(&id).map(|h| h.pin).unwrap_or_default();
                    if pin == hex {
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
                match (r, self.portable.as_mut()) {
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
            Msg::Action { what, r } => {
                self.busy = None;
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
    fn connect(&mut self, ctx: &egui::Context, id: &str) {
        let Some(h) = self.host(id) else { return };
        self.flow = Flow::Busy { what: if ko() { format!("{} 확인 중…", h.name) } else { format!("Checking {}…", h.name) } };
        let (tx, ctx, id) = (self.tx.clone(), ctx.clone(), id.to_string());
        std::thread::spawn(move || {
            let r = viewer::probe_tls(&h.url);
            let _ = tx.send(Msg::Probed { id, r });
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
        let Some(h) = self.store.hosts.iter().find(|h| &h.id == id).cloned() else { return };
        *busy = true;
        *err = None;
        let (tx, ctx, id, tls, pw) = (self.tx.clone(), ctx.clone(), id.clone(), tls.clone(), std::mem::take(pw));
        std::thread::spawn(move || {
            let r = viewer::login_token(&h.url, tls.clone(), &pw);
            let _ = tx.send(Msg::LoggedIn { id, tls, r });
            ctx.request_repaint();
        });
    }

    /// 원격 화면 창을 띄운다
    fn launch(&mut self, id: &str) {
        self.store = store::update(|s| {
            if let Some(h) = s.hosts.iter_mut().find(|h| h.id == id) {
                h.last = store::unix_now();
            }
        });
        let name = self.host(id).map(|h| h.name).unwrap_or_default();
        match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).args(["--view", "--host", id]).spawn()) {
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
        self.busy = Some(what.to_string());
        let (tx, ctx, what) = (self.tx.clone(), ctx.clone(), what.to_string());
        std::thread::spawn(move || {
            let r = host::pipe::request(&with_lang(req));
            let _ = tx.send(Msg::Action { what, r });
            ctx.request_repaint();
        });
    }

    fn fetch_log(&mut self, ctx: &egui::Context) {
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
                Mode::User => spawn_user_host(&pw).map(Some),
                Mode::System => start_temp_service(&pw).map(|()| None),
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

/// 일반 권한 호스트 띄우기: %LOCALAPPDATA%\Deullak\host에 비밀번호(해시)를 쓰고 Deullak.exe --agent --owner <이 창>
fn spawn_user_host(pw: &str) -> Result<Child, String> {
    let dir = host::config::user_host_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let hash = host::config::hash_password(pw);
    // 인터넷 너머 연결: 이 기기 설정의 중계 서버·휴대폰 브라우저 접속을 이 호스트도 쓴다
    let st = store::load();
    let relay = st.viewer.relay.trim().to_string();
    let relay_web = st.relay_web;
    let relay_web_domain = st.relay_web_domain.trim().to_string();
    host::config::update(&dir, |v| {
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
    })?;
    let _ = std::fs::remove_file(dir.join("status.json"));
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .arg("--agent")
        .arg("--data-dir")
        .arg(&dir)
        .arg("--owner")
        .arg(std::process::id().to_string())
        .spawn()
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
        if self.tab != Tab::Connect {
            self.poll_status(ctx);
            ctx.request_repaint_after(Duration::from_secs(2));
        }
        if self.portable.is_some() {
            self.poll_user_host();
            ctx.request_repaint_after(Duration::from_secs(1));
            // 창을 닫으면 호스팅이 끝나므로 먼저 묻는다
            if !self.closing && ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_close = true;
            }
        }

        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(tr("들락", "Deullak")).size(20.0).strong());
                ui.add_space(16.0);
                for (t, name) in [
                    (Tab::Connect, tr("연결", "Connect")),
                    (Tab::Hosting, tr("이 PC 호스팅", "Host this PC")),
                    (Tab::Settings, tr("설정", "Settings")),
                ] {
                    if ui.selectable_label(self.tab == t, RichText::new(name).size(16.0)).clicked() {
                        self.tab = t;
                    }
                }
            });
            ui.add_space(4.0);
        });

        let show_notice = matches!(&self.notice, Some((_, _, t)) if t.elapsed() < Duration::from_secs(8));
        if show_notice {
            let (text, error) = self.notice.as_ref().map(|(s, e, _)| (s.clone(), *e)).unwrap_or_default();
            egui::TopBottomPanel::bottom("notice").show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(RichText::new(text).color(if error { RED } else { ui.visuals().text_color() }));
                ui.add_space(4.0);
            });
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.tab {
                Tab::Connect => self.ui_connect(ui),
                Tab::Hosting => self.ui_hosting(ui),
                Tab::Settings => self.ui_settings(ui),
            });
        });

        self.ui_dialogs(ctx);
    }
}

// ======================= 화면 =======================
impl Main {
    fn ui_connect(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.heading(tr("원격 PC에 연결", "Connect to a remote PC"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(tr("＋ 호스트 추가", "＋ Add host")).clicked() {
                    self.edit = Some(Editing { id: None, name: String::new(), addr: String::new(), err: None });
                }
            });
        });
        ui.add_space(8.0);
        if let Flow::Busy { what } = &self.flow {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(what.as_str());
            });
            ui.add_space(6.0);
        }
        if self.store.hosts.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(tr("저장된 호스트가 없습니다", "No saved hosts")).size(17.0));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(tr(
                        "‘호스트 추가’로 원격 PC의 주소를 넣으세요. 예: 192.168.0.2:8443",
                        "Use ‘Add host’ to enter the remote PC's address, e.g. 192.168.0.2:8443",
                    ))
                    .weak(),
                );
                ui.label(
                    RichText::new(tr(
                        "원격 PC의 ‘이 PC 호스팅’ 탭에 접속 주소가 나옵니다.",
                        "The address is shown on the remote PC's ‘Host this PC’ tab.",
                    ))
                    .weak(),
                );
            });
            return;
        }
        let busy = !matches!(self.flow, Flow::Idle);
        let hosts = self.store.hosts.clone();
        for h in hosts {
            egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&h.name).size(17.0).strong());
                        ui.label(RichText::new(addr_label(&h.url)).weak());
                        ui.label(RichText::new(format!("{}: {}", tr("마지막 접속", "Last connected"), ago(h.last))).weak().size(13.0));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(tr("삭제", "Delete")).clicked() {
                            self.delete = Some(h.id.clone());
                        }
                        if ui.button(tr("편집", "Edit")).clicked() {
                            self.edit = Some(Editing { id: Some(h.id.clone()), name: h.name.clone(), addr: store::pin_key(&h.url), err: None });
                        }
                        let b = egui::Button::new(RichText::new(tr("  연결  ", "  Connect  ")).strong()).fill(ui.visuals().selection.bg_fill);
                        if ui.add_enabled(!busy, b).clicked() {
                            self.connect(&ctx, &h.id);
                        }
                    });
                });
            });
            ui.add_space(6.0);
        }
    }

    fn ui_hosting(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(6.0);
        ui.heading(tr("이 PC 호스팅", "Host this PC"));
        ui.add_space(8.0);
        let busy = self.busy.is_some();
        // 이 창이 설치 없이 호스팅 중
        if let Some(mode) = self.portable.as_ref().map(|p| p.mode) {
            let v = match &self.status {
                Some(Ok(v)) if mode == Mode::System && v["temporary"].as_bool() == Some(true) => Some(v.clone()),
                _ => None,
            };
            self.ui_portable(ui, &ctx, v);
            return;
        }
        let Some(status) = self.status.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr("확인 중…", "Checking…"));
            });
            return;
        };
        let v = match status {
            // 다른 들락 창이 시작한 임시 호스팅
            Ok(v) if v["temporary"].as_bool() == Some(true) => {
                self.ui_portable(ui, &ctx, Some(v));
                return;
            }
            Ok(v) => v,
            Err(e) => {
                match self.svc.as_deref() {
                    // 설치된 호스팅이 없음 (임시 서비스 등록만 남은 것도)
                    None => self.ui_start(ui, &ctx),
                    Some(_) if self.svc_temp => self.ui_start(ui, &ctx),
                    Some(state) => {
                        let m = if ko() {
                            format!("호스트 서비스가 멈춰 있습니다 ({})", svc_state(state))
                        } else {
                            format!("The host service is not responding ({})", svc_state(state))
                        };
                        ui.label(RichText::new(m).size(17.0).color(ORANGE));
                        ui.label(RichText::new(e).weak());
                        ui.add_space(8.0);
                        if ui
                            .add_enabled(!busy, egui::Button::new(tr("다시 설치해서 시작 (관리자 확인)", "Reinstall and start (administrator approval)")))
                            .clicked()
                        {
                            self.install(&ctx, false);
                        }
                    }
                }
                if let Some(b) = &self.busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("{b}{}", tr(" 중…", "…")));
                    });
                }
                return;
            }
        };
        let admin = v["admin"].as_bool() == Some(true);
        let running = v["running"].as_bool() == Some(true);
        let enabled = v["enabled"].as_bool() == Some(true);
        let port = v["port"].as_u64().unwrap_or(0);
        let has_pw = v["has_password"].as_bool() == Some(true);
        let can = admin && !busy;

        // 상태
        egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (dot, text) = if running {
                    (GREEN, if ko() { format!("호스팅 중 — 포트 {port}") } else { format!("Hosting — port {port}") })
                } else if !enabled {
                    (Color32::GRAY, tr("꺼져 있음", "Off").to_string())
                } else {
                    (ORANGE, v["note"].as_str().filter(|s| !s.is_empty()).unwrap_or(tr("시작하는 중", "Starting")).to_string())
                };
                ui.label(RichText::new("●").color(dot).size(18.0));
                ui.label(RichText::new(text).size(17.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if enabled { tr("호스팅 끄기", "Turn hosting off") } else { tr("호스팅 켜기", "Turn hosting on") };
                    if ui.add_enabled(can, egui::Button::new(label)).clicked() {
                        self.action(&ctx, label, json!({"cmd": "set_enabled", "on": !enabled}));
                    }
                });
            });
            if let Some(b) = &self.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("{b}{}", tr(" 중…", "…")));
                });
            }
        });
        if !admin {
            ui.label(
                RichText::new(tr(
                    "설정을 바꾸려면 이 PC의 관리자 계정으로 로그인해야 합니다.",
                    "Changing these settings requires an administrator account on this PC.",
                ))
                .color(ORANGE),
            );
        }
        ui.add_space(8.0);

        // 접속 주소, 인터넷 너머 ID, 지금 접속한 기기
        self.ui_addrs(ui, port);
        ui.add_space(8.0);
        let r = relay_state(&v["agent"], &v["relay"]);
        self.ui_relay_id(ui, &ctx, &r, &v["relay"], RelayHostKind::Installed { can });
        ui.add_space(8.0);
        self.ui_cert(ui, &v["agent"]);
        ui_viewer(ui, &v["agent"]);
        ui.add_space(8.0);

        // 비밀번호
        ui.label(RichText::new(tr("접속 비밀번호", "Connection password")).strong());
        if !has_pw {
            ui.label(
                RichText::new(tr(
                    "아직 비밀번호가 없어서 접속할 수 없습니다. 8자 이상으로 정하세요.",
                    "No password yet, so nobody can connect. Set one with 8 or more characters.",
                ))
                .color(ORANGE),
            );
            self.pw_open = true;
        }
        if !self.pw_open {
            if ui.add_enabled(can, egui::Button::new(tr("비밀번호 바꾸기", "Change password"))).clicked() {
                self.pw_open = true;
            }
        } else {
            egui::Grid::new("pw").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                ui.label(tr("새 비밀번호", "New password"));
                ui.add(egui::TextEdit::singleline(&mut self.pw1).password(true).desired_width(220.0));
                ui.end_row();
                ui.label(tr("한 번 더", "Again"));
                ui.add(egui::TextEdit::singleline(&mut self.pw2).password(true).desired_width(220.0));
                ui.end_row();
            });
            let n = self.pw1.chars().count();
            let problem = if n == 0 {
                None
            } else if n < 8 {
                Some(if ko() { format!("{n}자 — 8자 이상이어야 합니다") } else { format!("{n} characters — needs 8 or more") })
            } else if self.pw1 != self.pw2 {
                Some(tr("두 번 입력한 비밀번호가 다릅니다", "The two passwords don't match").to_string())
            } else {
                None
            };
            if let Some(p) = &problem {
                ui.label(RichText::new(p).color(ORANGE).size(13.0));
            }
            ui.horizontal(|ui| {
                let ok = n >= 8 && problem.is_none();
                if ui.add_enabled(can && ok, egui::Button::new(tr("저장", "Save"))).clicked() {
                    let pw = std::mem::take(&mut self.pw1);
                    self.pw2.clear();
                    self.pw_open = false;
                    self.action(&ctx, tr("비밀번호 바꾸기", "Change password"), json!({"cmd": "set_password", "pw": pw}));
                }
                if has_pw && ui.button(tr("취소", "Cancel")).clicked() {
                    self.pw1.clear();
                    self.pw2.clear();
                    self.pw_open = false;
                }
            });
            ui.label(
                RichText::new(tr(
                    "바꾸면 호스트가 다시 시작되고, 접속해 있던 기기는 새 비밀번호로 다시 로그인해야 합니다.",
                    "The host restarts, and connected devices have to sign in again with the new password.",
                ))
                .weak()
                .size(13.0),
            );
        }
        ui.add_space(8.0);

        // 자동 시작·다시 시작·로그
        if let Some(mut auto) = v["autostart"].as_bool() {
            if ui.add_enabled(can, egui::Checkbox::new(&mut auto, tr("PC를 켜면 자동으로 시작", "Start with Windows"))).changed() {
                self.action(&ctx, tr("자동 시작 설정", "Start with Windows"), json!({"cmd": "set_autostart", "on": auto}));
            }
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(can, egui::Button::new(tr("호스트 다시 시작", "Restart host"))).clicked() {
                self.action(&ctx, tr("호스트 다시 시작", "Restart host"), json!({"cmd": "restart"}));
            }
            let label = if self.log.is_some() { tr("로그 새로 고침", "Refresh log") } else { tr("최근 로그 보기", "Show recent log") };
            if ui.add_enabled(can, egui::Button::new(label)).clicked() {
                self.fetch_log(&ctx);
            }
            if self.log.is_some() && ui.button(tr("로그 닫기", "Close log")).clicked() {
                self.log = None;
            }
        });
        if let Some(log) = &self.log {
            egui::ScrollArea::vertical().id_salt("log").max_height(260.0).stick_to_bottom(true).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(log).monospace().size(12.0)).wrap());
            });
        }
        ui.add_space(14.0);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("관리", "Manage")).weak());
            if ui.add_enabled(!busy, egui::Button::new(tr("다시 설치 (이 프로그램으로 업데이트)", "Reinstall (update from this program)"))).clicked() {
                self.install(&ctx, false);
            }
            if ui.add_enabled(!busy, egui::Button::new(tr("호스팅 제거", "Remove hosting"))).clicked() {
                self.install(&ctx, true);
            }
        });
    }

    /// 접속 주소 목록 (복사 버튼)
    fn ui_addrs(&mut self, ui: &mut egui::Ui, port: u64) {
        if self.addrs_at.elapsed() > Duration::from_secs(10) {
            self.addrs = host::addrs::local_ipv4s();
            self.addrs_at = Instant::now();
        }
        ui.label(RichText::new(tr("접속 주소", "Addresses")).strong());
        ui.label(
            RichText::new(tr(
                "다른 기기의 ‘호스트 추가’에 넣거나, 휴대폰 브라우저로 여세요.",
                "Enter one in ‘Add host’ on another device, or open it in a phone's browser.",
            ))
            .weak()
            .size(13.0),
        );
        let mut copied = None;
        for a in &self.addrs {
            let addr = format!("{}:{port}", a.ip);
            ui.horizontal(|ui| {
                ui.monospace(&addr);
                let kind = if a.tailscale { tr("Tailscale (밖에서도)", "Tailscale (from outside too)").to_string() } else { a.adapter.clone() };
                ui.label(RichText::new(kind).weak());
                if ui.small_button(tr("복사", "Copy")).clicked() {
                    ui.ctx().copy_text(addr.clone());
                    copied = Some(addr.clone());
                }
            });
        }
        if let Some(addr) = copied {
            self.note(format!("{}: {addr}", tr("복사했습니다", "Copied")), false);
        }
    }

    /// 호스팅 탭: 인터넷 너머 ID, 중계 서버 연결 상태, 휴대폰 브라우저 접속
    fn ui_relay_id(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, r: &Value, cfg: &Value, kind: RelayHostKind) {
        ui.label(RichText::new(tr("인터넷 너머 연결", "Over the internet")).strong());
        let state = r["state"].as_str().unwrap_or("off");
        let id = r["id"].as_str().unwrap_or("").to_string();
        if state == "off" || id.is_empty() {
            ui.label(
                RichText::new(tr(
                    "설정 탭에서 중계 서버를 정하면, 다른 네트워크에서도 이 PC의 ID로 접속할 수 있습니다.",
                    "Set a relay server on the Settings tab to reach this PC by its ID from other networks.",
                ))
                .weak()
                .size(13.0),
            );
            return;
        }
        let mut copied = false;
        ui.horizontal(|ui| {
            ui.label("ID");
            ui.label(RichText::new(relay::proto::format_id(&id)).monospace().size(18.0).strong());
            if ui.small_button(tr("복사", "Copy")).clicked() {
                ui.ctx().copy_text(id.clone());
                copied = true;
            }
            let (c, t) = match state {
                "connected" => (GREEN, tr("중계 서버에 연결됨", "Connected to the relay server")),
                "connecting" => (ORANGE, tr("중계 서버에 연결 중…", "Connecting to the relay server…")),
                _ => (RED, tr("중계 서버에 연결하지 못함", "Can't reach the relay server")),
            };
            ui.label(RichText::new("●").color(c));
            ui.label(RichText::new(t).weak());
        });
        if state == "error" {
            let e = if ko() { r["error"].as_str() } else { r["en"].as_str().or(r["error"].as_str()) };
            ui.label(RichText::new(e.unwrap_or("")).color(RED).size(13.0));
        }
        if copied {
            self.note(format!("{}: {}", tr("복사했습니다", "Copied"), relay::proto::format_id(&id)), false);
        }

        // 휴대폰 브라우저 접속 허용 (중계 서버)
        let can = match kind {
            RelayHostKind::Installed { can } | RelayHostKind::TempService { can } | RelayHostKind::UserHost { can } => can,
        };
        let web_on = match kind {
            RelayHostKind::Installed { .. } => r["web"].as_bool().or_else(|| cfg["web"].as_bool()).unwrap_or(false),
            RelayHostKind::TempService { .. } => r["web"].as_bool().or_else(|| cfg["web"].as_bool()).unwrap_or(self.store.relay_web),
            RelayHostKind::UserHost { .. } => r["web"].as_bool().unwrap_or(self.store.relay_web),
        };
        let web_url = r["web_url"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let host_domain = r["web_domain"]
            .as_str()
            .or_else(|| cfg["web_domain"].as_str())
            .or_else(|| cfg["relay_web_domain"].as_str())
            .map(str::to_string)
            .or_else(|| web_url.as_deref().and_then(custom_domain_from_url));
        if !self.relay_web_domain_init {
            self.relay_web_domain = match kind {
                RelayHostKind::UserHost { .. } => self.store.relay_web_domain.clone(),
                RelayHostKind::Installed { .. } | RelayHostKind::TempService { .. } => {
                    host_domain.clone().unwrap_or_else(|| self.store.relay_web_domain.clone())
                }
            };
            self.relay_web_domain_init = true;
        } else if !self.relay_web_domain_edited && self.relay_web_domain.is_empty() {
            if let Some(d) = host_domain.filter(|d| !d.is_empty()) {
                self.relay_web_domain = d;
            }
        }

        ui.add_space(4.0);
        let mut apply_action: Option<(bool, String)> = None;
        let mut checked = web_on;
        if ui
            .add_enabled(
                can,
                egui::Checkbox::new(
                    &mut checked,
                    tr("휴대폰 브라우저로도 접속 허용 (중계 서버)", "Also allow phone browsers through the relay server"),
                ),
            )
            .changed()
        {
            apply_action = Some((checked, self.relay_web_domain.trim().to_string()));
        }

        if web_on {
            if let Some(url) = &web_url {
                let mut copied_url = false;
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(url).monospace());
                    if ui.small_button(tr("복사", "Copy")).clicked() {
                        ui.ctx().copy_text(url.clone());
                        copied_url = true;
                    }
                });
                if copied_url {
                    self.note(format!("{}: {url}", tr("복사했습니다", "Copied")), false);
                }
                if let Some(tex) = self.qr_texture(ctx, url) {
                    ui.horizontal(|ui| {
                        let resp = ui
                            .add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(108.0, 108.0)).sense(egui::Sense::click()))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(tr("누르면 크게 봅니다", "Click to enlarge"));
                        if resp.clicked() {
                            self.qr_zoom = true;
                        }
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tr(
                                        "처음 열면 경고 화면이 나옵니다 — 계속한 뒤 인증서 지문이 이 탭의 지문과 같은지 확인하세요",
                                        "The first time, a warning page appears — continue, then check that the certificate fingerprint matches the one on this tab",
                                    ))
                                    .weak()
                                    .size(13.0),
                                )
                                .wrap(),
                            );
                            ui.add_space(2.0);
                            ui.label(RichText::new(tr("QR 코드를 누르면 크게 볼 수 있습니다.", "Click the QR code to enlarge it.")).weak().size(12.0));
                        });
                    });
                } else {
                    ui.label(
                        RichText::new(tr(
                            "처음 열면 경고 화면이 나옵니다 — 계속한 뒤 인증서 지문이 이 탭의 지문과 같은지 확인하세요",
                            "The first time, a warning page appears — continue, then check that the certificate fingerprint matches the one on this tab",
                        ))
                        .weak()
                        .size(13.0),
                    );
                }
            } else {
                self.qr_zoom = false;
            }
        } else {
            self.qr_zoom = false;
        }

        let web_err = if ko() {
            r["web_error"].as_str()
        } else {
            r["web_en"].as_str().or(r["web_error"].as_str())
        }
        .filter(|s| !s.is_empty());
        if let Some(err) = web_err {
            ui.label(RichText::new(err).color(RED).size(13.0));
        }

        egui::CollapsingHeader::new(tr("내 도메인 (선택)", "Own domain (optional)"))
            .id_salt("relay_web_domain")
            .show(ui, |ui| {
                let mut apply = false;
                ui.horizontal(|ui| {
                    let resp = ui.add_enabled(
                        can,
                        egui::TextEdit::singleline(&mut self.relay_web_domain)
                            .hint_text(tr("예: myhome.duckdns.org", "e.g. myhome.duckdns.org"))
                            .desired_width(240.0),
                    );
                    if resp.changed() {
                        self.relay_web_domain_edited = true;
                    }
                    if can && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        apply = true;
                    }
                    if ui.add_enabled(can, egui::Button::new(tr("적용", "Apply"))).clicked() {
                        apply = true;
                    }
                });
                ui.label(
                    RichText::new(tr(
                        "비워 두면 sslip.io 자동 주소를 씁니다. 내 도메인을 쓰려면 *.도메인이 중계 서버 IP를 가리키게 하세요 (예: DuckDNS)",
                        "Leave empty to use an automatic sslip.io address. For your own domain, point *.domain at the relay server's IP (e.g. DuckDNS)",
                    ))
                    .weak()
                    .size(13.0),
                );
                if apply {
                    self.relay_web_domain = self.relay_web_domain.trim().to_string();
                    self.relay_web_domain_edited = true;
                    apply_action = Some((web_on, self.relay_web_domain.clone()));
                }
            });

        if let Some((on, domain)) = apply_action {
            self.apply_relay_web(ctx, kind, on, domain);
        }
    }

    /// QR 텍스처 캐시: 주소가 바뀔 때만 새로 만든다
    fn qr_texture(&mut self, ctx: &egui::Context, url: &str) -> Option<egui::TextureHandle> {
        if self.qr_url != url {
            self.qr_url = url.to_string();
            self.qr_tex = make_qr_image(url).map(|img| ctx.load_texture("relay_web_qr", img, egui::TextureOptions::NEAREST));
        }
        self.qr_tex.clone()
    }

    /// 휴대폰 브라우저 접속 허용·내 도메인 적용 (설치형·임시 서비스·일반 권한 호스트)
    fn apply_relay_web(&mut self, ctx: &egui::Context, kind: RelayHostKind, on: bool, domain: String) {
        let domain = domain.trim().to_string();
        match kind {
            RelayHostKind::Installed { .. } => {
                // 호스트 상태에 도메인이 실리지 않을 때도 창을 다시 열면 유지되게 저장
                let d = domain.clone();
                self.store = store::update(|s| s.relay_web_domain = d);
                self.action(
                    ctx,
                    tr("휴대폰 브라우저 접속 설정", "Phone browser access"),
                    json!({"cmd": "set_relay_web", "on": on, "domain": domain}),
                );
            }
            RelayHostKind::TempService { .. } => {
                let d = domain.clone();
                self.store = store::update(|s| {
                    s.relay_web = on;
                    s.relay_web_domain = d;
                });
                self.action(
                    ctx,
                    tr("휴대폰 브라우저 접속 설정", "Phone browser access"),
                    json!({"cmd": "set_relay_web", "on": on, "domain": domain}),
                );
            }
            RelayHostKind::UserHost { .. } => {
                let d = domain.clone();
                self.store = store::update(|s| {
                    s.relay_web = on;
                    s.relay_web_domain = d;
                });
                if let Some(pw) = self.portable.as_ref().filter(|p| p.mode == Mode::User && !p.starting).map(|p| p.pw.clone()) {
                    self.change_portable_pw(ctx, pw);
                    self.note(tr("휴대폰 브라우저 접속 설정을 적용합니다", "Applying phone browser access settings"), false);
                } else {
                    let dir = host::config::user_host_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = host::config::update(&dir, |v| {
                        v.insert("relay_web".into(), on.into());
                        if domain.is_empty() {
                            v.remove("relay_web_domain");
                        } else {
                            v.insert("relay_web_domain".into(), domain.into());
                        }
                    });
                    self.note(
                        tr("저장했습니다 — 다음 호스팅 시작 때 적용됩니다", "Saved — takes effect the next time hosting starts"),
                        false,
                    );
                }
            }
        }
    }

    /// 호스팅 탭: 인증서 지문 (agent: 호스트가 쓴 상태). 다른 기기가 처음 접속할 때 나오는 값과 대조하는 용도라
    /// 그 창과 같은 앞 8바이트를 보여 주고, 전체는 마우스를 올리거나 복사해서 본다. TLS를 끈 호스트는 없음
    fn ui_cert(&mut self, ui: &mut egui::Ui, agent: &Value) {
        let Some(fp) = agent["fp"].as_str().filter(|s| !s.is_empty()) else { return };
        ui.label(RichText::new(tr("인증서 지문", "Certificate fingerprint")).strong());
        let short: Vec<&str> = fp.split(':').take(8).collect();
        let mut copied = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{}…", short.join(":"))).monospace()).on_hover_text(fp);
            if ui.small_button(tr("복사", "Copy")).clicked() {
                ui.ctx().copy_text(fp.to_string());
                copied = true;
            }
        });
        ui.label(
            RichText::new(tr(
                "다른 기기에서 이 PC에 처음 접속할 때 나오는 지문과 같은지 확인하세요. 다르면 다른 PC일 수 있으니 접속하지 마세요.",
                "When another device connects to this PC for the first time, check that it shows this fingerprint. If it differs, it may be a different PC — don't connect.",
            ))
            .weak()
            .size(13.0),
        );
        if copied {
            self.note(tr("인증서 지문을 복사했습니다", "Copied the certificate fingerprint").to_string(), false);
        }
        ui.add_space(8.0);
    }

    /// 설정 탭: 인터넷 너머 연결 (이 기기가 쓰는 중계 서버 — 접속할 때와 이 PC를 호스팅할 때 둘 다)
    fn ui_relay(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading(tr("인터넷 너머 연결", "Connect over the internet"));
        ui.label(
            RichText::new(tr(
                "다른 네트워크의 PC와 공유기·방화벽 설정 없이 연결합니다. 내가 운영하는 중계 서버의 연결 문자열(주소:포트#키)을 넣으세요. 이 PC에서 접속할 때와 이 PC를 호스팅할 때 둘 다 씁니다.",
                "Connect with PCs on other networks without router or firewall setup. Enter your own relay server's connection string (address:port#key). It's used both for connecting from this PC and for hosting this PC.",
            ))
            .weak()
            .size(13.0),
        );
        ui.add_space(4.0);
        if !self.relay_init {
            self.relay_edit = self.store.viewer.relay.clone();
            self.relay_init = true;
        }
        ui.horizontal(|ui| {
            ui.label(tr("중계 서버", "Relay server"));
            ui.add(
                egui::TextEdit::singleline(&mut self.relay_edit)
                    .password(!self.relay_show)
                    .hint_text("myhome.iptime.org:8444#…")
                    .desired_width(330.0),
            );
            ui.checkbox(&mut self.relay_show, tr("보기", "Show"));
        });
        let edit = self.relay_edit.trim().to_string();
        let parsed = (!edit.is_empty()).then(|| relay::RelayCfg::parse(&edit));
        let valid = !matches!(parsed, Some(Err(_)));
        let changed = edit != self.store.viewer.relay.trim();
        let mut save = false;
        let mut test = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(changed && valid && self.busy.is_none(), egui::Button::new(tr("저장", "Save"))).clicked() {
                save = true;
            }
            if ui.add_enabled(!edit.is_empty() && valid && !self.relay_testing, egui::Button::new(tr("연결 시험", "Test"))).clicked() {
                test = true;
            }
            if self.relay_testing {
                ui.spinner();
            }
        });
        match &parsed {
            Some(Err(e)) => ui.label(RichText::new(e.text(ko())).color(ORANGE).size(13.0)),
            Some(Ok(c)) => ui.label(RichText::new(format!("{}: {}", tr("주소", "Address"), c.addr)).weak().size(13.0)),
            None => ui.label(
                RichText::new(tr("설정 안 함 — 직접 연결(같은 네트워크·VPN)만 씁니다.", "Not set — direct connections only (same network, VPN)."))
                    .weak()
                    .size(13.0),
            ),
        };
        if let Some((ok, text)) = &self.relay_test {
            ui.label(RichText::new(text).color(if *ok { GREEN } else { RED }).size(13.0));
        }
        // 연결 방식: 기기끼리 직접(UDP 구멍 뚫기) 먼저 / 늘 중계
        let mut p2p = self.store.viewer.p2p;
        ui.horizontal(|ui| {
            ui.label(tr("연결 방식", "Connection"));
            let name = |d: bool| {
                if d {
                    tr("직접 연결 먼저 시도 (안 되면 중계)", "Try a direct connection first (relay if it fails)")
                } else {
                    tr("늘 중계 서버를 거침", "Always through the relay server")
                }
            };
            egui::ComboBox::from_id_salt("p2p").selected_text(name(p2p)).show_ui(ui, |ui| {
                ui.selectable_value(&mut p2p, true, name(true));
                ui.selectable_value(&mut p2p, false, name(false));
            });
        });
        ui.label(
            RichText::new(tr(
                "직접 연결은 영상이 중계 서버를 거치지 않아 지연이 짧습니다. 공유기·통신사에 따라 안 될 때는 3초쯤 뒤 중계로 붙습니다.",
                "A direct connection skips the relay server, so latency is lower. When the routers or carrier don't allow it, it falls back to the relay after about 3 seconds.",
            ))
            .weak()
            .size(13.0),
        );
        if p2p != self.store.viewer.p2p {
            self.store = store::update(|s| s.viewer.p2p = p2p);
        }
        if save {
            self.save_relay(ctx, edit.clone());
        }
        if test {
            self.test_relay(ctx, edit);
        }
    }

    /// 중계 서버 저장: 이 기기(접속)와 이 PC의 호스트(설치형·임시·일반 권한) 모두
    fn save_relay(&mut self, ctx: &egui::Context, s: String) {
        let s2 = s.clone();
        self.store = store::update(|st| st.viewer.relay = s2);
        self.relay_test = None;
        // 설치 없이(일반 권한) 호스팅 중이면 새 설정으로 다시 띄운다 (비밀번호는 그대로)
        if let Some(p) = self.portable.as_ref().filter(|p| p.mode == Mode::User && !p.starting) {
            let pw = p.pw.clone();
            self.change_portable_pw(ctx, pw);
        }
        match &self.status {
            // 이 PC가 중계 서버면 이 PC의 호스트는 그 중계 서버에 127.0.0.1로 붙어 있으므로 건드리지 않는다
            Some(Ok(v)) if v["relay_server"]["enabled"].as_bool() == Some(true) => {
                self.note(tr("저장했습니다", "Saved"), false);
            }
            Some(Ok(v)) if v["admin"].as_bool() == Some(true) => {
                self.action(ctx, tr("중계 서버 설정", "Relay server"), json!({"cmd": "set_relay", "relay": s}));
            }
            _ => self.note(tr("저장했습니다", "Saved"), false),
        }
    }

    /// 연결 시험: 아무도 쓰지 않는 ID로 접속해 본다 → "그런 호스트 없음"이면 서버에 닿았고 키도 맞은 것
    fn test_relay(&mut self, ctx: &egui::Context, s: String) {
        self.relay_testing = true;
        self.relay_test = None;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = match relay::RelayCfg::parse(&s) {
                Err(e) => Err(e.text(ko())),
                Ok(cfg) => match relay::client::dial_blocking(&cfg, "000000000") {
                    Err(relay::RelayError::Offline) | Ok(_) => {
                        Ok(tr("중계 서버에 연결됐고 키도 맞습니다", "Reached the relay server and the key matches").to_string())
                    }
                    Err(e) => Err(e.text(ko())),
                },
            };
            let _ = tx.send(Msg::RelayTest(r));
            ctx.request_repaint();
        });
    }

    /// 설정 탭: 이 PC를 중계 서버로 (설치된 호스팅에서만)
    fn ui_relay_server(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, v: &Value) {
        let rs = &v["relay_server"];
        if !rs.is_object() {
            return;
        }
        let admin = v["admin"].as_bool() == Some(true);
        let can = admin && self.busy.is_none();
        ui.add_space(14.0);
        ui.heading(tr("이 PC를 중계 서버로", "Use this PC as the relay server"));
        ui.label(
            RichText::new(tr(
                "이 PC가 늘 켜져 있으면 중계 서버를 겸할 수 있습니다. 다른 네트워크의 기기가 들어오려면 공유기에서 이 포트를 이 PC로 넘겨 줘야 합니다(포트포워딩).",
                "If this PC is always on, it can also be the relay server. For devices on other networks to reach it, forward this port to this PC on your router.",
            ))
            .weak()
            .size(13.0),
        );
        ui.add_space(4.0);
        if !self.rs_init {
            self.rs_port = rs["port"].as_u64().unwrap_or(relay::proto::DEFAULT_PORT as u64).to_string();
            self.rs_public = rs["public"].as_str().unwrap_or("").to_string();
            self.rs_init = true;
        }
        let enabled = rs["enabled"].as_bool() == Some(true);
        let port: Option<u16> = self.rs_port.trim().parse().ok().filter(|p| *p >= 1024);
        let mut on = enabled;
        if ui.add_enabled(can && port.is_some(), egui::Checkbox::new(&mut on, tr("중계 서버 켜기", "Turn on the relay server"))).changed() {
            self.action(
                ctx,
                tr("중계 서버", "Relay server"),
                json!({"cmd": "set_relay_server", "enabled": on, "port": port.unwrap_or(relay::proto::DEFAULT_PORT), "public": self.rs_public.trim()}),
            );
        }
        egui::Grid::new("relay_server").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            ui.label(tr("포트", "Port"));
            ui.add(egui::TextEdit::singleline(&mut self.rs_port).desired_width(80.0));
            ui.end_row();
            ui.label(tr("외부 주소", "Public address"));
            ui.add(egui::TextEdit::singleline(&mut self.rs_public).hint_text(tr("예: myhome.iptime.org", "e.g. myhome.example.net")).desired_width(240.0));
            ui.end_row();
        });
        let dirty = port.is_some_and(|p| Some(p as u64) != rs["port"].as_u64()) || self.rs_public.trim() != rs["public"].as_str().unwrap_or("");
        if ui.add_enabled(can && dirty && port.is_some(), egui::Button::new(tr("적용", "Apply"))).clicked() {
            self.action(
                ctx,
                tr("중계 서버", "Relay server"),
                json!({"cmd": "set_relay_server", "port": port.unwrap_or(relay::proto::DEFAULT_PORT), "public": self.rs_public.trim()}),
            );
        }
        ui.label(
            RichText::new(tr(
                "외부 주소: 공유기의 DDNS 이름(ipTIME이면 ○○○.iptime.org)이나 공인 IP. 연결 문자열에 들어갑니다.",
                "Public address: your router's dynamic DNS name or your public IP. It goes into the connection string.",
            ))
            .weak()
            .size(13.0),
        );
        if !enabled {
            return;
        }
        ui.add_space(4.0);
        let rport = rs["port"].as_u64().unwrap_or(0);
        if rs["running"].as_bool() == Some(true) {
            let m = if ko() {
                format!("실행 중 — 포트 {rport}, 등록된 호스트 {}, 중계 중인 연결 {}", rs["hosts"], rs["sessions"])
            } else {
                format!("Running — port {rport}, {} hosts registered, {} relayed connections", rs["hosts"], rs["sessions"])
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new("●").color(GREEN));
                ui.label(m);
            });
        } else {
            ui.label(RichText::new(format!("{}: {}", tr("중계 서버가 돌지 않습니다", "The relay server isn't running"), rs["error"].as_str().unwrap_or(""))).color(RED));
        }
        match rs["string"].as_str() {
            Some(s) => {
                ui.label(RichText::new(tr("연결 문자열 — 다른 기기의 설정 → 인터넷 너머 연결에 넣으세요", "Connection string — enter it under Settings → Connect over the internet on your other devices")).strong());
                let shown = match s.rsplit_once('#') {
                    Some((a, _)) => format!("{a}#••••••••"),
                    None => s.to_string(),
                };
                let mut copied = false;
                let mut use_here = false;
                ui.horizontal(|ui| {
                    ui.monospace(shown);
                    if ui.small_button(tr("복사", "Copy")).clicked() {
                        ui.ctx().copy_text(s.to_string());
                        copied = true;
                    }
                    if ui.small_button(tr("이 기기에도 쓰기", "Use on this device too")).clicked() {
                        use_here = true;
                    }
                });
                if copied {
                    self.note(tr("연결 문자열을 복사했습니다 — 키가 들어 있으니 내 기기에만 넣으세요", "Connection string copied — it contains the key, so only put it on your own devices"), false);
                }
                if use_here {
                    self.relay_edit = s.to_string();
                    self.save_relay(ctx, s.to_string());
                }
            }
            None if admin => {
                ui.label(RichText::new(tr("외부 주소를 넣으면 연결 문자열이 만들어집니다.", "Enter the public address to get the connection string.")).color(ORANGE));
            }
            None => {}
        }
        if admin && ui.add_enabled(can, egui::Button::new(tr("키 새로 만들기", "New key"))).on_hover_text(tr(
            "키를 새로 만들면 다른 기기에 넣어 둔 연결 문자열을 모두 새것으로 바꿔야 합니다.",
            "After a new key, every device needs the new connection string.",
        )).clicked() {
            self.action(ctx, tr("중계 서버 키 새로 만들기", "New relay key"), json!({"cmd": "set_relay_server", "new_key": true}));
        }
        // 공유기 포트포워딩 안내
        let lan = self.addrs.iter().find(|a| !a.tailscale).map(|a| a.ip.to_string()).unwrap_or_else(|| tr("이 PC의 IP", "this PC's IP").into());
        ui.label(
            RichText::new(if ko() {
                format!("공유기 관리 화면 → 포트포워드(포트 포워딩) → 외부 포트 {rport} (TCP·UDP) → 내부 IP {lan}, 포트 {rport}")
            } else {
                format!("Router admin page → port forwarding → external port {rport} (TCP and UDP) → internal IP {lan}, port {rport}")
            })
            .weak()
            .size(13.0),
        );
    }

    /// 호스팅하고 있지 않을 때: 설치 없이 지금 호스팅 / 설치
    fn ui_start(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.busy.is_some();
        egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(tr("설치 없이 지금 호스팅", "Host now, without installing")).size(17.0).strong());
            ui.add_space(4.0);
            ui.label(tr(
                "이 창을 열어 두는 동안만 다른 기기에서 이 PC에 접속할 수 있습니다. 창을 닫으면 끝납니다.",
                "Other devices can connect to this PC while this window is open. Closing it ends hosting.",
            ));
            ui.label(tr(
                "접속 비밀번호는 시작할 때마다 새로 만들어서 이 창에 보여 줍니다.",
                "A new connection password is made each time and shown in this window.",
            ));
            ui.add_space(6.0);
            ui.checkbox(
                &mut self.want_system,
                tr(
                    "잠금 화면과 관리자 확인 창(UAC)도 원격에서 다루기 (관리자 확인이 한 번 필요)",
                    "Also handle the lock screen and administrator (UAC) prompts (needs administrator approval once)",
                ),
            );
            ui.label(
                RichText::new(if self.want_system {
                    tr(
                        "잠깐 쓰는 서비스를 만들었다가, 끝나면 그 서비스와 방화벽 규칙을 지웁니다.",
                        "A temporary service is created, and removed with its firewall rule when you stop.",
                    )
                } else {
                    tr(
                        "처음에 Windows 방화벽 창이 뜨면 ‘허용’을 누르세요 (일반 사용자 계정이면 관리자 비밀번호가 필요합니다).",
                        "If a Windows Firewall prompt appears, choose ‘Allow’ (a standard account needs an administrator password).",
                    )
                })
                .weak()
                .size(13.0),
            );
            ui.add_space(8.0);
            let label = if self.want_system { tr("지금 호스팅 시작 (관리자 확인)", "Start hosting (administrator approval)") } else { tr("지금 호스팅 시작", "Start hosting") };
            let b = egui::Button::new(RichText::new(label).strong()).fill(ui.visuals().selection.bg_fill);
            if ui.add_enabled(!busy, b).clicked() {
                let mode = if self.want_system { Mode::System } else { Mode::User };
                self.start_portable(ctx, mode);
            }
        });
        ui.add_space(8.0);
        egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(tr("이 PC 호스팅 설치", "Install hosting")).size(17.0).strong());
            ui.add_space(4.0);
            ui.label(tr(
                "PC를 켜면 자동으로 시작되고, 잠금 화면과 관리자 확인 창(UAC)도 원격에서 다룰 수 있습니다. 내 PC를 늘 호스트로 쓸 때.",
                "Starts with Windows and also works on the lock screen and on administrator (UAC) prompts. For a PC you always want to reach.",
            ));
            ui.add_space(8.0);
            if ui.add_enabled(!busy, egui::Button::new(tr("이 PC 호스팅 설치 (관리자 확인)", "Install hosting (administrator approval)"))).clicked() {
                self.install(ctx, false);
            }
        });
    }

    /// 설치 없이 호스팅 중. v: 임시 서비스의 상태 (제어 파이프)
    fn ui_portable(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, v: Option<Value>) {
        let busy = self.busy.is_some();
        let mine = self.portable.is_some();
        let mode = self.portable.as_ref().map(|p| p.mode).unwrap_or(Mode::System);
        let starting = self.portable.as_ref().is_some_and(|p| p.starting);
        let failed = self.portable.as_ref().and_then(|p| p.failed.clone());
        // 상태: 호스트가 도는지, 포트, 호스트가 쓴 상태(접속한 기기)
        let (running, port, agent, note) = match mode {
            Mode::User => {
                let st = self.portable.as_ref().and_then(|p| p.status.clone());
                let port = st
                    .as_ref()
                    .and_then(|s| s["port"].as_u64())
                    .unwrap_or_else(|| host::config::load(&host::config::user_host_dir()).port as u64);
                (st.is_some(), port, st.unwrap_or(Value::Null), String::new())
            }
            Mode::System => match &v {
                Some(v) => (
                    v["running"].as_bool() == Some(true),
                    v["port"].as_u64().unwrap_or(0),
                    v["agent"].clone(),
                    v["note"].as_str().unwrap_or("").to_string(),
                ),
                None => (false, 0, Value::Null, String::new()),
            },
        };
        // (관리자 확인을 기다리는 동안은 못 끝냄 — 확인이 끝나면 끝낼 수 있다)
        let can_stop = (mine && !(starting && mode == Mode::System)) || v.as_ref().is_some_and(|v| v["admin"].as_bool() == Some(true));

        egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (dot, text) = if failed.is_some() {
                    (RED, tr("호스트가 끝났습니다", "The host stopped").to_string())
                } else if running && port > 0 {
                    (GREEN, if ko() { format!("호스팅 중 — 포트 {port}") } else { format!("Hosting — port {port}") })
                } else if starting {
                    (
                        ORANGE,
                        if mode == Mode::System {
                            tr("시작하는 중… (관리자 확인 창을 확인하세요)", "Starting… (check the administrator approval prompt)")
                        } else {
                            tr("시작하는 중…", "Starting…")
                        }
                        .to_string(),
                    )
                } else {
                    (ORANGE, if note.is_empty() { tr("시작하는 중…", "Starting…").to_string() } else { note.clone() })
                };
                ui.label(RichText::new("●").color(dot).size(18.0));
                ui.label(RichText::new(text).size(17.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(can_stop && !busy, egui::Button::new(tr("호스팅 끝내기", "Stop hosting"))).clicked() {
                        if mine {
                            self.stop_portable();
                        } else {
                            self.action(ctx, tr("호스팅 끝내기", "Stop hosting"), json!({"cmd": "stop"}));
                        }
                    }
                });
            });
            ui.label(
                RichText::new(match mode {
                    Mode::User => tr(
                        "설치 없이 · 일반 권한 — 잠금 화면과 관리자 확인 창(UAC)은 원격에서 다룰 수 없습니다",
                        "Without installing · normal rights — the lock screen and administrator (UAC) prompts can't be controlled",
                    ),
                    Mode::System => tr("설치 없이 · 잠금 화면·UAC 포함 (임시 서비스)", "Without installing · lock screen and UAC included (temporary service)"),
                })
                .weak(),
            );
            ui.label(
                RichText::new(match (mine, mode) {
                    (true, Mode::User) => tr("이 창을 닫으면 호스팅이 끝납니다.", "Closing this window ends hosting."),
                    (true, Mode::System) => tr(
                        "이 창을 닫으면 호스팅이 끝나고, 임시 서비스와 방화벽 규칙은 지워집니다.",
                        "Closing this window ends hosting and removes the temporary service and its firewall rule.",
                    ),
                    (false, _) => tr(
                        "다른 들락 창에서 시작한 임시 호스팅입니다. 그 창을 닫으면 끝납니다.",
                        "Temporary hosting started from another Deullak window. It ends when that window closes.",
                    ),
                })
                .weak(),
            );
            if let Some(b) = &self.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("{b}{}", tr(" 중…", "…")));
                });
            }
        });
        if let Some(log) = &failed {
            ui.add_space(6.0);
            ui.label(RichText::new(log).monospace().size(12.0).color(RED));
            if ui.button(tr("다시 시작", "Start again")).clicked() {
                let pw = self.portable.as_ref().map(|p| p.pw.clone()).unwrap_or_default();
                if let Some(p) = self.portable.as_mut() {
                    p.failed = None;
                    p.starting = true;
                }
                self.run_portable(ctx, Mode::User, pw);
            }
        }
        if mode == Mode::User && failed.is_none() {
            ui.label(
                RichText::new(tr(
                    "다른 기기에서 접속이 안 되면, Windows 방화벽 창에서 ‘허용’을 눌렀는지 확인하세요.",
                    "If other devices can't connect, check that you chose ‘Allow’ in the Windows Firewall prompt.",
                ))
                .color(ORANGE)
                .size(13.0),
            );
        }
        ui.add_space(8.0);
        if port > 0 {
            self.ui_addrs(ui, port);
            ui.add_space(8.0);
        }
        if running {
            let cfg = v.as_ref().map(|v| v["relay"].clone()).unwrap_or(Value::Null);
            let r = relay_state(&agent, &cfg);
            let kind = match mode {
                Mode::User => RelayHostKind::UserHost { can: !busy && !starting },
                Mode::System => {
                    let can = !busy && !starting && v.as_ref().is_some_and(|v| v["admin"].as_bool() == Some(true));
                    RelayHostKind::TempService { can }
                }
            };
            self.ui_relay_id(ui, ctx, &r, &cfg, kind);
            ui.add_space(8.0);
            self.ui_cert(ui, &agent);
        }

        // 임시 비밀번호 (이 창에만 있다)
        ui.label(RichText::new(tr("접속 비밀번호", "Connection password")).strong());
        if !mine {
            ui.label(RichText::new(tr("시작한 창에 나옵니다.", "Shown in the window that started it.")).weak());
        } else if let Some(p) = self.portable.as_mut() {
            if p.pw.is_empty() {
                ui.label(RichText::new("…").weak());
            } else {
                let mut copy = false;
                let mut renew = false;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&p.pw).monospace().size(22.0).strong());
                    if ui.small_button(tr("복사", "Copy")).clicked() {
                        copy = true;
                    }
                    if ui.add_enabled(!busy && !p.starting, egui::Button::new(tr("새로 만들기", "New")).small()).clicked() {
                        renew = true;
                    }
                    if p.custom.is_none() && ui.add_enabled(!busy && !p.starting, egui::Button::new(tr("직접 정하기", "Set my own")).small()).clicked() {
                        p.custom = Some(String::new());
                    }
                });
                let mut save = None;
                if let Some(c) = p.custom.as_mut() {
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(c).password(true).hint_text(tr("8자 이상", "8 or more characters")).desired_width(220.0));
                        let n = c.chars().count();
                        if ui.add_enabled(n >= 8 && !busy, egui::Button::new(tr("저장", "Save"))).clicked() {
                            save = Some(c.clone());
                        }
                        if ui.button(tr("취소", "Cancel")).clicked() {
                            save = Some(String::new());
                        }
                    });
                }
                if save.is_some() {
                    p.custom = None;
                }
                if copy {
                    ui.ctx().copy_text(p.pw.clone());
                    self.note(tr("비밀번호를 복사했습니다", "Password copied"), false);
                }
                match save {
                    Some(pw) if !pw.is_empty() => self.change_portable_pw(ctx, pw),
                    _ if renew => self.change_portable_pw(ctx, host::config::temp_password()),
                    _ => {}
                }
                ui.label(
                    RichText::new(tr(
                        "접속하는 기기에서 이 비밀번호로 로그인합니다. 호스팅을 끝내면 사라집니다. 바꾸면 접속해 있던 기기는 다시 로그인해야 합니다.",
                        "Connecting devices sign in with this password. It's gone when hosting stops. Changing it signs out connected devices.",
                    ))
                    .weak()
                    .size(13.0),
                );
            }
        }
        ui.add_space(8.0);
        ui_viewer(ui, &agent);
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(6.0);
        ui.heading(tr("원격 화면 기본값", "Remote screen defaults"));
        ui.label(
            RichText::new(tr(
                "모든 호스트에 적용됩니다. 원격 화면 창의 설정 막대에서 바꿔도 여기에 저장됩니다.",
                "Applies to all hosts. Changes made in the remote screen window's settings bar are saved here too.",
            ))
            .weak()
            .size(13.0),
        );
        ui.add_space(6.0);
        let mut p = self.store.viewer.clone();
        egui::Grid::new("prefs").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            ui.label("FPS");
            egui::ComboBox::from_id_salt("fps")
                .selected_text(if p.fps == 0 { tr("자동 (이 기기 화면 주사율)", "Auto (this display's refresh rate)").to_string() } else { format!("{} fps", p.fps) })
                .show_ui(ui, |ui| {
                    for f in FPS {
                        let t = if f == 0 { tr("자동 (이 기기 화면 주사율)", "Auto (this display's refresh rate)").to_string() } else { format!("{f} fps") };
                        ui.selectable_value(&mut p.fps, f, t);
                    }
                });
            ui.end_row();
            ui.label(tr("화질", "Quality"));
            egui::ComboBox::from_id_salt("bitrate").selected_text(format!("{} Mbps", p.bitrate)).show_ui(ui, |ui| {
                for b in BITRATES {
                    ui.selectable_value(&mut p.bitrate, b, format!("{b} Mbps"));
                }
            });
            ui.end_row();
            ui.label(tr("코덱", "Codec"));
            let cur = CODECS.iter().find(|c| c.0 == p.codec).map(|c| c.1).unwrap_or("H.264");
            egui::ComboBox::from_id_salt("codec").selected_text(cur).show_ui(ui, |ui| {
                for (k, name) in CODECS {
                    ui.selectable_value(&mut p.codec, k.to_string(), name);
                }
            });
            ui.end_row();
        });
        ui.add_space(4.0);
        ui.checkbox(&mut p.audio, tr("소리 듣기", "Play sound"));
        ui.checkbox(&mut p.syskeys, tr("시스템 키(Alt+Tab, Windows 키 등)를 원격 PC로 보내기", "Send system keys (Alt+Tab, Windows key, …) to the remote PC"));
        ui.checkbox(&mut p.vsync, tr("수직 동기 (화면 찢김이 없어지는 대신 지연이 조금 늘어남)", "Vsync (no tearing, slightly more latency)"));
        ui.checkbox(&mut p.stats, tr("통계 표시 (지연·fps)", "Show statistics (latency, fps)"));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("언어 / Language");
            let name = |c: &str| match c {
                "ko" => "한국어".to_string(),
                "en" => "English".to_string(),
                _ => tr("자동 (Windows 언어)", "Auto (Windows language)").to_string(),
            };
            egui::ComboBox::from_id_salt("lang").selected_text(name(&p.lang)).show_ui(ui, |ui| {
                for c in ["auto", "ko", "en"] {
                    ui.selectable_value(&mut p.lang, c.to_string(), name(c));
                }
            });
        });
        if p != self.store.viewer {
            if p.lang != self.store.viewer.lang {
                lang::set(lang::Lang::resolve(&p.lang)); // 메인 창은 바로, 원격 화면 창은 다음에 열 때부터
            }
            let q = p.clone();
            self.store = store::update(|s| s.viewer = q);
        }

        ui.add_space(14.0);
        self.ui_relay(ui, &ctx);

        ui.add_space(14.0);
        ui.heading(tr("이 PC 호스트", "This PC's host"));
        ui.add_space(4.0);
        match self.status.clone() {
            Some(Ok(v)) => {
                let admin = v["admin"].as_bool() == Some(true);
                ui.horizontal(|ui| {
                    ui.label(tr("포트", "Port"));
                    ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(80.0));
                    let n: Option<u16> = self.port.trim().parse().ok().filter(|p| *p >= 1024);
                    let changed = n.map(|n| Some(n as u64) != v["port"].as_u64()).unwrap_or(false);
                    if ui.add_enabled(admin && changed && self.busy.is_none(), egui::Button::new(tr("바꾸기", "Change"))).clicked() {
                        self.action(&ctx, tr("포트 바꾸기", "Change port"), json!({"cmd": "set_port", "port": n.unwrap_or(0)}));
                    }
                });
                ui.label(
                    RichText::new(tr(
                        "바꾸면 호스트가 다시 시작되고 방화벽 규칙도 바뀝니다. 접속하는 기기에서는 주소의 포트를 고쳐야 합니다.",
                        "The host restarts and the firewall rule changes. Update the port in the address on connecting devices.",
                    ))
                    .weak()
                    .size(13.0),
                );
                self.ui_relay_server(ui, &ctx, &v);
            }
            _ => {
                ui.label(RichText::new(tr("호스팅이 설치되어 있지 않습니다 (‘이 PC 호스팅’ 탭).", "Hosting is not installed (see the ‘Host this PC’ tab).")).weak());
            }
        }

        ui.add_space(14.0);
        ui.heading(tr("정보", "About"));
        ui.add_space(4.0);
        ui.label(format!("{} {}", tr("들락 버전", "Deullak version"), env!("CARGO_PKG_VERSION")));
        ui.horizontal(|ui| {
            if ui.button(tr("원격 화면 로그 폴더 열기", "Open remote screen log folder")).clicked() {
                let d = store::dir().join("logs");
                let _ = std::fs::create_dir_all(&d);
                let _ = std::process::Command::new("explorer").arg(d).spawn();
            }
            if ui.button(tr("설정 폴더 열기", "Open settings folder")).clicked() {
                let _ = std::process::Command::new("explorer").arg(store::dir()).spawn();
            }
        });
    }

    /// 대화 상자: 닫기 확인, 호스트 추가/편집, 삭제 확인, 인증서 확인, 비밀번호
    fn ui_dialogs(&mut self, ctx: &egui::Context) {
        // 설치 없이 호스팅 중에 창을 닫으려 할 때
        if self.confirm_close {
            let mut answer = None;
            egui::Modal::new(egui::Id::new("close")).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new(tr("창을 닫으면 이 PC 호스팅이 끝납니다", "Closing the window ends hosting")).size(17.0));
                ui.label(RichText::new(tr("접속해 있는 기기는 연결이 끊깁니다.", "Any connected device is disconnected.")).weak());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(tr("호스팅 끝내고 닫기", "Stop hosting and close")).clicked() {
                        answer = Some(true);
                    }
                    if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        answer = Some(false);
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
        // 호스트 추가/편집
        if let Some(mut e) = self.edit.take() {
            let mut close = false;
            let mut save = false;
            egui::Modal::new(egui::Id::new("edit")).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.heading(if e.id.is_some() { tr("호스트 편집", "Edit host") } else { tr("호스트 추가", "Add host") });
                ui.add_space(8.0);
                egui::Grid::new("edit_grid").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                    ui.label(tr("주소", "Address"));
                    let r = ui.add(egui::TextEdit::singleline(&mut e.addr).hint_text(tr("192.168.0.2:8443 또는 ID", "192.168.0.2:8443 or ID")).desired_width(240.0));
                    if e.id.is_none() && e.addr.is_empty() && e.name.is_empty() {
                        r.request_focus();
                    }
                    ui.end_row();
                    ui.label(tr("이름", "Name"));
                    ui.add(egui::TextEdit::singleline(&mut e.name).hint_text(tr("예: 집 PC", "e.g. Home PC")).desired_width(240.0));
                    ui.end_row();
                });
                ui.label(
                    RichText::new(tr(
                        "같은 네트워크(또는 VPN)면 주소, 인터넷 너머면 그 PC의 ‘이 PC 호스팅’ 탭에 나오는 ID (중계 서버 필요)",
                        "An address on the same network (or a VPN), or for other networks the ID shown on that PC's ‘Host this PC’ tab (needs a relay server)",
                    ))
                    .weak()
                    .size(13.0),
                );
                if let Some(err) = &e.err {
                    ui.label(RichText::new(err).color(RED));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(tr("저장", "Save")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        save = true;
                    }
                    if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        close = true;
                    }
                });
            });
            if save {
                let url = viewer::normalize_url(&e.addr);
                if e.addr.trim().is_empty() {
                    e.err = Some(tr("주소를 넣으세요", "Enter an address").into());
                } else {
                    let name = if e.name.trim().is_empty() {
                        store::pin_key(&url).split(':').next().unwrap_or("host").to_string()
                    } else {
                        e.name.trim().to_string()
                    };
                    let id = e.id.clone();
                    self.store = store::update(|s| match id.and_then(|id| s.hosts.iter_mut().find(|h| h.id == id)) {
                        Some(h) => {
                            if h.url != url {
                                // 다른 호스트가 됨 → 로그인·인증서 다시
                                h.token.clear();
                                h.pin.clear();
                                h.url = url.clone();
                            }
                            h.name = name.clone();
                        }
                        None => s.hosts.push(HostEntry { id: store::new_id(), name: name.clone(), url: url.clone(), ..Default::default() }),
                    });
                    close = true;
                }
            }
            if !close {
                self.edit = Some(e);
            }
        }

        // 삭제 확인
        if let Some(id) = self.delete.clone() {
            let name = self.host(&id).map(|h| h.name).unwrap_or_default();
            egui::Modal::new(egui::Id::new("delete")).show(ctx, |ui| {
                ui.set_width(340.0);
                ui.label(RichText::new(if ko() { format!("‘{name}’을(를) 목록에서 지울까요?") } else { format!("Remove ‘{name}’ from the list?") }).size(16.0));
                ui.label(RichText::new(tr("저장된 로그인과 인증서 확인도 지워집니다.", "Its saved sign-in and certificate confirmation are removed too.")).weak());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(tr("지우기", "Remove")).clicked() {
                        self.store = store::update(|s| s.hosts.retain(|h| h.id != id));
                        self.delete = None;
                    }
                    if ui.button(tr("취소", "Cancel")).clicked() {
                        self.delete = None;
                    }
                });
            });
        }

        // 인증서 확인
        if let Flow::Cert { id, fp, changed } = &self.flow {
            let (id, fp, changed) = (id.clone(), *fp, *changed);
            let h = self.host(&id).unwrap_or_default();
            let short: Vec<String> = fp[..8].iter().map(|b| format!("{b:02X}")).collect();
            let mut answer = None;
            egui::Modal::new(egui::Id::new("cert")).show(ctx, |ui| {
                ui.set_width(440.0);
                if changed {
                    let key = store::pin_key(&h.url);
                    ui.label(RichText::new(tr("인증서가 전과 다릅니다", "The certificate has changed")).size(17.0).color(ORANGE));
                    ui.add_space(4.0);
                    ui.label(if ko() { format!("{key}의 인증서가 저장된 것과 다릅니다.") } else { format!("{key}'s certificate differs from the saved one.") });
                    ui.label(tr(
                        "호스트를 다시 설치했거나 인증서를 새로 만들었다면 정상입니다. 그런 적이 없다면 다른 PC일 수 있으니 접속하지 마세요.",
                        "That's expected if the host was reinstalled or its certificate renewed. Otherwise it may be a different PC — don't connect.",
                    ));
                } else {
                    let key = store::pin_key(&h.url);
                    ui.label(RichText::new(tr("처음 접속하는 호스트입니다", "First connection to this host")).size(17.0));
                    ui.add_space(4.0);
                    ui.label(if ko() {
                        format!("{key}는 자체 서명 인증서를 씁니다 (호스트가 직접 만든 인증서).")
                    } else {
                        format!("{key} uses a self-signed certificate (made by the host itself).")
                    });
                    ui.label(tr(
                        "내 호스트가 맞으면 ‘접속’을 누르세요. 다음부터는 이 인증서일 때만 접속합니다.",
                        "If this is your host, press ‘Connect’. From then on only this certificate is accepted.",
                    ));
                }
                ui.add_space(4.0);
                ui.label(RichText::new(format!("{}: {}…", tr("인증서 지문", "Certificate fingerprint"), short.join(":"))).monospace());
                ui.label(
                    RichText::new(tr(
                        "(원격 PC의 들락 창 ‘이 PC 호스팅’ 탭에 나오는 인증서 지문과 같은지 보세요)",
                        "(Check that it matches the certificate fingerprint on the remote PC's ‘Host this PC’ tab in Deullak)",
                    ))
                    .weak()
                    .size(13.0),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(tr("접속", "Connect")).clicked() {
                        answer = Some(true);
                    }
                    if ui.button(tr("취소", "Cancel")).clicked() {
                        answer = Some(false);
                    }
                });
            });
            match answer {
                Some(true) => {
                    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
                    self.store = store::update(|s| {
                        if let Some(h) = s.hosts.iter_mut().find(|h| h.id == id) {
                            h.pin = hex;
                        }
                    });
                    self.after_cert(&id, viewer::Tls::Pin(fp));
                }
                Some(false) => self.flow = Flow::Idle,
                None => {}
            }
        }

        // 비밀번호
        let mut submit = false;
        let mut cancel = false;
        if let Flow::Password { id, pw, err, busy, .. } = &mut self.flow {
            let h = self.store.hosts.iter().find(|h| &h.id == id).cloned().unwrap_or_default();
            egui::Modal::new(egui::Id::new("password")).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new(if ko() { format!("{}에 로그인", h.name) } else { format!("Sign in to {}", h.name) }).size(17.0));
                ui.label(RichText::new(store::pin_key(&h.url)).weak());
                ui.add_space(8.0);
                let r = ui.add_enabled(
                    !*busy,
                    egui::TextEdit::singleline(pw).password(true).hint_text(tr("호스트 접속 비밀번호", "Host connection password")).desired_width(300.0),
                );
                if !*busy && !r.has_focus() && pw.is_empty() {
                    r.request_focus();
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                if let Some(e) = err {
                    ui.label(RichText::new(e.as_str()).color(RED));
                }
                ui.label(RichText::new(tr("한 번 로그인하면 7일 동안 다시 묻지 않습니다.", "After signing in once, you won't be asked again for 7 days.")).weak().size(13.0));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if *busy {
                        ui.spinner();
                        ui.label(tr("로그인 중…", "Signing in…"));
                    } else {
                        if ui.button(tr("로그인", "Sign in")).clicked() {
                            submit = true;
                        }
                        if ui.button(tr("취소", "Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            cancel = true;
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
        }

        // 휴대폰 브라우저 접속 QR 크게 보기
        if self.qr_zoom {
            if let Some(tex) = self.qr_tex.clone() {
                let url = self.qr_url.clone();
                let mut close = false;
                let mut copied = false;
                let resp = egui::Modal::new(egui::Id::new("qr_zoom")).show(ctx, |ui| {
                    ui.set_width(400.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(tr("휴대폰 브라우저 접속 QR", "Phone browser QR code")).size(17.0).strong());
                        ui.add_space(8.0);
                        ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(280.0, 280.0)));
                        ui.add_space(8.0);
                        ui.add(egui::Label::new(RichText::new(&url).monospace().size(13.0)).wrap());
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(tr(
                                "처음 열면 경고 화면이 나옵니다 — 계속한 뒤 인증서 지문이 ‘이 PC 호스팅’ 탭의 지문과 같은지 확인하세요",
                                "The first time, a warning page appears — continue, then check that the certificate fingerprint matches the one on the ‘Host this PC’ tab",
                            ))
                            .weak()
                            .size(13.0),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button(tr("주소 복사", "Copy address")).clicked() {
                                ui.ctx().copy_text(url.clone());
                                copied = true;
                            }
                            if ui.button(tr("닫기", "Close")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                close = true;
                            }
                        });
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

/// 한글 글꼴(맑은 고딕)과 글자 크기
fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    if let Ok(data) = std::fs::read(format!(r"{windir}\Fonts\malgun.ttf")) {
        fonts.font_data.insert("malgun".into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
        if let Some(f) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            f.insert(0, "malgun".into());
        }
        if let Some(f) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            f.push("malgun".into());
        }
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::ThemePreference::System);
    ctx.all_styles_mut(|s| {
        use egui::{FontFamily, FontId, TextStyle};
        s.text_styles.insert(TextStyle::Body, FontId::new(15.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Button, FontId::new(15.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Heading, FontId::new(20.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Monospace, FontId::new(14.0, FontFamily::Monospace));
        s.text_styles.insert(TextStyle::Small, FontId::new(12.0, FontFamily::Proportional));
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
    });
}

/// 창 아이콘: 들락 아이콘 64×64 RGBA (installer\make_icon.py가 만든 icon64.rgba)
fn icon() -> egui::IconData {
    egui::IconData { rgba: include_bytes!("../../../../installer/icon64.rgba").to_vec(), width: 64, height: 64 }
}

/// 호스트 목록에 보여 줄 주소: "192.168.0.2:8443" / "ID 123 456 789 · 인터넷 너머"
fn addr_label(url: &str) -> String {
    match url.strip_prefix("relay://") {
        Some(id) => format!("ID {} · {}", relay::proto::format_id(id), tr("인터넷 너머", "over the internet")),
        None => store::pin_key(url),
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

/// 지금 접속한 기기 (agent: 호스트가 쓴 상태 status.json)
fn ui_viewer(ui: &mut egui::Ui, agent: &Value) {
    ui.label(RichText::new(tr("지금 접속한 기기", "Connected device")).strong());
    let viewer = &agent["viewer"];
    if !viewer.is_object() {
        ui.label(RichText::new(tr("없음", "None")).weak());
        return;
    }
    let since = viewer["since"].as_u64().unwrap_or(0);
    let ip = viewer["ip"].as_str().unwrap_or("?");
    ui.label(if ko() { format!("{ip} · {} 동안 접속 중", duration(since)) } else { format!("{ip} · connected for {}", duration(since)) });
    let vid = &viewer["video"];
    if vid.is_object() {
        let codec = CODECS.iter().find(|c| Some(c.0) == vid["codec"].as_str()).map(|c| c.1).unwrap_or("?");
        let fps = viewer["stat"]["fps"].as_f64().map(|f| format!(" · {f:.0} fps")).unwrap_or_default();
        ui.label(
            RichText::new(format!(
                "{codec} {}×{}{fps} · {}",
                vid["w"].as_u64().unwrap_or(0),
                vid["h"].as_u64().unwrap_or(0),
                vid["encoder"].as_str().unwrap_or("")
            ))
            .weak(),
        );
    }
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
        _ => if k { format!("{}일 전", d / 86400) } else { format!("{} days ago", d / 86400) },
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
