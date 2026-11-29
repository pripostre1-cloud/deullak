"""웹 서버: 뷰어(정적 파일) 제공 + WebSocket으로 인증/입력/제어, 영상·소리는 WebTransport(UDP) 또는 WebSocket."""
from __future__ import annotations

import asyncio
import json
import logging
import secrets
import socket
import struct
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from aiohttp import WSMsgType, web

from . import bench, config, diag
from .audio import AUDIO_AVAILABLE, KIND_OPUS, AudioStreamer
from .clipboard import Clipboard
from .encoder import is_software, probe_encoders
from .pipeline import Pipeline, StreamSettings
from .winput import InputInjector

try:  # aioquic이 없으면 UDP 없이 TCP로만 동작
    from .quic import ACK, start_quic
except ImportError as _e:
    ACK, start_quic = 0x41, None
    logging.getLogger("remote.server").warning("aioquic이 없어 UDP(WebTransport)를 끕니다: %s", _e)

log = logging.getLogger("remote.server")

WEB_DIR = Path(__file__).resolve().parent.parent / "web"

# 미디어 패킷 헤더: 종류(1B) 플래그(1B) 시퀀스(4B) 캡처시각ms(8B, 호스트 기준)
# 종류: 1=H.264, 2=JPEG, 3=Opus, 4=PCM, 5=H.265, 6=AV1
HDR = struct.Struct("<BBId")
KIND = {"h264": 1, "jpeg": 2, "hevc": 5, "av1": 6}
BENCH_KIND = 9  # 코덱 비교용 샘플 패킷
# 응답(ack) 없이 보낼 수 있는 최대 프레임 수 → 네트워크가 느리면 자동으로 프레임을 건너뛴다.
# 6(약 90ms)일 때 와이파이에서 영상은 잘 가는데 ack(업링크)만 늦게 와서 멈추는 경우가 있어 10(약 150ms)으로.
MAX_INFLIGHT = 10
TOKEN_TTL = 7 * 24 * 3600
FAIL_WINDOW, FAIL_LIMIT = 600, 5


class Auth:
    def __init__(self, cfg: dict) -> None:
        self.cfg = cfg
        self.tokens: dict[str, float] = {}
        self.fails: dict[str, list[float]] = {}

    def locked(self, ip: str) -> bool:
        now = time.time()
        recent = [t for t in self.fails.get(ip, []) if now - t < FAIL_WINDOW]
        self.fails[ip] = recent
        return len(recent) >= FAIL_LIMIT

    async def login(self, ip: str, password: str | None, token: str | None) -> str | None:
        now = time.time()
        if token and self.tokens.get(token, 0) > now:
            return token
        if not password:
            return None
        loop = asyncio.get_running_loop()
        ok = await loop.run_in_executor(None, config.verify_password, password, self.cfg.get("password_hash"))
        if not ok:
            self.fails.setdefault(ip, []).append(now)
            await asyncio.sleep(1.0)
            return None
        self.fails.pop(ip, None)
        tok = secrets.token_urlsafe(32)
        self.tokens = {t: exp for t, exp in self.tokens.items() if exp > now}
        self.tokens[tok] = now + TOKEN_TTL
        return tok


