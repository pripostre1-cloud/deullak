"""원격 뷰어 — 접속하는 Windows 기기에서 쓰는 프로그램 (RemoteViewer.exe).

브라우저만으로는 Win, Alt+Tab, Alt+F4 같은 키를 전체화면일 때만 원격으로 보낼 수 있다.
이 프로그램은 Chrome(없으면 Edge)을 주소창 없는 앱 창으로 띄워 지금의 웹 뷰어를 그대로 쓰고,
그 창이 앞에 있을 때 이 키들을 Windows보다 먼저 가로채서 페이지에 넘긴다 → 창 모드에서도 된다.

구조
- 브라우저를 이 프로그램 전용 프로필 + 디버깅 포트(127.0.0.1, 이 기기 안에서만 열림)로 실행한다.
- DevTools 프로토콜로 페이지에 붙는다.
  - 페이지 → 프로그램: '시스템 키 가로채기 켜기/끄기' (window.__remoteNative, Runtime.addBinding)
  - 프로그램 → 페이지: '이 키를 원격으로 보내라' (window.__nativeKey, Runtime.evaluate)
- 저수준 키보드 훅(WH_KEYBOARD_LL)은 별도 스레드의 메시지 루프에서 돈다.
- Win+L, Ctrl+Alt+Del은 Windows가 훅보다 먼저 처리해서 이 방법으로도 가로챌 수 없다.

사용법
    RemoteViewer.exe                 저장된 주소로 접속 (처음이면 주소를 묻는다)
    RemoteViewer.exe --setup         주소 다시 입력
    RemoteViewer.exe https://주소    이 주소로 접속하고 저장
"""
from __future__ import annotations

import asyncio
import ctypes
import json
import logging
import os
import subprocess
import sys
import threading
from ctypes import wintypes
from pathlib import Path

from host.winput import SCANCODES, VKEYS

log = logging.getLogger("viewer")

APP = "RemoteViewer"
BASE = Path(os.environ.get("LOCALAPPDATA") or Path.home()) / APP
CONFIG = BASE / "viewer.json"
PROFILE = BASE / "profile"
LOGFILE = BASE / "viewer.log"
BINDING = "__remoteNative"

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

# --- 저수준 키보드 훅 ------------------------------------------------------
WH_KEYBOARD_LL = 13
WM_QUIT = 0x0012
WM_KEYDOWN, WM_SYSKEYDOWN = 0x0100, 0x0104
LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_ALTDOWN = 0x01, 0x10, 0x20
VK_TAB, VK_ESCAPE, VK_SPACE, VK_F4, VK_SNAPSHOT = 0x09, 0x1B, 0x20, 0x73, 0x2C
VK_CONTROL, VK_LWIN, VK_RWIN = 0x11, 0x5B, 0x5C
WIN_KEYS = (VK_LWIN, VK_RWIN)
ALT_GRAB = (VK_TAB, VK_ESCAPE, VK_F4, VK_SPACE)  # Alt+Tab, Alt+Esc, Alt+F4(뷰어 창 닫힘), Alt+Space(창 메뉴)
# Ctrl 조합 중 브라우저가 페이지보다 먼저 처리해서 페이지가 막을 수 없는 것:
# Ctrl+Esc(시작 메뉴), Ctrl+Shift+Esc(작업 관리자), Ctrl+W/F4(창 닫힘), Ctrl+N(새 창), Ctrl+T(새 탭), Ctrl+Tab
CTRL_GRAB = (VK_ESCAPE, 0x57, VK_F4, 0x4E, 0x54, VK_TAB)


class KBDLLHOOKSTRUCT(ctypes.Structure):
    _fields_ = [("vkCode", wintypes.DWORD), ("scanCode", wintypes.DWORD), ("flags", wintypes.DWORD),
                ("time", wintypes.DWORD), ("dwExtraInfo", ctypes.c_size_t)]


LRESULT = ctypes.c_ssize_t
HOOKPROC = ctypes.WINFUNCTYPE(LRESULT, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM)
user32.SetWindowsHookExW.argtypes = [ctypes.c_int, HOOKPROC, wintypes.HINSTANCE, wintypes.DWORD]
user32.SetWindowsHookExW.restype = wintypes.HHOOK
user32.CallNextHookEx.argtypes = [wintypes.HHOOK, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM]
user32.CallNextHookEx.restype = LRESULT
user32.UnhookWindowsHookEx.argtypes = [wintypes.HHOOK]
user32.UnhookWindowsHookEx.restype = wintypes.BOOL
user32.GetForegroundWindow.restype = wintypes.HWND
user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
user32.GetWindowThreadProcessId.restype = wintypes.DWORD
user32.GetAsyncKeyState.argtypes = [ctypes.c_int]
user32.GetAsyncKeyState.restype = ctypes.c_short
user32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT]
user32.GetMessageW.restype = wintypes.BOOL
user32.PostThreadMessageW.argtypes = [wintypes.DWORD, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.PostThreadMessageW.restype = wintypes.BOOL
user32.MessageBoxW.argtypes = [wintypes.HWND, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.UINT]
kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
kernel32.GetModuleHandleW.restype = wintypes.HMODULE
kernel32.GetCurrentThreadId.restype = wintypes.DWORD
kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.LPCWSTR]
kernel32.CreateMutexW.restype = wintypes.HANDLE

