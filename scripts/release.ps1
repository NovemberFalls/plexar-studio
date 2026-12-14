# SIGNED release build of Plexar Studio (NSIS + updater signature + latest.json).
# It builds and verifies only: it NEVER creates tags or GitHub releases and never pushes.
#
# Signing happens OUTSIDE this script: the build is unsigned, and the Vault action
# "sign-studio-update" (phone-approved) signs the staged updater zip with the key in
# C:\Code\.tauri\plexar-studio-updater.key. No password ever enters this script or the build.
#
# Order: frontend -> release sidecar + CLI (sidecar embeds frontend/dist) -> copy externalBin
# sidecars into app/binaries -> tauri build --bundles nsis (signed, v1Compatible) -> copy setup
# .exe + .nsis.zip + .nsis.zip.sig into releases/ -> latest.json from the .nsis.zip.sig ->
# verify that signature against tauri.conf pubkey.
#
# Refuses (exit 1, no build) on tracked changes in the work tree or on version disagreement
# between app/tauri.conf.json, the three Cargo crates and frontend/package.json.
#
# -DryRun: does everything except the Tauri build (and what depends on its output), and
#          prints the plan. The refusal checks run in both modes.
# -NotesFile: release notes for latest.json (default: a one-line note with the version).
# -NoDictation / -CpuDictation: release without the speech engine / without the GPU backend
#          on purpose. Without them, missing cmake/libclang or a missing CUDA 12.8 toolkit
#          stops the release (2026-12-12: a build without the tools shipped dictation dead).
param([switch]$DryRun, [string]$NotesFile, [switch]$NoDictation, [switch]$CpuDictation)
$ErrorActionPreference = "Continue"
$root = Split-Path -Parent $PSScriptRoot
$triple = "x86_64-pc-windows-msvc"
$stageZip = "C:/ProgramData/PlexarRelease/to-sign/Plexar-Studio-setup.nsis.zip"
$pvault = if ($env:PVAULT) { $env:PVAULT } elseif (Get-Command pvault -ErrorAction SilentlyContinue) { "pvault" } else { "C:/Program Files/PlexarVault/pvault.exe" }
$conf = Get-Content "$root/app/tauri.conf.json" -Raw | ConvertFrom-Json
$version = $conf.version
$product = $conf.productName
$setupName = "${product}_${version}_x64-setup.exe"
$zipName = "${product}_${version}_x64-setup.nsis.zip"
$releaseDir = "$root/releases"
$url = "https://github.com/NovemberFalls/plexar-studio/releases/download/v$version/$zipName"

Write-Host "Plexar Studio release $version$(if ($DryRun) { ' (DRY RUN)' })"
Write-Host "Plan:"
Write-Host "  1. frontend: npm run build"
Write-Host "  2. cargo build --release -p studio-server -p studio-cli (whisper + CUDA, or it stops)"
Write-Host "  3. copy plexar-studio-rust-server / plexar-studio-cli -> app/binaries/*-$triple.exe"
Write-Host "  4. tauri build --bundles nsis, unsigned, then zip -> $stageZip -> '$pvault action run sign-studio-update'$(if ($DryRun) { '  [SKIPPED: dry run]' })"
Write-Host "  5. copy $setupName, $zipName + .sig -> $releaseDir"
Write-Host "  6. latest.json (url $url) via scripts/create_updater_manifest.py"
Write-Host "  7. verify via scripts/verify_updater_signature.py against app/tauri.conf.json pubkey"
Write-Host "  No tag, no GitHub release, no push."

# Preconditions, checked in both modes.
if (-not $DryRun -and -not (Get-Command $pvault -ErrorAction SilentlyContinue)) { throw "Vault CLI not found: $pvault (set `$env:PVAULT to its path)" }
if (-not $conf.plugins.updater.pubkey) { throw "tauri.conf.json has no updater pubkey" }
if ($conf.bundle.createUpdaterArtifacts -ne "v1Compatible") { Write-Host "REFUSED: tauri.conf.json bundle.createUpdaterArtifacts must be v1Compatible"; exit 1 }

# Refuse a dirty tree: a release must be exactly a commit.
$dirty = git -C $root status --porcelain --untracked-files=no
if ($LASTEXITCODE) { Write-Host "REFUSED: git status failed"; exit 1 }
if ($dirty) { Write-Host "REFUSED: tracked changes in the work tree:"; $dirty | ForEach-Object { Write-Host "  $_" }; exit 1 }

