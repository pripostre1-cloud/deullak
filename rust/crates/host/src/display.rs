//! 원격 PC 화면 해상도 바꾸기 (host/display.py 이식) — 뷰어의 '해상도' 메뉴.
//!
//! ChangeDisplaySettingsEx를 '임시'(레지스트리에 저장 안 함)로 부른다:
//! - 접속을 끊으면 원래 해상도로 되돌리고,
//! - 호스트가 비정상 종료돼도 PC를 다시 켜거나 로그아웃하면 원래대로 돌아오며,
//! - 혹시 몰라 바꿔 둔 모니터를 data\display_changed.json에 적어 두고 다음 시작 때 되돌린다.
//! 입력 데스크톱에 붙은 스레드에서 불러야 하므로 입력 스레드에서 실행한다.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};
use windows::Win32::Graphics::Gdi::*;
use windows::core::{HSTRING, PCWSTR};
use viewer::lang::Lang;


static DATA: OnceLock<PathBuf> = OnceLock::new();

/// 표시 파일을 둘 폴더 (호스트 시작 때 한 번)
pub fn init(data_dir: &Path) {
    let _ = DATA.set(data_dir.to_path_buf());
}

fn mode(device: &str, i: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let d = HSTRING::from(device);
    unsafe { EnumDisplaySettingsExW(PCWSTR(d.as_ptr()), i, &mut dm, ENUM_DISPLAY_SETTINGS_FLAGS(0)).as_bool().then_some(dm) }
}

fn rotated(dm: &DEVMODEW) -> bool {
    let o = unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation };
    o == DMDO_90 || o == DMDO_270
}

fn wh(dm: &DEVMODEW) -> Value {
    json!({"w": dm.dmPelsWidth, "h": dm.dmPelsHeight, "hz": dm.dmDisplayFrequency})
}

/// {cur, orig, list}: 지금 해상도, 원래(저장된) 해상도, 고를 수 있는 해상도 (큰 것부터)
pub fn modes(device: &str, lang: Lang) -> Result<Value, String> {
    let cur = mode(device, ENUM_CURRENT_SETTINGS).ok_or(format!("{}: {device}", lang.pick("모니터 정보를 읽을 수 없습니다", "Can't read the monitor's settings")))?;
    let orig = mode(device, ENUM_REGISTRY_SETTINGS).unwrap_or(cur);
    let rot = rotated(&cur);
    let mut best: HashMap<(u32, u32), u32> = HashMap::new();
    let mut i = 0;
    while let Some(dm) = mode(device, ENUM_DISPLAY_SETTINGS_MODE(i)) {
        i += 1;
        if dm.dmBitsPerPel != cur.dmBitsPerPel || dm.dmPelsWidth < 640 || dm.dmPelsHeight < 480 {
            continue;
        }
        let (w, h) = if rot { (dm.dmPelsHeight, dm.dmPelsWidth) } else { (dm.dmPelsWidth, dm.dmPelsHeight) };
        let e = best.entry((w, h)).or_insert(0);
        *e = (*e).max(dm.dmDisplayFrequency);
    }
    let mut list: Vec<_> = best.into_iter().collect();
    list.sort_by_key(|((w, h), _)| std::cmp::Reverse(w * h));
    let list: Vec<Value> = list.into_iter().map(|((w, h), hz)| json!({"w": w, "h": h, "hz": hz})).collect();
    Ok(json!({"cur": wh(&cur), "orig": wh(&orig), "list": list}))
}

/// 해상도를 임시로 바꾼다. 주사율은 지금 것을 유지할 수 있으면 유지.
pub fn set_mode(device: &str, w: u32, h: u32, lang: Lang) -> Result<(), String> {
    let cur = mode(device, ENUM_CURRENT_SETTINGS).ok_or(format!("{}: {device}", lang.pick("모니터 정보를 읽을 수 없습니다", "Can't read the monitor's settings")))?;
    let (w, h) = if rotated(&cur) { (h, w) } else { (w, h) };
    let (mut hz, mut i) = (0u32, 0u32);
    while let Some(dm) = mode(device, ENUM_DISPLAY_SETTINGS_MODE(i)) {
        i += 1;
        if (dm.dmPelsWidth, dm.dmPelsHeight, dm.dmBitsPerPel) == (w, h, cur.dmBitsPerPel) {
            let f = dm.dmDisplayFrequency;
            if f == cur.dmDisplayFrequency || (hz != cur.dmDisplayFrequency && f > hz) {
                hz = f;
            }
        }
    }
    if hz == 0 {
        return Err(format!("{}: {w}×{h}", lang.pick("이 모니터가 지원하지 않는 해상도입니다", "This monitor doesn't support the resolution")));
    }
    let dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmDisplayFrequency: hz,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
        ..Default::default()
    };
    mark(device, true);
    let d = HSTRING::from(device);
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR(d.as_ptr()), Some(&dm), None, CDS_TYPE(0), None) };
    if r != DISP_CHANGE_SUCCESSFUL {
        return Err(format!("{} ({} {})", lang.pick("해상도를 바꾸지 못했습니다", "Couldn't change the resolution"), lang.pick("코드", "code"), r.0));
    }
    info!("해상도 변경: {device} → {w}×{h} {hz}Hz");
    Ok(())
}

/// 원래(저장된) 해상도로
pub fn restore(device: &str) {
    let d = HSTRING::from(device);
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR(d.as_ptr()), None, None, CDS_TYPE(0), None) };
    if r != DISP_CHANGE_SUCCESSFUL {
        warn!("해상도를 되돌리지 못함 ({device}): 코드 {}", r.0);
        return;
    }
    mark(device, false);
    info!("해상도 되돌림: {device}");
}

/// 지난번에 바꾼 채로 호스트가 꺼졌으면 되돌린다 (호스트 시작 때)
pub fn restore_leftovers() {
    for device in marked() {
        match (mode(&device, ENUM_CURRENT_SETTINGS), mode(&device, ENUM_REGISTRY_SETTINGS)) {
            (Some(c), Some(o)) if wh(&c) != wh(&o) => restore(&device),
            _ => mark(&device, false),
        }
    }
}

fn marker() -> Option<PathBuf> {
    DATA.get().map(|d| d.join("display_changed.json"))
}

fn marked() -> BTreeSet<String> {
    marker()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn mark(device: &str, on: bool) {
    let Some(p) = marker() else { return };
    let mut set = marked();
    if on {
        set.insert(device.to_string());
    } else {
        set.remove(device);
    }
    let _ = if set.is_empty() {
        std::fs::remove_file(p).or(Ok::<(), std::io::Error>(()))
    } else {
        std::fs::write(p, serde_json::to_string(&set).unwrap_or_default())
    };
}
