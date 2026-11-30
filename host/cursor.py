"""원격 PC 커서 모양 가져오기: GetCursorInfo의 커서 핸들 → GetIconInfo → 비트맵 → RGBA.

화면 캡처(DXGI)에는 커서가 들어가지 않으므로, 커서 모양을 따로 보내서 뷰어가 CSS 커서로 그린다.
그래서 뷰어 쪽 마우스는 지연 없이 움직이면서도 원격 PC의 커서 모양(화살표, I자, 크기 조절 등)이 보인다.
"""
from __future__ import annotations

import base64
import ctypes
from ctypes import wintypes

import numpy as np

user32 = ctypes.WinDLL("user32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)


class ICONINFO(ctypes.Structure):
    _fields_ = [("fIcon", wintypes.BOOL), ("xHotspot", wintypes.DWORD), ("yHotspot", wintypes.DWORD),
                ("hbmMask", wintypes.HBITMAP), ("hbmColor", wintypes.HBITMAP)]


class BITMAP(ctypes.Structure):
    _fields_ = [("bmType", wintypes.LONG), ("bmWidth", wintypes.LONG), ("bmHeight", wintypes.LONG),
                ("bmWidthBytes", wintypes.LONG), ("bmPlanes", wintypes.WORD), ("bmBitsPixel", wintypes.WORD),
                ("bmBits", wintypes.LPVOID)]


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [("biSize", wintypes.DWORD), ("biWidth", wintypes.LONG), ("biHeight", wintypes.LONG),
                ("biPlanes", wintypes.WORD), ("biBitCount", wintypes.WORD), ("biCompression", wintypes.DWORD),
                ("biSizeImage", wintypes.DWORD), ("biXPelsPerMeter", wintypes.LONG),
                ("biYPelsPerMeter", wintypes.LONG), ("biClrUsed", wintypes.DWORD),
                ("biClrImportant", wintypes.DWORD)]


class BITMAPINFO(ctypes.Structure):
    _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", wintypes.DWORD * 3)]


user32.GetIconInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(ICONINFO)]
user32.GetIconInfo.restype = wintypes.BOOL
user32.GetDC.argtypes = [wintypes.HWND]
user32.GetDC.restype = wintypes.HDC
user32.ReleaseDC.argtypes = [wintypes.HWND, wintypes.HDC]
gdi32.GetObjectW.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p]
gdi32.GetDIBits.argtypes = [wintypes.HDC, wintypes.HBITMAP, wintypes.UINT, wintypes.UINT, ctypes.c_void_p,
                            ctypes.POINTER(BITMAPINFO), wintypes.UINT]
gdi32.DeleteObject.argtypes = [wintypes.HANDLE]

MAX_SIZE = 128  # 브라우저가 CSS 커서로 받는 최대 크기


def _bitmap_size(hbm) -> tuple[int, int]:
    bm = BITMAP()
    gdi32.GetObjectW(hbm, ctypes.sizeof(bm), ctypes.byref(bm))
    return bm.bmWidth, bm.bmHeight


def _pixels(hbm, w: int, h: int) -> np.ndarray:
    """비트맵을 32비트 BGRA (h, w, 4)로 읽는다 (흑백 비트맵이면 0=검정, 1=흰색)."""
    bmi = BITMAPINFO()
    bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
    bmi.bmiHeader.biWidth = w
    bmi.bmiHeader.biHeight = -h  # 위에서 아래로
    bmi.bmiHeader.biPlanes = 1
    bmi.bmiHeader.biBitCount = 32
    buf = (ctypes.c_uint8 * (w * h * 4))()
    hdc = user32.GetDC(None)
    try:
        gdi32.GetDIBits(hdc, hbm, 0, h, buf, ctypes.byref(bmi), 0)
    finally:
        user32.ReleaseDC(None, hdc)
    return np.frombuffer(buf, dtype=np.uint8).reshape(h, w, 4).copy()


def _outline(mask: np.ndarray) -> np.ndarray:
    """mask 주변 1픽셀 테두리."""
    grown = mask.copy()
    grown[1:] |= mask[:-1]
    grown[:-1] |= mask[1:]
    grown[:, 1:] |= mask[:, :-1]
    grown[:, :-1] |= mask[:, 1:]
    return grown & ~mask


