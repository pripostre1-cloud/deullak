"""exe로 묶을 때의 시작점 (build.bat → PyInstaller). 평소에는 start.bat(= python -m host)을 쓴다."""
import multiprocessing

from host.__main__ import main

if __name__ == "__main__":
    multiprocessing.freeze_support()
    main()
