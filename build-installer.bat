@echo off
rem Build the installer dist\Deullak-Setup-<version>.exe from installer\deullak.iss (Rust build first, via build-rust.bat).
rem Needs Inno Setup 6: winget install JRSoftware.InnoSetup --scope user
rem Keep this file ASCII-only with CRLF line endings.
setlocal
cd /d "%~dp0"
call build-rust.bat nopause
if errorlevel 1 goto err
set "ISCC=%LOCALAPPDATA%\Programs\Inno Setup 6\ISCC.exe"
if not exist "%ISCC%" set "ISCC=%ProgramFiles(x86)%\Inno Setup 6\ISCC.exe"
if not exist "%ISCC%" set "ISCC=%ProgramFiles%\Inno Setup 6\ISCC.exe"
if not exist "%ISCC%" (
  echo Inno Setup 6 is not installed. Install it with: winget install JRSoftware.InnoSetup --scope user
  pause
  exit /b 1
)
"%ISCC%" /Q "installer\deullak.iss"
if errorlevel 1 goto err
echo.
echo Done: installer in dist\
dir /b dist\Deullak-Setup-*.exe
pause
exit /b 0

:err
echo Installer build failed.
pause
exit /b 1