class Session:
    def __init__(self, server: "RemoteServer", ws: web.WebSocketResponse, ip: str) -> None:
        self.server = server
        self.ws = ws
        self.ip = ip
        self.inp = InputInjector()
        self.exec = ThreadPoolExecutor(max_workers=1, thread_name_prefix="pipeline")
        self.pipe: Pipeline | None = None
        self.video_task: asyncio.Task | None = None
        self.producer: asyncio.Future | None = None
        self.produced = 0  # 만든 영상 패킷 수 (= 마지막 시퀀스 번호)
        self.acked = 0  # 뷰어가 받았다고 알려온 마지막 시퀀스 번호
        self.ack_flag = threading.Event()
        self.closed = False
        self.codec = "h264"
        # 영상/소리/제어 메시지를 여러 작업이 보내므로 한 번에 하나씩만 쓰도록 잠근다.
        self.send_lock = asyncio.Lock()
        self.audio: AudioStreamer | None = None
        self.audio_mode = "off"
        self.audio_q: asyncio.Queue = asyncio.Queue(maxsize=50)  # 최대 0.5초 분량
        self.audio_task: asyncio.Task | None = None
        self.audio_seq = 0
        self.bench_running = False
        self.diag_q = 0.0  # 지난 1초 최대: 인코딩 완료 → 전송 시작 (ms)
        self.diag_w = 0.0  # 지난 1초 최대: 전송 호출 시간 (ms)
        self.diag_p = diag.PeakMeter()  # 지난 1초 최대: 캡처 → 전송 큐 투입 (ms)
        self.diag_logged = 0.0
        self.wt = None  # WebTransport(UDP) 연결 — 붙어 있으면 영상/소리는 이쪽으로 보낸다
        self.wt_ticket = secrets.token_urlsafe(24)  # WebTransport 접속용 (이 세션 동안만 유효)

    async def send_json(self, obj: dict) -> None:
        async with self.send_lock:
            if not self.ws.closed:
                await self.ws.send_str(json.dumps(obj, ensure_ascii=False))

    async def send_bytes(self, data: bytes) -> None:
        async with self.send_lock:
            if not self.ws.closed:
                await self.ws.send_bytes(data)

    # --- 진단 ---
    def _hstat(self, pipe: Pipeline, span: float, stalls: int) -> dict:
        """1초 통계. *max 값은 모두 '지난 1초 동안의 최대값'(ms)."""
        st = pipe.take_stats()
        qmax, wmax = self.diag_q, self.diag_w
        self.diag_q = self.diag_w = 0.0
        pmax, p_at = self.diag_p.take()
        gcmax, gc_at = diag.GC.take()
        lagmax, lag_at = diag.LAG.take()
        amax, a_at, azero = 0.0, 0.0, 0
        if self.audio is not None:
            amax, a_at = self.audio.gap.take()
            azero, self.audio.zero_fills = self.audio.zero_fills, 0
        stages = {  # 이름: (값, 그 값이 나온 호스트 시각)
            "캡처→전송준비": (pmax, p_at), "인코딩": (st["enc_max"], st["enc_at"]),
            "소리 캡처 간격": (amax, a_at), "GC": (gcmax, gc_at), "이벤트 루프": (lagmax, lag_at),
        }
        if any(v >= 30 for v, _ in stages.values()):
            log.info("호스트 멈춤 감지 (지난 1초 최대): %s", ", ".join(
                f"{name} {v:.0f}ms@{at:.0f}" for name, (v, at) in stages.items() if v >= 5))
        return {
            "t": "hstat", "fps": round(st["frames"] / span, 1),
            "enc": round(st["enc_ms"] / max(st["frames"], 1), 1), "stall": stalls,
            "qmax": round(qmax, 1),  # 인코딩 완료 → 전송 시작: 이벤트 루프가 바빴는지
            "wmax": round(wmax, 1),  # 전송 호출 시간: 소켓 버퍼가 차서 네트워크를 기다렸는지
            "pmax": round(pmax, 1),  # 캡처 → 전송 큐 투입: 인코딩이나 캡처 스레드가 멈췄는지
            "encmax": round(st["enc_max"], 1),  # 인코딩 한 번의 최대 시간
            "amax": round(amax, 1),  # 소리가 나는 중 소리 캡처 간격 (정상 약 10ms)
            "azero": azero,  # 소리가 나다가 오래 기다린 끝에 0만 돌아온 횟수 (WASAPI가 데이터를 안 준 것)
            "gcmax": round(gcmax, 1),  # 파이썬 GC 정지
            "lagmax": round(lagmax, 1),  # 이벤트 루프 지연 (다른 스레드가 넣은 콜백이 실행되기까지)
        }

    def _note_send(self, queued: float, sending: float) -> None:
        """영상 프레임 하나의 전송 지연을 기록한다 (초 단위 입력).

        queued : 인코딩이 끝나고 전송을 시작하기까지 — 길면 호스트 이벤트 루프가 다른 일로 막힌 것
        sending: 전송 호출에 걸린 시간 — 길면 TCP 소켓 버퍼가 차서 네트워크(와이파이 등)를 기다린 것
        """
        q_ms, w_ms = queued * 1000.0, sending * 1000.0
        self.diag_q = max(self.diag_q, q_ms)
        self.diag_w = max(self.diag_w, w_ms)
        now = time.monotonic()
        if (q_ms > 30 or w_ms > 30) and now - self.diag_logged > 1.0:
            self.diag_logged = now
            cause = "호스트 처리 막힘" if q_ms >= w_ms else "네트워크 대기"
            log.info("전송 지연 %s: 큐 %.0fms, 송신 %.0fms (호스트 시각 %.0fms)",
                     cause, q_ms, w_ms, time.perf_counter() * 1000.0)

    # --- 코덱 비교 ---
    async def run_bench(self) -> None:
        """지금 화면으로 코덱마다 인코딩해 보고(시간·화질), 그 패킷을 뷰어로 보내 디코딩 시간도 재게 한다."""
        self.bench_running = True
        try:
            pipe = self.pipe
            if pipe is None or pipe.last_frame is None:
                await self.send_json({"t": "bench_end", "error": "아직 화면을 받지 못했습니다"})
                return
            loop = asyncio.get_running_loop()
            s = pipe.settings
            src = await loop.run_in_executor(None, lambda: pipe.last_frame.to_ndarray(format="bgra"))
            results, samples = await loop.run_in_executor(
                None, bench.run, src, self.server.encoders, s.scale, s.fps,
                int(s.bitrate_mbps * 1e6), s.fps * Pipeline.HEADROOM)
            await self.send_json({"t": "bench_begin", "host": results, "bitrate": s.bitrate_mbps,
                                  "scale": s.scale, "fps": s.fps})
            for codec, packets in samples.items():
                for i, (data, key) in enumerate(packets):
                    # 종류 9 = 비교용 샘플. 시퀀스 자리에 (코덱 종류 << 16) | 순번
                    seq = (KIND[codec] << 16) | i
                    await self.send_bytes(HDR.pack(BENCH_KIND, 1 if key else 0, seq, 0.0) + data)
            await self.send_json({"t": "bench_end"})
        except Exception as e:
            log.exception("코덱 비교 오류")
            await self.send_json({"t": "bench_end", "error": str(e)[:120]})
        finally:
            self.bench_running = False

    # --- WebTransport (UDP) ---
    def attach_wt(self, proto) -> None:
        old, self.wt = self.wt, proto
        if old is not None and old is not proto:
            old.close()
        log.info("UDP(WebTransport) 연결됨: %s", self.ip)

    def detach_wt(self, proto) -> None:
        if self.wt is proto:
            self.wt = None
            if not self.closed:
                log.info("UDP(WebTransport) 끊김 → TCP(WebSocket)로 계속: %s", self.ip)

    def on_wt_datagram(self, data: bytes) -> None:
        if len(data) >= 5 and data[0] == ACK:
            self.acked = max(self.acked, int.from_bytes(data[1:5], "little"))
            self.ack_flag.set()

    async def send_media(self, data: bytes, datagram: bool = False) -> None:
        """영상(프레임마다 QUIC 스트림 하나)/소리(데이터그램)를 UDP로, 안 되면 WebSocket으로."""
        wt = self.wt
        if wt is not None and wt.alive:
            try:
                if datagram:
                    wt.send_datagram(data)
                else:
                    wt.send_frame(data)
                return
            except Exception as e:
                log.warning("UDP 전송 실패 → TCP로 전환: %s", e)
                wt.close()
        await self.send_bytes(data)

    # --- 소리 ---
    def set_audio(self, mode: str) -> None:
        if mode not in ("opus", "pcm") or not AUDIO_AVAILABLE:
            mode = "off"
        if mode == self.audio_mode:
            return
        if self.audio:
            self.audio.stop()
            self.audio = None
        while not self.audio_q.empty():
            self.audio_q.get_nowait()
        self.audio_mode = mode
        if mode != "off":
            self.audio = AudioStreamer(mode, asyncio.get_running_loop(), self.audio_q)
            self.audio.start()
            if self.audio_task is None:
                self.audio_task = asyncio.create_task(self.audio_loop())

    async def audio_loop(self) -> None:
        try:
            while not self.closed and not self.ws.closed:
                kind, data, cap_ms, flags = await self.audio_q.get()
                self.audio_seq += 1
                pkt = HDR.pack(kind, flags, self.audio_seq & 0xFFFFFFFF, cap_ms) + data
                # Opus 패킷(약 170B)은 데이터그램 하나에 들어간다. PCM(1.9KB)은 너무 커서 WebSocket으로.
                await self.send_media(pkt, datagram=(kind == KIND_OPUS))
        except (ConnectionResetError, asyncio.CancelledError):
            pass
        except Exception:
            log.exception("소리 송출 오류")

    # --- 영상 ---
    async def start_stream(self, m: dict) -> None:
        settings = StreamSettings(
            monitor=int(m.get("monitor", -1)),
            fps=int(m.get("fps", 60)),
            bitrate_mbps=float(m.get("bitrate", 20)),
            scale=float(m.get("scale", 1.0)),
            codec=str(m.get("codec", "h264")),
        )
        self.codec = settings.clamp().codec
        self.set_audio(str(m.get("audio", "off")))
        if self.pipe is None:
            loop = asyncio.get_running_loop()
            self.pipe = await loop.run_in_executor(self.exec, Pipeline, settings, self.server.encoders)
            await self.send_json({"t": "monitors", "list": [mon.to_json() for mon in self.pipe.monitors]})
            q: asyncio.Queue = asyncio.Queue()
            self.video_task = asyncio.create_task(self.video_sender(q))
            self.producer = loop.run_in_executor(self.exec, self._produce, loop, q)
        else:
            self.pipe.update(**settings.__dict__)

    # 영상은 '캡처/인코딩 스레드(생산자) → 큐 → 전송 작업(소비자)'로 나눈다.
    # 전송이 잠깐 밀려도 캡처 박자가 흔들리지 않게 하기 위해서다.
    def _produce(self, loop: asyncio.AbstractEventLoop, q: asyncio.Queue) -> None:
        pipe = self.pipe
        codec = pipe.settings.codec
        last_stat = time.perf_counter()
        stalls, waiting = 0, False
        while not self.closed:
            # 뷰어가 아직 못 받은 프레임이 많으면(네트워크가 느림) 새로 만들지 않고 기다린다.
            if self.produced - self.acked >= MAX_INFLIGHT:
                if not waiting:
                    stalls += 1
                    waiting = True
                self.ack_flag.clear()
                if self.produced - self.acked >= MAX_INFLIGHT:
                    self.ack_flag.wait(0.05)
                continue
            waiting = False
            try:
                res = pipe.step()
            except Exception:
                log.exception("캡처/인코딩 오류")
                time.sleep(0.5)
                continue

            items: list[tuple[str, object]] = []
            now = time.perf_counter()
            if res is not None and res.packets:
                # 진단: 캡처 시각 → 전송 큐에 넣기 직전 (인코딩 + 이 스레드가 멈춘 시간 포함)
                self.diag_p.note(now * 1000.0 - res.capture_ms, res.capture_ms)
            if now - last_stat >= 1.0:
                items.append(("json", self._hstat(pipe, now - last_stat, stalls)))
                last_stat, stalls = now, 0
            if res is not None:
                if res.info:
                    codec = res.info["codec"]
                    items.append(("json", res.info))
                if res.cursor:
                    x, y, vis = res.cursor
                    items.append(("json", {"t": "cur", "x": x, "y": y, "v": vis}))
                kind = KIND[codec]
                for data, key in res.packets:
                    self.produced += 1
                    hdr = HDR.pack(kind, 1 if key else 0, self.produced & 0xFFFFFFFF, res.capture_ms)
                    items.append(("bin", hdr + data))
            if items:
                try:
                    loop.call_soon_threadsafe(q.put_nowait, (time.perf_counter(), items))
                except RuntimeError:  # 이벤트 루프 종료
                    break

    async def video_sender(self, q: asyncio.Queue) -> None:
        try:
            while not self.closed and not self.ws.closed:
                t_enq, items = await q.get()
                for typ, payload in items:
                    if typ == "bin":
                        t0 = time.perf_counter()
                        await self.send_media(payload)
                        t1 = time.perf_counter()
                        self._note_send(t0 - t_enq, t1 - t0)
                    else:
                        await self.send_json(payload)
        except (ConnectionResetError, asyncio.CancelledError):
            pass
        except Exception:
            log.exception("영상 전송 오류")
            if not self.ws.closed:
                await self.ws.close()

    # --- 입력/제어 메시지 ---
    async def handle(self, m: dict) -> None:
        t = m.get("t")
        inp = self.inp
        if t == "ack":
            self.acked = max(self.acked, int(m.get("s", 0)))
            self.ack_flag.set()
        elif t == "mm":
            if self.pipe:
                inp.move_abs(self.pipe.monitor.rect, float(m["x"]), float(m["y"]))
        elif t == "mr":
            inp.move_rel(int(m["dx"]), int(m["dy"]))
        elif t == "md":
            inp.button(int(m["b"]), True)
        elif t == "mu":
            inp.button(int(m["b"]), False)
        elif t == "wh":
            inp.wheel(int(m.get("dx", 0)), int(m.get("dy", 0)))
        elif t == "kd":
            inp.key(str(m["c"]), True)
        elif t == "ku":
            inp.key(str(m["c"]), False)
        elif t == "combo":
            inp.combo([str(c) for c in m.get("keys", [])][:6])
        elif t == "type":
            inp.type_text(str(m.get("text", ""))[:10000])
        elif t == "rel":
            inp.release_all()
        elif t == "ping":
            await self.send_json({"t": "pong", "c": m.get("c"), "h": time.perf_counter() * 1000.0})
        elif t == "kf":
            if self.pipe:
                self.pipe.request_key()
        elif t == "wt_off":  # 뷰어가 UDP를 끔 → 바로 WebSocket으로 전환
            if self.wt is not None:
                self.wt.close()
        elif t == "bench":
            if not self.bench_running:
                asyncio.create_task(self.run_bench())
        elif t == "start":
            await self.start_stream(m)
        elif t == "clip":
            text = str(m.get("text", ""))
            self.server.last_clip = text
            await self.server.clipboard.set_text(asyncio.get_running_loop(), text)

    async def run(self) -> None:
        async for msg in self.ws:
            if msg.type == WSMsgType.TEXT:
                try:
                    m = json.loads(msg.data)
                    await self.handle(m)
                except (ValueError, KeyError, TypeError) as e:
                    log.debug("잘못된 메시지 무시: %s", e)
            elif msg.type == WSMsgType.ERROR:
                break

    async def stop(self) -> None:
        if self.closed:
            return
        self.closed = True
        self.inp.release_all()
        self.server.tickets.pop(self.wt_ticket, None)
        if self.wt is not None:
            self.wt.close()
        if self.audio:
            self.audio.stop()
            self.audio = None
        for task in (self.video_task, self.audio_task):
            if task:
                task.cancel()
                try:
                    await task
                except (asyncio.CancelledError, Exception):
                    pass
        if self.pipe:
            # 단일 작업 스레드라서, 생산자 루프가 closed를 보고 끝난 뒤에 close가 실행된다.
            await asyncio.get_running_loop().run_in_executor(self.exec, self.pipe.close)
        self.exec.shutdown(wait=False)
        if not self.ws.closed:
            await self.ws.close()


