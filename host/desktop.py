"""입력 데스크톱 따라가기.

Windows에는 데스크톱이 여러 개 있다: 평소 화면(Default), 잠금/로그인 화면과 UAC 확인 창(Winlogon).
화면 캡처(DXGI)와 입력 주입(SendInput)은 '지금 사용자가 보고 있는 데스크톱(입력 데스크톱)'에
붙어 있는 스레드에서만 동작한다. 시스템 모드(SYSTEM 권한)로 실행되면 Winlogon 데스크톱도 열 수 있어서,
스레드를 그쪽으로 옮겨 잠금 화면/UAC 창도 보고 조작할 수 있다.
일반 사용자 권한에서는 Winlogon 데스크톱을 열 수 없으므로 아무 일도 하지 않는다 (지금까지와 같음).
"""
from __future__ import annotations

import ctypes
import logging
import time
from ctypes import wintypes

log = logging.getLogger("remote.desktop")

user32 = ctypes.WinDLL("user32", use_last_error=True)
user32.OpenInputDesktop.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
user32.OpenInputDesktop.restype = wintypes.HANDLE
user32.SetThreadDesktop.argtypes = [wintypes.HANDLE]
user32.SetThreadDesktop.restype = wintypes.BOOL
user32.CloseDesktop.argtypes = [wintypes.HANDLE]
user32.CloseDesktop.restype = wintypes.BOOL
user32.GetUserObjectInformationW.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
                                             ctypes.POINTER(wintypes.DWORD)]
user32.GetUserObjectInformationW.restype = wintypes.BOOL

MAXIMUM_ALLOWED = 0x02000000
UOI_NAME = 2
ERROR_BUSY = 170


def _name(h) -> str:
    buf = ctypes.create_unicode_buffer(256)
    needed = wintypes.DWORD(0)
    if user32.GetUserObjectInformationW(h, UOI_NAME, buf, ctypes.sizeof(buf), ctypes.byref(needed)):
        return buf.value
    return ""


user32.GetThreadDesktop.argtypes = [wintypes.DWORD]
user32.GetThreadDesktop.restype = wintypes.HANDLE
_kernel32 = ctypes.WinDLL("kernel32")
_kernel32.GetCurrentThreadId.restype = wintypes.DWORD


def thread_desktop_name() -> str:
    """지금 스레드가 붙어 있는 데스크톱 이름 (핸들은 닫지 않는다)."""
    h = user32.GetThreadDesktop(_kernel32.GetCurrentThreadId())
    return _name(h) if h else ""


def input_desktop_name() -> str:
    """지금 입력 데스크톱 이름 (열 권한이 없으면 빈 문자열)."""
    h = user32.OpenInputDesktop(0, False, MAXIMUM_ALLOWED)
    if not h:
        return ""
    try:
        return _name(h)
    finally:
        user32.CloseDesktop(h)


class DesktopFollower:
    """이 객체를 만든 스레드를 입력 데스크톱에 붙여 둔다 (스레드마다 하나씩)."""

    def __init__(self, label: str) -> None:
        self.label = label
        self.name: str | None = None
        self.handle = None
        self.checked = 0.0
        # 데스크톱이 바뀌었는데 이 스레드가 창을 갖고 있어서 옮길 수 없음 (Windows 오류 170).
        # 화면 캡처(DXGI)를 한 번이라도 한 스레드가 그렇다 → 스레드를 새로 만들어야 한다.
        self.stuck = False

    def follow(self, force: bool = False, interval: float = 0.25) -> bool:
        """입력 데스크톱이 바뀌었으면 이 스레드를 옮긴다. 옮겼으면 True (캡처를 다시 만들어야 함)."""
        now = time.monotonic()
        if not force and now - self.checked < interval:
            return False
        self.checked = now
        h = user32.OpenInputDesktop(0, False, MAXIMUM_ALLOWED)
        if not h:
            return False  # 권한 없음 (일반 사용자 모드에서 보안 데스크톱이 떠 있을 때) → 그대로 둔다
        name = _name(h)
        if name == self.name:
            user32.CloseDesktop(h)
            return False
        if not user32.SetThreadDesktop(h):
            err = ctypes.get_last_error()
            user32.CloseDesktop(h)
            if err == ERROR_BUSY and not self.stuck:
                self.stuck = True
                log.info("%s: 화면이 %s(으)로 바뀜 — 이 스레드는 옮길 수 없어 새로 만든다", self.label, name)
            elif err != ERROR_BUSY:
                log.debug("%s: 데스크톱 전환 실패 (%s, 오류 %d)", self.label, name, err)
            return False
        if self.handle:
            user32.CloseDesktop(self.handle)
        old, self.handle, self.name = self.name, h, name
        if old is not None:
            log.info("%s: 화면 전환 %s → %s", self.label, old, name)
        return True
