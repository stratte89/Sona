# Packages the real-app smoke test of the Windows 10 VM gate into $Out, which already
# holds the release's installer (the installer job fetched it). Runs on windows-2022.
param([string]$Out = 'payload')

$ErrorActionPreference = 'Stop'
$src = $PSScriptRoot
$Out = (Resolve-Path $Out).Path
$installer = Get-ChildItem $Out -Filter '*_x64-setup.exe' | Select-Object -First 1
if (-not $installer) { throw "no *_x64-setup.exe in $Out" }
"installer: $($installer.Name), $($installer.Length) bytes"

# What the app needs from the machine, read from the executable inside the installer.
# The guest gets no VC++ runtime from the harness: if the app needed it, users would
# have to have it too, and the smoke test should show that.
$unpacked = Join-Path ([System.IO.Path]::GetTempPath()) 'sona-installer'
& 7z x -y "-o$unpacked" $installer.FullName | Out-Null
if ($LASTEXITCODE -ne 0) { throw "7z could not unpack the installer ($LASTEXITCODE)" }
$app = Get-ChildItem $unpacked -Recurse -Filter sona-desktop.exe | Select-Object -First 1
if ($app) {
    $vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * `
        -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    $vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
    cmd.exe /d /c "call `"$vcvars`" >nul && dumpbin /nologo /dependents `"$($app.FullName)`""
    Get-ChildItem $unpacked -Recurse -File | Format-Table @{ n = 'File'; e = { $_.FullName.Substring($unpacked.Length) } }, Length -AutoSize
} else {
    'sona-desktop.exe not found inside the installer (7z may not unpack this NSIS build)'
}

# Step 3's launcher, shared with the tests payload: starts a batch file with the token
# UAC gives a user's programs.
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
& $csc /nologo /target:exe /platform:x64 /optimize+ "/out:$Out\medium.exe" (Join-Path $src '..\tests\medium.cs')
if ($LASTEXITCODE -ne 0) { throw "csc failed with $LASTEXITCODE" }

# cmd.exe wants CRLF line endings in batch files, whatever the checkout produced.
foreach ($name in 'run.cmd', 'start-medium.cmd') {
    $lines = Get-Content (Join-Path $src $name)
    [System.IO.File]::WriteAllText((Join-Path $Out $name), (($lines -join "`r`n") + "`r`n"))
}
Copy-Item (Join-Path $src 'smoke.ps1') $Out
# The install, WebView2 included, and the two starts fit well inside this.
@{ timeout_minutes = 25; vcredist = $false } | ConvertTo-Json | Set-Content -Encoding ASCII (Join-Path $Out 'payload.json')
Get-ChildItem $Out | Format-Table Name, Length -AutoSize
