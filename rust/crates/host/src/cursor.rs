//! 원격 PC 커서 (host/cursor.py 이식). 화면 캡처에는 커서가 안 들어가므로 따로 보내서 뷰어가 그린다.
//!
//! - 위치: GetCursorInfo → 모니터 안의 0~1 좌표, 보이는지, 커서 핸들(핸들이 바뀌면 모양이 바뀐 것)
//! - 모양: 핸들 → GetIconInfo → RGBA (흑백 커서는 검정/흰색, 화면 반전 픽셀은 검정 + 흰 테두리)
//!   한 번 보낸 모양은 뷰어가 핸들별로 기억한다. 128×128보다 크면 잘라낸다.
//!   (파이썬 호스트처럼 커서 파일에서 선명한 2배 그림을 만드는 것은 다음에)

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::collections::HashMap;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const MAX_SIZE: i32 = 128;

/// (x, y, 보이는지, 커서 핸들) — 가상 데스크톱 물리 픽셀
pub fn position() -> (i32, i32, bool, isize) {
    unsafe {
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut ci).is_ok() {
            return (ci.ptScreenPos.x, ci.ptScreenPos.y, ci.flags.0 & 1 != 0, ci.hCursor.0 as isize);
        }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        (p.x, p.y, true, 0)
    }
}

fn bitmap_size(hbm: HBITMAP) -> (i32, i32) {
    unsafe {
        let mut bm = BITMAP::default();
        GetObjectW(HGDIOBJ(hbm.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        (bm.bmWidth, bm.bmHeight)
    }
}

/// 비트맵 → BGRA (위에서 아래로)
fn pixels(hbm: HBITMAP, w: i32, h: i32) -> Vec<u8> {
    let mut buf = vec![0u8; (w * h * 4).max(0) as usize];
    unsafe {
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let dc = GetDC(None);
        GetDIBits(dc, hbm, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
    }
    buf
}

/// 커서 핸들 → (RGBA, 가로, 세로, 핫스팟 x, y)
fn extract(h: HCURSOR) -> Option<(Vec<u8>, i32, i32, i32, i32)> {
    unsafe {
        let mut ii = ICONINFO::default();
        GetIconInfo(HICON(h.0), &mut ii).ok()?;
        let res = (|| {
            if !ii.hbmColor.is_invalid() {
                let (w, hh) = bitmap_size(ii.hbmColor);
                let bgra = pixels(ii.hbmColor, w, hh);
                let mut rgba: Vec<u8> = bgra.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
                if rgba.chunks_exact(4).all(|p| p[3] == 0) {
                    // 알파가 없음 → 마스크(1=투명)로 정한다
                    let mask = pixels(ii.hbmMask, w, hh);
                    for (i, p) in rgba.chunks_exact_mut(4).enumerate() {
                        p[3] = if mask[i * 4] > 127 { 0 } else { 255 };
                    }
                }
                Some((rgba, w, hh))
            } else {
                // 흑백: 마스크 위(AND)·아래(XOR) 두 장
                let (w, h2) = bitmap_size(ii.hbmMask);
                let hh = h2 / 2;
                let bits = pixels(ii.hbmMask, w, h2);
                let px = |x: i32, y: i32| bits[((y * w + x) * 4) as usize] > 127;
                let mut rgba = vec![0u8; (w * hh * 4) as usize];
                let mut invert = vec![false; (w * hh) as usize];
                for y in 0..hh {
                    for x in 0..w {
                        let (a, xo) = (px(x, y), px(x, y + hh));
                        let i = ((y * w + x) * 4) as usize;
                        match (a, xo) {
                            (false, false) => rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]),
                            (false, true) => rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]),
                            (true, true) => {
                                rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
                                invert[(y * w + x) as usize] = true;
                            }
                            _ => {}
                        }
                    }
                }
                // 반전 픽셀 둘레에 흰 테두리 (어느 배경에서나 보이게)
                for y in 0..hh {
                    for x in 0..w {
                        let i = (y * w + x) as usize;
                        if invert[i] || rgba[i * 4 + 3] != 0 {
                            continue;
                        }
                        let near = [(0, -1), (0, 1), (-1, 0), (1, 0)].iter().any(|(dx, dy)| {
                            let (nx, ny) = (x + dx, y + dy);
                            nx >= 0 && ny >= 0 && nx < w && ny < hh && invert[(ny * w + nx) as usize]
                        });
                        if near {
                            rgba[i * 4..i * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
                        }
                    }
                }
                Some((rgba, w, hh))
            }
        })();
        if !ii.hbmMask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
        }
        if !ii.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
        }
        let (rgba, w, hh) = res?;
        Some((rgba, w, hh, ii.xHotspot as i32, ii.yHotspot as i32))
    }
}

