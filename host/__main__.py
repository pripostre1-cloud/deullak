"""실행: python -m host  (자세한 옵션은 --help)"""
from __future__ import annotations

import argparse
import getpass
import logging
import ssl
import sys

from .winput import set_dpi_awareness

set_dpi_awareness()  # 반드시 다른 Windows API 호출보다 먼저

from aiohttp import web  # noqa: E402

from . import config  # noqa: E402


def ask_password(prompt: str) -> str:
    """입력한 글자 수만큼 * 를 보여 주는 비밀번호 입력 (Windows 콘솔).

    Backspace = 한 글자 지우기, Esc = 모두 지우기, Enter = 완료, Ctrl+C = 취소.
    콘솔이 아닐 때(입력을 파이프로 넘길 때 등)는 일반 getpass를 쓴다.
    """
    try:
        import msvcrt
    except ImportError:
        return getpass.getpass(prompt)
    if not sys.stdin.isatty():
        return getpass.getpass(prompt)

    out = sys.stdout
    out.write(prompt)
    out.flush()
    chars: list[str] = []
    while True:
        ch = msvcrt.getwch()
        if ch in ("\r", "\n"):
            out.write("\n")
            out.flush()
            return "".join(chars)
        if ch == "\x03":
            out.write("\n")
            raise KeyboardInterrupt
        if ch in ("\x00", "\xe0"):  # 방향키/F키 등: 뒤따르는 코드까지 버린다
            msvcrt.getwch()
            continue
        if ch == "\b":
            if chars:
                chars.pop()
                out.write("\b \b")
        elif ch == "\x1b":
            out.write("\b \b" * len(chars))
            chars.clear()
        elif ch.isprintable():
            chars.append(ch)
            out.write("*")
        out.flush()


def set_password(cfg: dict) -> None:
    print("접속 비밀번호를 새로 정합니다. (입력한 글자 수만큼 * 표시 / Backspace 지우기 / Esc 모두 지우기 / Ctrl+C 취소)")
    while True:
        pw = ask_password("새 비밀번호 (8자 이상): ")
        if len(pw) < 8:
            print(f"  {len(pw)}자를 입력했습니다. 8자 이상으로 정해 주세요.\n")
            continue
        if pw != ask_password("한 번 더 입력: "):
            print("  두 번 입력한 비밀번호가 다릅니다. 처음부터 다시 입력해 주세요.\n")
            continue
        break
    cfg["password_hash"] = config.hash_password(pw)
    config.save_config(cfg)
    print(f"비밀번호({len(pw)}자)를 저장했습니다. 호스트를 다시 실행하면 적용됩니다.")


