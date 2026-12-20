@echo off
rem Entry point of the default payload of the Windows 10 VM gate: the audio probe.
rem The guest harness runs this file from C:\payload in the logged-on user's session;
rem whatever it prints and its exit code go back to the job.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0probe.ps1"
exit /b %errorlevel%
