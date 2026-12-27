//! 메인 창 · 모양: 글꼴(아이콘 글꼴 포함)·색(인디고)·글자 크기, 창 아이콘, 창 크기·위치 기억,
//! 왼쪽 메뉴, 떠 있는 알림, 그리고 탭들이 같이 쓰는 부품(카드, 설정 줄 묶음, 스위치, 아이콘 단추, 점, 배지)

use super::*;
use eframe::egui::{Align, Align2, CornerRadius, FontFamily, FontId, Layout, Margin, Sense, Shadow, Stroke, StrokeKind, vec2};

// ---------------------------------------------------------------- 색

/// 테마에 따른 색 모음. `pal(ui.visuals())`로 얻는다
#[derive(Clone, Copy)]
pub(super) struct Pal {
    /// 주 단추·스위치 켜짐·선택 표시
    pub accent: Color32,
    pub accent_hover: Color32,
    /// 강조 글자 (선택된 메뉴, 추천 표시)
    pub accent_text: Color32,
    /// 선택된 줄·메뉴의 옅은 바탕
    pub accent_soft: Color32,
    /// 왼쪽 메뉴 바탕
    pub side: Color32,
    /// 내용 바탕
    pub bg: Color32,
    /// 카드·묶음 바탕
    pub surface: Color32,
    /// 테두리·구분선
    pub border: Color32,
    /// 마우스를 올린 줄
    pub hover: Color32,
    pub text: Color32,
    pub weak: Color32,
}

const LIGHT: Pal = Pal {
    accent: Color32::from_rgb(0x51, 0x45, 0xcd),
    accent_hover: Color32::from_rgb(0x43, 0x38, 0xca),
    accent_text: Color32::from_rgb(0x43, 0x38, 0xca),
    accent_soft: Color32::from_rgb(0xec, 0xea, 0xfd),
    side: Color32::from_rgb(0xf2, 0xf2, 0xf8),
    bg: Color32::from_rgb(0xf8, 0xf8, 0xfc),
    surface: Color32::WHITE,
    border: Color32::from_rgb(0xe3, 0xe3, 0xee),
    hover: Color32::from_rgb(0xee, 0xee, 0xf6),
    text: Color32::from_rgb(0x19, 0x1b, 0x26),
    weak: Color32::from_rgb(0x62, 0x64, 0x76),
};

const DARK: Pal = Pal {
    accent: Color32::from_rgb(0x6a, 0x5f, 0xf0),
    accent_hover: Color32::from_rgb(0x7b, 0x71, 0xf5),
    accent_text: Color32::from_rgb(0xa9, 0xa3, 0xff),
    accent_soft: Color32::from_rgb(0x2a, 0x27, 0x52),
    side: Color32::from_rgb(0x12, 0x12, 0x19),
    bg: Color32::from_rgb(0x17, 0x17, 0x1f),
    surface: Color32::from_rgb(0x1f, 0x1f, 0x2a),
    border: Color32::from_rgb(0x2e, 0x2e, 0x3d),
    hover: Color32::from_rgb(0x27, 0x27, 0x34),
    text: Color32::from_rgb(0xe8, 0xe8, 0xf2),
    weak: Color32::from_rgb(0x9c, 0x9d, 0xb2),
};

pub(super) fn pal(v: &egui::Visuals) -> Pal {
    if v.dark_mode { DARK } else { LIGHT }
}

