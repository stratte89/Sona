@echo off
rem Payload of the Windows 10 VM gate: the real-app smoke test. Installs the Sona
rem installer that came with this payload, starts the app and checks that it boots;
rem see smoke.ps1.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0smoke.ps1"
exit /b %errorlevel%
