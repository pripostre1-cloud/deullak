"""캡처 → 인코딩 한 단계씩 실행. 세션 전용 스레드 하나에서만 step()을 호출한다."""
from __future__ import annotations

import logging
import threading
import time
from dataclasses import dataclass, field

import av

from .capture import Monitor, ScreenCapture, list_monitors
from .encoder import VideoEncoder
from .winput import cursor_pos

log = logging.getLogger("remote.pipeline")


@dataclass
class StreamSettings:
    monitor: int = 0
    fps: int = 60
    bitrate_mbps: float = 20.0
    scale: float = 1.0
    codec: str = "h264"  # "h264" | "hevc" | "av1" | "jpeg"

    def clamp(self) -> "StreamSettings":
        self.fps = int(min(max(self.fps, 5), 240))
        self.bitrate_mbps = float(min(max(self.bitrate_mbps, 1.0), 200.0))
        self.scale = float(min(max(self.scale, 0.25), 1.0))
        if self.codec not in ("h264", "hevc", "av1", "jpeg"):
            self.codec = "h264"
        return self


@dataclass
class StepResult:
    packets: list[tuple[bytes, bool]] = field(default_factory=list)
    info: dict | None = None
    cursor: tuple[float, float, bool] | None = None
    capture_ms: float = 0.0


