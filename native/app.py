"""네이티브 뷰어 창: SDL2(Direct3D 11)로 영상을 그리고 키보드/마우스/소리/커서/클립보드를 처리한다.

스레드
- 메인: SDL 창, 이벤트, 그리기 (SDL은 창을 만든 스레드에서만 그릴 수 있다)
- net: 호스트와 WebSocket (native/net.py)
- decode: 영상 디코딩 (native/video.py) → 새 프레임이 나오면 메인을 깨워서 바로 그린다
- keyhook: 시스템 키(Win, Alt+Tab 등) 가로채기 (remote_viewer.KeyGrabber)
"""
from __future__ import annotations

import base64
import collections
import ctypes
import logging
import os
import threading
import time
import warnings

warnings.filterwarnings("ignore", message=".*pysdl2-dll.*")
import sdl2 as S  # noqa: E402
import sdl2.sdlttf as TTF  # noqa: E402

from remote_viewer import KeyGrabber  # noqa: E402

from . import login  # noqa: E402
from .audio import AudioOut  # noqa: E402
from .keys import SDL_TO_CODE  # noqa: E402
from .net import Net, now_ms  # noqa: E402
from .video import Decoder  # noqa: E402

log = logging.getLogger("native.app")

BITRATES = [5, 10, 20, 35, 50, 80, 120]
CODECS = ["h264", "hevc", "av1"]
CODEC_LABEL = {"h264": "H.264", "hevc": "H.265", "av1": "AV1"}
HOTKEY_MODS = S.KMOD_CTRL | S.KMOD_ALT | S.KMOD_SHIFT
HELP = ("Ctrl+Alt+Shift +  K 시스템 키 · S 통계 · F 전체화면 · M 게임 마우스 · V 수직동기 · C 코덱 · D 디코더 · "
        "↑↓ 화질 · 1~9 모니터 · L 화면 잠금 · Q 종료")
# 호스트의 색 변환에 맞춘 SDL YUV 변환 방식 (AVColorSpace → SDL_YUV_CONVERSION_MODE; PySDL2에 상수가 없어서 값으로)
YUV_JPEG, YUV_BT601, YUV_BT709 = 0, 1, 2
YUV_MODES = {1: YUV_BT709, 5: YUV_BT601, 6: YUV_BT601}
FONT = os.path.join(os.environ.get("WINDIR", r"C:\Windows"), "Fonts", "malgun.ttf")


def _u8(addr: int):
    return ctypes.cast(addr, ctypes.POINTER(ctypes.c_uint8))


class Stats:
    def __init__(self) -> None:
        self.reset()

    def reset(self) -> None:
        self.shown = self.recv = self.bytes = 0
        self.lat: list[float] = []
        self.dec: list[float] = []
        self.draw: list[float] = []


