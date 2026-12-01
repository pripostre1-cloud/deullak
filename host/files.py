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


# --- 클립보드로 파일 주고받기 ---
CLIP_MAX_BYTES = 2 * 1024**3  # 2GB
CLIP_MAX_FILES = 5000


def expand_clip(paths: list[str]) -> dict:
    """클립보드의 파일·폴더 목록 → 보낼 파일 목록 (폴더는 안의 파일까지, 상대 경로는 '/'로)."""
    items: list[dict] = []
    dirs: list[str] = []
    total = 0
    too_big = False

    def add_file(p: Path, rel: str) -> None:
        nonlocal total, too_big
        try:
            size = p.stat().st_size
        except OSError:
            return
        items.append({"path": str(p), "rel": rel, "size": size})
        total += size
        if total > CLIP_MAX_BYTES or len(items) > CLIP_MAX_FILES:
            too_big = True

    top = []
    for s in paths:
        p = Path(s)
        top.append(p.name)
        if p.is_dir():
            dirs.append(p.name)
            for root, ds, fs in os.walk(p):
                rel_root = Path(root).relative_to(p.parent).as_posix()
                for d in ds:
                    dirs.append(f"{rel_root}/{d}")
                for f in fs:
                    add_file(Path(root) / f, f"{rel_root}/{f}")
                if too_big:
                    break
        elif p.is_file():
            add_file(p, p.name)
        if too_big:
            break
    return {"items": items, "dirs": dirs, "top": top, "total": total, "count": len(items), "too_big": too_big}


def safe_rel(rel: str) -> str:
    """뷰어가 보낸 상대 경로를 안전하게 ('..' 같은 것은 버리고 각 부분을 안전한 이름으로)."""
    parts = [safe_name(x) for x in rel.replace("\\", "/").split("/") if x not in ("", ".", "..")]
    return "/".join(parts)


def new_clip_root(base: Path) -> Path:
    """클립보드 파일용 새 폴더. 오래된 것은 최근 3개만 남기고 지운다."""
    import shutil
    import time

    base.mkdir(parents=True, exist_ok=True)
    old = sorted((d for d in base.iterdir() if d.is_dir()), key=lambda d: d.name)
    for d in old[:-3]:
        shutil.rmtree(d, ignore_errors=True)
    root = base / time.strftime("%Y%m%d-%H%M%S")
    i = 1
    while root.exists():
        root = base / (time.strftime("%Y%m%d-%H%M%S") + f"-{i}")
        i += 1
    root.mkdir()
    return root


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
