@echo off
rem Install system mode: start at boot as SYSTEM, works on lock screen and UAC prompts.
rem Keep this file ASCII-only with CRLF line endings. The script asks for administrator rights.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0system-mode.ps1" install
