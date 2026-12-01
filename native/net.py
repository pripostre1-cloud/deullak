"""호스트와의 WebSocket 연결 — 별도 스레드의 asyncio 루프에서 돈다.

프로토콜은 웹 뷰어와 같다 (host/server.py 참고).
- 첫 메시지 {"t":"auth", "pw"|"token"} → {"t":"auth_ok", "token", ...} 또는 {"t":"auth_fail"}
- 영상/소리: 이진 메시지 = 헤더(종류 1B, 플래그 1B, 시퀀스 4B, 캡처 시각 ms 8B) + 데이터
- 영상 패킷을 받으면 바로 {"t":"ack","s":시퀀스} (호스트는 응답 없는 프레임이 쌓이면 새로 만들지 않는다)
"""
from __future__ import annotations

import asyncio
import json
import logging
import struct
import threading
import time
from urllib.parse import urlparse

import aiohttp

log = logging.getLogger("native.net")

HDR = struct.Struct("<BBId")
VIDEO_KINDS = (1, 5, 6)  # H.264, H.265, AV1
AUDIO_KINDS = (3, 4)  # Opus, PCM


def now_ms() -> float:
    return time.perf_counter() * 1000.0


def ws_url(url: str) -> str:
    u = urlparse(url)
    scheme = "wss" if u.scheme == "https" else "ws"
    return f"{scheme}://{u.netloc}/ws"


class Net:
    """handler: on_json(m), on_video(kind, flags, seq, cap_ms, data), on_audio(kind, flags, data), on_state(text)
    — 모두 네트워크 스레드에서 불리므로 빨리 돌아와야 한다."""

    def __init__(self, url: str, ssl, handler) -> None:
        self.url = ws_url(url)
        self.ssl = ssl
        self.h = handler
        self.creds: dict = {}
        self.loop = asyncio.new_event_loop()
        self.out: asyncio.Queue | None = None
        self.stopped = False
        self.halted = False  # 인증 실패/다른 기기 접속 → 새 비밀번호를 받을 때까지 다시 접속하지 않음
        self.wake: asyncio.Event | None = None
        self.ws = None
        # 시계 맞추기 (지연 계산용): 호스트 시각 = 이 기기 시각 + offset
        self.offset: float | None = None
        self.rtt = 0.0
        self._samples: list[tuple[float, float]] = []
        self.thread = threading.Thread(target=self._thread, name="net", daemon=True)

    # --- 다른 스레드에서 부르는 것 ---
    def start(self, creds: dict) -> None:
        self.creds = creds
        self.thread.start()

    def send(self, obj: dict) -> None:
        data = json.dumps(obj)
        try:
            self.loop.call_soon_threadsafe(self._put, data)
        except RuntimeError:  # 루프 종료
            pass

    def login(self, creds: dict) -> None:
        """새 비밀번호로 다시 접속."""
        def go() -> None:
            self.creds = creds
            self.halted = False
            if self.wake:
                self.wake.set()
        self.loop.call_soon_threadsafe(go)

    def stop(self) -> None:
        self.stopped = True

        def go() -> None:
            if self.wake:
                self.wake.set()
            if self.ws is not None and not self.ws.closed:
                asyncio.ensure_future(self.ws.close())
        try:
            self.loop.call_soon_threadsafe(go)
        except RuntimeError:
            pass
        self.thread.join(3)

    # --- 네트워크 스레드 ---
    def _put(self, data: str) -> None:
        if self.out is not None:
            self.out.put_nowait(data)

    def _thread(self) -> None:
        asyncio.set_event_loop(self.loop)
        try:
            self.loop.run_until_complete(self._main())
        finally:
            self.loop.close()

    async def _main(self) -> None:
        self.wake = asyncio.Event()
        timeout = aiohttp.ClientTimeout(total=None, sock_connect=6)
        async with aiohttp.ClientSession(timeout=timeout) as http:
            while not self.stopped:
                if not self.halted:
                    try:
                        await self._session(http)
                    except (aiohttp.ClientError, OSError, asyncio.TimeoutError) as e:
                        log.info("연결 실패: %s", e)
                        self.h.on_state(f"호스트에 연결할 수 없습니다 — 다시 시도 중 ({e.__class__.__name__})")
                    except Exception:
                        log.exception("연결 오류")
                        self.h.on_state("연결 오류 — 다시 시도 중")
                if self.stopped:
                    break
                self.wake.clear()
                try:
                    await asyncio.wait_for(self.wake.wait(), None if self.halted else 2.0)
                except asyncio.TimeoutError:
                    pass

    async def _session(self, http: aiohttp.ClientSession) -> None:
        ws = await http.ws_connect(self.url, ssl=self.ssl, max_msg_size=0, heartbeat=10, compress=0)
        self.ws = ws
        await ws.send_str(json.dumps({"t": "auth", **self.creds}))
        self.out = asyncio.Queue()
        tasks = [asyncio.create_task(self._writer(ws)), asyncio.create_task(self._pinger())]
        try:
            async for msg in ws:
                if msg.type == aiohttp.WSMsgType.BINARY:
                    self._binary(msg.data)
                elif msg.type == aiohttp.WSMsgType.TEXT:
                    try:
                        m = json.loads(msg.data)
                    except ValueError:
                        continue
                    t = m.get("t")
                    if t == "pong":
                        self._pong(m)
                    elif t == "auth_ok":
                        self.creds = {"token": m.get("token")}
                    elif t in ("auth_fail", "kicked"):
                        self.halted = True
                    self.h.on_json(m)
                elif msg.type in (aiohttp.WSMsgType.ERROR, aiohttp.WSMsgType.CLOSED):
                    break
        finally:
            for t in tasks:
                t.cancel()
            self.out = None
            self.ws = None
            if not ws.closed:
                await ws.close()
        if not self.halted and not self.stopped:
            self.h.on_state("연결이 끊겼습니다 — 다시 연결 중")

    async def _writer(self, ws) -> None:
        q = self.out
        while True:
            data = await q.get()
            await ws.send_str(data)

    async def _pinger(self) -> None:
        while True:
            self._put(json.dumps({"t": "ping", "c": now_ms()}))
            await asyncio.sleep(1.0)

    def _pong(self, m: dict) -> None:
        now = now_ms()
        c = float(m.get("c", now))
        rtt = now - c
        self.rtt = rtt
        self._samples.append((rtt, float(m.get("h", 0.0)) - (c + rtt / 2)))
        self._samples = self._samples[-10:]
        self.offset = min(self._samples)[1]  # RTT가 가장 짧았던 측정이 가장 정확

    def _binary(self, data: bytes) -> None:
        if len(data) < HDR.size:
            return
        kind, flags, seq, cap = HDR.unpack_from(data, 0)
        payload = data[HDR.size:]
        if kind in VIDEO_KINDS:
            self._put(json.dumps({"t": "ack", "s": seq}))
            self.h.on_video(kind, flags, seq, cap, payload)
        elif kind in AUDIO_KINDS:
            self.h.on_audio(kind, flags, payload)
