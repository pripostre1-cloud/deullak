@echo off
rem Build dist\RemoteViewer.exe - the viewer program for the Windows device you connect FROM.
rem It opens the web viewer in a Chrome/Edge app window and forwards Win, Alt+Tab, etc. to the remote PC.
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

".venv\Scripts\pyinstaller.exe" --noconfirm --clean --onefile --windowed --name RemoteViewer ^
  --exclude-module numpy --exclude-module av --exclude-module dxcam ^
  remote_viewer.py
if errorlevel 1 goto err

echo.
echo Done: dist\RemoteViewer.exe  (copy this one file to the device you connect from)
pause
exit /b 0

:err
echo Build failed.
pause
exit /b 1