fn stroke(w: f32, c: Color32) -> Stroke {
    Stroke::new(w, c)
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

// ---------------------------------------------------------------- 아이콘 글꼴

/// Windows 기본 아이콘 글꼴(Segoe Fluent Icons, 없으면 Segoe MDL2 Assets)의 글자. `ico(I_ADD)`처럼 쓴다
pub(super) const I_CONNECT: char = '\u{E703}';
pub(super) const I_MONITOR: char = '\u{E7F4}';
pub(super) const I_SETTINGS: char = '\u{E713}';
pub(super) const I_ADD: char = '\u{E710}';
pub(super) const I_CLOSE: char = '\u{E711}';
pub(super) const I_EDIT: char = '\u{E70F}';
pub(super) const I_DELETE: char = '\u{E74D}';
pub(super) const I_COPY: char = '\u{E8C8}';
pub(super) const I_REFRESH: char = '\u{E72C}';
pub(super) const I_LOCK: char = '\u{E72E}';
pub(super) const I_SHIELD: char = '\u{EA18}';
pub(super) const I_GLOBE: char = '\u{E774}';
pub(super) const I_PHONE: char = '\u{E8EA}';
pub(super) const I_QR: char = '\u{ED14}';
pub(super) const I_WIFI: char = '\u{E701}';
pub(super) const I_INFO: char = '\u{E946}';
pub(super) const I_CHECK: char = '\u{E73E}';
pub(super) const I_WARN: char = '\u{E7BA}';
pub(super) const I_PLAY: char = '\u{E768}';
pub(super) const I_DOWN: char = '\u{E70D}';
pub(super) const I_RIGHT: char = '\u{E76C}';

pub(super) fn icon_family() -> FontFamily {
    FontFamily::Name("icons".into())
}

/// 아이콘 글자 (크기는 `.size()`로)
pub(super) fn ico(c: char) -> RichText {
    RichText::new(c.to_string()).family(icon_family()).size(15.0)
}

// ---------------------------------------------------------------- 글꼴·테마

/// 한글 글꼴(맑은 고딕), 기호 글꼴, 아이콘 글꼴, 밝은·어두운 테마 (Windows 설정을 따름)
pub(super) fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let mut add = |name: &str, file: &str| -> bool {
        match std::fs::read(format!(r"{windir}\Fonts\{file}")) {
            Ok(data) => {
                fonts.font_data.insert(name.into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
                true
            }
            Err(_) => false,
        }
    };
    let malgun = add("malgun", "malgun.ttf");
    let sym = add("seguisym", "seguisym.ttf");
    let icons = add("icons", "SegoeIcons.ttf") || add("icons", "segmdl2.ttf");
    if let Some(f) = fonts.families.get_mut(&FontFamily::Proportional) {
        if malgun {
            f.insert(0, "malgun".into());
        }
        if sym {
            f.push("seguisym".into());
        }
    }
    if let Some(f) = fonts.families.get_mut(&FontFamily::Monospace) {
        if malgun {
            f.push("malgun".into());
        }
    }
    // 아이콘 글꼴이 없으면 기본 글꼴로 (네모가 보일 뿐 멈추지 않음)
    let mut fam = Vec::new();
    if icons {
        fam.push("icons".to_string());
    }
    if malgun {
        fam.push("malgun".into());
    }
    fam.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    fonts.families.insert(icon_family(), fam);
    ctx.set_fonts(fonts);
    // 시험용: DEULLAK_THEME=light|dark 로 테마 고정 (없으면 Windows 설정을 따름)
    ctx.set_theme(match std::env::var("DEULLAK_THEME").as_deref() {
        Ok("dark") => egui::ThemePreference::Dark,
        Ok("light") => egui::ThemePreference::Light,
        _ => egui::ThemePreference::System,
    });
    ctx.style_mut_of(egui::Theme::Light, |s| apply_theme(s, LIGHT, false));
    ctx.style_mut_of(egui::Theme::Dark, |s| apply_theme(s, DARK, true));
}

fn apply_theme(s: &mut egui::Style, p: Pal, dark: bool) {
    use egui::TextStyle;
    s.text_styles.insert(TextStyle::Body, FontId::new(14.5, FontFamily::Proportional));
    s.text_styles.insert(TextStyle::Button, FontId::new(14.5, FontFamily::Proportional));
    s.text_styles.insert(TextStyle::Heading, FontId::new(22.0, FontFamily::Proportional));
    s.text_styles.insert(TextStyle::Monospace, FontId::new(14.0, FontFamily::Monospace));
    s.text_styles.insert(TextStyle::Small, FontId::new(12.5, FontFamily::Proportional));

    s.spacing.item_spacing = vec2(8.0, 6.0);
    s.spacing.button_padding = vec2(12.0, 5.0);
    s.spacing.interact_size = vec2(40.0, 28.0);
    s.spacing.window_margin = Margin::same(20);
    s.spacing.combo_height = 260.0;
    s.spacing.text_edit_width = 240.0;

    let v = &mut s.visuals;
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.window_shadow = Shadow { offset: [0, 8], blur: 28, spread: 0, color: Color32::from_black_alpha(if dark { 110 } else { 40 }) };
    v.popup_shadow = Shadow { offset: [0, 4], blur: 14, spread: 0, color: Color32::from_black_alpha(if dark { 90 } else { 28 }) };
    let r = CornerRadius::same(7);
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = r;
    }

    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.window_stroke = stroke(1.0, p.border);
    v.faint_bg_color = p.hover;
    v.extreme_bg_color = if dark { Color32::from_rgb(0x14, 0x14, 0x1b) } else { Color32::WHITE };
    v.code_bg_color = p.hover;
    v.hyperlink_color = p.accent_text;
    v.weak_text_color = Some(p.weak);
    v.selection.bg_fill = if dark { Color32::from_rgb(0x3a, 0x34, 0x7a) } else { Color32::from_rgb(0xd9, 0xd5, 0xfb) };
    v.selection.stroke = stroke(1.0, p.accent_text);
    v.text_cursor.stroke = stroke(2.0, p.accent_text);

    let field = if dark { Color32::from_rgb(0x26, 0x26, 0x33) } else { Color32::from_rgb(0xf1, 0xf1, 0xf7) };
    let field_hover = if dark { Color32::from_rgb(0x2e, 0x2e, 0x3d) } else { Color32::from_rgb(0xe8, 0xe8, 0xf2) };
    let edge = if dark { Color32::from_rgb(0x3a, 0x3a, 0x4c) } else { Color32::from_rgb(0xd6, 0xd6, 0xe4) };

    v.widgets.noninteractive.bg_fill = p.surface;
    v.widgets.noninteractive.bg_stroke = stroke(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = stroke(1.0, p.text);

    v.widgets.inactive.bg_fill = field;
    v.widgets.inactive.weak_bg_fill = field;
    v.widgets.inactive.bg_stroke = stroke(1.0, edge);
    v.widgets.inactive.fg_stroke = stroke(1.0, p.text);

    v.widgets.hovered.bg_fill = field_hover;
    v.widgets.hovered.weak_bg_fill = field_hover;
    v.widgets.hovered.bg_stroke = stroke(1.0, mix(edge, p.accent, 0.5));
    v.widgets.hovered.fg_stroke = stroke(1.5, p.text);

    v.widgets.active.bg_fill = p.accent_soft;
    v.widgets.active.weak_bg_fill = p.accent_soft;
    v.widgets.active.bg_stroke = stroke(1.0, p.accent);
    // RichText::strong()이 active.fg_stroke 색을 쓰므로 본문 색으로 둔다
    v.widgets.active.fg_stroke = stroke(2.0, p.text);

    v.widgets.open.bg_fill = field_hover;
    v.widgets.open.weak_bg_fill = field_hover;
    v.widgets.open.bg_stroke = stroke(1.0, p.accent);
}

// ---------------------------------------------------------------- 창

/// 창 아이콘: 들락 아이콘 64×64 RGBA (installer\make_icon.py가 만든 icon64.rgba)
pub(super) fn icon() -> egui::IconData {
    egui::IconData { rgba: include_bytes!("../../../../../installer/icon64.rgba").to_vec(), width: 64, height: 64 }
}

/// 메뉴 위쪽 앱 아이콘 텍스처 (ctx 임시 저장소에 한 번만 올린다)
fn app_icon_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let id = egui::Id::new("deullak_app_icon");
    if let Some(tex) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return tex;
    }
    let ic = icon();
    let img = egui::ColorImage::from_rgba_unmultiplied([ic.width as usize, ic.height as usize], &ic.rgba);
    let tex = ctx.load_texture("deullak_app_icon", img, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    tex
}

