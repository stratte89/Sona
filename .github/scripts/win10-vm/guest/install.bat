@echo off
rem Guest bootstrap of the Windows 10 VM gate.
rem
rem dockur/windows copies this folder into the installation image as C:\OEM and starts
rem this file once, at the first logon of its auto-logon user, inside that user's
rem interactive desktop session. Everything else happens in harness.ps1.
rem
rem COM1 is wired to the container's output, which the host reads with docker logs.
mode COM1: BAUD=115200 PARITY=N DATA=8 STOP=1 >nul 2>&1
>COM1 echo HARNESS_GUEST_UP
powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\OEM\harness.ps1
