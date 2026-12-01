"""Windows 클립보드 텍스트 읽기/쓰기 (ctypes).

클립보드 API는 스레드에 묶이는 부분이 있어서 전용 스레드 하나에서만 호출한다.
"""
from __future__ import annotations

import ctypes
import logging
import time
from concurrent.futures import ThreadPoolExecutor
from ctypes import wintypes

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

CF_UNICODETEXT = 13
GMEM_MOVEABLE = 0x0002

user32.OpenClipboard.argtypes = [wintypes.HWND]
user32.OpenClipboard.restype = wintypes.BOOL
user32.CloseClipboard.restype = wintypes.BOOL
user32.EmptyClipboard.restype = wintypes.BOOL
user32.GetClipboardData.argtypes = [wintypes.UINT]
user32.GetClipboardData.restype = wintypes.HANDLE
user32.SetClipboardData.argtypes = [wintypes.UINT, wintypes.HANDLE]
user32.SetClipboardData.restype = wintypes.HANDLE
user32.IsClipboardFormatAvailable.argtypes = [wintypes.UINT]
user32.IsClipboardFormatAvailable.restype = wintypes.BOOL
user32.GetClipboardSequenceNumber.restype = wintypes.DWORD
user32.CreateWindowExW.argtypes = [
    wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
    ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
    wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID,
]
user32.CreateWindowExW.restype = wintypes.HWND
kernel32.GlobalAlloc.argtypes = [wintypes.UINT, ctypes.c_size_t]
kernel32.GlobalAlloc.restype = wintypes.HGLOBAL
kernel32.GlobalLock.argtypes = [wintypes.HGLOBAL]
kernel32.GlobalLock.restype = wintypes.LPVOID
kernel32.GlobalUnlock.argtypes = [wintypes.HGLOBAL]
kernel32.GlobalUnlock.restype = wintypes.BOOL
kernel32.GlobalFree.argtypes = [wintypes.HGLOBAL]
kernel32.GlobalFree.restype = wintypes.HGLOBAL

log = logging.getLogger("remote.clipboard")

MAX_TEXT = 1_000_000
CF_HDROP = 15

shell32 = ctypes.WinDLL("shell32", use_last_error=True)
shell32.DragQueryFileW.argtypes = [wintypes.HANDLE, wintypes.UINT, wintypes.LPWSTR, wintypes.UINT]
shell32.DragQueryFileW.restype = wintypes.UINT
user32.RegisterClipboardFormatW.argtypes = [wintypes.LPCWSTR]
user32.RegisterClipboardFormatW.restype = wintypes.UINT


class DROPFILES(ctypes.Structure):
    _fields_ = [("pFiles", wintypes.DWORD), ("pt", wintypes.POINT), ("fNC", wintypes.BOOL), ("fWide", wintypes.BOOL)]