# 가로챈 키 → KeyboardEvent.code (호스트가 쓰는 표를 거꾸로 찾는다)
_BY_VK: dict[int, str] = {}
for _code, (_vk, _ext) in VKEYS.items():
    if _code != "MaskKey":
        _BY_VK.setdefault(_vk, _code)
_BY_SCAN: dict[tuple[int, bool], str] = {}
for _code, _key in SCANCODES.items():
    _BY_SCAN.setdefault(_key, _code)


def key_code(vk: int, scan: int, flags: int) -> str | None:
    if vk in _BY_VK:
        return _BY_VK[vk]
    return _BY_SCAN.get((scan, bool(flags & LLKHF_EXTENDED)))


class KeyGrabber:
    """뷰어 창이 앞에 있고 가로채기가 켜져 있을 때 시스템 키를 가로채서 on_key(code, down)로 넘긴다.

    on_key는 훅 스레드에서 불리므로 바로 돌아와야 한다 (오래 걸리면 Windows가 훅을 건너뛴다).
    """

    def __init__(self, on_key) -> None:
        self.on_key = on_key
        self.enabled = False
        self.pid = 0  # 뷰어 창을 가진 브라우저 프로세스
        self.win_down: set[int] = set()
        self.held: set[int] = set()  # 누름을 가로챈 키 → 뗌도 가로채야 짝이 맞는다
        self.thread_id = 0
        self.hook = None
        self.ready = threading.Event()
        self._proc = HOOKPROC(self._hook)  # 참조를 붙잡아 둔다 (가비지 컬렉션 방지)

    def foreground_is_ours(self) -> bool:
        hwnd = user32.GetForegroundWindow()
        if not hwnd or not self.pid:
            return False
        pid = wintypes.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        return pid.value == self.pid

    def decide(self, vk: int, flags: int, down: bool, ctrl: bool) -> bool:
        """이 키를 가로챌지. 누름은 켜져 있고 뷰어 창이 앞에 있을 때만 이 함수까지 온다."""
        if not down:
            if vk in self.held:
                self.held.discard(vk)
                self.win_down.discard(vk)
                return True
            return False
        grab = (vk in WIN_KEYS
                or bool(self.win_down)  # Win을 누른 채 누른 키 (Win+D, Win+E 등)
                or (bool(flags & LLKHF_ALTDOWN) and vk in ALT_GRAB)
                or (ctrl and vk in CTRL_GRAB)
                or vk == VK_SNAPSHOT)
        if grab:
            self.held.add(vk)
            if vk in WIN_KEYS:
                self.win_down.add(vk)
        return grab

    def _hook(self, n: int, wparam: int, lparam: int) -> int:
        try:
            if n == 0:
                kb = ctypes.cast(lparam, ctypes.POINTER(KBDLLHOOKSTRUCT)).contents
                if not kb.flags & LLKHF_INJECTED:
                    down = wparam in (WM_KEYDOWN, WM_SYSKEYDOWN)
                    vk = int(kb.vkCode)
                    if not down or (self.enabled and self.foreground_is_ours()):
                        ctrl = bool(user32.GetAsyncKeyState(VK_CONTROL) & 0x8000)
                        if self.decide(vk, int(kb.flags), down, ctrl):
                            code = key_code(vk, int(kb.scanCode), int(kb.flags))
                            if code:
                                self.on_key(code, down)
                            return 1
        except Exception:
            log.exception("키보드 훅 오류")
        return user32.CallNextHookEx(None, n, wparam, lparam)

    def run(self) -> None:
        """훅 스레드: 훅을 걸고 메시지 루프를 돈다 (저수준 훅은 메시지 루프가 있어야 불린다)."""
        self.thread_id = kernel32.GetCurrentThreadId()
        self.hook = user32.SetWindowsHookExW(WH_KEYBOARD_LL, self._proc, kernel32.GetModuleHandleW(None), 0)
        self.ready.set()
        if not self.hook:
            log.error("키보드 훅을 걸지 못함 (오류 %d)", ctypes.get_last_error())
            return
        msg = wintypes.MSG()
        while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            pass
        user32.UnhookWindowsHookEx(self.hook)
        self.hook = None

    def start(self) -> None:
        threading.Thread(target=self.run, name="keyhook", daemon=True).start()
        self.ready.wait(5)

    def stop(self) -> None:
        if self.thread_id:
            user32.PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0)


