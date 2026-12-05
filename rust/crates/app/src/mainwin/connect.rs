//! 메인 창 · 연결 탭: 왼쪽은 저장된 컴퓨터 목록(상태 점, 마지막 접속, 찾기), 오른쪽은 고른 컴퓨터의
//! 이름(바로 바꾸기)·연결 방식(쓸 수 없는 것은 이유와 함께 흐리게, 추천, 지난 기록)·큰 연결 단추.
//! 목록에서 두 번 누르거나 Enter로 바로 연결, ↑↓로 고르기, 오른쪽 단추로 메뉴.

use super::*;
use eframe::egui::{Align, Align2, CornerRadius, FontFamily, FontId, Layout, Margin, Sense, Stroke, StrokeKind, pos2, vec2};
use routes::{Avail, Env, Reach};
use style::{I_ADD, I_DELETE, I_EDIT, I_MONITOR, Pal, icon_button, pal};
use viewer::store::Kind;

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

    /// 이 컴퓨터를 지금 어떤 방식으로 연결할지: 고른 것(아직 쓸 수 있으면), 아니면 추천
    fn chosen(&self, h: &HostEntry, env: &Env) -> Option<Method> {
        let methods = h.methods();
        let usable = |m: &Method| !matches!(routes::avail(m, env, self.reach.get(&m.url).copied(), &h.pin), Avail::Off(_));
        self.pick
            .get(&h.id)
            .filter(|m| methods.contains(m) && usable(m))
            .cloned()
            .or_else(|| routes::recommend(h, env, &self.reach))
    }

    /// 목록의 상태 점 색과 둘째 줄에 쓸 방식 이름
    fn host_state(&self, h: &HostEntry, env: &Env, p: Pal) -> (Color32, String) {
        let Some(m) = self.chosen(h, env) else {
            return (p.border, tr("연결할 수 있는 방식 없음", "No way to connect").into());
        };
        let reach = self.reach.get(&m.url).copied();
        let color = match routes::avail(&m, env, reach, &h.pin) {
            Avail::Ok if matches!(reach, Some(Reach::Ok(..))) || m.url.starts_with("relay://") => GREEN,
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
        let mut go = false;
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

                // 연결 방식
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("연결 방식", "How to connect")).size(13.5).strong().color(p.weak));
                    if !checked {
                        ui.spinner();
                    }
                });
                ui.add_space(4.0);
                let methods = h.methods();
                let rec = routes::recommend(h, env, &self.reach);
                let sel = self.chosen(h, env);
                style::group(ui, |ui| {
                    for (i, m) in methods.iter().enumerate() {
                        if i > 0 {
                            style::row_sep(ui);
                        }
                        let reach = self.reach.get(&m.url).copied();
                        let av = routes::avail(m, env, reach, &h.pin);
                        let off = matches!(av, Avail::Off(_));
                        let st = h.stats(m);
                        let (right, right_color) = match &av {
                            Avail::Off(why) => (why.to_string(), p.weak),
                            Avail::Warn(why) => (why.to_string(), ORANGE),
                            Avail::Ok => {
                                let mut info = Vec::new();
                                if st.rtt > 0 {
                                    let path = routes::path_name(&st.path);
                                    let path = if path.is_empty() || m.kind() == Kind::IdRelay { String::new() } else { format!(" · {path}") };
                                    info.push(if ko() { format!("지난번 {} ms{path}", st.rtt) } else { format!("last {} ms{path}", st.rtt) });
                                } else if let Some(Reach::Ok(ms, _)) = reach {
                                    info.push(if ko() { format!("응답 {ms} ms") } else { format!("responds in {ms} ms") });
                                } else if !checked && !m.url.starts_with("relay://") {
                                    info.push(tr("확인 중…", "checking…").to_string());
                                }
                                if st.last_fail > st.last_ok {
                                    info.push(tr("지난번 실패", "failed last time").to_string());
                                }
                                (info.join(" · "), p.weak)
                            }
                        };
                        let addr = match m.kind() {
                            Kind::IdRelay => tr("늘 중계 서버를 거칩니다", "Always through the relay server").to_string(),
                            Kind::IdDirect => {
                                format!("{} · {}", routes::method_addr(m), tr("직접 먼저, 안 되면 중계", "direct first, relay if needed"))
                            }
                            _ => routes::method_addr(m),
                        };
                        let tip = if st.ok + st.fail > 0 {
                            if ko() {
                                format!("성공 {}번 · 실패 {}번", st.ok, st.fail)
                            } else {
                                format!("{} succeeded · {} failed", st.ok, st.fail)
                            }
                        } else {
                            tr("아직 이 방식으로 연결한 적이 없습니다", "Not used yet").to_string()
                        };
                        let view = MethodRow {
                            title: routes::kind_name(m.kind()),
                            addr: &addr,
                            right: &right,
                            right_color,
                            rec: rec.as_ref() == Some(m) && methods.len() > 1,
                            selected: sel.as_ref() == Some(m),
                            off,
                        };
                        let resp = method_row(ui, p, &view).on_hover_text(tip);
                        if !off && resp.clicked() {
                            self.pick.insert(h.id.clone(), m.clone());
                        }
                        if !off && !busy && resp.double_clicked() {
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
    right: &'a str,
    right_color: Color32,
    rec: bool,
    selected: bool,
    off: bool,
}

fn method_row(ui: &mut egui::Ui, p: Pal, v: &MethodRow) -> egui::Response {
    let sense = if v.off { Sense::hover() } else { Sense::click() };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), sense);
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
        // 동그라미
        let c = pos2(rect.left() + 24.0, rect.center().y);
        if v.selected {
            painter.circle(c, 8.0, p.accent, Stroke::NONE);
            painter.circle_filled(c, 3.5, Color32::WHITE);
        } else {
            painter.circle(c, 7.5, Color32::TRANSPARENT, Stroke::new(1.5f32, dim(p.weak)));
        }
        // 오른쪽: 상태 글, 그 왼쪽에 추천 표시
        let mut rx = rect.right() - 16.0;
        if !v.right.is_empty() {
            let g = elided(painter, v.right, FontId::new(12.5, FontFamily::Proportional), dim(v.right_color), (rect.width() * 0.42).max(60.0));
            rx -= g.size().x;
            painter.galley(pos2(rx, rect.center().y - g.size().y / 2.0), g, v.right_color);
            rx -= 10.0;
        }
        if v.rec {
            let g = painter.layout_no_wrap(tr("추천", "Recommended").to_string(), FontId::new(12.0, FontFamily::Proportional), p.accent_text);
            let pill = egui::Rect::from_min_size(pos2(rx - g.size().x - 16.0, rect.center().y - 11.0), vec2(g.size().x + 16.0, 22.0));
            painter.rect(pill, CornerRadius::same(11), p.accent_soft, Stroke::new(1.0f32, p.accent.gamma_multiply(0.35)), StrokeKind::Inside);
            painter.galley(pos2(pill.left() + 8.0, pill.center().y - g.size().y / 2.0), g, p.accent_text);
            rx = pill.left() - 8.0;
        }
        // 왼쪽: 방식 이름, 주소
        let tx = rect.left() + 44.0;
        let max_w = (rx - tx - 8.0).max(40.0);
        let g = elided(painter, v.title, FontId::new(14.5, FontFamily::Proportional), dim(p.text), max_w);
        painter.galley(pos2(tx, rect.top() + 10.0), g, p.text);
        let g = elided(painter, v.addr, FontId::new(12.5, FontFamily::Proportional), dim(p.weak), max_w);
        painter.galley(pos2(tx, rect.top() + 31.0), g, p.weak);
    }
    resp
}
