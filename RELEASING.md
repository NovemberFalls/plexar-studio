# Releasing Plexar Studio (3.0.0 and later)

Plexar Studio is a Rust workspace (sidecar `crates/studio-server`, agent CLI
`crates/studio-cli`), a Tauri shell (`app/`) and a React + TypeScript frontend
(`frontend/`). Release executables and updater artifacts belong in GitHub Releases, not Git.
Signing keys, passwords and internal planning files must stay untracked and never be printed.
The 2.x Python app lives on branch `python` and has its own flow there.

## 1. Version bump points

Change all of these to the same version, then run the checks:

- `Cargo.toml` (`[workspace.package]` / each crate's `version`) and `Cargo.lock`
- `app/Cargo.toml` and `app/tauri.conf.json` (`version`)
- `frontend/package.json` and `frontend/package-lock.json`
- `CHANGELOG.md` (new entry at the top)

Same-version respins never trigger the updater: always bump.

## 2. Verify

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
Push-Location frontend; npx tsc --noEmit -p .; npm test; npm run lint; Pop-Location
```

Everything must be green on the exact commit you tag. CI (`.github/workflows/ci.yml`) runs
the same on Windows and Linux.

## 3. Build, sign, package

The signing key lives outside the repo (`C:\Code\.tauri\claude-cockpit.key`). Provide it and
its password through the environment of the release shell only:

```powershell
$env:TAURI_SIGNING_PRIVATE_KEY = (Get-Content C:\Code\.tauri\claude-cockpit.key -Raw)
# TAURI_SIGNING_PRIVATE_KEY_PASSWORD: set it in this shell from your password store; never type it into a file
./scripts/release.ps1 -Version 3.0.0
```

`scripts/release.ps1` runs, in order: frontend build, release build of the sidecar and CLI
(the sidecar embeds `frontend/dist`, so the frontend must come first), copy both into
`app/binaries/` with the target triple, `tauri build --bundles nsis` with the signing
environment, and copies the exact version's installer, `.nsis.zip` and `.nsis.zip.sig` into
`releases/`. Dictation (`--features studio-server/whisper`) needs cmake and libclang, and its
GPU backend needs the CUDA 12.8 toolkit; without them the script stops, unless you pass
`-NoDictation` (no speech engine) or `-CpuDictation` (processor only, far slower). A second
engine, transcribe.cpp, is downloaded prebuilt and pinned by `scripts/fetch-transcribe.ps1`
and shipped beside the sidecar. Do not use the unsigned local override
(`scripts/build-installer.ps1`) for a release. Never write the password into a script file.

The installer is named `Plexar-Studio_<version>_x64-setup.exe`.

## 4. Updater manifest

Save concise public release notes to `releases/release-notes.md`, then:

```powershell
python scripts/create_updater_manifest.py --notes-file releases/release-notes.md
```

This verifies the archive's signature against the public key embedded in the application and
writes `releases/latest.json`. These tools require Python's `cryptography` package and never
load a private key.

## 5. Publish

```powershell
git tag v3.0.0   # on the tested commit on master
gh release create v3.0.0 --repo NovemberFalls/plexar-studio --draft --title "Plexar Studio 3.0.0" `
  --notes-file releases/release-notes.md `
  releases/Plexar-Studio_3.0.0_x64-setup.exe releases/Plexar-Studio_3.0.0_x64-setup.nsis.zip `
  releases/Plexar-Studio_3.0.0_x64-setup.nsis.zip.sig releases/latest.json
```

Check the draft's asset names, sizes and hashes, then publish it as latest
(`gh release edit v3.0.0 --draft=false --latest`).

## 6. Verify the published artifacts

Download `latest.json` and the archive from the PUBLIC release URLs and run the verifier
(`python scripts/verify_updater_signature.py`) against the downloaded bytes. A manifest that
points at a missing asset cannot update installed applications. Report Tauri updater signing
and Windows Authenticode status separately and accurately: they are different things.

## Compatibility

Keep the installed application identifier, updater public key, sidecar bundle identity,
migration paths and preference keys compatible across branding changes. Legacy names in those
fields and in historical changelog entries are intentional. 3.0.0 imports 2.x data from
`~/.plexar-studio` on first start; it never modifies it.
