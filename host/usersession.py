"""화면 앞 사용자 대신 하기: 다운로드 폴더 찾기, 화면 잠그기.

시스템 모드에서는 호스트가 SYSTEM 계정으로 돌기 때문에 '내 폴더'(Path.home())가
C:\\Windows\\System32\\config\\systemprofile 이 되고, 화면 잠금(LockWorkStation)도 사용자 대신 할 수 없다.
그래서 지금 이 세션에 로그인한 사용자의 토큰을 얻어서(WTSQueryUserToken — SYSTEM만 가능)
그 사용자의 다운로드 폴더를 찾고, 화면 잠금은 그 사용자 권한으로 실행한다.
일반 모드(사용자 권한)에서는 그냥 지금 사용자 기준으로 한다.
"""
from __future__ import annotations

import ctypes
import logging
import os
from ctypes import wintypes
from pathlib import Path

log = logging.getLogger("remote.user")

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
wtsapi32 = ctypes.WinDLL("wtsapi32", use_last_error=True)
shell32 = ctypes.WinDLL("shell32", use_last_error=True)
ole32 = ctypes.WinDLL("ole32")
user32 = ctypes.WinDLL("user32", use_last_error=True)


class GUID(ctypes.Structure):
    _fields_ = [("Data1", wintypes.DWORD), ("Data2", wintypes.WORD), ("Data3", wintypes.WORD),
                ("Data4", ctypes.c_ubyte * 8)]


def _guid(d1: int, d2: int, d3: int, d4: bytes) -> GUID:
    return GUID(d1, d2, d3, (ctypes.c_ubyte * 8)(*d4))


FOLDERID_DOWNLOADS = _guid(0x374DE290, 0x123F, 0x4565, bytes.fromhex("916439C4925E467B"))
CREATE_NO_WINDOW = 0x08000000

kernel32.GetCurrentProcessId.restype = wintypes.DWORD
kernel32.ProcessIdToSessionId.argtypes = [wintypes.DWORD, ctypes.POINTER(wintypes.DWORD)]
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
wtsapi32.WTSQueryUserToken.argtypes = [wintypes.ULONG, ctypes.POINTER(wintypes.HANDLE)]
wtsapi32.WTSQueryUserToken.restype = wintypes.BOOL
shell32.SHGetKnownFolderPath.argtypes = [ctypes.POINTER(GUID), wintypes.DWORD, wintypes.HANDLE,
                                         ctypes.POINTER(ctypes.c_wchar_p)]
shell32.SHGetKnownFolderPath.restype = ctypes.c_long
ole32.CoTaskMemFree.argtypes = [ctypes.c_void_p]
user32.LockWorkStation.restype = wintypes.BOOL


def _session_id() -> int:
    sid = wintypes.DWORD(0)
    kernel32.ProcessIdToSessionId(kernel32.GetCurrentProcessId(), ctypes.byref(sid))
    return sid.value


def user_token() -> wintypes.HANDLE | None:
    """이 세션에 로그인한 사용자의 토큰 (SYSTEM일 때만 얻을 수 있음). 로그인 전이면 None. 쓴 뒤 CloseHandle."""
    tok = wintypes.HANDLE()
    if not wtsapi32.WTSQueryUserToken(_session_id(), ctypes.byref(tok)):
        return None
    return tok


advapi32.GetTokenInformation.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
                                         ctypes.POINTER(wintypes.DWORD)]
advapi32.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_wchar_p)]
kernel32.LocalFree.argtypes = [ctypes.c_void_p]
userenv = ctypes.WinDLL("userenv", use_last_error=True)
userenv.ExpandEnvironmentStringsForUserW.argtypes = [wintypes.HANDLE, wintypes.LPCWSTR, wintypes.LPWSTR,
                                                     wintypes.DWORD]


def _token_sid(token) -> str | None:
    buf = ctypes.create_string_buffer(256)
    n = wintypes.DWORD(0)
    if not advapi32.GetTokenInformation(token, 1, buf, ctypes.sizeof(buf), ctypes.byref(n)):  # TokenUser
        return None
    psid = ctypes.c_void_p.from_buffer(buf).value  # TOKEN_USER의 첫 필드 = SID 포인터
    out = ctypes.c_wchar_p()
    if not advapi32.ConvertSidToStringSidW(psid, ctypes.byref(out)):
        return None
    try:
        return out.value
    finally:
        kernel32.LocalFree(out)