# --- 브라우저 ---------------------------------------------------------------
def find_browser(preferred: str | None = None) -> str | None:
    if preferred and Path(preferred).is_file():
        return preferred
    roots = [os.environ.get(k) for k in ("PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA")]
    roots = [Path(r) for r in roots if r]
    for rel in ("Google/Chrome/Application/chrome.exe", "Microsoft/Edge/Application/msedge.exe"):
        for r in roots:
            p = r / rel
            if p.is_file():
                return str(p)
    return None


def browser_args(browser: str, url: str, profile: Path, headless: bool = False) -> list[str]:
    first_run = not (profile / "Local State").exists()
    args = [browser, f"--user-data-dir={profile}", "--remote-debugging-port=0",
            "--no-first-run", "--no-default-browser-check",
            "--autoplay-policy=no-user-gesture-required",  # 클릭하지 않아도 소리가 나오게
            "--disable-features=Translate"]
    if headless:
        return args + ["--headless=new", url]
    if first_run:
        args.append("--start-maximized")
    return args + [f"--app={url}"]


class Cdp:
    """DevTools 프로토콜 웹소켓 (응답은 기다리지 않는다)."""

    def __init__(self, ws) -> None:
        self.ws = ws
        self.n = 0

    async def call(self, method: str, **params) -> None:
        self.n += 1
        await self.ws.send_str(json.dumps({"id": self.n, "method": method, "params": params}))


async def _port(profile: Path, proc: subprocess.Popen, timeout: float = 20) -> int:
    f = profile / "DevToolsActivePort"
    loop = asyncio.get_running_loop()
    end = loop.time() + timeout
    while loop.time() < end:
        if proc.poll() is not None:
            raise RuntimeError("브라우저가 바로 종료됨 (이미 같은 프로필로 실행 중일 수 있음)")
        try:
            first = f.read_text().split()[0]
            return int(first)
        except (OSError, IndexError, ValueError):
            await asyncio.sleep(0.05)
    raise RuntimeError("브라우저 디버깅 포트를 찾지 못함")


async def run(url: str, browser: str, profile: Path = PROFILE, headless: bool = False,
              hook: bool = True, on_ready=None) -> None:
    """뷰어 창을 띄우고 창이 닫힐 때까지 키를 중계한다."""
    import aiohttp

    profile.mkdir(parents=True, exist_ok=True)
    try:
        (profile / "DevToolsActivePort").unlink()
    except OSError:
        pass
    proc = subprocess.Popen(browser_args(browser, url, profile, headless))
    log.info("브라우저 실행: %s (pid %d) → %s", browser, proc.pid, url)
    loop = asyncio.get_running_loop()
    keys: asyncio.Queue = asyncio.Queue()
    grabber = KeyGrabber(lambda code, down: loop.call_soon_threadsafe(keys.put_nowait, (code, down)))
    grabber.pid = proc.pid
    try:
        port = await _port(profile, proc)
        async with aiohttp.ClientSession() as http:
            target = None
            for _ in range(100):
                async with http.get(f"http://127.0.0.1:{port}/json/list") as r:
                    pages = [t for t in await r.json(content_type=None) if t.get("type") == "page"]
                if pages:
                    target = pages[0]
                    break
                await asyncio.sleep(0.1)
            if not target:
                raise RuntimeError("뷰어 창을 찾지 못함")
            ws = await http.ws_connect(target["webSocketDebuggerUrl"], max_msg_size=0)
            cdp = Cdp(ws)
            if hook:
                grabber.start()
            await cdp.call("Runtime.enable")
            await cdp.call("Runtime.addBinding", name=BINDING)
            # 페이지가 이미 접속해 있으면 지금 설정을 알려 달라고 한다 (아직이면 접속할 때 알려 온다)
            await cdp.call("Runtime.evaluate", expression="window.__nativeReady && window.__nativeReady()")

            async def pump() -> None:
                while True:
                    code, down = await keys.get()
                    await cdp.call("Runtime.evaluate",
                                   expression=f"window.__nativeKey && window.__nativeKey({json.dumps(code)}, "
                                              f"{'true' if down else 'false'})")

            pumper = asyncio.create_task(pump())
            if on_ready:
                on_ready(grabber, cdp, keys)
            try:
                async for msg in ws:
                    if msg.type != aiohttp.WSMsgType.TEXT:
                        break
                    d = json.loads(msg.data)
                    method = d.get("method")
                    if method == "Runtime.bindingCalled" and d["params"].get("name") == BINDING:
                        try:
                            p = json.loads(d["params"].get("payload") or "{}")
                        except ValueError:
                            continue
                        on = bool(p.get("capture"))
                        if on != grabber.enabled:
                            log.info("시스템 키 가로채기: %s", "켬" if on else "끔")
                        grabber.enabled = on
                    elif method == "Runtime.executionContextsCleared":  # 새로고침/이동
                        grabber.enabled = False
                    elif method in ("Inspector.detached", "Target.targetCrashed"):
                        break
            finally:
                pumper.cancel()
                grabber.enabled = False
            # 창이 닫힘 → 브라우저도 끝낸다 (백그라운드에 남지 않게)
            if proc.poll() is None:
                try:
                    async with http.get(f"http://127.0.0.1:{port}/json/version") as r:
                        bws = (await r.json(content_type=None))["webSocketDebuggerUrl"]
                    async with http.ws_connect(bws) as b:
                        await b.send_str(json.dumps({"id": 1, "method": "Browser.close"}))
                except Exception:
                    pass
    finally:
        grabber.stop()
        for _ in range(50):
            if proc.poll() is not None:
                break
            await asyncio.sleep(0.1)
        if proc.poll() is None:
            proc.terminate()
        log.info("뷰어 종료")


