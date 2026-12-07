# Releasing — maintainer process

This is the maintainer's pre-push checklist for cutting a release. The version
bump, tag, and GitHub Release still happen on a maintainer machine; GitHub
Actions builds and verifies the Windows MSI as a workflow artifact (see
[CI build](#ci-build-github-actions)). The Linux-side checks remain local.

> **Current publication state:** `v0.2.0` is tagged and pushed (2026-12-07),
> but there is no GitHub Release and no binary asset. The older local `v0.1.0`
> tag was never pushed and points at the pre-scrub tree; do not push it.
> Windows is not a supported platform, so the MSI steps below are optional and
> best-effort.

## 0. Prerequisites (once per machine)

- Windows host with Rust 1.85+ (for the MSI). WiX does **not** need to be
  installed or on `PATH`: cargo-packager 0.11.8 downloads the WiX 3.11.2
  binaries itself (SHA-256 pinned) and caches them under
  `%LOCALAPPDATA%\.cargo-packager\WixTools` on first use.
  (1.85 is the floor declared by dependencies — `reqwest` 0.13, `nusb`, and
  the edition-2024 `cms`/`x509-cert` crates; `Cargo.toml` sets
  `rust-version = "1.85"` so an older toolchain fails with a clear message.)
- [`cargo-packager`](https://crates.io/crates/cargo-packager) CLI installed
  (runs on the Windows host):
  ```bash
  cargo install cargo-packager --locked --version 0.11.8
  ```
- `xvfb-run` (Xvfb), `xdotool` and `ffmpeg` — for screenshot regeneration, if
  updating the docs set. Optional; `scripts/screenshots.sh` checks for them
  and skips with a message when one is missing.

> **Linux packaging was dropped on 2026-10-15** (see CHANGELOG "Removed").
> AppImage is no longer produced. The Windows MSI is the only bundle the
> packager can build, and Windows is unsupported: treat it as a best-effort
> artifact, not a supported release.

## 1. Pre-flight checks

```bash
# Windows:
.\scripts\ci.ps1
```

`ci.ps1` runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
`cargo test --all`, `cargo build --release`. All four must pass.

If you are preparing the release from a Linux checkout, run
`./scripts/check-windows.sh` first: it compiles and lints the
`x86_64-pc-windows-gnu` target here, where a Windows-only compile error is
otherwise invisible until the MSI step.

(The Linux `ci.sh` script is kept for dev convenience; it is no longer
required for the release process because Linux packaging was dropped.)

## 2. Bump the version

Edit `Cargo.toml` and `packager.toml` to bump `version` (keep both in sync).
Edit `CHANGELOG.md`:

- Rename the `[Unreleased]` heading to `[0.3.0] — <date>`.
- Add a comparison link only if that URL will actually resolve on the remote.
- Add a fresh empty `[Unreleased]` section at the top.

Refresh `Cargo.lock` before committing: it records the root package's version
(`[[package]] name = "configuratorlinux"`), so a stale lock makes
`cargo build --locked` fail. Either `cargo update -p configuratorlinux` or just
run a `cargo build` (or `cargo metadata`).

Commit (the lock file is part of the bump):

```bash
git add Cargo.toml Cargo.lock packager.toml CHANGELOG.md
git commit -m "chore(release): bump to 0.3.0"
```

## 3. Build the MSI

On a Windows host, with the release binary already at `target\release\configuratorlinux.exe`:

```powershell
cargo packager -c packager.toml -f wix
dir dist\
```

`--release` is not part of this command on purpose: cargo-packager ignores it
when `--config` is used. The release binary is selected by `binariesDir =
"target/release"` in `packager.toml`, and `beforePackagingCommand` builds it.

Expect `dist\configuratorlinux_0.3.0_x64_en-US.msi`.

> **The install check is still manual.** CI (or a local Windows build) proves
> the MSI *builds*; installing it on a clean Windows 11 VM, launching the app,
> and uninstalling via Settings → Apps is not automated. Record the result in
> the release notes or your own notes if you run it.

## CI build (GitHub Actions)

`.github/workflows/windows.yml` builds and verifies the Windows artifact on
GitHub-hosted `windows-latest` runners. No secrets or release publishing are
involved — it only produces a workflow artifact.

- **Triggers:** pull requests, pushes of tags matching `v*`, and
  `workflow_dispatch`. PRs run the `check` job only (fmt, clippy, tests, and a
  native Windows release build via `pwsh ./scripts/ci.ps1`). Tags and manual
  dispatches also run the `msi` job after `check` passes, so PRs stay fast.
- **MSI job:** installs `cargo-packager --locked --version 0.11.8`, runs
  `cargo packager -c packager.toml -f wix`, and uploads `dist/*.msi` as the
  artifact `configuratorlinux-msi-<tag-or-sha>` (30-day retention).
- **WiX:** nothing to install. cargo-packager 0.11.8 downloads the WiX 3.11.2
  binaries itself into its cache on first use, so the runner needs no WiX
  PATH entry or Chocolatey package.
- **Getting the MSI:** open the workflow run (Actions → Windows) and download
  the artifact, or build locally as in step 3. The workflow does not attach
  anything to a GitHub Release; do that manually in step 5.
- **Still manual:** CI only proves the MSI *builds*. Install, launch, and
  uninstall validation on a clean Windows 11 VM (the note under step 3)
  remains a manual step.

## 4. Tag and push

Only tag a commit that has passed the checks above. Do not reuse or push the
existing local `v0.1.0` tag; it points at the pre-scrub tree. `v0.2.0` is
already pushed, so the next release must use a new tag.

```bash
git tag -a v0.3.0 -m "Release 0.3.0"
git push origin main
git push origin v0.3.0
```

## 5. GitHub Release

No GitHub Release exists yet (`v0.2.0` is a tag only); this step creates the
first one.

1. Open https://github.com/dtg01100/configuratorlinux/releases/new
2. Pick tag `v0.3.0` you just pushed.
3. Title: `configuratorlinux 0.3.0`.
4. Body: copy the section from `CHANGELOG.md` for this version (Keep-a-Changelog bullets).
5. Optionally attach the MSI (Windows is unsupported; best-effort only): either
   the artifact from the `Windows` workflow run for the tag (Actions → Windows →
   run → Artifacts) or the one you built in step 3.
6. Hit "Publish release".

## 6. Post-release

- Update `README.md`: the **Status** and **Releases and artifacts** sections
  currently say no binaries are published. Once a Release exists, replace that
  with the release link (and, if you attached one, the Windows MSI filename
  `configuratorlinux_0.3.0_x64_en-US.msi`).
- If the docs set was regenerated (screenshots, etc.), commit and push a
  follow-up commit on `main`:
  ```bash
  git add docs/screenshots/
  git commit -m "docs: refresh screenshots for 0.3.0"
  git push origin main
  ```

## What this document does NOT cover

- The `aws-lc-rs` static-lib question: prebuilt libs are
  shipped per target so no action is needed for v1; revisit if a future
  release breaks that assumption.
- Authenticode signing — explicitly out of scope (D4). SmartScreen warning
  remains in the README.
- macOS bundles — explicitly out of scope (D1).
- Deprecation notes in CHANGELOG — if a release drops a CLI subcommand, add
  a `### Deprecated` / `### Removed` section per Keep-a-Changelog.