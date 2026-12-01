//! Windows 키 (가상키, 스캔코드, 확장키) → 브라우저 KeyboardEvent.code 이름 (호스트가 받는 키 이름).
//! 표는 host/winput.py의 SCANCODES/VKEYS를 거꾸로 한 것.

/// 스캔코드로 보내면 잘 안 되는 키는 가상키로 구분한다 (호스트도 가상키로 주입).
fn by_vk(vk: u32) -> Option<&'static str> {
    Some(match vk {
        0x2C => "PrintScreen",
        0x13 => "Pause",
        0x90 => "NumLock",
        0x15 => "Lang1", // 한/영
        0x19 => "Lang2", // 한자
        0xAD => "AudioVolumeMute",
        0xAE => "AudioVolumeDown",
        0xAF => "AudioVolumeUp",
        0xB0 => "MediaTrackNext",
        0xB1 => "MediaTrackPrevious",
        0xB2 => "MediaStop",
        0xB3 => "MediaPlayPause",
        0xA6 => "BrowserBack",
        0xA7 => "BrowserForward",
        _ => return None,
    })
}

const SCAN: &[(u32, bool, &str)] = &[
    (0x01, false, "Escape"), (0x02, false, "Digit1"), (0x03, false, "Digit2"), (0x04, false, "Digit3"),
    (0x05, false, "Digit4"), (0x06, false, "Digit5"), (0x07, false, "Digit6"), (0x08, false, "Digit7"),
    (0x09, false, "Digit8"), (0x0A, false, "Digit9"), (0x0B, false, "Digit0"), (0x0C, false, "Minus"),
    (0x0D, false, "Equal"), (0x0E, false, "Backspace"), (0x0F, false, "Tab"), (0x10, false, "KeyQ"),
    (0x11, false, "KeyW"), (0x12, false, "KeyE"), (0x13, false, "KeyR"), (0x14, false, "KeyT"),
    (0x15, false, "KeyY"), (0x16, false, "KeyU"), (0x17, false, "KeyI"), (0x18, false, "KeyO"),
    (0x19, false, "KeyP"), (0x1A, false, "BracketLeft"), (0x1B, false, "BracketRight"), (0x1C, false, "Enter"),
    (0x1D, false, "ControlLeft"), (0x1E, false, "KeyA"), (0x1F, false, "KeyS"), (0x20, false, "KeyD"),
    (0x21, false, "KeyF"), (0x22, false, "KeyG"), (0x23, false, "KeyH"), (0x24, false, "KeyJ"),
    (0x25, false, "KeyK"), (0x26, false, "KeyL"), (0x27, false, "Semicolon"), (0x28, false, "Quote"),
    (0x29, false, "Backquote"), (0x2A, false, "ShiftLeft"), (0x2B, false, "Backslash"), (0x2C, false, "KeyZ"),
    (0x2D, false, "KeyX"), (0x2E, false, "KeyC"), (0x2F, false, "KeyV"), (0x30, false, "KeyB"),
    (0x31, false, "KeyN"), (0x32, false, "KeyM"), (0x33, false, "Comma"), (0x34, false, "Period"),
    (0x35, false, "Slash"), (0x36, false, "ShiftRight"), (0x37, false, "NumpadMultiply"), (0x38, false, "AltLeft"),
    (0x39, false, "Space"), (0x3A, false, "CapsLock"), (0x3B, false, "F1"), (0x3C, false, "F2"),
    (0x3D, false, "F3"), (0x3E, false, "F4"), (0x3F, false, "F5"), (0x40, false, "F6"), (0x41, false, "F7"),
    (0x42, false, "F8"), (0x43, false, "F9"), (0x44, false, "F10"), (0x46, false, "ScrollLock"),
    (0x47, false, "Numpad7"), (0x48, false, "Numpad8"), (0x49, false, "Numpad9"), (0x4A, false, "NumpadSubtract"),
    (0x4B, false, "Numpad4"), (0x4C, false, "Numpad5"), (0x4D, false, "Numpad6"), (0x4E, false, "NumpadAdd"),
    (0x4F, false, "Numpad1"), (0x50, false, "Numpad2"), (0x51, false, "Numpad3"), (0x52, false, "Numpad0"),
    (0x53, false, "NumpadDecimal"), (0x56, false, "IntlBackslash"), (0x57, false, "F11"), (0x58, false, "F12"),
    (0x64, false, "F13"), (0x65, false, "F14"), (0x66, false, "F15"), (0x67, false, "F16"), (0x68, false, "F17"),
    (0x69, false, "F18"), (0x6A, false, "F19"), (0x6B, false, "F20"), (0x6C, false, "F21"), (0x6D, false, "F22"),
    (0x6E, false, "F23"), (0x76, false, "F24"), (0x70, false, "KanaMode"), (0x73, false, "IntlRo"),
    (0x79, false, "Convert"), (0x7B, false, "NonConvert"), (0x7D, false, "IntlYen"), (0x59, false, "NumpadEqual"),
    (0x1C, true, "NumpadEnter"), (0x1D, true, "ControlRight"), (0x35, true, "NumpadDivide"), (0x38, true, "AltRight"),
    (0x47, true, "Home"), (0x48, true, "ArrowUp"), (0x49, true, "PageUp"), (0x4B, true, "ArrowLeft"),
    (0x4D, true, "ArrowRight"), (0x4F, true, "End"), (0x50, true, "ArrowDown"), (0x51, true, "PageDown"),
    (0x52, true, "Insert"), (0x53, true, "Delete"), (0x5B, true, "MetaLeft"), (0x5C, true, "MetaRight"),
    (0x5D, true, "ContextMenu"),
];

pub fn code(vk: u32, scan: u32, ext: bool) -> Option<&'static str> {
    if let Some(c) = by_vk(vk) {
        return Some(c);
    }
    SCAN.iter().find(|(s, e, _)| *s == scan && *e == ext).map(|(_, _, c)| *c)
}