# Refuse version disagreement. The crates use version.workspace = true, so resolve via the root.
function Get-CargoVersion([string]$path) {
    $text = Get-Content $path -Raw
    $pkg = [regex]::Match($text, '(?ms)^\[(?:workspace\.)?package\]\s*(.*?)(?=^\[|\z)')
    if (-not $pkg.Success) { return $null }
    if ($pkg.Groups[1].Value -match '(?m)^version\.workspace\s*=\s*true') { return Get-CargoVersion "$root/Cargo.toml" }
    $m = [regex]::Match($pkg.Groups[1].Value, '(?m)^version\s*=\s*"([^"]+)"')
    if ($m.Success) { return $m.Groups[1].Value } else { return $null }
}
$versions = [ordered]@{
    "app/tauri.conf.json" = $version
    "app/Cargo.toml" = Get-CargoVersion "$root/app/Cargo.toml"
    "crates/studio-server/Cargo.toml" = Get-CargoVersion "$root/crates/studio-server/Cargo.toml"
    "crates/studio-cli/Cargo.toml" = Get-CargoVersion "$root/crates/studio-cli/Cargo.toml"
    "frontend/package.json" = (Get-Content "$root/frontend/package.json" -Raw | ConvertFrom-Json).version
}
$distinct = @($versions.Values | Sort-Object -Unique)
if ($distinct.Count -ne 1 -or -not $distinct[0]) {
    Write-Host "REFUSED: versions disagree:"; $versions.GetEnumerator() | ForEach-Object { Write-Host "  $($_.Key) = $($_.Value)" }; exit 1
}
Write-Host "Checks: clean tracked tree; all five versions = $version"

# 1. Frontend
Push-Location "$root/frontend"; npm run build; $rc = $LASTEXITCODE; Pop-Location
if ($rc) { throw "frontend build failed" }

# 2. Sidecar + CLI (STUDIO_WHISPER_TOOLS honoured exactly like build-installer.ps1)
Push-Location $root
$features = @()
$gpuDll = $null
# Remember the real Python BEFORE touching PATH: STUDIO_WHISPER_TOOLS is a venv whose
# Scripts folder carries its own python.exe, which has none of the packages the manifest
# step needs. 2026-12-07: that venv shadowed Python and the manifest step failed with
# ModuleNotFoundError: cryptography, twice, on a machine where it was installed.
$python = (Get-Command python -ErrorAction SilentlyContinue).Source
if (-not $python) { throw "python is not on PATH; the updater manifest step needs it" }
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
    } elseif ($CpuDictation) {
        $features = @("--features", "studio-server/whisper")
        Write-Warning "Dictation: -CpuDictation, building with whisper.cpp on the processor only (~190x slower)"
    } else {
        Pop-Location; throw "Dictation: no CUDA 12.8 toolkit found (winget install Nvidia.CUDA --version 12.8). Pass -CpuDictation to release a processor-only build."
    }
} elseif ($NoDictation) {
    Write-Warning "Dictation: -NoDictation, this release has NO speech engine"
} else {
    Pop-Location; throw "Dictation: cmake/libclang not found (set STUDIO_WHISPER_TOOLS to a venv with 'pip install cmake libclang'). Pass -NoDictation to release without the speech engine."
}
# whisper-rs-sys compiles the CUDA kernels, and its build script does NOT declare
# CUDAARCHS as an input: cargo REUSES a cached build compiled for whatever cards the
# last build targeted. 2026-12-07: a release built this way carried sm_61 and sm_86
# only (the two cards in the build machine) while the log printed the full list.
# So: build, PROVE what landed in the binary, and only if it is wrong clean the
# kernels and build once more. cuobjdump names a real arch "<name>.sm_86.cubin" and
# a virtual one "<name>.sm_50.ptx" -- both say "sm_", which is easy to get wrong.
function Get-SidecarArchs([string]$cuda, [string]$exe) {
    $cuobjdump = Join-Path $cuda "bin\cuobjdump.exe"
    if (-not (Test-Path $cuobjdump)) { throw "cannot verify GPU architectures: $cuobjdump is missing" }
    $real    = @(& $cuobjdump --list-elf $exe 2>$null | ForEach-Object { if ($_ -match 'sm_(\d+a?)\.cubin') { $matches[1] } } | Sort-Object -Unique)
    $virtual = @(& $cuobjdump --list-ptx $exe 2>$null | ForEach-Object { if ($_ -match 'sm_(\d+a?)\.ptx')   { $matches[1] } } | Sort-Object -Unique)
    return @{ real = $real; virtual = $virtual }
}
function Get-ArchMismatch($archs, [string]$wanted) {
    # EXACT, not "contains": cargo reuses cached kernels, and a superset is just as
    # wrong as a missing one -- it is the 107 MB installer nobody asked for.
    $wantReal    = @(); $wantVirtual = @()
    foreach ($a in ($wanted -split ';')) {
        if (-not $a) { continue }
        $n = ($a -split '-')[0]
        if ($a -match '-virtual$') { $wantVirtual += $n } elseif ($a -match '-real$') { $wantReal += $n } else { $wantReal += $n; $wantVirtual += $n }
    }
    $wantReal = @($wantReal | Sort-Object -Unique); $wantVirtual = @($wantVirtual | Sort-Object -Unique)
    $problems = @()
    foreach ($n in $wantReal)          { if ($archs.real    -notcontains $n) { $problems += "missing cubin for sm_$n" } }
    foreach ($n in $archs.real)        { if ($wantReal      -notcontains $n) { $problems += "unwanted cubin for sm_$n" } }
    foreach ($n in $wantVirtual)       { if ($archs.virtual -notcontains $n) { $problems += "missing PTX for sm_$n" } }
    foreach ($n in $archs.virtual)     { if ($wantVirtual   -notcontains $n) { $problems += "unwanted PTX for sm_$n" } }
    return $problems
}


