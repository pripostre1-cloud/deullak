@echo off
rem Remove system mode (scheduled task, firewall rules) and stop its processes.
rem Keep this file ASCII-only with CRLF line endings. The script asks for administrator rights.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0system-mode.ps1" uninstall
