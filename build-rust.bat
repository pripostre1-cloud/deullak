@echo off
rem Build dist\Remote.exe - the integrated remote program (Rust workspace in rust\).
rem Right now it is the viewer (GPU decoding + Direct3D 11); hosting and the main window are being added.
rem Needs Rust (rustup) and Visual Studio Build Tools (C++). Keep this file ASCII-only with CRLF line endings.
setlocal
cd /d "%~dp0rust"
where cargo >nul 2>nul || set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
where cargo >nul 2>nul || (
  echo Rust is not installed. Install it with: winget install Rustlang.Rustup
  pause
  exit /b 1
)
cargo build --release
if errorlevel 1 goto err
if not exist "..\dist" mkdir "..\dist"
copy /y "target\release\Remote.exe" "..\dist\Remote.exe" >nul
if errorlevel 1 goto err
echo.
echo Done: dist\Remote.exe
pause
exit /b 0

:err
echo Build failed.
pause
exit /b 1
