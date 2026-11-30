"""화면 캡처 (DXGI Desktop Duplication, dxcam)."""
from __future__ import annotations

import logging
import re
from dataclasses import asdict, dataclass

import dxcam
import numpy as np

log = logging.getLogger("remote.capture")


@dataclass
class Monitor:
    index: int
    name: str
    left: int
    top: int
    width: int
    height: int
    primary: bool
    device_idx: int
    output_idx: int

    @property
    def rect(self) -> tuple[int, int, int, int]:
        return self.left, self.top, self.width, self.height

    @property
    def device(self) -> str:
        """Windows 디스플레이 장치 이름 (해상도 변경용), 예: \\\\.\\DISPLAY1"""
        return "\\\\.\\" + self.name

    def to_json(self) -> dict:
        d = asdict(self)
        d.pop("device_idx")
        d.pop("output_idx")
        return d


def refresh_outputs() -> None:
    """DXGI 출력(모니터) 목록을 다시 읽는다.

    dxcam은 처음 import할 때 한 번만 목록을 만든다. 시스템 모드에서 PC를 끄는 도중(또는 화면이 꺼진 상태)에
    호스트가 시작되면 목록이 비어 있게 되고, 모니터를 꽂거나 뺐을 때도 목록이 맞지 않게 된다.
    """
    factory = vars(dxcam).get("__factory")
    if factory is None:
        return
    try:
        factory.clean_up()  # 이전 목록으로 만든 캡처 객체 정리
    except Exception:
        pass
    factory.__init__()


def list_monitors(refresh: bool = False) -> list[Monitor]:
    if refresh:
        try:
            refresh_outputs()
        except Exception as e:
            log.warning("모니터 목록을 다시 읽지 못함: %s", e)
    mons: list[Monitor] = []
    try:
        factory = vars(dxcam).get("__factory")
        for di, outputs in enumerate(factory.outputs):
            for oi, out in enumerate(outputs):
                r = out.desc.DesktopCoordinates
                name = str(out.devicename).replace("\\\\.\\", "").replace("\\.\\", "")
                mons.append(
                    Monitor(len(mons), name, r.left, r.top, r.right - r.left, r.bottom - r.top,
                            r.left == 0 and r.top == 0, di, oi)
                )
    except Exception as e:  # dxcam 내부 구조가 바뀐 경우를 대비한 대체 경로
        log.warning("모니터 좌표 조회 실패, 대체 방식 사용: %s", e)
        x = 0
        for m in re.finditer(r"Device\[(\d+)\] Output\[(\d+)\]: Res:\((\d+), (\d+)\).*?Primary:(\w+)",
                             dxcam.output_info()):
            di, oi, w, h, prim = int(m[1]), int(m[2]), int(m[3]), int(m[4]), m[5] == "True"
            mons.append(Monitor(len(mons), f"DISPLAY{len(mons) + 1}", x, 0, w, h, prim, di, oi))
            x += w
    return mons


class CaptureLost(RuntimeError):
    """화면 캡처를 잃었고 이 스레드에서는 되살릴 수 없음 (잠금 화면/UAC 창으로 바뀜 등)."""


MAX_RECOVER_TRIES = 12  # dxcam 복구 재시도 간격이 0.25초라 약 3초


class ScreenCapture:
    def __init__(self, mon: Monitor) -> None:
        self.mon = mon
        self.cam = dxcam.create(
            device_idx=mon.device_idx,
            output_idx=mon.output_idx,
            output_color="BGRA",
            processor_backend="numpy",
        )
        self.recover_tries = 0
        self._guard_recovery()

    def _guard_recovery(self) -> None:
        """dxcam의 자동 복구가 끝없이 기다리지 않게 한다.

        캡처를 잃으면(잠금 화면, UAC 창, 해상도 변경 등) dxcam은 grab() 안에서 다시 될 때까지 계속 재시도한다.
        그런데 잠금 화면/UAC 창(Winlogon 데스크톱)이 떠 있으면 지금 스레드(Default 데스크톱)에서는 절대 되지 않으므로,
        캡처 스레드가 그 안에 갇혀서 화면을 따라갈 수가 없다(화면 잠금 해제 화면, UAC 창이 안 보이던 원인).
        그래서 재시도 사이 대기 직전에 '입력 데스크톱이 바뀌었는지' 확인하고, 바뀌었거나 너무 오래 걸리면
        예외로 빠져나오게 한다 → pipeline이 캡처를 닫고 그 화면에 붙은 새 스레드에서 다시 시작한다.
        """
        wait = getattr(getattr(self.cam, "_display_recovery", None), "_wait", None)
        orig = getattr(wait, "next_delay_seconds", None)
        if orig is None:
            return  # dxcam 내부 구조가 다르면 손대지 않는다

        from .desktop import input_desktop_name, thread_desktop_name

        def next_delay_seconds() -> float:
            self.recover_tries += 1
            cur, mine = input_desktop_name(), thread_desktop_name()
            if cur and mine and cur.lower() != mine.lower():
                raise CaptureLost(f"화면이 {cur}(으)로 바뀜")
            if self.recover_tries > MAX_RECOVER_TRIES:
                raise CaptureLost("캡처를 되살리지 못함")
            return orig()

        wait.next_delay_seconds = next_delay_seconds

    def grab(self) -> np.ndarray | None:
        """새 프레임이 있으면 (H, W, 4) BGRA 배열, 화면 변화가 없으면 None.

        복사하지 않은 뷰를 돌려주므로 다음 grab() 전에 써야 한다 (인코더 버퍼로 바로 복사).
        """
        frame = self.cam.grab(new_frame_only=True, copy=False)
        self.recover_tries = 0
        return frame

    def close(self) -> None:
        try:
            self.cam.release()
        except Exception:
            pass
