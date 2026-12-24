//! 다중 모니터 배치 계산 모듈 (순수 계산).
//!
//! - 원격 모니터의 실제 물리 배치(좌우·위아래·어긋난 높이·음수 좌표·이종 크기)와 비율을 유지한 채
//!   창 안에 각 모니터가 그려질 자리를 계산한다.
//! - 골라서 보기에서 빠진 모니터가 남긴 빈 세로·가로 띠는 자동으로 줄여 화면을 최대한 크게 쓴다.
//! - 호스트가 실제로 보낸 영상 크기와 타일이 1~2픽셀 차이면 `Layout::snap_to_video`로 영상 크기에 맞춰
//!   1:1로 또렷하게 그린다.
//! - 복제된 모니터(좌표와 크기가 완전히 같은 모니터)는 하나로 합쳐 중복 타일을 막는다.
//! - 마우스 좌표는 호스트(`host/src/input.rs`)의 `left + (nx * (w - 1)).round()`와 짝이 맞도록
//!   `(x - left) / (width - 1)`(폭 1 이하면 `0.5`, 결과는 `0.0..=1.0`)로 계산한다.
//! - 공유 경계에서 반올림 때문에 옆 모니터로 넘어가거나 빈틈이 생기지 않도록 정수 스냅과
//!   반열림(`[left, right) × [top, bottom)`) 기준의 결정적 히트 테스트를 사용한다.

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

/// 원격 모니터 한 대의 정보
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorInfo {
    /// 호스트가 알려 준 모니터 번호 (0부터)
    pub index: usize,
    /// 호스트가 장치 경로 등으로 만든 안정 식별자 (옛 호스트에는 없어 빈 문자열)
    pub id: String,
    /// 장치 이름 (예: `"\\\\.\\DISPLAY1"`). `id`가 없을 때 대신 쓰는 식별자
    pub name: String,
    /// 가상 데스크톱 물리 좌표 (음수 가능)
    pub left: i32,
    pub top: i32,
    /// 물리 화소 크기
    pub width: u32,
    pub height: u32,
    /// 주 모니터 여부
    pub primary: bool,
    /// DPI 배율 (예: 1.0, 1.25, 1.5, 2.0). 비유한이거나 0 이하이면 1.0으로 취급한다
    pub scale: f32,
}

impl MonitorInfo {
    /// 가상 데스크톱 기준 오른쪽 끝 좌표 (`i64`로 오버플로 방지)
    pub fn right(&self) -> i64 {
        self.left as i64 + self.width as i64
    }

    /// 가상 데스크톱 기준 아래쪽 끝 좌표 (`i64`로 오버플로 방지)
    pub fn bottom(&self) -> i64 {
        self.top as i64 + self.height as i64
    }

    /// 실제로 그릴 수 있는 유효한 크기인지
    pub fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0
    }

    /// 정규화된 DPI 배율 (0 이하·NaN·무한대는 1.0)
    pub fn normalized_scale(&self) -> f32 {
        if self.scale.is_finite() && self.scale > 0.0 { self.scale } else { 1.0 }
    }

    fn geom(&self) -> (i32, i32, u32, u32) {
        (self.left, self.top, self.width, self.height)
    }

    /// 영상 흐름이 어느 장치의 것인지 가리는 이름: `id`, 없으면 장치 이름.
    /// 호스트가 모니터를 알아보는 기준과 같다 (자리나 크기만 바뀐 것은 같은 모니터).
    pub fn stream_key(&self) -> &str {
        if self.id.trim().is_empty() { &self.name } else { &self.id }
    }

    fn rect_key(&self) -> String {
        format!("rect:{},{},{}x{}", self.left, self.top, self.width, self.height)
    }

    /// 번호가 바뀌어도 같은 모니터를 알아보기 위한 기본 식별자.
    /// `id`가 있으면 우선 사용하고, 없으면 `name`, 둘 다 비어 있으면 좌표·크기 문자열로 대신한다.
    pub fn stable_key(&self) -> String {
        let id = self.id.trim();
        if !id.is_empty() {
            return id.to_string();
        }
        let name = self.name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
        self.rect_key()
    }

    /// 모니터 목록 안에서 유일한 식별자.
    /// 복제가 아닌 서로 다른 모니터의 `stable_key()`가 겹치면 `@rect:좌표,크기`를 붙여 둘 다 고를 수 있게 한다.
    pub fn key_in(&self, monitors: &[MonitorInfo]) -> String {
        let base = self.stable_key();
        if self.id.trim().is_empty() && self.name.trim().is_empty() {
            return base;
        }
        let valid = dedup_valid_monitors(monitors);
        let dup_count = valid.iter().filter(|m| m.stable_key().eq_ignore_ascii_case(&base)).count();
        if dup_count > 1 {
            format!("{base}@{}", self.rect_key())
        } else {
            base
        }
    }

    /// 호스트 `monitors` 메시지의 항목 하나를 해석한다 (`id`는 없으면 `""`, `scale`은 없으면 `1.0`)
    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let index = obj.get("index").and_then(Value::as_u64)? as usize;
        let id = obj.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let left = obj.get("left").and_then(Value::as_i64).unwrap_or(0) as i32;
        let top = obj.get("top").and_then(Value::as_i64).unwrap_or(0) as i32;
        let width = obj.get("width").and_then(Value::as_i64).unwrap_or(0).max(0) as u32;
        let height = obj.get("height").and_then(Value::as_i64).unwrap_or(0).max(0) as u32;
        let primary = obj.get("primary").and_then(Value::as_bool).unwrap_or(false);
        let raw_scale = obj.get("scale").and_then(Value::as_f64).map(|s| s as f32).unwrap_or(1.0);
        let scale = if raw_scale.is_finite() && raw_scale > 0.0 { raw_scale } else { 1.0 };
        Some(Self { index, id, name, left, top, width, height, primary, scale })
    }

    /// `from_json`이 다시 읽을 수 있는 모양으로 (저장용)
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "index": self.index,
            "id": self.id,
            "name": self.name,
            "left": self.left,
            "top": self.top,
            "width": self.width,
            "height": self.height,
            "primary": self.primary,
        });
        if self.normalized_scale() != 1.0 {
            v["scale"] = json!(self.scale);
        }
        v
    }

    /// 호스트 `monitors` JSON 배열(또는 `{"list": [...]}` 객체)을 해석한다
    pub fn list_from_json(v: &Value) -> Vec<Self> {
        let arr = v.as_array().or_else(|| v.get("list").and_then(Value::as_array));
        match arr {
            Some(items) => items.iter().filter_map(Self::from_json).collect(),
            None => Vec::new(),
        }
    }
}

/// 모니터 목록을 설정 파일에 넣고 꺼낸다 (serde `with`). 모양이 다르거나 깨진 값은 빈 목록으로 읽어서,
/// 이 값 하나 때문에 설정 전체를 못 읽는 일이 없게 한다. 비정상 목록에 대비해 개수·문자열 길이·크기 한도를 둔다.
pub mod saved_list {
    use super::{Deserialize, Deserializer, MonitorInfo, Serialize, Serializer, Value};

    const MAX_MONITORS: usize = 16;
    const MAX_TEXT: usize = 64;

    fn clamp_one(mut m: MonitorInfo) -> MonitorInfo {
        if m.id.chars().count() > MAX_TEXT {
            m.id.clear();
        }
        if m.name.chars().count() > MAX_TEXT {
            m.name = m.name.chars().take(MAX_TEXT).collect();
        }
        m
    }

    pub fn is_empty(list: &[MonitorInfo]) -> bool {
        !list.iter().any(MonitorInfo::is_valid)
    }

    pub fn sanitize(list: &[MonitorInfo]) -> Vec<MonitorInfo> {
        list.iter().filter(|m| m.is_valid()).take(MAX_MONITORS).cloned().map(clamp_one).collect()
    }

    pub fn serialize<S: Serializer>(list: &[MonitorInfo], s: S) -> Result<S::Ok, S::Error> {
        sanitize(list).iter().map(MonitorInfo::to_json).collect::<Vec<_>>().serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<MonitorInfo>, D::Error> {
        let v = Value::deserialize(d)?;
        let arr = v.as_array().or_else(|| v.get("list").and_then(Value::as_array));
        Ok(match arr {
            Some(items) => items
                .iter()
                .filter_map(MonitorInfo::from_json)
                .filter(MonitorInfo::is_valid)
                .take(MAX_MONITORS)
                .map(clamp_one)
                .collect(),
            None => Vec::new(),
        })
    }
}

/// 유효한 모니터만 남기되, 좌표·크기가 완전히 같은 복제 모니터는 하나만 남긴다 (주 모니터 우선).
fn dedup_valid_monitors(monitors: &[MonitorInfo]) -> Vec<&MonitorInfo> {
    let mut out: Vec<&MonitorInfo> = Vec::new();
    let mut pos_by_geom: HashMap<(i32, i32, u32, u32), usize> = HashMap::new();
    for m in monitors {
        if !m.is_valid() {
            continue;
        }
        let g = m.geom();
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

/// 모니터 보기 방식
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// 하나만 보기 (`"single"`)
    #[default]
    Single,
    /// 한 창에 모두 보기 (`"all"`)
    AllInOne,
    /// 골라서 한 창에 보기 (`"pick"`)
    Subset,
    /// 모니터마다 창 따로 보기 (`"windows"`)
    PerWindow,
}

fn parse_known_mode(s: &str) -> Option<ViewMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "single" => Some(ViewMode::Single),
        "all" => Some(ViewMode::AllInOne),
        "pick" => Some(ViewMode::Subset),
        "windows" => Some(ViewMode::PerWindow),
        _ => None,
    }
}

impl ViewMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ViewMode::Single => "single",
            ViewMode::AllInOne => "all",
            ViewMode::Subset => "pick",
            ViewMode::PerWindow => "windows",
        }
    }

    /// 문자열을 보기 방식으로 바꾼다. 모르는 값이면 `ViewMode::Single`.
    pub fn parse(s: &str) -> Self {
        parse_known_mode(s).unwrap_or(ViewMode::Single)
    }
}