def main() -> None:
    if len(sys.argv) >= 4 and sys.argv[1] == "--clip-helper":
        # exe로 묶였을 때의 클립보드 도우미 (시스템 모드 호스트가 사용자 권한으로 띄운다, host/cliphelper.py)
        from .cliphelper import run

        run(sys.argv[2], sys.argv[3])
        return
    ap = argparse.ArgumentParser(prog="python -m host", description="개인용 원격 데스크톱 호스트")
    ap.add_argument("--port", type=int, help="포트 (기본 8443)")
    ap.add_argument("--bind", help="바인드 주소 (기본 0.0.0.0 = 모든 네트워크)")
    ap.add_argument("--no-tls", action="store_true",
                    help="HTTPS 끄기 (localhost에서 테스트하거나 tailscale serve 뒤에 둘 때)")
    ap.add_argument("--set-password", action="store_true", help="접속 비밀번호 변경 후 종료")
    ap.add_argument("--data-dir", help="설정/인증서 폴더 (기본: ./data)")
    ap.add_argument("--no-udp", action="store_true", help="UDP(WebTransport) 끄고 TCP(WebSocket)만 사용")
    ap.add_argument("--debug", action="store_true", help="자세한 로그")
    # 시스템 모드(부팅 시 자동 시작) 내부용 — system-mode.ps1이 작업 스케줄러에 등록한다
    ap.add_argument("--supervisor", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--agent", action="store_true", help=argparse.SUPPRESS)
    args = ap.parse_args()
    if args.data_dir:
        config.set_data_dir(args.data_dir)

    background = args.supervisor or args.agent
    handlers: list[logging.Handler] = [logging.StreamHandler()]
    if background:  # 창 없이 도는 모드: data 폴더의 로그 파일로
        from logging.handlers import RotatingFileHandler

        config.DATA_DIR.mkdir(parents=True, exist_ok=True)
        name = "system.log" if args.supervisor else "agent.log"
        handlers = [RotatingFileHandler(config.DATA_DIR / name, maxBytes=1_000_000, backupCount=3, encoding="utf-8")]
    logging.basicConfig(
        level=logging.DEBUG if args.debug else logging.INFO,
        format="%(asctime)s %(levelname)-5s %(name)s: %(message)s",
        datefmt="%m-%d %H:%M:%S" if background else "%H:%M:%S",
        handlers=handlers,
    )
    logging.getLogger("aiohttp.access").setLevel(logging.WARNING)

    cfg = config.load_config()

    if args.set_password:
        try:
            set_password(cfg)
        except KeyboardInterrupt:
            print("취소했습니다. 비밀번호는 바뀌지 않았습니다.")
        return

    if background and not cfg.get("password_hash"):
        # 창이 없어서 새 비밀번호를 보여 줄 수 없다 → 먼저 start.bat이나 set-password.bat으로 정해야 한다
        logging.getLogger("remote").error("접속 비밀번호가 없습니다. set-password.bat으로 먼저 정하세요.")
        sys.exit(2)

    if args.supervisor:
        from .system import supervise

        extra = []
        for flag in ("port", "bind"):
            if getattr(args, flag):
                extra += [f"--{flag}", str(getattr(args, flag))]
        if args.no_tls:
            extra.append("--no-tls")
        if args.no_udp:
            extra.append("--no-udp")
        supervise(extra)
        return

    first_run = not cfg.get("password_hash")
    if first_run:
        pw = config.generate_password()
        cfg["password_hash"] = config.hash_password(pw)
        config.save_config(cfg)
        print("\n" + "=" * 56)
        print("  처음 실행이라 접속 비밀번호를 새로 만들었습니다.")
        print(f"\n      비밀번호:  {pw}\n")
        print("  이 화면에만 한 번 표시되니 적어 두세요.")
        print("  바꾸려면 set-password.bat 을 더블클릭하세요.")
        print("=" * 56 + "\n")

    port = args.port or cfg["port"]
    bind = args.bind or cfg["bind"]
    use_tls = cfg["tls"] and not args.no_tls

    ssl_ctx = None
    if use_tls:
        cert, key = config.ensure_cert()
        ssl_ctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
        ssl_ctx.load_cert_chain(cert, key)

    from .server import RemoteServer

    print("인코더 확인 중…")
    server = RemoteServer(cfg, bind=bind, port=port, udp=not args.no_udp)
    scheme = "https" if use_tls else "http"
    print("원격 데스크톱 호스트 실행 중. 다른 기기의 브라우저에서 접속하세요:")
    print(f"  이 PC:     {scheme}://localhost:{port}")
    if bind in ("0.0.0.0", "::"):
        for ip in config.local_ipv4s():
            print(f"  네트워크:  {scheme}://{ip}:{port}")
    labels = {"h264": "H.264", "hevc": "H.265", "av1": "AV1"}
    for codec, names in server.encoders.items():
        print(f"  {labels[codec]:6s} 인코더: {', '.join(names) or '없음'}")
    print(f"  전송: TCP {port} (WebSocket)" + ("" if args.no_udp else f" + UDP {port} (WebTransport)"))
    if use_tls:
        print("  * 자체 서명 인증서라서 처음 접속할 때 브라우저 경고가 뜹니다 → '고급' → '계속'.")
    if not first_run:
        # 비밀번호는 해시로만 저장하므로 다시 보여줄 수 없다.
        print("  * 비밀번호는 처음 실행할 때 정한 것 그대로입니다. 잊었으면 set-password.bat 으로 새로 정하세요.")
    print("종료: Ctrl+C\n")
    if args.agent:
        logging.getLogger("remote").info("시스템 모드 호스트 시작: %s:%d (%s)", bind, port, scheme)
    web.run_app(server.app, host=bind, port=port, ssl_context=ssl_ctx, print=None, access_log=None)


if __name__ == "__main__":
    main()