/// 메인 창 바깥 설정: 제목, 처음 크기, 아이콘, 창 크기·위치 기억
pub(super) fn native_options() -> eframe::NativeOptions {
    let dir = store::dir();
    let _ = std::fs::create_dir_all(&dir);
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(tr("들락", "Deullak"))
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(std::sync::Arc::new(icon())),
        persist_window: true,
        persistence_path: Some(dir.join("window.ron")),
        ..Default::default()
    }
}

// ---------------------------------------------------------------- 쪽(호스팅·설정 탭)

/// 호스팅·설정 탭의 바탕: 세로 스크롤 + 여백, 내용 폭은 최대 780으로 가운데
pub(super) fn page(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        let max = 780.0;
        let avail = ui.available_width();
        let side = ((avail - max) / 2.0).max(28.0);
        ui.horizontal_top(|ui| {
            ui.add_space(side);
            ui.vertical(|ui| {
                ui.set_width((avail - side * 2.0).max(200.0));
                ui.add_space(22.0);
                add(ui);
                ui.add_space(28.0);
            });
        });
    });
}

/// 탭 맨 위 제목과 한 줄 설명
pub(super) fn page_title(ui: &mut egui::Ui, title: &str, sub: Option<&str>) {
    ui.label(RichText::new(title).size(24.0).strong());
    if let Some(s) = sub {
        ui.add_space(2.0);
        ui.label(RichText::new(s).size(13.5).color(pal(ui.visuals()).weak));
    }
    ui.add_space(16.0);
}

