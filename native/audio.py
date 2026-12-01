"""소리 재생: Opus 디코딩(PyAV) → SDL 오디오 큐.

와이파이처럼 패킷이 들쭉날쭉 오면 잠깐 비는 일이 생기므로 시작할 때(그리고 끊긴 뒤) 조금 채워 두고,
큐가 너무 쌓이면(지연이 커짐) 비우고 다시 시작한다.
"""
from __future__ import annotations

import ctypes
import logging

import av
import numpy as np
import sdl2 as S

log = logging.getLogger("native.audio")

RATE = 48000
CH = 2
BYTES_PER_MS = RATE * CH * 4 // 1000  # float32
FLAG_RESUMED = 0x02


class AudioOut:
    def __init__(self, target_ms: int = 40) -> None:
        self.target_ms = target_ms
        self.max_ms = target_ms + 80
        self.underruns = 0
        self.dev = 0
        self.dec = None
        want = S.SDL_AudioSpec(RATE, S.AUDIO_F32SYS, CH, 256)
        have = S.SDL_AudioSpec(0, 0, 0, 0)
        dev = S.SDL_OpenAudioDevice(None, 0, ctypes.byref(want), ctypes.byref(have), 0)
        if dev <= 0:
            log.warning("소리 장치를 열지 못함: %s", S.SDL_GetError())
            return
        self.dev = dev
        S.SDL_PauseAudioDevice(dev, 0)
        for name in ("libopus", "opus"):
            try:
                d = av.CodecContext.create(name, "r")
                d.sample_rate = RATE
                d.layout = "stereo"
                self.dec = d
                break
            except Exception:
                continue

    @property
    def ok(self) -> bool:
        return bool(self.dev and self.dec)

    def queued_ms(self) -> float:
        return S.SDL_GetQueuedAudioSize(self.dev) / BYTES_PER_MS if self.dev else 0.0

    def push(self, kind: int, flags: int, data: bytes) -> None:
        if not self.dev:
            return
        if kind == 3:
            if not self.dec:
                return
            try:
                frames = self.dec.decode(av.Packet(data))
            except Exception as e:
                log.debug("Opus 디코딩 오류: %s", e)
                return
            parts = []
            for f in frames:
                a = f.to_ndarray()
                if a.ndim == 2 and a.shape[0] == CH:  # 평면(fltp) → 섞어 쓰기
                    a = a.T
                parts.append(np.ascontiguousarray(a, dtype=np.float32).reshape(-1))
            if not parts:
                return
            pcm = np.concatenate(parts).tobytes()
        elif kind == 4:
            pcm = (np.frombuffer(data, dtype="<i2").astype(np.float32) / 32768.0).tobytes()
        else:
            return
        q = self.queued_ms()
        if q > self.max_ms:  # 너무 쌓임 → 지연이 커지지 않게 비우고 다시 채운다
            S.SDL_ClearQueuedAudio(self.dev)
            q = 0.0
        if q <= 0.0:
            if not flags & FLAG_RESUMED:
                self.underruns += 1
            pad = bytes(int(self.target_ms * 0.75) * BYTES_PER_MS)  # 들쭉날쭉한 도착을 흡수할 여유
            S.SDL_QueueAudio(self.dev, pad, len(pad))
        S.SDL_QueueAudio(self.dev, pcm, len(pcm))

    def close(self) -> None:
        if self.dev:
            S.SDL_CloseAudioDevice(self.dev)
            self.dev = 0
