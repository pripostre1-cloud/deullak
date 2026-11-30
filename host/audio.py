"""시스템 소리 캡처 (WASAPI 루프백) → Opus 인코딩 (또는 무압축 PCM).

스피커/헤드폰으로 나가는 소리를 그대로 녹음해서 10ms 단위로 보낸다.
캡처는 전용 스레드에서 돌고, 결과는 asyncio 큐로 넘긴다.
"""
from __future__ import annotations

import asyncio
import ctypes
import logging
import threading
import time
import warnings
from fractions import Fraction

import av
import numpy as np

from .diag import PeakMeter

# comtypes(dxcam)가 먼저 메인 스레드의 COM을 초기화해야 soundcard 로드가 충돌하지 않는다.
import dxcam  # noqa: F401

log = logging.getLogger("remote.audio")

try:
    import soundcard as sc

    warnings.filterwarnings("ignore", module="soundcard")
    AUDIO_AVAILABLE = True
except Exception as e:  # 오디오 장치/드라이버 문제
    log.warning("소리 캡처를 사용할 수 없습니다: %s", e)
    sc = None
    AUDIO_AVAILABLE = False

RATE = 48000
CHANNELS = 2
BLOCK = 480  # 10ms
KIND_OPUS = 3
KIND_PCM = 4
SILENT_TAIL = 3  # 소리가 멈춘 뒤 무음 블록을 몇 개까지 보낼지 (그 뒤로는 안 보냄)
FLAG_RESUMED = 0x02  # 패킷 헤더 flags: 무음 구간(전송 생략) 뒤 첫 패킷


class AudioStreamer:
    def __init__(self, mode: str, loop: asyncio.AbstractEventLoop, queue: asyncio.Queue) -> None:
        self.mode = mode  # "opus" | "pcm"
        self.loop = loop
        self.queue = queue
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, name="audio", daemon=True)
        # 진단: 소리가 나는 중에 record()가 돌아오는 간격의 최대값 (정상이면 약 10ms)
        self.gap = PeakMeter()
        # 소리가 나다가 오래(30ms+) 기다린 끝에 0만 돌아온 횟수 = soundcard가 '데이터 없음'을 0으로 채운 경우
        self.zero_fills = 0

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()

    # --- 스레드 → 이벤트 루프 ---
    def _put(self, item: tuple[int, bytes, float, int]) -> None:
        def put() -> None:
            if self.queue.full():  # 네트워크가 밀리면 오래된 소리부터 버린다
                try:
                    self.queue.get_nowait()
                except asyncio.QueueEmpty:
                    pass
            self.queue.put_nowait(item)

        try:
            self.loop.call_soon_threadsafe(put)
        except RuntimeError:  # 이벤트 루프 종료
            self._stop.set()

    def _encoder(self):
        cc = av.CodecContext.create("libopus", "w")
        cc.sample_rate = RATE
        cc.layout = "stereo"
        cc.format = "flt"
        cc.bit_rate = 128_000
        cc.time_base = Fraction(1, RATE)
        cc.options = {"application": "lowdelay", "frame_duration": "10"}
        cc.open()
        return cc

    def _run(self) -> None:
        ctypes.windll.ole32.CoInitializeEx(None, 0)  # MTA
        last_warn = 0.0
        while not self._stop.is_set():
            try:
                self._capture_loop()
            except Exception as e:
                if time.monotonic() - last_warn > 60:  # 계속 실패해도 로그는 1분에 한 번만
                    last_warn = time.monotonic()
                    log.warning("소리 캡처 오류 (%s), 2초마다 다시 시도", e)
                self._stop.wait(2.0)

    def _capture_loop(self) -> None:
        spk = sc.default_speaker()
        mic = sc.get_microphone(id=str(spk.id), include_loopback=True)
        enc = self._encoder() if self.mode == "opus" else None
        pts = 0
        silent = SILENT_TAIL
        next_check = time.monotonic() + 2.0
        with mic.recorder(samplerate=RATE, channels=CHANNELS, blocksize=BLOCK) as rec:
            log.info("소리 캡처 시작: %s (%s)", spk.name, self.mode)
            last_ms, playing = None, False
            while not self._stop.is_set():
                data = rec.record(numframes=BLOCK)
                cap_ms = time.perf_counter() * 1000.0
                nonzero = bool(data.any())
                if last_ms is not None and playing:  # 무음 중의 대기는 정상이므로 소리가 날 때만 잰다
                    gap = cap_ms - last_ms
                    self.gap.note(gap, cap_ms)
                    if gap > 30 and not nonzero:
                        self.zero_fills += 1
                last_ms, playing = cap_ms, nonzero

                if time.monotonic() > next_check:  # 출력 장치를 바꾸면 따라간다
                    next_check = time.monotonic() + 2.0
                    if sc.default_speaker().id != spk.id:
                        log.info("기본 출력 장치가 바뀜 → 다시 연결")
                        return

                if not nonzero:
                    silent += 1
                    if silent > SILENT_TAIL:
                        continue
                    flags = 0
                else:
                    # 무음이라 안 보내던 구간 뒤의 첫 패킷이면 표시한다 → 받는 쪽에서 '네트워크 끊김'과 구분 가능
                    flags = FLAG_RESUMED if silent > SILENT_TAIL else 0
                    silent = 0

                if enc is not None:
                    frame = av.AudioFrame.from_ndarray(
                        np.ascontiguousarray(data, dtype=np.float32).reshape(1, -1),
                        format="flt", layout="stereo",
                    )
                    frame.sample_rate = RATE
                    frame.pts = pts
                    pts += BLOCK
                    for pkt in enc.encode(frame):
                        self._put((KIND_OPUS, bytes(pkt), cap_ms, flags))
                else:
                    pcm = (np.clip(data, -1.0, 1.0) * 32767).astype("<i2").tobytes()
                    self._put((KIND_PCM, pcm, cap_ms, flags))