// ---------------------------------------------------------------- 카드·묶음·줄

/// 카드: 둥근 흰 상자(어두운 테마는 짙은 회색), 폭 가득, 안쪽 여백 18×16.
/// 카드 사이 간격은 부르는 쪽이 둔다 (`ui.add_space(CARD_GAP)`)
pub(super) fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = pal(ui.visuals());
    surface_frame(ui, p).inner_margin(Margin::symmetric(18, 16)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui)
    })
    .inner
}

fn surface_frame(ui: &egui::Ui, p: Pal) -> egui::Frame {
    let shadow = if ui.visuals().dark_mode {
        Shadow::NONE
    } else {
        Shadow { offset: [0, 1], blur: 3, spread: 0, color: Color32::from_black_alpha(8) }
    };
    egui::Frame::NONE.fill(p.surface).stroke(stroke(1.0, p.border)).corner_radius(CornerRadius::same(12)).shadow(shadow)
}

/// 카드·묶음 사이 간격
pub(super) const CARD_GAP: f32 = 12.0;

/// 카드 안 제목
pub(super) fn card_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(16.0).strong());
}

/// 묶음 위의 작은 제목 (예: "들어오는 방법", "원격 화면"). 위쪽 여백 포함
pub(super) fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(text).size(13.5).strong().color(pal(ui.visuals()).weak));
    ui.add_space(2.0);
}

/// 설정 줄 묶음: 둥근 상자 안에 `row`를 차례로 두고, 줄 사이에 `row_sep`.
/// ```ignore
/// group(ui, |ui| {
///     row(ui, "소리 듣기", None, |ui| ui.add(toggle(&mut on)));
///     row_sep(ui);
///     row(ui, "화질", Some("높을수록 선명합니다"), |ui| { /* 콤보 */ });
/// });
/// ```
pub(super) fn group<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = pal(ui.visuals());
    surface_frame(ui, p).inner_margin(Margin::ZERO).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        add(ui)
    })
    .inner
}

/// 묶음 안의 한 줄: 왼쪽에 이름(과 흐린 설명), 오른쪽에 바꾸는 칸(control). control의 결과를 돌려준다
pub(super) fn row<R>(ui: &mut egui::Ui, title: &str, desc: Option<&str>, control: impl FnOnce(&mut egui::Ui) -> R) -> R {
    row_with(ui, |ui| {
        ui.label(RichText::new(title).size(14.5));
        if let Some(d) = desc {
            ui.add(egui::Label::new(RichText::new(d).size(12.5).color(pal(ui.visuals()).weak)).wrap());
        }
    }, control)
}

/// `row`와 같지만 왼쪽도 마음대로 그린다 (아이콘·주소·배지 등)
pub(super) fn row_with<R>(ui: &mut egui::Ui, left: impl FnOnce(&mut egui::Ui), control: impl FnOnce(&mut egui::Ui) -> R) -> R {
    // 줄마다 다른 기억 칸: 자식 Ui의 ui.id()는 형제끼리 같으므로, 부모의 다음 자동 ID(줄마다 하나씩 늘어남)를 쓴다
    let base = ui.next_auto_id();
    egui::Frame::NONE
        .inner_margin(Margin::symmetric(16, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            // 왼쪽 글 높이와 오른쪽 칸 폭은 지난 화면에서 잰 값을 쓴다
            // (높이: 오른쪽 칸과 세로 가운데 맞추기, 폭: 오른쪽이 작으면 왼쪽 글을 넓게)
            let key = base.with("row_left_h");
            let key_w = base.with("row_ctrl_w");
            let prev: f32 = ui.ctx().data(|d| d.get_temp(key)).unwrap_or(20.0);
            ui.horizontal(|ui| {
                let w = ui.available_width();
                let prev_w: f32 = ui.ctx().data(|d| d.get_temp(key_w)).unwrap_or(w * 0.44);
                let lw = (w - prev_w - 16.0).max(w * 0.45).max(160.0).min(w);
                let h = ui
                    .allocate_ui_with_layout(vec2(lw, prev), Layout::top_down(Align::Min), |ui| {
                        ui.set_max_width(lw);
                        left(ui);
                    })
                    .response
                    .rect
                    .height();
                if (h - prev).abs() > 0.5 {
                    ui.ctx().data_mut(|d| d.insert_temp(key, h));
                    ui.ctx().request_discard("row height");
                }
                let r = ui.with_layout(Layout::right_to_left(Align::Center), control);
                let cw = r.response.rect.width();
                if (cw - prev_w).abs() > 1.0 {
                    ui.ctx().data_mut(|d| d.insert_temp(key_w, cw));
                    ui.ctx().request_discard("row control width");
                }
                r.inner
            })
            .inner
        })
        .inner
}

