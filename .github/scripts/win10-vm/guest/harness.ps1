# Guest side of the Windows 10 VM gate (see .github/workflows/windows10-vm.yml).
#
# Started by install.bat at the first logon, in the auto-logon user's interactive
# session. It prepares the machine the way a payload needs it, runs C:\payload\run.cmd,
# and hands everything back to the host:
#   - progress and the verdict go to COM1, which the host reads from `docker logs`.
#     COM1 needs no network, so the host hears about a broken share too;
#   - logs and result files go to \\host.lan\Data\out, i.e. the runner directory that is
#     mounted into the container as /shared.
# Runs under Windows PowerShell 5.1.

$ErrorActionPreference = 'Stop'
$Share = '\\host.lan\Data'
$ShareOut = "$Share\out"
$Root = 'C:\harness'
$OutDir = "$Root\out"
$Results = "$Root\results"
$Dumps = "$Root\dumps"
$Payload = 'C:\payload'
$HarnessLog = "$OutDir\harness.log"
$PayloadLog = "$OutDir\payload.log"
$T0 = Get-Date

New-Item -ItemType Directory -Force $OutDir, $Results, $Dumps | Out-Null

function Log([string]$message) {
    $line = '{0:HH:mm:ss} +{1,4:0}s  {2}' -f (Get-Date), ((Get-Date) - $T0).TotalSeconds, $message
    Add-Content -Path $HarnessLog -Value $line -Encoding UTF8
    Write-Host $line
}

function Send-Serial([string]$message) {
    $text = $message -replace '[^\x20-\x7E]', '_'
    if ($text.Length -gt 200) { $text = $text.Substring(0, 200) }
    for ($attempt = 1; $attempt -le 10; $attempt++) {
        $port = $null
        try {
            $port = New-Object System.IO.Ports.SerialPort 'COM1', 115200, 'None', 8, 'One'
            $port.WriteTimeout = 5000
            $port.NewLine = "`r`n"
            $port.Open()
            $port.WriteLine($text)
            return
        } catch {
            Start-Sleep -Milliseconds 500
        } finally {
            if ($port) { $port.Dispose() }
        }
    }
    # Fall back to the way dockur's own CI writes to the port. The redirection goes first
    # so that a trailing digit is not read as a handle number.
    $plain = $text -replace '[&|<>^%"]', '_'
    cmd.exe /d /c ">COM1 echo $plain"
    Log "SerialPort could not write to COM1; used cmd (exit $LASTEXITCODE): $text"
}

# Progress line in the harness log and, via COM1, in the job log.
function Step([string]$message) {
    Log $message
    Send-Serial "HARNESS_STEP $message"
}

# Copies a file that another process may still be writing, then publishes it on the
# share under its final name, so that the host never reads a half-copied file.
function Publish-File([string]$source, [string]$name) {
    if (-not (Test-Path $source)) { return }
    $target = Join-Path $ShareOut $name
    try {
        $in = [System.IO.File]::Open($source, 'Open', 'Read', 'ReadWrite')
        try {
            $out = [System.IO.File]::Create("$target.tmp")
            try { $in.CopyTo($out) } finally { $out.Dispose() }
        } finally { $in.Dispose() }
        if (Test-Path $target) { [System.IO.File]::Delete($target) }
        [System.IO.File]::Move("$target.tmp", $target)
    } catch {
        Write-Host "publishing $name failed: $($_.Exception.Message)"
    }
}

function Publish-All {
    Publish-File $PayloadLog 'payload.log'
    Publish-File $HarnessLog 'harness.log'
    if (Test-Path "$OutDir\vcredist.log") { Publish-File "$OutDir\vcredist.log" 'vcredist.log' }
    & robocopy.exe $Results "$ShareOut\results" /E /R:3 /W:2 /NP /NFL /NDL /NJH /NJS | Out-Null
    if ($LASTEXITCODE -ge 8) { Log "copying results to the share failed: robocopy $LASTEXITCODE" }
}

