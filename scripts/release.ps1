# SIGNED release build of Plexar Studio (NSIS + updater signature + latest.json).
# It builds and verifies only: it NEVER creates tags or GitHub releases and never pushes.
#
# Caller sets the signing key password in the environment first (never in this file):
#   $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = "<password>"
# The private key is read from the key FILE below.
#
# Order: frontend -> release sidecar + CLI (sidecar embeds frontend/dist) -> copy externalBin
# sidecars into app/binaries -> tauri build --bundles nsis (signed) -> copy setup .exe + .sig
# into releases/ -> latest.json from the .sig -> verify the signature against tauri.conf pubkey.
#
# -DryRun: does everything except the Tauri build (and what depends on its output), and
#          prints the plan.
# -NotesFile: release notes for latest.json (default: a one-line note with the version).
param([switch]$DryRun, [string]$NotesFile)
$ErrorActionPreference = "Continue"
$root = Split-Path -Parent $PSScriptRoot
$triple = "x86_64-pc-windows-msvc"
$keyFile = "C:/Code/.tauri/claude-cockpit.key"
$conf = Get-Content "$root/app/tauri.conf.json" -Raw | ConvertFrom-Json
$version = $conf.version
$product = $conf.productName
$setupName = "${product}_${version}_x64-setup.exe"
$releaseDir = "$root/releases"
$url = "https://github.com/NovemberFalls/plexar-studio/releases/download/v$version/$setupName"

Write-Host "Plexar Studio release $version$(if ($DryRun) { ' (DRY RUN)' })"
Write-Host "Plan:"
Write-Host "  1. frontend: npm run build"
Write-Host "  2. cargo build --release -p studio-server -p studio-cli (whisper if tools found)"
Write-Host "  3. copy plexar-studio-rust-server / plexar-studio-cli -> app/binaries/*-$triple.exe"
Write-Host "  4. tauri build --bundles nsis, signed with key file $keyFile$(if ($DryRun) { '  [SKIPPED: dry run]' })"
Write-Host "  5. copy $setupName + .sig -> $releaseDir"
Write-Host "  6. latest.json (url $url) via scripts/create_updater_manifest.py"
Write-Host "  7. verify via scripts/verify_updater_signature.py against app/tauri.conf.json pubkey"
Write-Host "  No tag, no GitHub release, no push."

# Preconditions, checked in both modes.
if (-not (Test-Path $keyFile)) { throw "signing key file not found: $keyFile" }
if (-not $conf.plugins.updater.pubkey) { throw "tauri.conf.json has no updater pubkey" }
if ($conf.bundle.createUpdaterArtifacts -ne $true) { throw "tauri.conf.json bundle.createUpdaterArtifacts must be true" }
if (-not $DryRun -and -not $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD) {
    throw "set `$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD before a real release build"
}

# 1. Frontend
Push-Location "$root/frontend"; npm run build; $rc = $LASTEXITCODE; Pop-Location
if ($rc) { throw "frontend build failed" }

# 2. Sidecar + CLI (STUDIO_WHISPER_TOOLS honoured exactly like build-installer.ps1)
Push-Location $root
$features = @()
if ($env:STUDIO_WHISPER_TOOLS) {
    $env:PATH = "$env:STUDIO_WHISPER_TOOLS\Scripts;$env:PATH"
    $env:LIBCLANG_PATH = "$env:STUDIO_WHISPER_TOOLS\Lib\site-packages\clang\native"
}
if ((Get-Command cmake -ErrorAction SilentlyContinue) -and $env:LIBCLANG_PATH -and (Test-Path "$env:LIBCLANG_PATH\libclang.dll")) {
    $features = @("--features", "studio-server/whisper")
    Write-Host "Dictation: building with whisper.cpp (CPU)"
} else {
    Write-Host "Dictation: cmake/libclang not found; the sidecar will report dictation unavailable"
}
cargo build --release -p studio-server -p studio-cli @features; $rc = $LASTEXITCODE
if ($rc) { Pop-Location; throw "sidecar build failed" }

# 3. externalBin sidecars
New-Item -ItemType Directory -Force "$root/app/binaries" | Out-Null
Copy-Item "$root/target/release/plexar-studio-rust-server.exe" "$root/app/binaries/plexar-studio-rust-server-$triple.exe" -Force
Copy-Item "$root/target/release/plexar-studio-cli.exe" "$root/app/binaries/plexar-studio-cli-$triple.exe" -Force
Pop-Location

$bundleDir = "$root/target/release/bundle/nsis"
if ($DryRun) {
    Write-Host "DRY RUN: skipped tauri build, latest.json and signature verification."
    Write-Host "Would produce:"
    Write-Host "  $bundleDir/$setupName"
    Write-Host "  $bundleDir/$setupName.sig"
    Write-Host "  $releaseDir/$setupName (+ .sig), $releaseDir/latest.json"
    exit 0
}

# 4. Signed Tauri build. Key from the FILE; password only from the caller's environment.
$env:TAURI_SIGNING_PRIVATE_KEY = (Get-Content $keyFile -Raw).Trim()
Push-Location "$root/app"
& "$root/frontend/node_modules/.bin/tauri.cmd" build --bundles nsis; $rc = $LASTEXITCODE
Pop-Location
Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
if ($rc) { throw "tauri build failed" }

# 5. Collect artifacts
$setup = "$bundleDir/$setupName"
if (-not (Test-Path $setup)) { throw "expected installer missing: $setup" }
if (-not (Test-Path "$setup.sig")) { throw "expected signature missing: $setup.sig (was the key loaded?)" }
New-Item -ItemType Directory -Force $releaseDir | Out-Null
Copy-Item $setup "$releaseDir/$setupName" -Force
Copy-Item "$setup.sig" "$releaseDir/$setupName.sig" -Force

# 6. latest.json (verifies before writing)
if (-not $NotesFile) {
    $NotesFile = Join-Path ([IO.Path]::GetTempPath()) "plexar-studio-notes-$version.txt"
    [IO.File]::WriteAllText($NotesFile, "Plexar Studio $version")
}
python "$root/scripts/create_updater_manifest.py" --release-dir $releaseDir --artifact "$releaseDir/$setupName" --notes-file $NotesFile
if ($LASTEXITCODE) { throw "latest.json generation failed" }

# 7. Independent verification
python "$root/scripts/verify_updater_signature.py" "$releaseDir/$setupName" --config "$root/app/tauri.conf.json"
if ($LASTEXITCODE) { throw "updater signature verification failed" }

Write-Host "Artifacts (not published):"
Write-Host "  $releaseDir/$setupName"
Write-Host "  $releaseDir/$setupName.sig"
Write-Host "  $releaseDir/latest.json"