impl fmt::Display for ViewMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ViewMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ViewMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        Ok(v.as_str().map(ViewMode::parse).unwrap_or(ViewMode::Single))
    }
}

/// 컴퓨터마다 JSON으로 저장할 보기 설정.
/// - `reconcile` 결과는 화면에만 쓰고, 이 값은 사용자가 직접 고를 때만 바꾼다.
/// - 모르는 `mode` 문자열을 읽으면 화면에서는 `ViewMode::Single`처럼 다루되 `raw_mode`에 원래 글자를 보존해,
///   옛 버전이 다시 저장해도 새 버전의 값이 사라지지 않게 한다.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MonitorPref {
    mode: ViewMode,
    selected: Vec<String>,
    raw_mode: Option<String>,
}

impl Serialize for MonitorPref {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MonitorPref {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        Ok(Self::from_json(&v))
    }
}

fn clean_keys<I, S>(keys: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut out: Vec<String> = Vec::new();
    for raw in keys {
        let s: String = raw.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|k| k.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
    out
}

impl MonitorPref {
    /// 주 모니터 따라가기 (빈 선택)
    pub fn follow_primary() -> Self {
        Self::default()
    }

    pub fn single(key: impl Into<String>) -> Self {
        Self { mode: ViewMode::Single, selected: clean_keys([key]), raw_mode: None }
    }

    pub fn all_in_one() -> Self {
        Self { mode: ViewMode::AllInOne, selected: Vec::new(), raw_mode: None }
    }

    pub fn subset<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self { mode: ViewMode::Subset, selected: clean_keys(keys), raw_mode: None }
    }

    pub fn per_window<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self { mode: ViewMode::PerWindow, selected: clean_keys(keys), raw_mode: None }
    }

    pub fn mode(&self) -> ViewMode {
        self.mode
    }

    /// 모르는 보기 방식으로 읽었을 때 보존된 원래 모드 문자열
    pub fn raw_mode(&self) -> Option<&str> {
        self.raw_mode.as_deref()
    }

    pub fn selected(&self) -> &[String] {
        &self.selected
    }

    /// 여러 대를 보기로 저장한 설정인지 (모르는 보기 방식은 한 대로 다룬다)
    pub fn wants_multi(&self) -> bool {
        self.raw_mode.is_none() && self.mode != ViewMode::Single
    }

    /// 기존 `HostEntry.monitor` 값(`-1`이면 주 모니터 따라가기, `0` 이상이면 해당 번호)을 새 설정으로 변환한다
    pub fn from_legacy_index(monitor: i32, monitors: &[MonitorInfo]) -> Self {
        if monitor < 0 {
            return Self::follow_primary();
        }
        let valid = dedup_valid_monitors(monitors);
        let idx = monitor as usize;
        let chosen = valid
            .iter()
            .copied()
            .find(|m| m.index == idx)
            .or_else(|| valid.iter().copied().find(|m| m.primary))
            .or_else(|| valid.first().copied());
        match chosen {
            Some(m) => Self::single(m.key_in(monitors)),
            None => Self::follow_primary(),
        }
    }

    /// JSON 객체(`{"mode": ..., "selected": [...]}`)로 바꾼다.
    /// 모르는 모드를 읽었던 설정은 원래 `mode` 문자열과 `selected`를 그대로 돌려준다.
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.raw_mode.as_deref().unwrap_or(self.mode.as_str()),
            "selected": self.selected,
        })
    }

    /// JSON 값에서 되돌린다.
    /// 객체가 아니거나 `"mode"`가 없거나 문자열이 아니면 `follow_primary()`.
    /// `"mode"`가 모르는 비어 있지 않은 문자열이면 `mode`는 `Single`, 원래 값은 `raw_mode`에 보존한다.
    pub fn from_json(v: &Value) -> Self {
        let Some(obj) = v.as_object() else {
            return Self::default();
        };
        let Some(mode_raw) = obj.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::default();
        };
        let selected = obj
            .get("selected")
            .and_then(Value::as_array)
            .map(|arr| clean_keys(arr.iter().filter_map(Value::as_str)))
            .unwrap_or_default();
        match parse_known_mode(mode_raw) {
            Some(mode) => Self { mode, selected, raw_mode: None },
            None => Self { mode: ViewMode::Single, selected, raw_mode: Some(mode_raw.to_string()) },
        }
    }

    /// 화면에 실제로 표시할 모니터 번호(`MonitorInfo::index`) 목록을 계산한다.
    /// 저장된 `self`는 바꾸지 않는다 (모니터를 뽑았다 다시 꽂아도 원래 선택이 돌아온다).
    /// - 복제 모니터(같은 좌표·크기)는 하나만 남긴다 (주 모니터 우선).
    /// - 모르는 `raw_mode`는 화면에서만 주 모니터 1개로 표시한다.
    pub fn reconcile(&self, monitors: &[MonitorInfo]) -> Vec<usize> {
        let valid = dedup_valid_monitors(monitors);
        if valid.is_empty() {
            return Vec::new();
        }
        let primary = valid.iter().copied().find(|m| m.primary).unwrap_or(valid[0]);
        if self.raw_mode.is_some() {
            return vec![primary.index];
        }

        let rep_of = |m: &MonitorInfo| -> &MonitorInfo {
            let g = m.geom();
            valid.iter().copied().find(|v| v.geom() == g).unwrap_or(primary)
        };
        let key_map: Vec<(&MonitorInfo, String)> = monitors
            .iter()
            .filter(|m| m.is_valid())
            .map(|m| (m, m.key_in(monitors)))
            .collect();

        let mut matched: Vec<&MonitorInfo> = Vec::new();
        for key in &self.selected {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                continue;
            }
            // 1순위: 현재 목록 기준 유일 키(id 우선, 이름 중복 시 @rect 포함)
            let found = key_map
                .iter()
                .find(|(_, k)| k.eq_ignore_ascii_case(trimmed))
                .map(|(m, _)| rep_of(m))
                // 2순위: 중복 이름이 하나 빠진 뒤에도 @rect 꼬리표로 정확히 추적
                .or_else(|| {
                    let (base, rect_tail) = trimmed.split_once("@rect:")?;
                    let want_rect = format!("rect:{rect_tail}");
                    key_map
                        .iter()
                        .find(|(m, _)| {
                            m.stable_key().eq_ignore_ascii_case(base) && m.rect_key().eq_ignore_ascii_case(&want_rect)
                        })
                        .map(|(m, _)| rep_of(m))
                })
                // 3순위: 옛 name 저장값이 새 id 호스트에서도 이어지도록 id/name 직접 비교
                .or_else(|| {
                    key_map
                        .iter()
                        .find(|(m, _)| {
                            let rep = rep_of(m);
                            !matched.iter().any(|x| x.index == rep.index)
                                && ((!m.id.trim().is_empty() && m.id.trim().eq_ignore_ascii_case(trimmed))
                                    || (!m.name.trim().is_empty() && m.name.trim().eq_ignore_ascii_case(trimmed)))
                        })
                        .map(|(m, _)| rep_of(m))
                });
            if let Some(rep) = found {
                if !matched.iter().any(|x| x.index == rep.index) {
                    matched.push(rep);
                }
            }
        }

        match self.mode {
            ViewMode::Single => vec![matched.first().copied().unwrap_or(primary).index],
            ViewMode::AllInOne => valid.iter().map(|m| m.index).collect(),
            ViewMode::Subset => {
                if matched.is_empty() {
                    vec![primary.index]
                } else {
                    matched.iter().map(|m| m.index).collect()
                }
            }
            ViewMode::PerWindow => {
                if self.selected.is_empty() {
                    valid.iter().map(|m| m.index).collect()
                } else if matched.is_empty() {
                    vec![primary.index]
                } else {
                    matched.iter().map(|m| m.index).collect()
                }
            }
        }
    }
}

/// 창 안의 사각형 자리. 끝점(`right`, `bottom`)을 직접 저장해 `left + width != right` 오차를 막는다.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub fn width(&self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(&self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    /// 면적이 실제로 겹치는지 (경계만 맞닿은 것은 겹침이 아니다)
    pub fn overlaps(&self, other: &Rect) -> bool {
        self.left < other.right && other.left < self.right && self.top < other.bottom && other.top < self.bottom
    }

    /// 창 범위 `[0, win_w] × [0, win_h]` 안에 유한한 값으로 들어 있는지
    pub fn within(&self, win_w: u32, win_h: u32) -> bool {
        let (ow, oh) = (win_w as f32, win_h as f32);
        self.left.is_finite()
            && self.top.is_finite()
            && self.right.is_finite()
            && self.bottom.is_finite()
            && self.left >= 0.0
            && self.top >= 0.0
            && self.left <= self.right
            && self.top <= self.bottom
            && self.right <= ow
            && self.bottom <= oh
    }
}

/// 창 안에 놓인 모니터 한 대의 자리
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tile {
    /// 원격 모니터 번호 (`MonitorInfo::index`)
    pub monitor: usize,
    /// 창 안의 그리기 자리
    pub rect: Rect,
    /// 원격 원본 물리 크기
    pub src_width: u32,
    pub src_height: u32,
    /// 정규화된 원격 DPI 배율
    pub scale: f32,
}

/// 창 좌표가 가리키는 모니터와 그 모니터 안의 0.0~1.0 좌표
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitPoint {
    pub monitor: usize,
    pub x: f32,
    pub y: f32,
}

/// 호스트 `input.rs`의 `left + (nx * (w - 1)).round()`와 짝이 맞는 정규화 좌표
fn norm_axis(pos: f32, start: f32, size: f32) -> f32 {
    if size <= 1.0 { 0.5 } else { ((pos - start) / (size - 1.0)).clamp(0.0, 1.0) }
}

/// 한 창 안의 모니터 배치 결과
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub win_w: u32,
    pub win_h: u32,
    pub tiles: Vec<Tile>,
}

