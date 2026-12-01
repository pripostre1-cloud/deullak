@echo off
rem Build dist\RemoteNative\ (and RemoteNative.zip) - the native viewer for the Windows device you connect FROM.
rem It decodes video on the GPU and draws it with Direct3D 11 (SDL2), without a browser.
rem Keep this file ASCII-only with CRLF line endings.
setlocal
cd /d "%~dp0"
if not exist ".venv\Scripts\python.exe" (
  echo Run start.bat once first to create the virtual environment.
  pause
  exit /b 1
)
".venv\Scripts\python.exe" -m pip install -q -r requirements-native.txt pyinstaller
if errorlevel 1 goto err

".venv\Scripts\pyinstaller.exe" --noconfirm --clean --onedir --windowed --name RemoteNative ^
  --collect-all sdl2dll --collect-submodules sdl2 --collect-all av ^
  --exclude-module dxcam --exclude-module soundcard --exclude-module aioquic --exclude-module comtypes ^
  remote_native.py
if errorlevel 1 goto err

powershell -NoProfile -Command "Compress-Archive -Force -Path 'dist\RemoteNative' -DestinationPath 'dist\RemoteNative.zip'"
if errorlevel 1 goto err

echo.
echo Done: dist\RemoteNative\RemoteNative.exe  (copy dist\RemoteNative.zip to the device you connect from and unzip)
pause
exit /b 0

:err
echo Build failed.
pause
exit /b 1
