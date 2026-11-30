"""원격 PC 화면 해상도 바꾸기 (뷰어에서 '보이는 해상도' 조절).

ChangeDisplaySettingsEx를 '임시'(레지스트리에 저장 안 함)로 호출한다. 그래서
- 접속을 끊으면 원래 해상도로 되돌리고,
- 호스트가 비정상 종료돼도 PC를 다시 켜거나 로그아웃하면 원래대로 돌아오며,
- 혹시 몰라 바꿔 둔 모니터를 data/display_changed.json에 적어 두고 다음 시작 때 되돌린다.
해상도 변경은 입력 데스크톱에 붙은 스레드에서 해야 하므로 InputThread.submit()으로 실행한다.
"""
from __future__ import annotations

import ctypes
import json
import logging
from ctypes import wintypes

from . import config

log = logging.getLogger("remote.display")

user32 = ctypes.WinDLL("user32", use_last_error=True)


class DEVMODEW(ctypes.Structure):
    _fields_ = [
        ("dmDeviceName", wintypes.WCHAR * 32), ("dmSpecVersion", wintypes.WORD),
        ("dmDriverVersion", wintypes.WORD), ("dmSize", wintypes.WORD), ("dmDriverExtra", wintypes.WORD),
        ("dmFields", wintypes.DWORD),
        # 디스플레이용 공용체 부분
        ("dmPositionX", wintypes.LONG), ("dmPositionY", wintypes.LONG),
        ("dmDisplayOrientation", wintypes.DWORD), ("dmDisplayFixedOutput", wintypes.DWORD),
        ("dmColor", ctypes.c_short), ("dmDuplex", ctypes.c_short), ("dmYResolution", ctypes.c_short),
        ("dmTTOption", ctypes.c_short), ("dmCollate", ctypes.c_short), ("dmFormName", wintypes.WCHAR * 32),
        ("dmLogPixels", wintypes.WORD), ("dmBitsPerPel", wintypes.DWORD), ("dmPelsWidth", wintypes.DWORD),
        ("dmPelsHeight", wintypes.DWORD), ("dmDisplayFlags", wintypes.DWORD),
        ("dmDisplayFrequency", wintypes.DWORD), ("dmICMMethod", wintypes.DWORD),
        ("dmICMIntent", wintypes.DWORD), ("dmMediaType", wintypes.DWORD), ("dmDitherType", wintypes.DWORD),
        ("dmReserved1", wintypes.DWORD), ("dmReserved2", wintypes.DWORD),
        ("dmPanningWidth", wintypes.DWORD), ("dmPanningHeight", wintypes.DWORD),
    ]


assert ctypes.sizeof(DEVMODEW) == 220

user32.EnumDisplaySettingsExW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, ctypes.POINTER(DEVMODEW),
                                          wintypes.DWORD]
user32.EnumDisplaySettingsExW.restype = wintypes.BOOL
user32.ChangeDisplaySettingsExW.argtypes = [wintypes.LPCWSTR, ctypes.POINTER(DEVMODEW), wintypes.HWND,
                                            wintypes.DWORD, ctypes.c_void_p]
user32.ChangeDisplaySettingsExW.restype = ctypes.c_long

ENUM_CURRENT_SETTINGS = 0xFFFFFFFF
ENUM_REGISTRY_SETTINGS = 0xFFFFFFFE
DM_PELSWIDTH, DM_PELSHEIGHT, DM_DISPLAYFREQUENCY = 0x80000, 0x100000, 0x400000
DISP_CHANGE = {0: "성공", 1: "재시작 필요", -1: "실패", -2: "지원하지 않는 해상도", -3: "저장 실패",
               -4: "잘못된 설정", -5: "잘못된 값", -6: "모니터 설정 잘못됨"}
MARKER = "display_changed.json"


def _mode(device: str, i: int) -> DEVMODEW | None:
    dm = DEVMODEW()
    dm.dmSize = ctypes.sizeof(DEVMODEW)
    return dm if user32.EnumDisplaySettingsExW(device, i, ctypes.byref(dm), 0) else None


def _wh(dm: DEVMODEW) -> dict:
    return {"w": int(dm.dmPelsWidth), "h": int(dm.dmPelsHeight), "hz": int(dm.dmDisplayFrequency)}


