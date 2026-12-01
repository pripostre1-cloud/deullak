"""클립보드 파일 목록을 로그인한 사용자 권한으로 대신 읽고 쓰는 작은 도우미.

시스템 모드 호스트는 SYSTEM 권한이라 탐색기와 파일 목록(CF_HDROP)을 주고받지 못한다:
- SYSTEM이 넣은 파일 목록은 탐색기에서 '붙여넣기'가 나오지 않고,
- 탐색기가 복사한 파일 목록(필요할 때 만들어 주는 방식)은 SYSTEM이 달라고 해도 받지 못한다.
그래서 호스트가 이 도우미를 사용자 권한으로 잠깐 띄워서 대신 한다 (글자는 SYSTEM으로도 된다).

사용: python -m host.cliphelper get|set <json 파일>
  set: json 파일 = 경로 목록 → 클립보드에 '복사'로 넣음
  get: 클립보드의 파일 목록을 읽음
  결과는 <json 파일>.out 에 {"ok": ...} 또는 {"paths": [...] | null}
"""
from __future__ import annotations

import json
import sys

from .clipboard import Clipboard


def run(op: str, path: str) -> None:
    cb = Clipboard(local=True)
    if op == "set":
        with open(path, encoding="utf-8") as f:
            paths = json.load(f)
        res = {"ok": cb._set_files(paths)}
    elif op == "get":
        res = {"paths": cb._get_files()}
    else:
        res = {"error": f"모르는 명령: {op}"}
    with open(path + ".out", "w", encoding="utf-8") as f:
        json.dump(res, f, ensure_ascii=False)


if __name__ == "__main__":
    run(sys.argv[1], sys.argv[2])
