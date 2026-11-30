@echo off
rem Restart system mode (to apply code changes). Keep this file ASCII-only with CRLF line endings.
rem The script asks for administrator rights.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0system-mode.ps1" restart
