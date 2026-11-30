"""설정 파일, 비밀번호 해시, 자체 서명 TLS 인증서."""
from __future__ import annotations

import base64
import datetime as dt
import hashlib
import hmac
import ipaddress
import json
import secrets
import socket
import sys
from pathlib import Path

if getattr(sys, "frozen", False):  # exe로 묶였을 때: exe가 있는 폴더 (data 폴더도 그 옆에 만든다)
    ROOT = Path(sys.executable).resolve().parent
else:
    ROOT = Path(__file__).resolve().parent.parent
DATA_DIR = ROOT / "data"
CONFIG_PATH = DATA_DIR / "config.json"
CERT_PATH = DATA_DIR / "cert.pem"
KEY_PATH = DATA_DIR / "key.pem"


def set_data_dir(path: str | Path) -> None:
    """설정/인증서 폴더 변경 (여러 설정을 따로 쓰고 싶을 때)."""
    global DATA_DIR, CONFIG_PATH, CERT_PATH, KEY_PATH
    DATA_DIR = Path(path).resolve()
    CONFIG_PATH = DATA_DIR / "config.json"
    CERT_PATH = DATA_DIR / "cert.pem"
    KEY_PATH = DATA_DIR / "key.pem"

DEFAULTS = {
    "bind": "0.0.0.0",
    "port": 8443,
    "tls": True,
    "password_hash": None,
}


def load_config() -> dict:
    cfg = dict(DEFAULTS)
    if CONFIG_PATH.exists():
        cfg.update(json.loads(CONFIG_PATH.read_text(encoding="utf-8")))
    return cfg


def save_config(cfg: dict) -> None:
    DATA_DIR.mkdir(parents=True, exist_ok=True)
    CONFIG_PATH.write_text(json.dumps(cfg, indent=2, ensure_ascii=False), encoding="utf-8")


# --- 비밀번호 (scrypt) ---
_SCRYPT = dict(n=2**14, r=8, p=1, dklen=32)


def hash_password(pw: str) -> str:
    salt = secrets.token_bytes(16)
    dk = hashlib.scrypt(pw.encode("utf-8"), salt=salt, **_SCRYPT)
    return "scrypt$" + base64.b64encode(salt).decode() + "$" + base64.b64encode(dk).decode()


def verify_password(pw: str, stored: str | None) -> bool:
    if not stored or not pw:
        return False
    try:
        _, s, h = stored.split("$")
        salt, expected = base64.b64decode(s), base64.b64decode(h)
    except ValueError:
        return False
    dk = hashlib.scrypt(pw.encode("utf-8"), salt=salt, **_SCRYPT)
    return hmac.compare_digest(dk, expected)


def generate_password() -> str:
    alphabet = "abcdefghjkmnpqrstuvwxyz23456789"  # 헷갈리는 글자(l, 1, o, 0, i) 제외
    raw = "".join(secrets.choice(alphabet) for _ in range(12))
    return "-".join(raw[i : i + 4] for i in range(0, 12, 4))


# --- 네트워크 ---
def local_ipv4s() -> list[str]:
    ips: set[str] = set()
    try:
        for info in socket.getaddrinfo(socket.gethostname(), None, socket.AF_INET):
            ips.add(info[4][0])
    except OSError:
        pass
    try:  # 기본 경로의 IP
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.connect(("10.255.255.255", 1))
            ips.add(s.getsockname()[0])
    except OSError:
        pass
    ips.discard("127.0.0.1")
    return sorted(ips, key=lambda ip: (not ip.startswith("192.168."), ip))


# --- TLS 인증서 ---
def ensure_cert() -> tuple[Path, Path]:
    """자체 서명 인증서가 없거나 만료가 가까우면 새로 만든다."""
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    now = dt.datetime.now(dt.timezone.utc)
    if CERT_PATH.exists() and KEY_PATH.exists():
        try:
            cert = x509.load_pem_x509_certificate(CERT_PATH.read_bytes())
            if cert.not_valid_after_utc - now > dt.timedelta(days=14):
                return CERT_PATH, KEY_PATH
        except Exception:
            pass

    DATA_DIR.mkdir(parents=True, exist_ok=True)
    key = ec.generate_private_key(ec.SECP256R1())
    host = socket.gethostname()
    sans: list[x509.GeneralName] = [x509.DNSName("localhost"), x509.DNSName(host)]
    for ip in ["127.0.0.1", *local_ipv4s()]:
        sans.append(x509.IPAddress(ipaddress.ip_address(ip)))
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, f"Remote Desktop ({host})")])
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - dt.timedelta(days=1))
        .not_valid_after(now + dt.timedelta(days=397))
        .add_extension(x509.SubjectAlternativeName(sans), critical=False)
        .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
        .add_extension(x509.ExtendedKeyUsage([x509.oid.ExtendedKeyUsageOID.SERVER_AUTH]), critical=False)
        .sign(key, hashes.SHA256())
    )
    KEY_PATH.write_bytes(
        key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                          serialization.NoEncryption())
    )
    CERT_PATH.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    return CERT_PATH, KEY_PATH
