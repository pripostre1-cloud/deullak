"""exe로 묶을 때의 시작점 (build-native.bat → PyInstaller). 평소에는 python -m native."""
import sys

from native.__main__ import main

if __name__ == "__main__":
    sys.exit(main())
