# UNSIGNED NSIS installer for Plexar Studio Rust. Nothing is signed, published or installed.
# Order matters: frontend -> release sidecar + CLI (the sidecar embeds frontend/dist) ->
# copy both into app/binaries with the target triple -> tauri build (NSIS) -> copy to Downloads.
# Native tools write progress to stderr; failures are caught by $LASTEXITCODE.
$ErrorActionPreference = "Continue"
$root = Split-Path -Parent $PSScriptRoot
$triple = "x86_64-pc-windows-msvc"
Push-Location "$root/frontend"; npm run build; if ($LASTEXITCODE) { throw "frontend build failed" }; Pop-Location
Push-Location $root
cargo build --release -p studio-server -p studio-cli; if ($LASTEXITCODE) { throw "sidecar build failed" }
New-Item -ItemType Directory -Force "$root/app/binaries" | Out-Null
Copy-Item "$root/target/release/plexar-studio-rust-server.exe" "$root/app/binaries/plexar-studio-rust-server-$triple.exe" -Force
Copy-Item "$root/target/release/plexar-studio-cli.exe" "$root/app/binaries/plexar-studio-cli-$triple.exe" -Force
Pop-Location
Push-Location "$root/app"
# No TAURI_SIGNING_PRIVATE_KEY: the bundle is unsigned (no updater artifacts).
Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
& "$root/frontend/node_modules/.bin/tauri.cmd" build --bundles nsis; if ($LASTEXITCODE) { throw "tauri build failed" }
Pop-Location
$setup = Get-ChildItem "$root/target/release/bundle/nsis/*.exe" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
Copy-Item $setup.FullName "$env:USERPROFILE/Downloads/" -Force
Write-Host "Installer: $env:USERPROFILE\Downloads\$($setup.Name)"