function Get-Endpoints([string]$flow) {
    # The endpoints as the audio endpoint builder records them. DeviceState 1 = ACTIVE.
    $key = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\$flow"
    if (-not (Test-Path $key)) { return @() }
    @(Get-ChildItem $key | ForEach-Object {
            if ((Get-ItemProperty $_.PSPath).DeviceState -eq 1) {
                $props = Get-ItemProperty "$($_.PSPath)\Properties" -ErrorAction SilentlyContinue
                '{0} ({1})' -f $props.'{a45c254e-df1c-4efd-8020-67d146a850e0},2', $props.'{b3f8fa53-0004-438e-9003-51a46e139bfc},6'
            }
        })
}

function Log-AudioState([string]$when) {
    Log "audio state $($when):"
    foreach ($service in Get-Service AudioEndpointBuilder, Audiosrv) {
        Log ('  service {0}: {1}, start type {2}' -f $service.Name, $service.Status, $service.StartType)
    }
    foreach ($device in @(Get-PnpDevice -Class MEDIA -ErrorAction SilentlyContinue)) {
        Log ('  sound device: {0} [{1}] {2}' -f $device.FriendlyName, $device.Status, $device.InstanceId)
    }
    foreach ($endpoint in Get-Endpoints 'Render') { Log "  active render endpoint: $endpoint" }
    foreach ($endpoint in Get-Endpoints 'Capture') { Log "  active capture endpoint: $endpoint" }
}

function Ensure-Key([string]$path) {
    if (-not (Test-Path $path)) { New-Item $path | Out-Null }
}