impl Layout {
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    pub fn tile(&self, monitor: usize) -> Option<&Tile> {
        self.tiles.iter().find(|t| t.monitor == monitor)
    }

    /// 실제로 받은 영상 크기 `(monitor, video_w, video_h)`가 타일과 각 축 2픽셀 이내로 다르면
    /// 영상 크기에 맞춰 1:1로 다시 정렬한다. 여러 모니터에서도 겹침이나 틈이 생기지 않으면 적용하고,
    /// 맞출 수 없는 극소·충돌 배치는 원본 배치를 그대로 돌려준다.
    pub fn snap_to_video(&self, video_sizes: &[(usize, u32, u32)]) -> Layout {
        if self.tiles.is_empty() || video_sizes.is_empty() {
            return self.clone();
        }
        let mut wants_x: Vec<Option<i32>> = Vec::with_capacity(self.tiles.len());
        let mut wants_y: Vec<Option<i32>> = Vec::with_capacity(self.tiles.len());
        let mut any_change = false;
        for t in &self.tiles {
            let (tw, th) = (t.rect.width(), t.rect.height());
            if let Some(&(_, vw, vh)) = video_sizes.iter().find(|(m, _, _)| *m == t.monitor) {
                let both_close = vw > 0
                    && vh > 0
                    && (tw - vw as f32).abs() <= 2.0
                    && (th - vh as f32).abs() <= 2.0;
                if both_close {
                    let (wx, wy) = (vw as i32, vh as i32);
                    if (wx as f32 - tw).abs() > 0.001 || (wy as f32 - th).abs() > 0.001 {
                        any_change = true;
                    }
                    wants_x.push(Some(wx));
                    wants_y.push(Some(wy));
                } else {
                    wants_x.push(None);
                    wants_y.push(None);
                }
            } else {
                wants_x.push(None);
                wants_y.push(None);
            }
        }
        if !any_change {
            return self.clone();
        }

        let spans_x: Vec<(f32, f32)> = self.tiles.iter().map(|t| (t.rect.left, t.rect.right)).collect();
        let spans_y: Vec<(f32, f32)> = self.tiles.iter().map(|t| (t.rect.top, t.rect.bottom)).collect();
        let Some(new_x) = snap_axis(&spans_x, &wants_x, self.win_w) else {
            return self.clone();
        };
        let Some(new_y) = snap_axis(&spans_y, &wants_y, self.win_h) else {
            return self.clone();
        };

        let tiles: Vec<Tile> = self
            .tiles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let (left, right) = new_x[i];
                let (top, bottom) = new_y[i];
                Tile { rect: Rect { left, top, right, bottom }, ..*t }
            })
            .collect();

        // 안전 검사: 창 안, 비어 있지 않음, 타일끼리 겹치지 않음
        for (i, a) in tiles.iter().enumerate() {
            if a.rect.is_empty() || !a.rect.within(self.win_w, self.win_h) {
                return self.clone();
            }
            for b in tiles.iter().skip(i + 1) {
                if a.rect.overlaps(&b.rect) {
                    return self.clone();
                }
            }
        }
        Layout { win_w: self.win_w, win_h: self.win_h, tiles }
    }

    /// 창 좌표 `(x, y)`를 어느 모니터의 어느 0~1 지점인지로 바꾼다.
    /// - `clamp == false`면 빈 여백·빈 틈은 `None`.
    /// - `clamp == true`면 가장 가까운 타일의 경계로 붙여서 돌려준다.
    /// - 공유 경계는 반열림 `[left, right) × [top, bottom)`을 기준으로 오른쪽·아래쪽 타일에 유일하게 속한다.
    pub fn hit_test(&self, x: f32, y: f32, clamp: bool) -> Option<HitPoint> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let non_empty = || self.tiles.iter().filter(|t| !t.rect.is_empty());

        if let Some(t) = non_empty().find(|t| x >= t.rect.left && x < t.rect.right && y >= t.rect.top && y < t.rect.bottom) {
            return Some(HitPoint {
                monitor: t.monitor,
                x: norm_axis(x, t.rect.left, t.rect.width()),
                y: norm_axis(y, t.rect.top, t.rect.height()),
            });
        }

        if !clamp {
            return None;
        }

        let mut best: Option<(&Tile, f64)> = None;
        for t in non_empty() {
            let cx = x.clamp(t.rect.left, (t.rect.right - 1.0).max(t.rect.left)) as f64;
            let cy = y.clamp(t.rect.top, (t.rect.bottom - 1.0).max(t.rect.top)) as f64;
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let d2 = dx * dx + dy * dy;
            if best.is_none_or(|(_, bd)| d2 < bd) {
                best = Some((t, d2));
            }
        }
        let (t, _) = best?;
        Some(HitPoint {
            monitor: t.monitor,
            x: norm_axis(x, t.rect.left, t.rect.width()),
            y: norm_axis(y, t.rect.top, t.rect.height()),
        })
    }

    /// 드래그 중 창 좌표 `(x, y)`를 특정 모니터 안에 고정해 0~1 좌표로 바꾼다
    pub fn hit_test_in_monitor(&self, monitor: usize, x: f32, y: f32) -> Option<HitPoint> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let t = self.tile(monitor)?;
        if t.rect.is_empty() {
            return None;
        }
        Some(HitPoint {
            monitor: t.monitor,
            x: norm_axis(x, t.rect.left, t.rect.width()),
            y: norm_axis(y, t.rect.top, t.rect.height()),
        })
    }

    /// 특정 모니터의 0~1 좌표를 창 좌표 `(x, y)`로 되돌린다 (`hit_test`의 역산)
    pub fn monitor_to_window(&self, monitor: usize, nx: f32, ny: f32) -> Option<(f32, f32)> {
        if !nx.is_finite() || !ny.is_finite() {
            return None;
        }
        let t = self.tile(monitor)?;
        if t.rect.is_empty() {
            return None;
        }
        let x = t.rect.left + nx.clamp(0.0, 1.0) * (t.rect.width() - 1.0).max(0.0);
        let y = t.rect.top + ny.clamp(0.0, 1.0) * (t.rect.height() - 1.0).max(0.0);
        Some((x, y))
    }
}

/// 한 축의 정수 격자 선을 유지한 채 영상 크기 목표에 맞게 각 구간 폭을 1~2px 조정한다.
fn snap_axis(spans: &[(f32, f32)], wants: &[Option<i32>], win_dim: u32) -> Option<Vec<(f32, f32)>> {
    let mut int_spans: Vec<(i32, i32)> = Vec::with_capacity(spans.len());
    let mut coords: Vec<i32> = Vec::with_capacity(spans.len() * 2);
    for &(s, e) in spans {
        if !s.is_finite() || !e.is_finite() || (s - s.round()).abs() > 1e-3 || (e - e.round()).abs() > 1e-3 {
            return None;
        }
        let (si, ei) = (s.round() as i32, e.round() as i32);
        if ei <= si {
            return None;
        }
        int_spans.push((si, ei));
        coords.push(si);
        coords.push(ei);
    }
    coords.sort_unstable();
    coords.dedup();
    if coords.len() < 2 {
        return None;
    }

    let orig_segs: Vec<i32> = coords.windows(2).map(|w| w[1] - w[0]).collect();
    let mut segs = orig_segs.clone();
    let mut locked = vec![false; segs.len()];

    let idx_of = |c: i32| coords.binary_search(&c).unwrap();
    let mut indexed: Vec<(usize, usize, Option<i32>)> = int_spans
        .iter()
        .zip(wants.iter().copied())
        .map(|(&(s, e), w)| (idx_of(s), idx_of(e), w))
        .collect();

    // 1단계: 단일 구간 타일 — 같은 구간에 모인 목표가 일치할 때만 바꾼다
    for s in 0..segs.len() {
        let mut target: Option<i32> = None;
        let mut conflict = false;
        for &(li, ri, w) in &indexed {
            if li == s && ri == s + 1 {
                if let Some(val) = w {
                    if val < 1 {
                        conflict = true;
                    } else if let Some(prev) = target {
                        if prev != val {
                            conflict = true;
                        }
                    } else {
                        target = Some(val);
                    }
                }
            }
        }
        if conflict {
            locked[s] = true;
        } else if let Some(val) = target {
            segs[s] = val;
            locked[s] = true;
        }
    }

    // 2단계: 여러 구간에 걸친 타일 — 짧은 span부터 잠기지 않은 구간에 1px씩 배분
    indexed.sort_by_key(|&(li, ri, _)| ri - li);
    for (li, ri, w) in indexed {
        if ri - li <= 1 {
            continue;
        }
        let Some(want) = w else { continue };
        let cur: i32 = segs[li..ri].iter().sum();
        let mut delta = want - cur;
        while delta != 0 {
            if delta > 0 {
                let pick = (li..ri).filter(|&s| !locked[s]).min_by_key(|&s| (segs[s], s));
                let Some(s) = pick else { break };
                segs[s] += 1;
                delta -= 1;
            } else {
                let pick = (li..ri)
                    .filter(|&s| !locked[s] && segs[s] > 1)
                    .max_by_key(|&s| (segs[s], std::cmp::Reverse(s)));
                let Some(s) = pick else { break };
                segs[s] -= 1;
                delta += 1;
            }
        }
        for s in li..ri {
            locked[s] = true;
        }
    }

    // 창 크기를 넘겼으면 늘렸던 구간부터 원래 폭 이하로 되돌린다
    let limit = win_dim as i32;
    while segs.iter().sum::<i32>() > limit {
        let pick = (0..segs.len()).filter(|&s| segs[s] > orig_segs[s]).max_by_key(|&s| segs[s] - orig_segs[s]);
        let Some(s) = pick else { return None };
        segs[s] -= 1;
    }

    let total: i32 = segs.iter().sum();
    let offset = ((limit - total) / 2).max(0);
    let mut pos = Vec::with_capacity(coords.len());
    pos.push(offset);
    for w in segs {
        pos.push(pos.last().unwrap() + w);
    }

    Some(int_spans.into_iter().map(|(s, e)| (pos[idx_of(s)] as f32, pos[idx_of(e)] as f32)).collect())
}

