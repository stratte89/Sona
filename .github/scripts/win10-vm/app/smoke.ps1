# Real-app smoke test of the Windows 10 VM gate: installs the Sona installer that
# build.ps1 put next to this script, starts the app, and checks that it boots.
# Runs under Windows PowerShell 5.1 in the guest, from run.cmd.
#
# The guest has no WebView2 runtime (19045.2006 does not ship it). The installer is
# first run as it comes; if it cannot install without WebView2, that is reported, its
# passive mode is screenshot for the reason, Microsoft's Evergreen bootstrapper
# provides WebView2 and the install is repeated.
#
# Fails (exit 1) only if the install fails with WebView2 present, the app is gone
# within 45 s, it shows no visible window, or an Application Error event names
# sona-desktop.exe. Everything else is reported. The whole start is then repeated at
# medium integrity, as a user's programs run; that pass is reported only.

$ErrorActionPreference = 'Stop'
$results = if ($env:HARNESS_RESULTS) { $env:HARNESS_RESULTS } else { Join-Path $PSScriptRoot 'results' }
New-Item -ItemType Directory -Force $results | Out-Null
$failures = New-Object System.Collections.Generic.List[string]
$T0 = Get-Date
$Identifier = 'app.sona.messenger' # tauri.conf.json: where the app keeps its data