def cursor_files() -> dict[str, str]:
    """사용자의 마우스 포인터 설정: {"Arrow": 파일 경로, "IBeam": ...} (설정 > 마우스 포인터 크기·색 포함).

    빈 값(윈도우 기본 내장 커서)은 빠진다. 시스템 모드에서는 로그인한 사용자의 설정을 읽는다.
    """
    import winreg

    from .system import is_system

    tok = user_token() if is_system() else None
    if is_system() and tok is None:
        return {}  # 로그인 화면: 사용자 설정 없음
    try:
        if tok is not None:
            sid = _token_sid(tok)
            if not sid:
                return {}
            root, sub = winreg.HKEY_USERS, sid + r"\Control Panel\Cursors"
        else:
            root, sub = winreg.HKEY_CURRENT_USER, r"Control Panel\Cursors"
        out: dict[str, str] = {}
        with winreg.OpenKey(root, sub) as k:
            i = 0
            while True:
                try:
                    name, val, _typ = winreg.EnumValue(k, i)
                except OSError:
                    break
                i += 1
                if not isinstance(val, str) or not val.strip():
                    continue
                if "%" in val:  # %SystemRoot%\cursors\... — 사용자 기준으로 펼친다
                    if tok is not None:
                        dst = ctypes.create_unicode_buffer(1024)
                        if userenv.ExpandEnvironmentStringsForUserW(tok, val, dst, 1024):
                            val = dst.value
                    else:
                        val = os.path.expandvars(val)
                out[name] = val
        return out
    except OSError:
        return {}
    finally:
        if tok is not None:
            kernel32.CloseHandle(tok)


def _known_folder(fid: GUID, token) -> Path | None:
    out = ctypes.c_wchar_p()
    hr = shell32.SHGetKnownFolderPath(ctypes.byref(fid), 0, token, ctypes.byref(out))
    try:
        if hr != 0 or not out.value:
            return None
        return Path(out.value)
    finally:
        if out:
            ole32.CoTaskMemFree(out)


def downloads_dir() -> Path:
    """화면 앞 사용자의 다운로드 폴더. 시스템 모드에서 로그인 전이면 공용 다운로드 폴더."""
    from .system import is_system

    p: Path | None = None
    if is_system():
        tok = user_token()
        if tok is not None:
            try:
                p = _known_folder(FOLDERID_DOWNLOADS, tok)
            finally:
                kernel32.CloseHandle(tok)
        if p is None or not p.is_dir():
            p = Path(os.environ.get("PUBLIC", r"C:\Users\Public")) / "Downloads"
    else:
        p = _known_folder(FOLDERID_DOWNLOADS, None)
        if p is None or not p.is_dir():
            p = Path.home() / "Downloads"
    return p if p.is_dir() else Path(os.environ.get("PUBLIC", r"C:\Users\Public"))


def run_as_user(cmdline: str) -> None:
    """이 세션에 로그인한 사용자 권한으로 프로그램 실행 (SYSTEM에서만). 실패하면 OSError."""
    from .system import PROCESS_INFORMATION, STARTUPINFOW, advapi32 as adv

    tok = user_token()
    if tok is None:
        raise OSError("이 화면에 로그인한 사용자가 없습니다")
    try:
        si = STARTUPINFOW()
        si.cb = ctypes.sizeof(si)
        si.lpDesktop = "winsta0\\default"
        pi = PROCESS_INFORMATION()
        buf = ctypes.create_unicode_buffer(cmdline)
        if not adv.CreateProcessAsUserW(tok, None, buf, None, None, False, CREATE_NO_WINDOW, None, None,
                                        ctypes.byref(si), ctypes.byref(pi)):
            raise ctypes.WinError(ctypes.get_last_error(), "CreateProcessAsUser")
        kernel32.CloseHandle(pi.hThread)
        kernel32.CloseHandle(pi.hProcess)
    finally:
        kernel32.CloseHandle(tok)


def lock_screen() -> None:
    """화면 잠금 (Win+L과 같음). 브라우저는 Win+L을 가로챌 수 없어서(뷰어 기기가 먼저 잠김) 메뉴로 보낸다."""
    from .desktop import input_desktop_name
    from .system import is_system

    if input_desktop_name() == "Winlogon":
        return  # 이미 잠금 화면/로그인 화면
    if is_system():
        # SYSTEM은 '로그인한 사용자'가 아니라서 LockWorkStation이 듣지 않는다 → 사용자 권한으로 실행
        system32 = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32")
        try:
            run_as_user(f'"{os.path.join(system32, "rundll32.exe")}" user32.dll,LockWorkStation')
            log.info("화면 잠금 (사용자 권한으로 실행)")
            return
        except OSError as e:
            log.warning("사용자 권한으로 화면 잠금 실패, 직접 시도: %s", e)
    if not user32.LockWorkStation():
        raise ctypes.WinError(ctypes.get_last_error(), "LockWorkStation")
    log.info("화면 잠금")