class RemoteServer:
    def __init__(self, cfg: dict, bind: str = "0.0.0.0", port: int = 8443, udp: bool = True) -> None:
        self.cfg = cfg
        self.bind, self.port, self.udp = bind, port, udp
        self.auth = Auth(cfg)
        self.clipboard = Clipboard()
        self.last_clip: str | None = None
        self.active: Session | None = None
        self.session_lock = asyncio.Lock()
        self.encoders = probe_encoders()  # {"h264": [...], "hevc": [...], "av1": [...]}
        self.tickets: dict[str, Session] = {}  # WebTransport 접속 티켓 → 세션
        self.quic = None
        self.wt_hash: str | None = None
        self.app = web.Application(middlewares=[self.no_cache])
        self.app.router.add_get("/", self.index)
        self.app.router.add_get("/ws", self.websocket)
        self.app.router.add_static("/static/", WEB_DIR)
        self.app.on_startup.append(self.on_startup)
        self.app.on_shutdown.append(self.on_shutdown)

    @web.middleware
    async def no_cache(self, request, handler):
        resp = await handler(request)
        resp.headers["Cache-Control"] = "no-store"
        return resp

    async def index(self, request: web.Request) -> web.FileResponse:
        return web.FileResponse(WEB_DIR / "index.html")

    async def on_startup(self, app) -> None:
        app["clip_task"] = asyncio.create_task(self.watch_clipboard())
        diag.install_gc_meter()
        app["lag_stop"] = diag.start_lag_monitor(asyncio.get_running_loop())
        if self.udp and start_quic is not None:
            # 같은 포트 번호의 UDP로 WebTransport(QUIC)를 연다 (TCP 8443 = HTTPS, UDP 8443 = QUIC)
            self.quic, self.wt_hash = await start_quic(self, self.bind, self.port)
            if self.quic:
                log.info("UDP(WebTransport) 대기 중: udp/%d", self.port)

    async def on_shutdown(self, app) -> None:
        app["clip_task"].cancel()
        app["lag_stop"].set()
        if self.active:
            await self.active.stop()
        if self.quic:
            self.quic.close()

    def claim(self, ticket: str) -> Session | None:
        """WebTransport 접속 요청의 티켓 확인 → 해당 세션 (인증은 WebSocket에서 이미 끝난 상태)."""
        sess = self.tickets.get(ticket) if ticket else None
        return sess if sess is not None and not sess.closed else None

    async def watch_clipboard(self) -> None:
        """호스트 클립보드가 바뀌면 접속 중인 뷰어로 보낸다."""
        loop = asyncio.get_running_loop()
        seq = self.clipboard.sequence()
        while True:
            await asyncio.sleep(0.5)
            try:
                cur = self.clipboard.sequence()
                if cur == seq:
                    continue
                seq = cur
                sess = self.active
                if not sess or self.clipboard.changed_by_us(cur):
                    continue
                text = await self.clipboard.get_text(loop)
                if text and text != self.last_clip:
                    self.last_clip = text
                    await sess.send_json({"t": "clip", "text": text})
            except Exception as e:
                log.debug("클립보드 감시 오류: %s", e)

    async def websocket(self, request: web.Request) -> web.WebSocketResponse:
        # 영상은 이미 압축돼 있으므로 WebSocket 압축(permessage-deflate)은 끈다.
        ws = web.WebSocketResponse(compress=False, heartbeat=15, max_msg_size=4 * 1024 * 1024)
        await ws.prepare(request)
        ip = request.remote or "?"

        try:
            first = await asyncio.wait_for(ws.receive(), 15)
            m = json.loads(first.data) if first.type == WSMsgType.TEXT else {}
        except (TimeoutError, ValueError):
            await ws.close()
            return ws
        if m.get("t") != "auth":
            await ws.close()
            return ws
        if self.auth.locked(ip):
            await ws.send_str(json.dumps({"t": "auth_fail", "reason": "locked"}))
            await ws.close()
            return ws
        token = await self.auth.login(ip, m.get("pw"), m.get("token"))
        if not token:
            await ws.send_str(json.dumps({"t": "auth_fail", "reason": "bad"}))
            await ws.close()
            return ws

        sess = Session(self, ws, ip)
        async with self.session_lock:
            old, self.active = self.active, sess
            if old:
                log.info("새 접속(%s) — 기존 접속(%s) 종료", ip, old.ip)
                try:
                    await asyncio.wait_for(old.send_json({"t": "kicked"}), 1.0)
                except Exception:
                    pass
                await old.stop()
        log.info("접속: %s", ip)
        wt = None
        if self.quic is not None:
            self.tickets[sess.wt_ticket] = sess
            wt = {"port": self.port, "hash": self.wt_hash, "ticket": sess.wt_ticket}
        await sess.send_json({
            "t": "auth_ok", "token": token, "host": socket.gethostname(),
            # 코덱별로 이 PC가 인코딩할 수 있는지와, 그게 하드웨어(GPU)인지
            "codecs": {c: {"encoders": names, "hw": any(not is_software(n) for n in names)}
                       for c, names in self.encoders.items()},
            "encoders": self.encoders.get("h264", []),  # 예전 뷰어/측정 도구 호환
            "audio": AUDIO_AVAILABLE,
            "wt": wt,
        })
        try:
            await sess.run()
        finally:
            await sess.stop()
            if self.active is sess:
                self.active = None
            log.info("접속 종료: %s", ip)
        return ws
