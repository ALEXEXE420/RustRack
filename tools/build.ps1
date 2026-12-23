# Baut Client und Agent und legt beides als eine Datei in dist\ ab.
#   tools\build.ps1          Release
#   tools\build.ps1 -Dev     schneller Debug-Build (target\debug\rustrack.exe)
param([switch]$Dev)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
# Der GPUI-Fork legt genau diese Rust-Version fest; das MSVC-Ziel braucht die Visual Studio Build Tools.
$tc = '+1.100.0-x86_64-pc-windows-msvc'

# Sonst stünde der Windows-User aus Pfaden wie C:\Users\...\.cargo in den fertigen Programmen
$hide = foreach ($target in 'x86_64-pc-windows-msvc', 'x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl') {
    '--config'
    "target.$target.rustflags=['--remap-path-prefix=$env:USERPROFILE=home']"
}

cargo $tc build @hide --release -p rustrack-agent --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl
if ($LASTEXITCODE) { exit $LASTEXITCODE }

if ($Dev) {
    # Beim Entwickeln liegt der Agent daneben, dann muss der Client für einen neuen Agent nicht neu gebaut werden
    cargo $tc build -p rustrack
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    New-Item -ItemType Directory -Force 'target\debug\agent' | Out-Null
    foreach ($arch in 'x86_64', 'aarch64') {
        Copy-Item "target\$arch-unknown-linux-musl\release\rustrack-agent" "target\debug\agent\rustrack-agent-$arch" -Force
    }
    Write-Host 'Fertig: target\debug'
} else {
    $env:RUSTRACK_EMBED_AGENTS = '1'
    try { cargo $tc build @hide --release -p rustrack } finally { Remove-Item Env:RUSTRACK_EMBED_AGENTS }
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    New-Item -ItemType Directory -Force dist | Out-Null
    # Läuft RustRack noch (auch als --mcp für einen KI-Assistenten), ist die Datei gesperrt, lässt sich aber beiseitelegen.
    # RustRack räumt die alten Fassungen beim Start weg.
    Remove-Item 'dist\RustRack.exe*.alt' -Force -ErrorAction SilentlyContinue
    if (Test-Path 'dist\RustRack.exe') { Move-Item 'dist\RustRack.exe' "dist\RustRack.exe.$PID.alt" }
    Copy-Item 'target\release\rustrack.exe' 'dist\RustRack.exe' -Force
    Remove-Item 'dist\RustRack.exe*.alt' -Force -ErrorAction SilentlyContinue
    Write-Host 'Fertig: dist\RustRack.exe'
}
