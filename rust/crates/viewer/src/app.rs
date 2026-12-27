//! 메인 창 (UI 스레드): 키보드·마우스 입력, 단축키, 원격 커서 모양, 클립보드, 호스트 메시지 처리.
//! 영상 디코딩·그리기는 render 스레드, 네트워크는 net 스레드가 한다.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::HDROP;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::Ime::{HIMC, ImmAssociateContext};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

use crate::audio::{Audio, Sink};
use crate::clipfiles::{ClipFiles, Job, WM_APP_CLIPFILES};
use crate::decode::{self, Codec};
use crate::config::{self, Config};
use crate::layout::{self, MonitorInfo, MonitorPref, ViewMode};
use crate::net::{Callbacks, Event, Net, Tls};
use crate::render::{self, Bar, BarItem, BarLayout, Msg, Status};
use crate::lang::{Lang, ko, t as tr};
use crate::noticeui::{self, CanGive, Do, Found, NoticeView, Notices};
use crate::wakeui::{WakePanel, WakeView, Waker};
use crate::{hook, log, ui};

const WM_APP_NET: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const BITRATES: [u32; 7] = [5, 10, 20, 35, 50, 80, 120];
const CODECS: [&str; 3] = ["h264", "hevc", "av1"];
const CMD_MON_PRIMARY: u32 = 1000;
const CMD_MON_SINGLE_BASE: u32 = 1001;
const CMD_MON_ALL: u32 = 1500;
const CMD_MON_PICK_BASE: u32 = 1600;

#[derive(Clone, Debug, PartialEq, Eq)]
enum StartedStream {
    None,
    Single(i32),
    Multi(Vec<StreamReq>),
}

/// 여러 대 보기에서 요청한 모니터 하나. 번호가 같아도 장치가 바뀌었으면(목록의 순서가 바뀜) 다른 요청이다
#[derive(Clone, Debug, PartialEq, Eq)]
struct StreamReq {
    m: usize,
    /// 어느 장치인지 (MonitorInfo::stream_key)
    key: String,
    /// 호스트에 보내는 식별자 (목록에서 하나뿐일 때만)
    id: Option<String>,
    fit: (u32, u32),
}

/// 모니터 하나의 영상 크기와, 그것을 알려 준 때 그 번호의 장치
#[derive(Clone, Debug)]
struct VideoMeta {
    key: String,
    w: u32,
    h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToggleZeroErr {
    NoMulti,
    SingleMonitorOnly,
}

fn codec_display(c: &str) -> &str {
    match c {
        "h264" => "H.264",
        "hevc" => "H.265",
        "av1" => "AV1",
        other => other,
    }
}

/// 좌표·크기가 같은 복제 모니터를 하나로 합친다 (주 모니터 우선).
fn dedup_monitors(monitors: &[MonitorInfo]) -> Vec<&MonitorInfo> {
    let mut out: Vec<&MonitorInfo> = Vec::new();
    let mut pos_by_geom: HashMap<(i32, i32, u32, u32), usize> = HashMap::new();
    for m in monitors {
        if !m.is_valid() {
            continue;
        }
        let g = (m.left, m.top, m.width, m.height);
        match pos_by_geom.get(&g).copied() {
            Some(pos) => {
                if m.primary && !out[pos].primary {
                    out[pos] = m;
                }
            }
            None => {
                pos_by_geom.insert(g, out.len());
                out.push(m);
            }
        }
    }
    out
}

fn effective_pref(saved: Option<&MonitorPref>, legacy_monitor: i32, monitors: &[MonitorInfo]) -> MonitorPref {
    match saved {
        Some(p) => p.clone(),
        None => MonitorPref::from_legacy_index(legacy_monitor, monitors),
    }
}

fn resolve_active_monitors(pref: &MonitorPref, monitors: &[MonitorInfo], host_multi: bool) -> Vec<usize> {
    if monitors.is_empty() {
        return Vec::new();
    }
    if !host_multi {
        return if pref.mode() == ViewMode::Single && pref.raw_mode().is_none() {
            pref.reconcile(monitors)
        } else {
            MonitorPref::follow_primary().reconcile(monitors)
        };
    }
    pref.reconcile(monitors)
}

fn sync_legacy_monitor(pref: &MonitorPref, active: &[usize]) -> i32 {
    if pref.mode() == ViewMode::Single && !pref.selected().is_empty() {
        active.first().map(|&i| i as i32).unwrap_or(-1)
    } else {
        -1
    }
}

/// 이 번호의 모니터가 어느 장치인지
fn key_at(monitors: &[MonitorInfo], index: usize) -> &str {
    monitors.iter().find(|m| m.index == index).map(MonitorInfo::stream_key).unwrap_or("")
}

/// 호스트에 보낼 식별자: 비어 있지 않고 목록에서 하나뿐일 때만 (겹치면 어느 것인지 가리지 못한다)
fn unique_id(monitors: &[MonitorInfo], index: usize) -> Option<&str> {
    let id = monitors.iter().find(|m| m.index == index).map(|m| m.id.as_str()).filter(|id| !id.trim().is_empty())?;
    (monitors.iter().filter(|m| m.id == id).count() == 1).then_some(id)
}

/// 호스트의 모니터 목록은 첫 start 뒤에야 온다. 저장된 보기가 여러 대이고 지난번 목록에 고른 모니터의 id가 모두
/// 있으면, 그 목록으로 처음부터 여러 대를 요청한다 (한 대로 시작했다가 바로 다시 시작하면 인코더를 두 번 연다).
/// 그 사이 모니터가 바뀌었으면 곧 오는 진짜 목록이 다르므로 그때 다시 요청한다.
fn known_monitors(pref: &MonitorPref, seen: &[MonitorInfo], host_multi: bool) -> Vec<MonitorInfo> {
    if !host_multi || !pref.wants_multi() {
        return Vec::new();
    }
    let active = resolve_active_monitors(pref, seen, true);
    if active.len() >= 2 && active.iter().all(|&i| unique_id(seen, i).is_some()) { seen.to_vec() } else { Vec::new() }
}

#[allow(clippy::too_many_arguments)]
fn build_start_message(
    codec: &str,
    fps: u32,
    bitrate: u32,
    audio: &str,
    screen_fit: (u32, u32),
    host_multi: bool,
    monitors: &[MonitorInfo],
    selected: &[usize],
    fallback_monitor: i32,
) -> (Value, StartedStream) {
    if host_multi && selected.len() >= 2 {
        let mut fits: Vec<(usize, u32, u32)> = if screen_fit.0 > 0 && screen_fit.1 > 0 {
            layout::fit_sizes(monitors, selected, screen_fit.0, screen_fit.1)
        } else {
            Vec::new()
        };
        if fits.len() != selected.len() {
            fits = selected.iter().map(|&m| (m, 0, 0)).collect();
        }
        let reqs: Vec<StreamReq> = fits
            .into_iter()
            .map(|(m, w, h)| StreamReq {
                m,
                key: key_at(monitors, m).to_string(),
                id: unique_id(monitors, m).map(String::from),
                fit: (w, h),
            })
            .collect();
        let streams: Vec<Value> = reqs
            .iter()
            .map(|r| {
                let mut v = json!({"m": r.m, "fit": [r.fit.0, r.fit.1]});
                if let Some(id) = &r.id {
                    v["id"] = json!(id);
                }
                v
            })
            .collect();
        let msg = json!({
            "t": "start",
            "codec": codec,
            "fps": fps,
            "bitrate": bitrate,
            "scale": 1,
            "audio": audio,
            "streams": streams,
        });
        (msg, StartedStream::Multi(reqs))
    } else {
        let mon = selected.first().map(|&i| i as i32).unwrap_or(fallback_monitor);
        let msg = json!({
            "t": "start",
            "codec": codec,
            "fps": fps,
            "bitrate": bitrate,
            "scale": 1,
            "monitor": mon,
            "audio": audio,
            "fit": [screen_fit.0, screen_fit.1],
        });
        (msg, StartedStream::Single(mon))
    }
}

fn toggle_hotkey_zero(
    cur_pref: &MonitorPref,
    prev_single: &mut Option<MonitorPref>,
    monitors: &[MonitorInfo],
    host_multi: bool,
) -> std::result::Result<MonitorPref, ToggleZeroErr> {
    if !host_multi {
        return Err(ToggleZeroErr::NoMulti);
    }
    if dedup_monitors(monitors).len() < 2 {
        return Err(ToggleZeroErr::SingleMonitorOnly);
    }
    if cur_pref.mode() == ViewMode::AllInOne {
        Ok(prev_single.clone().unwrap_or_else(MonitorPref::follow_primary))
    } else {
        if cur_pref.mode() == ViewMode::Single && cur_pref.raw_mode().is_none() {
            *prev_single = Some(cur_pref.clone());
        }
        Ok(MonitorPref::all_in_one())
    }
}

/// 메뉴를 띄울 때 적어 둔 식별자의 모니터가 지금 몇 번인지
fn index_of_key(monitors: &[MonitorInfo], key: &str) -> Option<usize> {
    dedup_monitors(monitors).into_iter().find(|m| m.key_in(monitors) == key).map(|m| m.index)
}

fn toggle_subset_monitor(active: &[usize], target_index: usize, monitors: &[MonitorInfo]) -> Option<MonitorPref> {
    let deduped = dedup_monitors(monitors);
    let mut next: Vec<&MonitorInfo> = Vec::new();
    for m in deduped {
        let was_on = active.contains(&m.index);
        let now_on = if m.index == target_index { !was_on } else { was_on };
        if now_on {
            next.push(m);
        }
    }
    match next.len() {
        0 => None,
        1 => Some(MonitorPref::single(next[0].key_in(monitors))),
        _ => Some(MonitorPref::subset(next.into_iter().map(|m| m.key_in(monitors)))),
    }
}

fn build_monitor_menu(
    pref: &MonitorPref,
    active: &[usize],
    monitors: &[MonitorInfo],
    legacy_monitor: i32,
    host_multi: bool,
    lang: Lang,
) -> Vec<(u32, String, bool, bool)> {
    let deduped = dedup_monitors(monitors);
    let single_checked = pref.mode() == ViewMode::Single;
    let follow_primary_checked = single_checked && pref.selected().is_empty() && legacy_monitor < 0;
    let mut items: Vec<(u32, String, bool, bool)> = vec![(
        CMD_MON_PRIMARY,
        lang.pick("주 모니터", "Primary monitor").into(),
        follow_primary_checked,
        true,
    )];
    for (k, m) in deduped.iter().enumerate() {
        let name = format!(
            "{}: {} ({}×{}){}",
            k + 1,
            if m.name.is_empty() { "?" } else { &m.name },
            m.width,
            m.height,
            if m.primary { lang.pick(" · 주", " · primary") } else { "" }
        );
        let checked = single_checked && !follow_primary_checked && active.first().copied() == Some(m.index);
        items.push((CMD_MON_SINGLE_BASE + k as u32, name, checked, true));
    }
    if host_multi && deduped.len() >= 2 {
        items.push((0, String::new(), false, false));
        items.push((
            CMD_MON_ALL,
            lang.pick("모두 한 창에 보기 (Ctrl+Alt+Shift+0)", "All in one window (Ctrl+Alt+Shift+0)").into(),
            pref.mode() == ViewMode::AllInOne,
            true,
        ));
        if deduped.len() >= 3 {
            items.push((0, String::new(), false, false));
            items.push((0, lang.pick("골라서 보기", "Pick monitors").into(), false, false));
            for (k, m) in deduped.iter().enumerate() {
                let checked = active.contains(&m.index);
                let enabled = !(checked && active.len() == 1);
                let name = format!(
                    "{}: {} ({}×{}){}",
                    k + 1,
                    if m.name.is_empty() { "?" } else { &m.name },
                    m.width,
                    m.height,
                    if m.primary { lang.pick(" · 주", " · primary") } else { "" }
                );
                items.push((CMD_MON_PICK_BASE + k as u32, name, checked, enabled));
            }
        }
    }
    items
}

/// 다중 모니터 마우스 좌표 변환:
/// - 끌기 중이거나 강제 전송(`force`)이면 가장 가까운 모니터 끝으로 붙인다(모니터 경계를 넘어가면 새 모니터로 따라감).
/// - 평소 이동이면 타일 안은 그대로, 타일 사이 내부 빈틈은 가장 가까운 모니터 끝으로 붙이고, 바깥 검은 여백은 `None`.
fn resolve_multi_mouse(lay: &layout::Layout, x: i32, y: i32, dragging: bool, force: bool) -> Option<layout::HitPoint> {
    let (fx, fy) = (x as f32, y as f32);
    if dragging || force {
        return lay.hit_test(fx, fy, true);
    }
    if let Some(hit) = lay.hit_test(fx, fy, false) {
        return Some(hit);
    }
    // 타일 전체 바운딩 박스 안쪽(모니터 사이 빈틈)이면 가장 가까운 모니터 끝으로 보낸다
    let mut min_l = f32::INFINITY;
    let mut min_t = f32::INFINITY;
    let mut max_r = f32::NEG_INFINITY;
    let mut max_b = f32::NEG_INFINITY;
    for t in &lay.tiles {
        if !t.rect.is_empty() {
            min_l = min_l.min(t.rect.left);
            min_t = min_t.min(t.rect.top);
            max_r = max_r.max(t.rect.right);
            max_b = max_b.max(t.rect.bottom);
        }
    }
    if min_l < max_r && min_t < max_b && fx >= min_l && fx < max_r && fy >= min_t && fy < max_b {
        lay.hit_test(fx, fy, true)
    } else {
        None
    }
}

/// 여러 대 보기에서 눌러도 되는 칸인지 (영상 크기를 받았고 멈춰 있지 않을 때만)
fn can_press_monitor(hit: Option<layout::HitPoint>, video_ok: impl Fn(usize) -> bool, is_off: impl Fn(usize) -> bool) -> bool {
    hit.is_some_and(|h| video_ok(h.monitor) && !is_off(h.monitor))
}

fn codec_label(c: &str) -> &'static str {
    match c {
        "hevc" => "H.265",
        "av1" => "AV1",
        _ => "H.264",
    }
}

struct App {
    hwnd: HWND,
    cfg: Config,
    url: String,
    net: Net,
    render: Sender<Msg>,
    status: Arc<Mutex<Status>>,
    inbox: Arc<Mutex<VecDeque<Event>>>,
    audio: Option<Audio>,
    sink: Option<Sink>,
    streaming: bool,
    /// 화면을 받는 동안 지난 초 (연결 기록에 왕복 지연을 남길 때를 정함)
    stream_secs: u32,
    host: String,
    host_codecs: Value,
    host_audio: bool,
    video: (u32, u32),
    monitors: usize,
    rel_mouse: bool,
    buttons: HashSet<i32>,
    swallowed: HashSet<u32>,
    cursors: HashMap<u64, HCURSOR>,
    cur_id: u64,
    cur_visible: bool,
    fullscreen: Option<(WINDOW_STYLE, RECT)>,
    dpi: f32,
    refresh: u32,
    /// 시험 모드 (RD_TEST): 창을 보이지 않고, 입력을 흉내 내고, 몇 초 뒤 끝낸다
    test: Option<u32>,
    /// 위쪽 설정 막대 (가운데 단추로 열고 닫는다)
    bar_visible: bool,
    bar_hover: Option<Tool>,
    handle_hover: bool,
    /// 클립보드: 마지막으로 원격과 주고받은 글자 (같은 것을 다시 보내지 않게)
    clip_last: String,
    /// 마지막으로 원격에 보냈거나 원격에서 받아 넣은 파일 목록
    clip_last_files: Vec<std::path::PathBuf>,
    /// 클립보드 파일 전송 (따로 스레드)
    clipf: ClipFiles,
    /// 이 기기 클립보드가 바뀌었는데 창이 앞에 없어서 아직 안 보냄 (창으로 돌아오면 보낸다)
    clip_pending: bool,
    /// 우리가 클립보드를 바꾼 직후의 순번 (그 변경 알림은 무시)
    clip_own_seq: u32,
    layout: Arc<Mutex<BarLayout>>,
    monitor_list: Vec<Value>,
    /// 설정 막대의 메뉴가 열려 있는 동안 (마우스가 창 밖 메뉴로 가도 막대를 숨기지 않게)
    in_popup: bool,
    /// 소리를 나중에 켤 수도 있어서 네트워크 쪽과 같이 보는 자리
    sink_slot: Arc<Mutex<Option<Sink>>>,
    /// 이 PC에서 쓸 수 있는 디코더 (CODECS 순서). 설치 여부로 시작하고, 만들다 실패하면 끈다.
    dec_ok: [bool; 3],
    /// 호스트에 알린 이 기기 화면 크기 (창이 있는 모니터, 화소) — 호스트는 이보다 크게 보내지 않는다
    fit: std::cell::Cell<(u32, u32)>,
    /// 창을 끌어서 옮기거나 크기를 바꾸는 중 (끝난 뒤에 화면 크기를 다시 본다)
    moving: bool,
    /// 원격 Ctrl+Alt+Del 사용 가능 상태 (auth_ok.cad / cad_status / cad_result)
    cad: CadInfo,
    /// 호스트가 다중 모니터 스트리밍(auth_ok.multi == true)을 지원하는지
    host_multi: bool,
    /// 호스트의 모니터 목록 (구조화)
    monitors_info: Vec<MonitorInfo>,
    /// 현재 화면에 실제로 그리는 모니터 번호 (reconcile 결과 — 저장하지 않는다)
    active_monitors: Vec<usize>,
    /// Ctrl+Alt+Shift+0 오가기용 직전 단일 모니터 선택
    prev_single_pref: Option<MonitorPref>,
    /// 마지막으로 보낸 start 명령 모양 (중복 start 방지)
    started_stream: StartedStream,
    /// 모니터별 video 메타데이터 (snap_to_video·제목·통계용)
    video_by_mon: HashMap<usize, VideoMeta>,
    /// 호스트가 멈췄다고 알린 모니터 번호 (`mon_off` → `video`가 다시 오면 뺀다)
    mon_off: HashSet<usize>,
    /// 모니터별 호스트 통계 줄 (hstat에 m이 올 때)
    host_stats_by_mon: HashMap<usize, String>,
    /// 모니터별 커서 상태 (cur에 m이 올 때)
    cur_by_mon: HashMap<usize, (u64, bool)>,
    /// 다중 모니터에서 마우스가 마지막으로 가리킨 모니터
    last_mouse_mon: Option<usize>,
    /// 캐시된 다중 모니터 배치 (창 크기·목록·선택·영상 크기가 바뀔 때 무효화)
    cached_layout: Option<((u32, u32), layout::Layout)>,
    /// 다시 연결하는 동안의 ‘PC 깨우기’와, 그리기 스레드에 마지막으로 보낸 모양 (안 보이면 None)
    wake: WakePanel,
    wake_view: Option<WakeView>,
    waker: Waker,
    /// 위쪽의 안내(noticeui.rs)와, 그리기 스레드에 마지막으로 보낸 모양, 몇 번째 접속인지 (늦게 온 결과를 버리려고)
    notices: Notices,
    notice_view: Option<NoticeView>,
    logins: u32,
    tls: Tls,
    /// 호스트에 중계 서버가 정해져 있는지 (알려 주지 않는 예전 버전이면 None)
    host_relay: Option<bool>,
}

const CMD_CAD: u32 = 2000;

/// 호스트가 알려 준 원격 Ctrl+Alt+Del 사용 가능 상태
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CadStatus {
    /// auth_ok에 cad 필드가 없는 옛 버전 호스트 (완전 차단)
    Unsupported,
    /// 아직 확인하지 못했거나("unknown") 처음 보는 값 (이유 표시 없이 활성)
    Unknown,
    Ok,
    Off,
    NoPolicy,
    NoService,
    /// sas.dll 없음 (완전 차단)
    NoDll,
}

/// 원격 Ctrl+Alt+Del 상태와 Windows Home 여부
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CadInfo {
    status: CadStatus,
    home: bool,
}

impl Default for CadInfo {
    fn default() -> Self {
        Self { status: CadStatus::Unsupported, home: false }
    }
}

impl CadInfo {
    fn parse_code(s: Option<&str>) -> CadStatus {
        match s {
            None | Some("") => CadStatus::Unsupported,
            Some("ok") => CadStatus::Ok,
            Some("off") => CadStatus::Off,
            Some("no_policy") => CadStatus::NoPolicy,
            Some("no_service") => CadStatus::NoService,
            Some("no_dll") => CadStatus::NoDll,
            Some(_) => CadStatus::Unknown,
        }
    }

    fn from_auth_ok(m: &Value) -> Self {
        Self {
            status: Self::parse_code(m["cad"].as_str()),
            home: m["cad_home"].as_bool().unwrap_or(false),
        }
    }

