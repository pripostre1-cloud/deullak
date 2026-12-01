@echo off
rem Build dist\Remote.exe (main window + remote screen) and dist\RemoteHost.exe (hosting engine) from the Rust workspace in rust\.
rem Needs Rust (rustup) and Visual Studio Build Tools (C++, includes CMake). Keep this file ASCII-only with CRLF line endings.
rem libopus (sound) is built with CMake, and CMake/MSBuild fail when the build folder path has non-ASCII characters,
rem so the build output goes to %LOCALAPPDATA%\RemoteBuild instead of the project folder.
setlocal
cd /d "%~dp0rust"
where cargo >nul 2>nul || set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
where cargo >nul 2>nul || (
  echo Rust is not installed. Install it with: winget install Rustlang.Rustup
  pause
  exit /b 1
)
where cmake >nul 2>nul || (
  for /f "usebackq delims=" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -property installationPath`) do set "PATH=%%i\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin;%PATH%"
)
if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=%LOCALAPPDATA%\RemoteBuild\target"
cargo build --release
if errorlevel 1 goto err
if not exist "..\dist" mkdir "..\dist"
copy /y "%CARGO_TARGET_DIR%\release\Remote.exe" "..\dist\Remote.exe" >nul
if errorlevel 1 goto err
copy /y "%CARGO_TARGET_DIR%\release\RemoteHost.exe" "..\dist\RemoteHost.exe" >nul
if errorlevel 1 goto err
echo.
echo Done: dist\Remote.exe, dist\RemoteHost.exe
pause
exit /b 0

:err
echo Build failed.
pause
exit /b 1