#[derive(Clone, Copy)]
struct VRect {
    pos: usize,
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
}

impl VRect {
    fn overlaps(&self, other: &VRect) -> bool {
        self.left < other.right && other.left < self.right && self.top < other.bottom && other.top < self.bottom
    }
}

/// 비정상 입력으로 가상 좌표끼리 겹치는 경우에만 오른쪽으로 밀어 겹침을 없앤다
fn resolve_virtual_overlaps(rects: &mut [VRect]) {
    let mut has_overlap = false;
    'outer: for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            if rects[i].overlaps(&rects[j]) {
                has_overlap = true;
                break 'outer;
            }
        }
    }
    if !has_overlap {
        return;
    }

    let mut order: Vec<usize> = (0..rects.len()).collect();
    order.sort_by_key(|&i| (rects[i].left, rects[i].top, rects[i].pos));

    let mut placed: Vec<usize> = Vec::with_capacity(rects.len());
    for idx in order {
        let width = rects[idx].right - rects[idx].left;
        loop {
            let mut push_to: Option<i64> = None;
            for &p in &placed {
                if rects[idx].overlaps(&rects[p]) {
                    let next = rects[p].right;
                    push_to = Some(push_to.map_or(next, |cur| cur.max(next)));
                }
            }
            match push_to {
                Some(new_left) => {
                    rects[idx].left = new_left;
                    rects[idx].right = new_left + width;
                }
                None => break,
            }
        }
        placed.push(idx);
    }
}

/// 한 축(X 또는 Y)에서 어떤 모니터도 덮지 않는 빈 띠를 제거한다.
fn collapse_axis(rects: &mut [VRect], horizontal: bool) {
    if rects.len() <= 1 {
        return;
    }
    let mut spans: Vec<(i64, i64)> = rects
        .iter()
        .map(|r| if horizontal { (r.left, r.right) } else { (r.top, r.bottom) })
        .collect();
    spans.sort_by_key(|&(s, e)| (s, e));

    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    if merged.len() <= 1 {
        return;
    }

    let mut cum = vec![0i64; merged.len()];
    for i in 1..merged.len() {
        cum[i] = cum[i - 1] + (merged[i].0 - merged[i - 1].1);
    }

    for r in rects.iter_mut() {
        let (start, end) = if horizontal { (r.left, r.right) } else { (r.top, r.bottom) };
        let band = merged.iter().position(|&(ms, me)| start >= ms && end <= me).unwrap_or(0);
        let shift = cum[band];
        if horizontal {
            r.left -= shift;
            r.right -= shift;
        } else {
            r.top -= shift;
            r.bottom -= shift;
        }
    }
}

/// 고른 모니터 번호(`MonitorInfo::index`)들을 주어진 창 크기 `(win_w, win_h)` 안에 배치한다.
/// 좌표·크기가 완전히 같은 복제 모니터가 함께 들어오면 하나만 남긴다 (주 모니터 우선).
pub fn layout_monitors(monitors: &[MonitorInfo], selected_indices: &[usize], win_w: u32, win_h: u32) -> Layout {
    if win_w == 0 || win_h == 0 {
        return Layout { win_w, win_h, tiles: Vec::new() };
    }

    let mut chosen: Vec<&MonitorInfo> = Vec::new();
    let mut pos_by_geom: HashMap<(i32, i32, u32, u32), usize> = HashMap::new();
    for &idx in selected_indices {
        let Some(m) = monitors.iter().find(|m| m.index == idx && m.is_valid()) else { continue };
        if chosen.iter().any(|c| c.index == m.index) {
            continue;
        }
        let g = m.geom();
        match pos_by_geom.get(&g).copied() {
            Some(pos) => {
                if m.primary && !chosen[pos].primary {
                    chosen[pos] = m;
                }
            }
            None => {
                pos_by_geom.insert(g, chosen.len());
                chosen.push(m);
            }
        }
    }
    if chosen.is_empty() {
        return Layout { win_w, win_h, tiles: Vec::new() };
    }

    // 1개일 때: 기존 render.rs / app.rs와 동일한 중앙 정렬 계산
    if chosen.len() == 1 {
        let m = chosen[0];
        let (ow, oh) = (win_w as f32, win_h as f32);
        let (vw, vh) = (m.width as f32, m.height as f32);
        let s = (ow / vw).min(oh / vh);
        let (dw, dh) = ((vw * s).round(), (vh * s).round());
        let rect = if dw >= 1.0 && dh >= 1.0 && dw <= ow && dh <= oh {
            let dx = ((ow - dw) / 2.0).floor();
            let dy = ((oh - dh) / 2.0).floor();
            Rect { left: dx, top: dy, right: dx + dw, bottom: dy + dh }
        } else {
            let dw = (vw * s).min(ow);
            let dh = (vh * s).min(oh);
            let dx = ((ow - dw) / 2.0).max(0.0);
            let dy = ((oh - dh) / 2.0).max(0.0);
            Rect { left: dx, top: dy, right: (dx + dw).min(ow), bottom: (dy + dh).min(oh) }
        };
        return Layout {
            win_w,
            win_h,
            tiles: vec![Tile {
                monitor: m.index,
                rect,
                src_width: m.width,
                src_height: m.height,
                scale: m.normalized_scale(),
            }],
        };
    }

    let mut vrects: Vec<VRect> = chosen
        .iter()
        .enumerate()
        .map(|(pos, m)| VRect {
            pos,
            left: m.left as i64,
            top: m.top as i64,
            right: m.right(),
            bottom: m.bottom(),
        })
        .collect();

    resolve_virtual_overlaps(&mut vrects);
    collapse_axis(&mut vrects, true);
    collapse_axis(&mut vrects, false);

    let x_min = vrects.iter().map(|r| r.left).min().unwrap();
    let x_max = vrects.iter().map(|r| r.right).max().unwrap();
    let y_min = vrects.iter().map(|r| r.top).min().unwrap();
    let y_max = vrects.iter().map(|r| r.bottom).max().unwrap();

    let bw = (x_max - x_min).max(1) as f64;
    let bh = (y_max - y_min).max(1) as f64;
    let ow = win_w as f64;
    let oh = win_h as f64;
    let s = (ow / bw).min(oh / bh);

    // 정수 픽셀 스냅으로 공유 경계에서 정확히 맞닿게(틈새 0, 겹침 0) 한다
    let total_w = (bw * s).round().min(ow);
    let total_h = (bh * s).round().min(oh);
    let ox_snap = ((ow - total_w) / 2.0).floor();
    let oy_snap = ((oh - total_h) / 2.0).floor();
    let snap_x = |x: i64| -> f32 {
        (ox_snap + (((x - x_min) as f64 / bw).clamp(0.0, 1.0) * total_w).round()).clamp(0.0, ow) as f32
    };
    let snap_y = |y: i64| -> f32 {
        (oy_snap + (((y - y_min) as f64 / bh).clamp(0.0, 1.0) * total_h).round()).clamp(0.0, oh) as f32
    };

    let snapped: Vec<Rect> = vrects
        .iter()
        .map(|r| Rect { left: snap_x(r.left), top: snap_y(r.top), right: snap_x(r.right), bottom: snap_y(r.bottom) })
        .collect();
    let snap_ok = snapped.iter().all(|r| !r.is_empty());

    let mapped: Vec<Rect> = if snap_ok {
        snapped
    } else {
        // 극소 창(1×1 등) 폴백
        let scaled_w = (bw * s).min(ow);
        let scaled_h = (bh * s).min(oh);
        let ox = ((ow - scaled_w) / 2.0).max(0.0);
        let oy = ((oh - scaled_h) / 2.0).max(0.0);
        let cont_x = |x: i64| -> f32 {
            ((ox + ((x - x_min) as f64 / bw).clamp(0.0, 1.0) * scaled_w) as f32).clamp(0.0, win_w as f32)
        };
        let cont_y = |y: i64| -> f32 {
            ((oy + ((y - y_min) as f64 / bh).clamp(0.0, 1.0) * scaled_h) as f32).clamp(0.0, win_h as f32)
        };
        vrects
            .iter()
            .map(|r| Rect { left: cont_x(r.left), top: cont_y(r.top), right: cont_x(r.right), bottom: cont_y(r.bottom) })
            .collect()
    };

    let tiles = vrects
        .iter()
        .zip(mapped)
        .map(|(vr, rect)| {
            let m = chosen[vr.pos];
            Tile { monitor: m.index, rect, src_width: m.width, src_height: m.height, scale: m.normalized_scale() }
        })
        .collect();

    Layout { win_w, win_h, tiles }
}

