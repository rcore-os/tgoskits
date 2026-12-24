param(
  [Parameter(Mandatory=$true)][ValidatePattern('^[a-zA-Z0-9_.@][a-zA-Z0-9._@-]*$')][string]$HostName,
  [Parameter(Mandatory=$true)][ValidatePattern("^/[^'`r`n]*$")][string]$Checkout,
  [ValidateRange(1,65535)][int]$LocalPort = 8840
)

$ErrorActionPreference = 'Stop'
$studio = 'cd ''' + $Checkout + ''' && "${XDG_DATA_HOME:-$HOME/.local/share}/tgos-studio/current/tg-studio" studio'
$info = ssh -T -o BatchMode=yes $HostName "$studio start --json" | ConvertFrom-Json
if ($LASTEXITCODE -or !$info.id) { throw 'Studio startup failed' }
$url = ssh -T -o BatchMode=yes $HostName "$studio ticket --workspace $($info.id) --port $($info.port) --browser 127.0.0.1:$LocalPort"
if ($LASTEXITCODE -or $url -notmatch "^http://127\.0\.0\.1:$LocalPort/#pair=[a-f0-9]{64}$") { throw 'Studio pairing failed' }
$tunnel = Start-Process ssh -ArgumentList @('-NT','-o','BatchMode=yes','-o','ExitOnForwardFailure=yes','-L',"127.0.0.1:$LocalPort`:127.0.0.1:$($info.port)",$HostName) -NoNewWindow -PassThru
try {
  for ($i=0; $i -lt 60 -and !$tunnel.HasExited; $i++) {
    try {
      $id = Invoke-RestMethod "http://127.0.0.1:$LocalPort/identity" -TimeoutSec 2
    } catch {
      Start-Sleep -Milliseconds 150
      continue
    }
    if ($id -ne $info.id -or $tunnel.HasExited) { throw 'Workspace mismatch' }
    Start-Process $url
    Wait-Process -Id $tunnel.Id
    return
  }
  throw 'SSH forwarding failed'
} finally {
  if (!$tunnel.HasExited) { Stop-Process -Id $tunnel.Id }
}
