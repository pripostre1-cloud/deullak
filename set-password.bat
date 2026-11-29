@echo off
rem Change the remote desktop access password. Keep this file ASCII-only with CRLF line endings.
rem Stop the running host (Ctrl+C in its window) first, then start it again after changing.
call "%~dp0start.bat" --set-password