class Clipboard:
    def __init__(self, local: bool = False) -> None:
        self._exec = None if local else ThreadPoolExecutor(max_workers=1, thread_name_prefix="clipboard")
        self._hwnd = None
        self._own_seq = None  # 우리가 직접 바꾼 시퀀스 번호 (되돌려 보내지 않기 위해)
        # 시스템 모드(SYSTEM)면 파일 목록은 사용자 권한 도우미(host.cliphelper)로 주고받는다
        self.via_user = False

    def _window(self):
        # NULL 소유자로 EmptyClipboard 하면 SetClipboardData가 실패할 수 있어서 숨은 창을 만든다.
        if self._hwnd is None:
            self._hwnd = user32.CreateWindowExW(0, "STATIC", None, 0, 0, 0, 0, 0, None, None, None, None)
        return self._hwnd

    def _open(self) -> bool:
        for _ in range(10):
            if user32.OpenClipboard(self._window()):
                return True
            time.sleep(0.02)
        return False

    def _get(self) -> str | None:
        if not user32.IsClipboardFormatAvailable(CF_UNICODETEXT):
            return None
        if not self._open():
            return None
        try:
            h = user32.GetClipboardData(CF_UNICODETEXT)
            if not h:
                return None
            p = kernel32.GlobalLock(h)
            if not p:
                return None
            try:
                return ctypes.wstring_at(p)[:MAX_TEXT]
            finally:
                kernel32.GlobalUnlock(h)
        finally:
            user32.CloseClipboard()

    def _set(self, text: str) -> bool:
        data = text[:MAX_TEXT].encode("utf-16-le") + b"\x00\x00"
        h = kernel32.GlobalAlloc(GMEM_MOVEABLE, len(data))
        if not h:
            return False
        p = kernel32.GlobalLock(h)
        ctypes.memmove(p, data, len(data))
        kernel32.GlobalUnlock(h)
        if not self._open():
            kernel32.GlobalFree(h)
            return False
        try:
            user32.EmptyClipboard()
            if not user32.SetClipboardData(CF_UNICODETEXT, h):
                kernel32.GlobalFree(h)
                return False
            return True
        finally:
            user32.CloseClipboard()
            self._own_seq = user32.GetClipboardSequenceNumber()

    # --- 파일 (탐색기에서 복사한 파일 목록 CF_HDROP) ---
    def _get_files(self) -> list[str] | None:
        if not user32.IsClipboardFormatAvailable(CF_HDROP):
            return None
        if not self._open():
            return None
        try:
            h = user32.GetClipboardData(CF_HDROP)
            if not h:
                return None
            n = shell32.DragQueryFileW(h, 0xFFFFFFFF, None, 0)
            out = []
            for i in range(n):
                ln = shell32.DragQueryFileW(h, i, None, 0)
                buf = ctypes.create_unicode_buffer(ln + 1)
                shell32.DragQueryFileW(h, i, buf, ln + 1)
                out.append(buf.value)
            return out
        finally:
            user32.CloseClipboard()

    def _set_files(self, paths: list[str]) -> bool:
        """파일 목록을 '복사'로 클립보드에 넣는다 (탐색기에서 붙여넣으면 복사됨)."""
        names = "".join(p + "\0" for p in paths) + "\0"
        data = bytes(DROPFILES(pFiles=ctypes.sizeof(DROPFILES), fWide=True)) + names.encode("utf-16-le")
        h = kernel32.GlobalAlloc(GMEM_MOVEABLE, len(data))
        effect = kernel32.GlobalAlloc(GMEM_MOVEABLE, 4)
        if not h or not effect:
            return False
        for handle, payload in ((h, data), (effect, (1).to_bytes(4, "little"))):  # DROPEFFECT_COPY
            p = kernel32.GlobalLock(handle)
            ctypes.memmove(p, payload, len(payload))
            kernel32.GlobalUnlock(handle)
        if not self._open():
            kernel32.GlobalFree(h)
            kernel32.GlobalFree(effect)
            return False
        try:
            user32.EmptyClipboard()
            if not user32.SetClipboardData(CF_HDROP, h):
                kernel32.GlobalFree(h)
                kernel32.GlobalFree(effect)
                return False
            if not user32.SetClipboardData(user32.RegisterClipboardFormatW("Preferred DropEffect"), effect):
                kernel32.GlobalFree(effect)
            return True
        finally:
            user32.CloseClipboard()
            self._own_seq = user32.GetClipboardSequenceNumber()

    def _helper(self, op: str, payload=None) -> dict | None:
        """사용자 권한 도우미로 파일 목록 읽기/쓰기 (데이터는 사용자 임시 폴더의 json 파일로 주고받는다)."""
        import json
        import secrets

        from . import config, usersession
        from .system import helper_command

        d = usersession.clip_files_dir()
        d.mkdir(parents=True, exist_ok=True)
        f = d / f"_helper_{secrets.token_hex(6)}.json"
        out = d / (f.name + ".out")
        try:
            f.write_text(json.dumps(payload if payload is not None else [], ensure_ascii=False), encoding="utf-8")
            code = usersession.run_as_user(helper_command([op, str(f)]), wait=15, cwd=str(config.ROOT))
            if code != 0 or not out.exists():
                log.warning("클립보드 도우미(%s) 실패: 종료 코드 %s", op, code)
                return None
            return json.loads(out.read_text(encoding="utf-8"))
        except Exception as e:
            log.warning("클립보드 도우미(%s) 실패: %s", op, e)
            return None
        finally:
            for p in (f, out):
                try:
                    p.unlink()
                except OSError:
                    pass

    def _get_files_any(self) -> list[str] | None:
        if not self.via_user:
            return self._get_files()
        if not user32.IsClipboardFormatAvailable(CF_HDROP):
            # SYSTEM에게 목록 자체가 안 보일 수도 있으니, 글자도 없을 때만 도우미에게 물어본다
            if user32.IsClipboardFormatAvailable(CF_UNICODETEXT):
                return None
        r = self._helper("get")
        return (r or {}).get("paths")

    def _set_files_any(self, paths: list[str]) -> bool:
        if not self.via_user:
            return self._set_files(paths)
        ok = bool((self._helper("set", paths) or {}).get("ok"))
        self._own_seq = user32.GetClipboardSequenceNumber()
        return ok

    async def get_files(self, loop) -> list[str] | None:
        return await loop.run_in_executor(self._exec, self._get_files_any)

    async def set_files(self, loop, paths: list[str]) -> bool:
        return await loop.run_in_executor(self._exec, self._set_files_any, paths)

    # --- 비동기 래퍼 ---
    async def get_text(self, loop) -> str | None:
        return await loop.run_in_executor(self._exec, self._get)

    async def set_text(self, loop, text: str) -> bool:
        return await loop.run_in_executor(self._exec, self._set, text)

    def sequence(self) -> int:
        return user32.GetClipboardSequenceNumber()

    def changed_by_us(self, seq: int) -> bool:
        return seq == self._own_seq
