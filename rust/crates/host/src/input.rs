//! 입력 주입 (host/winput.py 이식): 뷰어가 보낸 키·마우스를 SendInput으로 이 PC에 넣는다.
//!
//! - 키 이름은 브라우저 KeyboardEvent.code (뷰어들이 모두 이 이름으로 보낸다) → 스캔코드. 스캔코드로 잘 안 먹는
//!   키(PrintScreen, 한/영, 볼륨 등)는 가상키 코드로.
//! - 입력 전용 스레드 하나가 입력 데스크톱(잠금 화면·UAC 포함)을 따라가면서 처리한다.
//! - 눌린 키·버튼을 기억했다가 접속이 끊기면 모두 뗀다 (원격 PC에 키가 눌린 채 남지 않게).

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::desktop::DesktopFollower;

/// (스캔코드, 확장키)
fn scancode(code: &str) -> Option<(u16, bool)> {
    Some(match code {
        "Escape" => (0x01, false),
        "Digit1" => (0x02, false),
        "Digit2" => (0x03, false),
        "Digit3" => (0x04, false),
        "Digit4" => (0x05, false),
        "Digit5" => (0x06, false),
        "Digit6" => (0x07, false),
        "Digit7" => (0x08, false),
        "Digit8" => (0x09, false),
        "Digit9" => (0x0A, false),
        "Digit0" => (0x0B, false),
        "Minus" => (0x0C, false),
        "Equal" => (0x0D, false),
        "Backspace" => (0x0E, false),
        "Tab" => (0x0F, false),
        "KeyQ" => (0x10, false),
        "KeyW" => (0x11, false),
        "KeyE" => (0x12, false),
        "KeyR" => (0x13, false),
        "KeyT" => (0x14, false),
        "KeyY" => (0x15, false),
        "KeyU" => (0x16, false),
        "KeyI" => (0x17, false),
        "KeyO" => (0x18, false),
        "KeyP" => (0x19, false),
        "BracketLeft" => (0x1A, false),
        "BracketRight" => (0x1B, false),
        "Enter" => (0x1C, false),
        "ControlLeft" => (0x1D, false),
        "KeyA" => (0x1E, false),
        "KeyS" => (0x1F, false),
        "KeyD" => (0x20, false),
        "KeyF" => (0x21, false),
        "KeyG" => (0x22, false),
        "KeyH" => (0x23, false),
        "KeyJ" => (0x24, false),
        "KeyK" => (0x25, false),
        "KeyL" => (0x26, false),
        "Semicolon" => (0x27, false),
        "Quote" => (0x28, false),
        "Backquote" => (0x29, false),
        "ShiftLeft" => (0x2A, false),
        "Backslash" => (0x2B, false),
        "KeyZ" => (0x2C, false),
        "KeyX" => (0x2D, false),
        "KeyC" => (0x2E, false),
        "KeyV" => (0x2F, false),
        "KeyB" => (0x30, false),
        "KeyN" => (0x31, false),
        "KeyM" => (0x32, false),
        "Comma" => (0x33, false),
        "Period" => (0x34, false),
        "Slash" => (0x35, false),
        "ShiftRight" => (0x36, false),
        "NumpadMultiply" => (0x37, false),
        "AltLeft" => (0x38, false),
        "Space" => (0x39, false),
        "CapsLock" => (0x3A, false),
        "F1" => (0x3B, false),
        "F2" => (0x3C, false),
        "F3" => (0x3D, false),
        "F4" => (0x3E, false),
        "F5" => (0x3F, false),
        "F6" => (0x40, false),
        "F7" => (0x41, false),
        "F8" => (0x42, false),
        "F9" => (0x43, false),
        "F10" => (0x44, false),
        "ScrollLock" => (0x46, false),
        "Numpad7" => (0x47, false),
        "Numpad8" => (0x48, false),
        "Numpad9" => (0x49, false),
        "NumpadSubtract" => (0x4A, false),
        "Numpad4" => (0x4B, false),
        "Numpad5" => (0x4C, false),
        "Numpad6" => (0x4D, false),
        "NumpadAdd" => (0x4E, false),
        "Numpad1" => (0x4F, false),
        "Numpad2" => (0x50, false),
        "Numpad3" => (0x51, false),
        "Numpad0" => (0x52, false),
        "NumpadDecimal" => (0x53, false),
        "IntlBackslash" => (0x56, false),
        "F11" => (0x57, false),
        "F12" => (0x58, false),
        "F13" => (0x64, false),
        "F14" => (0x65, false),
        "F15" => (0x66, false),
        "F16" => (0x67, false),
        "F17" => (0x68, false),
        "F18" => (0x69, false),
        "F19" => (0x6A, false),
        "F20" => (0x6B, false),
        "F21" => (0x6C, false),
        "F22" => (0x6D, false),
        "F23" => (0x6E, false),
        "F24" => (0x76, false),
        "KanaMode" => (0x70, false),
        "IntlRo" => (0x73, false),
        "Convert" => (0x79, false),
        "NonConvert" => (0x7B, false),
        "IntlYen" => (0x7D, false),
        "NumpadEqual" => (0x59, false),
        // 확장키 (E0 접두)
        "NumpadEnter" => (0x1C, true),
        "ControlRight" => (0x1D, true),
        "NumpadDivide" => (0x35, true),
        "AltRight" => (0x38, true),
        "Home" => (0x47, true),
        "ArrowUp" => (0x48, true),
        "PageUp" => (0x49, true),
        "ArrowLeft" => (0x4B, true),
        "ArrowRight" => (0x4D, true),
        "End" => (0x4F, true),
        "ArrowDown" => (0x50, true),
        "PageDown" => (0x51, true),
        "Insert" => (0x52, true),
        "Delete" => (0x53, true),
        "MetaLeft" | "OSLeft" => (0x5B, true),
        "MetaRight" | "OSRight" => (0x5C, true),
        "ContextMenu" => (0x5D, true),
        _ => return None,
    })
}

