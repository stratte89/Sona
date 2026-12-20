@echo off
rem Payload of the Windows 10 VM gate: the desktop crate's library tests, as built by
rem build.ps1, run the way .github/workflows/windows.yml runs them on the hosted runners.
rem
rem   1. The process loopback tests (appaudio::backend::), one at a time, with
rem      SONA_REQUIRE_AUDIO=1 (no output device is a failure, not NOT RUN) and
rem      SONA_DEBUG=1 (the app's own capture diagnostics).
rem   2. The crash capture tests (crash::), one at a time: children that crash for real.
rem      As many times as crash-repeat.txt says (1 unless the branch asked for more).
rem   3. Every other library test, in parallel as usual. Reported only.
rem   4. Step 1 again at medium integrity, as an application a user starts normally runs
rem      (the harness itself runs elevated, and the guest has UAC off; medium.exe builds
rem      the token UAC would). Reported only.
rem
rem The exit code is step 1's, or step 2's if step 1 passed.
setlocal
cd /d "%~dp0"
set RUST_BACKTRACE=1
set "TESTS="
for %%F in (sona_desktop_lib-*.exe) do set "TESTS=%~dp0%%F"
if not defined TESTS (
  echo no sona_desktop_lib-*.exe next to run.cmd
  exit /b 2
)
echo test binary: %TESTS%
ver
whoami /groups | findstr /c:"Mandatory Label"

echo.
echo ===== step 1: process loopback tests (SONA_REQUIRE_AUDIO=1, SONA_DEBUG=1, --test-threads=1)
set SONA_DEBUG=1
set SONA_REQUIRE_AUDIO=1
"%TESTS%" appaudio::backend:: --test-threads=1 --nocapture
set STEP1=%errorlevel%
set SONA_DEBUG=
set SONA_REQUIRE_AUDIO=
echo ===== step 1 exit code: %STEP1%

set CRASH_REPEAT=1
if exist "%~dp0crash-repeat.txt" set /p CRASH_REPEAT=<"%~dp0crash-repeat.txt"
set STEP2=0
for /l %%i in (1,1,%CRASH_REPEAT%) do call :crash %%i
echo ===== step 2 exit code: %STEP2%

echo.
echo ===== step 3: all other library tests
rem echo_windows_test needs a microphone and Scream as the default output (the hosted
rem workflow's canceller job sets that up); this guest has neither arrangement.
"%TESTS%" --skip appaudio::backend:: --skip crash:: --skip echo_windows_test
set STEP3=%errorlevel%
echo ===== step 3 exit code: %STEP3%

echo.
echo ===== step 4: step 1 again at medium integrity, Administrators deny-only (medium.exe)
set SONA_DEBUG=1
set SONA_REQUIRE_AUDIO=1
"%~dp0medium.exe" "%~dp0medium.cmd"
set STEP4=%errorlevel%
set SONA_DEBUG=
set SONA_REQUIRE_AUDIO=
echo ===== step 4 exit code: %STEP4%

echo.
echo ===== summary: step 1 (loopback) %STEP1%, step 2 (crash) %STEP2%, step 3 (other) %STEP3%, step 4 (loopback, medium integrity) %STEP4%
if not "%STEP1%"=="0" exit /b %STEP1%
exit /b %STEP2%

rem Step 2, once: the first failure's exit code is the step's.
:crash
echo.
echo ===== step 2: crash capture tests, run %1 of %CRASH_REPEAT% (--test-threads=1)
"%TESTS%" crash:: --test-threads=1 --nocapture
set CODE=%errorlevel%
echo ===== step 2, run %1: exit code %CODE%
if not "%CODE%"=="0" if "%STEP2%"=="0" set STEP2=%CODE%
exit /b 0
