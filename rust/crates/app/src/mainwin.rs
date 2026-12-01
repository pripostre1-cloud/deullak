//! 메인 창 (Remote.exe를 인자 없이 실행): 연결 / 이 PC 호스팅 / 설정.
//!
//! - 연결: 저장된 호스트 목록. [연결]을 누르면 인증서 확인과 로그인(토큰 받기)을 이 창에서 하고,
//!   원격 화면 창(Remote.exe --view --host <id>)을 따로 띄운다.
//! - 이 PC 호스팅: 호스트 서비스와 제어 파이프로 이야기한다 (상태·켜기/끄기·비밀번호·자동 시작·로그, 설치/제거).
//! - 설정: 원격 화면 기본값, 호스트 포트, 로그 폴더.
//!
//! 오래 걸리는 일(인증서 확인·로그인·파이프·설치)은 스레드에서 하고 결과를 통로(Msg)로 받는다.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use serde_json::{Value, json};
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
            .with_title("Remote")
            .with_inner_size([760.0, 600.0])
            .with_min_inner_size([560.0, 440.0])
            .with_icon(std::sync::Arc::new(icon())),
        ..Default::default()
    };
    match eframe::run_native("Remote", opts, Box::new(|cc| Ok(Box::new(Main::new(cc))))) {
        Ok(()) => 0,
        Err(e) => {
            crate::message(&format!("메인 창을 열 수 없습니다.\n\n{e}"));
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
                    self.note(format!("호스트에 연결할 수 없습니다 — 호스트가 켜져 있는지, 주소가 맞는지 확인하세요.\n{e}"), true);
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
                        self.note(format!("{what}: 완료{w}"), !w.is_empty());
                    }
                    Ok(v) => self.note(format!("{what}: {}", v["error"].as_str().unwrap_or("실패")), true),
                    Err(e) => self.note(format!("{what}: {e}"), true),
                }
            }
            Msg::Log(r) => {
                self.busy = None;
                self.log = Some(match r {
                    Ok(v) if v["ok"].as_bool() == Some(true) => format!(
                        "── 호스트 (agent.log) ──\n{}\n\n── 서비스 (service.log) ──\n{}",
                        v["agent"].as_str().unwrap_or(""),
                        v["service"].as_str().unwrap_or("")
                    ),
                    Ok(v) => v["error"].as_str().unwrap_or("로그를 받지 못했습니다").to_string(),
                    Err(e) => e,
                });
            }
            Msg::Installed { what, code } => {
                self.busy = None;
                self.status = None;
                self.status_at = Instant::now() - Duration::from_secs(60);
                match code {
                    0 => self.note(format!("{what}: 완료"), false),
                    1223 => self.note(format!("{what}: 취소했습니다"), true),
                    2 => self.note(format!("{what}: 이 프로그램과 같은 폴더에 RemoteHost.exe(호스트 엔진)가 없습니다"), true),
                    c => {
                        let log = std::env::temp_dir().join("Remote-install.log");
                        self.note(format!("{what}: 실패 (코드 {c}) — 자세한 내용: {}", log.display()), true)
                    }
                }
            }
        }
    }

    // ---------------- 연결 ----------------
    fn connect(&mut self, ctx: &egui::Context, id: &str) {
        let Some(h) = self.host(id) else { return };
        self.flow = Flow::Busy { what: format!("{} 확인 중…", h.name) };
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
            Ok(_) => self.note(format!("{name}에 연결합니다 — 원격 화면 창이 열립니다"), false),
            Err(e) => self.note(format!("원격 화면 창을 열지 못했습니다: {e}"), true),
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
            let r = host::pipe::request(&json!({"cmd": "status"}));
            let svc = host::install::service_state().map(|s| format!("{s:?}"));
            let _ = tx.send(Msg::Status { r, svc });
            ctx.request_repaint();
        });
    }

    fn action(&mut self, ctx: &egui::Context, what: &str, req: Value) {
        self.busy = Some(what.to_string());
        let (tx, ctx, what) = (self.tx.clone(), ctx.clone(), what.to_string());
        std::thread::spawn(move || {
            let r = host::pipe::request(&req);
            let _ = tx.send(Msg::Action { what, r });
            ctx.request_repaint();
        });
    }

    fn fetch_log(&mut self, ctx: &egui::Context) {
        self.busy = Some("로그".into());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = host::pipe::request(&json!({"cmd": "log", "lines": 200}));
            let _ = tx.send(Msg::Log(r));
            ctx.request_repaint();
        });
    }

    /// 설치·제거 (같은 폴더의 RemoteHost.exe --install-service / --uninstall-service, UAC 확인)
    fn install(&mut self, ctx: &egui::Context, uninstall: bool) {
        let what = if uninstall { "호스팅 제거" } else { "호스팅 설치" }.to_string();
        self.busy = Some(what.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let arg = if uninstall { "--uninstall-service" } else { "--install-service" };
            // 호스트 엔진은 같은 폴더의 RemoteHost.exe
            let engine = std::env::current_exe().map(|e| e.with_file_name("RemoteHost.exe"));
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
                ui.label(RichText::new("Remote").size(20.0).strong());
                ui.add_space(16.0);
                for (t, name) in [(Tab::Connect, "연결"), (Tab::Hosting, "이 PC 호스팅"), (Tab::Settings, "설정")] {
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
            ui.heading("원격 PC에 연결");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("＋ 호스트 추가").clicked() {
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
                ui.label(RichText::new("저장된 호스트가 없습니다").size(17.0));
                ui.add_space(6.0);
                ui.label(RichText::new("‘호스트 추가’로 원격 PC의 주소를 넣으세요. 예: 192.168.0.2:8443").weak());
                ui.label(RichText::new("원격 PC의 ‘이 PC 호스팅’ 탭에 접속 주소가 나옵니다.").weak());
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
                        ui.label(RichText::new(format!("마지막 접속: {}", ago(h.last))).weak().size(13.0));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("삭제").clicked() {
                            self.delete = Some(h.id.clone());
                        }
                        if ui.button("편집").clicked() {
                            self.edit = Some(Editing { id: Some(h.id.clone()), name: h.name.clone(), addr: store::pin_key(&h.url), err: None });
                        }
                        let b = egui::Button::new(RichText::new("  연결  ").strong()).fill(ui.visuals().selection.bg_fill);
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
        ui.heading("이 PC 호스팅");
        ui.add_space(8.0);
        let busy = self.busy.is_some();
        let Some(status) = self.status.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("확인 중…");
            });
            return;
        };
        let v = match status {
            Ok(v) => v,
            Err(e) => {
                match self.svc.as_deref() {
                    None => {
                        ui.label(RichText::new("이 PC는 아직 호스트가 아닙니다").size(17.0).strong());
                        ui.add_space(6.0);
                        ui.label("호스팅을 설치하면 다른 기기에서 이 PC에 접속할 수 있습니다.");
                        ui.label("PC를 켜면 자동으로 시작되고, 잠금 화면과 관리자 확인 창(UAC)도 원격에서 다룰 수 있습니다.");
                        ui.add_space(10.0);
                        if ui.add_enabled(!busy, egui::Button::new("이 PC 호스팅 설치 (관리자 확인)")).clicked() {
                            self.install(&ctx, false);
                        }
                    }
                    Some(state) => {
                        ui.label(RichText::new(format!("호스트 서비스가 멈춰 있습니다 ({})", svc_state_ko(state))).size(17.0).color(ORANGE));
                        ui.label(RichText::new(e).weak());
                        ui.add_space(8.0);
                        if ui.add_enabled(!busy, egui::Button::new("다시 설치해서 시작 (관리자 확인)")).clicked() {
                            self.install(&ctx, false);
                        }
                    }
                }
                if let Some(b) = &self.busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("{b} 중…"));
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
                    (GREEN, format!("호스팅 중 — 포트 {port}"))
                } else if !enabled {
                    (Color32::GRAY, "꺼져 있음".to_string())
                } else {
                    (ORANGE, v["note"].as_str().filter(|s| !s.is_empty()).unwrap_or("시작하는 중").to_string())
                };
                ui.label(RichText::new("●").color(dot).size(18.0));
                ui.label(RichText::new(text).size(17.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if enabled { "호스팅 끄기" } else { "호스팅 켜기" };
                    if ui.add_enabled(can, egui::Button::new(label)).clicked() {
                        self.action(&ctx, label, json!({"cmd": "set_enabled", "on": !enabled}));
                    }
                });
            });
            if let Some(b) = &self.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("{b} 중…"));
                });
            }
        });
        if !admin {
            ui.label(RichText::new("설정을 바꾸려면 이 PC의 관리자 계정으로 로그인해야 합니다.").color(ORANGE));
        }
        ui.add_space(8.0);

        // 접속 주소
        if self.addrs_at.elapsed() > Duration::from_secs(10) {
            self.addrs = host::addrs::local_ipv4s();
            self.addrs_at = Instant::now();
        }
        ui.label(RichText::new("접속 주소").strong());
        ui.label(RichText::new("다른 기기의 ‘호스트 추가’에 넣거나, 휴대폰 브라우저로 여세요.").weak().size(13.0));
        let mut copied = None;
        for a in &self.addrs {
            let addr = format!("{}:{port}", a.ip);
            ui.horizontal(|ui| {
                ui.monospace(&addr);
                let kind = if a.tailscale { "Tailscale (밖에서도)".to_string() } else { a.adapter.clone() };
                ui.label(RichText::new(kind).weak());
                if ui.small_button("복사").clicked() {
                    ui.ctx().copy_text(addr.clone());
                    copied = Some(addr.clone());
                }
            });
        }
        if let Some(addr) = copied {
            self.note(format!("복사했습니다: {addr}"), false);
        }
        ui.add_space(8.0);

        // 지금 접속한 기기
        ui.label(RichText::new("지금 접속한 기기").strong());
        let viewer = &v["agent"]["viewer"];
        if viewer.is_object() {
            let since = viewer["since"].as_u64().unwrap_or(0);
            ui.label(format!("{} · {} 동안 접속 중", viewer["ip"].as_str().unwrap_or("?"), duration(since)));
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
            ui.label(RichText::new("없음").weak());
        }
        ui.add_space(8.0);

        // 비밀번호
        ui.label(RichText::new("접속 비밀번호").strong());
        if !has_pw {
            ui.label(RichText::new("아직 비밀번호가 없어서 접속할 수 없습니다. 8자 이상으로 정하세요.").color(ORANGE));
            self.pw_open = true;
        }
        if !self.pw_open {
            if ui.add_enabled(can, egui::Button::new("비밀번호 바꾸기")).clicked() {
                self.pw_open = true;
            }
        } else {
            egui::Grid::new("pw").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                ui.label("새 비밀번호");
                ui.add(egui::TextEdit::singleline(&mut self.pw1).password(true).desired_width(220.0));
                ui.end_row();
                ui.label("한 번 더");
                ui.add(egui::TextEdit::singleline(&mut self.pw2).password(true).desired_width(220.0));
                ui.end_row();
            });
            let n = self.pw1.chars().count();
            let problem = if n == 0 {
                None
            } else if n < 8 {
                Some(format!("{n}자 — 8자 이상이어야 합니다"))
            } else if self.pw1 != self.pw2 {
                Some("두 번 입력한 비밀번호가 다릅니다".to_string())
            } else {
                None
            };
            if let Some(p) = &problem {
                ui.label(RichText::new(p).color(ORANGE).size(13.0));
            }
            ui.horizontal(|ui| {
                let ok = n >= 8 && problem.is_none();
                if ui.add_enabled(can && ok, egui::Button::new("저장")).clicked() {
                    let pw = std::mem::take(&mut self.pw1);
                    self.pw2.clear();
                    self.pw_open = false;
                    self.action(&ctx, "비밀번호 바꾸기", json!({"cmd": "set_password", "pw": pw}));
                }
                if has_pw && ui.button("취소").clicked() {
                    self.pw1.clear();
                    self.pw2.clear();
                    self.pw_open = false;
                }
            });
            ui.label(RichText::new("바꾸면 호스트가 다시 시작되고, 접속해 있던 기기는 새 비밀번호로 다시 로그인해야 합니다.").weak().size(13.0));
        }
        ui.add_space(8.0);

        // 자동 시작·다시 시작·로그
        if let Some(mut auto) = v["autostart"].as_bool() {
            if ui.add_enabled(can, egui::Checkbox::new(&mut auto, "PC를 켜면 자동으로 시작")).changed() {
                self.action(&ctx, "자동 시작 설정", json!({"cmd": "set_autostart", "on": auto}));
            }
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(can, egui::Button::new("호스트 다시 시작")).clicked() {
                self.action(&ctx, "호스트 다시 시작", json!({"cmd": "restart"}));
            }
            let label = if self.log.is_some() { "로그 새로 고침" } else { "최근 로그 보기" };
            if ui.add_enabled(can, egui::Button::new(label)).clicked() {
                self.fetch_log(&ctx);
            }
            if self.log.is_some() && ui.button("로그 닫기").clicked() {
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
            ui.label(RichText::new("관리").weak());
            if ui.add_enabled(!busy, egui::Button::new("다시 설치 (이 프로그램으로 업데이트)")).clicked() {
                self.install(&ctx, false);
            }
            if ui.add_enabled(!busy, egui::Button::new("호스팅 제거")).clicked() {
                self.install(&ctx, true);
            }
        });
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(6.0);
        ui.heading("원격 화면 기본값");
        ui.label(RichText::new("모든 호스트에 적용됩니다. 원격 화면 창의 설정 막대에서 바꿔도 여기에 저장됩니다.").weak().size(13.0));
        ui.add_space(6.0);
        let mut p = self.store.viewer.clone();
        egui::Grid::new("prefs").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            ui.label("FPS");
            egui::ComboBox::from_id_salt("fps")
                .selected_text(if p.fps == 0 { "자동 (이 기기 화면 주사율)".to_string() } else { format!("{} fps", p.fps) })
                .show_ui(ui, |ui| {
                    for f in FPS {
                        let t = if f == 0 { "자동 (이 기기 화면 주사율)".to_string() } else { format!("{f} fps") };
                        ui.selectable_value(&mut p.fps, f, t);
                    }
                });
            ui.end_row();
            ui.label("화질");
            egui::ComboBox::from_id_salt("bitrate").selected_text(format!("{} Mbps", p.bitrate)).show_ui(ui, |ui| {
                for b in BITRATES {
                    ui.selectable_value(&mut p.bitrate, b, format!("{b} Mbps"));
                }
            });
            ui.end_row();
            ui.label("코덱");
            let cur = CODECS.iter().find(|c| c.0 == p.codec).map(|c| c.1).unwrap_or("H.264");
            egui::ComboBox::from_id_salt("codec").selected_text(cur).show_ui(ui, |ui| {
                for (k, name) in CODECS {
                    ui.selectable_value(&mut p.codec, k.to_string(), name);
                }
            });
            ui.end_row();
        });
        ui.add_space(4.0);
        ui.checkbox(&mut p.audio, "소리 듣기");
        ui.checkbox(&mut p.syskeys, "시스템 키(Alt+Tab, Windows 키 등)를 원격 PC로 보내기");
        ui.checkbox(&mut p.vsync, "수직 동기 (화면 찢김이 없어지는 대신 지연이 조금 늘어남)");
        ui.checkbox(&mut p.stats, "통계 표시 (지연·fps)");
        if p != self.store.viewer {
            let q = p.clone();
            self.store = store::update(|s| s.viewer = q);
        }

        ui.add_space(14.0);
        ui.heading("이 PC 호스트");
        ui.add_space(4.0);
        match self.status.clone() {
            Some(Ok(v)) => {
                let admin = v["admin"].as_bool() == Some(true);
                ui.horizontal(|ui| {
                    ui.label("포트");
                    ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(80.0));
                    let n: Option<u16> = self.port.trim().parse().ok().filter(|p| *p >= 1024);
                    let changed = n.map(|n| Some(n as u64) != v["port"].as_u64()).unwrap_or(false);
                    if ui.add_enabled(admin && changed && self.busy.is_none(), egui::Button::new("바꾸기")).clicked() {
                        self.action(&ctx, "포트 바꾸기", json!({"cmd": "set_port", "port": n.unwrap_or(0)}));
                    }
                });
                ui.label(RichText::new("바꾸면 호스트가 다시 시작되고 방화벽 규칙도 바뀝니다. 접속하는 기기에서는 주소의 포트를 고쳐야 합니다.").weak().size(13.0));
            }
            _ => {
                ui.label(RichText::new("호스팅이 설치되어 있지 않습니다 (‘이 PC 호스팅’ 탭).").weak());
            }
        }

        ui.add_space(14.0);
        ui.heading("정보");
        ui.add_space(4.0);
        ui.label(format!("Remote 버전 {}", env!("CARGO_PKG_VERSION")));
        ui.horizontal(|ui| {
            if ui.button("원격 화면 로그 폴더 열기").clicked() {
                let d = store::dir().join("logs");
                let _ = std::fs::create_dir_all(&d);
                let _ = std::process::Command::new("explorer").arg(d).spawn();
            }
            if ui.button("설정 폴더 열기").clicked() {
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
                ui.heading(if e.id.is_some() { "호스트 편집" } else { "호스트 추가" });
                ui.add_space(8.0);
                egui::Grid::new("edit_grid").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                    ui.label("주소");
                    let r = ui.add(egui::TextEdit::singleline(&mut e.addr).hint_text("192.168.0.2:8443").desired_width(240.0));
                    if e.id.is_none() && e.addr.is_empty() && e.name.is_empty() {
                        r.request_focus();
                    }
                    ui.end_row();
                    ui.label("이름");
                    ui.add(egui::TextEdit::singleline(&mut e.name).hint_text("예: 집 PC").desired_width(240.0));
                    ui.end_row();
                });
                if let Some(err) = &e.err {
                    ui.label(RichText::new(err).color(RED));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("저장").clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        save = true;
                    }
                    if ui.button("취소").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        close = true;
                    }
                });
            });
            if save {
                let url = viewer::normalize_url(&e.addr);
                if e.addr.trim().is_empty() {
                    e.err = Some("주소를 넣으세요".into());
                } else {
                    let name = if e.name.trim().is_empty() {
                        store::pin_key(&url).split(':').next().unwrap_or("호스트").to_string()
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
                ui.label(RichText::new(format!("‘{name}’을(를) 목록에서 지울까요?")).size(16.0));
                ui.label(RichText::new("저장된 로그인과 인증서 확인도 지워집니다.").weak());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("지우기").clicked() {
                        self.store = store::update(|s| s.hosts.retain(|h| h.id != id));
                        self.delete = None;
                    }
                    if ui.button("취소").clicked() {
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
                    ui.label(RichText::new("인증서가 전과 다릅니다").size(17.0).color(ORANGE));
                    ui.add_space(4.0);
                    ui.label(format!("{}의 인증서가 저장된 것과 다릅니다.", store::pin_key(&h.url)));
                    ui.label("호스트를 다시 설치했거나 인증서를 새로 만들었다면 정상입니다. 그런 적이 없다면 다른 PC일 수 있으니 접속하지 마세요.");
                } else {
                    ui.label(RichText::new("처음 접속하는 호스트입니다").size(17.0));
                    ui.add_space(4.0);
                    ui.label(format!("{}는 자체 서명 인증서를 씁니다 (호스트가 직접 만든 인증서).", store::pin_key(&h.url)));
                    ui.label("내 호스트가 맞으면 ‘접속’을 누르세요. 다음부터는 이 인증서일 때만 접속합니다.");
                }
                ui.add_space(4.0);
                ui.label(RichText::new(format!("인증서 지문: {}…", short.join(":"))).monospace());
                ui.label(RichText::new("(원격 PC의 ‘이 PC 호스팅’ 로그나 웹 브라우저의 인증서 정보와 비교할 수 있습니다)").weak().size(13.0));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("접속").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("취소").clicked() {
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
                ui.label(RichText::new(format!("{}에 로그인", h.name)).size(17.0));
                ui.label(RichText::new(store::pin_key(&h.url)).weak());
                ui.add_space(8.0);
                let r = ui.add_enabled(
                    !*busy,
                    egui::TextEdit::singleline(pw).password(true).hint_text("호스트 접속 비밀번호").desired_width(300.0),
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
                ui.label(RichText::new("한 번 로그인하면 7일 동안 다시 묻지 않습니다.").weak().size(13.0));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if *busy {
                        ui.spinner();
                        ui.label("로그인 중…");
                    } else {
                        if ui.button("로그인").clicked() {
                            submit = true;
                        }
                        if ui.button("취소").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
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

/// 창 아이콘: 파란 둥근 사각형 위에 흰 모니터 (64×64, 코드로 그림)
fn icon() -> egui::IconData {
    const N: usize = 64;
    let mut rgba = vec![0u8; N * N * 4];
    let r = 13.0f32;
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let (cx, cy) = (fx.clamp(r, N as f32 - r), fy.clamp(r, N as f32 - r));
            if (fx - cx).powi(2) + (fy - cy).powi(2) > r * r {
                continue; // 둥근 모서리 밖
            }
            let screen = (13..51).contains(&x) && (15..42).contains(&y);
            let inner = (17..47).contains(&x) && (19..38).contains(&y);
            let stand = (29..35).contains(&x) && (42..47).contains(&y);
            let base = (21..43).contains(&x) && (47..51).contains(&y);
            let c = if (screen && !inner) || stand || base { [255, 255, 255, 255] } else { [0x2f, 0x6f, 0xeb, 255] };
            rgba[(y * N + x) * 4..][..4].copy_from_slice(&c);
        }
    }
    egui::IconData { rgba, width: N as u32, height: N as u32 }
}

/// "3분 전" 같은 표시
fn ago(t: u64) -> String {
    if t == 0 {
        return "아직 없음".into();
    }
    let d = store::unix_now().saturating_sub(t);
    match d {
        0..60 => "방금".into(),
        60..3600 => format!("{}분 전", d / 60),
        3600..86400 => format!("{}시간 전", d / 3600),
        _ => format!("{}일 전", d / 86400),
    }
}

/// t부터 지금까지: "1분 미만", "12분", "3시간", "2일"
fn duration(t: u64) -> String {
    let d = store::unix_now().saturating_sub(t);
    match d {
        0..60 => "1분 미만".into(),
        60..3600 => format!("{}분", d / 60),
        3600..86400 => format!("{}시간 {}분", d / 3600, d % 3600 / 60),
        _ => format!("{}일", d / 86400),
    }
}

fn svc_state_ko(s: &str) -> &'static str {
    match s {
        "Stopped" => "멈춤",
        "StartPending" => "시작하는 중",
        "StopPending" => "멈추는 중",
        "Running" => "실행 중 — 응답 없음",
        _ => "알 수 없음",
    }
}
