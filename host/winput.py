"""Windows 입력 주입 (SendInput) + 커서 위치 조회.

브라우저의 KeyboardEvent.code(물리 키 위치)를 PC/AT 스캔코드로 바꿔서 주입한다.
스캔코드로 보내면 호스트 PC의 키보드 레이아웃/IME(한글 등)가 그대로 적용된다.
"""
from __future__ import annotations

import ctypes
import logging
from ctypes import wintypes

log = logging.getLogger("remote.input")

user32 = ctypes.WinDLL("user32", use_last_error=True)

ULONG_PTR = ctypes.c_size_t

INPUT_MOUSE = 0
INPUT_KEYBOARD = 1

MOUSEEVENTF_MOVE = 0x0001
MOUSEEVENTF_LEFTDOWN = 0x0002
MOUSEEVENTF_LEFTUP = 0x0004
MOUSEEVENTF_RIGHTDOWN = 0x0008
MOUSEEVENTF_RIGHTUP = 0x0010
MOUSEEVENTF_MIDDLEDOWN = 0x0020
MOUSEEVENTF_MIDDLEUP = 0x0040
MOUSEEVENTF_XDOWN = 0x0080
MOUSEEVENTF_XUP = 0x0100
MOUSEEVENTF_WHEEL = 0x0800
MOUSEEVENTF_HWHEEL = 0x1000
MOUSEEVENTF_VIRTUALDESK = 0x4000
MOUSEEVENTF_ABSOLUTE = 0x8000

KEYEVENTF_EXTENDEDKEY = 0x0001
KEYEVENTF_KEYUP = 0x0002
KEYEVENTF_UNICODE = 0x0004
KEYEVENTF_SCANCODE = 0x0008

SM_XVIRTUALSCREEN = 76
SM_YVIRTUALSCREEN = 77
SM_CXVIRTUALSCREEN = 78
SM_CYVIRTUALSCREEN = 79


class MOUSEINPUT(ctypes.Structure):
    _fields_ = [
        ("dx", wintypes.LONG),
        ("dy", wintypes.LONG),
        ("mouseData", wintypes.DWORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ULONG_PTR),
    ]


class KEYBDINPUT(ctypes.Structure):
    _fields_ = [
        ("wVk", wintypes.WORD),
        ("wScan", wintypes.WORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ULONG_PTR),
    ]


class HARDWAREINPUT(ctypes.Structure):
    _fields_ = [("uMsg", wintypes.DWORD), ("wParamL", wintypes.WORD), ("wParamH", wintypes.WORD)]


class _INPUTUNION(ctypes.Union):
    _fields_ = [("mi", MOUSEINPUT), ("ki", KEYBDINPUT), ("hi", HARDWAREINPUT)]


class INPUT(ctypes.Structure):
    _fields_ = [("type", wintypes.DWORD), ("u", _INPUTUNION)]


class CURSORINFO(ctypes.Structure):
    _fields_ = [
        ("cbSize", wintypes.DWORD),
        ("flags", wintypes.DWORD),
        ("hCursor", wintypes.HANDLE),
        ("ptScreenPos", wintypes.POINT),
    ]


user32.SendInput.argtypes = [wintypes.UINT, ctypes.POINTER(INPUT), ctypes.c_int]
user32.SendInput.restype = wintypes.UINT
user32.GetSystemMetrics.argtypes = [ctypes.c_int]
user32.GetSystemMetrics.restype = ctypes.c_int
user32.MapVirtualKeyW.argtypes = [wintypes.UINT, wintypes.UINT]
user32.MapVirtualKeyW.restype = wintypes.UINT
user32.GetCursorInfo.argtypes = [ctypes.POINTER(CURSORINFO)]
user32.GetCursorInfo.restype = wintypes.BOOL
user32.GetCursorPos.argtypes = [ctypes.POINTER(wintypes.POINT)]
user32.GetCursorPos.restype = wintypes.BOOL


def set_dpi_awareness() -> None:
    """좌표가 실제 픽셀과 일치하도록 Per-Monitor DPI 인식 모드로 전환."""
    try:
        user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))  # PER_MONITOR_AWARE_V2
    except Exception:
        try:
            ctypes.windll.shcore.SetProcessDpiAwareness(2)
        except Exception:
            pass