class Viewer:
    def __init__(self, cfg: dict, url: str, ssl, hidden: bool = False) -> None:
        self.cfg = cfg
        self.url = url
        self.running = True
        self.streaming = False
        self.host = ""
        self.host_codecs: dict = {}
        self.host_audio = False
        self.video = {"w": 0, "h": 0, "codec": "", "encoder": "", "monitor": -1}
        self.monitors: list = []
        self.hstat: dict = {}
        self.state_text = "호스트에 연결 중…"
        self.toast_text, self.toast_until = "", 0.0
        self.rel_mouse = False
        self.buttons: set[int] = set()
        self.swallowed: set[int] = set()
        self.pending_mm: tuple[float, float] | None = None
        self.pending_rel = [0, 0]
        self.wheel_acc = [0.0, 0.0]
        self.cursors: dict = {}
        self.cursor_state = {"id": None, "v": True}
        self.stats = Stats()
        self.stats_lines = ""
        self.need_redraw = True

        # --- SDL ---
        S.SDL_SetHint(S.SDL_HINT_WINDOWS_DPI_AWARENESS, b"permonitorv2")
        S.SDL_SetHint(S.SDL_HINT_RENDER_DRIVER, b"direct3d11")
        S.SDL_SetHint(S.SDL_HINT_RENDER_SCALE_QUALITY, b"1")  # 확대/축소는 선형 보간
        S.SDL_SetHint(S.SDL_HINT_MOUSE_FOCUS_CLICKTHROUGH, b"1")  # 창을 활성화하는 클릭도 원격으로
        S.SDL_SetHint(S.SDL_HINT_VIDEO_MINIMIZE_ON_FOCUS_LOSS, b"0")
        if S.SDL_Init(S.SDL_INIT_VIDEO | S.SDL_INIT_AUDIO | S.SDL_INIT_EVENTS) != 0:
            raise RuntimeError("SDL 초기화 실패: " + S.SDL_GetError().decode(errors="replace"))
        self.uev = S.SDL_RegisterEvents(1)
        usable = S.SDL_Rect()
        S.SDL_GetDisplayUsableBounds(0, ctypes.byref(usable))
        mode = S.SDL_DisplayMode()
        S.SDL_GetCurrentDisplayMode(0, ctypes.byref(mode))
        self.refresh = mode.refresh_rate or 60
        ddpi, hdpi, vdpi = ctypes.c_float(), ctypes.c_float(), ctypes.c_float()
        self.dpi = (hdpi.value / 96.0) if S.SDL_GetDisplayDPI(0, ctypes.byref(ddpi), ctypes.byref(hdpi),
                                                                ctypes.byref(vdpi)) == 0 else 1.0
        w = int(usable.w * 0.8)
        h = min(int(w * 9 / 16), int(usable.h * 0.9))
        self.win = S.SDL_CreateWindow("원격 뷰어".encode(), S.SDL_WINDOWPOS_CENTERED, S.SDL_WINDOWPOS_CENTERED, w, h,
                                      S.SDL_WINDOW_RESIZABLE | S.SDL_WINDOW_ALLOW_HIGHDPI
                                      | (S.SDL_WINDOW_HIDDEN if hidden else 0))  # 숨김은 시험용
        flags = S.SDL_RENDERER_ACCELERATED | (S.SDL_RENDERER_PRESENTVSYNC if cfg.get("vsync") else 0)
        self.ren = S.SDL_CreateRenderer(self.win, -1, flags)
        if not self.ren:
            raise RuntimeError("그리기 장치를 만들지 못함: " + S.SDL_GetError().decode(errors="replace"))
        S.SDL_StopTextInput()  # 이 기기의 IME를 끈다 (한글 입력은 원격 PC의 IME가 처리)
        self.tex = None
        self.tex_key = None
        self.dst = S.SDL_Rect(0, 0, 0, 0)
        TTF.TTF_Init()
        self.font = TTF.TTF_OpenFont(FONT.encode(), max(12, int(13 * self.dpi)))
        self.overlay = None  # (텍스처, w, h, 내용)
        self.center_tex = None
        self.toast_tex = None

        # --- 받은 것들 (다른 스레드 → 메인) ---
        self.inbox: collections.deque = collections.deque()
        self.mail = None  # 가장 최근 디코딩 프레임 (그리기 전에 새 프레임이 오면 덮어씀)
        self.mail_lock = threading.Lock()
        self.woken = False

        self.audio = AudioOut() if cfg.get("audio", True) else None
        self.net = Net(url, ssl, self)
        self.decoder = Decoder(cfg.get("gpu_decode", True), self.on_frame, self.request_key)
        self.last_kf = 0.0
        self.grabber = KeyGrabber(self.on_hook_key)
        self.grabber.pid = os.getpid()

    # =================================================================
    # 다른 스레드에서 불림
    # =================================================================
    def _wake(self) -> None:
        if self.woken:
            return
        self.woken = True
        e = S.SDL_Event()
        e.type = self.uev
        S.SDL_PushEvent(ctypes.byref(e))

    def on_json(self, m: dict) -> None:  # net
        self.inbox.append(m)
        self._wake()

    def on_state(self, text: str) -> None:  # net
        self.inbox.append({"t": "_state", "text": text})
        self._wake()

    def on_video(self, kind, flags, seq, cap_ms, data) -> None:  # net
        self.stats.recv += 1
        self.stats.bytes += len(data)
        self.decoder.push(kind, bool(flags & 1), data, cap_ms)

    def on_audio(self, kind, flags, data) -> None:  # net
        if self.audio:
            self.audio.push(kind, flags, data)

    def on_frame(self, frame, cap_ms, dec_ms) -> None:  # decode
        with self.mail_lock:
            self.mail = (frame, cap_ms, dec_ms)
        self._wake()

    def request_key(self) -> None:  # decode
        now = time.monotonic()
        if now - self.last_kf > 0.5:
            self.last_kf = now
            self.net.send({"t": "kf"})

    def on_hook_key(self, code: str, down: bool) -> None:  # keyhook (바로 돌아와야 함)
        self.net.send({"t": "kd" if down else "ku", "c": code})

    # =================================================================
    # 실행
    # =================================================================
    def run(self, creds: dict) -> None:
        self.decoder.start()
        self.grabber.start()
        self.net.start(creds)
        ev = S.SDL_Event()
        last_stats = time.monotonic()
        try:
            while self.running:
                timeout = 50
                if self.toast_until:
                    timeout = max(1, min(timeout, int((self.toast_until - time.monotonic()) * 1000)))
                if S.SDL_WaitEventTimeout(ctypes.byref(ev), timeout):
                    self.handle(ev)
                    while S.SDL_PollEvent(ctypes.byref(ev)):
                        self.handle(ev)
                self.flush_mouse()
                now = time.monotonic()
                if self.toast_until and now >= self.toast_until:
                    self.toast_until = 0.0
                    self.need_redraw = True
                if now - last_stats >= 1.0:
                    self.update_stats(now - last_stats)
                    last_stats = now
                with self.mail_lock:
                    item, self.mail = self.mail, None
                if item is not None or self.need_redraw:
                    self.draw(item)
        finally:
            self.close()

    def close(self) -> None:
        self.grabber.enabled = False
        self.grabber.stop()
        self.net.stop()
        self.decoder.stop()
        if self.audio:
            self.audio.close()
        S.SDL_Quit()

    # =================================================================
    # 이벤트
    # =================================================================
    def handle(self, ev) -> None:
        t = ev.type
        if t == self.uev:
            self.woken = False  # 먼저 내려 둬야 그 사이에 온 것도 다음에 깨운다
            while self.inbox:
                self.on_message(self.inbox.popleft())
        elif t == S.SDL_QUIT:
            self.running = False
        elif t == S.SDL_KEYDOWN or t == S.SDL_KEYUP:
            self.on_key(ev.key, t == S.SDL_KEYDOWN)
        elif t == S.SDL_MOUSEMOTION:
            if self.rel_mouse:
                self.pending_rel[0] += ev.motion.xrel
                self.pending_rel[1] += ev.motion.yrel
            else:
                p = self.norm(ev.motion.x, ev.motion.y)
                if p is not None or self.buttons:
                    self.pending_mm = p or self.clamp_norm(ev.motion.x, ev.motion.y)
        elif t == S.SDL_MOUSEBUTTONDOWN or t == S.SDL_MOUSEBUTTONUP:
            self.on_button(ev.button, t == S.SDL_MOUSEBUTTONDOWN)
        elif t == S.SDL_MOUSEWHEEL:
            w = ev.wheel
            fy = getattr(w, "preciseY", 0.0) or float(w.y)
            fx = getattr(w, "preciseX", 0.0) or float(w.x)
            if w.direction == S.SDL_MOUSEWHEEL_FLIPPED:
                fx, fy = -fx, -fy
            self.wheel_acc[0] += fx * 120
            self.wheel_acc[1] += fy * 120
            dx, dy = int(self.wheel_acc[0]), int(self.wheel_acc[1])
            self.wheel_acc[0] -= dx
            self.wheel_acc[1] -= dy
            if (dx or dy) and self.streaming:
                self.net.send({"t": "wh", "dx": dx, "dy": dy})
        elif t == S.SDL_WINDOWEVENT:
            e = ev.window.event
            if e == S.SDL_WINDOWEVENT_FOCUS_LOST:
                self.release_all()
            elif e in (S.SDL_WINDOWEVENT_SIZE_CHANGED, S.SDL_WINDOWEVENT_EXPOSED, S.SDL_WINDOWEVENT_RESTORED):
                self.need_redraw = True
        elif t in (S.SDL_RENDER_TARGETS_RESET, S.SDL_RENDER_DEVICE_RESET):
            self.tex, self.tex_key = None, None  # 텍스처가 사라짐 → 다음 프레임에서 다시 만든다
            self.overlay = self.center_tex = self.toast_tex = None
            self.request_key()

    def on_message(self, m: dict) -> None:
        t = m.get("t")
        if t == "auth_ok":
            self.host = m.get("host", "")
            self.host_codecs = m.get("codecs") or {"h264": {"encoders": m.get("encoders", [])}}
            self.host_audio = bool(m.get("audio"))
            if m.get("token") and m["token"] != self.cfg.get("token"):
                self.cfg["token"] = m["token"]
                login.save_config(self.cfg)
            self.streaming = True
            self.state_text = "화면을 기다리는 중…"
            self.start_stream()
            self.apply_syskeys()
            self.need_redraw = True
        elif t == "auth_fail":
            self.streaming = False
            self.apply_syskeys()
            note = ("로그인 실패가 많아 잠시 잠겼습니다. 10분 뒤 다시 시도하세요." if m.get("reason") == "locked"
                    else "비밀번호를 입력하세요 (저장된 로그인이 만료됐거나 비밀번호가 틀림).")
            self.cfg["token"] = ""
            login.save_config(self.cfg)
            got = login.ask_login(self.url, note)
            if not got:
                self.running = False
                return
            self.net.login({"pw": got[1]})
        elif t == "kicked":
            self.streaming = False
            self.apply_syskeys()
            self.state_text = "다른 기기에서 접속해서 연결이 끊겼습니다. 창을 닫았다가 다시 여세요."
            self.tex = None
            self.need_redraw = True
        elif t == "_state":
            self.streaming = False
            self.apply_syskeys()
            self.state_text = m["text"]
            self.tex = None
            self.need_redraw = True
        elif t == "video":
            self.video = {k: m.get(k) for k in ("w", "h", "codec", "encoder", "monitor")}
            self.cfg["monitor"] = m.get("monitor", -1)
            title = f"원격 — {self.host}   {m.get('w')}×{m.get('h')} {CODEC_LABEL.get(m.get('codec'), m.get('codec'))}"
            S.SDL_SetWindowTitle(self.win, title.encode())
        elif t == "monitors":
            self.monitors = m.get("list") or []
        elif t == "cshape":
            self.add_cursor(m)
        elif t == "cur":
            self.cursor_state = {"id": m.get("id"), "v": bool(m.get("v"))}
            self.apply_cursor()
        elif t == "hstat":
            self.hstat = m
        elif t == "clip":
            text = str(m.get("text", ""))
            if text:
                S.SDL_SetClipboardText(text.encode("utf-8"))
        elif t == "error":
            self.toast(str(m.get("msg", "오류")))

    # --- 키보드 ---
    def on_key(self, k, down: bool) -> None:
        sc = k.keysym.scancode
        mod = k.keysym.mod
        if (down and mod & S.KMOD_CTRL and mod & S.KMOD_ALT and mod & S.KMOD_SHIFT
                and self.is_hotkey(sc)):
            self.swallowed.add(sc)
            if not k.repeat:
                # 원격에는 Ctrl/Alt/Shift만 눌렸다 떼어진 것으로 보이므로 아무 일도 안 하는 키를 끼워 넣는다
                self.net.send({"t": "combo", "keys": ["MaskKey"]})
                self.hotkey(sc)
            return
        if not down and sc in self.swallowed:
            self.swallowed.discard(sc)
            return
        if not self.streaming:
            return
        code = SDL_TO_CODE.get(sc)
        if not code:
            return
        if down and sc == S.SDL_SCANCODE_V and mod & S.KMOD_CTRL and not mod & S.KMOD_ALT and not k.repeat:
            # Ctrl+V: 이 기기 클립보드를 먼저 원격 PC에 넣고 붙여넣기
            if S.SDL_HasClipboardText():
                text = S.SDL_GetClipboardText()
                if text:
                    self.net.send({"t": "clip", "text": text.decode("utf-8", errors="replace")})
        self.net.send({"t": "kd" if down else "ku", "c": code})

    HOTKEYS = {S.SDL_SCANCODE_K, S.SDL_SCANCODE_S, S.SDL_SCANCODE_F, S.SDL_SCANCODE_M, S.SDL_SCANCODE_V,
               S.SDL_SCANCODE_C, S.SDL_SCANCODE_D, S.SDL_SCANCODE_UP, S.SDL_SCANCODE_DOWN, S.SDL_SCANCODE_L,
               S.SDL_SCANCODE_Q}

    def is_hotkey(self, sc: int) -> bool:
        return sc in self.HOTKEYS or S.SDL_SCANCODE_1 <= sc <= S.SDL_SCANCODE_9

    def hotkey(self, sc: int) -> None:
        c = self.cfg
        if sc == S.SDL_SCANCODE_K:
            c["syskeys"] = not c.get("syskeys", True)
            self.apply_syskeys()
            self.toast("시스템 키: 원격 — Win, Alt+Tab 등을 원격 PC로 보냅니다" if c["syskeys"]
                       else "시스템 키: 이 기기 — Win, Alt+Tab 등은 이 기기에서 동작합니다")
        elif sc == S.SDL_SCANCODE_S:
            c["stats"] = not c.get("stats")
            self.need_redraw = True
        elif sc == S.SDL_SCANCODE_F:
            full = S.SDL_GetWindowFlags(self.win) & S.SDL_WINDOW_FULLSCREEN_DESKTOP == S.SDL_WINDOW_FULLSCREEN_DESKTOP
            S.SDL_SetWindowFullscreen(self.win, 0 if full else S.SDL_WINDOW_FULLSCREEN_DESKTOP)
        elif sc == S.SDL_SCANCODE_M:
            self.rel_mouse = not self.rel_mouse
            S.SDL_SetRelativeMouseMode(S.SDL_TRUE if self.rel_mouse else S.SDL_FALSE)
            self.toast("게임 마우스: 마우스를 잠그고 이동량을 보냅니다 (Ctrl+Alt+Shift+M으로 해제)" if self.rel_mouse
                       else "데스크톱 마우스")
            self.apply_cursor()
        elif sc == S.SDL_SCANCODE_V:
            c["vsync"] = not c.get("vsync")
            S.SDL_RenderSetVSync(self.ren, 1 if c["vsync"] else 0)
            self.toast("수직동기 켬 — 화면 찢김이 없지만 지연이 조금 늘어납니다" if c["vsync"]
                       else "수직동기 끔 — 지연이 가장 짧습니다")
        elif sc == S.SDL_SCANCODE_C:
            avail = [k for k in CODECS if (self.host_codecs.get(k) or {}).get("encoders")]
            if avail:
                cur = c.get("codec", "h264")
                c["codec"] = avail[(avail.index(cur) + 1) % len(avail)] if cur in avail else avail[0]
                self.start_stream()
                self.toast(f"코덱: {CODEC_LABEL[c['codec']]}")
        elif sc == S.SDL_SCANCODE_D:
            c["gpu_decode"] = not c.get("gpu_decode", True)
            self.decoder.set_gpu(c["gpu_decode"])
            self.toast("디코딩: GPU" if c["gpu_decode"] else "디코딩: CPU")
        elif sc in (S.SDL_SCANCODE_UP, S.SDL_SCANCODE_DOWN):
            cur = c.get("bitrate", 20)
            i = min(range(len(BITRATES)), key=lambda j: abs(BITRATES[j] - cur))
            i = min(max(i + (1 if sc == S.SDL_SCANCODE_UP else -1), 0), len(BITRATES) - 1)
            c["bitrate"] = BITRATES[i]
            self.start_stream()
            self.toast(f"화질: {c['bitrate']} Mbps")
        elif S.SDL_SCANCODE_1 <= sc <= S.SDL_SCANCODE_9:
            idx = sc - S.SDL_SCANCODE_1
            if idx < len(self.monitors):
                c["monitor"] = idx
                self.start_stream()
                self.toast(f"모니터 {idx + 1}")
        elif sc == S.SDL_SCANCODE_L:
            self.net.send({"t": "lock"})
            self.toast("원격 PC 화면을 잠갔습니다")
        elif sc == S.SDL_SCANCODE_Q:
            self.running = False
        login.save_config(c)

    def apply_syskeys(self) -> None:
        self.grabber.enabled = self.streaming and bool(self.cfg.get("syskeys", True))

    def release_all(self) -> None:
        self.buttons.clear()
        self.swallowed.clear()
        if self.streaming:
            self.net.send({"t": "rel"})

    # --- 마우스 ---
    def win_to_px(self, x: int, y: int) -> tuple[float, float]:
        ww, wh, ow, oh = ctypes.c_int(), ctypes.c_int(), ctypes.c_int(), ctypes.c_int()
        S.SDL_GetWindowSize(self.win, ctypes.byref(ww), ctypes.byref(wh))
        S.SDL_GetRendererOutputSize(self.ren, ctypes.byref(ow), ctypes.byref(oh))
        sx = ow.value / max(ww.value, 1)
        sy = oh.value / max(wh.value, 1)
        return x * sx, y * sy

    def norm(self, x: int, y: int):
        """창 좌표 → 영상 안의 0~1 좌표 (영상 밖이면 None)."""
        d = self.dst
        if d.w <= 0 or d.h <= 0:
            return None
        px, py = self.win_to_px(x, y)
        nx, ny = (px - d.x) / d.w, (py - d.y) / d.h
        if 0 <= nx <= 1 and 0 <= ny <= 1:
            return nx, ny
        return None

    def clamp_norm(self, x: int, y: int):
        d = self.dst
        if d.w <= 0 or d.h <= 0:
            return None
        px, py = self.win_to_px(x, y)
        return min(max((px - d.x) / d.w, 0.0), 1.0), min(max((py - d.y) / d.h, 0.0), 1.0)

    def on_button(self, b, down: bool) -> None:
        if not self.streaming:
            return
        btn = {S.SDL_BUTTON_LEFT: 0, S.SDL_BUTTON_MIDDLE: 1, S.SDL_BUTTON_RIGHT: 2,
               S.SDL_BUTTON_X1: 3, S.SDL_BUTTON_X2: 4}.get(b.button)
        if btn is None:
            return
        if down:
            if not self.rel_mouse:
                p = self.norm(b.x, b.y)
                if p is None:
                    return  # 검은 여백 클릭은 무시
                self.pending_mm = p
                self.flush_mouse()
            self.buttons.add(btn)
            self.net.send({"t": "md", "b": btn})
        elif btn in self.buttons:
            self.flush_mouse()
            self.buttons.discard(btn)
            self.net.send({"t": "mu", "b": btn})

    def flush_mouse(self) -> None:
        """이벤트를 다 처리한 뒤 마지막 위치만 보낸다 (고속 마우스의 초당 1000번 이동을 한 번으로)."""
        if not self.streaming:
            self.pending_mm = None
            self.pending_rel = [0, 0]
            return
        if self.pending_mm is not None:
            x, y = self.pending_mm
            self.pending_mm = None
            self.net.send({"t": "mm", "x": x, "y": y})
        if self.pending_rel[0] or self.pending_rel[1]:
            self.net.send({"t": "mr", "dx": self.pending_rel[0], "dy": self.pending_rel[1]})
            self.pending_rel = [0, 0]

    # --- 커서 모양 ---
    def add_cursor(self, m: dict) -> None:
        try:
            if self.dpi >= 1.5 and m.get("rgba2"):
                raw, w, h, hx, hy = base64.b64decode(m["rgba2"]), m["w"] * 2, m["h"] * 2, m["hx"] * 2, m["hy"] * 2
            else:
                raw, w, h, hx, hy = base64.b64decode(m["rgba"]), m["w"], m["h"], m["hx"], m["hy"]
            buf = ctypes.create_string_buffer(raw, len(raw))
            surf = S.SDL_CreateRGBSurfaceWithFormatFrom(buf, w, h, 32, w * 4, S.SDL_PIXELFORMAT_RGBA32)
            cur = S.SDL_CreateColorCursor(surf, min(hx, w - 1), min(hy, h - 1))
            S.SDL_FreeSurface(surf)
            if cur:
                old = self.cursors.get(m.get("id"))
                self.cursors[m.get("id")] = cur
                self.apply_cursor()
                if old:
                    S.SDL_FreeCursor(old)
        except Exception as e:
            log.warning("커서 모양 처리 실패: %s", e)

    def apply_cursor(self) -> None:
        if self.rel_mouse:
            return  # 게임 마우스에서는 SDL이 숨긴다
        st = self.cursor_state
        if not st["v"]:
            S.SDL_ShowCursor(S.SDL_DISABLE)
            return
        S.SDL_SetCursor(self.cursors.get(st["id"]) or S.SDL_GetDefaultCursor())
        S.SDL_ShowCursor(S.SDL_ENABLE)

    # --- 스트림 ---
    def start_stream(self) -> None:
        c = self.cfg
        codec = c.get("codec", "h264")
        if not (self.host_codecs.get(codec) or {}).get("encoders"):
            codec = "h264"
        fps = int(c.get("fps") or 0) or min(max(self.refresh, 30), 240)
        audio = "opus" if c.get("audio", True) and self.host_audio and self.audio and self.audio.ok else "off"
        self.net.send({"t": "start", "codec": codec, "fps": fps, "bitrate": c.get("bitrate", 20), "scale": 1,
                       "monitor": c.get("monitor", -1), "audio": audio})

    # =================================================================
    # 그리기
    # =================================================================
    def upload(self, f) -> bool:
        fmt = f.format.name
        if fmt not in ("nv12", "yuv420p", "yuvj420p"):
            f = f.reformat(format="yuv420p")
            fmt = "yuv420p"
        cs = getattr(f, "colorspace", 2) or 2
        full = (getattr(f, "color_range", 1) == 2) or fmt == "yuvj420p"
        mode = YUV_JPEG if full else YUV_MODES.get(int(cs), YUV_BT709)
        key = (f.width, f.height, fmt, mode)
        if key != self.tex_key:
            if self.tex:
                S.SDL_DestroyTexture(self.tex)
            S.SDL_SetYUVConversionMode(mode)
            pf = S.SDL_PIXELFORMAT_NV12 if fmt == "nv12" else S.SDL_PIXELFORMAT_IYUV
            self.tex = S.SDL_CreateTexture(self.ren, pf, S.SDL_TEXTUREACCESS_STREAMING, f.width, f.height)
            self.tex_key = key
            if not self.tex:
                log.error("텍스처를 만들지 못함: %s", S.SDL_GetError())
                return False
        p = f.planes
        if fmt == "nv12":
            r = S.SDL_UpdateNVTexture(self.tex, None, _u8(p[0].buffer_ptr), p[0].line_size,
                                      _u8(p[1].buffer_ptr), p[1].line_size)
        else:
            r = S.SDL_UpdateYUVTexture(self.tex, None, _u8(p[0].buffer_ptr), p[0].line_size,
                                       _u8(p[1].buffer_ptr), p[1].line_size, _u8(p[2].buffer_ptr), p[2].line_size)
        return r == 0

    def draw(self, item) -> None:
        t0 = time.perf_counter()
        new = False
        if item is not None:
            frame, cap_ms, dec_ms = item
            new = self.upload(frame)
            self.stats.dec.append(dec_ms)
        self.need_redraw = False
        S.SDL_SetRenderDrawColor(self.ren, 0, 0, 0, 255)
        S.SDL_RenderClear(self.ren)
        ow, oh = ctypes.c_int(), ctypes.c_int()
        S.SDL_GetRendererOutputSize(self.ren, ctypes.byref(ow), ctypes.byref(oh))
        if self.tex and self.tex_key and self.streaming:
            vw, vh = self.tex_key[0], self.tex_key[1]
            s = min(ow.value / vw, oh.value / vh)
            dw, dh = round(vw * s), round(vh * s)
            self.dst = S.SDL_Rect((ow.value - dw) // 2, (oh.value - dh) // 2, dw, dh)
            S.SDL_RenderCopy(self.ren, self.tex, None, ctypes.byref(self.dst))
        else:
            self.dst = S.SDL_Rect(0, 0, 0, 0)
            self.draw_center(self.state_text, ow.value, oh.value)
        if self.cfg.get("stats"):
            self.draw_overlay()
        if self.toast_until:
            self.draw_toast(ow.value, oh.value)
        S.SDL_RenderPresent(self.ren)
        if new:
            st = self.stats
            st.shown += 1
            st.draw.append((time.perf_counter() - t0) * 1000.0)
            if self.net.offset is not None:
                lat = now_ms() + self.net.offset - cap_ms
                if -50 < lat < 10000:
                    st.lat.append(max(lat, 0.0))

    def text_texture(self, text: str, wrap: int):
        if not self.font:
            return None
        surf = TTF.TTF_RenderUTF8_Blended_Wrapped(self.font, text.encode("utf-8"), S.SDL_Color(235, 235, 235, 255),
                                                  wrap)
        if not surf:
            return None
        tex = S.SDL_CreateTextureFromSurface(self.ren, surf)
        w, h = surf.contents.w, surf.contents.h
        S.SDL_FreeSurface(surf)
        return tex, w, h

    def _box(self, x: int, y: int, w: int, h: int, alpha: int = 170) -> None:
        S.SDL_SetRenderDrawBlendMode(self.ren, S.SDL_BLENDMODE_BLEND)
        S.SDL_SetRenderDrawColor(self.ren, 0, 0, 0, alpha)
        S.SDL_RenderFillRect(self.ren, ctypes.byref(S.SDL_Rect(x, y, w, h)))

    def draw_overlay(self) -> None:
        text = self.stats_lines or "통계 모으는 중…"
        if not self.overlay or self.overlay[3] != text:
            if self.overlay:
                S.SDL_DestroyTexture(self.overlay[0])
            got = self.text_texture(text, int(900 * self.dpi))
            self.overlay = (*got, text) if got else None
        if self.overlay:
            tex, w, h, _ = self.overlay
            pad = int(8 * self.dpi)
            self._box(pad, pad, w + pad * 2, h + pad * 2)
            S.SDL_RenderCopy(self.ren, tex, None, ctypes.byref(S.SDL_Rect(pad * 2, pad * 2, w, h)))

    def draw_center(self, text: str, ow: int, oh: int) -> None:
        if not self.center_tex or self.center_tex[3] != text:
            if self.center_tex:
                S.SDL_DestroyTexture(self.center_tex[0])
            got = self.text_texture(text + "\n\n" + HELP, int(ow * 0.8))
            self.center_tex = (*got, text) if got else None
        if self.center_tex:
            tex, w, h, _ = self.center_tex
            S.SDL_RenderCopy(self.ren, tex, None, ctypes.byref(S.SDL_Rect((ow - w) // 2, (oh - h) // 2, w, h)))

    def toast(self, text: str, secs: float = 2.5) -> None:
        self.toast_text = text
        self.toast_until = time.monotonic() + secs
        if self.toast_tex:
            S.SDL_DestroyTexture(self.toast_tex[0])
            self.toast_tex = None
        self.need_redraw = True

    def draw_toast(self, ow: int, oh: int) -> None:
        if not self.toast_tex:
            got = self.text_texture(self.toast_text, int(ow * 0.7))
            self.toast_tex = (*got, self.toast_text) if got else None
        if self.toast_tex:
            tex, w, h, _ = self.toast_tex
            pad = int(10 * self.dpi)
            x, y = (ow - w) // 2, oh - h - int(60 * self.dpi)
            self._box(x - pad, y - pad, w + pad * 2, h + pad * 2, 200)
            S.SDL_RenderCopy(self.ren, tex, None, ctypes.byref(S.SDL_Rect(x, y, w, h)))

    def update_stats(self, span: float) -> None:
        st = self.stats

        def avg(a):
            return sum(a) / len(a) if a else 0.0

        v = self.video
        h = self.hstat
        lat = f"{avg(st.lat):.0f} ms (최대 {max(st.lat):.0f})" if st.lat else "-"
        snd = "꺼짐"
        if self.audio and self.audio.ok:
            snd = f"버퍼 {self.audio.queued_ms():.0f} ms  끊김 {self.audio.underruns}"
        lines = [
            f"{v.get('w')}×{v.get('h')}  {CODEC_LABEL.get(v.get('codec'), v.get('codec'))} · {v.get('encoder')}  "
            f"디코더 {self.decoder.label}  수직동기 {'켬' if self.cfg.get('vsync') else '끔'}",
            f"표시 {st.shown / span:.0f} fps  수신 {st.recv / span:.0f} fps  {st.bytes * 8 / span / 1e6:.1f} Mbps  "
            f"화질 설정 {self.cfg.get('bitrate')} Mbps",
            f"지연 {lat}  RTT {self.net.rtt:.1f} ms  디코딩 {avg(st.dec):.1f} ms  그리기 {avg(st.draw):.1f} ms",
            (f"호스트 {h.get('fps')} fps  인코딩 {h.get('enc')} ms  대기 {h.get('stall')}" if h else "호스트 -"),
            f"소리 {snd}",
            f"시스템 키 {'원격' if self.cfg.get('syskeys', True) else '이 기기'} · "
            f"마우스 {'게임' if self.rel_mouse else '데스크톱'}",
            HELP,
        ]
        self.stats_lines = "\n".join(lines)
        st.reset()
        if self.cfg.get("stats"):
            self.need_redraw = True
