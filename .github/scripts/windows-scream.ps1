# Gives a Windows runner, which has no sound card, an output device: the Scream virtual
# sound card, installed the way spytify's CI does it, and the audio service restarted so
# that it takes the device. Used by .github/workflows/windows.yml.
#
# The archive is pinned by hash: this installs a kernel driver.
$ErrorActionPreference = 'Stop'
$zip = Join-Path $env:RUNNER_TEMP 'Scream3.6.zip'
$dir = Join-Path $env:RUNNER_TEMP 'Scream'
Invoke-WebRequest https://github.com/duncanthrax/scream/releases/download/3.6/Scream3.6.zip -OutFile $zip
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
if ($hash -ne '25EA5E778B4E6995A98D448B9B5F6D321F681663F1AEEEC69D8E63183D008B19') {
  throw "Scream3.6.zip hashes to $hash, not what it did when this was written"
}
Expand-Archive -Path $zip -DestinationPath $dir -Force
$sys = Get-ChildItem -Path $dir -Recurse -Filter Scream.sys | Select-Object -First 1
$inf = Join-Path $sys.DirectoryName 'Scream.inf'
$devcon = Get-ChildItem -Path $dir -Recurse -Filter devcon.exe | Select-Object -First 1
# Trusting the driver's signer keeps Windows from asking before it installs, with nobody
# there to answer.
$cert = (Get-AuthenticodeSignature $sys.FullName).SignerCertificate
$store = [System.Security.Cryptography.X509Certificates.X509Store]::new('TrustedPublisher', 'LocalMachine')
$store.Open('ReadWrite'); $store.Add($cert); $store.Close()
Push-Location $sys.DirectoryName
& $devcon.FullName install $inf '*Scream'
Pop-Location
# The service takes the new device when it starts again, and on these images it
# sometimes refuses to, the first time or two.
Stop-Service -Name Audiosrv -Force -ErrorAction SilentlyContinue
for ($i = 1; $i -le 10; $i++) {
  try { Start-Service -Name Audiosrv -ErrorAction Stop; break }
  catch { Write-Host "Windows Audio did not start ($i): $($_.Exception.Message)"; Start-Sleep -Seconds 3 }
}
if ((Get-Service -Name Audiosrv).Status -ne 'Running') { throw 'Windows Audio is not running' }
# The install returns before the endpoint exists.
for ($i = 0; $i -lt 30; $i++) {
  if (Get-PnpDevice -Class AudioEndpoint -Status OK -ErrorAction SilentlyContinue) { break }
  Start-Sleep -Seconds 1
}
Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue | Format-Table FriendlyName, Status, InstanceId