cargo build --release -p studio-server -p studio-cli @features; $rc = $LASTEXITCODE
if ($rc) { Pop-Location; throw "sidecar build failed" }
if ($features -contains "studio-server/cuda") {
    $exe = "$root/target/release/plexar-studio-rust-server.exe"
    $archs = Get-SidecarArchs $cuda $exe
    $missing = Get-ArchMismatch $archs $env:CUDAARCHS
    if ($missing.Count) {
        Write-Host "The sidecar carries real=$($archs.real -join ',') virtual=$($archs.virtual -join ',') -- not what was asked for ($($missing -join '; '))."
        Write-Host "Rebuilding the CUDA kernels from scratch (--release matters: a bare 'cargo clean -p' cleans the DEBUG profile)."
        cargo clean --release -p whisper-rs-sys
        $left = @(Get-ChildItem "$root/target/release/build" -Filter "whisper-rs-sys-*" -Directory -ErrorAction SilentlyContinue)
        if ($left.Count) { Pop-Location; throw "whisper-rs-sys release build output survived the clean; the CUDA kernels would be reused" }
        cargo build --release -p studio-server -p studio-cli @features; $rc = $LASTEXITCODE
        if ($rc) { Pop-Location; throw "sidecar build failed" }
        $archs = Get-SidecarArchs $cuda $exe
        $missing = Get-ArchMismatch $archs $env:CUDAARCHS
    }
    Write-Host "GPU architectures in the sidecar: real=$($archs.real -join ',') virtual=$($archs.virtual -join ',')"
    if ($missing.Count) { Pop-Location; throw "the sidecar does not carry exactly the GPU architectures asked for: $($missing -join '; ')" }
}
# 3. externalBin sidecars
New-Item -ItemType Directory -Force "$root/app/binaries" | Out-Null
Copy-Item "$root/target/release/plexar-studio-rust-server.exe" "$root/app/binaries/plexar-studio-rust-server-$triple.exe" -Force
Copy-Item "$root/target/release/plexar-studio-cli.exe" "$root/app/binaries/plexar-studio-cli-$triple.exe" -Force
Remove-Item "$root/app/binaries/cudart64_12.dll" -ErrorAction SilentlyContinue
if ($gpuDll) { Copy-Item $gpuDll "$root/app/binaries/cudart64_12.dll" -Force }
# The second speech engine ships as files beside the sidecar (see fetch-transcribe.ps1).
& "$PSScriptRoot/fetch-transcribe.ps1"; if (-not $?) { Pop-Location; throw "transcribe engine fetch failed" }
Pop-Location

$bundleDir = "$root/target/release/bundle/nsis"
if ($DryRun) {
    Write-Host "DRY RUN: skipped tauri build, latest.json and signature verification."
    Write-Host "Would produce:"
    Write-Host "  $bundleDir/$setupName"
    Write-Host "  $bundleDir/$zipName"
    Write-Host "  $bundleDir/$zipName.sig"
    Write-Host "  $releaseDir/$setupName, $releaseDir/$zipName (+ .sig), $releaseDir/latest.json"
    exit 0
}

