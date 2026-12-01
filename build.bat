@echo off
rem Build dist\RemoteHost\RemoteHost.exe (no Python needed on the target PC).
rem Keep this file ASCII-only with CRLF line endings.
setlocal
cd /d "%~dp0"
if not exist ".venv\Scripts\python.exe" (
  echo Run start.bat once first to create the virtual environment.
  pause
  exit /b 1
)
".venv\Scripts\python.exe" -m pip install -q -r requirements.txt pyinstaller
if errorlevel 1 goto err

".venv\Scripts\pyinstaller.exe" --noconfirm --clean --onedir --console --name RemoteHost ^
  --add-data "web;web" ^
  --collect-all av --collect-all aioquic --collect-all soundcard --collect-submodules dxcam ^
  --collect-submodules comtypes --hidden-import host.system --hidden-import host.quic --hidden-import host.cliphelper ^
  remote_host.py
if errorlevel 1 goto err

rem Helper files next to the exe
copy /y README.md dist\RemoteHost\ >nul
copy /y system-mode.ps1 dist\RemoteHost\ >nul
copy /y system-mode-install.bat dist\RemoteHost\ >nul
copy /y system-mode-uninstall.bat dist\RemoteHost\ >nul
copy /y system-mode-restart.bat dist\RemoteHost\ >nul
> dist\RemoteHost\start.bat (
  echo @echo off
  echo cd /d "%%~dp0"
  echo "%%~dp0RemoteHost.exe" %%*
  echo pause
)
> dist\RemoteHost\set-password.bat (
  echo @echo off
  echo "%%~dp0RemoteHost.exe" --set-password
  echo pause
)
echo.
echo Done: dist\RemoteHost\RemoteHost.exe  (copy the whole dist\RemoteHost folder to another PC)
pause
exit /b 0

:err
echo Build failed.
pause
exit /b 1
