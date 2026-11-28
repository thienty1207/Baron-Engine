# Baron Install And Release Guide

Baron ships as one native executable. It does not require Node.js, Python,
SQLite, Cargo, or a running server on the user's machine.

## Supported Release Binaries

- Windows x64
- Linux x64

Every GitHub Release contains the native archives, `SHA256SUMS`,
`release-manifest.json`, `release-manifest.sig`, `install.ps1`, and
`install.sh`.

`release-manifest.json` is a deterministic `ReleaseManifestV1` payload and
`release-manifest.sig` carries its Ed25519 signature and bounded key ID. The
Baron updater and both bootstrap installers verify that signature against the
public key pinned in Baron before trusting a version, platform, artifact name,
size, digest, release identity, or compatibility field. SHA-256 remains an
artifact integrity check after authentication. See [Release Metadata And Proof
Authority](architecture/RELEASE_SECURITY.md) for the trust boundary and key
provisioning contract.

The installed product has one Baron Core runtime and two supported native
projections: Codex and Claude. Project initialization owns `.baron/core/**`
through a preserve-first transaction; the host projections own only their
native bridge files. Release and update tooling must keep that ownership split
and must never delete project source, Vault Markdown, or user-owned adapter
content.

## Install On Windows

Open PowerShell:

```powershell
$installer = Join-Path $env:TEMP "baron-install.ps1"
Invoke-WebRequest https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.ps1 -OutFile $installer
& $installer
```

The default location is `%USERPROFILE%\.baron\bin\baron.exe`. The installer
adds that directory to the user PATH and refreshes PATH for the current
PowerShell session, so the next line works in the same copy-paste block:

```powershell
baron --version
```

## Install On Linux

```bash
curl -fsSL https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.sh | sh
```

The default location is `~/.local/bin/baron`. If that directory is not already
on PATH, the installer prints the exact directory that needs to be added.

## Update A Project And Baron

From Baron 3.4 onward, stand in an initialized project and run:

```powershell
baron update
```

This is the normal update command. Baron downloads a release candidate from
the official release source, verifies its identity before use, refreshes only
the Baron-managed files for the project, and activates the runtime through a
recoverable transaction. Custom skills, custom agents, source code, plans,
and Vault Markdown are outside the update write set. If Baron finds an
ambiguous edit to a managed file, it leaves the live project and runtime
unchanged and reports the review location.

AI agents never run this public command. They may only repair already-installed
Baron-managed files locally through Baron’s internal automation contract; they
cannot download a release or replace the runtime.

On Windows, a verified runtime replacement can finish after the current Baron
process exits. Open a new terminal before checking the new `baron --version`.

## One-Time Upgrade From Baron 3.3 Or Older

The installer remains the safe way to cross into Baron 3.4 for the first time.
Run the matching command once, then use `baron update` for normal project and
runtime updates.

Windows:

```powershell
$installer = Join-Path $env:TEMP "baron-install.ps1"
Invoke-WebRequest https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.ps1 -OutFile $installer
& $installer -Action update
```

Linux:

```bash
curl -fsSL https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.sh |
  sh -s -- --action update
```

The installer verifies the new archive, checks the downloaded binary version,
saves the current executable as a rollback copy, and only then replaces it.
It also remains useful for a recovery install when a Baron executable is no
longer runnable.

## Roll Back

Windows:

```powershell
$installer = Join-Path $env:TEMP "baron-install.ps1"
Invoke-WebRequest https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.ps1 -OutFile $installer
& $installer -Action rollback
```

Linux:

```bash
curl -fsSL https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.sh |
  sh -s -- --action rollback
```

Rollback restores the newest installer-owned backup. It does not roll back
project files, adapters, plans, or Vault memory.

## Uninstall

Windows:

```powershell
$installer = Join-Path $env:TEMP "baron-install.ps1"
Invoke-WebRequest https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.ps1 -OutFile $installer
& $installer -Action uninstall
```

Linux:

```bash
curl -fsSL https://github.com/thienty1207/Baron-Engine/releases/latest/download/install.sh |
  sh -s -- --action uninstall
```

Uninstall removes the Baron executable and install metadata only. These remain:

