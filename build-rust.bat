@echo off
rem Build dist\Deullak.exe (everything: main window, remote screen, hosting) and dist\Deullak-Viewer.exe (connect only,
rem for PCs where Smart App Control blocks the hosting engine) from the Rust workspace in rust\.
rem Needs Rust (rustup) and Visual Studio Build Tools (C++, includes CMake). Keep this file ASCII-only with CRLF line endings.
rem libopus (sound) is built with CMake, and CMake/MSBuild fail when the build folder path has non-ASCII characters,
rem so the build output goes to %LOCALAPPDATA%\RemoteBuild instead of the project folder.
rem Usage: build-rust.bat [nopause]   (nopause: used by build-installer.bat)
setlocal
set "NOPAUSE=%~1"
cd /d "%~dp0rust"
where cargo >nul 2>nul || set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
where cargo >nul 2>nul || (
  echo Rust is not installed. Install it with: winget install Rustlang.Rustup
  if /i not "%NOPAUSE%"=="nopause" pause
  exit /b 1
)
where cmake >nul 2>nul || (
  for /f "usebackq delims=" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -property installationPath`) do set "PATH=%%i\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin;%PATH%"
)
if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=%LOCALAPPDATA%\RemoteBuild\target"
cargo build --release
if errorlevel 1 goto err
if not exist "..\dist" mkdir "..\dist"
copy /y "%CARGO_TARGET_DIR%\release\Deullak.exe" "..\dist\Deullak.exe" >nul
if errorlevel 1 goto err
copy /y "%CARGO_TARGET_DIR%\release\Deullak-Viewer.exe" "..\dist\Deullak-Viewer.exe" >nul
if errorlevel 1 goto err
if exist "..\dist\DeullakHost.exe" del "..\dist\DeullakHost.exe"
echo.
echo Done: dist\Deullak.exe, dist\Deullak-Viewer.exe
if /i not "%NOPAUSE%"=="nopause" pause
exit /b 0

:err
echo Build failed.
if /i not "%NOPAUSE%"=="nopause" pause
exit /b 1
