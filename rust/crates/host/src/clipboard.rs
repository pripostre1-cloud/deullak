//! 호스트 클립보드 (host/clipboard.py 이식): 글자(CF_UNICODETEXT)와 탐색기 파일 목록(CF_HDROP).
//!
//! 클립보드는 창을 가진 스레드 하나에서만 다룬다 (숨은 창 + 명령 통로). 우리가 바꾼 순번을 기억해서
//! 그 변경은 뷰어로 되돌려 보내지 않는다.
//! TODO(M7): 시스템 모드(SYSTEM)에서는 탐색기와 파일 목록을 주고받지 못하므로 사용자 권한 도우미(--clip-helper)로

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::Arc;

use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const MAX_TEXT: usize = 1_000_000;

enum Cmd {
    GetText(tokio::sync::oneshot::Sender<Option<String>>),
    SetText(String, tokio::sync::oneshot::Sender<bool>),
    GetFiles(tokio::sync::oneshot::Sender<Option<Vec<String>>>),
    SetFiles(Vec<String>, tokio::sync::oneshot::Sender<bool>),
}

#[derive(Clone)]
pub struct Clipboard {
    tx: Sender<Cmd>,
    own_seq: Arc<AtomicU32>,
}

impl Clipboard {
    pub fn start() -> Clipboard {
        let (tx, rx) = channel::<Cmd>();
        let own_seq = Arc::new(AtomicU32::new(0));
        let own = own_seq.clone();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || unsafe {
                // NULL 소유자로 EmptyClipboard 하면 SetClipboardData가 실패할 수 있어서 숨은 창을 만든다.
                // 메시지 전용 창(HWND_MESSAGE)이 소유한 파일 목록은 탐색기가 '붙여넣기'는 띄우지만 실제로 붙여넣지 못한다
                // → 보이지 않는 보통 창 (파이썬 호스트와 같음)
                let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), None, WINDOW_STYLE(0), 0, 0, 0, 0, None, None, None, None)
                    .unwrap_or_default();
                loop {
                    // 클립보드를 가진 창은 다른 프로그램이 보내는 메시지에 바로 답해야 한다.
                    // (명령만 기다리며 메시지를 처리하지 않으면, 탐색기가 붙여넣는 도중 이 창의 답을 기다리다 아무것도 붙여넣지 못한다)
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let c = match rx.recv_timeout(std::time::Duration::from_millis(5)) {
                        Ok(c) => c,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    match c {
                        Cmd::GetText(r) => {
                            let _ = r.send(get_text(hwnd));
                        }
                        Cmd::SetText(t, r) => {
                            let ok = set_text(hwnd, &t);
                            own.store(GetClipboardSequenceNumber(), Ordering::Relaxed);
                            let _ = r.send(ok);
                        }
                        Cmd::GetFiles(r) => {
                            let _ = r.send(get_files(hwnd));
                        }
                        Cmd::SetFiles(p, r) => {
                            let ok = set_files(hwnd, &p);
                            own.store(GetClipboardSequenceNumber(), Ordering::Relaxed);
                            let _ = r.send(ok);
                        }
                    }
                }
            })
            .expect("clipboard thread");
        Clipboard { tx, own_seq }
    }

    pub fn sequence() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    /// 이 순번의 변경은 우리가 한 것인지 (원격에서 받은 것을 넣은 것)
    pub fn changed_by_us(&self, seq: u32) -> bool {
        seq == self.own_seq.load(Ordering::Relaxed)
    }

    pub async fn get_text(&self) -> Option<String> {
        let (t, r) = tokio::sync::oneshot::channel();
        self.tx.send(Cmd::GetText(t)).ok()?;
        r.await.ok().flatten()
    }

    pub async fn set_text(&self, s: String) -> bool {
        if test_no_clipboard() {
            crate::info!("시험: 클립보드에 글자 {}자 (넣지 않음)", s.chars().count());
            return true;
        }
        let (t, r) = tokio::sync::oneshot::channel();
        if self.tx.send(Cmd::SetText(s, t)).is_err() {
            return false;
        }
        r.await.unwrap_or(false)
    }

    pub async fn get_files(&self) -> Option<Vec<String>> {
        let (t, r) = tokio::sync::oneshot::channel();
        self.tx.send(Cmd::GetFiles(t)).ok()?;
        r.await.ok().flatten()
    }

    pub async fn set_files(&self, p: Vec<String>) -> bool {
        if test_no_clipboard() {
            crate::info!("시험: 클립보드에 파일 {}개 (넣지 않음)", p.len());
            return true;
        }
        let (t, r) = tokio::sync::oneshot::channel();
        if self.tx.send(Cmd::SetFiles(p, t)).is_err() {
            return false;
        }
        r.await.unwrap_or(false)
    }
}

