# UNSIGNED NSIS installer for Plexar Studio Rust. Nothing is signed, published or installed.
# Order matters: frontend -> release sidecar + CLI (the sidecar embeds frontend/dist) ->
# copy both into app/binaries with the target triple -> tauri build (NSIS) -> copy to Downloads.
# Native tools write progress to stderr; failures are caught by $LASTEXITCODE.
# -SkipFrontend: embed the existing frontend/dist (when the frontend lane does not build).
# -NoDictation: build without the speech engine on purpose. Without it, missing tools stop the build.
param([switch]$SkipFrontend, [switch]$NoDictation)
$ErrorActionPreference = "Continue"
$root = Split-Path -Parent $PSScriptRoot
$triple = "x86_64-pc-windows-msvc"
if ($SkipFrontend) {
    if (-not (Test-Path "$root/frontend/dist/index.html")) { throw "-SkipFrontend: frontend/dist/index.html is missing" }
    Write-Host "Frontend: -SkipFrontend, embedding the existing frontend/dist as-is"
} else {
    Push-Location "$root/frontend"; npm run build; if ($LASTEXITCODE) { throw "frontend build failed" }; Pop-Location
}
Push-Location $root
# Dictation: whisper.cpp needs cmake and libclang at build time. STUDIO_WHISPER_TOOLS may
# name a Python venv holding the `cmake` and `libclang` pip packages; otherwise cmake on
# PATH plus LIBCLANG_PATH are used. Without them the build STOPS: 2026-12-12 an installer
# built in a shell without them shipped with dictation dead, and nobody read the log line.
$features = @()
$gpuDll = $null
if ($env:STUDIO_WHISPER_TOOLS) {
    $env:PATH = "$env:STUDIO_WHISPER_TOOLS\Scripts;$env:PATH"
    $env:LIBCLANG_PATH = "$env:STUDIO_WHISPER_TOOLS\Lib\site-packages\clang\native"
}
# The GPU backend is COMPILED, not downloaded: without the CUDA toolkit on this
# machine the build is processor-only, and dictation is ~190x slower (measured
# 2026-12-06: 103 s of speech took 843 s on a Ryzen 5950X and 4.4 s on an RTX 3090).
# CUDAARCHS pins the card generations. Each entry is a FULL copy of the kernels, so
# the list is a size/speed trade: four entries is ~60 MB of installer, ggml's own
# default of seven is ~107 MB (measured 2026-12-07).
#   61-virtual  Pascal (GTX 10xx) and, by JIT, Turing/Volta
#   80-virtual  Ampere and, by JIT, anything newer including Blackwell (RTX 50xx)
#   86-real     RTX 30xx, compiled in
#   89-real     RTX 40xx, compiled in
# Cards older than Pascal still run, from the 61 PTX, a little slower.
$cuda = $env:CUDA_PATH_V12_8
if (-not $cuda -and (Test-Path "C:\Program Files\NVIDIA GPU Computing Toolkit\CUDA\v12.8")) {
    $cuda = "C:\Program Files\NVIDIA GPU Computing Toolkit\CUDA\v12.8"
}
if ((Get-Command cmake -ErrorAction SilentlyContinue) -and $env:LIBCLANG_PATH -and (Test-Path "$env:LIBCLANG_PATH\libclang.dll")) {
    if ($cuda -and (Test-Path "$cuda\bin\nvcc.exe")) {
        $env:CUDA_PATH = $cuda
        $env:CUDA_PATH_V12_8 = $cuda
        $env:PATH = "$cuda\bin;$env:PATH"
        if (-not $env:CUDAARCHS) { $env:CUDAARCHS = "61-virtual;80-virtual;86-real;89-real" }
        $features = @("--features", "studio-server/cuda")
        # The sidecar imports cudart at process start, so it ships beside the exe
        # (crates/studio-server/build.rs). Without it the GPU build cannot start at all.
        $gpuDll = "$cuda\bin\cudart64_12.dll"
        if (-not (Test-Path $gpuDll)) { throw "CUDA build needs $gpuDll to bundle beside the sidecar" }
        Write-Host "Dictation: building with whisper.cpp + CUDA ($env:CUDAARCHS)"
    } else {
        $features = @("--features", "studio-server/whisper")
        Write-Host "Dictation: building with whisper.cpp (CPU only: no CUDA 12.8 toolkit found)"
    }
} elseif ($NoDictation) {
    Write-Warning "Dictation: -NoDictation, this installer has NO speech engine"
} else {
    throw "Dictation: cmake/libclang not found (set STUDIO_WHISPER_TOOLS to a venv with 'pip install cmake libclang', or cmake on PATH plus LIBCLANG_PATH). Pass -NoDictation to build without the speech engine."
}
cargo build --release -p studio-server -p studio-cli @features; if ($LASTEXITCODE) { throw "sidecar build failed" }
New-Item -ItemType Directory -Force "$root/app/binaries" | Out-Null
Copy-Item "$root/target/release/plexar-studio-rust-server.exe" "$root/app/binaries/plexar-studio-rust-server-$triple.exe" -Force
Copy-Item "$root/target/release/plexar-studio-cli.exe" "$root/app/binaries/plexar-studio-cli-$triple.exe" -Force
Remove-Item "$root/app/binaries/cudart64_12.dll" -ErrorAction SilentlyContinue
if ($gpuDll) { Copy-Item $gpuDll "$root/app/binaries/cudart64_12.dll" -Force }
# The second speech engine ships as files beside the sidecar (see fetch-transcribe.ps1).
& "$PSScriptRoot/fetch-transcribe.ps1"; if (-not $?) { throw "transcribe engine fetch failed" }
Pop-Location
Push-Location "$root/app"
# No TAURI_SIGNING_PRIVATE_KEY: the bundle is unsigned. tauri.conf.json carries the
# updater PUBLIC key, and a public key with no private key is a hard error at the END
# of the bundle step (the installer is already written, then the run fails). So turn
# the updater artifacts OFF for a local build; only scripts/release.ps1 signs.
Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
# Passed as a FILE: PowerShell mangles the quotes of inline JSON on its way to a native exe.
$noUpdater = Join-Path ([System.IO.Path]::GetTempPath()) "plexar-local-build.json"
$bundle = @{ createUpdaterArtifacts = $false; resources = @{ "binaries/transcribe/" = "transcribe/" } }
if ($gpuDll) { $bundle.resources["binaries/cudart64_12.dll"] = "cudart64_12.dll" }
[System.IO.File]::WriteAllText($noUpdater, (@{ bundle = $bundle } | ConvertTo-Json -Depth 5 -Compress))
& "$root/frontend/node_modules/.bin/tauri.cmd" build --bundles nsis --config $noUpdater
if ($LASTEXITCODE) { Remove-Item $noUpdater -ErrorAction SilentlyContinue; throw "tauri build failed" }
Remove-Item $noUpdater -ErrorAction SilentlyContinue
Pop-Location
$setup = Get-ChildItem "$root/target/release/bundle/nsis/*.exe" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
Copy-Item $setup.FullName "$env:USERPROFILE/Downloads/" -Force
Write-Host "Installer: $env:USERPROFILE\Downloads\$($setup.Name)"
