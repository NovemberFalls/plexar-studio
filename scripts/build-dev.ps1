# Local debug build of Plexar Studio Rust (no installer, no signing, nothing published).
# Order matters: frontend -> sidecar -> copy sidecar into app/binaries -> app.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location "$root/frontend"; npm run build; if ($LASTEXITCODE) { throw "frontend build failed" }; Pop-Location
Push-Location $root
cargo build -p studio-server; if ($LASTEXITCODE) { throw "server build failed" }
New-Item -ItemType Directory -Force "$root/app/binaries" | Out-Null
Copy-Item "$root/target/debug/plexar-studio-rust-server.exe" "$root/app/binaries/plexar-studio-rust-server-x86_64-pc-windows-msvc.exe" -Force
cargo build -p app --features custom-protocol; if ($LASTEXITCODE) { throw "app build failed" }
Pop-Location
Write-Host "Built $root/target/debug/plexar-studio-rust.exe"
