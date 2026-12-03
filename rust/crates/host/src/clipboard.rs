//! 호스트 클립보드 (host/clipboard.py 이식): 글자(CF_UNICODETEXT)와 탐색기 파일 목록(CF_HDROP).
//!
//! 클립보드는 창을 가진 스레드 하나에서만 다룬다 (숨은 창 + 명령 통로). 우리가 바꾼 순번을 기억해서
//! 그 변경은 뷰어로 되돌려 보내지 않는다.
//!
//! 시스템 모드(SYSTEM)는 탐색기와 파일 목록을 주고받지 못한다 (SYSTEM이 넣은 목록은 탐색기가 붙여넣지 못하고,
//! 탐색기가 복사한 목록은 SYSTEM이 받지 못함). 그래서 파일 목록은 사용자 권한 도우미(Deullak.exe --clip-helper)를
//! 잠깐 띄워서 대신 한다. 글자는 SYSTEM으로도 된다.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
/// 뷰어에서 받아 넣은 것을 되돌려 보내지 않으려고 기억해 두는 시간
const ECHO_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// 뷰어에서 받아 이 PC 클립보드에 넣은 것. 넣은 직후 감시가 그 변경을 뷰어로 되돌려 보내지 않게 잠깐만 기억한다.
/// (예전에는 '마지막으로 주고받은 것과 같으면 보내지 않음'이어서, 이 PC에서 같은 경로의 파일을 다시 복사하면 —
///  예: 새로 빌드한 dist\Deullak.exe — 호스트가 다시 시작할 때까지 접속 기기로 넘어가지 않았다)
pub struct Echo<T>(std::sync::Mutex<Option<(T, std::time::Instant)>>);

impl<T: PartialEq> Echo<T> {
    pub fn new() -> Self {
        Echo(std::sync::Mutex::new(None))
    }

    pub fn put(&self, v: T) {
        *self.0.lock().unwrap() = Some((v, std::time::Instant::now()));
    }

    /// 방금 뷰어에서 받아 넣은 것과 같은지
    pub fn is_echo(&self, v: &T) -> bool {
        self.is_echo_at(v, std::time::Instant::now())
    }

    fn is_echo_at(&self, v: &T, now: std::time::Instant) -> bool {
        matches!(&*self.0.lock().unwrap(), Some((p, t)) if p == v && now.saturating_duration_since(*t) < ECHO_WINDOW)
    }
}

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
    /// 도우미가 파일 목록을 넣는 중 (끝나서 순번을 기억할 때까지 감시가 그 변경을 건너뛰게)
    setting: Arc<AtomicBool>,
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
        Clipboard { tx, own_seq, setting: Arc::new(AtomicBool::new(false)) }
    }

    /// 도우미가 클립보드에 넣는 중인지
    pub fn setting(&self) -> bool {
        self.setting.load(Ordering::SeqCst)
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
        if crate::user::is_system() {
            unsafe {
                // SYSTEM에게 파일 목록 형식이 안 보일 수도 있으니, 글자가 있을 때만 바로 '없음'
                if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_err() && IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() {
                    return None;
                }
            }
            let r = tokio::task::spawn_blocking(|| helper("get", &[])).await.ok().flatten()?;
            return serde_json::from_value(r["paths"].clone()).ok().flatten();
        }
        let (t, r) = tokio::sync::oneshot::channel();
        self.tx.send(Cmd::GetFiles(t)).ok()?;
        r.await.ok().flatten()
    }

    pub async fn set_files(&self, p: Vec<String>) -> bool {
        if test_no_clipboard() {
            crate::info!("시험: 클립보드에 파일 {}개 (넣지 않음)", p.len());
            return true;
        }
        if crate::user::is_system() {
            self.setting.store(true, Ordering::SeqCst);
            let ok = tokio::task::spawn_blocking(move || helper("set", &p))
                .await
                .ok()
                .flatten()
                .and_then(|r| r["ok"].as_bool())
                .unwrap_or(false);
            self.own_seq.store(Self::sequence(), Ordering::Relaxed);
            self.setting.store(false, Ordering::SeqCst);
            return ok;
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

/// 사용자 권한 도우미로 파일 목록 읽기(get)/넣기(set). 데이터는 사용자 임시 폴더의 json 파일로 주고받는다.
fn helper(op: &str, paths: &[String]) -> Option<serde_json::Value> {
    let dir = crate::files::clip_files_dir();
    // (사용자 폴더 안이라, 링크로 바뀌어 있으면 SYSTEM이 엉뚱한 곳에 쓰게 되므로 쓰지 않는다)
    if !crate::files::no_links(&dir) {
        crate::warn!("클립보드 도우미: 폴더 경로에 링크가 있어서 쓰지 않음 ({})", dir.display());
        return None;
    }
    std::fs::create_dir_all(&dir).ok()?;
    if !crate::files::no_links(&dir) {
        return None;
    }
    let f = dir.join(format!("_helper_{}.json", crate::config::token(6)));
    let out = std::path::PathBuf::from(format!("{}.out", f.display()));
    let r = (|| {
        std::fs::write(&f, serde_json::to_string(paths).ok()?).ok()?;
        let exe = std::env::current_exe().ok()?;
        let cmd = format!("\"{}\" --clip-helper {op} \"{}\"", exe.display(), f.display());
        match crate::user::run_as_user(&cmd, Some(std::time::Duration::from_secs(15))) {
            Ok(Some(0)) => {}
            other => {
                crate::warn!("클립보드 도우미({op}) 실패: {other:?}");
                return None;
            }
        }
        serde_json::from_str(&std::fs::read_to_string(&out).ok()?).ok()
    })();
    let _ = std::fs::remove_file(&f);
    let _ = std::fs::remove_file(&out);
    r
}

/// 도우미 (Deullak.exe --clip-helper get|set <json 파일>, 사용자 권한으로 실행됨).
/// set: json = 경로 목록 → 클립보드에 '복사'로 / get: 클립보드의 파일 목록. 결과는 <json 파일>.out
pub fn helper_main(op: &str, path: &str) -> i32 {
    unsafe {
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), None, WINDOW_STYLE(0), 0, 0, 0, 0, None, None, None, None)
            .unwrap_or_default();
        let res = match op {
            "set" => {
                let paths: Vec<String> =
                    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                serde_json::json!({"ok": !paths.is_empty() && set_files(hwnd, &paths)})
            }
            "get" => serde_json::json!({"paths": get_files(hwnd)}),
            _ => serde_json::json!({"error": format!("모르는 명령: {op}")}),
        };
        let ok = std::fs::write(format!("{path}.out"), res.to_string()).is_ok();
        let _ = DestroyWindow(hwnd);
        if ok { 0 } else { 1 }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn echo_only_right_after_put() {
        let e = Echo::new();
        let files = vec![r"C:\a\Deullak.exe".to_string()];
        assert!(!e.is_echo(&files));
        e.put(files.clone());
        assert!(e.is_echo(&files));
        assert!(!e.is_echo(&vec![r"C:\b.txt".to_string()]));
        // 잠시 뒤 이 PC에서 같은 파일을 다시 복사함 → 되돌림이 아니라 새 복사
        assert!(!e.is_echo_at(&files, Instant::now() + ECHO_WINDOW + Duration::from_millis(1)));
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