/// 묶음 안 줄 사이의 가는 선
pub(super) fn row_sep(ui: &mut egui::Ui) {
    let p = pal(ui.visuals());
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, stroke(1.0, p.border));
}

/// 카드 안 구분선 (위아래 여백 포함)
pub(super) fn card_divider(ui: &mut egui::Ui) {
    ui.add_space(8.0);
    row_sep(ui);
    ui.add_space(8.0);
}

/// 카드 안 들어간 영역 (로그, 오류 내용 등)
pub(super) fn inset_box<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = pal(ui.visuals());
    egui::Frame::NONE
        .fill(if ui.visuals().dark_mode { Color32::from_rgb(0x15, 0x15, 0x1c) } else { Color32::from_rgb(0xf5, 0xf5, 0xfa) })
        .stroke(stroke(1.0, p.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

// ---------------------------------------------------------------- 단추·스위치·작은 부품

/// 주 단추 (강조 색 바탕, 흰 글씨): `ui.add_enabled(ok, primary(ui, "연결"))`
pub(super) fn primary(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    let p = pal(ui.visuals());
    egui::Button::new(RichText::new(text.to_string()).color(Color32::WHITE).strong())
        .fill(p.accent)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(72.0, 30.0))
}

/// 큰 주 단추 (폭 width, 높이 40): 화면의 가장 중요한 동작 하나에만
pub(super) fn primary_big(ui: &egui::Ui, text: &str, width: f32) -> egui::Button<'static> {
    let p = pal(ui.visuals());
    // 글자를 가운데로: 양쪽에 늘어나는 빈칸
    egui::Button::new((egui::Atom::grow(), RichText::new(text.to_string()).color(Color32::WHITE).strong().size(15.5), egui::Atom::grow()))
        .fill(p.accent)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(10))
        .min_size(vec2(width, 40.0))
}

/// 주의가 필요한 동작 단추 (호스팅 제거 등)
pub(super) fn danger_button(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    let dark = ui.visuals().dark_mode;
    let (fill, border, fg) = if dark {
        (Color32::from_rgb(0x3a, 0x20, 0x24), stroke(1.0, Color32::from_rgb(0x8c, 0x3b, 0x42)), Color32::from_rgb(0xff, 0x9b, 0x9b))
    } else {
        (Color32::from_rgb(0xfd, 0xef, 0xef), stroke(1.0, Color32::from_rgb(0xe8, 0xb4, 0xb4)), Color32::from_rgb(0xb8, 0x25, 0x25))
    };
    egui::Button::new(RichText::new(text.to_string()).color(fg)).fill(fill).stroke(border).corner_radius(CornerRadius::same(8))
}

/// 흐린 설명 글
pub(super) fn hint(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).weak().size(13.0)
}

