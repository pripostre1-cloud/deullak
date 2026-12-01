"""영상 디코딩 스레드 (PyAV/FFmpeg). GPU(D3D11VA)로 디코딩하고, 안 되면 CPU로."""
from __future__ import annotations

import logging
import queue
import threading
import time

import av
from av.codec.hwaccel import HWAccel

log = logging.getLogger("native.video")

CODEC_OF_KIND = {1: "h264", 5: "hevc", 6: "av1"}
CPU_DECODER = {"h264": "h264", "hevc": "hevc", "av1": "libdav1d"}


class Decoder:
    """push()로 받은 패킷을 순서대로 디코딩해서 on_frame(frame, cap_ms, decode_ms)로 넘긴다."""

    def __init__(self, prefer_gpu: bool, on_frame, request_key) -> None:
        self.prefer_gpu = prefer_gpu
        self.on_frame = on_frame
        self.request_key = request_key
        self.q: queue.Queue = queue.Queue()
        self.ctx = None
        self.codec: str | None = None
        self.hw = False
        self.wait_key = True
        self.fails = 0
        self.label = ""
        self.thread = threading.Thread(target=self._run, name="decode", daemon=True)

    def start(self) -> None:
        self.thread.start()

    def push(self, kind: int, key: bool, data: bytes, cap_ms: float) -> None:
        self.q.put((kind, key, data, cap_ms))

    def set_gpu(self, on: bool) -> None:
        self.q.put(("gpu", on))

    def stop(self) -> None:
        self.q.put(None)

    def _open(self, codec: str) -> None:
        self.ctx, self.hw = None, False
        if self.prefer_gpu:
            try:
                name = "av1" if codec == "av1" else codec
                ctx = av.CodecContext.create(name, "r", hwaccel=HWAccel(device_type="d3d11va",
                                                                        allow_software_fallback=False))
                ctx.options = {"flags": "low_delay"}
                self.ctx, self.hw = ctx, True
            except Exception as e:
                log.info("GPU 디코더를 열지 못함 (%s): %s", codec, e)
        if self.ctx is None:
            ctx = av.CodecContext.create(CPU_DECODER[codec], "r")
            ctx.thread_type = "SLICE"  # 프레임 단위 스레드는 출력이 늦어지므로 슬라이스 단위만
            ctx.thread_count = 0
            ctx.options = {"flags": "low_delay"}
            self.ctx = ctx
        self.codec = codec
        self.wait_key = True
        self.fails = 0
        self.label = f"{'GPU' if self.hw else 'CPU'} ({self.ctx.name})"
        log.info("디코더: %s", self.label)

    def _run(self) -> None:
        while True:
            item = self.q.get()
            if item is None:
                return
            if item[0] == "gpu":
                if item[1] != self.prefer_gpu:
                    self.prefer_gpu = item[1]
                    if self.codec:
                        self._open(self.codec)
                        self.request_key()
                continue
            kind, key, data, cap_ms = item
            codec = CODEC_OF_KIND.get(kind)
            if codec is None:
                continue
            if codec != self.codec:
                self._open(codec)
            if self.wait_key:
                if not key:
                    continue
                self.wait_key = False
            t = time.perf_counter()
            try:
                frames = self.ctx.decode(av.Packet(data))
            except Exception as e:
                self.fails += 1
                log.warning("디코딩 오류 (%s): %s", self.label, e)
                if self.hw and self.fails >= 3:  # 이 GPU가 이 코덱을 못 하는 경우 → CPU로
                    log.warning("GPU 디코딩이 계속 실패해서 CPU로 바꿉니다")
                    self.prefer_gpu = False
                    self._open(codec)
                self.wait_key = True
                self.request_key()
                continue
            self.fails = 0
            dt = (time.perf_counter() - t) * 1000.0
            for f in frames:
                self.on_frame(f, cap_ms, dt)