function Prepare-Machine {
    $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $script:Elevated = (New-Object System.Security.Principal.WindowsPrincipal $identity).IsInRole(
        [System.Security.Principal.WindowsBuiltInRole]::Administrator)
    $session = [System.Diagnostics.Process]::GetCurrentProcess().SessionId
    $build = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    Step ("harness started: Windows {0}.{1} {2}, user {3}, session {4}, elevated {5}" -f
        $build.CurrentBuild, $build.UBR, $build.EditionID, $identity.Name, $session, $script:Elevated)
    if (-not $script:Elevated) { Step 'WARNING: not elevated; machine settings below may fail' }

    Log ('processes in session {0}: {1}' -f $session, ((Get-Process | Where-Object { $_.SessionId -eq $session } |
                Select-Object -ExpandProperty Name -Unique | Sort-Object) -join ', '))

    # The audio state Windows reaches on its own, before the harness touches anything.
    Log-AudioState 'at first logon'

    # The host prepares the share before the guest starts, so waiting for the payload
    # entry point is waiting for the guest's network and SMB client.
    $deadline = (Get-Date).AddMinutes(10)
    while (-not (Test-Path "$Share\payload\run.cmd")) {
        if ((Get-Date) -gt $deadline) { throw "no $Share\payload\run.cmd after 10 minutes" }
        Start-Sleep -Seconds 5
    }
    New-Item -ItemType Directory -Force $ShareOut | Out-Null
    Step 'shared folder reachable'

    # A crashing payload must end, not wait behind a "has stopped working" dialog, and
    # should leave a dump behind for the job's artifact.
    $wer = 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting'
    Set-ItemProperty $wer -Name DontShowUI -Type DWord -Value 1
    Ensure-Key "$wer\LocalDumps"
    Set-ItemProperty "$wer\LocalDumps" -Name DumpFolder -Type ExpandString -Value $Dumps
    Set-ItemProperty "$wer\LocalDumps" -Name DumpType -Type DWord -Value 2
    Set-ItemProperty "$wer\LocalDumps" -Name DumpCount -Type DWord -Value 3

    # Capture is behind the microphone privacy switch; without this it delivers silence
    # instead of failing. Render does not need it, capture payloads do.
    $privacy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\AppPrivacy'
    Ensure-Key $privacy
    Set-ItemProperty $privacy -Name LetAppsAccessMicrophone -Type DWord -Value 1

    # The audio services are Automatic on Windows 10 client editions; start them only if
    # they are not running yet, and say so, since that is part of the audio recipe.
    foreach ($name in 'AudioEndpointBuilder', 'Audiosrv') {
        $service = Get-Service $name
        if ($service.StartType -ne 'Automatic') {
            Set-Service $name -StartupType Automatic
            Step "set $name to start automatically (was $($service.StartType))"
        }
        if ($service.Status -ne 'Running') {
            Start-Service $name
            Step "started $name (was $($service.Status))"
        }
    }

    # Endpoints appear asynchronously after the driver and the endpoint builder are up.
    $waited = [System.Diagnostics.Stopwatch]::StartNew()
    while (@(Get-Endpoints 'Render').Count -eq 0 -and $waited.Elapsed.TotalSeconds -lt 120) {
        Start-Sleep -Seconds 1
    }
    $render = @(Get-Endpoints 'Render')
    if ($render.Count -gt 0) {
        Step ("active render endpoint after {0:0} s: {1}" -f $waited.Elapsed.TotalSeconds, ($render -join '; '))
    } else {
        Step 'NO active render endpoint after 120 s'
    }
    Log-AudioState 'before the payload'

    $script:VcRedist = 'not-requested'
    $installer = "$Share\harness\vc_redist.x64.exe"
    if (Test-Path $installer) {
        if (-not $script:Elevated) { throw 'the payload asks for the VC++ runtime, but the harness is not elevated' }
        Copy-Item $installer $Root
        $signature = Get-AuthenticodeSignature "$Root\vc_redist.x64.exe"
        Log ("vc_redist.x64.exe signature: {0}, {1}" -f $signature.Status, $signature.SignerCertificate.Subject)
        $process = Start-Process "$Root\vc_redist.x64.exe" -PassThru -ArgumentList @(
            '/install', '/quiet', '/norestart', '/log', "$OutDir\vcredist.log")
        $null = $process.Handle # keeps ExitCode readable after the process is gone
        if (-not $process.WaitForExit(300000)) { throw 'the VC++ runtime installer did not finish within 5 minutes' }
        # 3010: installed, reboot recommended; 1638: a newer version is already there.
        if ($process.ExitCode -notin 0, 3010, 1638) { throw "the VC++ runtime installer failed with $($process.ExitCode)" }
        $runtime = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64' -ErrorAction SilentlyContinue
        if (-not $runtime -or $runtime.Installed -ne 1 -or -not (Test-Path "$env:SystemRoot\System32\vcruntime140.dll")) {
            throw 'the VC++ runtime installer succeeded, but the runtime is not registered'
        }
        $script:VcRedist = 'installed'
        Step "VC++ runtime $($runtime.Version) installed (installer exit $($process.ExitCode))"
    }

    # At the first logon Windows covers the desktop with its "This might take several
    # minutes" animation while it finishes setting up the account. Let the payload meet
    # the desktop a user would see.
    $waited = [System.Diagnostics.Stopwatch]::StartNew()
    while ((Get-Process FirstLogonAnim -ErrorAction SilentlyContinue) -and $waited.Elapsed.TotalMinutes -lt 10) {
        Start-Sleep -Seconds 1
    }
    Step ('first sign-in animation over after {0:0} s more' -f $waited.Elapsed.TotalSeconds)

    Copy-Item "$Share\payload" $Payload -Recurse -Force
    Get-ChildItem $Payload -Recurse -File | Unblock-File
    Step ('payload copied: {0} files' -f @(Get-ChildItem $Payload -Recurse -File).Count)
}

