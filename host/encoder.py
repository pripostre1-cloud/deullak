"""비디오 인코더 (PyAV/FFmpeg). 하드웨어 인코더를 먼저 시도하고 안 되면 소프트웨어로."""
from __future__ import annotations

import logging
import os
import time
from fractions import Fraction

import av
import numpy as np
from av.video.frame import PictureType

log = logging.getLogger("remote.encoder")

# SVT-AV1이 인코더를 열 때마다 콘솔에 설정을 잔뜩 찍지 않도록 (오류만 표시)
os.environ.setdefault("SVT_LOG", "1")


CODECS = ("h264", "hevc", "av1")  # WebCodecs로 디코딩하는 코덱 (jpeg는 별도)


def _candidates(codec: str, bitrate: int) -> list[tuple[str, str, dict]]:
    """(FFmpeg 인코더 이름, 입력 픽셀 포맷, 옵션) — 하드웨어 먼저, 소프트웨어는 마지막."""
    bufsize = str(max(bitrate // 8, 500_000))  # 약 125ms 분량의 VBV 버퍼 (키프레임 폭주 완화)
    nv = {"preset": "p2", "tune": "ull", "zerolatency": "1", "rc": "cbr", "delay": "0",
          "forced-idr": "1", "bufsize": bufsize}
    amf = {"usage": "ultralowlatency", "quality": "speed", "rc": "cbr", "bufsize": bufsize}
    qsv = {"preset": "veryfast", "async_depth": "1", "low_power": "0", "bufsize": bufsize}
    if codec == "hevc":
        return [
            ("hevc_nvenc", "bgra", {**nv, "profile": "main"}),
            ("hevc_amf", "nv12", amf),
            ("hevc_qsv", "nv12", qsv),
        ]
    if codec == "av1":
        return [
            ("av1_nvenc", "bgra", nv),  # RTX 40 시리즈 이상
            ("av1_amf", "nv12", amf),  # RX 7000 시리즈 이상
            ("av1_qsv", "nv12", qsv),  # 인텔 Arc / 최신 내장 GPU
            # CPU 실시간 모드: 1440p에서 프레임당 약 10ms, CPU를 많이 쓴다
            ("libsvtav1", "yuv420p", {"preset": "11", "svtav1-params": "rtc=1:rc=2"}),
        ]
    return [
        ("h264_nvenc", "bgra", {**nv, "profile": "high"}),
        ("h264_amf", "nv12", amf),
        ("h264_qsv", "nv12", qsv),
        ("libx264", "yuv420p", {"preset": "ultrafast", "tune": "zerolatency", "forced-idr": "1",
                                "bufsize": bufsize}),
    ]


def _try_open(name: str, pix: str, opts: dict, w: int = 640, h: int = 360):
    ctx = av.CodecContext.create(name, "w")
    ctx.width, ctx.height = w, h
    ctx.pix_fmt = pix
    ctx.time_base = Fraction(1, 1000)
    ctx.framerate = Fraction(60, 1)
    ctx.bit_rate = 5_000_000
    ctx.options = opts
    ctx.open()
    return ctx


def probe_encoders() -> dict[str, list[str]]:
    """코덱별로 이 PC에서 실제로 열리는 인코더 목록. (빌드에 있어도 GPU가 지원 안 하면 열리지 않는다)"""
    import contextlib

    result: dict[str, list[str]] = {}
    for codec in CODECS:
        ok = []
        for name, pix, opts in _candidates(codec, 5_000_000):
            try:
                av.codec.Codec(name, "w")
            except Exception:
                continue
            if is_software(name):  # CPU 인코더는 빌드에 있으면 열린다 — 시작할 때 SVT-AV1 안내문이 찍히지 않게 열어 보지 않음
                ok.append(name)
                continue
            try:
                # 소프트웨어 인코더가 시작할 때 찍는 로그를 숨긴다
                with open(os.devnull, "w") as dn, contextlib.redirect_stderr(dn):
                    ctx = _try_open(name, pix, opts)
                    f = av.VideoFrame(640, 360, pix)
                    f.pts = 0
                    ctx.encode(f)
                    ctx.encode(None)
                ok.append(name)
            except Exception:
                pass
        result[codec] = ok
    return result


def is_software(name: str) -> bool:
    return name.startswith("lib")


class VideoEncoder:
    """BGRA 프레임 → H.264/H.265(Annex-B) 또는 AV1(OBU) 패킷, 또는 JPEG."""

    def __init__(self, src_w: int, src_h: int, scale: float, fps: int, bitrate: int,
                 mode: str = "h264", skip: set[str] | None = None, max_fps: float | None = None,
                 allowed: list[str] | None = None) -> None:
        self.allowed = set(allowed) if allowed is not None else None
        self.src_w, self.src_h = src_w, src_h
        self.out_w = max(2, int(src_w * scale) // 2 * 2)
        self.out_h = max(2, int(src_h * scale) // 2 * 2)
        self.fps = fps
        # CBR은 '비트레이트 ÷ 프레임레이트'를 프레임당 예산으로 쓴다. 실제로는 fps×1.1까지 찍을 수 있으므로
        # 최대 프레임레이트를 알려 줘야 비트레이트 설정을 넘지 않는다.
        self.max_fps = max_fps or float(fps)
        self.bitrate = bitrate
        self.mode = mode
        self.skip = set(skip or ())
        self.name = ""
        self.pix = ""
        self.ctx = None
        self._t0 = time.perf_counter()
        self._last_pts = -1
        self._make_ring()
        self._open()

    def _open(self) -> None:
        if self.mode == "jpeg":
            cands = [("mjpeg", "yuvj420p", {})]
        else:
            cands = [c for c in _candidates(self.mode, self.bitrate)
                     if c[0] not in self.skip and (self.allowed is None or c[0] in self.allowed)]
        errors = []
        for name, pix, opts in cands:
            try:
                ctx = av.CodecContext.create(name, "w")
                ctx.width, ctx.height = self.out_w, self.out_h
                # NVENC는 BGRA를 GPU에서 바로 변환할 수 있지만, 크기를 줄일 땐 CPU에서 NV12로 같이 처리
                if pix == "bgra" and (self.out_w, self.out_h) != (self.src_w, self.src_h):
                    pix = "nv12"
                ctx.pix_fmt = pix
                ctx.time_base = Fraction(1, 1000)
                ctx.framerate = Fraction(round(self.max_fps * 1000), 1000)
                ctx.bit_rate = self.bitrate
                if name != "mjpeg":
                    ctx.gop_size = self.fps * 30  # 키프레임은 필요할 때만 요청해서 생성
                    ctx.max_b_frames = 0
                ctx.options = opts
                ctx.open()
                self.ctx, self.name, self.pix = ctx, name, pix
                log.info("인코더: %s %dx%d %dfps %.1fMbps", name, self.out_w, self.out_h,
                         self.fps, self.bitrate / 1e6)
                return
            except Exception as e:
                errors.append(f"{name}: {e}")
        raise RuntimeError("사용 가능한 인코더가 없습니다: " + "; ".join(errors))

    def load(self, arr: np.ndarray) -> av.VideoFrame:
        """캡처한 BGRA 배열을 미리 만들어 둔 프레임 버퍼(2개를 번갈아 사용)에 복사한다.

        av.VideoFrame.from_ndarray는 1440p에서 4~5ms가 걸리지만 np.copyto는 0.6ms 정도다.
        인코더는 encode()가 끝나면 입력을 다 읽은 상태이고, 버퍼를 두 개 번갈아 쓰므로
        직전 프레임(키프레임 재요청 때 다시 인코딩할 것)은 덮어쓰지 않는다.
        """
        i = self._ring_i
        self._ring_i ^= 1
        np.copyto(self._ring_views[i], arr)
        return self._ring[i]

    def _make_ring(self) -> None:
        self._ring, self._ring_views, self._ring_i = [], [], 0
        for _ in range(2):
            vf = av.VideoFrame(self.src_w, self.src_h, "bgra")
            plane = vf.planes[0]
            buf = np.frombuffer(plane, dtype=np.uint8).reshape(self.src_h, plane.line_size)
            self._ring.append(vf)
            self._ring_views.append(buf[:, : self.src_w * 4].reshape(self.src_h, self.src_w, 4))

    def encode(self, src: av.VideoFrame, force_key: bool) -> list[tuple[bytes, bool]]:
        vf = src
        if self.pix != "bgra" or (self.out_w, self.out_h) != (vf.width, vf.height):
            vf = vf.reformat(width=self.out_w, height=self.out_h, format=self.pix,
                             interpolation="BILINEAR", threads=0)
        pts = int((time.perf_counter() - self._t0) * 1000)
        if pts <= self._last_pts:
            pts = self._last_pts + 1
        self._last_pts = pts
        vf.pts = pts
        vf.pict_type = PictureType.I if force_key else PictureType.NONE
        out = []
        for pkt in self.ctx.encode(vf):
            out.append((bytes(pkt), bool(pkt.is_keyframe) or self.mode == "jpeg"))
        return out

    def close(self) -> None:
        if self.ctx is not None:
            try:
                self.ctx.encode(None)  # 남은 프레임 비우기 (SVT-AV1이 경고를 찍지 않도록)
            except Exception:
                pass
        self.ctx = None