/// 시험용 (RH_TEST_NO_CLIPBOARD): 이 PC 클립보드를 바꾸지 않는다
fn test_no_clipboard() -> bool {
    std::env::var_os("RH_TEST_NO_CLIPBOARD").is_some()
}

unsafe fn open(hwnd: HWND) -> bool {
    for _ in 0..10 {
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

unsafe fn get_text(hwnd: HWND) -> Option<String> {
    unsafe {
        IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).ok()?;
        if !open(hwnd) {
            return None;
        }
        let mut out = None;
        if let Ok(h) = GetClipboardData(CF_UNICODETEXT.0 as u32) {
            let hg = HGLOBAL(h.0);
            let p = GlobalLock(hg) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while n < MAX_TEXT && *p.add(n) != 0 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                let _ = GlobalUnlock(hg);
            }
        }
        let _ = CloseClipboard();
        out
    }
}

unsafe fn set_text(hwnd: HWND, text: &str) -> bool {
    unsafe {
        let w: Vec<u16> = text.chars().take(MAX_TEXT).collect::<String>().encode_utf16().chain(std::iter::once(0)).collect();
        let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) else { return false };
        let p = GlobalLock(hg) as *mut u16;
        if p.is_null() {
            let _ = GlobalFree(Some(hg));
            return false;
        }
        std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        let _ = GlobalUnlock(hg);
        if !open(hwnd) {
            let _ = GlobalFree(Some(hg));
            return false;
        }
        let _ = EmptyClipboard();
        let ok = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hg.0))).is_ok();
        if !ok {
            let _ = GlobalFree(Some(hg));
        }
        let _ = CloseClipboard();
        ok
    }
}

unsafe fn get_files(hwnd: HWND) -> Option<Vec<String>> {
    unsafe {
        IsClipboardFormatAvailable(CF_HDROP.0 as u32).ok()?;
        if !open(hwnd) {
            return None;
        }
        let mut out = Vec::new();
        if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
            let hd = HDROP(h.0);
            let n = DragQueryFileW(hd, 0xFFFF_FFFF, None);
            for i in 0..n {
                let len = DragQueryFileW(hd, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                let got = DragQueryFileW(hd, i, Some(&mut buf)) as usize;
                out.push(String::from_utf16_lossy(&buf[..got.min(len)]));
            }
        }
        let _ = CloseClipboard();
        if out.is_empty() { None } else { Some(out) }
    }
}

/// 파일 목록을 '복사'로 넣는다 (탐색기에서 붙여넣으면 복사됨)
unsafe fn set_files(hwnd: HWND, paths: &[String]) -> bool {
    unsafe {
        let mut names: Vec<u16> = Vec::new();
        for p in paths {
            names.extend(p.encode_utf16());
            names.push(0);
        }
        names.push(0);
        let hdr = std::mem::size_of::<DROPFILES>();
        let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, hdr + names.len() * 2) else { return false };
        let p = GlobalLock(hg) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(hg));
            return false;
        }
        let df = DROPFILES { pFiles: hdr as u32, pt: POINT::default(), fNC: FALSE, fWide: TRUE };
        std::ptr::write_unaligned(p as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(names.as_ptr() as *const u8, p.add(hdr), names.len() * 2);
        let _ = GlobalUnlock(hg);
        let Ok(he) = GlobalAlloc(GMEM_MOVEABLE, 4) else {
            let _ = GlobalFree(Some(hg));
            return false;
        };
        let pe = GlobalLock(he) as *mut u32;
        if !pe.is_null() {
            *pe = 1; // DROPEFFECT_COPY
            let _ = GlobalUnlock(he);
        }
        if !open(hwnd) {
            let _ = GlobalFree(Some(hg));
            let _ = GlobalFree(Some(he));
            return false;
        }
        let _ = EmptyClipboard();
        let ok = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hg.0))).is_ok();
        if !ok {
            let _ = GlobalFree(Some(hg));
        }
        let fmt = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        if !ok || fmt == 0 || SetClipboardData(fmt, Some(HANDLE(he.0))).is_err() {
            let _ = GlobalFree(Some(he));
        }
        let _ = CloseClipboard();
        ok
    }
}