# 4. UNSIGNED Tauri build. Nothing secret is in this process: any key left in the
# environment is removed, and the updater zip is made below instead of by tauri.
$rc = 1
Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY, Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
try {
    Push-Location "$root/app"
    try {
        # A FILE: PowerShell mangles the quotes of inline JSON on its way to a native exe.
        $resources = @{ "binaries/transcribe/" = "transcribe/" }
        if ($gpuDll) { $resources["binaries/cudart64_12.dll"] = "cudart64_12.dll" }
        $gpuConf = Join-Path ([System.IO.Path]::GetTempPath()) "plexar-release-gpu.json"
        [System.IO.File]::WriteAllText($gpuConf, (@{ bundle = @{ resources = $resources; createUpdaterArtifacts = $false } } | ConvertTo-Json -Depth 5 -Compress))
        $extra = @("--config", $gpuConf)
        & "$root/frontend/node_modules/.bin/tauri.cmd" build --bundles nsis @extra; $rc = $LASTEXITCODE
    } finally {
        Pop-Location
    }
} finally {}
if ($rc) { throw "tauri build failed" }

# 5. Collect artifacts
$setup = "$bundleDir/$setupName"
if (-not (Test-Path $setup)) { throw "expected installer missing: $setup" }
# The v1Compatible updater archive is a zip holding the setup exe at its root.
$zip = "$bundleDir/$zipName"
Remove-Item $zip, "$zip.sig" -ErrorAction SilentlyContinue
Compress-Archive -Path $setup -DestinationPath $zip -Force
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()

# 4b. Vault signs the staged copy (phone approval). The signature is then verified (step 7)
# against OUR zip, so a staged file swapped before signing fails the release.
New-Item -ItemType Directory -Force (Split-Path $stageZip) | Out-Null
Copy-Item $zip $stageZip -Force
$sigOut = Join-Path ([IO.Path]::GetTempPath()) "plexar-release-sig-$version"
Remove-Item $sigOut -Recurse -ErrorAction SilentlyContinue; New-Item -ItemType Directory $sigOut | Out-Null
Write-Host ""
Write-Host "Updater zip SHA-256: $hash"
Write-Host "Approve 'sign-studio-update' only if you started this release."
Write-Host "The phone shows the hash Vault computed on its own copy; it must equal the line above."
$out = & $pvault action run sign-studio-update --out-dir $sigOut 2>&1 | ForEach-Object { "$_" }
$rc = $LASTEXITCODE
$out | ForEach-Object { Write-Host "  vault: $_" }
if ($rc) { throw "Vault signing failed or was denied" }
# Vault hashed its own private copy: it must be the zip we built, byte for byte.
$vaultHash = ($out | Select-String -Pattern 'input sha256 ([0-9a-fA-F]{64})' | Select-Object -First 1).Matches.Groups[1].Value
if (-not $vaultHash -or $vaultHash.ToLower() -ne $hash) { throw "Vault signed a different file (vault sha256 '$vaultHash', built $hash): do not publish" }
$sig = Join-Path $sigOut "Plexar-Studio-setup.nsis.zip.sig"
if (-not (Test-Path $sig)) { throw "Vault signed nothing: $sig missing" }
Copy-Item $sig "$zip.sig" -Force
New-Item -ItemType Directory -Force $releaseDir | Out-Null
Copy-Item $setup "$releaseDir/$setupName" -Force
Copy-Item $zip "$releaseDir/$zipName" -Force
Copy-Item "$zip.sig" "$releaseDir/$zipName.sig" -Force

# 6. latest.json (verifies before writing)
if (-not $NotesFile) {
    $NotesFile = Join-Path ([IO.Path]::GetTempPath()) "plexar-studio-notes-$version.txt"
    [IO.File]::WriteAllText($NotesFile, "Plexar Studio $version")
}
& $python "$root/scripts/create_updater_manifest.py" --release-dir $releaseDir --artifact "$releaseDir/$zipName" --notes-file $NotesFile
if ($LASTEXITCODE) { throw "latest.json generation failed" }

# 7. Independent verification
& $python "$root/scripts/verify_updater_signature.py" "$releaseDir/$zipName" --config "$root/app/tauri.conf.json"
if ($LASTEXITCODE) { throw "updater signature verification failed" }

Write-Host "Artifacts (not published):"
Write-Host "  $releaseDir/$setupName"
Write-Host "  $releaseDir/$zipName"
Write-Host "  $releaseDir/$zipName.sig"
Write-Host "  $releaseDir/latest.json"