/// 스캔코드로 잘 안 먹는 키 → (가상키, 확장키)
fn vkey(code: &str) -> Option<(u16, bool)> {
    Some(match code {
        "PrintScreen" => (0x2C, true),
        "Pause" => (0x13, false),
        "NumLock" => (0x90, true),
        "Lang1" | "HangulMode" => (0x15, false), // 한/영
        "Lang2" | "Hanja" => (0x19, false),      // 한자
        "AudioVolumeMute" => (0xAD, true),
        "AudioVolumeDown" => (0xAE, true),
        "AudioVolumeUp" => (0xAF, true),
        "MediaTrackNext" => (0xB0, true),
        "MediaTrackPrevious" => (0xB1, true),
        "MediaStop" => (0xB2, true),
        "MediaPlayPause" => (0xB3, true),
        "BrowserBack" => (0xA6, true),
        "BrowserForward" => (0xA7, true),
        // 아무 일도 안 하는 키: Ctrl/Alt/Shift만 눌렀다 뗀 것으로 보여 메뉴·언어 전환이 뜨는 것을 막는다
        "MaskKey" => (0xE8, false),
        _ => return None,
    })
}

fn send(inputs: &[INPUT]) {
    if !inputs.is_empty() {
        unsafe {
            SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn key(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn key_input(code: &str, down: bool) -> Option<INPUT> {
    let up = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    if let Some((vk, ext)) = vkey(code) {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        return Some(key(vk, scan, up | if ext { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) }));
    }
    let (scan, ext) = scancode(code)?;
    Some(key(0, scan, up | KEYEVENTF_SCANCODE | if ext { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) }))
}

/// 꺼진 화면을 켜려고 넣는 빈 입력 (awake.rs)
pub fn nudge(how: crate::awake::Poke) {
    match how {
        crate::awake::Poke::Mouse => send(&[mouse(MOUSEEVENTF_MOVE, 0, 0, 0)]),
        crate::awake::Poke::Key => send(&[key_input("MaskKey", true), key_input("MaskKey", false)].map(|k| k.expect("MaskKey"))),
    }
}

/// 가상 데스크톱 전체 (모든 모니터를 합친 사각형): (left, top, width, height)
pub fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

pub enum Cmd {
    /// 모니터 사각형(left, top, w, h) 안의 0~1 좌표
    MoveAbs((i32, i32, i32, i32), f64, f64),
    MoveRel(i32, i32),
    Button(i32, bool),
    Wheel(i32, i32),
    Key(String, bool),
    Combo(Vec<String>),
    Type(String),
    ReleaseAll,
    /// 입력 데스크톱에 붙은 이 스레드에서 실행할 일 (해상도 바꾸기 등)
    Run(Box<dyn FnOnce() + Send>),
    Quit,
}

#[derive(Default)]
struct Injector {
    keys: HashSet<String>,
    buttons: HashSet<i32>,
}

impl Injector {
    fn run(&mut self, c: Cmd) {
        match c {
            Cmd::MoveAbs((left, top, w, h), nx, ny) => {
                let px = left + (nx.clamp(0.0, 1.0) * (w - 1) as f64).round() as i32;
                let py = top + (ny.clamp(0.0, 1.0) * (h - 1) as f64).round() as i32;
                let (vx, vy, vw, vh) = virtual_screen();
                // Windows는 절대 좌표 a를 a*크기/65536 픽셀로 바꾸므로 올림으로 맞춘다
                let ax = (((px - vx) as i64 * 65536 + vw as i64 - 1) / vw.max(1) as i64) as i32;
                let ay = (((py - vy) as i64 * 65536 + vh as i64 - 1) / vh.max(1) as i64) as i32;
                send(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, ax, ay, 0)]);
            }
            Cmd::MoveRel(dx, dy) => {
                if dx != 0 || dy != 0 {
                    send(&[mouse(MOUSEEVENTF_MOVE, dx, dy, 0)]);
                }
            }
            Cmd::Button(b, down) => {
                let (d, u, x) = match b {
                    0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                    1 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                    2 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                    3 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                    4 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                    _ => return,
                };
                send(&[mouse(if down { d } else { u }, 0, 0, x)]);
                if down {
                    self.buttons.insert(b);
                } else {
                    self.buttons.remove(&b);
                }
            }
            Cmd::Wheel(dx, dy) => {
                let mut v = Vec::new();
                if dy != 0 {
                    v.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, dy));
                }
                if dx != 0 {
                    v.push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, dx));
                }
                send(&v);
            }
            Cmd::Key(code, down) => {
                if let Some(i) = key_input(&code, down) {
                    send(&[i]);
                    if down {
                        self.keys.insert(code);
                    } else {
                        self.keys.remove(&code);
                    }
                }
            }
            Cmd::Combo(codes) => {
                let mut v: Vec<INPUT> = codes.iter().filter_map(|c| key_input(c, true)).collect();
                v.extend(codes.iter().rev().filter_map(|c| key_input(c, false)));
                send(&v);
            }
            Cmd::Type(text) => {
                let mut v = Vec::new();
                for ch in text.replace("\r\n", "\n").chars() {
                    match ch {
                        '\n' => v.extend(["Enter"].iter().flat_map(|c| [key_input(c, true), key_input(c, false)]).flatten()),
                        '\t' => v.extend(["Tab"].iter().flat_map(|c| [key_input(c, true), key_input(c, false)]).flatten()),
                        _ => {
                            let mut b = [0u16; 2];
                            for cu in ch.encode_utf16(&mut b) {
                                v.push(key(0, *cu, KEYEVENTF_UNICODE));
                                v.push(key(0, *cu, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                            }
                        }
                    }
                }
                for chunk in v.chunks(200) {
                    send(chunk);
                }
            }
            Cmd::ReleaseAll => {
                for code in std::mem::take(&mut self.keys) {
                    if let Some(i) = key_input(&code, false) {
                        send(&[i]);
                    }
                }
                for b in std::mem::take(&mut self.buttons) {
                    self.run(Cmd::Button(b, false));
                }
            }
            Cmd::Run(f) => f(),
            Cmd::Quit => {}
        }
    }
}

/// 입력 전용 스레드 (보내고 바로 돌아온다). 버리면(drop) 눌린 것을 모두 떼고 끝난다.
pub struct InputThread {
    tx: Sender<Cmd>,
}

impl InputThread {
    pub fn start() -> InputThread {
        let (tx, rx): (Sender<Cmd>, Receiver<Cmd>) = channel();
        std::thread::Builder::new()
            .name("input".into())
            .spawn(move || {
                let mut desk = DesktopFollower::new("입력");
                let mut inj = Injector::default();
                while let Ok(c) = rx.recv() {
                    if matches!(c, Cmd::Quit) {
                        inj.run(Cmd::ReleaseAll);
                        break;
                    }
                    desk.follow(false, Duration::from_millis(100));
                    inj.run(c);
                }
            })
            .expect("input thread");
        InputThread { tx }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

impl Drop for InputThread {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
    }
}