# --- KeyboardEvent.code -> (스캔코드, 확장키 여부) -------------------------
SCANCODES: dict[str, tuple[int, bool]] = {
    "Escape": (0x01, False),
    "Digit1": (0x02, False), "Digit2": (0x03, False), "Digit3": (0x04, False),
    "Digit4": (0x05, False), "Digit5": (0x06, False), "Digit6": (0x07, False),
    "Digit7": (0x08, False), "Digit8": (0x09, False), "Digit9": (0x0A, False),
    "Digit0": (0x0B, False), "Minus": (0x0C, False), "Equal": (0x0D, False),
    "Backspace": (0x0E, False), "Tab": (0x0F, False),
    "KeyQ": (0x10, False), "KeyW": (0x11, False), "KeyE": (0x12, False), "KeyR": (0x13, False),
    "KeyT": (0x14, False), "KeyY": (0x15, False), "KeyU": (0x16, False), "KeyI": (0x17, False),
    "KeyO": (0x18, False), "KeyP": (0x19, False), "BracketLeft": (0x1A, False),
    "BracketRight": (0x1B, False), "Enter": (0x1C, False), "ControlLeft": (0x1D, False),
    "KeyA": (0x1E, False), "KeyS": (0x1F, False), "KeyD": (0x20, False), "KeyF": (0x21, False),
    "KeyG": (0x22, False), "KeyH": (0x23, False), "KeyJ": (0x24, False), "KeyK": (0x25, False),
    "KeyL": (0x26, False), "Semicolon": (0x27, False), "Quote": (0x28, False),
    "Backquote": (0x29, False), "ShiftLeft": (0x2A, False), "Backslash": (0x2B, False),
    "KeyZ": (0x2C, False), "KeyX": (0x2D, False), "KeyC": (0x2E, False), "KeyV": (0x2F, False),
    "KeyB": (0x30, False), "KeyN": (0x31, False), "KeyM": (0x32, False), "Comma": (0x33, False),
    "Period": (0x34, False), "Slash": (0x35, False), "ShiftRight": (0x36, False),
    "NumpadMultiply": (0x37, False), "AltLeft": (0x38, False), "Space": (0x39, False),
    "CapsLock": (0x3A, False),
    "F1": (0x3B, False), "F2": (0x3C, False), "F3": (0x3D, False), "F4": (0x3E, False),
    "F5": (0x3F, False), "F6": (0x40, False), "F7": (0x41, False), "F8": (0x42, False),
    "F9": (0x43, False), "F10": (0x44, False), "ScrollLock": (0x46, False),
    "Numpad7": (0x47, False), "Numpad8": (0x48, False), "Numpad9": (0x49, False),
    "NumpadSubtract": (0x4A, False), "Numpad4": (0x4B, False), "Numpad5": (0x4C, False),
    "Numpad6": (0x4D, False), "NumpadAdd": (0x4E, False), "Numpad1": (0x4F, False),
    "Numpad2": (0x50, False), "Numpad3": (0x51, False), "Numpad0": (0x52, False),
    "NumpadDecimal": (0x53, False), "IntlBackslash": (0x56, False),
    "F11": (0x57, False), "F12": (0x58, False),
    "F13": (0x64, False), "F14": (0x65, False), "F15": (0x66, False), "F16": (0x67, False),
    "F17": (0x68, False), "F18": (0x69, False), "F19": (0x6A, False), "F20": (0x6B, False),
    "F21": (0x6C, False), "F22": (0x6D, False), "F23": (0x6E, False), "F24": (0x76, False),
    "KanaMode": (0x70, False), "IntlRo": (0x73, False), "Convert": (0x79, False),
    "NonConvert": (0x7B, False), "IntlYen": (0x7D, False), "NumpadEqual": (0x59, False),
    # 확장키 (E0 접두)
    "NumpadEnter": (0x1C, True), "ControlRight": (0x1D, True), "NumpadDivide": (0x35, True),
    "AltRight": (0x38, True), "Home": (0x47, True), "ArrowUp": (0x48, True),
    "PageUp": (0x49, True), "ArrowLeft": (0x4B, True), "ArrowRight": (0x4D, True),
    "End": (0x4F, True), "ArrowDown": (0x50, True), "PageDown": (0x51, True),
    "Insert": (0x52, True), "Delete": (0x53, True),
    "MetaLeft": (0x5B, True), "MetaRight": (0x5C, True),
    "OSLeft": (0x5B, True), "OSRight": (0x5C, True),
    "ContextMenu": (0x5D, True),
}

