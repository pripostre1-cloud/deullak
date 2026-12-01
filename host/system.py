"""시스템 모드 감시 프로그램 (--supervisor).

부팅할 때 작업 스케줄러가 SYSTEM 권한으로 이 프로그램을 '세션 0'에서 실행한다.
세션 0에서는 화면을 캡처하거나 조작할 수 없으므로, 지금 화면에 연결된 세션(콘솔 세션 —
로그인 전이면 로그인 화면)을 찾아 그 안에 호스트(--agent)를 SYSTEM 권한으로 띄운다.
SYSTEM 권한 호스트는 잠금 화면과 UAC 확인 창(Winlogon 데스크톱)까지 캡처하고 조작할 수 있다.

- 호스트가 죽으면 다시 띄운다 (연속으로 죽으면 간격을 늘려 가며).
- 사용자가 바뀌거나(빠른 사용자 전환) 원격 데스크톱 세션으로 바뀌면 그 세션으로 옮겨 띄운다.
- 감시 프로그램이 끝나면(작업 중지) 작업 개체(Job) 덕분에 호스트도 같이 끝난다.
- SYSTEM이 아닐 때(테스트)는 지금 세션에 일반 권한으로 띄운다.
"""
from __future__ import annotations

import ctypes
import logging
import os
import sys
import time
from ctypes import wintypes

from . import config

log = logging.getLogger("remote.system")

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)

TOKEN_ALL_ACCESS = 0xF01FF
MAXIMUM_ALLOWED = 0x02000000
SECURITY_IMPERSONATION = 2
TOKEN_PRIMARY = 1
TOKEN_SESSION_ID = 12
CREATE_SUSPENDED = 0x00000004
CREATE_NO_WINDOW = 0x08000000
CREATE_BREAKAWAY_FROM_JOB = 0x01000000
WAIT_TIMEOUT = 0x102
NO_SESSION = 0xFFFFFFFF
JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000
JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS = 9


class STARTUPINFOW(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("lpReserved", wintypes.LPWSTR), ("lpDesktop", wintypes.LPWSTR),
                ("lpTitle", wintypes.LPWSTR), ("dwX", wintypes.DWORD), ("dwY", wintypes.DWORD),
                ("dwXSize", wintypes.DWORD), ("dwYSize", wintypes.DWORD), ("dwXCountChars", wintypes.DWORD),
                ("dwYCountChars", wintypes.DWORD), ("dwFillAttribute", wintypes.DWORD),
                ("dwFlags", wintypes.DWORD), ("wShowWindow", wintypes.WORD), ("cbReserved2", wintypes.WORD),
                ("lpReserved2", ctypes.c_void_p), ("hStdInput", wintypes.HANDLE),
                ("hStdOutput", wintypes.HANDLE), ("hStdError", wintypes.HANDLE)]


class PROCESS_INFORMATION(ctypes.Structure):
    _fields_ = [("hProcess", wintypes.HANDLE), ("hThread", wintypes.HANDLE),
                ("dwProcessId", wintypes.DWORD), ("dwThreadId", wintypes.DWORD)]


class IO_COUNTERS(ctypes.Structure):
    _fields_ = [(n, ctypes.c_ulonglong) for n in ("ReadOperationCount", "WriteOperationCount",
                                                  "OtherOperationCount", "ReadTransferCount",
                                                  "WriteTransferCount", "OtherTransferCount")]


class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [("PerProcessUserTimeLimit", ctypes.c_longlong), ("PerJobUserTimeLimit", ctypes.c_longlong),
                ("LimitFlags", wintypes.DWORD), ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t), ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t), ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD)]


class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION), ("IoInfo", IO_COUNTERS),
                ("ProcessMemoryLimit", ctypes.c_size_t), ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t), ("PeakJobMemoryUsed", ctypes.c_size_t)]


kernel32.WTSGetActiveConsoleSessionId.restype = wintypes.DWORD
kernel32.GetCurrentProcess.restype = wintypes.HANDLE
kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
kernel32.CreateJobObjectW.restype = wintypes.HANDLE
kernel32.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
kernel32.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
kernel32.ResumeThread.argtypes = [wintypes.HANDLE]
kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
kernel32.WaitForSingleObject.restype = wintypes.DWORD
kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CreateProcessW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, ctypes.c_void_p, ctypes.c_void_p,
                                    wintypes.BOOL, wintypes.DWORD, ctypes.c_void_p, wintypes.LPCWSTR,
                                    ctypes.POINTER(STARTUPINFOW), ctypes.POINTER(PROCESS_INFORMATION)]
advapi32.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
advapi32.DuplicateTokenEx.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.c_void_p, ctypes.c_int,
                                      ctypes.c_int, ctypes.POINTER(wintypes.HANDLE)]
advapi32.SetTokenInformation.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
advapi32.CreateProcessAsUserW.argtypes = [wintypes.HANDLE, wintypes.LPCWSTR, wintypes.LPWSTR, ctypes.c_void_p,
                                          ctypes.c_void_p, wintypes.BOOL, wintypes.DWORD, ctypes.c_void_p,
                                          wintypes.LPCWSTR, ctypes.POINTER(STARTUPINFOW),
                                          ctypes.POINTER(PROCESS_INFORMATION)]
advapi32.GetUserNameW.argtypes = [wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD)]


def _check(ok, what: str) -> None:
    if not ok:
        raise ctypes.WinError(ctypes.get_last_error(), what)


def is_system() -> bool:
    buf = ctypes.create_unicode_buffer(257)
    n = wintypes.DWORD(257)
    advapi32.GetUserNameW(buf, ctypes.byref(n))
    return buf.value.upper() == "SYSTEM"