function Run-Payload {
    # A payload program that cannot start (missing DLL) must fail rather than wait behind
    # a modal error box. Child processes inherit this mode. WER (configured above)
    # still handles crashes, without UI.
    Add-Type -Namespace Win10Gate -Name ErrorMode -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern uint SetErrorMode(uint mode);
'@
    [void][Win10Gate.ErrorMode]::SetErrorMode(0x8001) # SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX

    $start = New-Object System.Diagnostics.ProcessStartInfo
    $start.FileName = "$env:SystemRoot\System32\cmd.exe"
    $start.Arguments = "/d /c $Payload\run.cmd > $PayloadLog 2>&1"
    $start.WorkingDirectory = $Payload
    $start.UseShellExecute = $false
    $start.EnvironmentVariables['HARNESS_RESULTS'] = $Results
    $start.EnvironmentVariables['HARNESS_VCREDIST'] = $script:VcRedist
    $start.EnvironmentVariables['HARNESS_SHARE'] = $Share

    # Error events are collected by record number: the guest's clock and time zone are
    # still being settled at the first logon, so times are not reliable here.
    $lastEvent = 0
    try { $lastEvent = (Get-WinEvent -LogName Application -MaxEvents 1 -ErrorAction Stop).RecordId } catch { }

    $began = Get-Date
    $process = [System.Diagnostics.Process]::Start($start)
    Log "payload started: cmd.exe $($start.Arguments)"
    Send-Serial 'HARNESS_PAYLOAD_STARTED'
    $lastPublish = Get-Date
    $lastResults = Get-Date
    $lastBeat = Get-Date
    while (-not $process.WaitForExit(2000)) {
        # The host streams payload.log into the job log from these copies.
        if (((Get-Date) - $lastPublish).TotalSeconds -ge 10) {
            Publish-File $PayloadLog 'payload.log'
            $lastPublish = Get-Date
        }
        # The result files too, now and then, so that a payload that hangs or runs out
        # of time still leaves what it wrote so far.
        if (((Get-Date) - $lastResults).TotalSeconds -ge 30) {
            & robocopy.exe $Results "$ShareOut\results" /E /R:1 /W:1 /NP /NFL /NDL /NJH /NJS | Out-Null
            $lastResults = Get-Date
        }
        # A heartbeat that does not depend on the share, for long, quiet payloads.
        if (((Get-Date) - $lastBeat).TotalMinutes -ge 5) {
            Send-Serial ('HARNESS_STEP payload still running after {0:0} min' -f ((Get-Date) - $began).TotalMinutes)
            $lastBeat = Get-Date
        }
    }
    $process.WaitForExit()
    $code = $process.ExitCode
    Log ('payload exited with {0} (0x{0:X8}) after {1:0} s' -f $code, ((Get-Date) - $began).TotalSeconds)

    # Crash evidence for the artifact: WER dumps and the error events of the run.
    $dumpFiles = @(Get-ChildItem $Dumps -File -ErrorAction SilentlyContinue)
    if ($dumpFiles.Count -gt 0) {
        New-Item -ItemType Directory -Force "$Results\dumps" | Out-Null
        $dumpFiles | Copy-Item -Destination "$Results\dumps"
        Log "crash dumps: $($dumpFiles.Name -join ', ')"
    }
    try {
        $events = @(Get-WinEvent -LogName Application -ErrorAction Stop `
                -FilterXPath "*[System[(Level=1 or Level=2) and EventRecordID > $lastEvent]]")
    } catch {
        $events = @()
    }
    if ($events.Count -gt 0) {
        $events | Format-List TimeCreated, ProviderName, Id, Message | Out-String -Width 250 |
            Set-Content -Encoding UTF8 "$Results\application-errors.txt"
        Log "application error events during the payload: $($events.Count)"
    }
    return $code
}

try {
    Prepare-Machine
} catch {
    $reason = $_.Exception.Message
    Log "harness setup failed: $reason"
    Log ($_ | Out-String)
    Publish-All
    Send-Serial "HARNESS_SETUP_FAILED=$reason"
    exit 1
}

try {
    $code = Run-Payload | Select-Object -Last 1
} catch {
    $reason = $_.Exception.Message
    Log "running the payload failed: $reason"
    Publish-All
    Send-Serial "HARNESS_SETUP_FAILED=could not run the payload: $reason"
    exit 1
}

Publish-All
Set-Content -Path "$ShareOut\exitcode.txt" -Value $code -ErrorAction Continue
Send-Serial "HARNESS_PAYLOAD_EXIT=$code"