/// 켜고 끄는 스위치: `ui.add(toggle(&mut on)).changed()`, 막을 때 `ui.add_enabled(can, toggle(&mut on))`
pub(super) fn toggle(on: &mut bool) -> impl egui::Widget + '_ {
    move |ui: &mut egui::Ui| {
        let size = vec2(38.0, 22.0);
        let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
        if resp.clicked() {
            *on = !*on;
            resp.mark_changed();
        }
        let enabled = ui.is_enabled();
        resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, *on, ""));
        if ui.is_rect_visible(rect) {
            let p = pal(ui.visuals());
            let t = ui.ctx().animate_bool_responsive(resp.id, *on);
            let off = if ui.visuals().dark_mode { Color32::from_rgb(0x44, 0x44, 0x58) } else { Color32::from_rgb(0xc4, 0xc4, 0xd4) };
            let mut fill = mix(off, p.accent, t);
            if resp.hovered() && enabled {
                fill = mix(fill, if *on { p.accent_hover } else { p.weak }, 0.35);
            }
            let painter = ui.painter();
            painter.rect(rect, CornerRadius::same(11), fill, Stroke::NONE, StrokeKind::Inside);
            let r = 8.0;
            let x = egui::lerp((rect.left() + r + 3.0)..=(rect.right() - r - 3.0), t);
            painter.circle_filled(egui::pos2(x, rect.center().y), r, Color32::WHITE);
        }
        resp
    }
}

/// 테두리 없는 아이콘 단추 (마우스를 올리면 옅은 바탕, 풍선 도움말)
pub(super) fn icon_button(ui: &mut egui::Ui, icon: char, tip: &str) -> egui::Response {
    let p = pal(ui.visuals());
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, tip));
    if ui.is_rect_visible(rect) {
        if resp.hovered() && enabled {
            ui.painter().rect_filled(rect, CornerRadius::same(7), p.hover);
        }
        let color = if !enabled { mix(p.weak, p.bg, 0.5) } else if resp.hovered() { p.text } else { p.weak };
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, icon, FontId::new(15.0, icon_family()), color);
    }
    resp.on_hover_text(tip)
}

/// 복사 아이콘 단추: 누르면 true
pub(super) fn copy_button(ui: &mut egui::Ui) -> bool {
    icon_button(ui, I_COPY, tr("복사", "Copy")).clicked()
}

/// 상태 점 (지름 9)
pub(super) fn dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(10.0, 16.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

/// 작은 알약 모양 글씨 (예: "추천", "관리자 필요"). color는 글자·테두리 색
pub(super) fn badge(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let bg = if ui.visuals().dark_mode { color.gamma_multiply(0.18) } else { color.gamma_multiply(0.10) };
    // 글자 크기에 딱 맞게 직접 그린다 (줄 높이만큼 늘어나지 않게)
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(12.0), color);
    let size = galley.size() + vec2(16.0, 5.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(rect, CornerRadius::same(9), bg);
        ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
    }
    resp
}

/// 강조 색 (테마에 맞는 글자색) — 배지·아이콘에
pub(super) fn accent_text(ui: &egui::Ui) -> Color32 {
    pal(ui.visuals()).accent_text
}

// ---------------------------------------------------------------- 대화 상자

/// 대화 상자 틀 (넓은 여백, 둥근 모서리, 뒤 화면 어둡게): `style::dialog(ctx, "edit", 440.0, |ui| { … })`
pub(super) fn dialog<R>(ctx: &egui::Context, id: &str, width: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::ModalResponse<R> {
    let p = pal(&ctx.style().visuals);
    let frame = egui::Frame::NONE
        .fill(p.surface)
        .stroke(stroke(1.0, p.border))
        .corner_radius(CornerRadius::same(16))
        .shadow(ctx.style().visuals.window_shadow)
        .inner_margin(Margin::same(24));
    let backdrop = Color32::from_black_alpha(if ctx.style().visuals.dark_mode { 140 } else { 90 });
    egui::Modal::new(egui::Id::new(id)).frame(frame).backdrop_color(backdrop).show(ctx, |ui| {
        ui.set_width(width);
        add(ui)
    })
}

/// 대화 상자 제목 (앞에 색 아이콘을 붙일 수 있음)
pub(super) fn dialog_title(ui: &mut egui::Ui, icon: Option<(char, Color32)>, text: &str) {
    ui.horizontal(|ui| {
        if let Some((c, color)) = icon {
            ui.label(ico(c).size(20.0).color(color));
            ui.add_space(2.0);
        }
        ui.add(egui::Label::new(RichText::new(text).size(19.0).strong()).wrap());
    });
    ui.add_space(8.0);
}

/// 대화 상자 아래 단추 줄 (오른쪽 정렬). 안에서는 오른쪽부터 넣는다: 취소 먼저, 그다음 주 단추
pub(super) fn dialog_buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(18.0);
    ui.with_layout(Layout::right_to_left(Align::Center), add);
}

// ---------------------------------------------------------------- 왼쪽 메뉴·알림

