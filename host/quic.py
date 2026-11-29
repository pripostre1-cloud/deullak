"""WebTransport (HTTP/3 over QUIC = UDP) 미디어 전송.

WebSocket(TCP)은 패킷 하나가 유실되면 재전송될 때까지 뒤 데이터가 전부 멈춘다(헤드 오브 라인 블로킹).
여기서는 영상 프레임마다 QUIC 단방향 스트림을 하나씩 열어서 보내므로, 한 프레임이 늦어도
다음 프레임은 막히지 않는다. 소리(Opus)는 QUIC 데이터그램으로 보낸다(유실돼도 재전송 없음).

인증·입력·제어 메시지는 계속 WebSocket으로 주고받고, 영상/소리만 이쪽으로 보낸다.
브라우저는 인증서 해시(serverCertificateHashes)로 자체 서명 인증서를 믿는다.
이 방식은 ECDSA 인증서 + 유효기간 14일 이하여야 해서, 별도의 단기 인증서를 만든다.
"""
from __future__ import annotations

import base64
import ctypes
import datetime as dt
import hashlib
import logging
import sys
from urllib.parse import parse_qs, urlparse

from aioquic.asyncio import QuicConnectionProtocol, serve
from aioquic.h3.connection import H3_ALPN, H3Connection
from aioquic.h3.events import DataReceived, DatagramReceived, HeadersReceived
from aioquic.quic.configuration import QuicConfiguration
from aioquic.quic.events import ConnectionTerminated, ProtocolNegotiated, StreamReset

from . import config

log = logging.getLogger("remote.quic")

# aioquic의 패킷 페이싱 끄기: 프레임(수십 패킷)을 나눠 보내려고 타이머를 거는데, Windows asyncio 타이머는
# 해상도가 1ms 이상이라 프레임마다 수 ms가 늘어난다. LAN/VPN의 짧은 프레임 버스트는 그냥 한 번에 보낸다.
from aioquic.quic import recovery as _recovery  # noqa: E402

_recovery.QuicPacketPacer.next_send_time = lambda self, now: None

ACK = 0x41  # 'A' — 뷰어가 데이터그램으로 보내는 영상 수신 확인: [0x41][seq u32 LE]


def ensure_wt_cert() -> tuple[str, str, str]:
    """WebTransport용 단기 인증서 (유효 13일). 이틀 안에 만료되면 새로 만든다.

    반환: (인증서 경로, 키 경로, SHA-256 해시 base64)
    """
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    cert_path = config.DATA_DIR / "wt_cert.pem"
    key_path = config.DATA_DIR / "wt_key.pem"
    now = dt.datetime.now(dt.timezone.utc)
    cert = None
    if cert_path.exists() and key_path.exists():
        try:
            cert = x509.load_pem_x509_certificate(cert_path.read_bytes())
            if cert.not_valid_after_utc - now < dt.timedelta(days=2):
                cert = None
        except Exception:
            cert = None
    if cert is None:
        config.DATA_DIR.mkdir(parents=True, exist_ok=True)
        key = ec.generate_private_key(ec.SECP256R1())
        name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "remote-desktop-webtransport")])
        cert = (
            x509.CertificateBuilder()
            .subject_name(name)
            .issuer_name(name)
            .public_key(key.public_key())
            .serial_number(x509.random_serial_number())
            .not_valid_before(now - dt.timedelta(hours=1))
            .not_valid_after(now + dt.timedelta(days=13))
            .add_extension(x509.SubjectAlternativeName([x509.DNSName("localhost")]), critical=False)
            .sign(key, hashes.SHA256())
        )
        key_path.write_bytes(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                               serialization.NoEncryption()))
        cert_path.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    der = cert.public_bytes(serialization.Encoding.DER)
    return str(cert_path), str(key_path), base64.b64encode(hashlib.sha256(der).digest()).decode()