def agent_command(extra: list[str]) -> tuple[str, str, str]:
    """호스트(--agent)를 띄울 (실행 파일, 명령줄, 작업 폴더). exe로 묶였으면 그 exe, 아니면 창 없는 pythonw."""
    args = ["--agent", "--data-dir", str(config.DATA_DIR), *extra]
    if getattr(sys, "frozen", False):
        exe = sys.executable
        cmd = [exe, *args]
    else:
        exe = os.path.join(os.path.dirname(sys.executable), "pythonw.exe")
        if not os.path.exists(exe):
            exe = sys.executable
        cmd = [exe, "-m", "host", *args]
    cmdline = " ".join(f'"{c}"' if (" " in c or not c) else c for c in cmd)
    return exe, cmdline, str(config.ROOT)


def helper_command(args: list[str]) -> str:
    """클립보드 도우미(host.cliphelper)를 사용자 권한으로 띄울 명령줄 (exe로 묶였으면 그 exe에 --clip-helper)."""
    if getattr(sys, "frozen", False):
        cmd = [sys.executable, "--clip-helper", *args]
    else:
        exe = os.path.join(os.path.dirname(sys.executable), "pythonw.exe")
        if not os.path.exists(exe):
            exe = sys.executable
        cmd = [exe, "-m", "host.cliphelper", *args]
    return " ".join(f'"{c}"' if (" " in c or not c) else c for c in cmd)


class Agent:
    """세션 하나에 띄운 호스트 프로세스 (작업 개체로 묶어서, 손자 프로세스까지 한 번에 끝낼 수 있게)."""

    def __init__(self, session: int, extra: list[str]) -> None:
        self.session = session
        self.started = time.monotonic()
        self.job = kernel32.CreateJobObjectW(None, None)
        _check(self.job, "CreateJobObject")
        info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        _check(kernel32.SetInformationJobObject(self.job, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                                                ctypes.byref(info), ctypes.sizeof(info)), "SetInformationJobObject")
        exe, cmdline, cwd = agent_command(extra)
        si = STARTUPINFOW()
        si.cb = ctypes.sizeof(si)
        si.lpDesktop = "winsta0\\default"
        pi = PROCESS_INFORMATION()
        flags = CREATE_SUSPENDED | CREATE_NO_WINDOW
        cmd_buf = ctypes.create_unicode_buffer(cmdline)
        if is_system():
            # 내 SYSTEM 토큰을 복제해서 세션 번호만 바꾼 뒤, 그 세션에 프로세스를 만든다
            tok, dup = wintypes.HANDLE(), wintypes.HANDLE()
            _check(advapi32.OpenProcessToken(kernel32.GetCurrentProcess(), TOKEN_ALL_ACCESS, ctypes.byref(tok)),
                   "OpenProcessToken")
            try:
                _check(advapi32.DuplicateTokenEx(tok, MAXIMUM_ALLOWED, None, SECURITY_IMPERSONATION,
                                                 TOKEN_PRIMARY, ctypes.byref(dup)), "DuplicateTokenEx")
                sid = wintypes.DWORD(session)
                _check(advapi32.SetTokenInformation(dup, TOKEN_SESSION_ID, ctypes.byref(sid), ctypes.sizeof(sid)),
                       "SetTokenInformation")
                _check(advapi32.CreateProcessAsUserW(dup, exe, cmd_buf, None, None, False, flags, None, cwd,
                                                     ctypes.byref(si), ctypes.byref(pi)), "CreateProcessAsUser")
            finally:
                kernel32.CloseHandle(tok)
                if dup:
                    kernel32.CloseHandle(dup)
        else:  # 테스트용: 지금 세션에 일반 권한으로
            _check(kernel32.CreateProcessW(exe, cmd_buf, None, None, False, flags, None, cwd,
                                           ctypes.byref(si), ctypes.byref(pi)), "CreateProcess")
        kernel32.AssignProcessToJobObject(self.job, pi.hProcess)  # 실패해도(이미 다른 작업에 속함) 계속
        kernel32.ResumeThread(pi.hThread)
        kernel32.CloseHandle(pi.hThread)
        self.process = pi.hProcess
        self.pid = pi.dwProcessId

    def alive(self) -> bool:
        return kernel32.WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT

    def exit_code(self) -> int:
        code = wintypes.DWORD(0)
        kernel32.GetExitCodeProcess(self.process, ctypes.byref(code))
        return code.value

    def stop(self) -> None:
        kernel32.TerminateJobObject(self.job, 0)
        kernel32.CloseHandle(self.process)
        kernel32.CloseHandle(self.job)


def supervise(extra: list[str]) -> None:
    log.info("시스템 모드 감시 시작 (SYSTEM 권한: %s, 데이터: %s)", is_system(), config.DATA_DIR)
    agent: Agent | None = None
    backoff = 1.0
    while True:
        session = kernel32.WTSGetActiveConsoleSessionId()
        if agent is not None:
            if not agent.alive():
                log.warning("호스트가 종료됨 (코드 %d) → %.0f초 뒤 다시 시작", agent.exit_code(), backoff)
                agent.stop()
                agent = None
                time.sleep(backoff)
                backoff = min(backoff * 2, 60.0)
                continue
            if session != agent.session:
                log.info("화면 세션이 바뀜 (%d → %d) → 호스트를 옮겨서 다시 시작", agent.session, session)
                agent.stop()
                agent = None
            elif time.monotonic() - agent.started > 60:
                backoff = 1.0  # 1분 넘게 잘 돌았으면 재시작 간격 초기화
        if agent is None and session != NO_SESSION:
            try:
                agent = Agent(session, extra)
                log.info("호스트 시작: 세션 %d, pid %d", session, agent.pid)
            except OSError as e:
                log.error("호스트를 시작하지 못함: %s", e)
                time.sleep(5)
        time.sleep(1.0)