# 스캔코드로 보내면 잘 안 먹는 키들은 가상키코드(VK)로 보낸다. (vk, 확장키 여부)
VKEYS: dict[str, tuple[int, bool]] = {
    "PrintScreen": (0x2C, True),
    "Pause": (0x13, False),
    "NumLock": (0x90, True),
    "Lang1": (0x15, False),  # 한/영 (VK_HANGUL)
    "Lang2": (0x19, False),  # 한자 (VK_HANJA)
    "HangulMode": (0x15, False),
    "Hanja": (0x19, False),
    "AudioVolumeMute": (0xAD, True),
    "AudioVolumeDown": (0xAE, True),
    "AudioVolumeUp": (0xAF, True),
    "MediaTrackNext": (0xB0, True),
    "MediaTrackPrevious": (0xB1, True),
    "MediaStop": (0xB2, True),
    "MediaPlayPause": (0xB3, True),
    "BrowserBack": (0xA6, True),
    "BrowserForward": (0xA7, True),
    # 아무 일도 하지 않는 키 (할당 안 된 VK 0xE8). Ctrl/Alt/Shift만 눌렀다 뗀 것으로 보이면
    # 입력 언어 전환(Alt+Shift)이나 메뉴 표시줄(Alt)이 뜰 수 있어, 사이에 끼워 넣어 막는다.
    "MaskKey": (0xE8, False),
}

