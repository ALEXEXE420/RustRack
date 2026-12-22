# Veröffentlicht eine neue Version als GitHub Release. Die Versionsnummer steht in Cargo.toml.
#   tools\release.ps1 -Repo besitzer/name   beim ersten Mal: Repo eintragen und Signierschlüssel anlegen
#   tools\release.ps1                        bauen, testen, unterschreiben; zeigt am Ende, was veröffentlicht würde
#   tools\release.ps1 -Publish               dasselbe, danach hochladen (braucht die GitHub CLI: gh auth login)
param([string]$Repo, [switch]$Publish)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$tc = '+1.100.0-x86_64-pc-windows-msvc'
$key = Join-Path $env:APPDATA 'RustRack\release.key'
$conf = 'client\update.conf'
function Assert-Ok($what) { if ($LASTEXITCODE) { throw "$what fehlgeschlagen" } }

if ($Repo) {
    if ($Repo -notmatch '^[\w.-]+/[\w.-]+$') { throw 'Repo bitte als besitzer/name angeben.' }
    if (Test-Path $key) {
        $public = ((Get-Content $conf) -match '^key=') -replace '^key=', ''
        if (-not $public) { throw "$key gibt es schon, aber der oeffentliche Schluessel fehlt in $conf." }
    } else {
        New-Item -ItemType Directory -Force (Split-Path $key) | Out-Null
        $public = cargo $tc run -q -p rustrack --example sign -- keygen $key
        Assert-Ok 'Schluessel anlegen'
    }
    [IO.File]::WriteAllText((Resolve-Path $conf), "repo=$Repo`nkey=$public`n")
    Write-Host "Eingetragen. Den geheimen Schluessel unbedingt sichern: $key"
    Write-Host 'Ohne ihn bekommen vorhandene Installationen keine Updates mehr, und niemand sonst darf ihn haben.'
    exit
}
if (-not (Test-Path $key)) { throw 'Zuerst einrichten: tools\release.ps1 -Repo besitzer/name' }
$repo = ((Get-Content $conf) -match '^repo=') -replace '^repo=', ''
$version = ([regex]'(?m)^version = "(\d+\.\d+\.\d+)"').Match((Get-Content Cargo.toml -Raw)).Groups[1].Value
if (-not $version) { throw 'Keine Version in Cargo.toml gefunden.' }

& "$PSScriptRoot\test.ps1"
& "$PSScriptRoot\build.ps1"
Assert-Ok 'Build'
$asset = 'dist\RustRack-windows-x86_64.exe'
Copy-Item 'dist\RustRack.exe' $asset -Force
cargo $tc run -q -p rustrack --example sign -- sign $key $version $asset
Assert-Ok 'Unterschreiben'
Write-Host "Bereit: Version $version fuer $repo ($asset und $asset.sig)"
if ($Publish) {
    gh release create "v$version" $asset "$asset.sig" --repo $repo --title "RustRack $version" --generate-notes
    Assert-Ok 'Veroeffentlichen'
}
