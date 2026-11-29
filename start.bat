@echo off
rem Remote desktop host launcher. Keep this file ASCII-only with CRLF line endings.
setlocal
cd /d "%~dp0"

if exist ".venv\Scripts\python.exe" goto check

echo [setup] Creating virtual environment...
py -3 -m venv .venv 2>nul
if not exist ".venv\Scripts\python.exe" python -m venv .venv
if not exist ".venv\Scripts\python.exe" goto err
".venv\Scripts\python.exe" -m pip install --upgrade pip

:check
rem Install packages again only when requirements.txt changed since the last install.
fc /b requirements.txt ".venv\installed-requirements.txt" >nul 2>&1
if not errorlevel 1 goto run
echo [setup] Installing packages...
".venv\Scripts\python.exe" -m pip install -r requirements.txt
if errorlevel 1 goto err
copy /y requirements.txt ".venv\installed-requirements.txt" >nul

:run
rem SVT-AV1 reads this only at process start: show its errors only, not its config banner.
set SVT_LOG=1
".venv\Scripts\python.exe" -m host %*
echo.
pause
exit /b 0

:err
echo.
echo [setup] Failed. Install Python 3.11 or newer from https://www.python.org and try again.
pause
exit /b 1