// --- 선명한 커서 ---------------------------------------------------------------
// GetIconInfo는 커서를 '기본 크기'(보통 32px)로만 준다. 그래서 Windows 기본 커서(화살표, I자, 손 등)는
// 사용자의 커서 파일(.cur)을 큰 원본으로 직접 읽어 1배(지금 크기)와 2배(고해상도 뷰어용, rgba2) 그림을 만든다.
// 뷰어는 화면 배율이 150% 이상이면 2배 그림을 쓴다 → 노트북(200%)에서도 커서가 제 크기로 보인다.

/// LoadCursor(NULL, IDC_*) 번호 → 레지스트리(제어판\커서) 이름
const IDC_NAMES: [(u16, &str); 16] = [
    (32512, "Arrow"),
    (32513, "IBeam"),
    (32514, "Wait"),
    (32515, "Crosshair"),
    (32516, "UpArrow"),
    (32642, "SizeNWSE"),
    (32643, "SizeNESW"),
    (32644, "SizeWE"),
    (32645, "SizeNS"),
    (32646, "SizeAll"),
    (32648, "No"),
    (32649, "Hand"),
    (32650, "AppStarting"),
    (32651, "Help"),
    (32671, "Pin"),
    (32672, "Person"),
];

/// 지금 쓰이는 Windows 기본 커서 핸들 → 이름 (같은 세션의 모든 프로그램이 같은 핸들을 쓴다)
fn system_cursor_names() -> HashMap<isize, &'static str> {
    let mut out = HashMap::new();
    for (idc, name) in IDC_NAMES {
        if let Ok(h) = unsafe { LoadCursorW(None, windows::core::PCWSTR(idc as usize as *const u16)) } {
            out.insert(h.0 as isize, name);
        }
    }
    out
}