class Pipeline:
    REPEAT_AFTER_CHANGE = 2  # 화면이 멈춘 뒤 마지막 프레임을 몇 번 더 보낼지 (디코더 버퍼 비우기)
    BURST = 3.0  # 토큰 버킷 크기: 평균은 fps를 지키되 프레임 간격의 흔들림은 이만큼 흡수
    HEADROOM = 1.1  # 평균 캡처 속도 상한 = fps × 1.1

    def __init__(self, settings: StreamSettings, encoders: dict[str, list[str]] | None = None) -> None:
        self.monitors: list[Monitor] = list_monitors()
        self.encoders = encoders  # 코덱별로 이 PC에서 열리는 인코더 (probe_encoders 결과)
        self.settings = settings.clamp()
        if encoders is not None and self.settings.codec in encoders and not encoders[self.settings.codec]:
            self.settings.codec = "h264"  # 요청한 코덱을 이 PC가 인코딩하지 못하면 H.264로
        self._pending: dict | None = None
        self._lock = threading.Lock()
        self.want_key = True
        self.cap: ScreenCapture | None = None
        self.enc: VideoEncoder | None = None
        self.enc_skip: set[str] = set()
        self.last_frame: av.VideoFrame | None = None  # 마지막으로 캡처한 화면 (키프레임 재요청 때 다시 인코딩)
        self.repeat_left = 0
        self.tokens = float(self.BURST)
        self.token_t = time.perf_counter()
        self.last_cap_t = 0.0
        self.last_cursor: tuple[float, float, bool] | None = None
        self.send_info = True
        self.stats = {"frames": 0, "enc_ms": 0.0, "enc_max": 0.0, "enc_at": 0.0}

    # --- 이벤트 루프 쪽에서 호출 (스레드 안전) ---
    def update(self, **kw) -> None:
        with self._lock:
            self._pending = {**(self._pending or {}), **kw}

    def request_key(self) -> None:
        self.want_key = True

    @property
    def monitor(self) -> Monitor:
        idx = self.settings.monitor
        if not (0 <= idx < len(self.monitors)):
            idx = next((m.index for m in self.monitors if m.primary), 0)
            self.settings.monitor = idx
        return self.monitors[idx]

    # --- 파이프라인 스레드 ---
    def _apply_pending(self) -> None:
        with self._lock:
            pending, self._pending = self._pending, None
        if not pending:
            return
        old = self.settings
        new = StreamSettings(**{**old.__dict__, **pending}).clamp()
        if self.encoders is not None and new.codec in self.encoders and not self.encoders[new.codec]:
            new.codec = "h264"
        self.settings = new
        if new.monitor != old.monitor:
            self._close_capture()
            self.last_frame = None
        if (new.fps, new.bitrate_mbps, new.scale, new.codec) != (old.fps, old.bitrate_mbps, old.scale, old.codec) \
                or new.monitor != old.monitor:
            self._close_encoder()
            self.want_key = True
            if self.last_frame is not None:
                self.repeat_left = max(self.repeat_left, 1)

    def _close_encoder(self) -> None:
        if self.enc:
            self.enc.close()
            self.enc = None

    def _close_capture(self) -> None:
        if self.cap:
            self.cap.close()
            self.cap = None

    def _cursor(self) -> tuple[float, float, bool] | None:
        x, y, vis = cursor_pos()
        left, top, w, h = self.monitor.rect
        cur = (round((x - left) / w, 4), round((y - top) / h, 4), vis)
        if cur != self.last_cursor:
            self.last_cursor = cur
            return cur
        return None

    def take_stats(self) -> dict:
        """지난 호출 이후의 인코딩 통계 (초당 한 번 정도 호출)."""
        st, self.stats = self.stats, {"frames": 0, "enc_ms": 0.0, "enc_max": 0.0, "enc_at": 0.0}
        return st

    def step(self) -> StepResult | None:
        """새 화면이 올라오는 순간을 기다렸다가 캡처 → 인코딩.

        고정 타이머로 찍으면 화면과 박자가 어긋나서 같은 프레임을 두 번 찍고 다음 프레임을 건너뛴다.
        게다가 고주사율 모니터(예: 170Hz)에서는 60fps 콘텐츠도 11.8ms/17.6ms 간격이 섞여서 올라온다.
        그래서 '토큰 버킷'으로 평균 속도만 설정 fps로 제한하고(순간적인 짧은 간격은 허용),
        캡처할 수 있게 되면 새 프레임이 나올 때까지 1ms 간격으로 확인해서 나오자마자 찍는다.
        """
        self._apply_pending()
        s = self.settings
        interval = 1.0 / s.fps
        min_gap = interval * 0.6  # 연속 캡처 사이 최소 간격
        # 화면의 다른 작은 변화(커서 깜빡임, 알림 등)가 캡처 몫을 가져가서 콘텐츠 프레임이 밀리지 않도록 10% 여유
        rate = s.fps * self.HEADROOM

        if self.cap is None:
            try:
                self.cap = ScreenCapture(self.monitor)
            except Exception as e:
                log.warning("캡처 시작 실패 (%s), 잠시 후 재시도", e)
                time.sleep(0.5)
                return None

        now = time.perf_counter()
        self.tokens = min(self.BURST, self.tokens + (now - self.token_t) * rate)
        self.token_t = now
        wait = max((1.0 - self.tokens) / rate, self.last_cap_t + min_gap - now, 0.0)
        if wait > 0:
            time.sleep(wait)
        deadline = time.perf_counter() + 0.05  # 화면 변화가 없으면 50ms마다 돌아가서 설정/커서 처리
        while True:
            try:
                view = self.cap.grab()  # 복사 없는 뷰: 다음 grab 전까지만 유효
            except Exception as e:
                # 잠금 화면/UAC 보안 데스크톱/해상도 변경 등에서 발생
                log.warning("캡처 오류 (%s), 재시작", e)
                self._close_capture()
                time.sleep(0.3)
                return None
            now = time.perf_counter()
            if view is not None:
                self.repeat_left = self.REPEAT_AFTER_CHANGE
                break
            if self.last_frame is not None and (
                    self.want_key or (self.repeat_left > 0 and now - self.last_cap_t >= 2 * interval)):
                self.repeat_left = max(self.repeat_left - 1, 0)
                break
            if now >= deadline or self._pending:
                cur = self._cursor()
                return StepResult(cursor=cur) if cur else None
            time.sleep(0.001)

        self.tokens = min(self.BURST, self.tokens + (now - self.token_t) * rate) - 1.0
        self.token_t = now
        self.last_cap_t = now
        capture_ms = now * 1000.0

        res = StepResult(capture_ms=capture_ms, cursor=self._cursor())
        if view is not None:
            h, w = view.shape[:2]
        else:
            h, w = self.last_frame.height, self.last_frame.width
        if self.enc is None or (self.enc.src_w, self.enc.src_h) != (w, h):
            self._close_encoder()
            try:
                allowed = self.encoders.get(s.codec) if self.encoders and s.codec != "jpeg" else None
                self.enc = VideoEncoder(w, h, s.scale, s.fps, int(s.bitrate_mbps * 1e6),
                                        mode=s.codec, skip=self.enc_skip, max_fps=s.fps * self.HEADROOM,
                                        allowed=allowed)
            except Exception as e:
                if s.codec in ("hevc", "av1"):
                    log.error("%s 인코더를 열 수 없어 H.264로 바꿉니다: %s", s.codec, e)
                    s.codec = "h264"
                    return None
                log.error("인코더 생성 실패: %s", e)
                time.sleep(1.0)
                return None
            self.want_key = True
            self.send_info = True

        if self.send_info:
            self.send_info = False
            m = self.monitor
            res.info = {
                "t": "video", "codec": s.codec, "encoder": self.enc.name,
                "w": self.enc.out_w, "h": self.enc.out_h, "srcw": w, "srch": h,
                "monitor": m.index, "fps": s.fps, "bitrate": s.bitrate_mbps, "scale": s.scale,
            }

        try:
            t_enc = time.perf_counter()
            if view is not None:
                self.last_frame = self.enc.load(view)  # 인코더의 프레임 버퍼로 한 번만 복사
            packets = self.enc.encode(self.last_frame, self.want_key)
            enc_ms = (time.perf_counter() - t_enc) * 1000.0
            self.stats["frames"] += 1
            self.stats["enc_ms"] += enc_ms
            if enc_ms > self.stats["enc_max"]:  # 진단: 지난 1초 중 가장 오래 걸린 인코딩과 그 시각
                self.stats["enc_max"] = enc_ms
                self.stats["enc_at"] = t_enc * 1000.0
        except Exception as e:
            log.error("인코딩 오류 (%s): %s — 다른 인코더로 전환", self.enc.name, e)
            self.enc_skip.add(self.enc.name)
            self._close_encoder()
            return res if res.info or res.cursor else None
        if any(key for _, key in packets):
            self.want_key = False
        res.packets = packets
        return res

    def close(self) -> None:
        self._close_capture()
        self._close_encoder()
