//! 시스템 키 가로채기 (저수준 키보드 훅). 뷰어 창이 앞에 있고 켜져 있을 때만
//! Win, Alt+Tab, Alt+F4, Ctrl+Esc, Ctrl+Shift+Esc, PrintScreen 등을 Windows보다 먼저 잡아서 원격으로 보낸다.
//! Win+L, Ctrl+Alt+Del은 Windows가 훅보다 먼저 처리해서 잡을 수 없다.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::*;

const VK_TAB: u32 = 0x09;
const VK_ESCAPE: u32 = 0x1B;
const VK_SPACE: u32 = 0x20;
const VK_F4: u32 = 0x73;
const VK_SNAPSHOT: u32 = 0x2C;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;
const VK_CONTROL: i32 = 0x11;

pub type KeySink = Box<dyn Fn(&'static str, bool) + Send + Sync>;

struct Grabber {
    enabled: AtomicBool,
    pid: u32,
    thread: AtomicU32,
    sink: KeySink,
    state: Mutex<(HashSet<u32>, HashSet<u32>)>, // (가로챈 키, 누른 Win 키)
}

static G: OnceLock<Grabber> = OnceLock::new();

pub fn start(sink: KeySink) {
    let pid = unsafe { GetCurrentProcessId() };
    let _ = G.set(Grabber {
        enabled: AtomicBool::new(false),
        pid,
        thread: AtomicU32::new(0),
        sink,
        state: Mutex::new((HashSet::new(), HashSet::new())),
    });
    std::thread::Builder::new()
        .name("keyhook".into())
        .spawn(|| unsafe {
            let g = G.get().unwrap();
            g.thread.store(GetCurrentThreadId(), Ordering::SeqCst);
            let hmod = GetModuleHandleW(None).ok();
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), hmod.map(|h| HINSTANCE(h.0)), 0);
            let Ok(hook) = hook else {
                crate::log!("키보드 훅을 걸지 못함");
                return;
            };
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            let _ = UnhookWindowsHookEx(hook);
        })
        .expect("hook thread");
}

pub fn set_enabled(on: bool) {
    if let Some(g) = G.get() {
        g.enabled.store(on, Ordering::SeqCst);
    }
}

pub fn stop() {
    if let Some(g) = G.get() {
        let t = g.thread.load(Ordering::SeqCst);
        if t != 0 {
            unsafe {
                let _ = PostThreadMessageW(t, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn foreground_is_ours(pid: u32) -> bool {
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return false;
        }
        let mut p = 0u32;
        GetWindowThreadProcessId(h, Some(&mut p));
        p == pid
    }
}

unsafe extern "system" fn proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        if let Some(g) = G.get() {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if kb.flags.0 & LLKHF_INJECTED.0 == 0 {
                let down = wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN;
                let vk = kb.vkCode;
                if !down || (g.enabled.load(Ordering::Relaxed) && foreground_is_ours(g.pid)) {
                    let ctrl = unsafe { GetAsyncKeyState(VK_CONTROL) } as u16 & 0x8000 != 0;
                    let alt = kb.flags.0 & LLKHF_ALTDOWN.0 != 0;
                    let mut st = g.state.lock().unwrap();
                    let grab = if !down {
                        let had = st.0.remove(&vk);
                        st.1.remove(&vk);
                        had
                    } else {
                        let grab = vk == VK_LWIN
                            || vk == VK_RWIN
                            || !st.1.is_empty()
                            || (alt && matches!(vk, VK_TAB | VK_ESCAPE | VK_F4 | VK_SPACE))
                            || (ctrl && matches!(vk, VK_ESCAPE | VK_TAB | VK_F4 | 0x57 | 0x4E | 0x54))
                            || vk == VK_SNAPSHOT;
                        if grab {
                            st.0.insert(vk);
                            if vk == VK_LWIN || vk == VK_RWIN {
                                st.1.insert(vk);
                            }
                        }
                        grab
                    };
                    drop(st);
                    if grab {
                        let ext = kb.flags.0 & LLKHF_EXTENDED.0 != 0;
                        if let Some(c) = crate::keys::code(vk, kb.scanCode, ext) {
                            (g.sink)(c, down);
                        }
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
