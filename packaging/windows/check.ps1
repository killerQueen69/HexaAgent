[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)][string]$Installer,
  [string]$SigningThumbprint
)

$ErrorActionPreference = "Stop"
$setup = (Resolve-Path -LiteralPath $Installer).Path
function Assert-Signed([string]$Path) {
  $signature = Get-AuthenticodeSignature -LiteralPath $Path
  if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -ne $SigningThumbprint) {
    throw "Expected a valid Authenticode signature: $Path ($($signature.Status))"
  }
}
if ($SigningThumbprint) { Assert-Signed $setup }
$app = Join-Path $env:LOCALAPPDATA 'HexaAgent'
$startup = Join-Path ([Environment]::GetFolderPath('Startup')) 'HexaAgent.lnk'
$config = Join-Path $app 'config.toml'
if ((Test-Path $app) -or (Test-Path $startup)) { throw 'Expected a clean runner' }
New-Item -ItemType Directory $app | Out-Null
Set-Content $config '# Preserve this test config'
$arguments = '/SP-', '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'
$installed = Start-Process $setup -ArgumentList ($arguments + '/TASKS=startwithwindows') -Wait -PassThru
if ($installed.ExitCode -ne 0) { throw "Setup failed: $($installed.ExitCode)" }
foreach ($file in 'hexa-agent.exe', 'hexa-agent.ico', 'LICENSE.txt', 'THIRD-PARTY-NOTICES.txt', 'PAWNIO-COPYING.txt') {
  if (!(Test-Path (Join-Path $app $file))) { throw "Setup omitted $file" }
}
if ($SigningThumbprint) {
  Assert-Signed (Join-Path $app 'hexa-agent.exe')
  Assert-Signed (Join-Path $app 'unins000.exe')
}
Add-Type @'
using System;
using System.Runtime.InteropServices;

public static class ExecutableIcons {
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    public static extern uint ExtractIconEx(string file, int index, IntPtr large, IntPtr small, uint count);
}
'@
$appIconCount = [ExecutableIcons]::ExtractIconEx((Join-Path $app 'hexa-agent.exe'), -1, [IntPtr]::Zero, [IntPtr]::Zero, 0)
if ($appIconCount -ne 1) { throw 'Expected one embedded application icon in hexa-agent.exe' }
$versionOutput = (& (Join-Path $app 'hexa-agent.exe') --version | Out-String).Trim()
if ($versionOutput -notmatch '^hexa-agent \d+\.\d+\.\d+$') {
  throw "Unexpected --version output: '$versionOutput'"
}

# Smoke-test the sensor pipe server, including recovery from a stalled read-only client.
$sensorProc = Start-Process (Join-Path $app 'hexa-agent.exe') -ArgumentList '--sensor-service' -PassThru -WindowStyle Hidden
try {
  $stalled = [System.IO.Pipes.NamedPipeClientStream]::new('.', 'HexaAgentSensors', [System.IO.Pipes.PipeDirection]::In)
  $connected = $false
  for ($i = 0; $i -lt 20; $i++) {
    try {
      $stalled.Connect(150)
      $connected = $true
      break
    } catch {
      Start-Sleep -Milliseconds 100
    }
  }
  if (-not $connected) { throw 'Could not connect to HexaAgentSensors pipe' }
  try {
    # Do not read from $stalled; verify the server evicts it and serves the next client.
    $client = [System.IO.Pipes.NamedPipeClientStream]::new('.', 'HexaAgentSensors', [System.IO.Pipes.PipeDirection]::In)
    try {
      $client.Connect(10000)
      $buf = New-Object byte[] 16
      $offset = 0
      while ($offset -lt 16) {
        $n = $client.Read($buf, $offset, 16 - $offset)
        if ($n -le 0) { break }
        $offset += $n
      }
      if ($offset -ne 16) { throw "Expected 16-byte sensor sample, got $offset bytes" }
    } finally {
      $client.Dispose()
    }
  } finally {
    $stalled.Dispose()
  }
} finally {
  if ($sensorProc -and -not $sensorProc.HasExited) {
    Stop-Process -Id $sensorProc.Id -Force
    $sensorProc.WaitForExit(5000) | Out-Null
  }
}
if (!(Test-Path $startup)) { throw 'Setup omitted the optional startup shortcut' }
$updated = Start-Process $setup -ArgumentList ($arguments + '/MERGETASKS=!startwithwindows') -Wait -PassThru
if ($updated.ExitCode -ne 0 -or (Test-Path $startup)) { throw 'Setup did not remove the deselected startup shortcut' }
$uninstalled = Start-Process (Join-Path $app 'unins000.exe') -ArgumentList $arguments[1..3] -Wait -PassThru
if ($uninstalled.ExitCode -ne 0 -or (Test-Path (Join-Path $app 'hexa-agent.exe'))) {
  throw 'Uninstall failed'
}
if ((Get-Content $config) -ne '# Preserve this test config') { throw 'Setup or uninstall changed the user config' }
