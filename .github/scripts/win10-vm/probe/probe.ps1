# Default payload of the Windows 10 VM gate: proves that the guest is Windows 10 22H2
# and that its audio engine runs with a usable render endpoint. Runs under Windows
# PowerShell 5.1, the one that ships with Windows 10.
#
# Exit code 0 only if every check passed. A summary goes to probe-summary.json in
# %HARNESS_RESULTS%, which the harness hands back to the job.

$ErrorActionPreference = 'Continue'
$failures = New-Object System.Collections.Generic.List[string]
$summary = [ordered]@{}
$results = $env:HARNESS_RESULTS
if (-not $results) { $results = Join-Path $PSScriptRoot 'results' }
New-Item -ItemType Directory -Force $results | Out-Null

function Fail([string]$message) {
    $failures.Add($message)
    Write-Output "FAIL: $message"
}

function Section([string]$title) {
    Write-Output ''
    Write-Output "== $title"
}

function Show($object) {
    $object | Out-String -Width 250 | ForEach-Object { $_.TrimEnd() } | Where-Object { $_ }
}

# A program that cannot start (a missing DLL) or crashes must fail, not sit behind a
# modal error box in the interactive session. Children inherit this mode.
Add-Type -Namespace Win10Gate -Name ErrorMode -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern uint SetErrorMode(uint mode);
'@
[void][Win10Gate.ErrorMode]::SetErrorMode(0x8001) # SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX

Section 'Operating system'
Show (cmd.exe /d /c ver)
$cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$os = Get-CimInstance Win32_OperatingSystem
Write-Output ("ProductName: {0}, EditionID: {1}, DisplayVersion: {2}" -f $cv.ProductName, $cv.EditionID, $cv.DisplayVersion)
Write-Output ("Build: {0}.{1} ({2}), Caption: {3}, Version: {4}" -f $cv.CurrentBuild, $cv.UBR, $cv.BuildLabEx, $os.Caption, $os.Version)
$summary.os_build = "$($cv.CurrentBuild).$($cv.UBR)"
$summary.os_edition = "$($cv.EditionID)"
$summary.os_display_version = "$($cv.DisplayVersion)"
if ("$($cv.CurrentBuild)" -ne '19045') { Fail "expected Windows 10 build 19045, this is $($cv.CurrentBuild)" }

Section 'Session and privileges'
$self = [System.Diagnostics.Process]::GetCurrentProcess()
$identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
$elevated = (New-Object System.Security.Principal.WindowsPrincipal $identity).IsInRole(
    [System.Security.Principal.WindowsBuiltInRole]::Administrator)
$label = (whoami.exe /groups | Select-String 'Mandatory Label\\(\S+) Mandatory Level' |
    Select-Object -First 1).Matches.Groups[1].Value
$explorer = @(Get-Process explorer -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $self.SessionId })
Write-Output ("user: {0}, session: {1}, integrity: {2}, elevated: {3}, interactive: {4}, explorer in session: {5}" -f
    $identity.Name, $self.SessionId, $label, $elevated, [Environment]::UserInteractive, ($explorer.Count -gt 0))
$summary.user = $identity.Name
$summary.session_id = $self.SessionId
$summary.integrity = $label
$summary.elevated = $elevated
if ($self.SessionId -eq 0) { Fail 'running in session 0, the non-interactive services session' }
if ($explorer.Count -eq 0) { Fail "no explorer.exe in session $($self.SessionId): not an interactive desktop session" }

Section 'Audio services'
$services = @(Get-Service Audiosrv, AudioEndpointBuilder)
Show ($services | Format-Table Name, Status, StartType -AutoSize)
foreach ($service in $services) {
    $summary["service_$($service.Name)"] = "$($service.Status)/$($service.StartType)"
    if ($service.Status -ne 'Running') { Fail "$($service.Name) is $($service.Status)" }
}

Section 'Audio devices'
Show (Get-CimInstance Win32_SoundDevice | Format-Table Name, Status, Manufacturer, PNPDeviceID -AutoSize)
Show (Get-PnpDevice -Class MEDIA, AudioEndpoint -PresentOnly -ErrorAction SilentlyContinue |
    Sort-Object Class, FriendlyName | Format-Table Class, Status, FriendlyName, InstanceId -AutoSize)

Section 'Tone through the default render endpoint'
$audio = @(& "$PSScriptRoot\audioprobe.exe" 4)
$audioExit = $LASTEXITCODE
$audio | Where-Object { $_ -notlike 'RESULT *' }
foreach ($line in $audio) {
    if ($line -match '^RESULT (\w+)=(.*)$') { $summary["audio_$($Matches[1])"] = $Matches[2] }
}
$summary.audio_probe_exit = $audioExit
if ($audioExit -ne 0) { Fail "audio probe exited with $audioExit" }

Section 'VC++ runtime'
# The harness installs the VC++ redistributable when the payload asks for it
# (payload.json "vcredist"), and says so in HARNESS_VCREDIST. Without it a program built
# against the DLL C runtime is expected not to start; that is reported, not failed.
$vcruntime = Join-Path $env:SystemRoot 'System32\vcruntime140.dll'
$vcVersion = if (Test-Path $vcruntime) { (Get-Item $vcruntime).VersionInfo.FileVersion } else { 'absent' }
$vcRegistry = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64' -ErrorAction SilentlyContinue
$crtOutput = & "$PSScriptRoot\crtcheck.exe" 2>&1
$crtExit = $LASTEXITCODE
Write-Output ("HARNESS_VCREDIST: {0}; System32\vcruntime140.dll: {1}; registered runtime: {2}" -f
    $env:HARNESS_VCREDIST, $vcVersion, $(if ($vcRegistry) { $vcRegistry.Version } else { 'none' }))
Write-Output ("crtcheck.exe (/MD build) exit code {0} (0x{0:X8}): {1}" -f $crtExit, ($crtOutput -join ' '))
$summary.vcredist = "$env:HARNESS_VCREDIST"
$summary.vcruntime140 = $vcVersion
$summary.crtcheck_exit = $crtExit
if ($env:HARNESS_VCREDIST -eq 'installed' -and $crtExit -ne 0) {
    Fail "the harness installed the VC++ runtime, but a /MD program still does not start (exit 0x$('{0:X8}' -f $crtExit))"
}

$summary.failures = @($failures)
$summary | ConvertTo-Json -Depth 3 | Set-Content -Encoding UTF8 (Join-Path $results 'probe-summary.json')

Section 'Verdict'
if ($failures.Count -gt 0) {
    Write-Output "PROBE FAILED ($($failures.Count)):"
    $failures | ForEach-Object { Write-Output "  - $_" }
    exit 1
}
Write-Output 'PROBE PASSED: Windows 10 build 19045, interactive session, audio engine running with a usable render endpoint'
exit 0
