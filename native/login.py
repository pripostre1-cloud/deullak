"""설정 파일, 처음 접속할 때 주소/비밀번호 입력, 인증서 확인.

호스트는 보통 자체 서명 인증서를 쓴다. 브라우저의 '고급 → 계속 진행'처럼 처음 한 번 확인받고,
그 인증서의 지문을 저장해 두었다가 다음부터는 같은 인증서일 때만 접속한다(바뀌면 다시 묻는다).
정식 인증서(예: Tailscale의 ts.net 주소)면 그냥 검증해서 쓴다.
"""
from __future__ import annotations

import ctypes
import hashlib
import json
import os
import socket
import ssl
from pathlib import Path
from urllib.parse import urlparse

BASE = Path(os.environ.get("LOCALAPPDATA") or Path.home()) / "RemoteNative"
CONFIG = BASE / "config.json"
LOGFILE = BASE / "native.log"

DEFAULTS = {
    "url": "", "token": "", "pins": {},
    "fps": 0,  # 0 = 이 기기 화면 주사율
    "bitrate": 20, "codec": "h264", "gpu_decode": True, "vsync": False,
    "syskeys": True, "stats": False, "audio": True, "monitor": -1,
}


def load_config() -> dict:
    cfg = dict(DEFAULTS)
    try:
        cfg.update(json.loads(CONFIG.read_text(encoding="utf-8")))
    except (OSError, ValueError):
        pass
    return cfg


def save_config(cfg: dict) -> None:
    BASE.mkdir(parents=True, exist_ok=True)
    CONFIG.write_text(json.dumps(cfg, ensure_ascii=False, indent=2), encoding="utf-8")


def normalize_url(u: str) -> str:
    u = (u or "").strip()
    if u and "://" not in u:
        u = "https://" + u
    return u.rstrip("/")


def message(text: str, error: bool = False) -> None:
    ctypes.windll.user32.MessageBoxW(None, text, "원격 뷰어 (네이티브)", 0x10 if error else 0x40)


def confirm(text: str) -> bool:
    return ctypes.windll.user32.MessageBoxW(None, text, "원격 뷰어 (네이티브)", 0x4 | 0x30) == 6  # 예/아니요, 경고


def ask_login(url: str, note: str = "") -> tuple[str, str] | None:
    """주소와 비밀번호를 묻는다. 취소하면 None."""
    import tkinter as tk

    result: list = []
    root = tk.Tk()
    root.title("원격 뷰어 (네이티브)")
    root.resizable(False, False)
    pad = {"padx": 12, "pady": 4}
    if note:
        tk.Label(root, text=note, fg="#b00", justify="left").grid(row=0, column=0, columnspan=2, sticky="w", **pad)
    tk.Label(root, text="호스트 주소").grid(row=1, column=0, sticky="w", **pad)
    e_url = tk.Entry(root, width=36)
    e_url.insert(0, url or "https://")
    e_url.grid(row=1, column=1, **pad)
    tk.Label(root, text="비밀번호").grid(row=2, column=0, sticky="w", **pad)
    e_pw = tk.Entry(root, width=36, show="•")
    e_pw.grid(row=2, column=1, **pad)

    def ok(_=None) -> None:
        u, p = normalize_url(e_url.get()), e_pw.get()
        if u and p:
            result.append((u, p))
            root.destroy()

    btns = tk.Frame(root)
    btns.grid(row=3, column=0, columnspan=2, pady=10)
    tk.Button(btns, text="접속", width=10, command=ok).pack(side="left", padx=6)
    tk.Button(btns, text="취소", width=10, command=root.destroy).pack(side="left", padx=6)
    root.bind("<Return>", ok)
    root.bind("<Escape>", lambda _: root.destroy())
    (e_pw if url else e_url).focus_set()
    root.attributes("-topmost", True)
    root.mainloop()
    return result[0] if result else None


def tls_for(url: str, cfg: dict):
    """aiohttp에 넘길 ssl 값. 접속할 수 없으면 OSError, 사용자가 거절하면 None을 돌려준다."""
    import aiohttp

    u = urlparse(url)
    if u.scheme != "https":
        return False  # ws:// (같은 PC 시험용)
    host, port = u.hostname, u.port or 443
    try:  # 정식 인증서면 그대로 검증
        with socket.create_connection((host, port), timeout=5) as s:
            with ssl.create_default_context().wrap_socket(s, server_hostname=host):
                return True
    except ssl.SSLCertVerificationError:
        pass
    ctx = ssl.create_default_context()
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    with socket.create_connection((host, port), timeout=5) as s:
        with ctx.wrap_socket(s, server_hostname=host) as t:
            der = t.getpeercert(binary_form=True)
    fp = hashlib.sha256(der).digest()
    key = f"{host}:{port}"
    pins = cfg.setdefault("pins", {})
    if pins.get(key) != fp.hex():
        short = ":".join(f"{b:02X}" for b in fp[:8])
        if key in pins:
            text = (f"{key}의 인증서가 전과 다릅니다.\n\n호스트를 다시 설치했거나 인증서를 새로 만들었다면 정상입니다. "
                    f"그런 적이 없다면 다른 PC일 수 있으니 접속하지 마세요.\n\n새 인증서 지문: {short}…\n\n계속할까요?")
        else:
            text = (f"{key}는 자체 서명 인증서를 씁니다(호스트가 직접 만든 인증서).\n\n"
                    f"인증서 지문: {short}…\n\n내 호스트가 맞으면 '예'를 누르세요. 다음부터는 이 인증서일 때만 접속합니다.")
        if not confirm(text):
            return None
        pins[key] = fp.hex()
        save_config(cfg)
    return aiohttp.Fingerprint(fp)
