"""네이티브 뷰어 시작: python -m native [주소] [--setup]  (exe: RemoteNative.exe)"""
from __future__ import annotations

import argparse
import logging
import sys


def main(argv: list[str] | None = None) -> int:
    from host.winput import set_dpi_awareness

    set_dpi_awareness()  # 창과 입력 대화상자가 흐리지 않게 (실제 픽셀 기준)
    from . import login

    ap = argparse.ArgumentParser(prog="RemoteNative", description="원격 데스크톱 네이티브 뷰어")
    ap.add_argument("url", nargs="?", help="호스트 주소 (예: https://192.168.0.10:8443)")
    ap.add_argument("--setup", action="store_true", help="주소와 비밀번호 다시 입력")
    ap.add_argument("--check", action="store_true", help="실행에 필요한 것만 확인하고 끝냄 (로그에 기록)")
    args = ap.parse_args(argv)

    login.BASE.mkdir(parents=True, exist_ok=True)
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)-5s %(name)s: %(message)s",
                        handlers=[logging.FileHandler(login.LOGFILE, encoding="utf-8", mode="w")])
    if args.check:
        return _check()
    cfg = login.load_config()
    url = login.normalize_url(args.url) if args.url else cfg.get("url", "")
    pw = None
    if args.setup or not url or not cfg.get("token") or url != cfg.get("url"):
        got = login.ask_login(url)
        if not got:
            return 0
        url, pw = got
    if url != cfg.get("url"):
        cfg["url"], cfg["token"] = url, ""
        login.save_config(cfg)
    try:
        ssl = login.tls_for(url, cfg)
    except OSError as e:
        login.message(f"호스트에 연결할 수 없습니다.\n{url}\n\n{e}\n\n호스트가 켜져 있는지, 주소가 맞는지 확인하세요.", True)
        return 1
    if ssl is None:
        return 0
    creds = {"pw": pw} if pw else {"token": cfg["token"]}
    from .app import Viewer

    try:
        Viewer(cfg, url, ssl).run(creds)
    except Exception as e:
        logging.getLogger("native").exception("뷰어 오류")
        login.message(f"뷰어 오류: {e}\n\n자세한 내용: {login.LOGFILE}", True)
        return 1
    finally:
        login.save_config(cfg)
    return 0


def _check() -> int:
    """묶은 exe에 필요한 것이 다 들어 있는지 (SDL, 글꼴, GPU 디코딩, Opus)."""
    import warnings

    warnings.filterwarnings("ignore")
    import av
    import sdl2 as S
    import sdl2.sdlttf as TTF
    from av.codec.hwaccel import hwdevices_available

    from .app import FONT
    from .keys import SDL_TO_CODE

    log = logging.getLogger("native.check")
    ok = S.SDL_Init(S.SDL_INIT_VIDEO | S.SDL_INIT_AUDIO) == 0
    ttf = TTF.TTF_Init() == 0
    font = bool(TTF.TTF_OpenFont(FONT.encode(), 14))
    opus = "libopus" in av.codecs_available or "opus" in av.codecs_available
    log.info("확인: SDL=%s 글꼴=%s/%s GPU 디코딩=%s Opus=%s 키 표=%d", ok, ttf, font,
             "d3d11va" in hwdevices_available(), opus, len(SDL_TO_CODE))
    S.SDL_Quit()
    return 0 if ok and ttf and opus else 1


if __name__ == "__main__":
    sys.exit(main())
