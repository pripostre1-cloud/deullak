"""파일 보내기/받기: 폴더 목록, 안전한 파일 이름, 겹치지 않는 저장 경로.

실제 전송은 일반 HTTP로 한다 (브라우저가 진행률·저장을 알아서 처리하고, 큰 파일도 메모리에 다 올리지 않는다).
WebSocket으로 로그인한 세션만 1분짜리 일회용 티켓을 받아서 /dl/<티켓>, /ul/<티켓> 주소를 쓸 수 있다.
"""
from __future__ import annotations

import os
import re
import string
from pathlib import Path

INVALID = re.compile(r'[<>:"/\\|?*\x00-\x1f]')
RESERVED = {"CON", "PRN", "AUX", "NUL", *(f"COM{i}" for i in range(1, 10)), *(f"LPT{i}" for i in range(1, 10))}
MAX_ENTRIES = 2000


def default_dir() -> Path:
    """화면 앞 사용자의 다운로드 폴더 (시스템 모드에서도 SYSTEM 계정 폴더가 아니라 로그인한 사용자 것)."""
    try:
        from .usersession import downloads_dir

        return downloads_dir()
    except Exception:
        d = Path.home() / "Downloads"
        return d if d.is_dir() else Path.home()


def drives() -> list[str]:
    if hasattr(os, "listdrives"):
        return list(os.listdrives())
    return [f"{c}:\\" for c in string.ascii_uppercase if os.path.exists(f"{c}:\\")]


def list_dir(path: str | None) -> dict:
    """폴더 내용. path가 빈 문자열이면 드라이브 목록('내 PC')."""
    if path == "":
        return {"path": "", "parent": None,
                "entries": [{"n": d, "d": True, "s": 0, "m": 0} for d in drives()]}
    p = Path(path) if path else default_dir()
    p = p.resolve()
    if not p.is_dir():
        raise FileNotFoundError(f"폴더가 없습니다: {p}")
    entries = []
    with os.scandir(p) as it:
        for e in it:
            if len(entries) >= MAX_ENTRIES:
                break
            try:
                st = e.stat()
                is_dir = e.is_dir()
            except OSError:
                continue  # 접근할 수 없는 항목은 건너뜀
            entries.append({"n": e.name, "d": is_dir, "s": 0 if is_dir else st.st_size, "m": int(st.st_mtime)})
    entries.sort(key=lambda x: (not x["d"], x["n"].lower()))
    parent = str(p.parent) if p.parent != p else ""  # 드라이브 맨 위면 '내 PC'로
    return {"path": str(p), "parent": parent, "entries": entries}


def safe_name(name: str) -> str:
    """브라우저가 보낸 파일 이름을 Windows에서 안전한 이름으로 (경로 부분 제거, 금지 문자 치환)."""
    name = name.replace("\\", "/").split("/")[-1]
    name = INVALID.sub("_", name).strip().rstrip(".")
    if not name:
        name = "파일"
    stem = name.split(".")[0].upper()
    if stem in RESERVED:
        name = "_" + name
    return name[:200]


def unique_path(folder: Path, name: str) -> Path:
    """같은 이름이 있으면 '이름 (1).확장자'처럼 겹치지 않게."""
    target = folder / name
    if not target.exists():
        return target
    stem, dot, ext = name.rpartition(".")
    if not dot:
        stem, ext = name, ""
    for i in range(1, 10000):
        cand = folder / (f"{stem} ({i}).{ext}" if ext else f"{stem} ({i})")
        if not cand.exists():
            return cand
    raise FileExistsError(name)
