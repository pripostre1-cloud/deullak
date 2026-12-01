"""SDL 스캔코드(USB HID 사용 코드) → 브라우저 KeyboardEvent.code 이름 (호스트가 받는 키 이름)."""
from __future__ import annotations

import sdl2 as S


def _build() -> dict[int, str]:
    m: dict[int, str] = {}
    for i, ch in enumerate("ABCDEFGHIJKLMNOPQRSTUVWXYZ"):
        m[S.SDL_SCANCODE_A + i] = "Key" + ch
    for i, d in enumerate("1234567890"):
        m[S.SDL_SCANCODE_1 + i] = "Digit" + d
    for i in range(12):
        m[S.SDL_SCANCODE_F1 + i] = f"F{i + 1}"
        m[S.SDL_SCANCODE_F13 + i] = f"F{i + 13}"
    for i, d in enumerate("123456789"):
        m[S.SDL_SCANCODE_KP_1 + i] = "Numpad" + d
    named = {
        "KP_0": "Numpad0", "RETURN": "Enter", "ESCAPE": "Escape", "BACKSPACE": "Backspace", "TAB": "Tab",
        "SPACE": "Space", "MINUS": "Minus", "EQUALS": "Equal", "LEFTBRACKET": "BracketLeft",
        "RIGHTBRACKET": "BracketRight", "BACKSLASH": "Backslash", "SEMICOLON": "Semicolon",
        "APOSTROPHE": "Quote", "GRAVE": "Backquote", "COMMA": "Comma", "PERIOD": "Period", "SLASH": "Slash",
        "CAPSLOCK": "CapsLock", "PRINTSCREEN": "PrintScreen", "SCROLLLOCK": "ScrollLock", "PAUSE": "Pause",
        "INSERT": "Insert", "HOME": "Home", "PAGEUP": "PageUp", "DELETE": "Delete", "END": "End",
        "PAGEDOWN": "PageDown", "RIGHT": "ArrowRight", "LEFT": "ArrowLeft", "DOWN": "ArrowDown", "UP": "ArrowUp",
        "NUMLOCKCLEAR": "NumLock", "KP_DIVIDE": "NumpadDivide", "KP_MULTIPLY": "NumpadMultiply",
        "KP_MINUS": "NumpadSubtract", "KP_PLUS": "NumpadAdd", "KP_ENTER": "NumpadEnter",
        "KP_PERIOD": "NumpadDecimal", "KP_EQUALS": "NumpadEqual", "NONUSBACKSLASH": "IntlBackslash",
        "APPLICATION": "ContextMenu", "INTERNATIONAL1": "IntlRo", "INTERNATIONAL3": "IntlYen",
        "LANG1": "Lang1", "LANG2": "Lang2",  # 한/영, 한자
        "LCTRL": "ControlLeft", "LSHIFT": "ShiftLeft", "LALT": "AltLeft", "LGUI": "MetaLeft",
        "RCTRL": "ControlRight", "RSHIFT": "ShiftRight", "RALT": "AltRight", "RGUI": "MetaRight",
        "MUTE": "AudioVolumeMute", "VOLUMEUP": "AudioVolumeUp", "VOLUMEDOWN": "AudioVolumeDown",
        "AUDIONEXT": "MediaTrackNext", "AUDIOPREV": "MediaTrackPrevious", "AUDIOSTOP": "MediaStop",
        "AUDIOPLAY": "MediaPlayPause", "AC_BACK": "BrowserBack", "AC_FORWARD": "BrowserForward",
    }
    for name, code in named.items():
        sc = getattr(S, "SDL_SCANCODE_" + name, None)
        if sc is not None:
            m[sc] = code
    return m


SDL_TO_CODE = _build()
