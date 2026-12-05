//! 메인 창 · 연결 탭: 왼쪽은 저장된 컴퓨터 목록(상태 점, 마지막 접속, 찾기), 오른쪽은 고른 컴퓨터의
//! 이름(바로 바꾸기)·연결 방식(라디오 선택, 실제 왕복 지연 측정, 추천, 지난 기록)·큰 연결 단추.
//! 목록에서 두 번 누르거나 Enter로 바로 연결, ↑↓로 고르기, 오른쪽 단추로 메뉴.

use super::*;
use eframe::egui::{Align, Align2, CornerRadius, FontFamily, FontId, Layout, Margin, Sense, Stroke, StrokeKind, pos2, vec2};
use routes::{Avail, Env, Meas, Reach};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use style::{I_ADD, I_DELETE, I_EDIT, I_MONITOR, I_REFRESH, Pal, icon_button, pal};
use viewer::store::Kind;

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
    }

    /// (바뀌었는지, 측정 동작)
    fn decide(&mut self, id: &str, can_run: bool, cached_at: Option<Instant>, pending: bool, now: Instant) -> (bool, MeasAct) {
        let mut switched = false;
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

        let sel_id = self.sel.clone();
        if let Some(h) = shown.iter().find(|h| sel_id.as_deref() == Some(h.id.as_str())) {
            let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
            self.maybe_measure_selected(&ctx, h, &env, minimized);
        } else {
            self.meas_gate.hide();
            self.cancel_incomplete_meas();
        }

        let list_frame = egui::Frame::NONE.fill(p.surface).inner_margin(Margin { left: 10, right: 10, top: 16, bottom: 10 });
        egui::SidePanel::left("hosts").exact_width(276.0).resizable(false).frame(list_frame).show_inside(ui, |ui| {
            if let Some(id) = self.ui_host_list(ui, p, hosts.len(), &shown, &env) {
                go = Some(id);
            }
        });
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
                let measuring = !hm_pending.is_empty();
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
                style::group(ui, |ui| {
                    for (i, m) in methods.iter().enumerate() {
                        if i > 0 {
                            style::row_sep(ui);
                        }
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
            });
        });
        if remeasure {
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
    let st = h.stats(m);
    let (status, status_color, status_dot) = match &av {
        Avail::Off(why) => (why.to_string(), p.weak, None),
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
mod tests {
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
}