/// 사용자의 마우스 포인터 설정: {"Arrow": 파일 경로, ...} (빈 값 = 내장 커서는 빠짐)
/// 시스템 모드에서는 로그인한 사용자의 설정(HKEY_USERS\<SID>)을 읽는다. 로그인 전이면 없음.
fn cursor_files() -> HashMap<String, String> {
    use windows::Win32::System::Environment::{ExpandEnvironmentStringsForUserW, ExpandEnvironmentStringsW};
    use windows::Win32::System::Registry::*;
    let mut out = HashMap::new();
    let tok = if crate::user::is_system() {
        match crate::user::user_token() {
            Some(t) => Some(t),
            None => return out,
        }
    } else {
        None
    };
    unsafe {
        let mut key = HKEY::default();
        let (root, sub) = match &tok {
            Some(t) => match crate::user::token_user_sid(t) {
                Some(sid) => (HKEY_USERS, format!("{sid}\\Control Panel\\Cursors")),
                None => return out,
            },
            None => (HKEY_CURRENT_USER, "Control Panel\\Cursors".to_string()),
        };
        if RegOpenKeyExW(root, &windows::core::HSTRING::from(sub), None, KEY_READ, &mut key).is_err() {
            return out;
        }
        let mut i = 0;
        loop {
            let mut name = [0u16; 256];
            let mut nlen = name.len() as u32;
            let mut data = [0u8; 2048];
            let mut dlen = data.len() as u32;
            let mut ty = 0u32;
            if RegEnumValueW(
                key,
                i,
                Some(windows::core::PWSTR(name.as_mut_ptr())),
                &mut nlen,
                None,
                Some(&mut ty),
                Some(data.as_mut_ptr()),
                Some(&mut dlen),
            )
            .is_err()
            {
                break;
            }
            i += 1;
            if ty != REG_SZ.0 && ty != REG_EXPAND_SZ.0 {
                continue;
            }
            let wide: Vec<u16> = data[..dlen as usize].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            let val = String::from_utf16_lossy(&wide).trim_end_matches('\0').trim().to_string();
            if val.is_empty() {
                continue;
            }
            let src = windows::core::HSTRING::from(val.as_str());
            let mut buf = vec![0u16; 1024];
            let val = match &tok {
                // %SystemRoot% 등을 그 사용자 기준으로 펼친다
                Some(t) => match ExpandEnvironmentStringsForUserW(Some(t.0), &src, &mut buf) {
                    Ok(()) => {
                        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                        String::from_utf16_lossy(&buf[..n])
                    }
                    Err(_) => val,
                },
                None => {
                    let n = ExpandEnvironmentStringsW(&src, Some(&mut buf)) as usize;
                    if n > 0 && n <= buf.len() { String::from_utf16_lossy(&buf[..n - 1]) } else { val }
                }
            };
            out.insert(String::from_utf16_lossy(&name[..nlen as usize]), val);
        }
        let _ = RegCloseKey(key);
    }
    out
}

/// .cur 파일에 들어 있는 그림 크기들 (.ani 애니메이션은 빈 목록)
fn cur_sizes(path: &str) -> Vec<i32> {
    let Ok(head) = std::fs::read(path).map(|b| b[..b.len().min(6 + 16 * 32)].to_vec()) else { return Vec::new() };
    if head.len() < 6 || &head[..4] == b"RIFF" || head[2..4] != [2, 0] {
        return Vec::new();
    }
    let n = u16::from_le_bytes([head[4], head[5]]) as usize;
    let mut v: Vec<i32> = (0..n.min(32))
        .filter(|i| 6 + 16 * i < head.len())
        .map(|i| if head[6 + 16 * i] == 0 { 256 } else { head[6 + 16 * i] as i32 })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// 면적 평균 축소용 가중치: 출력 i마다 (입력 j, 가중치)
fn area_weights(n_in: usize, n_out: usize) -> Vec<Vec<(usize, f64)>> {
    let s = n_in as f64 / n_out as f64;
    (0..n_out)
        .map(|i| {
            let (a, b) = (i as f64 * s, (i + 1) as f64 * s);
            (a.floor() as usize..(b.ceil() as usize).min(n_in))
                .map(|j| (j, (b.min(j as f64 + 1.0) - a.max(j as f64)) / s))
                .collect()
        })
        .collect()
}

/// RGBA를 깔끔하게 줄인다 (알파를 곱한 상태로 면적 평균 → 가장자리 번짐 없음)
fn resize(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if (sw, sh) == (dw, dh) {
        return src.to_vec();
    }
    let pre: Vec<[f64; 4]> = src
        .chunks_exact(4)
        .map(|p| {
            let a = p[3] as f64 / 255.0;
            [p[0] as f64 * a, p[1] as f64 * a, p[2] as f64 * a, p[3] as f64]
        })
        .collect();
    let (wv, wh) = (area_weights(sh, dh), area_weights(sw, dw));
    let mut tmp = vec![[0f64; 4]; dh * sw];
    for (y, ws) in wv.iter().enumerate() {
        for x in 0..sw {
            let mut acc = [0f64; 4];
            for &(j, w) in ws {
                let p = pre[j * sw + x];
                for c in 0..4 {
                    acc[c] += p[c] * w;
                }
            }
            tmp[y * sw + x] = acc;
        }
    }
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        for ws in &wh {
            let mut acc = [0f64; 4];
            for &(j, w) in ws {
                let p = tmp[y * sw + j];
                for c in 0..4 {
                    acc[c] += p[c] * w;
                }
            }
            let a = acc[3];
            for c in 0..3 {
                out.push(if a > 0.0 { (acc[c] * 255.0 / a + 0.5).clamp(0.0, 255.0) as u8 } else { 0 });
            }
            out.push((a + 0.5).clamp(0.0, 255.0) as u8);
        }
    }
    out
}