/// 전체 화면 크기 `(screen_w, screen_h)`에서 배치한 각 모니터 타일 크기 `(monitor, w, h)`를 돌려준다.
/// 호스트에 `fit`으로 그대로 보내면 호스트가 짝수 맞춤과 축소 여부를 정한다.
pub fn fit_sizes(monitors: &[MonitorInfo], selected_indices: &[usize], screen_w: u32, screen_h: u32) -> Vec<(usize, u32, u32)> {
    layout_monitors(monitors, selected_indices, screen_w, screen_h)
        .tiles
        .into_iter()
        .filter_map(|t| {
            let w = t.rect.width().round() as u32;
            let h = t.rect.height().round() as u32;
            (w > 0 && h > 0).then_some((t.monitor, w, h))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(index: usize, name: &str, left: i32, top: i32, width: u32, height: u32, primary: bool) -> MonitorInfo {
        MonitorInfo { index, id: String::new(), name: name.to_string(), left, top, width, height, primary, scale: 1.0 }
    }

    fn mon_id(index: usize, id: &str, name: &str, left: i32, top: i32, width: u32, height: u32, primary: bool) -> MonitorInfo {
        MonitorInfo { index, id: id.to_string(), name: name.to_string(), left, top, width, height, primary, scale: 1.0 }
    }

    fn mon_s(index: usize, name: &str, left: i32, top: i32, width: u32, height: u32, primary: bool, scale: f32) -> MonitorInfo {
        MonitorInfo { index, id: String::new(), name: name.to_string(), left, top, width, height, primary, scale }
    }

    /// 기존 viewer/src/render.rs::draw와 동일한 기준 뷰포트 계산
    fn legacy_rect(vw: u32, vh: u32, win_w: u32, win_h: u32) -> Rect {
        let (ow, oh) = (win_w as f32, win_h as f32);
        let (fw, fh) = (vw.max(1) as f32, vh.max(1) as f32);
        let s = (ow / fw).min(oh / fh);
        let (dw, dh) = ((fw * s).round(), (fh * s).round());
        let dx = ((ow - dw) / 2.0).floor();
        let dy = ((oh - dh) / 2.0).floor();
        Rect { left: dx, top: dy, right: dx + dw, bottom: dy + dh }
    }

    /// 호스트 stream.rs::Settings::out_size와 동일한 계산 (scale = 1.0)
    fn host_out_size(w: u32, h: u32, fit: (u32, u32)) -> (u32, u32) {
        let k = 1.0f64.min(fit.0 as f64 / w.max(1) as f64).min(fit.1 as f64 / h.max(1) as f64).clamp(0.25, 1.0);
        let even = |v: f64| ((v.round() as u32) / 2 * 2).max(16);
        (even(w as f64 * k), even(h as f64 * k))
    }

    /// 호스트 input.rs::Cmd::MoveAbs와 동일한 픽셀 변환
    fn host_abs_pixel(m: &MonitorInfo, nx: f32, ny: f32) -> (i32, i32) {
        let px = m.left + ((nx as f64).clamp(0.0, 1.0) * (m.width.saturating_sub(1)) as f64).round() as i32;
        let py = m.top + ((ny as f64).clamp(0.0, 1.0) * (m.height.saturating_sub(1)) as f64).round() as i32;
        (px, py)
    }

    fn host_videos(ms: &[MonitorInfo], sel: &[usize], win_w: u32, win_h: u32) -> Vec<(usize, u32, u32)> {
        fit_sizes(ms, sel, win_w, win_h)
            .into_iter()
            .map(|(idx, fw, fh)| {
                let m = ms.iter().find(|m| m.index == idx).unwrap();
                let (vw, vh) = host_out_size(m.width, m.height, (fw, fh));
                (idx, vw, vh)
            })
            .collect()
    }

    fn assert_layout_invariants(lay: &Layout) {
        for (i, a) in lay.tiles.iter().enumerate() {
            assert!(
                a.rect.within(lay.win_w, lay.win_h),
                "창 벗어남: win={}x{}, tile[{i}]={:?}",
                lay.win_w,
                lay.win_h,
                a.rect
            );
            for b in lay.tiles.iter().skip(i + 1) {
                assert_ne!(a.monitor, b.monitor, "중복 모니터: {}", a.monitor);
                assert!(
                    !a.rect.overlaps(&b.rect),
                    "타일 겹침: win={}x{}, a=({}:{:?}), b=({}:{:?})",
                    lay.win_w,
                    lay.win_h,
                    a.monitor,
                    a.rect,
                    b.monitor,
                    b.rect
                );
            }
        }
    }

    fn assert_close(a: f32, b: f32, eps: f32) {
        assert!((a - b).abs() <= eps, "expected {a} ≈ {b} (eps={eps})");
    }

    fn layout_pref(ms: &[MonitorInfo], pref: &MonitorPref, win_w: u32, win_h: u32) -> Layout {
        let sel = pref.reconcile(ms);
        layout_monitors(ms, &sel, win_w, win_h)
    }

    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn range_u32(&mut self, lo: u32, hi: u32) -> u32 {
            lo + (self.next_u64() as u32 % (hi - lo + 1))
        }
        fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
            let span = (hi as i64 - lo as i64 + 1) as u64;
            (lo as i64 + (self.next_u64() % span) as i64) as i32
        }
    }

    #[test]
    fn snap_to_video_90_cases_match_real_video_1_to_1() {
        let monitors = [
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
            (3440, 1440),
            (1920, 1200),
            (1080, 1920),
            (2560, 1600),
            (1680, 1050),
            (1280, 720),
        ];
        let windows = [
            (1366, 768),
            (1536, 864),
            (1440, 900),
            (1920, 1080),
            (1920, 1200),
            (2560, 1440),
            (2880, 1800),
            (1280, 720),
            (1280, 800),
            (3840, 2160),
        ];
        for (mw, mh) in monitors {
            let ms = [mon(0, r"\\.\DISPLAY1", 0, 0, mw, mh, true)];
            for (ww, wh) in windows {
                let (vw, vh) = host_out_size(mw, mh, (ww, wh));
                let lay = layout_monitors(&ms, &[0], ww, wh).snap_to_video(&[(0, vw, vh)]);
                assert_layout_invariants(&lay);
                let expected = legacy_rect(vw, vh, ww, wh);
                assert_eq!(lay.tiles[0].rect, expected, "mon={mw}x{mh} win={ww}x{wh} video={vw}x{vh}");
                if mw >= ww || mh >= wh {
                    assert_eq!(lay.tiles[0].rect.width() as u32, vw);
                    assert_eq!(lay.tiles[0].rect.height() as u32, vh);
                }
            }
        }
    }

    #[test]
    fn single_monitor_matches_existing_viewer_math() {
        let cases = [
            (1920, 1080, 1920, 1080),
            (1920, 1080, 1280, 720),
            (1920, 1080, 1280, 1024),
            (1920, 1080, 2560, 1080),
            (2560, 1440, 1920, 1080),
            (1366, 768, 1001, 500),
            (3440, 1440, 1600, 900),
            (1080, 1920, 1280, 800),
            (1920, 1080, 1920, 1079),
            (1920, 1080, 640, 360),
            (1280, 800, 1920, 1080),
            (3840, 2160, 1024, 768),
        ];
        for (vw, vh, ww, wh) in cases {
            let ms = [mon(0, r"\\.\DISPLAY1", 0, 0, vw, vh, true)];
            let lay = layout_pref(&ms, &MonitorPref::follow_primary(), ww, wh);
            assert_eq!(lay.tiles.len(), 1);
            assert_eq!(lay.tiles[0].rect, legacy_rect(vw, vh, ww, wh), "{vw}x{vh} in {ww}x{wh}");
            assert_layout_invariants(&lay);
        }
    }

    #[test]
    fn mouse_pixel_accuracy_and_cursor_roundtrip() {
        // 1:1 단일 2560x1440: 모든 가로·세로 픽셀 어긋남 0
        let m1 = [mon(0, r"\\.\DISPLAY1", 0, 0, 2560, 1440, true)];
        let lay1 = layout_monitors(&m1, &[0], 2560, 1440);
        for x in 0..2560 {
            let h = lay1.hit_test(x as f32, 700.0, false).unwrap();
            let (px, _) = host_abs_pixel(&m1[0], h.x, h.y);
            assert_eq!(px, x);
            let (wx, _) = lay1.monitor_to_window(0, h.x, h.y).unwrap();
            assert_close(wx, x as f32, 0.01);
        }
        for y in 0..1440 {
            let h = lay1.hit_test(1280.0, y as f32, false).unwrap();
            let (_, py) = host_abs_pixel(&m1[0], h.x, h.y);
            assert_eq!(py, y);
            let (_, wy) = lay1.monitor_to_window(0, h.x, h.y).unwrap();
            assert_close(wy, y as f32, 0.01);
        }

        // 1:1 두 대 2560x1440 (5120px): 어긋남 0, 잘못된 모니터 0
        let m2 = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
            mon(1, r"\\.\DISPLAY2", 2560, 0, 2560, 1440, false),
        ];
        let lay2 = layout_monitors(&m2, &[0, 1], 5120, 1440);
        for x in 0..5120 {
            let h = lay2.hit_test(x as f32, 500.0, false).unwrap();
            let want_mon = if x < 2560 { 0 } else { 1 };
            assert_eq!(h.monitor, want_mon);
            let (px, _) = host_abs_pixel(&m2[want_mon], h.x, h.y);
            assert_eq!(px, x);
            let (wx, _) = lay2.monitor_to_window(want_mon, h.x, h.y).unwrap();
            assert_close(wx, x as f32, 0.01);
        }

        // 축소 단일·두 대 및 확대 화면에서도 양 끝 픽셀(0, w-1)에 정확히 닿음
        for (ww, wh) in [(1920, 1080), (1366, 768), (1280, 720), (3840, 2160)] {
            let vids = host_videos(&m1, &[0], ww, wh);
            let lay = layout_monitors(&m1, &[0], ww, wh).snap_to_video(&vids);
            let r = lay.tiles[0].rect;
            let hl = lay.hit_test(r.left, r.top, false).unwrap();
            let hr = lay.hit_test(r.right - 1.0, r.bottom - 1.0, false).unwrap();
            assert_eq!(host_abs_pixel(&m1[0], hl.x, hl.y), (0, 0));
            assert_eq!(host_abs_pixel(&m1[0], hr.x, hr.y), (2559, 1439));
        }
        for (ww, wh) in [(1920, 1080), (1366, 768)] {
            let vids = host_videos(&m2, &[0, 1], ww, wh);
            let lay = layout_monitors(&m2, &[0, 1], ww, wh).snap_to_video(&vids);
            for (idx, m) in m2.iter().enumerate() {
                let r = lay.tile(idx).unwrap().rect;
                let hl = lay.hit_test(r.left, r.top, false).unwrap();
                let hr = lay.hit_test(r.right - 1.0, r.bottom - 1.0, false).unwrap();
                assert_eq!((hl.monitor, host_abs_pixel(m, hl.x, hl.y)), (idx, (m.left, m.top)));
                assert_eq!((hr.monitor, host_abs_pixel(m, hr.x, hr.y)), (idx, (m.left + 2559, m.top + 1439)));
                assert_eq!(lay.monitor_to_window(idx, 0.0, 0.0), Some((r.left, r.top)));
                assert_eq!(lay.monitor_to_window(idx, 1.0, 1.0), Some((r.right - 1.0, r.bottom - 1.0)));
            }
        }

        // 폭 1 이하 타일은 0.5 반환
        let tiny = layout_monitors(&m1, &[0], 1, 1);
        assert_eq!(tiny.hit_test(0.0, 0.0, true), Some(HitPoint { monitor: 0, x: 0.5, y: 0.5 }));
        assert_eq!(tiny.hit_test_in_monitor(0, 0.0, 0.0), Some(HitPoint { monitor: 0, x: 0.5, y: 0.5 }));
    }

    #[test]
    fn two_monitors_side_by_side() {
        let ms = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
            mon(1, r"\\.\DISPLAY2", 2560, 0, 2560, 1440, false),
        ];
        let lay = layout_pref(&ms, &MonitorPref::all_in_one(), 1920, 1080);
        assert_layout_invariants(&lay);
        assert_eq!(lay.tiles.len(), 2);
        let (t0, t1) = (lay.tile(0).unwrap(), lay.tile(1).unwrap());
        assert_eq!((t0.rect.left, t0.rect.right, t1.rect.left, t1.rect.right), (0.0, 960.0, 960.0, 1920.0));
        assert_eq!((t0.rect.top, t0.rect.bottom), (270.0, 810.0));
        assert_eq!(lay.hit_test(500.0, 100.0, false), None);
        assert_eq!(lay.hit_test(500.0, 900.0, false), None);

        // 1366x768, 1920x1080, 5120x1440: fit_sizes → 호스트 out_size → snap_to_video 후 1:1 및 빈틈 0
        for (ww, wh) in [(1366, 768), (1920, 1080), (5120, 1440)] {
            let vids = host_videos(&ms, &[0, 1], ww, wh);
            let snapped = layout_monitors(&ms, &[0, 1], ww, wh).snap_to_video(&vids);
            assert_layout_invariants(&snapped);
            for (idx, vw, vh) in vids {
                let r = snapped.tile(idx).unwrap().rect;
                assert_eq!((r.width() as u32, r.height() as u32), (vw, vh), "ww={ww} wh={wh} mon={idx}");
            }
            assert_eq!(snapped.tile(0).unwrap().rect.right, snapped.tile(1).unwrap().rect.left);
        }

        // 홀수 창에서도 경계가 딱 맞닿는다
        let odd = layout_pref(&ms, &MonitorPref::all_in_one(), 1001, 500);
        assert_layout_invariants(&odd);
        assert_eq!(odd.tile(0).unwrap().rect.right, odd.tile(1).unwrap().rect.left);
    }

    #[test]
    fn mixed_portrait_and_landscape_with_video_snap() {
        for top_y in [0, -240] {
            let ms = [
                mon(0, r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
                mon(1, r"\\.\DISPLAY2", 2560, top_y, 1080, 1920, false),
            ];
            for (ww, wh) in [(1366, 768), (1920, 1080)] {
                let vids = host_videos(&ms, &[0, 1], ww, wh);
                let snapped = layout_monitors(&ms, &[0, 1], ww, wh).snap_to_video(&vids);
                assert_layout_invariants(&snapped);
                assert_eq!(snapped.tile(0).unwrap().rect.right, snapped.tile(1).unwrap().rect.left);
                for (idx, vw, vh) in vids {
                    let r = snapped.tile(idx).unwrap().rect;
                    assert_eq!((r.width() as u32, r.height() as u32), (vw, vh), "top_y={top_y} win={ww}x{wh} mon={idx}");
                }
            }
        }
    }

    #[test]
    fn two_monitors_top_and_bottom() {
        let ms = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mon(1, r"\\.\DISPLAY2", 0, 1080, 1920, 1080, false),
        ];
        let lay = layout_pref(&ms, &MonitorPref::all_in_one(), 1920, 1080);
        assert_layout_invariants(&lay);
        let (t0, t1) = (lay.tile(0).unwrap(), lay.tile(1).unwrap());
        assert_eq!(t0.rect.bottom, t1.rect.top);
        assert_eq!((t0.rect.height(), t1.rect.height(), t0.rect.width(), t0.rect.left), (540.0, 540.0, 960.0, 480.0));

        let cx = (t0.rect.left + t0.rect.right) / 2.0;
        for y in t0.rect.top as i32..t1.rect.bottom as i32 {
            let h = lay.hit_test(cx, y as f32, false).expect("수직 경계에 빈틈이 없어야 함");
            assert_eq!(h.monitor, if (y as f32) < t0.rect.bottom { 0 } else { 1 });
        }
    }

    #[test]
    fn two_monitors_different_size_and_scale() {
        let ms = [
            mon_s(0, r"\\.\DISPLAY1", 0, 0, 3840, 2160, true, 2.0),
            mon_s(1, r"\\.\DISPLAY2", 3840, 540, 1920, 1080, false, 1.0),
        ];
        let lay = layout_pref(&ms, &MonitorPref::all_in_one(), 1920, 1080);
        assert_layout_invariants(&lay);
        let (t0, t1) = (lay.tile(0).unwrap(), lay.tile(1).unwrap());
        assert_eq!((t0.scale, t1.scale), (2.0, 1.0));
        assert_close(t0.rect.width() / t0.rect.height(), 16.0 / 9.0, 0.02);
        assert_close(t1.rect.width() / t1.rect.height(), 16.0 / 9.0, 0.02);
        assert_close(t0.rect.width() / t1.rect.width(), 2.0, 0.02);
        assert_eq!(t0.rect.right, t1.rect.left);
        assert_eq!(lay.hit_test(t1.rect.left + 10.0, t0.rect.top + 5.0, false), None);
        assert_eq!(lay.hit_test(t1.rect.left + 10.0, t0.rect.bottom - 5.0, false), None);
    }

    #[test]
    fn three_monitors_in_a_row_and_subset_gap_collapse() {
        let ms = [
            mon(0, r"\\.\DISPLAY1", -1920, 0, 1920, 1080, false),
            mon(1, r"\\.\DISPLAY2", 0, 0, 1920, 1080, true),
            mon(2, r"\\.\DISPLAY3", 1920, 0, 1920, 1080, false),
        ];
        for (ww, wh) in [(1000, 600), (1366, 768), (1920, 1080)] {
            let vids = host_videos(&ms, &[0, 1, 2], ww, wh);
            let base = layout_monitors(&ms, &[0, 1, 2], ww, wh);
            let lay = base.snap_to_video(&vids);
            assert_layout_invariants(&lay);
            let (t0, t1, t2) = (lay.tile(0).unwrap(), lay.tile(1).unwrap(), lay.tile(2).unwrap());
            assert_eq!(t0.rect.right, t1.rect.left);
            assert_eq!(t1.rect.right, t2.rect.left);
            assert_close(t0.rect.width(), t1.rect.width(), 2.0);
            assert_close(t1.rect.width(), t2.rect.width(), 2.0);
            if ww >= 1920 {
                // 호스트 최소 배율(0.25, 480x270)에 걸리지 않으면 1:1로 맞아야 한다
                for (idx, vw, vh) in vids {
                    let r = lay.tile(idx).unwrap().rect;
                    assert_eq!((r.width() as u32, r.height() as u32), (vw, vh), "3-mon win={ww}x{wh} mon={idx}");
                }
            } else {
                // 호스트 최소 배율 하한으로 영상이 타일보다 2px 넘게 크면 snap_to_video는 원본 배치를 유지한다
                assert_eq!(lay, base, "3-mon win={ww}x{wh}");
            }
        }

        // 가운데(DISPLAY2)를 빼고 DISPLAY1, DISPLAY3만 고르면 빈틈이 사라진다
        let pick = MonitorPref::subset([r"\\.\DISPLAY1", r"\\.\DISPLAY3"]);
        let lay = layout_pref(&ms, &pick, 1920, 1080);
        assert_layout_invariants(&lay);
        assert_eq!(lay.tiles.len(), 2);
        let (t0, t2) = (lay.tile(0).unwrap(), lay.tile(2).unwrap());
        assert_eq!((t0.rect.left, t0.rect.right, t2.rect.left, t2.rect.right), (0.0, 960.0, 960.0, 1920.0));
    }

    #[test]
    fn three_monitors_l_shape() {
        let ms = [
            mon(0, r"\\.\DISPLAY1", -1920, 0, 1920, 1080, false),
            mon(1, r"\\.\DISPLAY2", 0, 0, 1920, 1080, true),
            mon(2, r"\\.\DISPLAY3", 0, 1080, 1920, 1080, false),
        ];
        let vids = host_videos(&ms, &[0, 1, 2], 1366, 768);
        let lay = layout_monitors(&ms, &[0, 1, 2], 1366, 768).snap_to_video(&vids);
        assert_layout_invariants(&lay);
        let (t0, t1, t2) = (lay.tile(0).unwrap(), lay.tile(1).unwrap(), lay.tile(2).unwrap());
        assert_eq!(t0.rect.right, t1.rect.left);
        assert_eq!(t1.rect.bottom, t2.rect.top);
        assert_eq!((t1.rect.left, t1.rect.right), (t2.rect.left, t2.rect.right));
        let empty_x = (t0.rect.left + t0.rect.right) / 2.0;
        let empty_y = (t2.rect.top + t2.rect.bottom) / 2.0;
        assert_eq!(lay.hit_test(empty_x, empty_y, false), None);
        assert!(lay.hit_test(empty_x, empty_y, true).is_some());
    }

    #[test]
    fn four_monitors_2x2_grid() {
        let ms = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mon(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
            mon(2, r"\\.\DISPLAY3", 0, 1080, 1920, 1080, false),
            mon(3, r"\\.\DISPLAY4", 1920, 1080, 1920, 1080, false),
        ];
        for (ww, wh) in [(1366, 768), (1920, 1080)] {
            let vids = host_videos(&ms, &[0, 1, 2, 3], ww, wh);
            let lay = layout_monitors(&ms, &[0, 1, 2, 3], ww, wh).snap_to_video(&vids);
            assert_layout_invariants(&lay);
            assert_eq!(lay.tiles.len(), 4);
            assert_eq!(lay.tile(0).unwrap().rect.right, lay.tile(1).unwrap().rect.left);
            assert_eq!(lay.tile(2).unwrap().rect.right, lay.tile(3).unwrap().rect.left);
            assert_eq!(lay.tile(0).unwrap().rect.bottom, lay.tile(2).unwrap().rect.top);
            assert_eq!(lay.tile(1).unwrap().rect.bottom, lay.tile(3).unwrap().rect.top);
            for (idx, vw, vh) in vids {
                let r = lay.tile(idx).unwrap().rect;
                assert_eq!((r.width() as u32, r.height() as u32), (vw, vh), "4-mon win={ww}x{wh} mon={idx}");
            }
        }
        let lay = layout_pref(&ms, &MonitorPref::all_in_one(), 1920, 1080);
        assert_eq!(lay.hit_test(960.0, 540.0, false).unwrap(), HitPoint { monitor: 3, x: 0.0, y: 0.0 });
        assert_eq!(lay.hit_test(959.0, 539.0, false).unwrap().monitor, 0);
        assert_eq!(lay.hit_test(960.0, 539.0, false).unwrap().monitor, 1);
        assert_eq!(lay.hit_test(959.0, 540.0, false).unwrap().monitor, 2);
    }

    #[test]
    fn six_monitors_3x2_and_subset_column_collapse() {
        let ms = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mon(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
            mon(2, r"\\.\DISPLAY3", 3840, 0, 1080, 1920, false),
            mon(3, r"\\.\DISPLAY4", 0, 1080, 1920, 1080, false),
            mon(4, r"\\.\DISPLAY5", 1920, 1080, 1920, 1080, false),
            mon(5, r"\\.\DISPLAY6", 3840, 1920, 1080, 1920, false),
        ];
        let full = layout_pref(&ms, &MonitorPref::all_in_one(), 1920, 1080);
        assert_layout_invariants(&full);
        assert_eq!(full.tiles.len(), 6);
        assert_eq!(full.tile(0).unwrap().rect.right, full.tile(1).unwrap().rect.left);
        assert_eq!(full.tile(1).unwrap().rect.right, full.tile(2).unwrap().rect.left);
        assert_eq!(full.tile(2).unwrap().rect.bottom, full.tile(5).unwrap().rect.top);

        let pick = MonitorPref::subset([r"\\.\DISPLAY1", r"\\.\DISPLAY3", r"\\.\DISPLAY4", r"\\.\DISPLAY6"]);
        let sub = layout_pref(&ms, &pick, 1920, 1080);
        assert_layout_invariants(&sub);
        assert_eq!(sub.tiles.len(), 4);
        assert_eq!(sub.tile(0).unwrap().rect.right, sub.tile(2).unwrap().rect.left);
        assert_eq!(sub.tile(3).unwrap().rect.right, sub.tile(5).unwrap().rect.left);
        assert_eq!(sub.tile(0).unwrap().rect.bottom, sub.tile(3).unwrap().rect.top);
    }

    #[test]
    fn negative_coordinates_and_staggered_heights() {
        let ms = [
            mon(0, r"\\.\DISPLAY1", -2560, -300, 2560, 1440, false),
            mon(1, r"\\.\DISPLAY2", 0, 0, 1920, 1080, true),
            mon(2, r"\\.\DISPLAY3", 1920, 200, 1920, 1080, false),
        ];
        let vids = host_videos(&ms, &[0, 1, 2], 1920, 1080);
        let full = layout_monitors(&ms, &[0, 1, 2], 1920, 1080).snap_to_video(&vids);
        assert_layout_invariants(&full);
        let (t0, t1, t2) = (full.tile(0).unwrap(), full.tile(1).unwrap(), full.tile(2).unwrap());
        assert!(t0.rect.top < t1.rect.top && t1.rect.top < t2.rect.top);
        assert_eq!(t0.rect.right, t1.rect.left);
        assert_eq!(t1.rect.right, t2.rect.left);
        let hl = full.hit_test(t0.rect.left, t0.rect.top, false).unwrap();
        assert_eq!((hl.monitor, host_abs_pixel(&ms[0], hl.x, hl.y)), (0, (-2560, -300)));

        let sub = layout_pref(&ms, &MonitorPref::subset([r"\\.\DISPLAY1", r"\\.\DISPLAY3"]), 1920, 1080);
        assert_layout_invariants(&sub);
        let (s0, s2) = (sub.tile(0).unwrap(), sub.tile(2).unwrap());
        assert_eq!(s0.rect.right, s2.rect.left);
        assert!(s0.rect.top < s2.rect.top);
    }

    #[test]
    fn tiny_windows_and_zero_sizes() {
        let ms1 = [mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, true)];
        let ms2 = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mon(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
        ];
        for (ww, wh) in [(1, 1), (2, 2), (4, 4), (16, 16)] {
            for ms in [ms1.as_slice(), ms2.as_slice()] {
                let lay = layout_pref(ms, &MonitorPref::all_in_one(), ww, wh);
                assert_layout_invariants(&lay);
                assert_eq!(lay.tiles.len(), ms.len());
                if let Some(h) = lay.hit_test(ww as f32 * 0.5, wh as f32 * 0.5, true) {
                    assert!(h.x.is_finite() && h.y.is_finite());
                }
            }
        }
        for (ww, wh) in [(0, 0), (0, 1080), (1920, 0)] {
            let lay = layout_pref(&ms2, &MonitorPref::all_in_one(), ww, wh);
            assert!(lay.is_empty());
            assert_eq!(lay.hit_test(0.0, 0.0, true), None);
        }
        let zero_only = [mon(0, r"\\.\DISPLAY1", 0, 0, 0, 0, true)];
        assert!(layout_pref(&zero_only, &MonitorPref::all_in_one(), 1920, 1080).is_empty());
    }

    #[test]
    fn boundary_rounding_no_leak_or_gap() {
        let ms2 = [
            mon(0, r"\\.\DISPLAY1", -2560, 0, 2560, 1440, false),
            mon(1, r"\\.\DISPLAY2", 0, 0, 2560, 1440, true),
        ];
        let ms3 = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mon(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
            mon(2, r"\\.\DISPLAY3", 3840, 0, 1920, 1080, false),
        ];
        for ww in [999u32, 1000, 1001, 1365, 1919] {
            for ms in [ms2.as_slice(), ms3.as_slice()] {
                let lay = layout_pref(ms, &MonitorPref::all_in_one(), ww, 800);
                assert_layout_invariants(&lay);
                let first = &lay.tiles[0].rect;
                let last = &lay.tiles[lay.tiles.len() - 1].rect;
                let cy = (first.top + first.bottom) / 2.0;
                let mut prev_mon = 0usize;
                for x in first.left as i32..last.right as i32 {
                    let h = lay.hit_test(x as f32, cy, false).expect("경계에서 None이 나오면 안 됨");
                    assert!(h.monitor >= prev_mon, "경계에서 이전 모니터로 되돌아가면 안 됨 (ww={ww}, x={x})");
                    prev_mon = h.monitor;
                    let m = ms.iter().find(|m| m.index == h.monitor).unwrap();
                    let (px, py) = host_abs_pixel(m, h.x, h.y);
                    assert!(px >= m.left && px < m.left + m.width as i32 && py >= m.top && py < m.top + m.height as i32);
                }
            }
        }
    }

    #[test]
    fn reconcile_hotplug_unplug_renumber_and_fallback() {
        let initial = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mon(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
            mon(2, r"\\.\DISPLAY3", 3840, 0, 1920, 1080, false),
        ];
        // C를 뽑았다 다시 꽂아도 저장된 pick은 바뀌지 않고 선택이 그대로 돌아온다
        let pick = MonitorPref::subset([r"\\.\DISPLAY1", r"\\.\DISPLAY3"]);
        let unplugged = [initial[0].clone(), initial[1].clone()];
        assert_eq!(pick.reconcile(&unplugged), vec![0]);
        assert_eq!(pick.selected(), &[r"\\.\DISPLAY1", r"\\.\DISPLAY3"]);
        assert_eq!(pick.reconcile(&initial), vec![0, 2]);

        // 주 모니터 따라가기(빈 선택)는 주 모니터 변경을 그대로 따라간다
        let follow = MonitorPref::follow_primary();
        assert_eq!(follow.reconcile(&initial), vec![0]);
        let swapped = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, false),
            mon(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080, true),
        ];
        assert_eq!(follow.reconcile(&swapped), vec![1]);
        assert!(follow.selected().is_empty());

        // 모두 사라지면 주 모니터, 주 모니터 표시가 없으면 첫 유효 모니터로 폴백
        assert_eq!(MonitorPref::subset([r"\\.\DISPLAY3"]).reconcile(&unplugged), vec![0]);
        let no_primary = [mon(7, r"\\.\DISPLAY9", 0, 0, 1280, 720, false)];
        assert_eq!(pick.reconcile(&no_primary), vec![7]);

        // 번호가 바뀌어도 장치 이름(또는 id)으로 같은 모니터를 찾는다
        let renumbered = [
            mon(0, r"\\.\DISPLAY3", 0, 0, 1920, 1080, false),
            mon(1, r"\\.\DISPLAY1", 1920, 0, 1920, 1080, true),
            mon(2, r"\\.\DISPLAY2", 3840, 0, 1920, 1080, false),
        ];
        assert_eq!(pick.reconcile(&renumbered), vec![1, 0]);
        assert_eq!(MonitorPref::single(r"\\.\DISPLAY2").reconcile(&renumbered), vec![2]);
    }

    #[test]
    fn monitor_id_unnamed_duplicate_names_and_clones() {
        // id 우선 + 옛 name 저장값 호환
        let with_ids = [
            mon_id(0, "dev-left", r"\\.\DISPLAY2", 0, 0, 2560, 1440, true),
            mon_id(1, "dev-right", r"\\.\DISPLAY1", 2560, 0, 2560, 1440, false),
        ];
        assert_eq!(with_ids[0].key_in(&with_ids), "dev-left");
        assert_eq!(MonitorPref::single("dev-right").reconcile(&with_ids), vec![1]);
        assert_eq!(MonitorPref::single(r"\\.\DISPLAY1").reconcile(&with_ids), vec![1]);

        // 이름과 id가 모두 없는 모니터: rect: 식별자 JSON 왕복 및 개별 선택
        let unnamed = [
            mon(0, "", 0, 0, 1920, 1080, true),
            mon(1, "", 1920, 0, 1920, 1080, false),
        ];
        let k1 = unnamed[1].key_in(&unnamed);
        assert_eq!(k1, "rect:1920,0,1920x1080");
        let p_unnamed = MonitorPref::single(&k1);
        assert_eq!(MonitorPref::from_json(&p_unnamed.to_json()), p_unnamed);
        assert_eq!(p_unnamed.reconcile(&unnamed), vec![1]);

        // 이름이 겹치는 모니터(id 없음): 둘 다 각각·함께 고를 수 있고 하나가 빠져도 유지된다
        let dup_names = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
            mon(1, r"\\.\DISPLAY1", 2560, 0, 2560, 1440, false),
        ];
        let dk0 = dup_names[0].key_in(&dup_names);
        let dk1 = dup_names[1].key_in(&dup_names);
        assert_ne!(dk0, dk1);
        assert_eq!(MonitorPref::single(&dk0).reconcile(&dup_names), vec![0]);
        assert_eq!(MonitorPref::single(&dk1).reconcile(&dup_names), vec![1]);
        assert_eq!(MonitorPref::subset([&dk0, &dk1]).reconcile(&dup_names), vec![0, 1]);
        // 첫 번째가 빠져도 두 번째 @rect 키는 두 번째를 계속 가리킨다
        assert_eq!(MonitorPref::single(&dk1).reconcile(&dup_names[1..]), vec![1]);

        // 복제된 모니터(좌표·크기 동일): reconcile과 layout_monitors 둘 다 하나만 남긴다
        let cloned = [
            mon(0, r"\\.\DISPLAY1", 0, 0, 1920, 1080, false),
            mon(1, r"\\.\DISPLAY2", 0, 0, 1920, 1080, true),
            mon(2, r"\\.\DISPLAY3", 1920, 0, 1920, 1080, false),
        ];
        assert_eq!(MonitorPref::all_in_one().reconcile(&cloned), vec![1, 2]);
        let lay_clone = layout_monitors(&cloned, &[0, 1, 2], 1920, 1080);
        assert_eq!(lay_clone.tiles.len(), 2);
        assert_eq!(lay_clone.tiles[0].monitor, 1); // 주 모니터 우선
        assert_eq!(lay_clone.tiles[1].monitor, 2);
    }

    #[test]
    fn pref_json_roundtrip_and_unknown_mode_preservation() {
        let prefs = [
            MonitorPref::follow_primary(),
            MonitorPref::single("dev-2"),
            MonitorPref::all_in_one(),
            MonitorPref::subset(["dev-1", "dev-3", "DEV-1"]),
            MonitorPref::per_window(["dev-1", "dev-2"]),
        ];
        for p in &prefs {
            let j = p.to_json();
            assert_eq!(MonitorPref::from_json(&j), *p);
            assert_eq!(serde_json::from_value::<MonitorPref>(serde_json::to_value(p).unwrap()).unwrap(), *p);
        }
        assert_eq!(prefs[3].selected().len(), 2);

        // 모르는 미래 모드는 화면에서 주 모니터로 보이지만 다시 저장할 때 원래 mode와 selected를 보존한다
        let ms = [
            mon_id(0, "dev-1", r"\\.\DISPLAY1", 0, 0, 1920, 1080, true),
            mon_id(1, "dev-2", r"\\.\DISPLAY2", 1920, 0, 1920, 1080, false),
        ];
        let future_json = json!({"mode": "grid2x2", "selected": ["dev-2", "dev-1"]});
        let future_pref = MonitorPref::from_json(&future_json);
        assert_eq!(future_pref.mode(), ViewMode::Single);
        assert_eq!(future_pref.raw_mode(), Some("grid2x2"));
        assert_eq!(future_pref.reconcile(&ms), vec![0]);
        assert_eq!(future_pref.to_json(), future_json);
        assert_eq!(serde_json::to_value(&future_pref).unwrap(), future_json);

        // 깨진 입력은 안전하게 기본값(follow_primary)으로 복구
        for bad in [json!(null), json!(123), json!("all"), json!({}), json!({"mode": ""})] {
            assert_eq!(MonitorPref::from_json(&bad), MonitorPref::follow_primary());
        }
        assert_eq!(MonitorPref::from_legacy_index(-1, &ms), MonitorPref::follow_primary());
        assert_eq!(MonitorPref::from_legacy_index(1, &ms), MonitorPref::single("dev-2"));
        assert_eq!(MonitorPref::from_legacy_index(99, &ms), MonitorPref::single("dev-1"));
    }

    #[test]
    fn per_window_reconcile_and_fit_sizes() {
        let ms = [
            mon_id(0, "dev-1", r"\\.\DISPLAY1", 0, 0, 2560, 1440, true),
            mon_id(1, "dev-2", r"\\.\DISPLAY2", 2560, 0, 1920, 1080, false),
        ];
        let sel = MonitorPref::per_window(Vec::<String>::new()).reconcile(&ms);
        assert_eq!(sel, vec![0, 1]);
        assert_eq!(fit_sizes(&ms, &[0], 1920, 1080), vec![(0, 1920, 1080)]);
        assert_eq!(fit_sizes(&ms, &[1], 1280, 720), vec![(1, 1280, 720)]);
    }

    #[test]
    fn monitors_from_json_parsing() {
        let msg = json!({
            "t": "monitors",
            "list": [
                {"index": 0, "id": "dev-a", "name": r"\\.\DISPLAY1", "left": 0, "top": 0, "width": 2560, "height": 1440, "primary": true},
                {"index": 1, "name": r"\\.\DISPLAY2", "left": 2560, "top": -100, "width": 1920, "height": 1080, "primary": false, "scale": 1.25}
            ]
        });
        let ms = MonitorInfo::list_from_json(&msg);
        assert_eq!(ms.len(), 2);
        assert_eq!((ms[0].id.as_str(), ms[0].scale, ms[0].primary), ("dev-a", 1.0, true));
        assert_eq!((ms[1].id.as_str(), ms[1].left, ms[1].top, ms[1].scale, ms[1].primary), ("", 2560, -100, 1.25, false));
    }

    #[test]
    fn randomized_thousands_of_layouts_no_overlap_and_in_bounds() {
        let mut rng = Rng(0xDE01_1AC0_2026_1224);
        let scales = [1.0f32, 1.25, 1.5, 1.75, 2.0, 2.5];
        for case in 0..3000usize {
            let count = rng.range_u32(1, 8) as usize;
            let mut ms = Vec::with_capacity(count);
            let mut cursor_x: i32 = rng.range_i32(-5000, 1000);
            let primary_idx = rng.range_u32(0, count as u32 - 1) as usize;
            for i in 0..count {
                let (w, h) = match rng.range_u32(0, 4) {
                    0 => (1920, 1080),
                    1 => (2560, 1440),
                    2 => (3840, 2160),
                    3 => (1080, 1920),
                    _ => (rng.range_u32(640, 4096), rng.range_u32(480, 2560)),
                };
                let (left, top) = if case % 10 == 0 && i > 0 {
                    (rng.range_i32(-2000, 2000), rng.range_i32(-1000, 1000))
                } else {
                    let gap = if rng.range_u32(0, 3) == 0 { rng.range_i32(0, 1200) } else { 0 };
                    let l = cursor_x + gap;
                    cursor_x = l + w as i32;
                    let t = rng.range_i32(-1200, 1200);
                    (l, t)
                };
                ms.push(MonitorInfo {
                    index: i,
                    id: format!("id-{i}"),
                    name: format!(r"\\.\DISPLAY{}", i + 1),
                    left,
                    top,
                    width: w,
                    height: h,
                    primary: i == primary_idx,
                    scale: scales[rng.range_u32(0, scales.len() as u32 - 1) as usize],
                });
            }

            let pref = match case % 3 {
                0 => MonitorPref::single(ms[rng.range_u32(0, count as u32 - 1) as usize].key_in(&ms)),
                1 => MonitorPref::all_in_one(),
                _ => {
                    let mut keys = Vec::new();
                    for m in &ms {
                        if rng.range_u32(0, 1) == 0 {
                            keys.push(m.key_in(&ms));
                        }
                    }
                    MonitorPref::subset(keys)
                }
            };
            let (ww, wh) = match rng.range_u32(0, 7) {
                0 => (0, 0),
                1 => (1, 1),
                2 => (rng.range_u32(2, 16), rng.range_u32(2, 16)),
                3 => (rng.range_u32(300, 3840), rng.range_u32(20, 120)),
                4 => (rng.range_u32(20, 120), rng.range_u32(300, 2160)),
                _ => (rng.range_u32(320, 3840), rng.range_u32(240, 2160)),
            };
            let lay = layout_pref(&ms, &pref, ww, wh);
            assert_layout_invariants(&lay);
            for t in &lay.tiles {
                if !t.rect.is_empty() {
                    let cx = (t.rect.left + t.rect.right) * 0.5;
                    let cy = (t.rect.top + t.rect.bottom) * 0.5;
                    if cx >= t.rect.left && cx < t.rect.right && cy >= t.rect.top && cy < t.rect.bottom {
                        let h = lay.hit_test(cx, cy, false).expect("타일 내부 중심점은 hit되어야 함");
                        assert_eq!(h.monitor, t.monitor, "case={case}, ww={ww}, wh={wh}");
                        assert!((0.0..=1.0).contains(&h.x) && (0.0..=1.0).contains(&h.y));
                    }
                }
            }
        }
    }
}
