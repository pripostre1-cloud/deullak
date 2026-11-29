"""Windows 클립보드 텍스트 읽기/쓰기 (ctypes).

클립보드 API는 스레드에 묶이는 부분이 있어서 전용 스레드 하나에서만 호출한다.
"""
from __future__ import annotations

import ctypes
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

MAX_TEXT = 1_000_000


class Clipboard:
    def __init__(self) -> None:
        self._exec = ThreadPoolExecutor(max_workers=1, thread_name_prefix="clipboard")
        self._hwnd = None
        self._own_seq = None  # 우리가 직접 바꾼 시퀀스 번호 (되돌려 보내지 않기 위해)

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

    # --- 비동기 래퍼 ---
    async def get_text(self, loop) -> str | None:
        return await loop.run_in_executor(self._exec, self._get)

    async def set_text(self, loop, text: str) -> bool:
        return await loop.run_in_executor(self._exec, self._set, text)

    def sequence(self) -> int:
        return user32.GetClipboardSequenceNumber()

    def changed_by_us(self, seq: int) -> bool:
        return seq == self._own_seq