    fn apply_status(&mut self, m: &Value) {
        if let Some(s) = m["cad"].as_str().filter(|s| !s.is_empty()) {
            self.status = Self::parse_code(Some(s));
        }
        if let Some(home) = m["home"].as_bool() {
            self.home = home;
        }
    }

    fn apply_result(&mut self, m: &Value, lang: crate::lang::Lang) -> String {
        let reported = m["cad"].as_str().filter(|s| !s.is_empty());
        let reported_status = reported.map(|s| Self::parse_code(Some(s)));
        if let (Some(s), Some(next)) = (reported, reported_status) {
            if !(s == "unknown" && matches!(self.status, CadStatus::Off | CadStatus::NoPolicy | CadStatus::NoService)) {
                self.status = next;
            }
        }
        if let Some(home) = m["home"].as_bool() {
            self.home = home;
        }
        if let Some(msg) = m["msg"].as_str().filter(|s| !s.is_empty()) {
            return msg.to_string();
        }
        if m["ok"].as_bool() == Some(true) {
            if self.home {
                lang.pick(
                    "원격 PC에 Ctrl+Alt+Del을 요청했습니다 (Windows Home에서는 동작하지 않을 수 있습니다).",
                    "Requested Ctrl+Alt+Del on the remote PC (may not work on Windows Home).",
                )
                .to_string()
            } else {
                lang.pick(
                    "원격 PC에 Ctrl+Alt+Del을 요청했습니다.",
                    "Requested Ctrl+Alt+Del on the remote PC.",
                )
                .to_string()
            }
        } else {
            let effective = Self { status: reported_status.unwrap_or(self.status), home: self.home };
            let msg = effective.disabled_toast(lang);
            if msg.is_empty() {
                lang.pick(
                    "Ctrl+Alt+Del을 보내지 못했습니다. 다시 시도해 주세요.",
                    "Couldn't send Ctrl+Alt+Del. Please try again.",
                )
                .to_string()
            } else {
                msg
            }
        }
    }

    /// 실제로 요청을 보낼 수 있는지 (완전 차단은 옛 호스트와 sas.dll 없음 두 경우만)
    fn can_send(self) -> bool {
        !matches!(self.status, CadStatus::Unsupported | CadStatus::NoDll)
    }

    /// 특수키 메뉴의 Ctrl+Alt+Del 항목과 보조 안내 줄 (id, 문구, 체크, 활성)
    fn menu_entries(self, lang: crate::lang::Lang) -> Vec<(u32, String, bool, bool)> {
        let mut out = Vec::new();
        match self.status {
            CadStatus::Ok | CadStatus::Unknown => {
                out.push((
                    CMD_CAD,
                    lang.pick("Ctrl+Alt+Del 보내기 (Ctrl+Alt+End)", "Send Ctrl+Alt+Del (Ctrl+Alt+End)").to_string(),
                    false,
                    true,
                ));
                if self.home {
                    out.push((
                        0,
                        lang.pick(
                            "   참고: Windows Home에서는 안 될 수 있음",
                            "   Note: may not work on Windows Home",
                        )
                        .to_string(),
                        false,
                        false,
                    ));
                }
            }
            CadStatus::Off => {
                out.push((
                    CMD_CAD,
                    lang.pick("Ctrl+Alt+Del 보내기 — 스위치 꺼짐", "Send Ctrl+Alt+Del — turned off").to_string(),
                    false,
                    true,
                ));
                out.push((
                    0,
                    lang.pick(
                        "   원격 PC의 들락 → 이 PC 호스팅 → 보안에서 켜기",
                        "   Turn on: remote Deullak → Host this PC → Security",
                    )
                    .to_string(),
                    false,
                    false,
                ));
                if self.home {
                    out.push((
                        0,
                        lang.pick(
                            "   참고: Windows Home에서는 켜도 안 될 수 있음",
                            "   Note: may not work on Windows Home even if enabled",
                        )
                        .to_string(),
                        false,
                        false,
                    ));
                }
            }
            CadStatus::NoPolicy => {
                out.push((
                    CMD_CAD,
                    lang.pick("Ctrl+Alt+Del 보내기 — 보안 정책이 막음", "Send Ctrl+Alt+Del — blocked by security policy")
                        .to_string(),
                    false,
                    true,
                ));
                if self.home {
                    out.push((
                        0,
                        lang.pick(
                            "   참고: Windows Home에서는 정책이 적용되지 않을 수 있음",
                            "   Note: policy may not apply on Windows Home",
                        )
                        .to_string(),
                        false,
                        false,
                    ));
                } else {
                    out.push((
                        0,
                        lang.pick(
                            "   원격 PC의 들락 → 이 PC 호스팅 → 보안에서 다시 켜기",
                            "   Re-enable: remote Deullak → Host this PC → Security",
                        )
                        .to_string(),
                        false,
                        false,
                    ));
                }
            }
            CadStatus::NoService => {
                out.push((
                    CMD_CAD,
                    lang.pick("Ctrl+Alt+Del 보내기 — 설치하지 않은 호스트", "Send Ctrl+Alt+Del — host not installed")
                        .to_string(),
                    false,
                    true,
                ));
                if self.home {
                    out.push((
                        0,
                        lang.pick(
                            "   참고: Windows Home에서는 설치해도 안 될 수 있음",
                            "   Note: may not work on Windows Home even if installed",
                        )
                        .to_string(),
                        false,
                        false,
                    ));
                }
            }
            CadStatus::NoDll => {
                out.push((
                    CMD_CAD,
                    lang.pick("Ctrl+Alt+Del 보내기 — sas.dll 없음", "Send Ctrl+Alt+Del — sas.dll missing").to_string(),
                    false,
                    false,
                ));
            }
            CadStatus::Unsupported => {
                out.push((
                    CMD_CAD,
                    lang.pick(
                        "Ctrl+Alt+Del 보내기 — 옛 버전 호스트라 지원 안 함",
                        "Send Ctrl+Alt+Del — unsupported (older host)",
                    )
                    .to_string(),
                    false,
                    false,
                ));
            }
        }
        out
    }

    /// 단축키 등으로 비활성 상태에서 요청했을 때 보여 줄 짧은 안내
    fn disabled_toast(self, lang: crate::lang::Lang) -> String {
        match self.status {
            CadStatus::Ok | CadStatus::Unknown => String::new(),
            CadStatus::Off => {
                if self.home {
                    lang.pick(
                        "Ctrl+Alt+Del이 꺼져 있습니다 — 원격 PC의 들락 → 이 PC 호스팅 → 보안에서 켜세요 (Windows Home에서는 안 될 수 있음).",
                        "Ctrl+Alt+Del is turned off — turn it on in remote Deullak → Host this PC → Security (may not work on Windows Home).",
                    )
                    .to_string()
                } else {
                    lang.pick(
                        "Ctrl+Alt+Del이 꺼져 있습니다 — 원격 PC의 들락 → 이 PC 호스팅 → 보안에서 켜세요.",
                        "Ctrl+Alt+Del is turned off — turn it on in remote Deullak → Host this PC → Security.",
                    )
                    .to_string()
                }
            }
            CadStatus::NoPolicy => {
                if self.home {
                    lang.pick(
                        "보안 정책이 Ctrl+Alt+Del을 막고 있습니다 (Windows Home에서는 적용되지 않을 수 있음).",
                        "Security policy blocks Ctrl+Alt+Del (may not apply on Windows Home).",
                    )
                    .to_string()
                } else {
                    lang.pick(
                        "보안 정책이 Ctrl+Alt+Del을 막고 있습니다 — 원격 PC의 들락 → 이 PC 호스팅 → 보안에서 다시 켜세요.",
                        "Security policy blocks Ctrl+Alt+Del — re-enable it in remote Deullak → Host this PC → Security.",
                    )
                    .to_string()
                }
            }
            CadStatus::NoService => {
                if self.home {
                    lang.pick(
                        "설치하지 않은 호스트에서는 Ctrl+Alt+Del을 보낼 수 없습니다 (Windows Home에서는 설치해도 안 될 수 있음).",
                        "Ctrl+Alt+Del requires an installed host (may not work on Windows Home even if installed).",
                    )
                    .to_string()
                } else {
                    lang.pick(
                        "설치하지 않은 호스트에서는 Ctrl+Alt+Del을 보낼 수 없습니다.",
                        "Ctrl+Alt+Del requires an installed host.",
                    )
                    .to_string()
                }
            }
            CadStatus::NoDll => lang
                .pick(
                    "원격 PC에 sas.dll이 없어 Ctrl+Alt+Del을 보낼 수 없습니다.",
                    "sas.dll is missing on the remote PC, so Ctrl+Alt+Del can't be sent.",
                )
                .to_string(),
            CadStatus::Unsupported => lang
                .pick(
                    "옛 버전 호스트라 원격 Ctrl+Alt+Del을 지원하지 않습니다.",
                    "This older host doesn't support remote Ctrl+Alt+Del.",
                )
                .to_string(),
        }
    }
}

fn is_hotkey_vk(vk: u32) -> bool {
    matches!(vk, 0x4B | 0x53 | 0x46 | 0x4D | 0x56 | 0x43 | 0x26 | 0x28 | 0x4C | 0x51) || (0x30..=0x39).contains(&vk)
}

fn is_cad_hotkey(vk: u32, ctrl: bool, alt: bool, shift: bool, win: bool) -> bool {
    vk == VK_END.0 as u32 && ctrl && alt && !shift && !win
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyInput {
    vk: u32,
    scan: u32,
    ext: bool,
    down: bool,
    repeat: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    syskeys: bool,
    streaming: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAction {
    /// DefWindowProc로 넘김 (시스템 키가 이 기기일 때 Alt+F4)
    PassToDefProc,
    /// 아무 것도 보내지 않고 삼킴
    Consume,
    /// Ctrl+Alt+Shift+<vk> 단축키
    Hotkey(u32),
    /// Ctrl+Alt+End (원격 Ctrl+Alt+Del)
    Cad,
    /// Ctrl+V 첫 누름: 클립보드 동기화 뒤 `resolve_paste`로 보낼지 정함
    PasteCheck(&'static str),
    /// 클립보드 파일 전송 중이라 Ctrl+V 막힘
    PasteBlocked,
    /// 원격으로 키 누름/뗌 전송
    Send { down: bool, code: &'static str },
}

/// 키 입력 처리 순서를 결정하는 순수 함수 (이 기기에서 처리한 키의 반복 차단 포함)
fn decide_key(swallowed: &mut HashSet<u32>, k: KeyInput) -> KeyAction {
    // 이 기기에서 처리한 키의 자동 반복은 조합과 상관없이 버린다
    if k.repeat && swallowed.contains(&k.vk) {
        return KeyAction::Consume;
    }
    if k.down && k.ctrl && k.alt && k.shift && is_hotkey_vk(k.vk) {
        swallowed.insert(k.vk);
        return if k.repeat { KeyAction::Consume } else { KeyAction::Hotkey(k.vk) };
    }
    if k.down && is_cad_hotkey(k.vk, k.ctrl, k.alt, k.shift, k.win) {
        swallowed.insert(k.vk);
        return if !k.repeat && k.streaming { KeyAction::Cad } else { KeyAction::Consume };
    }
    if !k.down && swallowed.remove(&k.vk) {
        return KeyAction::Consume;
    }
    // 시스템 키를 이 기기에서 쓰는 중이면 Alt+F4는 이 창을 닫는다
    if !k.syskeys && k.alt && k.vk == VK_F4.0 as u32 {
        return KeyAction::PassToDefProc;
    }
    if !k.streaming {
        return KeyAction::Consume;
    }
    let Some(code) = crate::keys::code(k.vk, k.scan, k.ext) else {
        return KeyAction::Consume;
    };
    if k.down && k.vk == 'V' as u32 && k.ctrl && !k.alt && !k.repeat {
        return KeyAction::PasteCheck(code);
    }
    if k.down {
        swallowed.remove(&k.vk);
    }
    KeyAction::Send { down: k.down, code }
}

/// Ctrl+V 첫 누름에서 클립보드 파일 전송 중이면 삼키고(swallowed 등록), 아니면 전송
fn resolve_paste(swallowed: &mut HashSet<u32>, vk: u32, code: &'static str, clip_busy: bool) -> KeyAction {
    if clip_busy {
        swallowed.insert(vk);
        KeyAction::PasteBlocked
    } else {
        swallowed.remove(&vk);
        KeyAction::Send { down: true, code }
    }
}

/// 설정 막대 항목 (순서대로 그려진다)
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tool {
    Monitor,
    Fps,
    Bitrate,
    Codec,
    SysKeys,
    Mouse,
    Keys,
    Sound,
    VSync,
    Stats,
    Full,
    /// 중계 서버 설정 넘겨주기 (원격 PC에 없을 때만 나온다)
    Relay,
    Exit,
}
const TOOLS: [Tool; 13] = [
    Tool::Monitor, Tool::Fps, Tool::Bitrate, Tool::Codec, Tool::SysKeys, Tool::Mouse, Tool::Keys, Tool::Sound,
    Tool::VSync, Tool::Stats, Tool::Full, Tool::Relay, Tool::Exit,
];
/// 그 자리에 그려져 있는 막대 항목. 지금 있어야 할 목록이 아니라 화면에 그린 것으로 본다:
/// 누르는 사이에 항목이 빠지면 자리가 밀려서 '중계 설정 넘겨주기'를 누른 것이 '연결 끊기'가 된다
fn tool_at(lay: &BarLayout, x: i32, y: i32) -> Option<(Tool, [f32; 4])> {
    let (id, r) = *lay.items.iter().find(|(_, r)| App::in_rect(*r, x, y))?;
    Some((*TOOLS.get(id)?, r))
}
/// 특수키 메뉴: (보낼 키들, 이름, 영어 이름) — 빈 목록은 화면 잠금
const SPECIAL: [(&[&str], &str, &str); 10] = [
    (&["ControlLeft", "ShiftLeft", "Escape"], "작업 관리자 (Ctrl+Shift+Esc)", "Task Manager (Ctrl+Shift+Esc)"),
    (&["AltLeft", "Tab"], "Alt + Tab", "Alt + Tab"),
    (&["AltLeft", "F4"], "Alt + F4", "Alt + F4"),
    (&["MetaLeft"], "Windows 키", "Windows key"),
    (&["MetaLeft", "KeyD"], "바탕화면 (Win+D)", "Desktop (Win+D)"),
    (&["MetaLeft", "KeyE"], "탐색기 (Win+E)", "File Explorer (Win+E)"),
    (&["Lang1"], "한/영", "Korean/English (Han/Yeong)"),
    (&["Lang2"], "한자", "Hanja"),
    (&["PrintScreen"], "Print Screen", "Print Screen"),
    (&[], "화면 잠금 (Win+L)", "Lock screen (Win+L)"),
];

static mut APP: *mut App = std::ptr::null_mut();

fn lo(v: isize) -> i32 {
    (v & 0xFFFF) as i16 as i32
}
fn hi(v: isize) -> i32 {
    ((v >> 16) & 0xFFFF) as i16 as i32
}
fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) as u16 & 0x8000 != 0 }
}

fn display_refresh() -> u32 {
    unsafe {
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut dm).as_bool() && dm.dmDisplayFrequency > 1 {
            dm.dmDisplayFrequency
        } else {
            60
        }
    }
}

pub fn run(cfg: Config, url: String, tls: Tls, creds: Value, waker: Waker) -> i32 {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        let class = w!("DeullakView");
        let (icon, icon_sm) = ui::app_icons();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            hIcon: icon,
            hIconSm: icon_sm,
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut work as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let ww = (work.right - work.left) * 8 / 10;
        let wh = (ww * 9 / 16).min((work.bottom - work.top) * 9 / 10);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            // 접속하는 동안에도 목록에서 정한 이름을 제목에 (화면이 오면 해상도·코덱이 붙는다)
            &HSTRING::from(crate::ui::title()),
            WS_OVERLAPPEDWINDOW,
            work.left + ((work.right - work.left) - ww) / 2,
            work.top + ((work.bottom - work.top) - wh) / 2,
            ww,
            wh,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .expect("창 만들기");
        // 이 기기의 IME를 끈다 (한글 입력은 원격 PC의 IME가 처리, 한/영 키는 그대로 원격으로)
        ImmAssociateContext(hwnd, HIMC::default());
        let dpi = GetDpiForWindow(hwnd) as f32 / 96.0;

        let (rtx, rrx) = std::sync::mpsc::channel::<Msg>();
        let status = Arc::new(Mutex::new(Status::default()));
        let inbox: Arc<Mutex<VecDeque<Event>>> = Arc::new(Mutex::new(VecDeque::new()));
        let audio = if cfg.audio {
            match Audio::new() {
                Ok(a) => Some(a),
                Err(e) => {
                    log!("소리 장치를 열지 못함: {e}");
                    None
                }
            }
        } else {
            None
        };
        let sink = audio.as_ref().map(|a| a.sink.clone());
        let sink_slot = Arc::new(Mutex::new(sink.clone()));
        let layout = Arc::new(Mutex::new(BarLayout::default()));
        let hwnd_i = hwnd.0 as isize;
        // 클립보드 파일 전송 작업이 기다리는 호스트 답 (ul/dl/clipup_*)은 창을 거치지 않고 바로 넘긴다
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Value>();
        let cb = {
            let inbox = inbox.clone();
            let rtx = rtx.clone();
            let rtx_ev = rtx.clone();
            let slot = sink_slot.clone();
            Callbacks {
                on_event: Box::new(move |e| {
                    // 화면 크기는 그리기 스레드에 바로 알린다 (뒤따르는 영상 패킷보다 먼저 닿게)
                    if let Event::Json(m) = &e {
                        match m["t"].as_str() {
                            Some("video") => {
                                let monitor = m["m"].as_u64().map(|v| v as usize);
                                let w = m["w"].as_u64().unwrap_or(0) as u32;
                                let h = m["h"].as_u64().unwrap_or(0) as u32;
                                let id = m["id"].as_str().map(String::from);
                                let _ = rtx_ev.send(Msg::VideoSize { monitor, w, h, id });
                            }
                            // 멈춤도 같은 길로 (바로 뒤에 올 수 있는 video와 순서가 바뀌지 않게)
                            Some("mon_off") => {
                                if let Some(monitor) = m["m"].as_u64().map(|v| v as usize) {
                                    let why = m["msg"].as_str().unwrap_or("").to_string();
                                    let _ = rtx_ev.send(Msg::MonOff { monitor, why });
                                }
                            }
                            Some("no_display") => {
                                let _ = rtx_ev.send(Msg::NoDisplay);
                            }
                            Some("monitors") if m["list"].as_array().is_some_and(|l| !l.is_empty()) => {
                                let _ = rtx_ev.send(Msg::Monitors);
                            }
                            Some("ul" | "dl" | "clipup_begin" | "clipup_done") => {
                                let _ = reply_tx.send(m.clone());
                                return;
                            }
                            _ => {}
                        }
                    }
                    inbox.lock().unwrap().push_back(e);
                    let _ = PostMessageW(Some(HWND(hwnd_i as *mut _)), WM_APP_NET, WPARAM(0), LPARAM(0));
                }),
                on_video: Box::new(move |hdr, data| {
                    let _ = rtx.send(Msg::Packet {
                        kind: hdr.kind,
                        key: hdr.keyframe(),
                        monitor: hdr.monitor,
                        mon_seq_lo: hdr.mon_seq_lo,
                        data,
                        cap: hdr.cap,
                    });
                }),
                on_audio: Box::new(move |kind, flags, cap, data| {
                    if kind == 4 {
                        if let Some(s) = slot.lock().unwrap().as_ref() {
                            s.push_pcm(data, flags, cap);
                        }
                    }
                }),
            }
        };
        let net = Net::start(&url, tls.clone(), creds, cb);
        let clipf = ClipFiles::start(&url, tls.clone(), net.clone(), rtx.clone(), reply_rx, hwnd_i);
        {
            let net = net.clone();
            hook::start(Box::new(move |code, down| {
                net.send(json!({"t": if down { "kd" } else { "ku" }, "c": code}));
            }));
        }
        let dec_ok = probe_decoders();
        log!("디코더 설치: H.264={} H.265={} AV1={}", dec_ok[0], dec_ok[1], dec_ok[2]);
        let rthread = render::spawn(hwnd_i, dpi, rtx.clone(), rrx, net.clone(), status.clone(), cfg.vsync, cfg.stats, layout.clone());
        let refresh = display_refresh();
        let app = Box::new(App {
            hwnd,
            cfg,
            url,
            net: net.clone(),
            render: rtx.clone(),
            status,
            inbox,
            audio,
            sink,
            streaming: false,
            stream_secs: 0,
            host: String::new(),
            host_codecs: Value::Null,
            host_audio: false,
            video: (0, 0),
            monitors: 0,
            rel_mouse: false,
            buttons: HashSet::new(),
            swallowed: HashSet::new(),
            cursors: HashMap::new(),
            cur_id: 0,
            cur_visible: true,
            fullscreen: None,
            dpi,
            refresh,
            test: std::env::var_os("RD_TEST").map(|_| 0),
            bar_visible: false,
            bar_hover: None,
            handle_hover: false,
            clip_last: String::new(),
            clip_last_files: Vec::new(),
            clipf,
            clip_pending: false,
            clip_own_seq: 0,
            layout,
            monitor_list: Vec::new(),
            in_popup: false,
            sink_slot,
            dec_ok,
            fit: std::cell::Cell::new((0, 0)),
            moving: false,
            cad: CadInfo::default(),
            host_multi: false,
            monitors_info: Vec::new(),
            active_monitors: Vec::new(),
            prev_single_pref: None,
            started_stream: StartedStream::None,
            video_by_mon: HashMap::new(),
            mon_off: HashSet::new(),
            host_stats_by_mon: HashMap::new(),
            cur_by_mon: HashMap::new(),
            last_mouse_mon: None,
            cached_layout: None,
            wake: WakePanel::default(),
            wake_view: None,
            waker,
            notices: Notices::default(),
            notice_view: None,
            logins: 0,
            tls,
            host_relay: None,
        });
        let test = app.test.is_some();
        app.send_bar(); // 위쪽 가운데의 설정 단추
        APP = Box::into_raw(app);
        let _ = SetTimer(Some(hwnd), 1, 1000, None);
        if AddClipboardFormatListener(hwnd).is_err() {
            log!("클립보드 변경 알림을 받지 못함 — Ctrl+V 때만 보냄");
        }
        if !test {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg); // TranslateMessage는 하지 않는다 (글자 메시지는 필요 없음)
        }
        hook::stop();
        net.stop();
        let _ = rtx.send(Msg::Quit);
        let _ = rthread.join();
        let app = Box::from_raw(APP);
        APP = std::ptr::null_mut();
        config::save(&app.cfg);
        drop(app);
        0
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let p = APP;
        if !p.is_null() {
            if let Some(r) = (*p).handle(msg, wp, lp) {
                return r;
            }
        }
        if msg == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