class WTProtocol(QuicConnectionProtocol):
    """QUIC 연결 하나 = 뷰어 하나의 WebTransport 세션."""

    def __init__(self, *args, owner, **kwargs) -> None:
        super().__init__(*args, **kwargs)
        self.owner = owner  # claim(ticket) -> Session | None
        self.h3: H3Connection | None = None
        self.session_id: int | None = None
        self.sink = None  # 연결된 Session
        self.alive = True

    def quic_event_received(self, event) -> None:
        if isinstance(event, ProtocolNegotiated):
            self.h3 = H3Connection(self._quic, enable_webtransport=True)
        elif isinstance(event, ConnectionTerminated):
            self.alive = False
            self._detach()
        elif isinstance(event, StreamReset) and event.stream_id == self.session_id:
            self.close()  # 뷰어가 WebTransport 세션을 끊음
            return
        if self.h3 is not None:
            for ev in self.h3.handle_event(event):
                self._h3_event(ev)

    def _h3_event(self, ev) -> None:
        if isinstance(ev, HeadersReceived):
            h = dict(ev.headers)
            if h.get(b":method") == b"CONNECT" and h.get(b":protocol") == b"webtransport":
                query = parse_qs(urlparse(h.get(b":path", b"/").decode("latin-1")).query)
                sess = self.owner.claim(query.get("t", [""])[0])
                if sess is None:
                    self.h3.send_headers(ev.stream_id, [(b":status", b"403")], end_stream=True)
                    self.transmit()
                    return
                self.h3.send_headers(ev.stream_id, [(b":status", b"200"),
                                                    (b"sec-webtransport-http3-draft", b"draft02")])
                self.transmit()
                self.session_id = ev.stream_id
                self.sink = sess
                sess.attach_wt(self)
            else:
                self.h3.send_headers(ev.stream_id, [(b":status", b"404")], end_stream=True)
                self.transmit()
        elif isinstance(ev, DatagramReceived):
            if self.sink is not None:
                self.sink.on_wt_datagram(ev.data)
        elif isinstance(ev, DataReceived) and ev.stream_id == self.session_id and ev.stream_ended:
            # 세션 스트림이 닫힘 = 뷰어가 wt.close() 함 → 바로 정리 (안 그러면 20초 동안 허공에 보낸다)
            self.close()

    # --- 보내기 (이벤트 루프 스레드에서만 호출) ---
    def send_frame(self, data: bytes) -> None:
        sid = self.h3.create_webtransport_stream(self.session_id, is_unidirectional=True)
        self._quic.send_stream_data(sid, data, end_stream=True)
        self.transmit()

    def send_datagram(self, data: bytes) -> None:
        self.h3.send_datagram(self.session_id, data)
        self.transmit()

    def close(self) -> None:
        if self.alive:
            self.alive = False
            self._quic.close()
            self.transmit()
        self._detach()

    def _detach(self) -> None:
        if self.sink is not None:
            sink, self.sink = self.sink, None
            sink.detach_wt(self)


def _disable_udp_connreset(transport) -> None:
    """Windows: 닫힌 포트로 보낸 UDP에 ICMP 오류가 돌아오면 다음 recvfrom이 WSAECONNRESET을 낸다.
    asyncio(Proactor)는 이 오류를 받으면 UDP 수신을 다시 예약하지 않아서 서버가 영영 아무것도 못 받게 된다.
    소켓에서 이 동작(SIO_UDP_CONNRESET)을 끈다."""
    if sys.platform != "win32" or transport is None:
        return
    from ctypes import wintypes

    sio_udp_connreset = 0x9800000C
    ws2 = ctypes.WinDLL("ws2_32")
    ws2.WSAIoctl.argtypes = [ctypes.c_size_t, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD,
                             ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD),
                             ctypes.c_void_p, ctypes.c_void_p]
    ws2.WSAIoctl.restype = ctypes.c_int
    sock = transport.get_extra_info("socket")
    flag = wintypes.BOOL(False)
    returned = wintypes.DWORD(0)
    if ws2.WSAIoctl(sock.fileno(), sio_udp_connreset, ctypes.byref(flag), ctypes.sizeof(flag),
                    None, 0, ctypes.byref(returned), None, None) != 0:
        log.warning("SIO_UDP_CONNRESET 설정 실패 (오류 %d)", ws2.WSAGetLastError())


async def start_quic(owner, host: str, port: int):
    """WebTransport 서버 시작. 반환: (서버, 인증서 해시) — 실패하면 (None, None)."""
    try:
        cert, key, digest = ensure_wt_cert()
        cfg = QuicConfiguration(alpn_protocols=H3_ALPN, is_client=False,
                                max_datagram_frame_size=65536, idle_timeout=20.0)
        cfg.max_data = 16 * 1024 * 1024
        cfg.max_stream_data = 4 * 1024 * 1024
        cfg.load_cert_chain(cert, key)
        server = await serve(host, port, configuration=cfg,
                             create_protocol=lambda *a, **kw: WTProtocol(*a, owner=owner, **kw))
        _disable_udp_connreset(getattr(server, "_transport", None))
        return server, digest
    except Exception as e:
        log.warning("UDP(WebTransport) 서버를 시작하지 못했습니다 — TCP만 사용: %s", e)
        return None, None