impl Main {
    /// 이 PC 호스팅 상태 한 줄 요약 (왼쪽 메뉴 아래): (점 색, 글, 들락 ID)
    fn host_brief(&self) -> (Color32, String, Option<String>) {
        let id_of = |v: &Value| {
            let r = relay_state(&v["agent"], &v["relay"]);
            let id = r["id"].as_str().unwrap_or("");
            (r["state"].as_str() != Some("off") && !id.is_empty()).then(|| relay::proto::format_id(id))
        };
        if let Some(p) = &self.portable {
            let id = match &self.status {
                Some(Ok(v)) => id_of(v),
                _ => p.status.as_ref().and_then(id_of),
            };
            return if p.failed.is_some() {
                (RED, tr("호스트가 끝남", "Host stopped").into(), None)
            } else if p.starting {
                (ORANGE, tr("시작하는 중…", "Starting…").into(), None)
            } else {
                (GREEN, tr("호스팅 중 · 설치 없이", "Hosting · not installed").into(), id)
            };
        }
        match &self.status {
            None => (Color32::GRAY, tr("확인 중…", "Checking…").into(), None),
            Some(Ok(v)) if v["temporary"].as_bool() == Some(true) => (GREEN, tr("호스팅 중 · 설치 없이", "Hosting · not installed").into(), id_of(v)),
            Some(Ok(v)) if v["running"].as_bool() == Some(true) => (GREEN, tr("호스팅 중", "Hosting").into(), id_of(v)),
            Some(Ok(v)) if v["enabled"].as_bool() != Some(true) => (Color32::GRAY, tr("호스팅 꺼짐", "Hosting off").into(), None),
            Some(Ok(_)) => (ORANGE, tr("호스팅 시작하는 중", "Hosting is starting").into(), None),
            Some(Err(_)) if self.svc.is_none() || self.svc_temp => (Color32::GRAY, tr("호스팅 안 함", "Not hosting").into(), None),
            Some(Err(_)) => (ORANGE, tr("호스트가 멈춰 있음", "Host not responding").into(), None),
        }
    }