impl App {
    fn handle(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_APP_NET => {
                loop {
                    let e = self.inbox.lock().unwrap().pop_front();
                    match e {
                        Some(Event::Json(m)) => self.on_json(m),
                        Some(Event::State(s)) => self.on_lost(&s),
                        Some(Event::Wake(seq, s)) => {
                            self.wake.said(Instant::now(), seq, s);
                            self.send_wake();
                        }
                        Some(Event::Found(login, f)) => {
                            if login == self.logins {
                                self.found(f);
                            }
                        }
                        None => break,
                    }
                }
                Some(LRESULT(0))
            }
            render::WM_APP_DECFAIL => {
                let i = match wp.0 {
                    5 => 1,
                    6 => 2,
                    _ => 0,
                };
                self.on_decoder_failed(i);
                Some(LRESULT(0))
            }
            WM_SIZE => {
                let (w, h) = (lo(lp.0) as u16 as u32, hi(lp.0) as u16 as u32);
                self.cached_layout = None;
                let _ = self.render.send(Msg::Resize(w, h));
                if self.rel_mouse {
                    self.clip_cursor(true);
                }
                Some(LRESULT(0))
            }
            WM_TIMER => {
                self.update_status();
                self.note_rtt();
                self.check_fit();
                self.send_wake();
                self.notices.tick(Instant::now());
                self.send_notice();
                self.test_step();
                Some(LRESULT(0))
            }
            WM_ENTERSIZEMOVE => {
                self.moving = true;
                None
            }
            WM_EXITSIZEMOVE => {
                self.moving = false;
                self.check_fit();
                None
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                if self.on_key(wp.0 as u32, lp.0, down) {
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => Some(LRESULT(0)),
            WM_SYSCOMMAND if (wp.0 & 0xFFF0) as u32 == SC_KEYMENU => Some(LRESULT(0)), // Alt로 메뉴가 뜨지 않게
            WM_MOUSEMOVE => {
                let (x, y) = (lo(lp.0), hi(lp.0));
                if self.ui_mouse() && self.bar_mouse(x, y) {
                    return Some(LRESULT(0)); // 설정 막대 위 → 원격으로 보내지 않음
                }
                if !self.rel_mouse {
                    self.mouse_move(x, y, false);
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                if !self.in_popup && (self.bar_hover.is_some() || self.handle_hover) {
                    self.bar_hover = None;
                    self.handle_hover = false;
                    self.send_bar();
                }
                self.wake.hover = false;
                self.send_wake();
                self.notices.hover = None;
                self.send_notice();
                Some(LRESULT(0))
            }
            WM_CLIPBOARDUPDATE => {
                self.on_local_clipboard();
                Some(LRESULT(0))
            }
            WM_APP_CLIPFILES => {
                // 원격에서 복사한 파일을 다 받음 → 이 기기 클립보드에 '복사'로 넣는다
                let paths = self.clipf.done.lock().unwrap().take();
                if let Some(paths) = paths {
                    match self.set_clipboard_files(&paths) {
                        Ok(()) => {
                            self.clip_last_files = paths.clone();
                            self.toast(&if ko() {
                                format!("원격에서 복사한 파일 {}개 — 이 기기에서 붙여넣으세요", paths.len())
                            } else {
                                format!("{} file(s) copied on the remote PC — paste them on this device", paths.len())
                            });
                        }
                        Err(e) => log!("클립보드: 받은 파일을 이 기기 클립보드에 넣지 못함: {e}"),
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP
            | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK | WM_MBUTTONDBLCLK
            | WM_XBUTTONDBLCLK => {
                let (x, y) = (lo(lp.0), hi(lp.0));
                if self.ui_mouse() && self.in_ui(x, y) {
                    if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONDBLCLK {
                        if self.in_handle(x, y) {
                            self.set_bar(!self.bar_visible);
                        } else if self.in_wake(x, y) {
                            self.press_wake();
                        } else if let Some(button) = self.in_notice(x, y) {
                            if let Some(i) = button {
                                self.press_notice(i);
                            }
                        } else {
                            self.bar_click(x, y);
                        }
                    }
                    return Some(LRESULT(0));
                }
                let (b, down) = match msg {
                    WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => (0, true),
                    WM_LBUTTONUP => (0, false),
                    WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => (1, true),
                    WM_MBUTTONUP => (1, false),
                    WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => (2, true),
                    WM_RBUTTONUP => (2, false),
                    _ => {
                        let x = if hi(wp.0 as isize) == 1 { 3 } else { 4 };
                        (x, msg != WM_XBUTTONUP)
                    }
                };
                self.button(b, down, lo(lp.0), hi(lp.0));
                Some(LRESULT(if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK) { 1 } else { 0 }))
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                if self.streaming {
                    let d = hi(wp.0 as isize);
                    if msg == WM_MOUSEWHEEL {
                        self.net.send(json!({"t": "wh", "dx": 0, "dy": d}));
                    } else {
                        self.net.send(json!({"t": "wh", "dx": d, "dy": 0}));
                    }
                }
                Some(LRESULT(0))
            }
            WM_INPUT => {
                self.raw_input(lp);
                None
            }
            WM_SETCURSOR => {
                if lo(lp.0) as u32 == HTCLIENT {
                    let mut p = POINT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut p);
                        let _ = ScreenToClient(self.hwnd, &mut p);
                    }
                    if self.in_ui(p.x, p.y) {
                        unsafe {
                            SetCursor(LoadCursorW(None, IDC_ARROW).ok());
                        }
                    } else {
                        self.apply_cursor();
                    }
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_KILLFOCUS => {
                self.release_all();
                if self.rel_mouse {
                    self.clip_cursor(false);
                }
                None
            }
            WM_SETFOCUS => {
                if self.rel_mouse {
                    self.clip_cursor(true);
                }
                if self.clip_pending {
                    self.send_clip("창으로 돌아옴", true);
                }
                None
            }
            WM_DPICHANGED => {
                self.dpi = hi(wp.0 as isize) as f32 / 96.0;
                let r = unsafe { &*(lp.0 as *const RECT) };
                unsafe {
                    let _ = SetWindowPos(self.hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top,
                                         SWP_NOZORDER | SWP_NOACTIVATE);
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                unsafe {
                    let _ = DestroyWindow(self.hwnd);
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    // ---------------- 호스트 메시지 ----------------
    fn on_json(&mut self, m: Value) {
        match m["t"].as_str().unwrap_or("") {
            "auth_ok" => {
                // 메인 창의 연결 목록: 이 컴퓨터의 이름·길들과 이 연결 방식의 성공 기록
                config::note_connected(&self.url, &m);
                // 창 제목·막대에 쓸 이름: 목록에서 정한 이름, 없으면 호스트가 알려 준 컴퓨터 이름
                self.host = config::saved_name().unwrap_or_else(|| m["host"].as_str().unwrap_or("").to_string());
                self.host_codecs = m["codecs"].clone();
                self.host_audio = m["audio"].as_bool().unwrap_or(false);
                self.cad = CadInfo::from_auth_ok(&m);
                self.host_relay = m["relay_set"].as_bool();
                self.host_multi = m["multi"].as_bool().unwrap_or(false);
                self.started_stream = StartedStream::None;
                self.video_by_mon.clear();
                self.mon_off.clear();
                self.host_stats_by_mon.clear();
                self.cur_by_mon.clear();
                self.last_mouse_mon = None;
                self.cached_layout = None;
                if let Some(arr) = m["monitors"].as_array() {
                    self.monitor_list = arr.clone();
                    self.monitors_info = MonitorInfo::list_from_json(&m["monitors"]);
                    self.monitors = self.monitors_info.len();
                } else {
                    // 목록은 첫 start 뒤에 온다. 여러 대 보기로 저장돼 있으면 지난번 목록으로 먼저 시작한다
                    self.monitor_list.clear();
                    self.monitors_info = known_monitors(&self.effective_pref(), &self.cfg.monitors_seen, self.host_multi);
                    self.monitors = self.monitors_info.len();
                }
                self.active_monitors =
                    resolve_active_monitors(&self.effective_pref(), &self.monitors_info, self.host_multi);
                if let Some(s) = &self.sink {
                    s.session_start();
                }
                let mut save_cfg = false;
                if let Some(tok) = m["token"].as_str() {
                    if tok != self.cfg.token {
                        self.cfg.token = tok.to_string();
                        save_cfg = true;
                    }
                }
                if config::host_id().is_none() {
                    if let Some(wol) = crate::store::wol_from_auth_ok(&m) {
                        if wol != self.cfg.wol {
                            self.cfg.wol = wol;
                            save_cfg = true;
                        }
                    }
                }
                if save_cfg {
                    config::save(&self.cfg);
                }
                self.streaming = true;
                self.no_wake();
                self.send_layout_spec();
                let _ = self.render.send(Msg::Center(tr("화면을 기다리는 중…", "Waiting for the screen…").into()));
                let _ = self.render.send(Msg::Streaming(true));
                self.start_stream();
                self.apply_syskeys();
                self.send_bar();
                self.no_notice();
                self.notices.host = self.host.clone();
                self.look(crate::ways::told(&m), true);
            }
            // 접속해 있는 동안 원격 PC의 주소가 바뀜 (와이파이 변경, Tailscale 켜짐, 중계 서버에 등록됨)
            "routes" => {
                let told = crate::ways::told(&m);
                if let Some(id) = config::host_id().filter(|_| !told.is_empty()) {
                    log!("원격 PC가 연결 방식 {}개를 다시 알려 줌", told.len());
                    crate::store::add_host_routes(id, &told);
                    self.look(told, false);
                }
            }
            "allow_net_result" => {
                log!("같은 네트워크 허용: ok={} reason={}", m["ok"], m["reason"].as_str().unwrap_or("-"));
                let next = self.notices.allowed(&m, Instant::now());
                self.do_notice(next);
            }
            "give_relay_result" => {
                log!("중계 서버 설정 넘겨주기: saved={} state={}", m["saved"], m["state"].as_str().unwrap_or("-"));
                if m["saved"] == true || m["reason"] == "has_relay" {
                    self.host_relay = Some(true); // 막대의 항목을 뺀다
                    self.bar_hover = None;
                    self.send_bar();
                }
                let listed = m["state"] == "connected" && self.list_relay_id(m["id"].as_str().unwrap_or(""));
                self.notices.given(&m, listed, Instant::now());
                self.send_notice();
            }
            "auth_fail" => {
                self.set_streaming(false);
                self.no_wake();
                // 저장된 로그인이 거절되면 비밀번호 창이 떠서 사람이 넣을 때까지 기다린다 — 로그에 그 사이가 비지 않게
                log!("호스트가 로그인을 거절함 ({}) → 비밀번호 창", m["reason"].as_str().unwrap_or("-"));
                let note = if m["reason"].as_str() == Some("locked") {
                    tr(
                        "로그인 실패가 많아 잠시 잠겼습니다. 10분 뒤 다시 시도하세요.",
                        "Too many failed sign-ins, so it's locked for a while. Try again in 10 minutes.",
                    )
                } else {
                    tr(
                        "비밀번호를 입력하세요 (저장된 로그인이 만료됐거나 비밀번호가 틀림).",
                        "Enter the password (the saved sign-in expired or the password was wrong).",
                    )
                };
                self.cfg.token.clear();
                config::save(&self.cfg);
                match ui::ask_login(&self.url, note) {
                    Some((_, pw)) => self.net.login(json!({"pw": pw})),
                    None => unsafe {
                        let _ = DestroyWindow(self.hwnd);
                    },
                }
            }
            "kicked" => {
                self.set_streaming(false);
                self.no_wake();
                let _ = self.render.send(Msg::Center(
                    tr(
                        "다른 기기에서 접속해서 연결이 끊겼습니다. 창을 닫았다가 다시 여세요.",
                        "Another device connected, so this connection was closed. Close this window and open it again.",
                    )
                    .into(),
                ));
            }
            "video" => {
                let (w, h) = (m["w"].as_u64().unwrap_or(0) as u32, m["h"].as_u64().unwrap_or(0) as u32);
                let mon = m["m"].as_u64().map(|v| v as usize);
                if let Some(mon) = mon {
                    let key = render::video_key(m["id"].as_str().map(String::from), &self.monitors_info, mon);
                    self.video_by_mon.insert(mon, VideoMeta { key, w, h });
                    self.mon_off.remove(&mon);
                    self.cached_layout = None;
                }
                if mon.is_some() != self.is_multi_active() {
                    return; // 보기를 바꾼 뒤 늦게 온 앞 보기의 것
                }
                let codec = m["codec"].as_str().unwrap_or("");
                let enc = m["encoder"].as_str().unwrap_or("");
                let (sw, sh) = (m["srcw"].as_u64().unwrap_or(0) as u32, m["srch"].as_u64().unwrap_or(0) as u32);
                let label = codec_display(codec);
                if self.is_multi_active() {
                    let parts: Vec<String> = self
                        .active_monitors
                        .iter()
                        .map(|mi| {
                            if let Some(v) = self.video_of(*mi) {
                                format!("[{}] {}×{}", mi + 1, v.w, v.h)
                            } else {
                                format!("[{}] -", mi + 1)
                            }
                        })
                        .collect();
                    self.status.lock().unwrap().video = format!("{}  {label} · {enc}", parts.join(" · "));
                    let count = self.active_monitors.len();
                    let title = if ko() {
                        format!("{} — {}   모니터 {count}대 {label}", tr("들락", "Deullak"), self.host)
                    } else {
                        format!("{} — {}   {count} monitors {label}", tr("들락", "Deullak"), self.host)
                    };
                    unsafe {
                        let _ = SetWindowTextW(self.hwnd, &HSTRING::from(title));
                    }
                } else {
                    self.video = (w, h);
                    let src = if sw > 0 && (sw, sh) != (w, h) { format!(" ({} {sw}×{sh})", tr("원본", "source")) } else { String::new() };
                    self.status.lock().unwrap().video = format!("{w}×{h}{src}  {label} · {enc}");
                    unsafe {
                        let _ = SetWindowTextW(self.hwnd, &HSTRING::from(format!("{} — {}   {w}×{h} {label}", tr("들락", "Deullak"), self.host)));
                    }
                }
            }
            "monitors" => {
                let parsed = MonitorInfo::list_from_json(&m);
                if parsed.is_empty() {
                    return;
                }
                self.monitor_list = m["list"].as_array().cloned().unwrap_or_default();
                // 번호의 장치가 바뀌었으면 그 번호로 기억하던 커서·통계는 다른 모니터의 것이다
                let same = |i: usize| parsed.iter().any(|m| m.index == i) && key_at(&parsed, i) == key_at(&self.monitors_info, i);
                self.cur_by_mon.retain(|&i, _| same(i));
                self.mon_off.retain(|&i| same(i));
                self.host_stats_by_mon.retain(|&i, _| same(i));
                self.last_mouse_mon = self.last_mouse_mon.filter(|&i| same(i));
                self.monitors_info = parsed;
                self.monitors = self.monitors_info.len();
                self.cached_layout = None;
                if self.note_seen() {
                    config::save(&self.cfg);
                }
                let pref = self.effective_pref();
                let new_active = resolve_active_monitors(&pref, &self.monitors_info, self.host_multi);
                let primary_idx = dedup_monitors(&self.monitors_info)
                    .into_iter()
                    .find(|mi| mi.primary)
                    .or_else(|| dedup_monitors(&self.monitors_info).into_iter().next())
                    .map(|mi| mi.index as i32);
                let (_, prospective) = build_start_message(
                    &self.effective_codec(),
                    self.effective_fps(),
                    self.cfg.bitrate,
                    self.effective_audio(),
                    self.fit.get(),
                    self.host_multi,
                    &self.monitors_info,
                    &new_active,
                    self.cfg.monitor,
                );
                let prev_started = self.started_stream.clone();
                let same_primary = prev_started == StartedStream::Single(-1)
                    && matches!(prospective, StartedStream::Single(idx) if Some(idx) == primary_idx);
                let need_restart = self.streaming && !same_primary && prospective != prev_started;
                self.active_monitors = new_active;
                if same_primary {
                    self.started_stream = prospective;
                }
                self.send_layout_spec();
                if need_restart {
                    self.start_stream();
                }
                self.send_bar();
            }
            "cshape" => self.add_cursor(&m),
            "cur" => {
                let id = m["id"].as_u64().unwrap_or(0);
                let vis = m["v"].as_bool().unwrap_or(true);
                if self.is_multi_active() {
                    if let Some(mon) = m["m"].as_u64().map(|v| v as usize) {
                        self.cur_by_mon.insert(mon, (id, vis));
                        if self.last_mouse_mon == Some(mon) || (self.last_mouse_mon.is_none() && vis) {
                            self.cur_id = id;
                            self.cur_visible = vis;
                            self.refresh_cursor();
                        }
                        return;
                    }
                }
                self.cur_id = id;
                self.cur_visible = vis;
                self.refresh_cursor();
            }
            "hstat" => {
                let cap = match m["cap"].as_u64() {
                    Some(n) if ko() => format!(" (느린 회선 → 최대 {n} fps)"),
                    Some(n) => format!(" (slow line → max {n} fps)"),
                    None => String::new(),
                };
                if let Some(arr) = m["streams"].as_array() {
                    let parts: Vec<String> = arr
                        .iter()
                        .map(|s| {
                            let n = s["m"].as_u64().unwrap_or(0) + 1;
                            format!("[{n}] {} fps", s["fps"])
                        })
                        .collect();
                    let rate = if m["rate"].is_null() { String::new() } else { format!("  {} {} Mbps", tr("화질", "bitrate"), m["rate"]) };
                    self.status.lock().unwrap().host = format!("{} {}{cap}{rate}", tr("호스트", "Host"), parts.join(" · "));
                } else if self.is_multi_active() {
                    if let Some(mon) = m["m"].as_u64().map(|v| v as usize) {
                        let line = if ko() {
                            format!("[{}] {} fps  인코딩 {} ms  대기 {}  화질 {} Mbps", mon + 1, m["fps"], m["enc"], m["stall"], m["rate"])
                        } else {
                            format!("[{}] {} fps  encode {} ms  stalls {}  bitrate {} Mbps", mon + 1, m["fps"], m["enc"], m["stall"], m["rate"])
                        };
                        self.host_stats_by_mon.insert(mon, line);
                        let mut keys: Vec<usize> = self.host_stats_by_mon.keys().copied().collect();
                        keys.sort_unstable();
                        let joined: Vec<&str> = keys.iter().filter_map(|k| self.host_stats_by_mon.get(k).map(String::as_str)).collect();
                        self.status.lock().unwrap().host = format!("{} {}{cap}", tr("호스트", "Host"), joined.join(" · "));
                        return;
                    }
                    self.status.lock().unwrap().host = if ko() {
                        format!("호스트 {} fps{cap}  인코딩 {} ms  대기 {}  화질 {} Mbps", m["fps"], m["enc"], m["stall"], m["rate"])
                    } else {
                        format!("Host {} fps{cap}  encode {} ms  stalls {}  bitrate {} Mbps", m["fps"], m["enc"], m["stall"], m["rate"])
                    };
                } else {
                    self.status.lock().unwrap().host = if ko() {
                        format!("호스트 {} fps{cap}  인코딩 {} ms  대기 {}  화질 {} Mbps", m["fps"], m["enc"], m["stall"], m["rate"])
                    } else {
                        format!("Host {} fps{cap}  encode {} ms  stalls {}  bitrate {} Mbps", m["fps"], m["enc"], m["stall"], m["rate"])
                    };
                }
            }
            "clip" => {
                // 원격 PC에서 복사함 → 이 기기 클립보드에 넣는다 (로그에는 글자 수만)
                if let Some(t) = m["text"].as_str() {
                    if !t.is_empty() {
                        let n = t.chars().count();
                        self.clipf.cancel(); // 하던 파일 전송은 이제 필요 없음
                        match self.set_clipboard(t) {
                            Ok(()) => {
                                self.clip_last = t.to_string();
                                self.clip_last_files.clear();
                                self.clip_pending = false;
                                log!("클립보드: 원격 → 이 기기 {n}자");
                            }
                            Err(e) => log!("클립보드: 원격에서 {n}자 받았지만 이 기기 클립보드에 넣지 못함: {e}"),
                        }
                    }
                }
            }
            "clipfiles" => {
                // 원격 PC에서 파일을 복사함 → 받아서 이 기기 클립보드에 넣는다 (다 받으면 WM_APP_CLIPFILES)
                log!("클립보드: 원격 → 이 기기 파일 {}개 {:.1} MB 받기 시작", m["count"], m["total"].as_f64().unwrap_or(0.0) / 1e6);
                self.clip_last_files.clear();
                self.clip_last.clear();
                self.clipf.submit(Job::Down(m));
            }
            "cad_status" => {
                self.cad.apply_status(&m);
            }
            "cad_result" => {
                let msg = self.cad.apply_result(&m, crate::lang::current());
                let reason = m["reason"].as_str().unwrap_or("-");
                log!("원격 Ctrl+Alt+Del 응답: ok={} cad={} reason={reason} msg={msg}", m["ok"], m["cad"]);
                let _ = self.render.send(Msg::ToastFor(msg, 8000));
            }
            // 모니터가 돌아와서 (또는 이제 생겨서) 호스트가 인코더를 다시 살폈다
            "codecs" => {
                let was = self.effective_codec();
                self.host_codecs = m["codecs"].clone();
                let now = self.effective_codec();
                log!("호스트의 코덱 목록이 바뀜: H.265={} AV1={}", self.host_has("hevc"), self.host_has("av1"));
                if self.streaming && now != was {
                    self.start_stream();
                }
                self.send_bar();
            }
            "no_display" => {
                // 가운데의 안내는 그리기 스레드가 바로 받아서 띄운다 (Msg::NoDisplay).
                // 호스트가 예전 뷰어를 위해 앞서 보낸 알림이 그 위에 겹치지 않게 지운다
                log!("원격 PC에 켜진 모니터가 없음");
                let _ = self.render.send(Msg::NoToast);
            }
            "mon_off" => {
                // 칸의 안내는 그리기 스레드가 바로 받아서 띄운다 (Msg::MonOff)
                if let Some(mon) = m["m"].as_u64().map(|v| v as usize) {
                    self.mon_off.insert(mon);
                }
                let n = m["m"].as_u64().unwrap_or(0) + 1;
                log!("모니터 {n} 화면이 멈춤: {}", m["msg"].as_str().unwrap_or("-").replace('\n', " / "));
            }
            "error" => {
                let mut text = m["msg"].as_str().unwrap_or(tr("오류", "Error")).to_string();
                // 여러 대 보기에서 한 모니터만의 일이면 어느 모니터인지 붙인다
                if let Some(n) = m["m"].as_u64().filter(|_| self.is_multi_active()) {
                    text = format!("{} {}: {text}", tr("모니터", "Monitor"), n + 1);
                }
                log!("호스트 알림: {text}");
                // "ms": 띄워 둘 시간 (화면을 못 보내는 이유처럼 읽을 시간이 필요한 것)
                let _ = self.render.send(match m["ms"].as_u64() {
                    Some(ms) => Msg::ToastFor(text, ms.min(15000)),
                    None => Msg::Toast(text),
                });
            }
            _ => {}
        }
    }

    fn on_lost(&mut self, text: &str) {
        self.set_streaming(false);
        let _ = self.render.send(Msg::Center(text.to_string()));
        self.wake.lost(Instant::now(), config::wake_id);
        self.send_wake();
    }

    // ---------------- 다시 연결하는 동안의 ‘PC 깨우기’ (wakeui.rs) ----------------
    /// 보일 것이 달라졌으면 그리기 스레드에 보낸다
    fn send_wake(&mut self) {
        let v = self.wake.view(Instant::now());
        if v == self.wake_view {
            return;
        }
        let shown = v.is_some() != self.wake_view.is_some();
        let _ = self.render.send(Msg::Wake(v.clone()));
        self.wake_view = v;
        if shown {
            self.refresh_cursor(); // 게임 마우스에서도 단추를 누를 수 있게 포인터를 보인다
        }
    }

    /// 다시 연결됐거나 더는 다시 연결하지 않음
    fn no_wake(&mut self) {
        self.wake.clear();
        self.send_wake();
    }

    fn press_wake(&mut self) {
        log!("‘{}’ 단추를 누름", self.wake_view.as_ref().and_then(|v| v.button).unwrap_or("-"));
        let (inbox, hwnd) = (self.inbox.clone(), self.hwnd.0 as isize);
        self.wake.press(Instant::now(), self.waker, move |seq, s| {
            inbox.lock().unwrap().push_back(Event::Wake(seq, s));
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_NET, WPARAM(0), LPARAM(0));
            }
        });
        self.send_wake();
    }

    /// 마우스가 이 창의 단추를 누를 수 있는지: 게임 마우스에서는 ‘PC 깨우기’가 나와 있을 때만
    fn ui_mouse(&self) -> bool {
        !self.rel_mouse || self.wake_view.is_some()
    }

    fn in_wake(&self, x: i32, y: i32) -> bool {
        let lay = self.layout.lock().unwrap();
        let bar = self.bar_visible && Self::in_rect(lay.bar, x, y);
        self.wake_view.is_some() && !bar && Self::in_rect(lay.wake, x, y)
    }

    // ---------------- 로그인한 뒤의 정리와 안내 (ways.rs, noticeui.rs) ----------------
    /// 뒤에서 알아낸 것을 이 창에 알리는 길. 그사이 다시 연결됐으면 버려진다
    fn teller(&self) -> impl Fn(Found) + Send + Sync + 'static {
        let (inbox, hwnd, login) = (self.inbox.clone(), self.hwnd.0 as isize, self.logins);
        move |f| {
            inbox.lock().unwrap().push_back(Event::Found(login, f));
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_NET, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// 로그인했거나 길 목록이 다시 왔을 때 뒤에서: 없어진 길 정리(로그인 때만), 막힌 같은 네트워크 찾기, 그다음 중계 안내
    fn look(&self, told: Vec<crate::ways::Told>, login: bool) {
        let Some(id) = config::host_id() else { return };
        let (lan, offer) = (self.notices.wants_lan(), login && matches!(self.can_give(), CanGive::Yes(_)));
        let (current, tell) = (crate::store::norm_route(&self.url), self.teller());
        std::thread::spawn(move || {
            let s = crate::store::load();
            let Some(h) = s.host(id) else { return };
            std::thread::scope(|sc| {
                if login {
                    sc.spawn(|| {
                        let gone = crate::ways::tidy(id, &told, &current);
                        if !gone.is_empty() {
                            tell(Found::Removed(gone));
                        }
                    });
                }
                let answers = |url: &str| crate::ways::answers(url, &h.pin, &s.viewer.relay);
                if let Some(t) = lan.then(|| crate::ways::blocked(&told, &current, &h.skip_nets, answers, crate::ways::mac_of)).flatten() {
                    tell(Found::Blocked(t));
                }
                if offer && !h.skip_relay {
                    tell(Found::Relay);
                }
            });
        });
    }

    fn found(&mut self, f: Found) {
        let now = Instant::now();
        match f {
            Found::Removed(gone) => {
                log!("없어진 연결 방식 {}개를 정리함", gone.len());
                let _ = self.render.send(Msg::ToastFor(crate::ways::removed_text(&gone), 10000));
            }
            Found::Blocked(t) => self.notices.lan(t, now),
            Found::Relay => self.notices.relay(now),
            Found::Checked(url, up) => {
                log!("허용한 뒤 같은 네트워크로 응답함: {up}");
                self.notices.checked(&url, up, now);
            }
        }
        self.send_notice();
    }

    /// 이 기기의 중계 서버 설정을 지금 접속한 PC에 넘겨줄 수 있는지 (저장된 것을 그때그때 읽는다)
    fn can_give(&self) -> CanGive {
        let s = crate::store::load();
        match config::host_id().and_then(|id| s.host(id)) {
            Some(h) => noticeui::can_give(self.host_relay, &s.viewer.relay, &self.tls, &h.pin),
            None => CanGive::Hidden,
        }
    }

    /// 원격 PC가 중계 서버에 등록됨: 그 들락 ID를 연결 방식 목록에 넣는다 → 파일에 정말 들어갔는지
    fn list_relay_id(&self, id: &str) -> bool {
        let (Some(host), Some(id)) = (config::host_id(), relay::proto::normalize_id(id)) else { return false };
        let url = format!("relay://{id}");
        crate::store::add_host_routes(host, &crate::ways::told(&json!({"routes": [&url]})));
        crate::store::load().host(host).is_some_and(|h| h.route(&url).is_some())
    }

    /// 보일 것이 달라졌으면 그리기 스레드에 보낸다. 게임 마우스에서는 누를 수 없으므로 접어 둔다
    fn send_notice(&mut self) {
        let v = if self.streaming && !self.rel_mouse { self.notices.view() } else { None };
        if v != self.notice_view {
            let _ = self.render.send(Msg::Notice(v.clone()));
            self.notice_view = v;
        }
    }

    /// 새로 로그인했거나 끊김: 묻던 것을 거두고, 뒤에서 알아보던 것의 결과도 버린다
    fn no_notice(&mut self) {
        self.logins = self.logins.wrapping_add(1);
        self.notices.clear();
        self.send_notice();
    }

    /// 안내 위인지, 그 안의 몇 번째 단추 위인지
    fn in_notice(&self, x: i32, y: i32) -> Option<Option<usize>> {
        let lay = self.layout.lock().unwrap();
        let bar = self.bar_visible && Self::in_rect(lay.bar, x, y);
        (self.notice_view.is_some() && !bar && Self::in_rect(lay.notice, x, y))
            .then(|| lay.notice_buttons.iter().position(|r| self.notices.is_current(lay.notice_serial) && Self::in_rect(*r, x, y)))
    }

    fn press_notice(&mut self, i: usize) {
        let label = self.notice_view.as_ref().and_then(|v| v.buttons.get(i)).map_or("-", |b| b.0);
        log!("안내의 ‘{label}’ 단추를 누름");
        let next = self.notices.press(i, Instant::now());
        self.do_notice(next);
    }

    fn do_notice(&mut self, d: Option<Do>) {
        let id = config::host_id().unwrap_or("");
        match d {
            Some(Do::Allow(net)) => self.net.send(json!({"t": "allow_net", "net": net})),
            Some(Do::SkipNet(net)) => crate::store::skip_net(id, &net),
            Some(Do::SkipRelay) => crate::store::skip_relay(id),
            Some(Do::Check(url)) => {
                let tell = self.teller();
                std::thread::spawn(move || {
                    let s = crate::store::load();
                    let pin = s.host(id).map(|h| h.pin.clone()).unwrap_or_default();
                    // Windows의 방화벽이 새 종류를 적용하기까지 몇 초 걸릴 수 있다
                    let until = Instant::now() + std::time::Duration::from_secs(10);
                    let mut up = false;
                    while !up && Instant::now() < until {
                        up = crate::ways::answers(&url, &pin, "");
                        if !up {
                            std::thread::sleep(std::time::Duration::from_millis(500));
                        }
                    }
                    tell(Found::Checked(url, up));
                });
            }
            // 두 번째 단추까지 눌렀을 때만 여기에 온다. 보내기 바로 앞에 이 접속을 다시 확인한다
            Some(Do::Give) => match self.can_give() {
                CanGive::Yes(s) => self.net.send(json!({"t": "give_relay", "relay": s})),
                CanGive::No(why) => self.notices.not_given(why.into(), Instant::now()),
                CanGive::Hidden => self.notices.not_given(
                    tr("원격 PC에 이미 중계 서버가 있거나, 이 기기에 중계 서버 설정이 없습니다.", "The remote PC already has a relay server, or this device has none set.").into(),
                    Instant::now(),
                ),
            },
            None => {}
        }
        self.send_notice();
    }

    fn set_streaming(&mut self, on: bool) {
        self.streaming = on;
        if !on {
            self.no_notice();
            self.host_relay = None;
            self.clipf.cancel();
            self.cad = CadInfo::default();
            self.started_stream = StartedStream::None;
            self.video_by_mon.clear();
            self.mon_off.clear();
            self.host_stats_by_mon.clear();
            self.cur_by_mon.clear();
            self.last_mouse_mon = None;
            self.cached_layout = None;
        }
        let _ = self.render.send(Msg::Streaming(on));
        self.apply_syskeys();
    }

    fn effective_pref(&self) -> MonitorPref {
        effective_pref(self.cfg.monitor_pref.as_ref(), self.cfg.monitor, &self.monitors_info)
    }

    fn is_multi_active(&self) -> bool {
        self.host_multi && self.active_monitors.len() >= 2
    }

    fn effective_codec(&self) -> String {
        if self.codec_ok(&self.cfg.codec) { self.cfg.codec.clone() } else { "h264".into() }
    }

    fn effective_fps(&self) -> u32 {
        if self.cfg.fps > 0 { self.cfg.fps } else { self.refresh.clamp(30, 240) }
    }

    fn effective_audio(&self) -> &'static str {
        if self.cfg.audio && self.host_audio && self.audio.is_some() { "pcm" } else { "off" }
    }

    /// 이 번호의 영상 크기 (장치가 바뀐 뒤 아직 새로 오지 않았으면 None)
    fn video_of(&self, m: usize) -> Option<&VideoMeta> {
        self.video_by_mon.get(&m).filter(|v| v.key == key_at(&self.monitors_info, m))
    }

    /// 여러 대 보기면 지금의 모니터 목록을 설정에 기억한다 (다음 접속 때 처음부터 여러 대로 시작하려고).
    /// 한 대 보기면 지운다. 바뀌었으면 true
    fn note_seen(&mut self) -> bool {
        let keep = self.host_multi && self.effective_pref().wants_multi();
        let new = if keep { layout::saved_list::sanitize(&self.monitors_info) } else { Vec::new() };
        let changed = self.cfg.monitors_seen != new;
        self.cfg.monitors_seen = new;
        changed
    }

    fn send_layout_spec(&self) {
        let _ = self.render.send(Msg::LayoutSpec {
            monitors: self.monitors_info.clone(),
            selected: self.active_monitors.clone(),
        });
    }

    fn current_layout(&mut self) -> layout::Layout {
        let (ow, oh) = self.client_size();
        let size = (ow.max(0.0).round() as u32, oh.max(0.0).round() as u32);
        if let Some((cached_sz, ref lay)) = self.cached_layout {
            if cached_sz == size {
                return lay.clone();
            }
        }
        let vids: Vec<(usize, u32, u32)> = self
            .active_monitors
            .iter()
            .filter_map(|&m| self.video_of(m).map(|v| (m, v.w, v.h)))
            .filter(|v| v.1 > 0 && v.2 > 0)
            .collect();
        let lay = render::compute_view_layout(&self.monitors_info, &self.active_monitors, &vids, size.0, size.1);
        self.cached_layout = Some((size, lay.clone()));
        lay
    }

    fn apply_user_monitor_pref(&mut self, pref: MonitorPref, remember_prev_single: bool) {
        if remember_prev_single {
            let cur = self.effective_pref();
            if cur.mode() == ViewMode::Single && cur.raw_mode().is_none() {
                self.prev_single_pref = Some(cur);
            }
        }
        let active = resolve_active_monitors(&pref, &self.monitors_info, self.host_multi);
        self.cfg.monitor = sync_legacy_monitor(&pref, &active);
        if pref.mode() == ViewMode::Single && pref.raw_mode().is_none() {
            self.prev_single_pref = Some(pref.clone());
        }
        self.cfg.monitor_pref = Some(pref);
        self.active_monitors = active;
        self.note_seen();
        // 모니터마다의 영상 크기와 커서는 지우지 않는다: 호스트는 요청이 그대로면 다시 알려 주지 않는다
        self.cached_layout = None;
        self.host_stats_by_mon.clear();
        self.last_mouse_mon = None;
        self.send_layout_spec();
        self.start_stream();
    }

    fn request_cad(&mut self) {
        if !self.streaming {
            return;
        }
        if !self.cad.can_send() {
            let msg = self.cad.disabled_toast(crate::lang::current());
            let _ = self.render.send(Msg::ToastFor(msg, 5000));
            return;
        }
        self.net.send(json!({"t": "cad"}));
    }

    /// 시험 모드: 접속 2초 뒤 키·마우스·휠을 흉내 내고, 통계를 켜고, 9초 뒤 끝낸다
    fn test_step(&mut self) {
        let Some(n) = self.test else { return };
        if !self.streaming {
            return;
        }
        self.test = Some(n + 1);
        unsafe {
            let hwnd = self.hwnd;
            let post = move |m: u32, w: usize, l: isize| {
                let _ = PostMessageW(Some(hwnd), m, WPARAM(w), LPARAM(l));
            };
            // 0초: 위쪽 가운데 단추를 눌러 막대 열기, 1초: '통계' 클릭, 2초: 단추로 닫기
            if n == 0 || n == 2 {
                let r = self.layout.lock().unwrap().handle;
                if r[3] > 0.0 {
                    let l = ((((r[1] + r[3]) / 2.0) as isize) << 16) | (((r[0] + r[2]) / 2.0) as isize);
                    post(WM_MOUSEMOVE, 0, l);
                    post(WM_LBUTTONDOWN, 1, l);
                    post(WM_LBUTTONUP, 0, l);
                    log!("시험: 설정 단추 클릭 ({:.0},{:.0}) — 막대 열림 전 {}", (r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0,
                         self.bar_visible);
                } else {
                    log!("시험: 설정 단추 위치를 아직 모름");
                }
            }
            if n == 1 || n == 3 {
                log!("시험: 막대 열림 {}", self.bar_visible);
            }
            // 클립보드 파일 보내기 시험 (클립보드를 쓰지 않고 이 목록을 보낸다, ';'로 구분)
            if n == 2 {
                if let Ok(list) = std::env::var("RD_TEST_CLIP_UP") {
                    let files: Vec<std::path::PathBuf> = list.split(';').filter(|s| !s.is_empty()).map(Into::into).collect();
                    log!("시험: 클립보드 파일 {}개 보내기", files.len());
                    self.clipf.submit(Job::Up(files));
                }
            }
            if n == 1 {
                // '통계' 항목 위로 마우스를 옮기고 클릭 → 통계가 켜져야 함
                let r = self.layout.lock().unwrap().items.iter().find(|i| i.0 == Tool::Stats as usize).copied();
                if let Some((_, r)) = r {
                    let l = ((((r[1] + r[3]) / 2.0) as isize) << 16) | (((r[0] + r[2]) / 2.0) as isize);
                    post(WM_MOUSEMOVE, 0, l);
                    post(WM_LBUTTONDOWN, 1, l);
                    post(WM_LBUTTONUP, 0, l);
                    log!("시험: 설정 막대 '통계' 클릭 ({:.0},{:.0})", (r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0);
                } else {
                    log!("시험: 설정 막대 위치를 아직 모름");
                }
            }
            // 키·마우스를 실제로 원격에 보내는 시험은 RD_TEST=input일 때만 (실제 호스트에서는 글자가 입력되므로)
            if n == 3 && std::env::var("RD_TEST").as_deref() == Ok("input") {
                log!("시험: 입력 보냄 (통계 켜짐={})", self.cfg.stats);
                post(WM_KEYDOWN, 'A' as usize, 1 | (0x1E << 16));
                post(WM_KEYUP, 'A' as usize, 1 | (0x1E << 16) | (3 << 30));
                let (w, h) = self.client_size();
                let l = ((h as isize / 2) << 16) | (w as isize / 2);
                post(WM_MOUSEMOVE, 0, l);
                post(WM_LBUTTONDOWN, 1, l);
                post(WM_LBUTTONUP, 0, l);
                post(WM_MOUSEWHEEL, (-120i32 as u16 as usize) << 16, l);
            }
            let secs: u32 = std::env::var("RD_TEST_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(9);
            if n >= secs {
                log!("시험 끝");
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    /// 호스트가 이 코덱으로 인코딩할 수 있는지
    fn host_has(&self, c: &str) -> bool {
        self.host_codecs[c]["encoders"].as_array().map(|a| !a.is_empty()).unwrap_or(c == "h264")
    }

    /// 호스트도 보낼 수 있고 이 PC도 디코딩할 수 있는지
    fn codec_ok(&self, c: &str) -> bool {
        self.host_has(c) && CODECS.iter().position(|x| *x == c).map(|i| self.dec_ok[i]).unwrap_or(false)
    }

    /// 그리기 스레드가 디코더를 만들지 못했다: H.264로 바꿔서 다시 시작
    fn on_decoder_failed(&mut self, i: usize) {
        self.dec_ok[i] = false;
        if i == 0 {
            let _ = self.render.send(Msg::Center(
                tr(
                    "이 PC에서 H.264 디코더를 쓸 수 없습니다.\n그래픽 드라이버를 확인하세요 (자세한 내용은 로그).",
                    "The H.264 decoder isn't available on this PC.\nCheck the graphics driver (details in the log).",
                )
                .into(),
            ));
            return;
        }
        let name = codec_label(CODECS[i]);
        if self.cfg.codec == CODECS[i] {
            self.cfg.codec = "h264".into();
            config::save(&self.cfg);
        }
        self.start_stream();
        self.toast(&if ko() {
            format!("이 PC에서 {name} 디코더를 쓸 수 없어 H.264로 바꿨습니다")
        } else {
            format!("The {name} decoder isn't available on this PC, so switched to H.264")
        });
        self.send_bar();
    }

    fn start_stream(&mut self) {
        let codec = self.effective_codec();
        let fps = self.effective_fps();
        let audio = self.effective_audio();
        let fit = self.screen_px();
        self.fit.set(fit);
        let (msg, spec) = build_start_message(
            &codec,
            fps,
            self.cfg.bitrate,
            audio,
            fit,
            self.host_multi,
            &self.monitors_info,
            &self.active_monitors,
            self.cfg.monitor,
        );
        self.started_stream = spec;
        self.net.send(msg);
    }

    /// 창이 있는 모니터의 크기 (화소). 시험용 RH_TEST_FIT=1280x720 이면 그 크기인 척
    fn screen_px(&self) -> (u32, u32) {
        if let Some((w, h)) = std::env::var("RH_TEST_FIT").ok().and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        }) {
            return (w, h);
        }
        unsafe {
            let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                let r = mi.rcMonitor;
                ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32)
            } else {
                (0, 0)
            }
        }
    }

    /// 창을 크기가 다른 모니터로 옮겼으면 호스트에 새 크기로 다시 요청 (1초마다, 옮기는 중에는 안 함)
    fn check_fit(&mut self) {
        if !self.streaming || self.moving || self.fit.get() == (0, 0) {
            return;
        }
        let now = self.screen_px();
        if now != self.fit.get() && now.0 > 0 && now.1 > 0 {
            log!("이 기기 화면 크기가 바뀜: {}x{} → {}x{} (호스트에 다시 요청)", self.fit.get().0, self.fit.get().1, now.0, now.1);
            self.start_stream();
        }
    }

    /// 연결 기록에 왕복 지연을 남긴다: 화면을 받기 시작하고 15초 뒤, 그다음 2분마다 (메인 창의 추천 연결 방식에 씀)
    fn note_rtt(&mut self) {
        if !self.streaming {
            return;
        }
        self.stream_secs += 1;
        if self.stream_secs == 15 || self.stream_secs % 120 == 0 {
            config::note_rtt(&self.url, self.net.shared.rtt());
        }
    }

    fn update_status(&mut self) {
        // 소리가 캡처된 뒤 스피커에서 나오기까지 (지난 1초 평균, ms) — 통계에서 영상 지연과 비교
        let mut audio_delay = None;
        let audio = match &self.sink {
            Some(s) => {
                // 소리가 빈 때의 기록 (어디서 비었는지: 네트워크 / 호스트 쉼 / 이 기기 소리 장치)
                for e in s.take_events() {
                    log!("소리: {e}");
                }
                let a = s.status();
                audio_delay = a.heard_lag.zip(self.net.shared.offset()).map(|(lag, off)| lag + off);
                let (ms, target, under) = (a.buffer_ms, a.target_ms, a.underruns);
                let (drained, filled, og) = (a.drained_ms, a.filled_ms, a.out_gaps);
                // 소리가 영상과 따로 된 연결로 오는지
                let sep = self.net.shared.audio_separate();
                if ko() {
                    let fix = if drained >= 1.0 { format!("  지연 보정 {drained:.0} ms") } else { String::new() };
                    let pad = if filled >= 1.0 { format!("  여유 보충 {filled:.0} ms") } else { String::new() };
                    let dev = if og > 0 { format!("  출력 밀림 {og}") } else { String::new() };
                    let via = if sep { " (전용 연결)" } else { "" };
                    format!("소리 PCM{via}  버퍼 {ms:.0} ms (목표 {target:.0})  끊김 {under}{fix}{pad}{dev}")
                } else {
                    let fix = if drained >= 1.0 { format!("  latency fix {drained:.0} ms") } else { String::new() };
                    let pad = if filled >= 1.0 { format!("  cushion added {filled:.0} ms") } else { String::new() };
                    let dev = if og > 0 { format!("  output stalls {og}") } else { String::new() };
                    let via = if sep { " (own connection)" } else { "" };
                    format!("Sound PCM{via}  buffer {ms:.0} ms (target {target:.0})  underruns {under}{fix}{pad}{dev}")
                }
            }
            None => tr("소리 꺼짐", "Sound off").into(),
        };
        let mode = format!(
            "{} {} · {} {} · {} {} Mbps",
            tr("시스템 키", "System keys"),
            if self.cfg.syskeys { tr("원격", "remote") } else { tr("이 기기", "this device") },
            tr("마우스", "mouse"),
            if self.rel_mouse { tr("게임", "game") } else { tr("데스크톱", "desktop") },
            tr("화질 설정", "quality"),
            self.cfg.bitrate
        );
        let mut st = self.status.lock().unwrap();
        st.audio = audio;
        st.audio_delay = audio_delay;
        st.mode = mode;
    }

    // ---------------- 키보드 ----------------
    /// 처리했으면 true (DefWindowProc로 넘기지 않음)
    fn on_key(&mut self, vk: u32, lp: isize, down: bool) -> bool {
        let scan = ((lp >> 16) & 0xFF) as u32;
        let ext = (lp >> 24) & 1 == 1;
        let repeat = down && (lp >> 30) & 1 == 1;
        let (ctrl, alt, shift) = (key_down(VK_CONTROL), key_down(VK_MENU), key_down(VK_SHIFT));
        let win = key_down(VK_LWIN) || key_down(VK_RWIN);
        let mut action = decide_key(
            &mut self.swallowed,
            KeyInput {
                vk,
                scan,
                ext,
                down,
                repeat,
                ctrl,
                alt,
                shift,
                win,
                syskeys: self.cfg.syskeys,
                streaming: self.streaming,
            },
        );
        if let KeyAction::PasteCheck(code) = action {
            // 붙여넣기 직전에 이 기기 클립보드를 원격에 맞춰 둔다 (이미 보낸 것과 같으면 다시 보내지 않음)
            self.send_clip("Ctrl+V", false);
            action = resolve_paste(&mut self.swallowed, vk, code, self.clipf.busy());
        }
        match action {
            KeyAction::PassToDefProc => false,
            KeyAction::Consume => true,
            KeyAction::Hotkey(vk) => {
                // 원격에는 Ctrl/Alt/Shift만 눌렸다 떼어진 것으로 보이므로 아무 일도 안 하는 키를 끼워 넣는다
                self.net.send(json!({"t": "combo", "keys": ["MaskKey"]}));
                self.hotkey(vk);
                true
            }
            KeyAction::Cad => {
                // Ctrl+Alt+End 자체가 원격에 전달되지 않도록 막고 MaskKey로 조합을 끊는다
                self.net.send(json!({"t": "combo", "keys": ["MaskKey"]}));
                self.request_cad();
                true
            }
            KeyAction::PasteBlocked => {
                self.clipf.paste_too_early();
                self.toast(tr(
                    "클립보드 파일을 아직 보내는 중입니다 — 다 보내면 다시 붙여넣으세요",
                    "Clipboard files are still being sent — paste again when they're done",
                ));
                true
            }
            KeyAction::Send { down, code } => {
                self.net.send(json!({"t": if down { "kd" } else { "ku" }, "c": code}));
                true
            }
            KeyAction::PasteCheck(_) => true,
        }
    }

    fn toast(&self, s: &str) {
        let _ = self.render.send(Msg::Toast(s.to_string()));
    }

    fn hotkey(&mut self, vk: u32) {
        match vk {
            0x4B => {
                // K: 시스템 키
                self.cfg.syskeys = !self.cfg.syskeys;
                self.apply_syskeys();
                self.toast(if self.cfg.syskeys {
                    tr("시스템 키: 원격 — Win, Alt+Tab 등을 원격 PC로 보냅니다", "System keys: remote — Win, Alt+Tab, … go to the remote PC")
                } else {
                    tr("시스템 키: 이 기기 — Win, Alt+Tab 등은 이 기기에서 동작합니다", "System keys: this device — Win, Alt+Tab, … work on this device")
                });
            }
            0x53 => {
                self.cfg.stats = !self.cfg.stats;
                let _ = self.render.send(Msg::Stats(self.cfg.stats));
            }
            0x46 => self.toggle_fullscreen(),
            0x4D => {
                self.rel_mouse = !self.rel_mouse;
                self.send_notice();
                self.set_raw_mouse(self.rel_mouse);
                self.toast(if self.rel_mouse {
                    tr(
                        "게임 마우스: 마우스를 잠그고 이동량을 보냅니다 (Ctrl+Alt+Shift+M으로 해제)",
                        "Game mouse: the pointer is locked and movement is sent (Ctrl+Alt+Shift+M to release)",
                    )
                } else {
                    tr("데스크톱 마우스", "Desktop mouse")
                });
            }
            0x56 => {
                self.cfg.vsync = !self.cfg.vsync;
                let _ = self.render.send(Msg::VSync(self.cfg.vsync));
                self.toast(if self.cfg.vsync {
                    tr("수직동기 켬 — 화면 찢김이 없지만 지연이 조금 늘어납니다", "Vsync on — no tearing, slightly more latency")
                } else {
                    tr("수직동기 끔 — 지연이 가장 짧습니다", "Vsync off — lowest latency")
                });
            }
            0x43 => {
                let avail: Vec<&str> = CODECS.iter().copied().filter(|c| self.codec_ok(c)).collect();
                if !avail.is_empty() {
                    let i = avail.iter().position(|c| *c == self.cfg.codec).map(|i| (i + 1) % avail.len()).unwrap_or(0);
                    self.cfg.codec = avail[i].to_string();
                    self.start_stream();
                    self.toast(&format!("{}: {}", tr("코덱", "Codec"), codec_label(avail[i])));
                }
            }
            0x26 | 0x28 => {
                let cur = self.cfg.bitrate;
                let i = (0..BITRATES.len()).min_by_key(|&j| (BITRATES[j] as i64 - cur as i64).abs()).unwrap_or(2);
                let i = if vk == 0x26 { (i + 1).min(BITRATES.len() - 1) } else { i.saturating_sub(1) };
                self.cfg.bitrate = BITRATES[i];
                self.start_stream();
                self.toast(&format!("{}: {} Mbps", tr("화질", "Quality"), self.cfg.bitrate));
            }
            0x4C => {
                self.net.send(json!({"t": "lock"}));
                self.toast(tr("원격 PC 화면을 잠갔습니다", "Locked the remote PC"));
            }
            0x51 => unsafe {
                let _ = DestroyWindow(self.hwnd);
            },
            0x30 => {
                let cur = self.effective_pref();
                match toggle_hotkey_zero(&cur, &mut self.prev_single_pref, &self.monitors_info, self.host_multi) {
                    Ok(next) => {
                        self.apply_user_monitor_pref(next.clone(), false);
                        if next.mode() == ViewMode::AllInOne {
                            self.toast(tr("모두 한 창에 보기", "All in one window"));
                        } else if let Some(&idx) = self.active_monitors.first() {
                            self.toast(&format!("{} {}", tr("모니터", "Monitor"), idx + 1));
                        }
                    }
                    Err(ToggleZeroErr::NoMulti) => {
                        self.toast(tr(
                            "이 호스트는 여러 모니터 한 창 보기를 지원하지 않습니다",
                            "This host doesn't support viewing multiple monitors in one window",
                        ));
                        return;
                    }
                    Err(ToggleZeroErr::SingleMonitorOnly) => {
                        self.toast(tr("연결된 모니터가 한 대뿐입니다", "Only one monitor is connected"));
                        return;
                    }
                }
            }
            0x31..=0x39 => {
                let k = (vk - 0x31) as usize;
                let picked = {
                    let deduped = dedup_monitors(&self.monitors_info);
                    deduped.get(k).map(|m| (m.index, m.key_in(&self.monitors_info)))
                };
                if let Some((idx, key)) = picked {
                    self.apply_user_monitor_pref(MonitorPref::single(key), false);
                    self.toast(&format!("{} {}", tr("모니터", "Monitor"), idx + 1));
                } else if self.monitors_info.is_empty() && k < self.monitors {
                    self.cfg.monitor = k as i32;
                    self.cfg.monitor_pref = None;
                    self.active_monitors = vec![k];
                    self.start_stream();
                    self.toast(&format!("{} {}", tr("모니터", "Monitor"), k + 1));
                } else {
                    return;
                }
            }
            _ => {}
        }
        config::save(&self.cfg);
        self.send_bar();
    }

    // ---------------- 설정 막대 ----------------
    /// 지금 막대에 나오는 항목들
    fn tools(&self) -> Vec<Tool> {
        let relay = self.host_relay == Some(false) && self.can_give() != CanGive::Hidden;
        TOOLS.into_iter().filter(|t| *t != Tool::Relay || relay).collect()
    }

    fn bar_items(&self) -> Vec<BarItem> {
        let codec = match self.cfg.codec.as_str() {
            "hevc" => "H.265",
            "av1" => "AV1",
            _ => "H.264",
        };
        self.tools()
            .iter()
            .map(|t| {
                let (label, on) = match t {
                    Tool::Monitor => (
                        if self.is_multi_active() {
                            if ko() {
                                format!("모니터 {}대 ▾", self.active_monitors.len())
                            } else {
                                format!("{} monitors ▾", self.active_monitors.len())
                            }
                        } else if let Some(&idx) = self.active_monitors.first() {
                            format!("{} {} ▾", tr("모니터", "Monitor"), idx + 1)
                        } else if self.cfg.monitor >= 0 {
                            format!("{} {} ▾", tr("모니터", "Monitor"), self.cfg.monitor + 1)
                        } else {
                            format!("{} ▾", tr("모니터", "Monitor"))
                        },
                        false,
                    ),
                    Tool::Fps => (
                        if self.cfg.fps == 0 {
                            format!("FPS {}({}) ▾", tr("자동", "auto "), self.refresh.clamp(30, 240))
                        } else {
                            format!("FPS {} ▾", self.cfg.fps)
                        },
                        false,
                    ),
                    Tool::Bitrate => (format!("{} {} Mbps ▾", tr("화질", "Quality"), self.cfg.bitrate), false),
                    Tool::Codec => (format!("{} {codec} ▾", tr("코덱", "Codec")), false),
                    Tool::SysKeys => (
                        if self.cfg.syskeys { tr("시스템 키: 원격", "Sys keys: remote") } else { tr("시스템 키: 이 기기", "Sys keys: local") }.into(),
                        self.cfg.syskeys,
                    ),
                    Tool::Mouse => (
                        if self.rel_mouse { tr("마우스: 게임", "Mouse: game") } else { tr("마우스: 데스크톱", "Mouse: desktop") }.into(),
                        self.rel_mouse,
                    ),
                    Tool::Keys => (tr("특수키 ▾", "Keys ▾").into(), false),
                    Tool::Sound => (
                        if self.cfg.audio { tr("소리: 켬", "Sound: on") } else { tr("소리: 끔", "Sound: off") }.into(),
                        self.cfg.audio,
                    ),
                    Tool::VSync => (
                        if self.cfg.vsync { tr("수직동기: 켬", "Vsync: on") } else { tr("수직동기: 끔", "Vsync: off") }.into(),
                        self.cfg.vsync,
                    ),
                    Tool::Stats => (tr("통계", "Stats").into(), self.cfg.stats),
                    Tool::Full => (
                        if self.fullscreen.is_some() { tr("전체화면 해제", "Exit full screen") } else { tr("전체화면", "Full screen") }.into(),
                        false,
                    ),
                    Tool::Relay => (tr("중계 설정 넘겨주기", "Hand over relay").into(), false),
                    Tool::Exit => (tr("연결 끊기", "Disconnect").into(), false),
                };
                BarItem { id: *t as usize, label, on, hover: self.bar_hover == Some(*t), danger: *t == Tool::Exit }
            })
            .collect()
    }

    /// 막대(열려 있으면)와 여닫는 단추를 그리기 스레드에 보낸다
    fn send_bar(&self) {
        let host = if self.host.is_empty() { tr("원격", "Remote").to_string() } else { self.host.clone() };
        let items = if self.bar_visible { self.bar_items() } else { Vec::new() };
        let _ = self.render.send(Msg::Toolbar(Some(Bar {
            host,
            items,
            open: self.bar_visible,
            handle_hover: self.handle_hover,
        })));
    }

    fn set_bar(&mut self, on: bool) {
        if on == self.bar_visible {
            return;
        }
        self.bar_visible = on;
        self.bar_hover = None;
        self.send_bar();
    }

    /// 마우스가 창 밖으로 나가면 WM_MOUSELEAVE를 받게 한다 (마우스가 창 위에 있을 때만 — 아니면 바로 와 버림)
    fn track_leave(&self) {
        unsafe {
            let mut p = POINT::default();
            if GetCursorPos(&mut p).is_err() || WindowFromPoint(p) != self.hwnd {
                return;
            }
            let mut t = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut t);
        }
    }

    fn in_rect(r: [f32; 4], x: i32, y: i32) -> bool {
        let (x, y) = (x as f32, y as f32);
        r[3] > 0.0 && x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]
    }

    fn in_handle(&self, x: i32, y: i32) -> bool {
        Self::in_rect(self.layout.lock().unwrap().handle, x, y)
    }

    /// 설정 단추나 (열려 있는) 막대 위인지 — 그 위의 마우스는 원격으로 보내지 않는다
    fn in_ui(&self, x: i32, y: i32) -> bool {
        let on_card = self.in_wake(x, y) || self.in_notice(x, y).is_some();
        let lay = self.layout.lock().unwrap();
        on_card || Self::in_rect(lay.handle, x, y) || (self.bar_visible && Self::in_rect(lay.bar, x, y))
    }

    /// 마우스 이동 때 단추·막대 항목 강조. 단추나 막대 위면 true (원격으로 보내지 않음).
    fn bar_mouse(&mut self, x: i32, y: i32) -> bool {
        let lay = self.layout.lock().unwrap().clone();
        let on_handle = Self::in_rect(lay.handle, x, y);
        let on_bar = self.bar_visible && Self::in_rect(lay.bar, x, y);
        let hover = if on_bar { tool_at(&lay, x, y).map(|t| t.0) } else { None };
        if hover != self.bar_hover || on_handle != self.handle_hover {
            self.bar_hover = hover;
            self.handle_hover = on_handle;
            self.send_bar();
            if on_handle || on_bar {
                self.track_leave(); // 그대로 창 밖으로 나가면 강조를 지우려고
            }
        }
        let on_wake = self.in_wake(x, y);
        if on_wake != self.wake.hover {
            self.wake.hover = on_wake;
            self.send_wake();
            if on_wake {
                self.track_leave();
            }
        }
        let on_notice = self.in_notice(x, y);
        if on_notice.flatten() != self.notices.hover {
            self.notices.hover = on_notice.flatten();
            self.send_notice();
            self.track_leave();
        }
        on_handle || on_bar || on_wake || on_notice.is_some()
    }

    fn bar_click(&mut self, x: i32, y: i32) {
        let Some((tool, rect)) = tool_at(&self.layout.lock().unwrap(), x, y) else { return };
        match tool {
            Tool::Monitor => {
                let pref = self.effective_pref();
                let items = build_monitor_menu(
                    &pref,
                    &self.active_monitors,
                    &self.monitors_info,
                    self.cfg.monitor,
                    self.host_multi,
                    crate::lang::current(),
                );
                // 메뉴가 떠 있는 동안 목록이 바뀔 수 있다 → 고른 모니터는 번호가 아니라 식별자로 찾는다
                let keys: Vec<String> =
                    dedup_monitors(&self.monitors_info).iter().map(|m| m.key_in(&self.monitors_info)).collect();
                let Some(id) = self.popup(rect, &items) else {
                    self.send_bar();
                    return;
                };
                if id == CMD_MON_PRIMARY {
                    self.apply_user_monitor_pref(MonitorPref::follow_primary(), true);
                } else if id == CMD_MON_ALL {
                    self.apply_user_monitor_pref(MonitorPref::all_in_one(), true);
                } else if id >= CMD_MON_PICK_BASE {
                    let k = (id - CMD_MON_PICK_BASE) as usize;
                    let target = keys.get(k).and_then(|key| index_of_key(&self.monitors_info, key));
                    let Some(target_idx) = target else {
                        self.send_bar();
                        return;
                    };
                    let Some(next) = toggle_subset_monitor(&self.active_monitors, target_idx, &self.monitors_info) else {
                        self.send_bar();
                        return;
                    };
                    self.apply_user_monitor_pref(next, true);
                } else if id >= CMD_MON_SINGLE_BASE {
                    let k = (id - CMD_MON_SINGLE_BASE) as usize;
                    let Some(key) = keys.get(k).filter(|key| index_of_key(&self.monitors_info, key).is_some()) else {
                        self.send_bar();
                        return;
                    };
                    self.apply_user_monitor_pref(MonitorPref::single(key), false);
                }
            }
            Tool::Fps => {
                let auto = self.refresh.clamp(30, 240);
                let auto_label = if ko() { format!("자동 (이 화면 {auto}Hz)") } else { format!("Auto (this display, {auto} Hz)") };
                let mut items = vec![(1000u32, auto_label, self.cfg.fps == 0, true)];
                for f in [30u32, 60, 120, 144, 165, 240] {
                    items.push((1000 + f, format!("{f} fps"), self.cfg.fps == f, true));
                }
                if let Some(id) = self.popup(rect, &items) {
                    self.cfg.fps = id - 1000;
                    self.start_stream();
                }
            }
            Tool::Bitrate => {
                let items: Vec<_> =
                    BITRATES.iter().map(|&b| (1000 + b, format!("{b} Mbps"), self.cfg.bitrate == b, true)).collect();
                if let Some(id) = self.popup(rect, &items) {
                    self.cfg.bitrate = id - 1000;
                    self.start_stream();
                }
            }
            Tool::Codec => {
                let items: Vec<_> = CODECS
                    .iter()
                    .enumerate()
                    .map(|(k, c)| {
                        let label = match *c {
                            "hevc" => "H.265 (HEVC)",
                            "av1" => "AV1",
                            _ => "H.264",
                        };
                        let label = if !self.host_has(c) {
                            format!("{label} — {}", tr("호스트가 지원 안 함", "not supported by the host"))
                        } else if !self.dec_ok[k] {
                            format!("{label} — {}", tr("이 PC에 디코더 없음 (Microsoft Store 확장)", "no decoder on this PC (Microsoft Store extension)"))
                        } else {
                            label.to_string()
                        };
                        (1000 + k as u32, label, self.cfg.codec == *c, self.codec_ok(c))
                    })
                    .collect();
                if let Some(id) = self.popup(rect, &items) {
                    self.cfg.codec = CODECS[(id - 1000) as usize].to_string();
                    self.start_stream();
                }
            }
            Tool::SysKeys => self.hotkey(0x4B),
            Tool::Mouse => {
                self.set_bar(false);
                self.hotkey(0x4D);
            }
            Tool::Keys => {
                let mut items: Vec<_> =
                    SPECIAL.iter().enumerate().map(|(k, (_, n, e))| (1000 + k as u32, tr(n, e).to_string(), false, true)).collect();
                items.push((0, String::new(), false, false));
                items.extend(self.cad.menu_entries(crate::lang::current()));
                if let Some(id) = self.popup(rect, &items) {
                    if id == CMD_CAD {
                        self.request_cad();
                    } else if let Some((keys, _, _)) = SPECIAL.get((id - 1000) as usize) {
                        if keys.is_empty() {
                            self.net.send(json!({"t": "lock"}));
                        } else {
                            self.net.send(json!({"t": "combo", "keys": keys}));
                        }
                    }
                }
            }
            Tool::Sound => self.toggle_audio(),
            Tool::VSync => self.hotkey(0x56),
            Tool::Stats => self.hotkey(0x53),
            Tool::Full => self.hotkey(0x46),
            // 누르면 한 번 더 묻는다. 넘겨줄 수 없는 접속이면 그 까닭만 보인다
            Tool::Relay => {
                match self.can_give() {
                    CanGive::Yes(_) => self.notices.ask_give(Instant::now()),
                    CanGive::No(why) if !self.notices.busy() => self.notices.not_given(why.into(), Instant::now()),
                    _ => {}
                }
                self.set_bar(false);
                self.send_notice();
            }
            Tool::Exit => unsafe {
                let _ = DestroyWindow(self.hwnd);
                return;
            },
        }
        config::save(&self.cfg);
        self.send_bar();
    }

    /// 항목 아래에 Windows 메뉴를 띄우고 고른 id를 돌려준다. (id, 이름, 체크, 사용 가능)
    fn popup(&mut self, rect: [f32; 4], items: &[(u32, String, bool, bool)]) -> Option<u32> {
        self.in_popup = true;
        let r = self.popup_inner(rect, items);
        self.in_popup = false;
        // 메뉴를 닫은 뒤: 마우스가 창 밖이면 강조를 지우고, 안이면 다시 나가는 것을 지켜본다
        unsafe {
            let mut p = POINT::default();
            if GetCursorPos(&mut p).is_ok() && WindowFromPoint(p) != self.hwnd {
                self.bar_hover = None;
                self.handle_hover = false;
            } else {
                self.track_leave();
            }
        }
        r
    }

    fn popup_inner(&self, rect: [f32; 4], items: &[(u32, String, bool, bool)]) -> Option<u32> {
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            for (id, name, checked, enabled) in items {
                if *id == 0 && name.is_empty() {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                    continue;
                }
                let mut f = MF_STRING;
                if *checked {
                    f |= MF_CHECKED;
                }
                if !*enabled {
                    f |= MF_GRAYED;
                }
                let _ = AppendMenuW(menu, f, *id as usize, &HSTRING::from(name.as_str()));
            }
            let mut p = POINT { x: rect[0] as i32, y: rect[3] as i32 + 4 };
            let _ = ClientToScreen(self.hwnd, &mut p);
            let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0, p.x, p.y,
                                       self.hwnd, None);
            let _ = DestroyMenu(menu);
            if cmd.0 > 0 { Some(cmd.0 as u32) } else { None }
        }
    }

    fn toggle_audio(&mut self) {
        self.cfg.audio = !self.cfg.audio;
        if self.cfg.audio && self.audio.is_none() {
            match Audio::new() {
                Ok(a) => {
                    *self.sink_slot.lock().unwrap() = Some(a.sink.clone());
                    self.sink = Some(a.sink.clone());
                    self.audio = Some(a);
                }
                Err(e) => {
                    self.toast(&format!("{}: {e}", tr("소리 장치를 열지 못했습니다", "Couldn't open the sound device")));
                    self.cfg.audio = false;
                }
            }
        }
        if self.streaming {
            self.start_stream();
        }
        self.toast(if self.cfg.audio { tr("소리: 켬", "Sound: on") } else { tr("소리: 끔", "Sound: off") });
    }

    fn apply_syskeys(&self) {
        hook::set_enabled(self.streaming && self.cfg.syskeys);
    }

    fn release_all(&mut self) {
        self.buttons.clear();
        self.swallowed.clear();
        if self.streaming {
            self.net.send(json!({"t": "rel"}));
        }
    }

    // ---------------- 마우스 ----------------
    fn client_size(&self) -> (f32, f32) {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
        }
        ((r.right - r.left) as f32, (r.bottom - r.top) as f32)
    }

    /// 창 좌표 → 영상 안의 0~1 좌표 (clamp=false면 영상 밖일 때 None)
    fn norm(&self, x: i32, y: i32, clamp: bool) -> Option<(f32, f32)> {
        let (ow, oh) = self.client_size();
        norm_point(self.video.0, self.video.1, ow, oh, x, y, clamp)
    }

    fn mouse_move(&mut self, x: i32, y: i32, force: bool) {
        if !self.streaming {
            return;
        }
        if self.is_multi_active() {
            let lay = self.current_layout();
            if let Some(hit) = resolve_multi_mouse(&lay, x, y, !self.buttons.is_empty(), force) {
                if self.last_mouse_mon != Some(hit.monitor) {
                    self.last_mouse_mon = Some(hit.monitor);
                    if let Some(&(id, vis)) = self.cur_by_mon.get(&hit.monitor) {
                        self.cur_id = id;
                        self.cur_visible = vis;
                        self.refresh_cursor();
                    }
                }
                self.net.send(json!({"t": "mm", "m": hit.monitor, "x": hit.x, "y": hit.y}));
            }
            return;
        }
        let p = if self.buttons.is_empty() && !force { self.norm(x, y, false) } else { self.norm(x, y, true) };
        if let Some((nx, ny)) = p {
            self.net.send(json!({"t": "mm", "x": nx, "y": ny}));
        }
    }

    fn button(&mut self, b: i32, down: bool, x: i32, y: i32) {
        if !self.streaming {
            return;
        }
        unsafe {
            if down {
                if !self.rel_mouse {
                    if self.is_multi_active() {
                        let hit = self.current_layout().hit_test(x as f32, y as f32, false);
                        if !can_press_monitor(
                            hit,
                            |m| self.video_of(m).is_some_and(|v| v.w > 0 && v.h > 0),
                            |m| self.mon_off.contains(&m),
                        ) {
                            return; // 바깥 검은 여백이나 영상이 없거나 멈춘 칸 클릭은 무시
                        }
                    } else if self.norm(x, y, false).is_none() {
                        return; // 검은 여백 클릭은 무시
                    }
                    self.mouse_move(x, y, true);
                }
                if self.buttons.is_empty() {
                    SetCapture(self.hwnd);
                }
                self.buttons.insert(b);
                self.net.send(json!({"t": "md", "b": b}));
            } else if self.buttons.remove(&b) {
                if !self.rel_mouse {
                    self.mouse_move(x, y, true);
                }
                self.net.send(json!({"t": "mu", "b": b}));
                if self.buttons.is_empty() {
                    let _ = ReleaseCapture();
                }
            }
        }
    }

    fn set_raw_mouse(&mut self, on: bool) {
        unsafe {
            let dev = RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: if on { RAWINPUTDEVICE_FLAGS(0) } else { RIDEV_REMOVE },
                hwndTarget: if on { self.hwnd } else { HWND::default() },
            };
            let _ = RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        }
        self.clip_cursor(on);
        self.apply_cursor();
    }

    fn clip_cursor(&self, on: bool) {
        unsafe {
            if on {
                let mut r = RECT::default();
                let _ = GetClientRect(self.hwnd, &mut r);
                let mut tl = POINT { x: r.left, y: r.top };
                let mut br = POINT { x: r.right, y: r.bottom };
                let _ = ClientToScreen(self.hwnd, &mut tl);
                let _ = ClientToScreen(self.hwnd, &mut br);
                let rr = RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y };
                let _ = ClipCursor(Some(&rr));
            } else {
                let _ = ClipCursor(None);
            }
        }
    }

    fn raw_input(&mut self, lp: LPARAM) {
        if !self.rel_mouse || !self.streaming {
            return;
        }
        unsafe {
            let mut raw = RAWINPUT::default();
            let mut size = std::mem::size_of::<RAWINPUT>() as u32;
            let n = GetRawInputData(HRAWINPUT(lp.0 as *mut _), RID_INPUT, Some(&mut raw as *mut _ as *mut _), &mut size,
                                    std::mem::size_of::<RAWINPUTHEADER>() as u32);
            if n == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE.0 {
                return;
            }
            let m = raw.data.mouse;
            if m.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0 && (m.lLastX != 0 || m.lLastY != 0) {
                self.net.send(json!({"t": "mr", "dx": m.lLastX, "dy": m.lLastY}));
            }
        }
    }

    // ---------------- 커서 모양 ----------------
    fn add_cursor(&mut self, m: &Value) {
        use base64::Engine;
        let id = m["id"].as_u64().unwrap_or(0);
        // 이 화면이 고해상도(150% 이상)면 2배 그림: 호스트가 선명한 2배(rgba2)를 보냈으면 그것, 없으면 1배를 두 배로 키운다
        // (그냥 1배를 쓰면 200% 노트북에서 커서가 이 기기 커서의 절반 크기로 보인다)
        let hi = self.dpi >= 1.5;
        let two = hi && m["rgba2"].is_string();
        let key = if two { "rgba2" } else { "rgba" };
        let k = if hi { 2 } else { 1 };
        let (w1, h1) = (m["w"].as_u64().unwrap_or(0) as i32, m["h"].as_u64().unwrap_or(0) as i32);
        let (w, h) = (w1 * k, h1 * k);
        let (hx, hy) = (m["hx"].as_u64().unwrap_or(0) as u32 * k as u32, m["hy"].as_u64().unwrap_or(0) as u32 * k as u32);
        let Ok(mut rgba) = base64::engine::general_purpose::STANDARD.decode(m[key].as_str().unwrap_or("")) else { return };
        if hi && !two && w1 > 0 && h1 > 0 && rgba.len() >= (w1 * h1 * 4) as usize {
            let (w1, h1) = (w1 as usize, h1 as usize);
            let mut big = vec![0u8; w1 * h1 * 16];
            for y in 0..h1 * 2 {
                for x in 0..w1 * 2 {
                    let s = ((y / 2) * w1 + x / 2) * 4;
                    let d = (y * w1 * 2 + x) * 4;
                    big[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
                }
            }
            rgba = big;
        }
        if w <= 0 || h <= 0 || rgba.len() < (w * h * 4) as usize {
            return;
        }
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else { return };
            let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
            for (d, s) in dst.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
            let mask = CreateBitmap(w, h, 1, 1, None);
            let ii = ICONINFO {
                fIcon: false.into(),
                xHotspot: hx.min(w as u32 - 1),
                yHotspot: hy.min(h as u32 - 1),
                hbmMask: mask,
                hbmColor: color,
            };
            if let Ok(icon) = CreateIconIndirect(&ii) {
                if let Some(old) = self.cursors.insert(id, HCURSOR(icon.0)) {
                    let _ = DestroyCursor(old);
                }
            }
            let _ = DeleteObject(color.into());
            let _ = DeleteObject(mask.into());
        }
        self.refresh_cursor();
    }

    fn apply_cursor(&self) {
        unsafe {
            if self.wake_view.is_some() {
                SetCursor(LoadCursorW(None, IDC_ARROW).ok());
            } else if self.rel_mouse || !self.cur_visible {
                SetCursor(None);
            } else if let Some(c) = self.cursors.get(&self.cur_id) {
                SetCursor(Some(*c));
            } else {
                SetCursor(LoadCursorW(None, IDC_ARROW).ok());
            }
        }
    }

    /// 마우스가 창 안에 있으면 바로 바꾼다 (아니면 다음 WM_SETCURSOR 때)
    fn refresh_cursor(&self) {
        unsafe {
            let mut p = POINT::default();
            if GetCursorPos(&mut p).is_ok() && WindowFromPoint(p) == self.hwnd {
                self.apply_cursor();
            }
        }
    }

    // ---------------- 클립보드 ----------------
    // 이 기기에서 복사한 것은 뷰어 창이 앞에 있으면 바로, 아니면 창으로 돌아올 때 원격으로 보낸다.
    // 원격에서 복사한 것은 호스트가 보내 주면 바로 이 기기 클립보드에 넣는다. 로그에는 글자 수만 남긴다.

    /// 이 기기 클립보드가 바뀜 (WM_CLIPBOARDUPDATE)
    fn on_local_clipboard(&mut self) {
        unsafe {
            if GetClipboardSequenceNumber() == self.clip_own_seq {
                return; // 원격에서 받은 것을 우리가 넣은 것
            }
        }
        // 시험 모드는 창을 숨기므로 앞에 있는 것으로 친다
        let active = unsafe { GetForegroundWindow() == self.hwnd } || self.test.is_some();
        if active {
            self.send_clip("이 기기에서 복사", true);
        } else {
            self.clip_pending = true;
        }
    }

    /// 이 기기 클립보드(파일 또는 글자)를 원격으로 보낸다. 마지막으로 주고받은 것과 같으면 보내지 않는다.
    /// fresh: 이 기기에서 새로 복사함 → 지난번과 같은 내용이어도 다시 보낸다 (지난번 전송이 실패했을 수도 있으므로)
    fn send_clip(&mut self, why: &str, fresh: bool) {
        self.clip_pending = false;
        if !self.streaming {
            return;
        }
        if let Some(files) = self.local_files() {
            if files == self.clip_last_files && !fresh {
                return;
            }
            log!("클립보드: 이 기기 → 원격 파일 {}개 보내기 시작 ({why})", files.len());
            self.clip_last_files = files.clone();
            self.clip_last.clear();
            self.clipf.submit(Job::Up(files));
            return;
        }
        let Some(t) = self.get_clipboard() else {
            if why != "Ctrl+V" {
                log!("클립보드: 글자나 파일이 아니어서 보내지 않음 ({why})");
            }
            return;
        };
        if t == self.clip_last && !fresh {
            return;
        }
        self.clipf.cancel(); // 하던 파일 전송은 이제 필요 없음
        self.clip_last_files.clear();
        let t: String = if t.chars().count() > 1_000_000 { t.chars().take(1_000_000).collect() } else { t };
        log!("클립보드: 이 기기 → 원격 {}자 ({why})", t.chars().count());
        self.net.send(json!({"t": "clip", "text": t}));
        self.clip_last = t;
    }

    /// 이 기기 클립보드의 파일 목록 (탐색기에서 복사한 것)
    fn local_files(&self) -> Option<Vec<std::path::PathBuf>> {
        unsafe {
            IsClipboardFormatAvailable(CF_HDROP.0 as u32).ok()?;
            self.open_clipboard().ok()?;
            let mut out = Vec::new();
            if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
                out = crate::clipfiles::read_hdrop(HDROP(h.0));
            }
            let _ = CloseClipboard();
            if out.is_empty() { None } else { Some(out) }
        }
    }

    /// 파일 목록을 '복사'로 이 기기 클립보드에 넣는다 (탐색기에서 붙여넣으면 복사됨)
    fn set_clipboard_files(&mut self, paths: &[std::path::PathBuf]) -> Result<()> {
        if self.test.is_some() && std::env::var_os("RD_TEST_NO_CLIPBOARD").is_some() {
            log!("시험: 받은 파일 {}개 (클립보드에는 넣지 않음)", paths.len());
            return Ok(());
        }
        unsafe {
            let hg = crate::clipfiles::make_hdrop(paths)?;
            // 'Preferred DropEffect' = 복사 (1)
            let he = GlobalAlloc(GMEM_MOVEABLE, 4)?;
            let pe = GlobalLock(he) as *mut u32;
            if !pe.is_null() {
                *pe = 1;
                let _ = GlobalUnlock(he);
            }
            if let Err(e) = self.open_clipboard() {
                let _ = GlobalFree(Some(hg));
                let _ = GlobalFree(Some(he));
                return Err(e);
            }
            let _ = EmptyClipboard();
            let r = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hg.0)));
            let fmt = RegisterClipboardFormatW(w!("Preferred DropEffect"));
            if r.is_err() || fmt == 0 || SetClipboardData(fmt, Some(HANDLE(he.0))).is_err() {
                let _ = GlobalFree(Some(he));
            }
            let _ = CloseClipboard();
            self.clip_own_seq = GetClipboardSequenceNumber();
            match r {
                Ok(_) => {
                    log!("클립보드: 받은 파일 {}개를 이 기기 클립보드에 넣음", paths.len());
                    Ok(())
                }
                Err(e) => {
                    let _ = GlobalFree(Some(hg));
                    Err(e)
                }
            }
        }
    }

    /// 다른 프로그램이 잠깐 클립보드를 열고 있을 수 있어서 몇 번 다시 시도한다
    fn open_clipboard(&self) -> Result<()> {
        let mut last = Ok(());
        for i in 0..10 {
            last = unsafe { OpenClipboard(Some(self.hwnd)) };
            if last.is_ok() {
                return Ok(());
            }
            if i < 9 {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        last
    }

    fn get_clipboard(&self) -> Option<String> {
        unsafe {
            if let Err(e) = self.open_clipboard() {
                log!("클립보드를 열지 못함: {e}");
                return None;
            }
            let mut out = None;
            if let Ok(h) = GetClipboardData(CF_UNICODETEXT.0 as u32) {
                let hg = HGLOBAL(h.0);
                let p = GlobalLock(hg) as *const u16;
                if !p.is_null() {
                    let mut n = 0;
                    while *p.add(n) != 0 {
                        n += 1;
                    }
                    out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                    let _ = GlobalUnlock(hg);
                }
            }
            let _ = CloseClipboard();
            out.filter(|s| !s.is_empty())
        }
    }

    fn set_clipboard(&mut self, text: &str) -> Result<()> {
        unsafe {
            let w: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let hg = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2)?;
            let p = GlobalLock(hg) as *mut u16;
            if p.is_null() {
                let _ = GlobalFree(Some(hg));
                return Err(Error::from_thread());
            }
            std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
            let _ = GlobalUnlock(hg);
            if let Err(e) = self.open_clipboard() {
                let _ = GlobalFree(Some(hg));
                return Err(e);
            }
            let _ = EmptyClipboard();
            let r = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hg.0)));
            let _ = CloseClipboard();
            self.clip_own_seq = GetClipboardSequenceNumber();
            match r {
                Ok(_) => Ok(()), // 이제 메모리는 클립보드 것
                Err(e) => {
                    let _ = GlobalFree(Some(hg));
                    Err(e)
                }
            }
        }
    }

    // ---------------- 전체화면 ----------------
    fn toggle_fullscreen(&mut self) {
        unsafe {
            if let Some((style, rect)) = self.fullscreen.take() {
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, style.0 as isize);
                let _ = SetWindowPos(self.hwnd, None, rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top,
                                     SWP_NOZORDER | SWP_FRAMECHANGED);
            } else {
                let style = WINDOW_STYLE(GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32);
                let mut rect = RECT::default();
                let _ = GetWindowRect(self.hwnd, &mut rect);
                let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                if GetMonitorInfoW(mon, &mut mi).as_bool() {
                    self.fullscreen = Some((style, rect));
                    SetWindowLongPtrW(self.hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
                    let r = mi.rcMonitor;
                    let _ = SetWindowPos(self.hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top,
                                         SWP_FRAMECHANGED);
                }
            }
        }
    }
}