- every project repository
- every `.baron/` project configuration
- every generated agent adapter
- every Vault Markdown file
- every memory, plan, proof, trace, and story

## Checksum Safety

Both installers download the manifest, signature, matching archive, and
`SHA256SUMS` into a temporary directory. They require OpenSSL with Ed25519
support, fail closed when it is unavailable, and do not create or replace an
installation until the signature, platform, size, and SHA-256 checks pass. The
staged binary must also report the requested version before the active binary
is replaced.

The native Baron updater also requires authenticated release metadata before
it creates an update stage. An unsigned manifest or an unsigned checksum file
cannot authorize a runtime update.

For manual verification:

```bash
sha256sum -c SHA256SUMS
```

On Windows:

```powershell
Get-FileHash .\baron-v5.0.3-x86_64-pc-windows-msvc.zip -Algorithm SHA256
```

Compare that value with the matching line in `SHA256SUMS`.

## Offline Or Private Mirror Install

Download one native archive, `SHA256SUMS`, `release-manifest.json`, and
`release-manifest.sig` into the same directory.

Windows:

```powershell
& .\install.ps1 -Version 5.0.3 -SourceDirectory D:\baron-release
```

Linux:

```bash
sh ./install.sh --version 5.0.3 --source-dir /path/to/baron-release
```

`BARON_RELEASE_BASE_URL` may point installers at a trusted GitHub-compatible
release mirror.

## Maintainer Release Contract

A new release starts from an exact 40-character commit SHA already pushed as
the current `origin/main`. The tag-triggered path is the normal public path;
manual `workflow_dispatch` remains available for an explicit source/version
pair. Before promotion, the target tag and GitHub Release must not already
exist. The workflow checks that the version matches Cargo, runs formatting, the
full workspace tests and Clippy, then builds and smokes both supported native
targets.
The final promotion job assembles both supported native archives and runs:

```bash
  baron release metadata release-assets --release-version 5.0.3 --source-revision <40-character-git-sha>
  baron release verify release-assets --expected-version 5.0.3 --expected-source-revision <40-character-git-sha>
```

The metadata command requires `BARON_RELEASE_SIGNING_KEY`, a protected GitHub
Actions secret containing `base64(raw 32-byte Ed25519 seed)`. The workflow
decodes exactly 32 bytes, derives the public key, and compares it with the
pinned `baron-release-2026` identity and fingerprint before signing. The
secret is injected only into the signing step, is never printed or uploaded,
and no private signing material belongs in the repository or an updater
binary.

These maintainer commands are hidden from normal help because users do not need
them during project work.

Before promoting a new release, also run:

```bash
baron certify run <repo-path> --vault <vault-path> --profile release
```

The certification report must pass before the release notes claim Baron is
healthy at scale.

## Publishing `releases/latest`

`releases/latest` is controlled by GitHub Releases, not by `Cargo.toml` alone.
The current stable release is
[`v5.0.3`](https://github.com/thienty1207/Baron-Engine/releases/tag/v5.0.3),
published from source commit `c33e54898616e9b65253dce8ae9c6563433c4b35`.
For a future release, first merge its version and source changes to `main`, then
create the matching tag from the exact `origin/main` commit. The tag starts the
release workflow automatically:

```bash
git switch main
git pull --ff-only origin main
VERSION="$(cargo metadata --no-deps --format-version 1 \
  | jq -r '.packages[] | select(.name == "baron-cli") | .version')"
SOURCE_SHA="$(git rev-parse HEAD)"
test "$(git rev-parse origin/main)" = "$SOURCE_SHA"
git tag -a "v$VERSION" "$SOURCE_SHA" -m "Baron Engine v$VERSION"
git push origin "refs/tags/v$VERSION"
```

The `Baron Release` workflow refuses an existing tag or Release, builds the
native archives from that exact SHA, verifies checksums and installer lifecycle,
and then creates the immutable GitHub Release. Only the final promotion job has
repository write permission. When the workflow finishes,
`https://github.com/thienty1207/Baron-Engine/releases/latest` should point at
the newly published version. It currently resolves to `v5.0.3`.

Public smoke after the workflow:

```bash
baron --version
baron setup --vault
baron init --codex --fullstack
```

For the current release, `baron --version` prints `baron 5.0.3`.