    /// 왼쪽 메뉴: 앱 아이콘·이름, 탭 셋, 아래에 이 PC 호스팅 상태. 창이 좁으면 아이콘만
    pub(super) fn ui_sidebar(&mut self, ctx: &egui::Context) {
        let p = pal(&ctx.style().visuals);
        let narrow = ctx.screen_rect().width() < 860.0;
        let width = if narrow { 64.0 } else { 200.0 };
        let frame = egui::Frame::NONE.fill(p.side).inner_margin(Margin::symmetric(10, 14));
        let resp = egui::SidePanel::left("nav")
            .exact_width(width)
            .resizable(false)
            .show_separator_line(false)
            .frame(frame)
            .show(ctx, |ui| {
                // 앱 아이콘·이름
                let tex = app_icon_texture(ctx);
                ui.horizontal(|ui| {
                    if narrow {
                        ui.add_space(6.0);
                    } else {
                        ui.add_space(4.0);
                    }
                    ui.add(egui::Image::new(&tex).fit_to_exact_size(vec2(28.0, 28.0)).corner_radius(CornerRadius::same(7)));
                    if !narrow {
                        ui.add_space(2.0);
                        ui.label(RichText::new(tr("들락", "Deullak")).size(19.0).strong());
                    }
                });
                ui.add_space(18.0);
                for (t, icon, name) in [
                    (Tab::Connect, I_CONNECT, tr("연결", "Connect")),
                    (Tab::Hosting, I_MONITOR, tr("이 PC 호스팅", "Host this PC")),
                    (Tab::Settings, I_SETTINGS, tr("설정", "Settings")),
                ] {
                    if nav_item(ui, p, icon, name, self.tab == t, narrow).clicked() {
                        self.tab = t;
                    }
                    ui.add_space(2.0);
                }
                // 아래: 이 PC 호스팅 상태 (누르면 그 탭으로)
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    if !narrow {
                        ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).size(11.5).color(p.weak));
                        ui.add_space(4.0);
                    }
                    let (color, text, id) = self.host_brief();
                    if host_box(ui, p, color, &text, id.as_deref(), narrow).clicked() {
                        self.tab = Tab::Hosting;
                    }
                });
            });
        // 메뉴 오른쪽 가는 선
        let rect = resp.response.rect;
        ctx.layer_painter(resp.response.layer_id).vline(rect.right(), rect.y_range(), stroke(1.0, p.border));
    }

    /// 떠 있는 알림 (오른쪽 아래, 8초 동안 — 오류는 빨간 표시)
    pub(super) fn ui_notice(&mut self, ctx: &egui::Context) {
        let Some((text, error, t)) = self.notice.clone() else { return };
        if t.elapsed() >= Duration::from_secs(8) {
            return;
        }
        let p = pal(&ctx.style().visuals);
        let dark = ctx.style().visuals.dark_mode;
        let (icon, icolor) = if error { (I_WARN, RED) } else { (I_INFO, p.accent_text) };
        let border = if error { RED.gamma_multiply(0.6) } else { p.border };
        let fill = if dark { Color32::from_rgb(0x26, 0x26, 0x33) } else { Color32::WHITE };
        let mut dismiss = false;
        egui::Area::new(egui::Id::new("notice"))
            .anchor(Align2::RIGHT_BOTTOM, vec2(-18.0, -18.0))
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(fill)
                    .stroke(stroke(1.0, border))
                    .corner_radius(CornerRadius::same(12))
                    .shadow(ctx.style().visuals.popup_shadow)
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.horizontal(|ui| {
                            ui.label(ico(icon).color(icolor).size(16.0));
                            ui.add(egui::Label::new(RichText::new(&text).size(14.0)).wrap());
                            if icon_button(ui, I_CLOSE, tr("닫기", "Close")).clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });
        if dismiss {
            self.notice = None;
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

/// 메뉴 한 칸 (선택되면 옅은 강조 바탕 + 왼쪽 막대)
fn nav_item(ui: &mut egui::Ui, p: Pal, icon: char, name: &str, selected: bool, narrow: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, name));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if selected {
            painter.rect_filled(rect, CornerRadius::same(9), p.accent_soft);
            let bar = egui::Rect::from_min_size(egui::pos2(rect.left(), rect.center().y - 9.0), vec2(3.0, 18.0));
            painter.rect_filled(bar, CornerRadius::same(2), p.accent);
        } else if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::same(9), p.hover);
        }
        let color = if selected { p.accent_text } else { p.text };
        let ipos = if narrow { rect.center() } else { egui::pos2(rect.left() + 22.0, rect.center().y) };
        painter.text(ipos, Align2::CENTER_CENTER, icon, FontId::new(17.0, icon_family()), color);
        if !narrow {
            let font = FontId::new(14.5, FontFamily::Proportional);
            let galley = painter.layout_no_wrap(name.to_string(), font, color);
            let pos = egui::pos2(rect.left() + 42.0, rect.center().y - galley.size().y / 2.0);
            painter.galley(pos, galley.clone(), color);
            if selected {
                // 굵게 보이도록 한 번 더 (맑은 고딕 굵은 글꼴 없이)
                painter.galley(pos + vec2(0.4, 0.0), galley, color);
            }
        }
    }
    if narrow { resp.on_hover_text(name) } else { resp }
}

/// 메뉴 아래 호스팅 상태 상자
fn host_box(ui: &mut egui::Ui, p: Pal, color: Color32, text: &str, id: Option<&str>, narrow: bool) -> egui::Response {
    let h = if narrow { 40.0 } else if id.is_some() { 58.0 } else { 40.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, text));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let fill = if resp.hovered() { p.hover } else { p.surface };
        painter.rect(rect, CornerRadius::same(10), fill, stroke(1.0, p.border), StrokeKind::Inside);
        if narrow {
            painter.circle_filled(rect.center(), 5.0, color);
        } else {
            let x = rect.left() + 14.0;
            let y1 = rect.top() + 20.0;
            painter.circle_filled(egui::pos2(x, y1), 4.5, color);
            painter.text(egui::pos2(x + 11.0, y1), Align2::LEFT_CENTER, text, FontId::new(13.0, FontFamily::Proportional), p.text);
            if let Some(id) = id {
                painter.text(
                    egui::pos2(x + 11.0, y1 + 19.0),
                    Align2::LEFT_CENTER,
                    format!("ID {id}"),
                    FontId::new(13.0, FontFamily::Proportional),
                    p.weak,
                );
            }
        }
    }
    let tip = match id {
        Some(id) => format!("{text} · ID {id}"),
        None => text.to_string(),
    };
    resp.on_hover_text(tip)
}