/// 호스트 `input.rs`의 `left + (nx * (w - 1)).round()`와 짝이 맞는 창 좌표 → 0~1 변환
fn norm_point(vw: u32, vh: u32, ow: f32, oh: f32, x: i32, y: i32, clamp: bool) -> Option<(f32, f32)> {
    let (vw, vh) = (vw as f32, vh as f32);
    if vw <= 0.0 || vh <= 0.0 || ow <= 0.0 || oh <= 0.0 {
        return None;
    }
    let s = (ow / vw).min(oh / vh);
    let (dw, dh) = ((vw * s).round(), (vh * s).round());
    if dw <= 0.0 || dh <= 0.0 {
        return None;
    }
    let (dx, dy) = (((ow - dw) / 2.0).floor(), ((oh - dh) / 2.0).floor());
    let (fx, fy) = (x as f32, y as f32);
    if !clamp && !(fx >= dx && fx < dx + dw && fy >= dy && fy < dy + dh) {
        return None;
    }
    let nx = if dw <= 1.0 { 0.5 } else { ((fx - dx) / (dw - 1.0)).clamp(0.0, 1.0) };
    let ny = if dh <= 1.0 { 0.5 } else { ((fy - dy) / (dh - 1.0)).clamp(0.0, 1.0) };
    Some((nx, ny))
}

