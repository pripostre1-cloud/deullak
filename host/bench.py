"""코덱 비교: 지금 화면으로 짧은 스크롤 영상을 만들어 코덱마다 인코딩해 보고
인코딩 시간과 화질(PSNR, 원본과의 차이)을 잰다. 인코딩한 패킷은 뷰어로 보내서
뷰어 기기의 디코딩 시간도 재게 한다 (기기마다 하드웨어 디코더 성능이 다르므로).
"""
from __future__ import annotations

import logging
import time

import av
import numpy as np

from .encoder import VideoEncoder, is_software

log = logging.getLogger("remote.bench")

FRAMES = 24  # 코덱마다 인코딩할 프레임 수 (약 0.4초 분량)
SCROLL = 8  # 프레임마다 아래로 스크롤하는 픽셀 (움직임이 있어야 인코더 차이가 드러난다)
DECODERS = {"h264": "h264", "hevc": "hevc", "av1": "libdav1d"}


def _gray(frame: av.VideoFrame) -> np.ndarray:
    return frame.to_ndarray(format="gray").astype(np.float32)


def run(src: np.ndarray, encoders: dict[str, list[str]], scale: float, fps: int, bitrate: int,
        max_fps: float) -> tuple[dict, dict]:
    """반환: (코덱별 결과, 코덱별 인코딩 패킷 [(bytes, 키프레임)])

    하드웨어 인코더가 있는 코덱만 비교한다 (CPU 인코더는 실시간용으로 느려서 자동 선택에서 뺀다).
    """
    results: dict[str, dict] = {}
    samples: dict[str, list[tuple[bytes, bool]]] = {}
    h, w = src.shape[:2]
    for codec, names in encoders.items():
        hw = [n for n in names if not is_software(n)]
        if not hw:
            if names:
                results[codec] = {"skipped": "CPU 인코더만 있음"}
            continue
        try:
            enc = VideoEncoder(w, h, scale, fps, bitrate, mode=codec, allowed=hw, max_fps=max_fps)
            dec = av.CodecContext.create(DECODERS[codec], "r")
        except Exception as e:
            results[codec] = {"skipped": str(e)[:80]}
            continue
        enc_ms, psnrs, packets = [], [], []
        try:
            for i in range(FRAMES):
                frame = np.roll(src, i * SCROLL, axis=0)
                t = time.perf_counter()
                out = enc.encode(enc.load(frame), i == 0)
                enc_ms.append((time.perf_counter() - t) * 1000)
                packets += out
                for data, _ in out:
                    for decoded in dec.decode(av.Packet(data)):
                        if i % 4 == 3:  # 화질은 4프레임마다 하나씩 (시간 절약)
                            ref = av.VideoFrame.from_ndarray(frame, format="bgra")
                            if (enc.out_w, enc.out_h) != (w, h):
                                ref = ref.reformat(width=enc.out_w, height=enc.out_h, interpolation="BILINEAR")
                            mse = float(np.mean((_gray(decoded) - _gray(ref)) ** 2))
                            psnrs.append(10 * np.log10(255.0 ** 2 / max(mse, 1e-6)))
        except Exception as e:
            results[codec] = {"skipped": str(e)[:80]}
            enc.close()
            continue
        enc.close()
        results[codec] = {
            "encoder": enc.name,
            "enc_ms": round(float(np.mean(enc_ms[2:])), 2),  # 처음 두 프레임은 준비 단계라 제외
            "psnr": round(float(np.mean(psnrs)), 2) if psnrs else None,
            "kb": round(sum(len(d) for d, _ in packets) / FRAMES / 1024, 1),
        }
        samples[codec] = packets
        log.info("코덱 비교 %s: 인코딩 %.1fms, 화질 %s dB", enc.name, results[codec]["enc_ms"],
                 results[codec]["psnr"])
    return results, samples
