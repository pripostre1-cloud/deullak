//! 메인 창 (Deullak.exe를 인자 없이 실행): 연결 / 이 PC 호스팅 / 설정.
//!
//! - 연결: 저장된 호스트 목록. [연결]을 누르면 인증서 확인과 로그인(토큰 받기)을 이 창에서 하고,
//!   원격 화면 창(Deullak.exe --view --host <id>)을 따로 띄운다.
//! - 이 PC 호스팅: 호스트 서비스와 제어 파이프로 이야기한다 (상태·켜기/끄기·비밀번호·자동 시작·로그, 설치/제거).
//! - 설정: 원격 화면 기본값, 호스트 포트, 로그 폴더.
//!
//! 오래 걸리는 일(인증서 확인·로그인·파이프·설치)은 스레드에서 하고 결과를 통로(Msg)로 받는다.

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
            crate::message(&if ko() { format!("메인 창을 열 수 없습니다.\n\n{e}") } else { format!("Could not open the main window.\n\n{e}") });
            1
        }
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
    Status { r: Result<Value, String>, svc: Option<String> },
    Action { what: String, r: Result<Value, String> },
    Log(Result<Value, String>),
    Installed { what: String, code: i32 },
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
            Msg::Status { r, svc } => {
                self.polling = false;
                if let Ok(v) = &r {
                    if self.port.is_empty() {
                        self.port = v["port"].to_string();
                    }
                }
                self.status = Some(r);
                self.svc = svc;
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
                    2 => self.note(
                        format!(
                            "{what}: {}",
                            tr(
                                "이 프로그램과 같은 폴더에 DeullakHost.exe(호스트 엔진)가 없습니다",
                                "DeullakHost.exe (the hosting engine) is not in the same folder as this program"
                            )
                        ),
                        true,
                    ),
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
            let svc = host::install::service_state().map(|s| format!("{s:?}"));
            let _ = tx.send(Msg::Status { r, svc });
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

    /// 설치·제거 (같은 폴더의 DeullakHost.exe --install-service / --uninstall-service, UAC 확인)
    fn install(&mut self, ctx: &egui::Context, uninstall: bool) {
        let what = if uninstall { tr("호스팅 제거", "Remove hosting") } else { tr("호스팅 설치", "Install hosting") }.to_string();
        self.busy = Some(what.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let arg = if uninstall { "--uninstall-service" } else { "--install-service" };
            // 호스트 엔진은 같은 폴더의 DeullakHost.exe
            let engine = std::env::current_exe().map(|e| e.with_file_name("DeullakHost.exe"));
            let code = match engine {
                Ok(p) if p.exists() => std::process::Command::new(p).arg(arg).status().map(|s| s.code().unwrap_or(1)).unwrap_or(1),
                _ => 2,
            };
            let _ = tx.send(Msg::Installed { what, code });
            ctx.request_repaint();
        });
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
                        ui.label(RichText::new(store::pin_key(&h.url)).weak());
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
        let Some(status) = self.status.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr("확인 중…", "Checking…"));
            });
            return;
        };
        let v = match status {
            Ok(v) => v,
            Err(e) => {
                match self.svc.as_deref() {
                    None => {
                        ui.label(RichText::new(tr("이 PC는 아직 호스트가 아닙니다", "This PC is not a host yet")).size(17.0).strong());
                        ui.add_space(6.0);
                        ui.label(tr(
                            "호스팅을 설치하면 다른 기기에서 이 PC에 접속할 수 있습니다.",
                            "Install hosting so other devices can connect to this PC.",
                        ));
                        ui.label(tr(
                            "PC를 켜면 자동으로 시작되고, 잠금 화면과 관리자 확인 창(UAC)도 원격에서 다룰 수 있습니다.",
                            "It starts with Windows and also works on the lock screen and on administrator (UAC) prompts.",
                        ));
                        ui.add_space(10.0);
                        if ui
                            .add_enabled(!busy, egui::Button::new(tr("이 PC 호스팅 설치 (관리자 확인)", "Install hosting (administrator approval)")))
                            .clicked()
                        {
                            self.install(&ctx, false);
                        }
                    }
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

        // 접속 주소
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
        ui.add_space(8.0);

        // 지금 접속한 기기
        ui.label(RichText::new(tr("지금 접속한 기기", "Connected device")).strong());
        let viewer = &v["agent"]["viewer"];
        if viewer.is_object() {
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
        } else {
            ui.label(RichText::new(tr("없음", "None")).weak());
        }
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

    /// 대화 상자: 호스트 추가/편집, 삭제 확인, 인증서 확인, 비밀번호
    fn ui_dialogs(&mut self, ctx: &egui::Context) {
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
                    let r = ui.add(egui::TextEdit::singleline(&mut e.addr).hint_text("192.168.0.2:8443").desired_width(240.0));
                    if e.id.is_none() && e.addr.is_empty() && e.name.is_empty() {
                        r.request_focus();
                    }
                    ui.end_row();
                    ui.label(tr("이름", "Name"));
                    ui.add(egui::TextEdit::singleline(&mut e.name).hint_text(tr("예: 집 PC", "e.g. Home PC")).desired_width(240.0));
                    ui.end_row();
                });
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
                        "(원격 PC의 ‘이 PC 호스팅’ 로그나 웹 브라우저의 인증서 정보와 비교할 수 있습니다)",
                        "(You can compare it with the host's log or with a web browser's certificate details)",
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
