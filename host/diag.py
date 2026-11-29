"""호스트 멈춤 진단: 단계별 '지난 1초 최대값'을 모은다.

- PeakMeter: 값과 그 값이 나온 호스트 시각(perf_counter ms)을 기억했다가 take()로 꺼내며 초기화
- GC: 파이썬 가비지 컬렉션이 멈춘 시간 (gc.callbacks)
- LAG: asyncio 이벤트 루프 지연 (다른 스레드가 넣은 콜백이 실행되기까지 걸린 시간)
여러 스레드에서 note()를 부르지만, 최대값 비교/대입 정도라 GIL 아래에서 충분히 안전하다.
"""
from __future__ import annotations

import asyncio
import gc
import threading
import time


def now_ms() -> float:
    return time.perf_counter() * 1000.0


class PeakMeter:
    __slots__ = ("v", "at")

    def __init__(self) -> None:
        self.v = 0.0
        self.at = 0.0

    def note(self, value: float, at: float | None = None) -> None:
        if value > self.v:
            self.v = value
            self.at = now_ms() if at is None else at

    def take(self) -> tuple[float, float]:
        v, at = self.v, self.at
        self.v = 0.0
        self.at = 0.0
        return v, at


GC = PeakMeter()
LAG = PeakMeter()
_gc_start = [0.0]


def _gc_callback(phase: str, info: dict) -> None:
    if phase == "start":
        _gc_start[0] = time.perf_counter()
    else:
        GC.note((time.perf_counter() - _gc_start[0]) * 1000.0)


def install_gc_meter() -> None:
    if _gc_callback not in gc.callbacks:
        gc.callbacks.append(_gc_callback)


def start_lag_monitor(loop: asyncio.AbstractEventLoop, interval: float = 0.01) -> threading.Event:
    """이벤트 루프 응답 지연을 잰다.

    asyncio.sleep으로 재면 Windows의 루프 타이머 해상도(약 15.6ms) 때문에 평소에도 10ms 안팎이 나온다.
    그래서 별도 스레드가 10ms마다 루프에 콜백을 넣고, 그 콜백이 실제로 실행되기까지 걸린 시간을 잰다.
    (평소 0.1ms 안팎 — 루프가 다른 일로 막히면 그만큼 커진다)
    """
    stop = threading.Event()

    def ping(t0: float) -> None:
        LAG.note((time.perf_counter() - t0) * 1000.0)

    def run() -> None:
        while not stop.wait(interval):
            try:
                loop.call_soon_threadsafe(ping, time.perf_counter())
            except RuntimeError:  # 루프 종료
                return

    threading.Thread(target=run, name="lag-monitor", daemon=True).start()
    return stop