_BUTTONS = {
    0: (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
    1: (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
    2: (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
    3: (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),  # XBUTTON1 (뒤로)
    4: (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),  # XBUTTON2 (앞으로)
}


def _send(inputs: list[INPUT]) -> int:
    if not inputs:
        return 0
    arr = (INPUT * len(inputs))(*inputs)
    return user32.SendInput(len(inputs), arr, ctypes.sizeof(INPUT))


def _mouse(flags: int, dx: int = 0, dy: int = 0, data: int = 0) -> INPUT:
    inp = INPUT(type=INPUT_MOUSE)
    inp.u.mi = MOUSEINPUT(dx, dy, data & 0xFFFFFFFF, flags, 0, 0)
    return inp


def _key(vk: int, scan: int, flags: int) -> INPUT:
    inp = INPUT(type=INPUT_KEYBOARD)
    inp.u.ki = KEYBDINPUT(vk, scan, flags, 0, 0)
    return inp


def virtual_screen() -> tuple[int, int, int, int]:
    return (
        user32.GetSystemMetrics(SM_XVIRTUALSCREEN),
        user32.GetSystemMetrics(SM_YVIRTUALSCREEN),
        user32.GetSystemMetrics(SM_CXVIRTUALSCREEN),
        user32.GetSystemMetrics(SM_CYVIRTUALSCREEN),
    )


def cursor_pos() -> tuple[int, int, bool, int]:
    """(x, y, 보이는지, 커서 핸들) — 물리 픽셀 기준 가상 데스크톱 좌표. 핸들이 바뀌면 커서 모양이 바뀐 것."""
    ci = CURSORINFO()
    ci.cbSize = ctypes.sizeof(CURSORINFO)
    if user32.GetCursorInfo(ctypes.byref(ci)):
        return ci.ptScreenPos.x, ci.ptScreenPos.y, bool(ci.flags & 1), int(ci.hCursor or 0)
    pt = wintypes.POINT()
    user32.GetCursorPos(ctypes.byref(pt))
    return pt.x, pt.y, True, 0


class InputThread:
    """입력 주입 전용 스레드.

    SendInput은 '입력 데스크톱'에 붙은 스레드에서만 먹힌다. 시스템 모드에서는 잠금 화면/UAC 창(Winlogon
    데스크톱)으로 바뀔 수 있으므로, 이 스레드가 입력 데스크톱을 따라가면서 호출을 대신 실행한다.
    사용법은 InputInjector와 같다 (inp.move_abs(...) 등) — 호출은 큐에 넣고 바로 돌아온다.
    """

    _METHODS = {"move_abs", "move_rel", "button", "wheel", "key", "combo", "type_text", "release_all"}

    def __init__(self) -> None:
        import queue
        import threading

        self.inj = InputInjector()
        self.q: queue.SimpleQueue = queue.SimpleQueue()
        self.thread = threading.Thread(target=self._run, name="input", daemon=True)
        self.thread.start()

    def _run(self) -> None:
        from .desktop import DesktopFollower

        desk = DesktopFollower("입력")
        while True:
            item = self.q.get()
            if item is None:
                return
            name, args = item
            desk.follow(interval=0.1)
            if name == "__call__":  # submit(): 이 스레드(입력 데스크톱)에서 함수 실행 후 결과 전달
                fut, fn, fargs = args
                if fut.set_running_or_notify_cancel():
                    try:
                        fut.set_result(fn(*fargs))
                    except BaseException as e:
                        fut.set_exception(e)
                continue
            try:
                getattr(self.inj, name)(*args)
            except Exception:
                log.exception("입력 주입 오류 (%s)", name)

    def __getattr__(self, name: str):
        if name in InputThread._METHODS:
            return lambda *args: self.q.put((name, args))
        raise AttributeError(name)

    def submit(self, fn, *args):
        """입력 데스크톱에 붙은 이 스레드에서 fn(*args)를 실행한다 (해상도 변경 등). concurrent Future를 돌려준다."""
        from concurrent.futures import Future

        fut: Future = Future()
        self.q.put(("__call__", (fut, fn, args)))
        return fut

    def close(self) -> None:
        """눌린 키/버튼을 모두 뗀 뒤 스레드를 끝낸다."""
        self.q.put(("release_all", ()))
        self.q.put(None)


class InputInjector:
    """원격에서 받은 입력을 이 PC에 주입. 눌린 키/버튼을 기억했다가 연결이 끊기면 모두 뗀다."""

    def __init__(self) -> None:
        self.keys_down: set[str] = set()
        self.buttons_down: set[int] = set()

    # --- 마우스 ---
    def move_abs(self, rect: tuple[int, int, int, int], nx: float, ny: float) -> None:
        """rect=(left, top, width, height) 모니터 안의 정규화 좌표(0~1)로 이동."""
        left, top, w, h = rect
        nx = min(max(nx, 0.0), 1.0)
        ny = min(max(ny, 0.0), 1.0)
        px = left + round(nx * (w - 1))
        py = top + round(ny * (h - 1))
        vx, vy, vw, vh = virtual_screen()
        # Windows는 절대좌표 a를 pixel = a * size / 65536 으로 변환하므로 올림으로 맞춘다.
        ax = ((px - vx) * 65536 + vw - 1) // max(vw, 1)
        ay = ((py - vy) * 65536 + vh - 1) // max(vh, 1)
        _send([_mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, ax, ay)])

    def move_rel(self, dx: int, dy: int) -> None:
        if dx or dy:
            _send([_mouse(MOUSEEVENTF_MOVE, int(dx), int(dy))])

    def button(self, b: int, down: bool) -> None:
        if b not in _BUTTONS:
            return
        dflag, uflag, xdata = _BUTTONS[b]
        _send([_mouse(dflag if down else uflag, data=xdata)])
        if down:
            self.buttons_down.add(b)
        else:
            self.buttons_down.discard(b)

    def wheel(self, dx: int, dy: int) -> None:
        evs = []
        if dy:
            evs.append(_mouse(MOUSEEVENTF_WHEEL, data=int(dy)))
        if dx:
            evs.append(_mouse(MOUSEEVENTF_HWHEEL, data=int(dx)))
        _send(evs)

    # --- 키보드 ---
    def _key_input(self, code: str, down: bool) -> INPUT | None:
        up = 0 if down else KEYEVENTF_KEYUP
        if code in VKEYS:
            vk, ext = VKEYS[code]
            scan = user32.MapVirtualKeyW(vk, 0)
            return _key(vk, scan, up | (KEYEVENTF_EXTENDEDKEY if ext else 0))
        if code in SCANCODES:
            scan, ext = SCANCODES[code]
            return _key(0, scan, up | KEYEVENTF_SCANCODE | (KEYEVENTF_EXTENDEDKEY if ext else 0))
        return None

    def key(self, code: str, down: bool) -> None:
        inp = self._key_input(code, down)
        if inp is None:
            log.debug("알 수 없는 키 코드: %s", code)
            return
        _send([inp])
        if down:
            self.keys_down.add(code)
        else:
            self.keys_down.discard(code)

    def combo(self, codes: list[str]) -> None:
        """여러 키를 순서대로 누르고 역순으로 뗀다 (예: Ctrl+Shift+Esc)."""
        downs = [i for c in codes if (i := self._key_input(c, True))]
        ups = [i for c in reversed(codes) if (i := self._key_input(c, False))]
        _send(downs + ups)

    def type_text(self, text: str) -> None:
        """유니코드 문자를 그대로 입력 (휴대폰 키보드/붙여넣기용)."""
        evs: list[INPUT] = []
        for ch in text.replace("\r\n", "\n"):
            if ch == "\n":
                evs += [self._key_input("Enter", True), self._key_input("Enter", False)]
                continue
            if ch == "\t":
                evs += [self._key_input("Tab", True), self._key_input("Tab", False)]
                continue
            units = ch.encode("utf-16-le")
            for i in range(0, len(units), 2):
                cu = int.from_bytes(units[i : i + 2], "little")
                evs.append(_key(0, cu, KEYEVENTF_UNICODE))
                evs.append(_key(0, cu, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP))
        for i in range(0, len(evs), 200):
            _send(evs[i : i + 200])

    def release_all(self) -> None:
        for code in list(self.keys_down):
            self.key(code, False)
        for b in list(self.buttons_down):
            self.button(b, False)
