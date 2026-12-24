# Veröffentlicht eine neue Version als GitHub Release. Die Versionsnummer steht in Cargo.toml.
#   tools\release.ps1 -Repo besitzer/name   beim ersten Mal: Repo eintragen und Signierschlüssel anlegen
#   tools\release.ps1                        alles hier testen und bauen
#   tools\release.ps1 -Publish               Tag hochladen, GitHub baut daraus, hier unterschreiben (braucht die GitHub CLI: gh auth login)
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

if (-not $Publish) {
    & "$PSScriptRoot\test.ps1"
    & "$PSScriptRoot\build.ps1"
    Assert-Ok 'Build'
    Write-Host "Bereit: Version $version fuer $repo. Veroeffentlichen: tools\release.ps1 -Publish"
    exit
}
if (git status --porcelain) { throw 'Es gibt noch nicht gesicherte Aenderungen.' }
$tag = "v$version"
git push origin "HEAD:main"
Assert-Ok 'Hochladen'
git tag $tag
Assert-Ok 'Tag anlegen'
git push origin $tag
Assert-Ok 'Tag hochladen'

# GitHub baut aus dem Tag und legt eine Vorabversion mit den Zips an
$run = $null
foreach ($i in 1..30) {
    Start-Sleep 4
    $run = gh run list --repo $repo --workflow release.yml --branch $tag --limit 1 --json databaseId --jq '.[0].databaseId'
    if ($run) { break }
}
if (-not $run) { throw 'GitHub hat den Bau nicht gestartet.' }
gh run watch $run --repo $repo --exit-status --interval 20 | Out-Null
Assert-Ok "Bau auf GitHub ($run)"

# Fuer die eingebaute Update-Suche: dieselbe Datei wie im Zip, hier unterschrieben
$dir = "dist\$tag"
New-Item -ItemType Directory -Force $dir | Out-Null
gh release download $tag --repo $repo --pattern "rustrack-$version-x64.zip" --dir $dir --clobber
Assert-Ok 'Zip laden'
Expand-Archive "$dir\rustrack-$version-x64.zip" "$dir\zip" -Force
$asset = "$dir\RustRack-windows-x86_64.exe"
Copy-Item "$dir\zip\rustrack.exe" $asset -Force
cargo $tc run -q -p rustrack --example sign -- sign $key $version $asset
Assert-Ok 'Unterschreiben'
gh release upload $tag $asset "$asset.sig" --repo $repo --clobber
Assert-Ok 'Unterschriebene Datei hochladen'
gh release edit $tag --repo $repo --prerelease=false --latest
Assert-Ok 'Veroeffentlichen'