/// 디코더 설치 여부를 따로 스레드에서 확인한다 (COM·Media Foundation을 UI 스레드에서 켜지 않으려고)
fn probe_decoders() -> [bool; 3] {
    std::thread::spawn(|| unsafe {
        use windows::Win32::Media::MediaFoundation::{MFSTARTUP_NOSOCKET, MFShutdown, MFStartup};
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let _ = MFStartup(decode::MF_VERSION, MFSTARTUP_NOSOCKET);
        let r = [Codec::H264, Codec::Hevc, Codec::Av1].map(decode::installed);
        let _ = MFShutdown();
        r
    })
    .join()
    .unwrap_or([true, false, false])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::Lang;

    /// '중계 설정 넘겨주기'가 그려져 있는데 누르기 바로 앞에 목록에서 빠져도, 그 자리는 그린 것 그대로다
    #[test]
    fn a_press_goes_to_the_tool_that_was_drawn() {
        for (i, t) in TOOLS.iter().enumerate() {
            assert_eq!(*t as usize, i);
        }
        let draw = |tools: &[Tool]| {
            let at = |(i, t): (usize, &Tool)| (*t as usize, [i as f32 * 100.0, 10.0, i as f32 * 100.0 + 90.0, 40.0]);
            BarLayout { items: tools.iter().enumerate().map(at).collect(), ..Default::default() }
        };
        let with = draw(&TOOLS);
        assert_eq!(tool_at(&with, 1150, 20).unwrap().0, Tool::Relay);
        assert_eq!(tool_at(&with, 1250, 20), Some((Tool::Exit, [1200.0, 10.0, 1290.0, 40.0])));
        let without: Vec<Tool> = TOOLS.into_iter().filter(|t| *t != Tool::Relay).collect();
        assert_eq!(tool_at(&draw(&without), 1150, 20).unwrap().0, Tool::Exit);
        assert_eq!((tool_at(&with, 95, 20), tool_at(&with, 1150, 50)), (None, None));
    }

    #[test]
    fn cad_all_states_and_home_menu_entries() {
        let cases = [
            (json!({"cad": "ok", "cad_home": false}), CadStatus::Ok, true, false, "Ctrl+Alt+End", "Ctrl+Alt+End", None, None),
            (json!({"cad": "ok", "cad_home": true}), CadStatus::Ok, true, true, "Ctrl+Alt+End", "Ctrl+Alt+End", Some("Windows Home"), Some("Windows Home")),
            (json!({"cad": "unknown", "cad_home": false}), CadStatus::Unknown, true, false, "Ctrl+Alt+End", "Ctrl+Alt+End", None, None),
            (json!({"cad": "unknown", "cad_home": true}), CadStatus::Unknown, true, true, "Ctrl+Alt+End", "Ctrl+Alt+End", Some("Windows Home"), Some("Windows Home")),
            (json!({"cad": "future_v2", "cad_home": false}), CadStatus::Unknown, true, false, "Ctrl+Alt+End", "Ctrl+Alt+End", None, None),
            (json!({"cad": "off", "cad_home": false}), CadStatus::Off, true, false, "스위치 꺼짐", "turned off", Some("이 PC 호스팅 → 보안"), Some("Host this PC → Security")),
            (json!({"cad": "off", "cad_home": true}), CadStatus::Off, true, true, "스위치 꺼짐", "turned off", Some("Windows Home"), Some("Windows Home")),
            (json!({"cad": "no_policy", "cad_home": false}), CadStatus::NoPolicy, true, false, "보안 정책이 막음", "blocked by security policy", Some("이 PC 호스팅 → 보안"), Some("Host this PC → Security")),
            (json!({"cad": "no_policy", "cad_home": true}), CadStatus::NoPolicy, true, true, "보안 정책이 막음", "blocked by security policy", Some("Windows Home"), Some("Windows Home")),
            (json!({"cad": "no_service", "cad_home": false}), CadStatus::NoService, true, false, "설치하지 않은 호스트", "host not installed", None, None),
            (json!({"cad": "no_service", "cad_home": true}), CadStatus::NoService, true, true, "설치하지 않은 호스트", "host not installed", Some("Windows Home"), Some("Windows Home")),
            (json!({"cad": "no_dll", "cad_home": false}), CadStatus::NoDll, false, false, "sas.dll 없음", "sas.dll missing", None, None),
            (json!({}), CadStatus::Unsupported, false, false, "옛 버전 호스트라 지원 안 함", "older host", None, None),
        ];
        for (auth, want_status, want_enabled, want_home, ko_main, en_main, ko_sub, en_sub) in cases {
            let info = CadInfo::from_auth_ok(&auth);
            assert_eq!((info.status, info.home, info.can_send()), (want_status, want_home, want_enabled), "{auth}");

            let ko_entries = info.menu_entries(Lang::Ko);
            assert_eq!(ko_entries[0].0, CMD_CAD);
            assert_eq!(ko_entries[0].3, want_enabled);
            assert!(ko_entries[0].1.contains(ko_main), "{}", ko_entries[0].1);
            if want_status == CadStatus::Unknown && !want_home {
                assert_eq!(ko_entries.len(), 1, "{ko_entries:?}");
                assert!(!ko_entries[0].1.contains("—"), "{}", ko_entries[0].1);
            }
            if let Some(sub) = ko_sub {
                assert!(ko_entries.iter().skip(1).any(|e| !e.3 && e.1.contains(sub)), "{ko_entries:?}");
            }

            let en_entries = info.menu_entries(Lang::En);
            assert_eq!(en_entries[0].0, CMD_CAD);
            assert_eq!(en_entries[0].3, want_enabled);
            assert!(en_entries[0].1.contains(en_main), "{}", en_entries[0].1);
            if want_status == CadStatus::Unknown && !want_home {
                assert_eq!(en_entries.len(), 1, "{en_entries:?}");
                assert!(!en_entries[0].1.contains("—"), "{}", en_entries[0].1);
            }
            if let Some(sub) = en_sub {
                assert!(en_entries.iter().skip(1).any(|e| !e.3 && e.1.contains(sub)), "{en_entries:?}");
            }
        }
    }

    #[test]
    fn cad_status_and_result_update_state_and_message() {
        let mut info = CadInfo::from_auth_ok(&json!({"cad": "off", "cad_home": false}));
        assert!(info.can_send()); // off는 이유 표시만 하고 누를 수 있음
        info.apply_status(&json!({"t": "cad_status", "cad": "ok", "home": true}));
        assert_eq!((info.status, info.home, info.can_send()), (CadStatus::Ok, true, true));

        let msg = info.apply_result(
            &json!({"t": "cad_result", "ok": true, "cad": "ok", "home": true, "msg": "요청했습니다"}),
            Lang::Ko,
        );
        assert_eq!(msg, "요청했습니다");

        let fallback = info.apply_result(&json!({"t": "cad_result", "ok": true}), Lang::Ko);
        assert!(fallback.contains("요청했습니다") && !fallback.contains("성공"), "{fallback}");

        let denied = info.apply_result(
            &json!({"t": "cad_result", "ok": false, "cad": "no_policy", "home": false, "msg": "정책 차단"}),
            Lang::Ko,
        );
        assert_eq!(denied, "정책 차단");
        assert_eq!((info.status, info.home, info.can_send()), (CadStatus::NoPolicy, false, true));

        let nodll = info.apply_result(
            &json!({"t": "cad_result", "ok": false, "cad": "no_dll", "home": false, "msg": "DLL 없음"}),
            Lang::Ko,
        );
        assert_eq!(nodll, "DLL 없음");
        assert_eq!((info.status, info.can_send()), (CadStatus::NoDll, false));
    }

    #[test]
    fn cad_empty_msg_failure_uses_generic_fallback() {
        for cad in [json!("ok"), json!("unknown"), Value::Null] {
            let mut ko_info = CadInfo::from_auth_ok(&json!({"cad": "ok", "cad_home": false}));
            let payload = if cad.is_null() {
                json!({"t": "cad_result", "ok": false})
            } else {
                json!({"t": "cad_result", "ok": false, "cad": cad, "msg": ""})
            };
            let ko_msg = ko_info.apply_result(&payload, Lang::Ko);
            assert!(!ko_msg.is_empty() && !ko_msg.contains("옛 버전"), "{cad}: {ko_msg}");

            let mut en_info = CadInfo::from_auth_ok(&json!({"cad": "ok", "cad_home": false}));
            let en_msg = en_info.apply_result(&payload, Lang::En);
            assert!(!en_msg.is_empty() && !en_msg.contains("older host"), "{cad}: {en_msg}");
        }

        let mut off_info = CadInfo::from_auth_ok(&json!({"cad": "ok", "cad_home": false}));
        let off_msg = off_info.apply_result(&json!({"t": "cad_result", "ok": false, "cad": "off", "msg": ""}), Lang::Ko);
        assert!(off_msg.contains("꺼져 있습니다"), "{off_msg}");
    }

    #[test]
    fn cad_result_unknown_preserves_prior_hints_while_cad_status_updates() {
        for prior in ["off", "no_policy", "no_service"] {
            let mut info = CadInfo::from_auth_ok(&json!({"cad": prior, "cad_home": false}));
            let expected = info.status;
            let msg = info.apply_result(
                &json!({"t": "cad_result", "ok": false, "cad": "unknown", "reason": "error", "msg": "실패 안내"}),
                Lang::Ko,
            );
            assert_eq!(msg, "실패 안내");
            assert_eq!(info.status, expected);

            let fallback = info.apply_result(&json!({"t": "cad_result", "ok": false, "cad": "unknown", "msg": ""}), Lang::Ko);
            assert!(!fallback.is_empty() && !fallback.contains("옛 버전"), "{fallback}");
            assert_eq!(info.status, expected);
        }

        for prior in ["off", "no_policy"] {
            let mut info = CadInfo::from_auth_ok(&json!({"cad": prior, "cad_home": false}));
            info.apply_status(&json!({"t": "cad_status", "cad": "unknown"}));
            assert_eq!(info.status, CadStatus::Unknown);
        }
    }

    #[test]
    fn key_sequences_prevent_leaked_repeats_and_preserve_normal_repeat() {
        #[derive(Clone, Copy)]
        enum K { Ctrl, Alt, Shift, End, KKey, V, A }
        impl K {
            fn spec(self) -> (u32, u32, bool) {
                match self {
                    K::Ctrl => (VK_CONTROL.0 as u32, 0x1D, false),
                    K::Alt => (VK_MENU.0 as u32, 0x38, false),
                    K::Shift => (VK_SHIFT.0 as u32, 0x2A, false),
                    K::End => (VK_END.0 as u32, 0x4F, true),
                    K::KKey => (0x4B, 0x25, false),
                    K::V => (0x56, 0x2F, false),
                    K::A => (0x41, 0x1E, false),
                }
            }
        }

        fn run(seq: &[(K, bool, bool)], clip_busy: bool) -> (Vec<String>, HashSet<&'static str>) {
            let mut swallowed = HashSet::new();
            let mut held: HashSet<&'static str> = HashSet::new();
            let mut events = Vec::new();
            let (mut ctrl, mut alt, mut shift) = (false, false, false);
            for &(k, down, repeat) in seq {
                match k {
                    K::Ctrl => ctrl = down,
                    K::Alt => alt = down,
                    K::Shift => shift = down,
                    _ => {}
                }
                let (vk, scan, ext) = k.spec();
                let mut action = decide_key(
                    &mut swallowed,
                    KeyInput { vk, scan, ext, down, repeat, ctrl, alt, shift, win: false, syskeys: true, streaming: true },
                );
                if let KeyAction::PasteCheck(code) = action {
                    action = resolve_paste(&mut swallowed, vk, code, clip_busy);
                }
                match action {
                    KeyAction::Cad => events.push("cad".into()),
                    KeyAction::Hotkey(h) => events.push(format!("hotkey:{h:#x}")),
                    KeyAction::PasteBlocked => events.push("paste_blocked".into()),
                    KeyAction::Send { down: true, code } => {
                        held.insert(code);
                        events.push(format!("kd:{code}"));
                    }
                    KeyAction::Send { down: false, code } => {
                        held.remove(code);
                        events.push(format!("ku:{code}"));
                    }
                    KeyAction::Consume | KeyAction::PassToDefProc | KeyAction::PasteCheck(_) => {}
                }
            }
            (events, held)
        }

        // 1. Ctrl+Alt+End: Ctrl 먼저 떼기
        let (ev, held) = run(
            &[
                (K::Ctrl, true, false), (K::Alt, true, false), (K::End, true, false),
                (K::Ctrl, false, false), (K::End, true, true),
                (K::Alt, false, false), (K::End, true, true), (K::End, false, false),
            ],
            false,
        );
        assert_eq!(ev.iter().filter(|e| *e == "cad").count(), 1, "{ev:?}");
        assert!(ev.iter().all(|e| !e.ends_with(":End")), "{ev:?}");
        assert!(held.is_empty(), "{held:?}");

        // 2. Ctrl+Alt+End: Alt 먼저 떼기
        let (ev, held) = run(
            &[
                (K::Ctrl, true, false), (K::Alt, true, false), (K::End, true, false),
                (K::Alt, false, false), (K::End, true, true),
                (K::End, false, false), (K::Ctrl, false, false),
            ],
            false,
        );
        assert_eq!(ev.iter().filter(|e| *e == "cad").count(), 1, "{ev:?}");
        assert!(ev.iter().all(|e| !e.ends_with(":End")), "{ev:?}");
        assert!(held.is_empty(), "{held:?}");

        // 3. Ctrl+Alt+End: End 먼저 떼기 (반복 없음/있음)
        for with_repeat in [false, true] {
            let mut seq = vec![(K::Ctrl, true, false), (K::Alt, true, false), (K::End, true, false)];
            if with_repeat {
                seq.push((K::End, true, true));
            }
            seq.extend([(K::End, false, false), (K::Alt, false, false), (K::Ctrl, false, false)]);
            let (ev, held) = run(&seq, false);
            assert_eq!(ev.iter().filter(|e| *e == "cad").count(), 1, "{ev:?}");
            assert!(ev.iter().all(|e| !e.ends_with(":End")), "{ev:?}");
            assert!(held.is_empty(), "{held:?}");
        }

        // 4. Ctrl+Alt+Shift+K: 보조키 먼저 떼기
        let (ev, held) = run(
            &[
                (K::Ctrl, true, false), (K::Alt, true, false), (K::Shift, true, false), (K::KKey, true, false),
                (K::Shift, false, false), (K::Alt, false, false), (K::Ctrl, false, false),
                (K::KKey, true, true), (K::KKey, false, false),
            ],
            false,
        );
        assert_eq!(ev.iter().filter(|e| *e == "hotkey:0x4b").count(), 1, "{ev:?}");
        assert!(ev.iter().all(|e| !e.ends_with(":KeyK")), "{ev:?}");
        assert!(held.is_empty(), "{held:?}");

        // 5. 파일 보내는 중 Ctrl+V 길게 누르기
        let (ev, held) = run(
            &[
                (K::Ctrl, true, false), (K::V, true, false),
                (K::V, true, true), (K::Ctrl, false, false), (K::V, true, true), (K::V, false, false),
            ],
            true,
        );
        assert_eq!(ev.iter().filter(|e| *e == "paste_blocked").count(), 1, "{ev:?}");
        assert!(ev.iter().all(|e| !e.ends_with(":KeyV")), "{ev:?}");
        assert!(held.is_empty(), "{held:?}");

        // 6. 보통 키 A 길게 누르기: 반복이 그대로 원격에 간다
        let (ev, held) = run(
            &[(K::A, true, false), (K::A, true, true), (K::A, true, true), (K::A, false, false)],
            false,
        );
        assert_eq!(ev, vec!["kd:KeyA", "kd:KeyA", "kd:KeyA", "ku:KeyA"]);
        assert!(held.is_empty(), "{held:?}");

        // 7. 보통 Ctrl+V (파일 전송 없음) 길게 누르기: 반복이 그대로 원격에 간다
        let (ev, held) = run(
            &[(K::Ctrl, true, false), (K::V, true, false), (K::V, true, true), (K::V, false, false), (K::Ctrl, false, false)],
            false,
        );
        assert_eq!(ev, vec!["kd:ControlLeft", "kd:KeyV", "kd:KeyV", "ku:KeyV", "ku:ControlLeft"]);
        assert!(held.is_empty(), "{held:?}");
    }

    #[test]
    fn norm_point_hits_edges_and_matches_host_input() {
        let host_px = |size: u32, n: f32| ((n as f64).clamp(0.0, 1.0) * (size - 1) as f64).round() as i32;

        // 1:1 2560x1440: 모든 가로·세로 픽셀 어긋남 0
        for x in 0..2560 {
            let (nx, _) = norm_point(2560, 1440, 2560.0, 1440.0, x, 700, false).unwrap();
            assert_eq!(host_px(2560, nx), x);
        }
        for y in 0..1440 {
            let (_, ny) = norm_point(2560, 1440, 2560.0, 1440.0, 1280, y, false).unwrap();
            assert_eq!(host_px(1440, ny), y);
        }

        // 축소 2560x1440 → 1920x1080: 양 끝 픽셀이 0과 2559에 닿는다
        let (nl, nt) = norm_point(2560, 1440, 1920.0, 1080.0, 0, 0, false).unwrap();
        let (nr, nb) = norm_point(2560, 1440, 1920.0, 1080.0, 1919, 1079, false).unwrap();
        assert_eq!((host_px(2560, nl), host_px(1440, nt)), (0, 0));
        assert_eq!((host_px(2560, nr), host_px(1440, nb)), (2559, 1439));

        // 필러박스: video=1228x768, win=1366x768 (dx=69)
        assert_eq!(norm_point(1228, 768, 1366.0, 768.0, 68, 0, false), None);
        assert_eq!(norm_point(1228, 768, 1366.0, 768.0, 68, 0, true), Some((0.0, 0.0)));
        let (l, _) = norm_point(1228, 768, 1366.0, 768.0, 69, 0, false).unwrap();
        let (r, _) = norm_point(1228, 768, 1366.0, 768.0, 69 + 1227, 0, false).unwrap();
        assert_eq!((host_px(1920, l), host_px(1920, r)), (0, 1919));
        assert_eq!(norm_point(1228, 768, 1366.0, 768.0, 69 + 1228, 0, false), None);
        assert_eq!(norm_point(1228, 768, 1366.0, 768.0, 69 + 1228, 0, true), Some((1.0, 0.0)));

        // 폭·높이 1 이하
        assert_eq!(norm_point(1920, 1080, 1.0, 1.0, 0, 0, true), Some((0.5, 0.5)));
    }

    #[test]
    fn cad_hotkey_matches_ctrl_alt_end_only_without_conflict() {
        let end = VK_END.0 as u32;
        assert!(is_cad_hotkey(end, true, true, false, false));
        assert!(!is_cad_hotkey(end, true, true, true, false));
        assert!(!is_cad_hotkey(end, true, true, false, true));
        assert!(!is_cad_hotkey(end, true, false, false, false));
        assert!(!is_cad_hotkey(end, false, true, false, false));
        assert!(!is_cad_hotkey(end, false, false, false, false));
        assert!(!is_hotkey_vk(end));
    }

    fn mk_mon(index: usize, id: &str, name: &str, left: i32, top: i32, width: u32, height: u32, primary: bool) -> MonitorInfo {
        MonitorInfo { index, id: id.into(), name: name.into(), left, top, width, height, primary, scale: 1.0 }
    }

    #[test]
    fn start_message_shapes_single_multi_and_legacy_host() {
        let mons = vec![
            mk_mon(0, "id-a", r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
            mk_mon(1, "id-b", r"\\.\DISPLAY2", 2560, 0, 2560, 1440, false),
        ];

        // 1. 한 대만 보기: streams 없음, monitor/fit 그대로
        let (m1, s1) = build_start_message("h264", 60, 20, "pcm", (2560, 1440), true, &mons, &[0], -1);
        assert!(m1.get("streams").is_none());
        assert_eq!(m1["monitor"], 0);
        assert_eq!(m1["fit"], json!([2560, 1440]));
        assert_eq!(m1["fps"], 60);
        assert_eq!(m1["codec"], "h264");
        assert_eq!(s1, StartedStream::Single(0));

        // 2. 두 대 보기: streams에 fit_sizes 결과와 모니터의 id, 최상위 monitor/fit 없음
        let want_fits = layout::fit_sizes(&mons, &[0, 1], 2560, 1440);
        let (m2, s2) = build_start_message("hevc", 120, 35, "off", (2560, 1440), true, &mons, &[0, 1], -1);
        assert!(m2.get("monitor").is_none());
        assert!(m2.get("fit").is_none());
        assert_eq!(
            m2["streams"],
            json!([
                {"m": 0, "id": "id-a", "fit": [want_fits[0].1, want_fits[0].2]},
                {"m": 1, "id": "id-b", "fit": [want_fits[1].1, want_fits[1].2]},
            ])
        );
        assert_eq!(m2["fps"], 120);
        assert_eq!(m2["bitrate"], 35);
        assert_eq!(m2["codec"], "hevc");
        assert_eq!(m2["audio"], "off");
        let req = |m: usize, key: &str| StreamReq {
            m,
            key: key.into(),
            id: Some(key.into()),
            fit: (want_fits[m].1, want_fits[m].2),
        };
        assert_eq!(s2, StartedStream::Multi(vec![req(0, "id-a"), req(1, "id-b")]));

        // 3. 옛 호스트 (multi=false): AllInOne 저장값이어도 주 모니터 한 대만 요청하고 streams 없음
        let saved = MonitorPref::all_in_one();
        let active_old = resolve_active_monitors(&saved, &mons, false);
        assert_eq!(active_old, vec![0]);
        assert_eq!(saved.mode(), ViewMode::AllInOne);
        let (mold, sold) = build_start_message("h264", 60, 20, "pcm", (1920, 1080), false, &mons, &active_old, -1);
        assert!(mold.get("streams").is_none());
        assert_eq!(mold["monitor"], 0);
        assert_eq!(sold, StartedStream::Single(0));
    }

    #[test]
    fn swapped_monitor_order_is_a_different_request() {
        // 크기가 같은 두 대의 순서만 바뀌어도 (번호는 0, 1 그대로) 다시 요청해야 그림과 마우스가 제자리로 간다
        let start = |mons: &[MonitorInfo]| {
            let sel = resolve_active_monitors(&MonitorPref::all_in_one(), mons, true);
            build_start_message("h264", 60, 20, "off", (2560, 1440), true, mons, &sel, -1)
        };
        let ab = vec![
            mk_mon(0, "id-a", "D1", 0, 0, 2560, 1440, true),
            mk_mon(1, "id-b", "D2", 2560, 0, 2560, 1440, false),
        ];
        let ba = vec![
            mk_mon(0, "id-b", "D2", 2560, 0, 2560, 1440, false),
            mk_mon(1, "id-a", "D1", 0, 0, 2560, 1440, true),
        ];
        let ((m1, s1), (m2, s2)) = (start(&ab), start(&ba));
        assert_eq!(m1["streams"][0]["id"], "id-a");
        assert_eq!(m2["streams"][0]["id"], "id-b");
        assert_ne!(s1, s2);
        // 자리만 바뀐 것은 같은 요청 (호스트가 다시 시작할 까닭이 없다)
        let mut moved = ab.clone();
        moved[1].top = 200;
        let sel = [0usize, 1];
        let a = build_start_message("h264", 60, 20, "off", (0, 0), true, &ab, &sel, -1).1;
        assert_eq!(a, build_start_message("h264", 60, 20, "off", (0, 0), true, &moved, &sel, -1).1);

        // id가 없거나 겹치면 보내지 않지만, 장치 이름이 바뀐 것은 알아본다
        let noid = |n0: &str, n1: &str| {
            vec![mk_mon(0, "", n0, 0, 0, 2560, 1440, true), mk_mon(1, "", n1, 2560, 0, 2560, 1440, false)]
        };
        let ((m3, s3), (_, s4)) = (start(&noid("D1", "D2")), start(&noid("D2", "D1")));
        assert!(m3["streams"][0].get("id").is_none() && m3["streams"][1].get("id").is_none());
        assert_ne!(s3, s4);
        let mut dup = ab;
        dup[1].id = "id-a".into();
        assert!(start(&dup).0["streams"][0].get("id").is_none());
    }

    #[test]
    fn saved_multi_view_starts_from_the_last_list() {
        let seen = vec![
            mk_mon(0, "id-a", "D1", 0, 0, 2560, 1440, true),
            mk_mon(1, "id-b", "D2", 2560, 0, 1920, 1080, false),
            mk_mon(2, "id-c", "D3", 4480, 0, 1920, 1080, false),
        ];
        let all = MonitorPref::all_in_one();
        let pick = MonitorPref::subset(["id-a", "id-c"]);
        assert_eq!(known_monitors(&all, &seen, true), seen);
        assert_eq!(known_monitors(&pick, &seen, true), seen);
        // 여러 대가 아니거나, 옛 호스트거나, 아는 것이 없거나, 모자라면 전처럼 한 대로 시작
        assert!(known_monitors(&MonitorPref::single("id-b"), &seen, true).is_empty());
        assert!(known_monitors(&all, &seen, false).is_empty());
        assert!(known_monitors(&all, &[], true).is_empty());
        assert!(known_monitors(&all, &seen[..1], true).is_empty());
        assert!(known_monitors(&MonitorPref::subset(["id-c", "id-gone"]), &seen, true).is_empty());
        let future = MonitorPref::from_json(&json!({"mode": "future_grid", "selected": ["id-a", "id-b"]}));
        assert!(known_monitors(&future, &seen, true).is_empty());
        // 고른 모니터에 id가 없으면 다른 모니터를 부를 수 있으니 하지 않는다
        let mut noid = seen.clone();
        noid[2].id.clear();
        assert!(known_monitors(&all, &noid, true).is_empty());
        assert_eq!(known_monitors(&MonitorPref::subset(["id-a", "id-b"]), &noid, true).len(), 3);

        // 곧 오는 진짜 목록이 같으면 같은 요청(다시 시작하지 않음), 다르면 다른 요청
        let start = |mons: &[MonitorInfo]| {
            let sel = resolve_active_monitors(&all, mons, true);
            build_start_message("h264", 60, 20, "off", (2560, 1440), true, mons, &sel, -1).1
        };
        assert_eq!(start(&known_monitors(&all, &seen, true)), start(&seen));
        assert_ne!(start(&seen), start(&seen[..2]));
        assert_eq!(start(&seen[..1]), StartedStream::Single(0));
    }

    #[test]
    fn menu_choice_survives_a_list_change() {
        // 메뉴가 떠 있는 동안 순서가 바뀌거나 빠져도 고른 그 모니터를 찾는다
        let before = vec![
            mk_mon(0, "id-a", "D1", 0, 0, 1920, 1080, true),
            mk_mon(1, "id-b", "D2", 1920, 0, 1920, 1080, false),
        ];
        let key = before[1].key_in(&before);
        let after = vec![
            mk_mon(0, "id-b", "D2", 1920, 0, 1920, 1080, false),
            mk_mon(1, "id-a", "D1", 0, 0, 1920, 1080, true),
        ];
        assert_eq!(index_of_key(&before, &key), Some(1));
        assert_eq!(index_of_key(&after, &key), Some(0));
        assert_eq!(index_of_key(&after[1..], &key), None);
    }

    #[test]
    fn multi_mouse_drag_crosses_monitors_and_clamps_gaps() {
        // 가로+세로 어긋난 배치: 위아래에 빈틈이 생긴다
        let mons = vec![
            mk_mon(0, "id-a", r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
            mk_mon(1, "id-b", r"\\.\DISPLAY2", 2560, -240, 1080, 1920, false),
        ];
        let lay = render::compute_view_layout(&mons, &[0, 1], &[], 1920, 1080);
        let t0 = *lay.tile(0).unwrap();
        let t1 = *lay.tile(1).unwrap();

        // 모니터 0 안 클릭 → 모니터 1 안으로 끌기
        let mid0_x = ((t0.rect.left + t0.rect.right) * 0.5) as i32;
        let mid0_y = ((t0.rect.top + t0.rect.bottom) * 0.5) as i32;
        let mid1_x = ((t1.rect.left + t1.rect.right) * 0.5) as i32;
        let mid1_y = ((t1.rect.top + t1.rect.bottom) * 0.5) as i32;
        assert_eq!(resolve_multi_mouse(&lay, mid0_x, mid0_y, false, false).unwrap().monitor, 0);
        assert_eq!(resolve_multi_mouse(&lay, mid1_x, mid1_y, true, false).unwrap().monitor, 1);
        // 왼쪽으로 다시 끌면 모니터 0으로 복귀
        let edge0 = resolve_multi_mouse(&lay, t0.rect.right as i32 - 1, mid0_y, true, false).unwrap();
        assert_eq!(edge0.monitor, 0);
        assert!((edge0.x - 1.0).abs() < 1e-4);

        // 모니터 0 위쪽 빈틈(세로 모니터 높이와 맞추느라 생긴 내부 빈 공간)은 가장 가까운 모니터 끝으로 붙음
        if t0.rect.top > t1.rect.top + 4.0 {
            let gap_x = mid0_x;
            let gap_y = (t1.rect.top + 1.0) as i32;
            let g_hover = resolve_multi_mouse(&lay, gap_x, gap_y, false, false).unwrap();
            assert_eq!(g_hover.monitor, 0);
            assert_eq!(g_hover.y, 0.0);
            let g_drag = resolve_multi_mouse(&lay, gap_x, gap_y, true, false).unwrap();
            assert_eq!(g_drag.monitor, 0);
            assert_eq!(g_drag.y, 0.0);
        }

        // 바깥 검은 여백: 평소에는 무시, 끌기 중에는 가장 가까운 끝으로 붙임
        assert_eq!(resolve_multi_mouse(&lay, -20, mid0_y, false, false), None);
        let clamped = resolve_multi_mouse(&lay, -20, mid0_y, true, false).unwrap();
        assert_eq!((clamped.monitor, clamped.x), (0, 0.0));
    }

    #[test]
    fn monitor_unplug_and_replug_restore_saved_pref() {
        let m0 = mk_mon(0, "id-main", r"\\.\DISPLAY1", 0, 0, 2560, 1440, true);
        let m1 = mk_mon(1, "id-side", r"\\.\DISPLAY2", 2560, 0, 1920, 1080, false);
        let m2 = mk_mon(2, "id-top", r"\\.\DISPLAY3", 0, -1080, 1920, 1080, false);

        // 1. AllInOne: 보조 모니터를 뽑으면 주 모니터만, 다시 꽂으면 둘 다 복구
        let all = MonitorPref::all_in_one();
        assert_eq!(resolve_active_monitors(&all, &[m0.clone(), m1.clone()], true), vec![0, 1]);
        assert_eq!(resolve_active_monitors(&all, &[m0.clone()], true), vec![0]);
        assert_eq!(resolve_active_monitors(&all, &[m0.clone(), m1.clone()], true), vec![0, 1]);
        assert_eq!(all.mode(), ViewMode::AllInOne);

        // 2. Subset([side, top]): 둘 다 빠지면 주 모니터로 대체, 번호가 바뀌어 다시 꽂혀도 id로 복구
        let sub = MonitorPref::subset(["id-side", "id-top"]);
        assert_eq!(resolve_active_monitors(&sub, &[m0.clone(), m1.clone(), m2.clone()], true), vec![1, 2]);
        assert_eq!(resolve_active_monitors(&sub, &[m0.clone()], true), vec![0]);
        let m1_renum = mk_mon(5, "id-side", r"\\.\DISPLAY9", 2560, 0, 1920, 1080, false);
        let m2_renum = mk_mon(6, "id-top", r"\\.\DISPLAY8", 0, -1080, 1920, 1080, false);
        assert_eq!(resolve_active_monitors(&sub, &[m0, m1_renum, m2_renum], true), vec![5, 6]);
        assert_eq!(sub.selected(), &["id-side".to_string(), "id-top".to_string()]);
    }

    #[test]
    fn hotkey_zero_toggles_all_in_one_and_previous_single() {
        let mons = vec![
            mk_mon(0, "id-a", r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
            mk_mon(1, "id-b", r"\\.\DISPLAY2", 2560, 0, 1920, 1080, false),
        ];

        // 키 판별 및 반복 차단
        assert!(is_hotkey_vk(0x30));
        let mut swallowed = HashSet::new();
        assert_eq!(
            decide_key(&mut swallowed, KeyInput { vk: 0x30, scan: 0x0B, ext: false, down: true, repeat: false, ctrl: true, alt: true, shift: true, win: false, syskeys: true, streaming: true }),
            KeyAction::Hotkey(0x30)
        );
        assert_eq!(
            decide_key(&mut swallowed, KeyInput { vk: 0x30, scan: 0x0B, ext: false, down: true, repeat: true, ctrl: true, alt: true, shift: true, win: false, syskeys: true, streaming: true }),
            KeyAction::Consume
        );
        assert_eq!(
            decide_key(&mut swallowed, KeyInput { vk: 0x30, scan: 0x0B, ext: false, down: false, repeat: false, ctrl: false, alt: false, shift: false, win: false, syskeys: true, streaming: true }),
            KeyAction::Consume
        );

        // 모니터 2번 → 전체 → 다시 모니터 2번
        let mut prev = None;
        let cur = MonitorPref::single("id-b");
        let to_all = toggle_hotkey_zero(&cur, &mut prev, &mons, true).unwrap();
        assert_eq!(to_all.mode(), ViewMode::AllInOne);
        assert_eq!(prev.as_ref().unwrap(), &cur);
        let back = toggle_hotkey_zero(&to_all, &mut prev, &mons, true).unwrap();
        assert_eq!(back, cur);

        // 옛 호스트 / 모니터 1대에서는 거절
        assert_eq!(toggle_hotkey_zero(&cur, &mut prev, &mons, false), Err(ToggleZeroErr::NoMulti));
        assert_eq!(toggle_hotkey_zero(&cur, &mut prev, &mons[..1], true), Err(ToggleZeroErr::SingleMonitorOnly));

        // 메뉴 구성과 골라서 보기 체크
        let m_old = build_monitor_menu(&cur, &[1], &mons, -1, false, Lang::Ko);
        assert!(m_old.iter().all(|e| e.0 != CMD_MON_ALL && e.0 < CMD_MON_PICK_BASE));

        let m_two = build_monitor_menu(&to_all, &[0, 1], &mons, -1, true, Lang::Ko);
        assert!(m_two.iter().any(|e| e.0 == CMD_MON_ALL && e.2));
        assert!(m_two.iter().all(|e| e.0 < CMD_MON_PICK_BASE));

        let mons3 = vec![
            mk_mon(0, "id-a", r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mk_mon(1, "id-b", r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
            mk_mon(2, "id-c", r"\\.\DISPLAY3", 3840, 0, 1920, 1080, false),
        ];
        let m_three = build_monitor_menu(&to_all, &[0, 1, 2], &mons3, -1, true, Lang::En);
        assert_eq!(m_three.iter().filter(|e| e.0 >= CMD_MON_PICK_BASE).count(), 3);
        let sub = toggle_subset_monitor(&[0, 1, 2], 1, &mons3).unwrap();
        assert_eq!(sub.mode(), ViewMode::Subset);
        assert_eq!(sub.selected(), &["id-a".to_string(), "id-c".to_string()]);
        let single_left = toggle_subset_monitor(&[0, 2], 2, &mons3).unwrap();
        assert_eq!(single_left.mode(), ViewMode::Single);
        assert_eq!(single_left.selected(), &["id-a".to_string()]);
        assert_eq!(toggle_subset_monitor(&[0], 0, &mons3), None);
    }

    #[test]
    fn press_ignored_on_missing_or_stopped_monitor_tile() {
        let mons = vec![
            mk_mon(0, "id-a", r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mk_mon(1, "id-b", r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
        ];
        let lay = render::compute_view_layout(&mons, &[0, 1], &[], 1920, 1080);
        let t0 = lay.tile(0).unwrap().rect;
        let t1 = lay.tile(1).unwrap().rect;
        let hit0 = lay.hit_test((t0.left + t0.right) * 0.5, (t0.top + t0.bottom) * 0.5, false);
        let hit1 = lay.hit_test((t1.left + t1.right) * 0.5, (t1.top + t1.bottom) * 0.5, false);

        // 준비된 칸만 누를 수 있고, 영상 없음·멈춤·여백은 무시
        assert!(can_press_monitor(hit0, |m| m == 0, |_| false));
        assert!(!can_press_monitor(hit1, |m| m == 0, |_| false));
        assert!(!can_press_monitor(hit0, |_| true, |m| m == 0));
        assert!(!can_press_monitor(None, |_| true, |_| false));

        // 다른 칸에서 끌기 시작해 멈춘 칸 위로 가는 이동은 그대로 이어진다
        let drag_x = ((t1.left + t1.right) * 0.5) as i32;
        let drag_y = ((t1.top + t1.bottom) * 0.5) as i32;
        assert_eq!(resolve_multi_mouse(&lay, drag_x, drag_y, true, false).unwrap().monitor, 1);
    }
}
