# Publish a SimplyBrowse update. Installed copies pick it up by themselves.
#   .\release.ps1 -Version 0.9.1 [-Notes "What changed"] [-Repo akaRustyyy/SimplyBrowse]
#
# 1. Builds the exe with the update channel baked in.
# 2. Signs it with %USERPROFILE%\.simplebrowse\update.key (never leaves this PC).
# 3. Pushes a tag "v<ver>" whose commit holds only SimplyBrowse.exe, latest.json and the publish workflow.
#    GitHub Actions (.github/workflows/publish.yml in that commit) turns the tag into a GitHub Release.
#    Only git push is needed: no GitHub CLI login, no secrets on GitHub.
# 4. Waits until the release is live and checks the published files verify.
param(
    [Parameter(Mandatory)][string]$Version,
    [string]$Notes = '',
    [string]$Repo = 'akaRustyyy/SimplyBrowse'
)
# Not 'Stop': Windows PowerShell 5.1 treats cargo/git progress on stderr as an error. Exit codes are checked instead.
$ErrorActionPreference = 'Continue'
$root = $PSScriptRoot
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:CARGO_TARGET_DIR = 'C:\rb-target'
$exe = 'C:\rb-target\release\simplebrowse.exe'
$tag = "v$Version"

# Signing key. Anyone holding it can push code to every install: keep it off OneDrive and out of git.
$keyDir = "$env:USERPROFILE\.simplebrowse"
$key = "$keyDir\update.key"
if (-not (Test-Path $key)) {
    New-Item -ItemType Directory -Force $keyDir | Out-Null
    $b = New-Object byte[] 32
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($b)
    [IO.File]::WriteAllText($key, (($b | ForEach-Object { $_.ToString('x2') }) -join ''))
    Write-Warning "New signing key: $key  -- back it up. Lose it and installed copies can't be updated; leak it and someone else can."
}

if (git ls-remote --tags "https://github.com/$Repo.git" "refs/tags/$tag") { throw "$tag is already published; pick a higher -Version" }

$toml = Get-Content "$root\Cargo.toml" -Raw
[IO.File]::WriteAllText("$root\Cargo.toml", ($toml -replace '(?m)^version = "[^"]+"', "version = `"$Version`""))

Push-Location $root
try {
    cargo build --release
    if ($LASTEXITCODE) { throw 'build failed' }
    $pub = (& $exe --pubkey $key | Out-String).Trim()
    if ($pub.Length -ne 64) { throw "could not read public key ($pub)" }
    $env:SB_UPDATE_URL = "https://github.com/$Repo/releases/latest/download/latest.json"
    $env:SB_UPDATE_PUBKEY = $pub
    cargo build --release   # again, with the update channel baked in
    if ($LASTEXITCODE) { throw 'build failed' }
} finally {
    Remove-Item Env:SB_UPDATE_URL, Env:SB_UPDATE_PUBKEY -ErrorAction SilentlyContinue
    Pop-Location
}

$out = "$root\release\$tag"
Remove-Item $out -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$out\.github\workflows" | Out-Null
Copy-Item $exe "$out\SimplyBrowse.exe"
$json = (& $exe --sign $key "$out\SimplyBrowse.exe" "https://github.com/$Repo/releases/download/$tag/SimplyBrowse.exe" | Out-String).Trim()
if (-not $json.StartsWith('{')) { throw 'signing failed' }
[IO.File]::WriteAllText("$out\latest.json", $json)
if ((& $exe --verify "$out\latest.json" "$out\SimplyBrowse.exe" | Out-String).Trim() -ne 'signature ok') { throw 'signature self-check failed' }
if (-not $Notes) { $Notes = "SimplyBrowse $tag. Installed copies update automatically." }
[IO.File]::WriteAllText("$out\NOTES.md", "$Notes`n`nNew here? Download **SimplyBrowse.exe** below and follow the [setup steps](https://github.com/$Repo#get-it-2-minutes).`n")
[IO.File]::WriteAllText("$out\.github\workflows\publish.yml", @'
name: publish
on:
  push:
    tags: ['v*']
permissions:
  contents: write
jobs:
  release:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: gh release create "$GITHUB_REF_NAME" SimplyBrowse.exe latest.json --repo "$GITHUB_REPOSITORY" --title "SimplyBrowse $GITHUB_REF_NAME" --notes-file NOTES.md
        env:
          GH_TOKEN: ${{ github.token }}
'@)

# A parentless commit holding just the release files, pushed as the tag (keeps the source branch free of binaries).
Push-Location $out
try {
    git init -q
    git add -A
    git -c core.autocrlf=false commit -q -m "Release $tag"
    git push -q "https://github.com/$Repo.git" "HEAD:refs/tags/$tag"
    if ($LASTEXITCODE) { throw 'git push failed' }
} finally { Pop-Location }
Write-Host "Pushed $tag. Waiting for GitHub to publish it..."

# Wait for the live manifest to show this version, then check what's actually served.
$live = "https://github.com/$Repo/releases/latest/download/latest.json"
for ($i = 0; $i -lt 40; $i++) {
    Start-Sleep 15
    try { $m = Invoke-RestMethod $live -Headers @{ 'Cache-Control' = 'no-cache' } } catch { continue }
    if ($m.version -eq $Version) {
        Invoke-WebRequest $m.url -OutFile "$out\served.exe" -UseBasicParsing
        $m | ConvertTo-Json -Compress | Set-Content "$out\served.json"
        $check = (& $exe --verify "$out\served.json" "$out\served.exe" | Out-String).Trim()
        Remove-Item "$out\served.exe", "$out\served.json"
        Write-Host "LIVE: $tag at https://github.com/$Repo/releases/tag/$tag ($check)"
        exit 0
    }
}
throw "Pushed $tag but it didn't go live within 10 minutes: check https://github.com/$Repo/actions"
