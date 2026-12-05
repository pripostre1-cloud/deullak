//! 작은 창들: 메시지 상자, 예/아니요 확인, 주소·비밀번호 입력 창.

use std::cell::RefCell;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

/// 창·알림 제목: "들락 — 목록에서 정한 이름" (이름이 없으면 "들락")
pub fn title() -> String {
    let app = crate::lang::t("들락", "Deullak");
    match crate::config::saved_name() {
        Some(n) => format!("{app} — {n}"),
        None => app.to_string(),
    }
}

pub fn message(text: &str, error: bool) {
    unsafe {
        let style = if error { MB_ICONERROR } else { MB_ICONINFORMATION };
        MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title()), style | MB_OK);
    }
}

pub fn confirm(text: &str) -> bool {
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title()), MB_YESNO | MB_ICONWARNING) == IDYES }
}

thread_local! {
    static RESULT: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
    static EDITS: RefCell<(HWND, HWND)> = const { RefCell::new((HWND(std::ptr::null_mut()), HWND(std::ptr::null_mut()))) };
}

fn text_of(h: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h);
        let mut buf = vec![0u16; n as usize + 1];
        let got = GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

unsafe extern "system" fn login_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (wp.0 & 0xFFFF) as i32;
                if id == IDOK.0 {
                    let (eu, ep) = EDITS.with(|e| *e.borrow());
                    let url = crate::config::normalize_url(&text_of(eu));
                    let pw = text_of(ep);
                    if !url.is_empty() && !pw.is_empty() {
                        RESULT.with(|r| *r.borrow_mut() = Some((url, pw)));
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                }
                if id == IDCANCEL.0 {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

/// 들락 아이콘 (Deullak.exe에 넣어 둔 리소스 1번 = installer\deullak.ico): (큰 것 — 작업 표시줄·Alt+Tab, 작은 것 — 제목 막대).
/// 못 읽으면 Windows 기본 아이콘
pub fn app_icons() -> (HICON, HICON) {
    unsafe {
        let inst: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(|m| m.into());
        let load = |cx, cy| {
            LoadImageW(inst, PCWSTR(1 as *const u16), IMAGE_ICON, GetSystemMetrics(cx), GetSystemMetrics(cy), LR_DEFAULTCOLOR | LR_SHARED)
                .ok()
                .map(|h| HICON(h.0))
        };
        let fallback = || LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        (load(SM_CXICON, SM_CYICON).unwrap_or_else(fallback), load(SM_CXSMICON, SM_CYSMICON).unwrap_or_else(fallback))
    }
}

/// 주소와 비밀번호를 묻는다. 취소하면 None.
pub fn ask_login(url: &str, note: &str) -> Option<(String, String)> {
    unsafe {
        let inst = GetModuleHandleW(None).ok()?;
        let class = w!("DeullakLogin");
        let (icon, icon_sm) = app_icons();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(login_proc),
            hInstance: inst.into(),
            hIcon: icon,
            hIconSm: icon_sm,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as isize as *mut _),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let s = GetDpiForSystem() as f32 / 96.0;
        let px = |v: i32| (v as f32 * s) as i32;
        let (w, h) = (px(460), px(if note.is_empty() { 200 } else { 250 }));
        let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
        let hwnd = CreateWindowExW(
            WS_EX_DLGMODALFRAME | WS_EX_TOPMOST,
            class,
            &HSTRING::from(title()),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .ok()?;
        let font = CreateFontW(-px(15), 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
                               CLEARTYPE_QUALITY, (FF_SWISS.0 | VARIABLE_PITCH.0) as u32, w!("Malgun Gothic"));
        let child = |cls: PCWSTR, text: &str, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, id: i32| -> HWND {
            let hw = CreateWindowExW(
                if cls == w!("EDIT") { WS_EX_CLIENTEDGE } else { WINDOW_EX_STYLE(0) },
                cls,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | style,
                px(x),
                px(y),
                px(w),
                px(h),
                Some(hwnd),
                Some(HMENU(id as isize as *mut _)),
                Some(inst.into()),
                None,
            )
            .unwrap_or_default();
            SendMessageW(hw, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            hw
        };
        let mut top = 16;
        if !note.is_empty() {
            child(w!("STATIC"), note, WINDOW_STYLE(0), 16, top, 420, 44, -1);
            top += 50;
        }
        let tr = crate::lang::t;
        child(w!("STATIC"), tr("호스트 주소", "Address"), WINDOW_STYLE(0), 16, top + 4, 90, 22, -1);
        let eu = child(w!("EDIT"), if url.is_empty() { "https://" } else { url }, WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 110, top, 320, 26, 100);
        child(w!("STATIC"), tr("비밀번호", "Password"), WINDOW_STYLE(0), 16, top + 40, 90, 22, -1);
        let ep = child(w!("EDIT"), "", WS_TABSTOP | WINDOW_STYLE((ES_PASSWORD | ES_AUTOHSCROLL) as u32), 110, top + 36, 320, 26, 101);
        child(w!("BUTTON"), tr("접속", "Connect"), WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), 230, top + 80, 96, 30, IDOK.0);
        child(w!("BUTTON"), tr("취소", "Cancel"), WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 334, top + 80, 96, 30, IDCANCEL.0);
        EDITS.with(|e| *e.borrow_mut() = (eu, ep));
        RESULT.with(|r| *r.borrow_mut() = None);
        let _ = SetFocus(Some(if url.is_empty() { eu } else { ep }));
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if IsDialogMessageW(hwnd, &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DeleteObject(font.into());
        RESULT.with(|r| r.borrow_mut().take())
    }
}