def _extract(hcursor) -> tuple[np.ndarray, int, int] | None:
    """커서 핸들 → (RGBA 배열, 핫스팟 x, y). 실패하면 None."""
    ii = ICONINFO()
    if not hcursor or not user32.GetIconInfo(hcursor, ctypes.byref(ii)):
        return None
    try:
        if ii.hbmColor:  # 컬러 커서 (대부분의 최신 커서)
            w, h = _bitmap_size(ii.hbmColor)
            bgra = _pixels(ii.hbmColor, w, h)
            rgba = bgra[..., [2, 1, 0, 3]].copy()
            if not rgba[..., 3].any():  # 알파가 없으면 마스크로 투명 영역을 정한다
                mask = _pixels(ii.hbmMask, w, h)[..., 0] > 127  # 1 = 투명
                rgba[..., 3] = np.where(mask, 0, 255)
        else:  # 흑백 커서: 마스크가 위(AND) / 아래(XOR) 두 장 붙어 있다 (예: 글자 입력 I자)
            w, h2 = _bitmap_size(ii.hbmMask)
            h = h2 // 2
            bits = _pixels(ii.hbmMask, w, h2)[..., 0] > 127
            and_m, xor_m = bits[:h], bits[h:]
            rgba = np.zeros((h, w, 4), dtype=np.uint8)
            rgba[~and_m & ~xor_m] = (0, 0, 0, 255)  # 검정
            rgba[~and_m & xor_m] = (255, 255, 255, 255)  # 흰색
            invert = and_m & xor_m  # 화면 반전 픽셀 → 검정 + 흰 테두리 (어느 배경에서나 보이게)
            rgba[invert] = (0, 0, 0, 255)
            ring = _outline(invert) & (rgba[..., 3] == 0)
            rgba[ring] = (255, 255, 255, 255)
        return rgba, int(ii.xHotspot), int(ii.yHotspot)
    finally:
        if ii.hbmMask:
            gdi32.DeleteObject(ii.hbmMask)
        if ii.hbmColor:
            gdi32.DeleteObject(ii.hbmColor)


# --- 선명한 커서 ---------------------------------------------------------------
# GetIconInfo는 커서를 '기본 크기'(보통 32px)로만 준다. 그런데 설정에서 포인터 크기를 키웠거나
# (예: 48px) 고해상도 화면이면 Windows가 큰 원본을 32px로 거칠게 줄인 그림이 나와서 흐릿하다.
# 그래서 Windows 기본 커서(화살표, I자, 손 모양 등)는 사용자의 커서 파일(.cur)을 원본 크기로 직접 읽어
# 1배(지금 크기)와 2배(고해상도 뷰어용) 그림을 깔끔하게 줄여서 만든다. 앱이 직접 만든 커서는 그대로.
IDC_NAMES = {  # LoadCursor(NULL, IDC_*) 번호 → 레지스트리(제어판\커서) 이름
    32512: "Arrow", 32513: "IBeam", 32514: "Wait", 32515: "Crosshair", 32516: "UpArrow",
    32642: "SizeNWSE", 32643: "SizeNESW", 32644: "SizeWE", 32645: "SizeNS", 32646: "SizeAll",
    32648: "No", 32649: "Hand", 32650: "AppStarting", 32651: "Help", 32671: "Pin", 32672: "Person",
}
IMAGE_CURSOR, LR_LOADFROMFILE = 2, 0x10
user32.LoadCursorW.argtypes = [wintypes.HINSTANCE, ctypes.c_void_p]
user32.LoadCursorW.restype = wintypes.HANDLE
user32.LoadImageW.argtypes = [wintypes.HINSTANCE, wintypes.LPCWSTR, wintypes.UINT, ctypes.c_int, ctypes.c_int,
                              wintypes.UINT]
user32.LoadImageW.restype = wintypes.HANDLE
user32.DestroyCursor.argtypes = [wintypes.HANDLE]


def _system_cursor_names() -> dict[int, str]:
    """지금 쓰이는 Windows 기본 커서 핸들 → 이름 (같은 세션에서는 모든 프로그램이 같은 핸들을 쓴다)."""
    out = {}
    for idc, name in IDC_NAMES.items():
        h = user32.LoadCursorW(None, ctypes.c_void_p(idc))
        if h:
            out[int(h)] = name
    return out


def _cur_sizes(path: str) -> list[int]:
    """.cur 파일에 들어 있는 그림 크기들 (애니메이션 .ani는 빈 목록)."""
    try:
        with open(path, "rb") as f:
            head = f.read(6 + 16 * 32)
    except OSError:
        return []
    if len(head) < 6 or head[:4] == b"RIFF" or head[2:4] != b"\x02\x00":
        return []
    n = int.from_bytes(head[4:6], "little")
    return sorted({head[6 + 16 * i] or 256 for i in range(min(n, 32)) if 6 + 16 * i < len(head)})


def _area_weights(n_in: int, n_out: int) -> np.ndarray:
    """면적 평균 축소용 가중치 (n_out × n_in)."""
    s = n_in / n_out
    m = np.zeros((n_out, n_in))
    for i in range(n_out):
        a, b = i * s, (i + 1) * s
        for j in range(int(a), min(int(np.ceil(b)), n_in)):
            m[i, j] = min(b, j + 1) - max(a, j)
    return m / s