def modes(device: str) -> dict:
    """{cur, orig, list}: 지금 해상도, 원래(저장된) 해상도, 고를 수 있는 해상도 목록 (큰 것부터)."""
    cur = _mode(device, ENUM_CURRENT_SETTINGS)
    if cur is None:
        raise OSError(f"모니터 정보를 읽을 수 없습니다: {device}")
    orig = _mode(device, ENUM_REGISTRY_SETTINGS) or cur
    rotated = cur.dmDisplayOrientation in (1, 3)  # 세로 모드: 목록도 가로/세로를 바꿔서 보여 준다
    best: dict[tuple[int, int], int] = {}
    i = 0
    while (dm := _mode(device, i)) is not None:
        i += 1
        if dm.dmBitsPerPel != cur.dmBitsPerPel or dm.dmPelsWidth < 640 or dm.dmPelsHeight < 480:
            continue
        w, h = int(dm.dmPelsWidth), int(dm.dmPelsHeight)
        if rotated:
            w, h = h, w
        best[(w, h)] = max(best.get((w, h), 0), int(dm.dmDisplayFrequency))
    lst = [{"w": w, "h": h, "hz": hz} for (w, h), hz in sorted(best.items(), key=lambda kv: -kv[0][0] * kv[0][1])]
    return {"cur": _wh(cur), "orig": _wh(orig), "list": lst}


def set_mode(device: str, w: int, h: int) -> None:
    """해상도를 임시로 바꾼다 (레지스트리에 저장하지 않음). 주사율은 지금 것을 유지할 수 있으면 유지."""
    cur = _mode(device, ENUM_CURRENT_SETTINGS)
    if cur is None:
        raise OSError(f"모니터 정보를 읽을 수 없습니다: {device}")
    if cur.dmDisplayOrientation in (1, 3):
        w, h = h, w  # 세로 모드에서는 드라이버 기준 가로/세로가 반대
    # 같은 해상도에서 지금 주사율이 되면 그대로, 아니면 그 해상도의 가장 높은 주사율
    hz, i = 0, 0
    while (dm := _mode(device, i)) is not None:
        i += 1
        if (dm.dmPelsWidth, dm.dmPelsHeight, dm.dmBitsPerPel) == (w, h, cur.dmBitsPerPel):
            f = int(dm.dmDisplayFrequency)
            if f == cur.dmDisplayFrequency or (hz != cur.dmDisplayFrequency and f > hz):
                hz = f
    if not hz:
        raise ValueError(f"이 모니터가 지원하지 않는 해상도입니다: {w}×{h}")
    dm = DEVMODEW()
    dm.dmSize = ctypes.sizeof(DEVMODEW)
    dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency = w, h, hz
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY
    _mark(device, True)
    r = user32.ChangeDisplaySettingsExW(device, ctypes.byref(dm), None, 0, None)
    if r != 0:
        raise OSError(f"해상도를 바꾸지 못했습니다 ({DISP_CHANGE.get(r, r)})")
    log.info("해상도 변경: %s → %d×%d %dHz", device, w, h, hz)


def restore(device: str) -> None:
    """원래(저장된) 해상도로 되돌린다."""
    r = user32.ChangeDisplaySettingsExW(device, None, None, 0, None)
    if r != 0:
        log.warning("해상도를 되돌리지 못함 (%s): %s", device, DISP_CHANGE.get(r, r))
        return
    _mark(device, False)
    log.info("해상도 되돌림: %s", device)


def restore_leftovers() -> None:
    """지난번에 바꾼 채로 호스트가 꺼졌으면 되돌린다 (호스트 시작 때 한 번)."""
    for device in _marked():
        cur, orig = _mode(device, ENUM_CURRENT_SETTINGS), _mode(device, ENUM_REGISTRY_SETTINGS)
        if cur is not None and orig is not None and _wh(cur) != _wh(orig):
            restore(device)
        else:
            _mark(device, False)


def _marked() -> list[str]:
    try:
        return list(json.loads((config.DATA_DIR / MARKER).read_text(encoding="utf-8")))
    except (OSError, ValueError):
        return []


def _mark(device: str, on: bool) -> None:
    devs = set(_marked())
    devs = devs | {device} if on else devs - {device}
    path = config.DATA_DIR / MARKER
    try:
        if devs:
            path.write_text(json.dumps(sorted(devs)), encoding="utf-8")
        elif path.exists():
            path.unlink()
    except OSError as e:
        log.debug("해상도 표시 파일 기록 실패: %s", e)
