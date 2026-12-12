[CmdletBinding()]
param(
    [ValidateSet('all','alpine','starry')][string]$Platform = 'all',
    [ValidateSet('all','offline','run','tui')][string]$Scenario = 'all',
    [switch]$Mock,
    [switch]$InitCredentials
)
$ErrorActionPreference = 'Stop'
$utf8 = New-Object Text.UTF8Encoding($false)
$credentialFile = Join-Path $env:LOCALAPPDATA 'tgoskits/opencode/provider.env'
if ($InitCredentials) {
    if (!(Test-Path -LiteralPath $credentialFile)) {
        [IO.Directory]::CreateDirectory((Split-Path $credentialFile)) | Out-Null
        [IO.File]::WriteAllText($credentialFile, "DASHSCOPE_API_KEY=" + [Environment]::NewLine, $utf8)
    }
    Write-Output $credentialFile
    return
}

function Invoke-Docker {
    & docker @args
    if ($LASTEXITCODE -ne 0) { throw "Docker command failed (exit $LASTEXITCODE)" }
}

function Get-KvmDevice($image) {
    $ErrorActionPreference = 'Continue'
    'quit' | docker run --rm -i --device /dev/kvm --entrypoint qemu-system-x86_64 $image -machine q35,accel=kvm -cpu host -nodefaults -display none -S -monitor stdio 2>$null | Out-Null
    if ($LASTEXITCODE -eq 0) { '--device'; '/dev/kvm' }
}

$repo = (Resolve-Path "$PSScriptRoot/../../..").Path
$base = Join-Path $repo 'target/opencode'
$id = [Guid]::NewGuid().ToString('N').Substring(0,10)
$name = "starry-opencode-$id"
$logs = Join-Path $base "runs/$id"
$assets = Join-Path $base 'assets'
$null = [IO.Directory]::CreateDirectory($logs)
$null = [IO.Directory]::CreateDirectory($assets)
$toolchain = 'ghcr.io/rcore-os/tgoskits-container@sha256:7f31f7eb18ec416414389fb48d748f18fd4768f8f772e6b944dd5a5bd0f5b8f4'
$alpine = 'alpine@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f'
$commit = git -C $repo rev-parse HEAD
if ($LASTEXITCODE -ne 0) { throw 'Cannot identify source commit' }
$cases = if ($Scenario -eq 'all') { 'offline','run','tui' } else { @($Scenario) }
$platforms = if ($Platform -eq 'all') { 'alpine','starry' } else { @($Platform) }
$backend = 'offline'
$failed = @()
Write-Host "Source $commit. Logs $logs"
try {
    $devices = @()
    if ($platforms -contains 'starry') { $devices = @(Get-KvmDevice $toolchain) }
    Invoke-Docker run -d --rm --name $name @devices --platform linux/amd64 -w /work -v "${base}:/data" -v "${logs}:/logs" -v "${PSScriptRoot}:/app:ro" -v tgoskits-opencode-target:/work/target -v tgoskits-opencode-cargo:/opt/cargo --entrypoint sleep $toolchain infinity | Out-Null
    # Use the same verified archive for both environments.
    Invoke-Docker exec $name bash -ec 'export OPENCODE_ASSETS=/data/assets STARRY_OVERLAY_DIR=/tmp/offline STARRY_APP_DIR=/app; bash /app/prebuild.sh; cp /tmp/offline/usr/local/bin/opencode /data/assets/opencode'
    Invoke-Docker run --rm --platform linux/amd64 -v "${assets}:/assets" -v "${PSScriptRoot}:/app:ro" $alpine sh -ec 'apk add --no-cache tmux jq libstdc++ libgcc && sh /app/pack-tools.sh /assets/tools'
    if ($platforms -contains 'starry') {
        $archive = Join-Path $logs 'source.tar'
        git -C $repo archive --format=tar "--output=$archive" $commit
        if ($LASTEXITCODE -ne 0) { throw 'Source archive failed' }
        Invoke-Docker exec $name tar -xf /logs/source.tar -C /work
        Remove-Item -LiteralPath $archive
    }
    if ($cases -contains 'run' -or $cases -contains 'tui') {
        $key = $env:DASHSCOPE_API_KEY
        if (!$key -and (Test-Path -LiteralPath $credentialFile)) {
            $line = Get-Content -LiteralPath $credentialFile | Where-Object { $_ -match '^DASHSCOPE_API_KEY=.' } | Select-Object -First 1
            if ($line) { $key = $line.Substring('DASHSCOPE_API_KEY='.Length).Trim() }
        }
        if (!$Mock -and $key) {
            $key | docker exec -i $name sh -c 'umask 077; cat > /dev/shm/opencode-key'
            if ($LASTEXITCODE -ne 0) { throw 'Credential injection failed' }
        }
        Invoke-Docker exec -d $name sh -c 'exec python3 -u /app/provider.py > /logs/provider.log 2>&1'
        $backend = Invoke-Docker exec $name curl -fsS --retry 45 --retry-delay 2 --retry-connrefused http://127.0.0.1:18096/health
    }
    foreach ($system in $platforms) {
        foreach ($case in $cases) {
            $logName = "$system-$case.log"
            $log = Join-Path $logs $logName
            $used = if ($case -eq 'offline') { 'offline' } else { $backend }
            Write-Host "Running $system $case ($used)"
            if ($system -eq 'alpine') {
                $net = if ($case -eq 'offline') { 'none' } else { "container:$name" }
                & docker run --rm --platform linux/amd64 --network $net -v "${assets}/tools:/opt/opencode:ro" -v "${assets}/opencode:/usr/local/bin/opencode:ro" -v "${PSScriptRoot}:/app:ro" -v "${logs}:/logs" -e "OPENCODE_CASE=$case" -e OPENCODE_TEST_URL=http://127.0.0.1:18096/v1 $alpine sh -c 'exec timeout 600 sh /app/guest.sh "$OPENCODE_CASE" > /logs/alpine-"$OPENCODE_CASE".log 2>&1'
            } else {
                & docker exec -e "OPENCODE_CASE=$case" -e OPENCODE_ASSETS=/data/assets -e TGOS_IMAGE_DOWNLOAD_DIR=/data/cache $name bash /app/starry.sh
            }
            $rc = $LASTEXITCODE
            $passed = ($rc -eq 0) -and (Test-Path $log) -and (Select-String -Quiet -Path $log -Pattern "^OPENCODE_${case}_PASS\s*$")
            $status = if ($passed) { 'PASS' } else { 'FAIL' }
            [IO.File]::AppendAllText((Join-Path $logs 'results.tsv'), "$commit $system $case $used $status exit=$rc $logName" + [Environment]::NewLine, $utf8)
            if (!$passed) { $failed += "$system/$case" }
        }
    }
} finally {
    & docker stop -t 1 $name | Out-Null
}
if ($failed.Count) { throw "Failed: $($failed -join ', '). See $logs" }
