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

    def to_json(self) -> dict:
        d = asdict(self)
        d.pop("device_idx")
        d.pop("output_idx")
        return d


def list_monitors() -> list[Monitor]:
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


class ScreenCapture:
    def __init__(self, mon: Monitor) -> None:
        self.mon = mon
        self.cam = dxcam.create(
            device_idx=mon.device_idx,
            output_idx=mon.output_idx,
            output_color="BGRA",
            processor_backend="numpy",
        )

    def grab(self) -> np.ndarray | None:
        """새 프레임이 있으면 (H, W, 4) BGRA 배열, 화면 변화가 없으면 None.

        복사하지 않은 뷰를 돌려주므로 다음 grab() 전에 써야 한다 (인코더 버퍼로 바로 복사).
        """
        return self.cam.grab(new_frame_only=True, copy=False)

    def close(self) -> None:
        try:
            self.cam.release()
        except Exception:
            pass
