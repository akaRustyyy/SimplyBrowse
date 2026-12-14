# Publish a SimpleBrowse update.
#   .\release.ps1 -Repo yourname/simplebrowse -Version 0.8.1
# Builds an exe with the update channel baked in, signs it, and writes release\v<ver>\{SimpleBrowse.exe, latest.json}.
# Upload both files to a GitHub release tagged v<ver> (done for you if the GitHub CLI "gh" is installed).
# Every copy built by this script checks https://github.com/<Repo>/releases/latest/download/latest.json
# every 6 hours and installs newer, correctly signed versions by itself.
param(
    [Parameter(Mandatory)][string]$Repo,
    [string]$Version
)
# Not 'Stop': Windows PowerShell 5.1 treats cargo's progress on stderr as an error. Exit codes are checked instead.
$ErrorActionPreference = 'Continue'
$root = $PSScriptRoot
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:CARGO_TARGET_DIR = 'C:\rb-target'
$exe = 'C:\rb-target\release\simplebrowse.exe'

# Signing key: stays on this PC (not OneDrive, not the repo). Anyone holding it can push code to your friends.
$keyDir = "$env:USERPROFILE\.simplebrowse"
$key = "$keyDir\update.key"
if (-not (Test-Path $key)) {
    New-Item -ItemType Directory -Force $keyDir | Out-Null
    $b = New-Object byte[] 32
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($b)
    [IO.File]::WriteAllText($key, (($b | ForEach-Object { $_.ToString('x2') }) -join ''))
    Write-Warning "New signing key: $key  -- back it up somewhere safe. Lose it and installed copies can't be updated; leak it and someone else can."
}

if ($Version) {
    $toml = Get-Content "$root\Cargo.toml" -Raw
    $toml = $toml -replace '(?m)^version = "[^"]+"', "version = `"$Version`""
    [IO.File]::WriteAllText("$root\Cargo.toml", $toml)
}
$ver = ((Get-Content "$root\Cargo.toml") -match '^version = ' | Select-Object -First 1) -replace '^version = "([^"]+)"', '$1'

Push-Location $root
try {
    cargo build --release
    if ($LASTEXITCODE) { throw 'build failed' }
    $pub = (& $exe --pubkey $key | Out-String).Trim()
    if ($pub.Length -ne 64) { throw "could not read public key ($pub)" }
    $env:SB_UPDATE_URL = "https://github.com/$Repo/releases/latest/download/latest.json"
    $env:SB_UPDATE_PUBKEY = $pub
    cargo build --release   # rebuilt with the update channel baked in
    if ($LASTEXITCODE) { throw 'build failed' }
} finally {
    Remove-Item Env:SB_UPDATE_URL, Env:SB_UPDATE_PUBKEY -ErrorAction SilentlyContinue
    Pop-Location
}

$out = "$root\release\v$ver"
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item $exe "$out\SimpleBrowse.exe" -Force
$json = (& $exe --sign $key "$out\SimpleBrowse.exe" "https://github.com/$Repo/releases/download/v$ver/SimpleBrowse.exe" | Out-String).Trim()
if (-not $json.StartsWith('{')) { throw 'signing failed' }
[IO.File]::WriteAllText("$out\latest.json", $json)
Write-Host "Built v$ver -> $out"

if (Get-Command gh -ErrorAction SilentlyContinue) {
    gh release create "v$ver" "$out\SimpleBrowse.exe" "$out\latest.json" --repo $Repo --title "SimpleBrowse v$ver" --notes "SimpleBrowse v$ver"
} else {
    Write-Host "Now: https://github.com/$Repo/releases/new -> tag v$ver -> attach SimpleBrowse.exe and latest.json -> Publish."
}
