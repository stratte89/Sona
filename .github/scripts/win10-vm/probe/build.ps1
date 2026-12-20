# Builds the default payload of the Windows 10 VM gate (the audio probe) into $Out.
# Runs on a windows-2022 runner, which has the .NET Framework compiler and MSVC.
param([string]$Out = 'payload')

$ErrorActionPreference = 'Stop'
$src = $PSScriptRoot
New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path

# The C# probe is built with the .NET Framework 4 compiler: its output runs on the .NET
# Framework 4.8 that every Windows 10 22H2 already has.
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
& $csc /nologo /target:exe /platform:x64 /optimize+ /warnaserror+ "/out:$Out\audioprobe.exe" "$src\audioprobe.cs"
if ($LASTEXITCODE -ne 0) { throw "csc failed with $LASTEXITCODE" }

# The C runtime check is built with /MD, like a default MSVC Rust build, so that it
# needs the VC++ redistributable to start.
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * `
    -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$obj = Join-Path ([System.IO.Path]::GetTempPath()) 'win10-crtcheck'
New-Item -ItemType Directory -Force $obj | Out-Null
Copy-Item "$src\crtcheck.c" $obj
Push-Location $obj
try {
    cmd.exe /d /c "call `"$vcvars`" >nul && cl /nologo /MD /O2 /W4 /WX crtcheck.c && dumpbin /nologo /dependents crtcheck.exe > dependents.txt"
    if ($LASTEXITCODE -ne 0) { throw "cl failed with $LASTEXITCODE" }
    $dependents = Get-Content dependents.txt
    $dependents
    # If a future toolchain stopped importing the runtime DLL, the check would prove nothing.
    if (-not ($dependents -match '^\s*VCRUNTIME140\.dll\s*$')) { throw 'crtcheck.exe does not import VCRUNTIME140.dll' }
    Copy-Item crtcheck.exe $Out
} finally {
    Pop-Location
}

# cmd.exe wants CRLF line endings in batch files, whatever the checkout produced.
$lines = Get-Content "$src\run.cmd"
[System.IO.File]::WriteAllText("$Out\run.cmd", (($lines -join "`r`n") + "`r`n"))
Copy-Item "$src\probe.ps1", "$src\payload.json" $Out

Get-ChildItem $Out | Format-Table Name, Length -AutoSize
