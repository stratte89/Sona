# Builds the desktop crate's library test binary into a Windows 10 VM payload ($Out).
# Runs on a windows-2022 runner from clients/desktop/src-tauri, in the same environment
# as .github/workflows/windows.yml (stable Rust, MSVC, NASM).
param([Parameter(Mandatory = $true)][string]$Out, [int]$CrashRepeat = 1)

$ErrorActionPreference = 'Stop'
$src = $PSScriptRoot
New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path

# Built twice, as the hosted gate effectively does: there the first run of the tests
# after `--no-run` recompiles the crate once more, so the binary it tests is the second.
cargo test --lib --no-run
if ($LASTEXITCODE -ne 0) { throw "cargo test --no-run failed with $LASTEXITCODE" }
$messages = cargo test --lib --no-run --message-format=json
if ($LASTEXITCODE -ne 0) { throw "cargo test --no-run failed with $LASTEXITCODE" }
$exe = $messages | ForEach-Object { $_ | ConvertFrom-Json } |
    Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'sona_desktop_lib' -and $_.profile.test -and $_.executable } |
    Select-Object -ExpandProperty executable -Last 1
if (-not $exe) { throw 'cargo reported no test executable for sona_desktop_lib' }
"test binary: $exe ($((Get-Item $exe).Length) bytes)"
Copy-Item $exe $Out

# What the binary needs from the machine. A /MD build (Rust's default for MSVC) imports
# VCRUNTIME140.dll, which a fresh Windows 10 does not have; then the payload asks the
# harness for the VC++ redistributable.
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * `
    -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$dependents = cmd.exe /d /c "call `"$vcvars`" >nul && dumpbin /nologo /dependents `"$exe`""
if ($LASTEXITCODE -ne 0) { throw "dumpbin failed with $LASTEXITCODE" }
$dependents
$needsRuntime = [bool]($dependents -match '^\s*VCRUNTIME140(_1)?\.dll\s*$')
"needs the VC++ runtime: $needsRuntime"

# The launcher for step 4 (medium integrity), built with the .NET Framework compiler so
# that it runs on a bare Windows 10.
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
& $csc /nologo /target:exe /platform:x64 /optimize+ "/out:$Out\medium.exe" (Join-Path $src 'medium.cs')
if ($LASTEXITCODE -ne 0) { throw "csc failed with $LASTEXITCODE" }

# cmd.exe wants CRLF line endings in batch files, whatever the checkout produced.
foreach ($name in 'run.cmd', 'medium.cmd') {
    $lines = Get-Content (Join-Path $src $name)
    [System.IO.File]::WriteAllText((Join-Path $Out $name), (($lines -join "`r`n") + "`r`n"))
}
# On Windows 10 the loopback, other and medium steps took about 3.5 minutes (the
# hosted gate: 75 s for the loopback step, 1-1.5 minutes for the rest).
@{ timeout_minutes = 30; vcredist = $needsRuntime } | ConvertTo-Json | Set-Content -Encoding ASCII (Join-Path $Out 'payload.json')
Get-Content (Join-Path $Out 'payload.json')
# How many times run.cmd runs the crash capture tests (one boot, several samples).
Set-Content -Encoding ASCII (Join-Path $Out 'crash-repeat.txt') ([Math]::Max(1, $CrashRepeat))
Get-ChildItem $Out | Format-Table Name, Length -AutoSize
