# The transcribe.cpp speech engine (MIT, github.com/handy-computer/transcribe.cpp), prebuilt:
# CPU + Vulkan, so it uses any GPU with no NVIDIA download. Fetched PINNED from npm, checked
# against the registry's sha512, and unpacked to app/binaries/transcribe, which the installer
# places beside the sidecar. The sidecar loads it at run time; nothing links against it.
$ErrorActionPreference = "Stop"
$version = "0.6.0"
$url = "https://registry.npmjs.org/@transcribe-cpp/win32-x64-cpu-vulkan/-/win32-x64-cpu-vulkan-$version.tgz"
$sha512 = "G9em/adZI7z/vvYcU1253b3qe2QaXvbKC9qqJCrAtXMFAEtAY/PFRdA64jIkiMETWamQ69FDDjhf9bfb9fQ51g=="
$dest = Join-Path (Split-Path -Parent $PSScriptRoot) "app/binaries/transcribe"
$stamp = Join-Path $dest "VERSION"
if ((Test-Path "$dest/transcribe.dll") -and (Test-Path $stamp) -and ((Get-Content $stamp -Raw).Trim() -eq $sha512)) {
    Write-Host "Transcribe engine $version already in place"; exit 0
}
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) "plexar-transcribe-$version"
Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $tmp | Out-Null
$tgz = Join-Path $tmp "engine.tgz"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
(New-Object Net.WebClient).DownloadFile($url, $tgz)
$got = [Convert]::ToBase64String([Security.Cryptography.SHA512]::Create().ComputeHash([IO.File]::ReadAllBytes($tgz)))
if ($got -ne $sha512) { throw "transcribe engine: the download does not match its pinned sha512 (got $got)" }
& "$env:SystemRoot\System32\tar.exe" -xzf $tgz -C $tmp; if ($LASTEXITCODE) { throw "transcribe engine: unpack failed" }
Remove-Item $dest -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $dest | Out-Null
Copy-Item "$tmp/package/*.dll" $dest -Force
Copy-Item "$tmp/package/licenses" $dest -Recurse -Force
if (-not (Test-Path "$dest/transcribe.dll")) { throw "transcribe engine: transcribe.dll is not in the package" }
[IO.File]::WriteAllText($stamp, $sha512)
Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
Write-Host "Transcribe engine $version -> $dest"