def _resize(rgba: np.ndarray, w: int, h: int) -> np.ndarray:
    """RGBA를 (w, h)로 깔끔하게 줄인다 (알파를 곱한 상태로 면적 평균 → 가장자리 번짐 없음)."""
    if rgba.shape[:2] == (h, w):
        return rgba
    src = rgba.astype(np.float64)
    a = src[..., 3:4] / 255.0
    pre = np.concatenate([src[..., :3] * a, src[..., 3:4]], axis=-1)
    tmp = np.tensordot(_area_weights(src.shape[0], h), pre, axes=(1, 0))  # 세로 축소 (h, W, 4)
    out = np.tensordot(tmp, _area_weights(src.shape[1], w), axes=(1, 1)).transpose(0, 2, 1)  # 가로 (h, w, 4)
    alpha = out[..., 3:4]
    rgb = np.divide(out[..., :3] * 255.0, alpha, out=np.zeros_like(out[..., :3]), where=alpha > 0)
    return np.clip(np.concatenate([rgb, alpha], axis=-1) + 0.5, 0, 255).astype(np.uint8)


def _from_file(path: str, w: int, h: int) -> tuple[np.ndarray, np.ndarray] | None:
    """커서 파일을 원본 크기로 읽어 (w×h, 2w×2h) 두 장을 만든다. 원본이 작으면 None."""
    sizes = _cur_sizes(path)
    if not sizes or max(sizes) <= max(w, h):
        return None  # 지금보다 큰 원본이 없음 → 개선할 것 없음
    big = [s for s in sizes if s >= 2 * max(w, h)]
    n = big[0] if big else sizes[-1]
    hc = user32.LoadImageW(None, path, IMAGE_CURSOR, n, n, LR_LOADFROMFILE)
    if not hc:
        return None
    try:
        got = _extract(hc)
    finally:
        user32.DestroyCursor(hc)
    if got is None:
        return None
    src = got[0]
    one = _resize(src, w, h)
    two = _resize(src, 2 * w, 2 * h) if big else None
    return one, two


def _b64(a: np.ndarray) -> str:
    return base64.b64encode(np.ascontiguousarray(a).tobytes()).decode()


def cursor_shape(hcursor: int, files: dict[str, str] | None = None, names: dict[int, str] | None = None) -> dict | None:
    """커서 핸들 → {w, h, hx, hy, rgba(base64)[, rgba2(2배 크기)]}. 실패하면 None.

    files/names가 있으면 Windows 기본 커서는 원본 파일에서 선명한 그림을 만든다.
    """
    got = _extract(hcursor)
    if got is None:
        return None
    rgba, hx, hy = got
    h, w = rgba.shape[:2]
    rgba2 = None
    name = (names or {}).get(int(hcursor))
    path = (files or {}).get(name) if name else None
    if path and w <= 64 and h <= 64:
        try:
            sharp = _from_file(path, w, h)
        except Exception:
            sharp = None
        if sharp is not None:
            rgba, rgba2 = sharp
    if w > MAX_SIZE or h > MAX_SIZE:  # 너무 큰 커서는 잘라낸다 (핫스팟 기준)
        rgba = rgba[:MAX_SIZE, :MAX_SIZE]
        h, w = rgba.shape[:2]
        hx, hy = min(hx, w - 1), min(hy, h - 1)
    out = {"w": int(w), "h": int(h), "hx": hx, "hy": hy, "rgba": _b64(rgba)}
    if rgba2 is not None:
        out["rgba2"] = _b64(rgba2)  # 뷰어 화면이 고해상도(레티나 등)일 때 쓰는 2배 그림
    return out


class CursorShapes:
    """커서 핸들별로 한 번만 추출해 둔다 (같은 핸들은 같은 모양)."""

    def __init__(self) -> None:
        self.cache: dict[int, dict | None] = {}
        self.files: dict[str, str] | None = None  # 사용자의 커서 파일 (처음 필요할 때 읽음)
        self.names: dict[int, str] = {}

    def get(self, hcursor: int) -> dict | None:
        if hcursor not in self.cache:
            if len(self.cache) > 128:
                self.cache.clear()
            if self.files is None:
                try:
                    from .usersession import cursor_files

                    self.files = cursor_files()
                    self.names = _system_cursor_names()
                except Exception:
                    self.files = {}
            try:
                self.cache[hcursor] = cursor_shape(hcursor, self.files, self.names)
            except Exception:
                self.cache[hcursor] = None
        return self.cache[hcursor]
