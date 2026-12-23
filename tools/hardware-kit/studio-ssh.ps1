param(
  [Parameter(Mandatory=$true)][string]$HostName,
  [Parameter(Mandatory=$true)][string]$Checkout,
  [int]$LocalPort = 8840
)

$ErrorActionPreference = 'Stop'
$remote = ssh -T -o BatchMode=yes $HostName "cd '$Checkout' && cargo xtask studio --browser 127.0.0.1:$LocalPort --json" | ConvertFrom-Json
$tunnel = Start-Process ssh -ArgumentList @('-N','-o','ExitOnForwardFailure=yes','-L',"127.0.0.1:$LocalPort`:127.0.0.1:$($remote.port)",$HostName) -PassThru
try {
  Start-Sleep -Milliseconds 500
  $url = "http://localhost:$LocalPort/#pair=$($remote.ticket)"
  Write-Output "打开 TGOS Studio: $url"
  Write-Output "关闭转发: Stop-Process -Id $($tunnel.Id)"
  Start-Process $url
  Wait-Process -Id $tunnel.Id
} finally {
  if (!$tunnel.HasExited) { Stop-Process -Id $tunnel.Id }
}
