# Phase 6 — Cross-platform packaging (detailed)

**Status:** implementation-ready
**Builds on:** Phases 0-5. The `cargo build --release` from Phase 0 produces a working binary; this phase wraps it into distros + installers.
**Reference decisions:** D3 (cargo bundler = `cargo-packager`), D5 (AppImage only on Linux in v1; `.msi` on Windows).

**Goal recap:** a single source tree produces a Linux AppImage and a Windows `.msi`. Both run end-to-end on a clean VM.

---

## Task 6.1: `cargo-packager` configuration

**Files:** Create `packager.toml` in repo root.

**Step 1:** Write the config:

```toml
# packager.toml
[product]
name = "configuratorlinux"
description = "Apple Configurator alternative for Linux and Windows — supervised iOS enrollment CLI + GUI"
authors = ["David LaFreniere"]
license = "MIT"
version = "0.1.0"
copyright = "© 2026 David LaFreniere"

[main_bin]
name = "configuratorlinux"
path = "target/release/configuratorlinux"

[linux]
formats = ["appimage"]
appimage.bundle_x86_64 = "https://github.com/AppImageCommunity/AppImages/raw/master/pkg2appimage-continuous-x86_64.AppImage"

[linux.requires]
system-packages = ["usbmuxd"]
# udev rules: bundled as a post-install step (Task 6.3)

[windows]
formats = ["msi"]
msi.wix = "3.14.0"

[windows.requires]
# Apple Mobile Device Support (iTunes) is required at runtime — documented in README

[icons]
# Generate icons/ via Task 6.2
```

**Step 2:** `cargo packager --config packager.toml --formats appimage` — verify a `.AppImage` is produced.

**Step 3:** `cargo packager --config packager.toml --formats msi` on Windows — verify a `.msi` is produced.

**Commit:** `chore(packager): cargo-packager config for AppImage + MSI`

---

## Task 6.2: Application icons

**Files:** Create `images/` dir with icon set.

**Step 1:** Generate or commission app icons:
- `images/icon.png` — 512×512 (Linux)
- `images/icon.ico` — Windows multi-resolution (.ico)
- `images/icon.icns` — (macOS, for v2; skip in v1)

For v1: ship a simple placeholder icon (the project's `configuratorlinux` glyph in a square frame). Can be replaced later.

**Step 2:** Reference in `packager.toml`:

```toml
[icons]
png = "images/icon.png"
ico = "images/icon.ico"
```

**Step 3:** Re-run `cargo packager` to confirm icons are embedded.

**Commit:** `chore(icons): placeholder icon set`

---

## Task 6.3: Linux udev rules bundling

**Files:** Create `assets/linux/99-apple-device.rules`; Reference from `packager.toml`.

**Step 1:** Write the udev rules:

```
# assets/linux/99-apple-device.rules
# Apple iPhone, iPad, iPod — grant non-root access to USB devices for supervised enrollment
SUBSYSTEM=="usb", ATTR{idVendor}=="05ac", MODE="0666"
SUBSYSTEM=="usb", ATTR{idVendor}=="05ac", ATTR{idProduct}=="12*", MODE="0666"
```

**Step 2:** Add a post-install script that drops the rules file:

```toml
[linux]
# …
[[linux.deb.post_install]]
path = "scripts/linux-post-install.sh"
```

```bash
# scripts/linux-post-install.sh
#!/usr/bin/env bash
udevadm control --reload-rules || true
udevadm trigger || true
```

(AppImage doesn't have a post-install step — for AppImage, the README documents running the udev install manually.)

**Step 3:** `cargo packager --formats deb` produces a `.deb` that triggers the post-install. (Out-of-scope for v1; only ships when D5 expands.)

**Commit:** `chore(linux): udev rules asset for iOS USB access`

---

## Task 6.4: Windows MSI bundle verification

**Files:** (none; this is testing the output of Task 6.1)

**Step 1:** Build the MSI on a Windows host.

**Step 2:** Install on a clean Windows 11 VM.

**Step 3:** Launch the installed binary.

Expected: GUI starts. Document any errors in `docs/windows-install-notes.md`.

**Step 4:** Uninstall via Settings → Apps; verify the directory is cleaned up.

**Commit:** `docs(windows): install/uninstall verification log`

---

## Task 6.5: Linux AppImage bundle verification

**Files:** (none; testing Task 6.1's output)

**Step 1:** Build the AppImage on Linux.

**Step 2:** Run on a clean Ubuntu 22.04 VM (with `usbmuxd` + udev rules preinstalled).

**Step 3:** Verify the binary runs without missing dependencies.

Expected: GUI starts. Document any errors.

**Commit:** `docs(linux): AppImage verification on Ubuntu 22.04`

---

## Task 6.6: `aws-lc-rs` static-lib bundling on Windows

**Files:** Modify `Cargo.toml` if needed.

**Step 1:** Confirm `aws-lc-rs` ships a prebuilt static lib for Windows MSVC. Check:

```bash
find ~/.cargo/registry/src -path '*aws-lc-rs*' -name '*.lib' | head -5
```

**Step 2:** If prebuilt lib is present, no action needed — `cargo build` finds it. If not, add:

```toml
[target.'cfg(windows)'.dependencies]
aws-lc-rs = { version = "0.13", features = ["bindgen"] }
```

to trigger build-from-source.

**Step 3:** `cargo build --release --target x86_64-pc-windows-msvc` succeeds.

**Commit:** `chore(deps): ensure aws-lc-rs static lib on Windows`

---

## Task 6.7: README Prerequisites section update (Windows)

**Files:** Modify `README.md`.

**Step 1:** Document the SmartScreen warning prominently:

> ## Windows: SmartScreen warning
> 
> The MSI bundle is unsigned. When you launch `configuratorlinux.exe` for the first time, Windows SmartScreen will display "Windows protected your PC" with a "More info" link that lets you run anyway. This is a known limitation until we acquire an Authenticode certificate.

**Commit:** `docs: SmartScreen warning in README`

---

## Phase 6 acceptance

- `cargo packager --formats appimage` works on Linux; produced `.AppImage` runs on Ubuntu 22.04 VM
- `cargo packager --formats msi` works on Windows; produced `.msi` installs and uninstalls cleanly on Windows 11 VM
- AppImage bundles `aws-lc-rs` static lib (verified by `ldd configuratorlinux | grep -c 'not found'` returning 0)
- MSI bundles `aws-lc-rs` (same check via `dumpbin /dependents`)
- Both bundles are self-contained (no system OpenSSL required)
- README documents the SmartScreen warning

When all acceptance boxes are checked, Phase 6 → done.