/// 커서 파일을 원본 크기로 읽어 (w×h, 2w×2h) 두 장. 지금보다 큰 원본이 없으면 None.
fn from_file(path: &str, w: i32, h: i32) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let sizes = cur_sizes(path);
    let m = w.max(h);
    if sizes.last().is_none_or(|&s| s <= m) {
        return None;
    }
    let big: Vec<i32> = sizes.iter().copied().filter(|&s| s >= 2 * m).collect();
    let n = *big.first().unwrap_or(sizes.last()?);
    unsafe {
        let p = windows::core::HSTRING::from(path);
        let hc = LoadImageW(None, &p, IMAGE_CURSOR, n, n, LR_LOADFROMFILE).ok()?;
        let got = extract(HCURSOR(hc.0));
        let _ = DestroyCursor(HCURSOR(hc.0));
        let (src, sw, sh, _, _) = got?;
        let one = resize(&src, sw as usize, sh as usize, w as usize, h as usize);
        let two = (!big.is_empty()).then(|| resize(&src, sw as usize, sh as usize, 2 * w as usize, 2 * h as usize));
        Some((one, two))
    }
}

/// 커서 핸들별로 한 번만 만든다
#[derive(Default)]
pub struct Shapes {
    cache: HashMap<isize, Option<serde_json::Value>>,
    /// 사용자의 커서 파일과 기본 커서 핸들 (처음 필요할 때 읽음)
    files: Option<(HashMap<String, String>, HashMap<isize, &'static str>)>,
}

impl Shapes {
    /// {t:"cshape", id, w, h, hx, hy, rgba(base64)[, rgba2(2배)]}
    pub fn get(&mut self, handle: isize) -> Option<serde_json::Value> {
        if !self.cache.contains_key(&handle) {
            if self.cache.len() > 128 {
                self.cache.clear();
            }
            let (files, names) = self.files.get_or_insert_with(|| (cursor_files(), system_cursor_names()));
            let path = names.get(&handle).and_then(|n| files.get(*n)).cloned();
            let v = extract(HCURSOR(handle as *mut _)).map(|(mut rgba, mut w, mut h, mut hx, mut hy)| {
                let mut rgba2 = None;
                if let Some(p) = path.filter(|_| w <= 64 && h <= 64) {
                    if let Some((one, two)) = from_file(&p, w, h) {
                        rgba = one;
                        rgba2 = two;
                    }
                }
                if w > MAX_SIZE || h > MAX_SIZE {
                    let (nw, nh) = (w.min(MAX_SIZE), h.min(MAX_SIZE));
                    let mut c = Vec::with_capacity((nw * nh * 4) as usize);
                    for y in 0..nh {
                        let s = ((y * w) * 4) as usize;
                        c.extend_from_slice(&rgba[s..s + (nw * 4) as usize]);
                    }
                    rgba = c;
                    (w, h) = (nw, nh);
                    hx = hx.min(w - 1);
                    hy = hy.min(h - 1);
                }
                let mut v = serde_json::json!({"t": "cshape", "id": handle, "w": w, "h": h, "hx": hx, "hy": hy, "rgba": STANDARD.encode(&rgba)});
                if let Some(r2) = rgba2 {
                    v["rgba2"] = STANDARD.encode(&r2).into(); // 뷰어 화면이 고해상도일 때 쓰는 2배 그림
                }
                v
            });
            self.cache.insert(handle, v);
        }
        self.cache.get(&handle).cloned().flatten()
    }
}
