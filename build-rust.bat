@echo off
rem Build dist\RemoteDirect.exe - the Rust native viewer for the Windows device you connect FROM.
rem GPU decoding (Media Foundation) and direct Direct3D 11 drawing; one small exe, no Python or browser needed.
rem Needs Rust (rustup) and Visual Studio Build Tools (C++). Keep this file ASCII-only with CRLF line endings.
setlocal
cd /d "%~dp0rust-viewer"
where cargo >nul 2>nul || set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
where cargo >nul 2>nul || (
  echo Rust is not installed. Install it with: winget install Rustlang.Rustup
  pause
  exit /b 1
)
cargo build --release
if errorlevel 1 goto err
if not exist "..\dist" mkdir "..\dist"
copy /y "target\release\RemoteDirect.exe" "..\dist\RemoteDirect.exe" >nul
if errorlevel 1 goto err
echo.
echo Done: dist\RemoteDirect.exe  (copy this one file to the device you connect from)
pause
exit /b 0

:err
echo Build failed.
pause
exit /b 1