function Say([string]$message) {
    [Console]::Out.WriteLine(('[{0,6:0.0}s] {1}' -f ((Get-Date) - $T0).TotalSeconds, $message))
}
function Section([string]$title) {
    [Console]::Out.WriteLine('')
    [Console]::Out.WriteLine("== $title")
}
# A failure of the pass that decides; in the medium pass, only reported.
function Problem([string]$message, [bool]$decides) {
    if ($decides) {
        $failures.Add($message)
        Say "FAIL: $message"
    } else {
        Say "PROBLEM (reported only): $message"
    }
}

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -Language CSharp -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class SmokeNative
{
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc callback, IntPtr lParam);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool IsIconic(IntPtr hwnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int max);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr hwnd, StringBuilder text, int max);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint message, IntPtr w, IntPtr l);
    [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool GetTokenInformation(IntPtr token, int infoClass, IntPtr buffer, int length, out int needed);
    [DllImport("advapi32.dll")] static extern IntPtr GetSidSubAuthorityCount(IntPtr sid);
    [DllImport("advapi32.dll")] static extern IntPtr GetSidSubAuthority(IntPtr sid, uint index);

    [StructLayout(LayoutKind.Sequential)]
    public struct Rect { public int Left, Top, Right, Bottom; }

    public class Window
    {
        public IntPtr Handle;
        public bool Visible, Minimized;
        public string Title, Class;
        public int Width, Height;
        public override string ToString()
        {
            return string.Format("0x{0:X} \"{1}\" (class {2}), {3}x{4}, visible {5}, minimized {6}",
                Handle.ToInt64(), Title, Class, Width, Height, Visible, Minimized);
        }
    }

    // The top-level windows owned by a process.
    public static List<Window> TopLevel(uint pid)
    {
        List<Window> found = new List<Window>();
        EnumWindows(delegate (IntPtr hwnd, IntPtr lParam)
        {
            uint owner;
            GetWindowThreadProcessId(hwnd, out owner);
            if (owner != pid) return true;
            StringBuilder title = new StringBuilder(512), cls = new StringBuilder(256);
            GetWindowText(hwnd, title, title.Capacity);
            GetClassName(hwnd, cls, cls.Capacity);
            Rect r;
            GetWindowRect(hwnd, out r);
            Window w = new Window();
            w.Handle = hwnd;
            w.Visible = IsWindowVisible(hwnd);
            w.Minimized = IsIconic(hwnd);
            w.Title = title.ToString();
            w.Class = cls.ToString();
            w.Width = r.Right - r.Left;
            w.Height = r.Bottom - r.Top;
            found.Add(w);
            return true;
        }, IntPtr.Zero);
        return found;
    }

    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr parent, EnumProc callback, IntPtr lParam);

    // A child window (a button, say) of `parent` whose text, without its accelerator
    // marks, is `text`; zero if there is none.
    public static IntPtr FindChild(IntPtr parent, string text)
    {
        IntPtr found = IntPtr.Zero;
        EnumChildWindows(parent, delegate (IntPtr hwnd, IntPtr lParam)
        {
            StringBuilder caption = new StringBuilder(256);
            GetWindowText(hwnd, caption, caption.Capacity);
            if (caption.ToString().Replace("&", "") == text) { found = hwnd; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    // The integrity level of a process, from its token.
    public static string Integrity(uint pid)
    {
        IntPtr process = OpenProcess(0x1000 /* QUERY_LIMITED_INFORMATION */, false, pid);
        if (process == IntPtr.Zero) return "? (OpenProcess " + Marshal.GetLastWin32Error() + ")";
        IntPtr token;
        bool ok = OpenProcessToken(process, 0x8 /* TOKEN_QUERY */, out token);
        CloseHandle(process);
        if (!ok) return "? (OpenProcessToken " + Marshal.GetLastWin32Error() + ")";
        int needed;
        GetTokenInformation(token, 25 /* TokenIntegrityLevel */, IntPtr.Zero, 0, out needed);
        IntPtr buffer = Marshal.AllocHGlobal(needed);
        try
        {
            if (!GetTokenInformation(token, 25, buffer, needed, out needed)) return "?";
            IntPtr sid = Marshal.ReadIntPtr(buffer);
            int count = Marshal.ReadByte(GetSidSubAuthorityCount(sid));
            int rid = Marshal.ReadInt32(GetSidSubAuthority(sid, (uint)(count - 1)));
            string name = rid >= 0x4000 ? "System" : rid >= 0x3000 ? "High" : rid >= 0x2000 ? "Medium" : rid >= 0x1000 ? "Low" : "Untrusted";
            return string.Format("{0} (0x{1:X})", name, rid);
        }
        finally
        {
            Marshal.FreeHGlobal(buffer);
            CloseHandle(token);
        }
    }
}
'@

# A screenshot of the real screen, taken by the host from QEMU's display (see
# run-vm.sh); a copy made inside Windows misses WebView2's windows. Falls back to such a
# copy if the host does not answer.
function Save-Screen([string]$name) {
    $text = "HARNESS_SCREENSHOT $name"
    $sent = $false
    for ($attempt = 1; $attempt -le 10 -and -not $sent; $attempt++) {
        $port = $null
        try {
            $port = New-Object System.IO.Ports.SerialPort 'COM1', 115200, 'None', 8, 'One'
            $port.WriteTimeout = 5000
            $port.NewLine = "`r`n"
            $port.Open()
            $port.WriteLine($text)
            $sent = $true
        } catch {
            Start-Sleep -Milliseconds 300
        } finally {
            if ($port) { $port.Dispose() }
        }
    }
    $done = "\\host.lan\Data\screens\$name.done"
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sent -and $watch.Elapsed.TotalSeconds -lt 15) {
        if (Test-Path $done) { Say ('screenshot by the host: {0}.png ({1:0.0} s)' -f $name, $watch.Elapsed.TotalSeconds); return }
        Start-Sleep -Milliseconds 500
    }
    try {
        $bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
        $bitmap = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        $graphics.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bitmap.Size)
        $bitmap.Save((Join-Path $results "$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
        $graphics.Dispose()
        $bitmap.Dispose()
        Say "no screenshot from the host; saved a copy made inside Windows instead: $name.png"
    } catch {
        Say "screenshot failed: $($_.Exception.Message)"
    }
}

function Get-WebView2 {
    foreach ($key in 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}',
        'HKCU:\Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}') {
        $version = (Get-ItemProperty $key -ErrorAction SilentlyContinue).pv
        if ($version -and $version -ne '0.0.0.0') { return "$version ($($key.Split(':')[0]))" }
    }
    return $null
}

function Last-EventRecord {
    try { return (Get-WinEvent -LogName Application -MaxEvents 1 -ErrorAction Stop).RecordId } catch { return 0 }
}

# Every process descended from `$root`, with what Chromium says each one is. A parent
# id may belong to a newer process that reused it, so a "child" older than its parent
# is not one, and no process is visited twice (reused ids can make a cycle).
function Get-Descendants([int]$root) {
    $all = @(Get-CimInstance Win32_Process)
    $byId = @{}
    $children = @{}
    foreach ($p in $all) {
        $byId[[int]$p.ProcessId] = $p
        $key = [int]$p.ParentProcessId
        if (-not $children.ContainsKey($key)) { $children[$key] = New-Object System.Collections.ArrayList }
        [void]$children[$key].Add($p)
    }
    $found = New-Object System.Collections.ArrayList
    $visited = @{ $root = $true }
    $queue = New-Object System.Collections.Queue
    $queue.Enqueue($root)
    while ($queue.Count -gt 0) {
        $id = $queue.Dequeue()
        if (-not $children.ContainsKey($id)) { continue }
        $parent = $byId[$id]
        foreach ($c in $children[$id]) {
            $cid = [int]$c.ProcessId
            if ($visited.ContainsKey($cid)) { continue }
            if ($parent -and $c.CreationDate -lt $parent.CreationDate) { continue }
            $visited[$cid] = $true
            [void]$found.Add($c)
            $queue.Enqueue($cid)
        }
    }
    return $found
}

$Roots = @()
function Show-DataFiles {
    foreach ($root in $Roots) {
        if (-not (Test-Path $root)) { Say "  $root : absent"; continue }
        $items = @(Get-ChildItem $root -Recurse -Force -ErrorAction SilentlyContinue)
        $webviewProfile = @($items | Where-Object { $_.FullName.Substring($root.Length).TrimStart('\') -like 'EBWebView*' })
        Say "  $root : $($items.Count) entries ($($webviewProfile.Count) of them in EBWebView, the WebView2 profile, not listed)"
        $shown = 0
        foreach ($item in $items) {
            $relative = $item.FullName.Substring($root.Length).TrimStart('\')
            if ($relative -like 'EBWebView*') { continue }
            if ($shown -ge 200) { Say '    ...'; break }
            Say ('    ' + $relative + $(if ($item.PSIsContainer) { '\' } else { '' }))
            $shown++
        }
    }
    # The crash-capture files contain no private data by design: print them.
    foreach ($root in $Roots) {
        if (-not (Test-Path $root)) { continue }
        foreach ($file in @(Get-ChildItem $root -Recurse -Force -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -match 'crash' })) {
            Say "  --- $($file.FullName) ($($file.Length) bytes)"
            $text = [System.IO.File]::ReadAllText($file.FullName)
            if ($text.Length -gt 20000) { $text = $text.Substring(0, 20000) + "`n... (cut)" }
            $text -split "`r?`n" | ForEach-Object { [Console]::Out.WriteLine("      $_") }
        }
    }
}

function Show-Events([long]$after, [bool]$decides, [string]$label) {
    $filter = "*[System[(Provider[@Name='Application Error'] or Provider[@Name='Windows Error Reporting'] or Provider[@Name='Application Hang']) and EventRecordID > $after]]"
    $events = @()
    try { $events = @(Get-WinEvent -LogName Application -FilterXPath $filter -ErrorAction Stop) } catch { }
    if ($events.Count -eq 0) { Say "error reporting events ($label): none"; return }
    foreach ($e in $events) {
        $first = ($e.Message -split "`r?`n" | Where-Object { $_ } | Select-Object -First 6) -join ' | '
        Say "error reporting event ($label): $($e.ProviderName) $($e.Id) at $($e.TimeCreated): $first"
        if ($e.ProviderName -eq 'Application Error' -and $e.Message -match 'sona-desktop\.exe') {
            Problem "Application Error event for sona-desktop.exe ($label)" $decides
        }
    }
}

# The windows a user sees: visible and of a real size. Tauri's helper windows (the
# single-instance and event-target windows) are also "visible", at 16x16.
function Get-MainWindows([uint32]$id) {
    @([SmokeNative]::TopLevel($id) | Where-Object { $_.Visible -and -not $_.Minimized -and $_.Width -ge 100 -and $_.Height -ge 100 })
}

# Starts the app with `$launch`, then: alive after 45 s, its windows, a screenshot, the
# WebView2 processes, a second start (single instance), WM_CLOSE, and the end.
function Invoke-Smoke([string]$label, [scriptblock]$launch, [bool]$decides) {
    Section "Start ($label)"
    $lastEvent = Last-EventRecord
    $started = [System.Diagnostics.Stopwatch]::StartNew()
    $app = & $launch
    if (-not $app) { Problem "the app did not start ($label)" $decides; return }
    $pidApp = [uint32]$app.Id
    Say "started sona-desktop.exe, pid $pidApp, integrity $([SmokeNative]::Integrity($pidApp))"

    $firstWindow = $null
    while ($started.Elapsed.TotalSeconds -lt 45 -and -not $app.HasExited) {
        if (-not $firstWindow -and (Get-MainWindows $pidApp).Count -gt 0) {
            $firstWindow = $started.Elapsed.TotalSeconds
            Say ('first visible window after {0:0.0} s' -f $firstWindow)
        }
        Start-Sleep -Milliseconds 250
    }
    if ($app.HasExited) {
        Problem ("the app exited after {0:0.0} s with code {1} (0x{1:X8}) ($label)" -f $started.Elapsed.TotalSeconds, $app.ExitCode) $decides
        Show-Events $lastEvent $decides $label
        return
    }
    Say "alive after 45 s ($label)"

    $windows = @([SmokeNative]::TopLevel($pidApp))
    foreach ($w in $windows) { Say "  window: $w" }
    if ((Get-MainWindows $pidApp).Count -eq 0) { Problem "no visible top-level window after 45 s ($label)" $decides }
    Save-Screen "app-$label-45s"

    $tree = @(Get-Descendants ([int]$pidApp))
    $webviews = @($tree | Where-Object { $_.Name -eq 'msedgewebview2.exe' })
    Say "descendant processes: $($tree.Count), of them msedgewebview2.exe: $($webviews.Count)"
    foreach ($p in $tree) {
        $type = if ($p.CommandLine -match '--type=(\S+)') { $Matches[1] } else { 'main' }
        Say "  $($p.Name) pid $($p.ProcessId) (parent $($p.ParentProcessId)) $type"
    }

    Section "Second start ($label)"
    $before = @(Get-Process sona-desktop -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    $second = & $launch
    $seen = @{}
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    while ($watch.Elapsed.TotalSeconds -lt 15) {
        foreach ($p in @(Get-Process sona-desktop -ErrorAction SilentlyContinue)) {
            if ($before -notcontains $p.Id -and -not $seen.ContainsKey($p.Id)) {
                $seen[$p.Id] = $watch.Elapsed.TotalSeconds
                Say ('  a new sona-desktop.exe, pid {0}, seen after {1:0.0} s' -f $p.Id, $watch.Elapsed.TotalSeconds)
            }
        }
        if ($second -and $second.HasExited) { break }
        Start-Sleep -Milliseconds 100
    }
    if ($second) {
        if ($second.HasExited) {
            Say ('second instance (pid {0}) exited after {1:0.0} s with code {2}' -f $second.Id, $watch.Elapsed.TotalSeconds, $second.ExitCode)
        } else {
            Say "second instance (pid $($second.Id)) is STILL RUNNING after 15 s"
        }
    }
    Start-Sleep -Seconds 2
    $running = @(Get-Process sona-desktop -ErrorAction SilentlyContinue)
    Say "sona-desktop.exe processes now: $($running.Count) ($(($running | ForEach-Object { $_.Id }) -join ', ')); first instance alive: $(-not $app.HasExited)"
    if ($app.HasExited) { Problem "the first instance died when started a second time ($label)" $decides }
    Save-Screen "app-$label-after-second-start"

    Section "Close the window as a user would ($label)"
    # To the main window only, as its close button would.
    foreach ($w in @(Get-MainWindows $pidApp | Select-Object -First 1)) {
        [void][SmokeNative]::PostMessage($w.Handle, 0x0010 <# WM_CLOSE #>, [IntPtr]::Zero, [IntPtr]::Zero)
        Say "  WM_CLOSE sent to $w"
    }
    $watch.Restart()
    while ($watch.Elapsed.TotalSeconds -lt 10 -and -not $app.HasExited) { Start-Sleep -Milliseconds 200 }
    if ($app.HasExited) {
        Say ('the app exited {0:0.0} s after WM_CLOSE with code {1}' -f $watch.Elapsed.TotalSeconds, $app.ExitCode)
    } else {
        $left = @(Get-MainWindows $pidApp)
        Say "10 s after WM_CLOSE the app is still running with $($left.Count) visible window(s) (closed to the tray?)"
        foreach ($w in @([SmokeNative]::TopLevel($pidApp))) { Say "  window: $w" }
        Save-Screen "app-$label-after-close"
    }

    Section "End ($label)"
    foreach ($p in @(Get-Process sona-desktop -ErrorAction SilentlyContinue)) {
        try { $null = $p.Handle } catch { }
        Stop-Process -Id $p.Id -Force
        $p.WaitForExit(10000) | Out-Null
        Say ('ended sona-desktop.exe pid {0} (TerminateProcess): exit code {1} (0x{1:X8})' -f $p.Id, $p.ExitCode)
    }
    if ($app.HasExited) { Say ('first instance exit code: {0} (0x{0:X8})' -f $app.ExitCode) }
    Start-Sleep -Seconds 2
    $leftovers = @(Get-Process msedgewebview2 -ErrorAction SilentlyContinue)
    Say "msedgewebview2.exe processes left after the end: $($leftovers.Count)"
    Show-Events $lastEvent $decides $label
}

# --- Install ----------------------------------------------------------------------------

Section 'Machine'
$cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
Say "Windows $($cv.CurrentBuild).$($cv.UBR) $($cv.EditionID); this script runs at $([SmokeNative]::Integrity([uint32]$PID))"
$webview = Get-WebView2
Say "WebView2 runtime before the install: $(if ($webview) { $webview } else { 'none' })"
$edge = (Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{56EB18F8-B008-4CBD-B6D2-8C97FE7E9062}' -ErrorAction SilentlyContinue).pv
Say "Edge browser: $(if ($edge) { $edge } else { 'none' })"

Section 'Install'
$installer = Get-ChildItem $PSScriptRoot -Filter '*_x64-setup.exe' | Select-Object -First 1
if (-not $installer) { Say 'FAIL: no installer in the payload'; exit 1 }
Say "installer: $($installer.Name), $($installer.Length) bytes, Authenticode: $((Get-AuthenticodeSignature $installer.FullName).Status)"

# Runs the installer with `$arguments` and says what it started and how it ended.
# Returns the exit code, or $null if it was still running after `$limit` seconds (and
# was then ended).
function Invoke-Installer([string]$arguments, [int]$limit, [double]$screenshotAt = -1) {
    $existing = @(Get-Process | ForEach-Object { $_.Id })
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    $setup = Start-Process $installer.FullName -ArgumentList $arguments -PassThru
    $null = $setup.Handle
    $seen = @{}
    $name = "installer-$($arguments -replace '[^A-Za-z]', '')"
    while (-not $setup.WaitForExit(250) -and $watch.Elapsed.TotalSeconds -lt $limit) {
        if ($screenshotAt -ge 0 -and $watch.Elapsed.TotalSeconds -ge $screenshotAt) {
            $dialogs = @([SmokeNative]::TopLevel([uint32]$setup.Id) | Where-Object { $_.Visible })
            foreach ($w in $dialogs) { Say "  installer window: $w" }
            Save-Screen "$name-$([int]$screenshotAt)s"
            # The installer's log is behind its "Show details" button.
            foreach ($w in $dialogs) {
                $button = [SmokeNative]::FindChild($w.Handle, 'Show details')
                if ($button -ne [IntPtr]::Zero) {
                    [void][SmokeNative]::PostMessage($button, 0x00F5 <# BM_CLICK #>, [IntPtr]::Zero, [IntPtr]::Zero)
                    Start-Sleep -Seconds 1
                    Save-Screen "$name-details"
                }
            }
            $screenshotAt = -1
        }
        foreach ($p in @(Get-Process)) {
            if ($existing -notcontains $p.Id -and -not $seen.ContainsKey($p.Name)) {
                $seen[$p.Name] = $true
                Say ('  started meanwhile: {0} (+{1:0.0} s)' -f $p.Name, $watch.Elapsed.TotalSeconds)
            }
        }
    }
    if (-not $setup.HasExited) {
        foreach ($w in @([SmokeNative]::TopLevel([uint32]$setup.Id) | Where-Object { $_.Visible })) { Say "  installer window: $w" }
        Save-Screen "$name-end"
        Stop-Process -Id $setup.Id -Force
        Say ('installer {0}: still running after {1} s, ended' -f $arguments, $limit)
        return $null
    }
    Say ('installer {0}: exit code {1} after {2:0.0} s' -f $arguments, $setup.ExitCode, $watch.Elapsed.TotalSeconds)
    return $setup.ExitCode
}

function Find-App {
    $entries = @(Get-ChildItem 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall', 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall' -ErrorAction SilentlyContinue |
        Get-ItemProperty | Where-Object { $_.DisplayName -like 'Sona*' })
    $found = $null
    foreach ($e in $entries) {
        $location = "$($e.InstallLocation)".Trim('"')
        Say "registered: $($e.DisplayName) $($e.DisplayVersion), InstallLocation '$location' ($($e.PSPath -replace '^.*::', ''))"
        if ($location -and (Test-Path (Join-Path $location 'sona-desktop.exe'))) { $found = Join-Path $location 'sona-desktop.exe' }
    }
    if (-not $found) {
        $found = Get-ChildItem $env:LOCALAPPDATA, $env:ProgramFiles -Recurse -Filter sona-desktop.exe -ErrorAction SilentlyContinue |
            Select-Object -First 1 -ExpandProperty FullName
    }
    return $found
}

# 1. As it comes: silent, as an administrator deploying it would (the app's own updater
# uses /P /R instead). If the installer provides WebView2 itself, this is the install.
$code = Invoke-Installer '/S' 600
$exe = Find-App
$webview = Get-WebView2
Say "after the silent install: app $(if ($exe) { 'installed' } else { 'NOT installed' }); WebView2: $(if ($webview) { $webview } else { 'none' })"

if (-not $exe -and -not $webview) {
    # The installer gave up without WebView2. Its passive mode (a progress window, no
    # questions) shows why; a screenshot keeps it.
    Say 'PROBLEM (reported; WebView2 is provisioned next and the install retried): without WebView2 the installer does not install'
    $null = Invoke-Installer '/P' 20 1.5

    # Microsoft's Evergreen bootstrapper, as a user without WebView2 would get it.
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $bootstrapper = Join-Path $env:TEMP 'MicrosoftEdgeWebview2Setup-gate.exe'
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    Invoke-WebRequest 'https://go.microsoft.com/fwlink/p/?LinkId=2124703' -OutFile $bootstrapper -UseBasicParsing
    $signature = Get-AuthenticodeSignature $bootstrapper
    Say ('WebView2 bootstrapper from Microsoft: {0} bytes in {1:0.0} s, {2}, {3}' -f (Get-Item $bootstrapper).Length,
        $watch.Elapsed.TotalSeconds, $signature.Status, $signature.SignerCertificate.Subject)
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
        Say 'FAIL: the WebView2 bootstrapper is not signed by Microsoft'
        exit 1
    }
    $watch.Restart()
    $bootstrap = Start-Process $bootstrapper -ArgumentList '/silent', '/install' -PassThru
    $null = $bootstrap.Handle
    if (-not $bootstrap.WaitForExit(600000)) { Say 'FAIL: the WebView2 bootstrapper did not finish within 10 minutes'; exit 1 }
    $webview = Get-WebView2
    Say ('WebView2 bootstrapper: exit code {0} after {1:0.0} s; WebView2 now: {2}' -f $bootstrap.ExitCode, $watch.Elapsed.TotalSeconds,
        $(if ($webview) { $webview } else { 'none' }))
    if (-not $webview) { Say 'FAIL: WebView2 could not be installed'; exit 1 }

    # 2. Silent again, now that WebView2 is there. This one has to work.
    $code = Invoke-Installer '/S' 600
    $exe = Find-App
}
if ($code -ne 0) { $failures.Add("the installer exited with $code"); Say "FAIL: the installer exited with $code" }
if (-not $exe) {
    Say 'FAIL: sona-desktop.exe is nowhere after the install'
    exit 1
}
Say "app: $exe ($((Get-Item $exe).VersionInfo.FileVersion))"
foreach ($p in @(Get-Process sona-desktop -ErrorAction SilentlyContinue)) {
    Say "the installer left the app running (pid $($p.Id)); ending it before the test"
    Stop-Process -Id $p.Id -Force
}

# Where the app keeps its data, and anything else it creates at the top of the
# profile folders.
$baseline = @{}
foreach ($base in $env:APPDATA, $env:LOCALAPPDATA) {
    $baseline[$base] = @(Get-ChildItem $base -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
}

# --- Start it -----------------------------------------------------------------------------

$elevated = {
    $p = Start-Process $exe -WorkingDirectory (Split-Path $exe) -PassThru
    $null = $p.Handle
    $p
}
Invoke-Smoke 'elevated' $elevated $true

$Roots = @(Join-Path $env:APPDATA $Identifier) + @(Join-Path $env:LOCALAPPDATA $Identifier)
foreach ($base in $env:APPDATA, $env:LOCALAPPDATA) {
    foreach ($name in @(Get-ChildItem $base -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })) {
        $path = Join-Path $base $name
        if ($baseline[$base] -notcontains $name -and $Roots -notcontains $path) { $Roots += $path }
    }
}
Section 'Data the app created (names only)'
Show-DataFiles

# The same at medium integrity, through medium.exe (the token UAC gives a user's programs).
$medium = {
    $env:SONA_EXE = $exe
    $since = Get-Date
    # Waited for as a process, not through a pipe: the app inherits medium.exe's
    # handles, so a pipe from it would stay open for as long as the app runs.
    $launcher = Start-Process (Join-Path $PSScriptRoot 'medium.exe') -ArgumentList "`"$(Join-Path $PSScriptRoot 'start-medium.cmd')`"" -NoNewWindow -PassThru
    $null = $launcher.Handle
    if (-not $launcher.WaitForExit(30000)) { Say '  medium.exe did not return within 30 s' }
    $deadline = (Get-Date).AddSeconds(10)
    $p = $null
    while (-not $p -and (Get-Date) -lt $deadline) {
        $p = Get-Process sona-desktop -ErrorAction SilentlyContinue | Where-Object { $_.StartTime -ge $since.AddSeconds(-1) } |
            Sort-Object StartTime | Select-Object -First 1
        if (-not $p) { Start-Sleep -Milliseconds 100 }
    }
    if ($p) { try { $null = $p.Handle } catch { } }
    $p
}
Invoke-Smoke 'medium' $medium $false

Section 'Data after both runs (names only)'
Show-DataFiles

Section 'Verdict'
if ($failures.Count -gt 0) {
    Say "SMOKE TEST FAILED ($($failures.Count)):"
    $failures | ForEach-Object { Say "  - $_" }
    exit 1
}
Say 'SMOKE TEST PASSED: installed, started, alive after 45 s with a visible window, no Application Error event'
exit 0