# --- 설정 / 시작 --------------------------------------------------------------
def load_config() -> dict:
    try:
        return json.loads(CONFIG.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}


def save_config(cfg: dict) -> None:
    BASE.mkdir(parents=True, exist_ok=True)
    CONFIG.write_text(json.dumps(cfg, ensure_ascii=False, indent=2), encoding="utf-8")


def normalize_url(u: str) -> str:
    u = u.strip()
    if u and "://" not in u:
        u = "https://" + u
    return u.rstrip("/")


def ask_url(current: str | None) -> str | None:
    import tkinter as tk
    from tkinter import simpledialog

    root = tk.Tk()
    root.withdraw()
    try:
        u = simpledialog.askstring(
            "원격 뷰어", "호스트 주소를 입력하세요\n(호스트 콘솔에 표시된 주소, 예: https://192.168.0.10:8443)",
            initialvalue=current or "https://", parent=root)
    finally:
        root.destroy()
    return normalize_url(u) if u and u.strip() not in ("", "https://") else None


def message(text: str, error: bool = False) -> None:
    user32.MessageBoxW(None, text, "원격 뷰어", 0x10 if error else 0x40)


def main(argv: list[str] | None = None) -> int:
    import argparse

    ap = argparse.ArgumentParser(prog="RemoteViewer", description="원격 데스크톱 뷰어 (시스템 키 전달)")
    ap.add_argument("url", nargs="?", help="호스트 주소 (주면 저장)")
    ap.add_argument("--setup", action="store_true", help="호스트 주소 다시 입력")
    ap.add_argument("--browser", help="브라우저 실행 파일 경로 (기본: Chrome, 없으면 Edge)")
    ap.add_argument("--check", action="store_true", help="실행에 필요한 것만 확인하고 끝냄 (로그에 기록)")
    args = ap.parse_args(argv)

    BASE.mkdir(parents=True, exist_ok=True)
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)-5s %(message)s",
                        handlers=[logging.FileHandler(LOGFILE, encoding="utf-8")])
    cfg = load_config()
    browser = find_browser(args.browser or cfg.get("browser"))

    if args.check:
        import tkinter  # noqa: F401  (묶은 exe에 들어 있는지 확인)

        import aiohttp  # noqa: F401

        log.info("확인: 브라우저=%s, 주소=%s, 키 표=%d개", browser, cfg.get("url"), len(_BY_SCAN) + len(_BY_VK))
        return 0 if browser else 1

    # 하나만 실행 (같은 프로필로 브라우저를 두 번 띄우면 두 번째 창은 첫 번째에 붙어서 키를 못 받는다)
    kernel32.CreateMutexW(None, False, "Local\\RemoteViewer")
    if ctypes.get_last_error() == 183:  # ERROR_ALREADY_EXISTS
        message("원격 뷰어가 이미 열려 있습니다.")
        return 0

    if not browser:
        message("Chrome이나 Edge를 찾지 못했습니다.", error=True)
        return 1
    url = normalize_url(args.url) if args.url else cfg.get("url")
    if args.setup or not url:
        url = ask_url(url)
        if not url:
            return 0
    if url != cfg.get("url"):
        cfg["url"] = url
        save_config(cfg)
    try:
        asyncio.run(run(url, browser))
    except Exception as e:
        log.exception("뷰어 오류")
        message(f"뷰어를 실행하지 못했습니다:\n{e}\n\n자세한 내용: {LOGFILE}", error=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
