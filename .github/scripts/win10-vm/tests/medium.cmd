@echo off
rem Step 4 of run.cmd, started through medium.exe: the process loopback tests again, in
rem a medium-integrity process whose Administrators group is for deny only (medium.exe
rem prints what the process got). The environment (TESTS, SONA_DEBUG,
rem SONA_REQUIRE_AUDIO) comes from run.cmd.
"%TESTS%" appaudio::backend:: --test-threads=1 --nocapture
exit /b %errorlevel%
