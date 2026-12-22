# Alle Tests: Logik, dann der ganze Weg gegen einen frischen Linux-Server im Container (braucht Docker und Python).
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$tc = '+1.100.0-x86_64-pc-windows-msvc'
function Assert-Ok($what) { if ($LASTEXITCODE) { throw "$what fehlgeschlagen" } }

& "$PSScriptRoot\build.ps1" -Dev
Assert-Ok 'Build'
cargo $tc test -p rustrack-shared -p rustrack
Assert-Ok 'Tests'

docker build -q -t rustrack-test tools\testserver | Out-Null
Assert-Ok 'Testserver bauen'
$box = 'rustrack-ci'
try {
    & "$PSScriptRoot\testserver\start.ps1" $box 2223
    Assert-Ok 'Testserver starten'
    $unit = cargo $tc test -p rustrack-agent --target x86_64-unknown-linux-musl --no-run --message-format=json | ForEach-Object { ($_ | ConvertFrom-Json).executable } | Where-Object { $_ }
    Assert-Ok 'Agent-Tests bauen'
    docker cp -q $unit "${box}:/root/unit"
    docker exec $box /root/unit
    Assert-Ok 'Agent-Tests'
    docker exec -d -u alex $box sleep 3600
    $env:RUSTRACK_AGENT_DIR = (Resolve-Path 'target\debug\agent').Path
    cargo $tc test -p rustrack live_tests::from_unknown -- --ignored
    Assert-Ok 'Live-Test'
    python tools\testserver\agent_test.py $box
    Assert-Ok 'Agent-Test'
} finally {
    Remove-Item Env:RUSTRACK_AGENT_DIR -ErrorAction SilentlyContinue
    docker rm -f $box | Out-Null
}
Write-Host 'Alle Tests bestanden.'
