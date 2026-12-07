# configuratorlinux

Apple Configurator alternative for Linux, with a best-effort Windows build — supervised iOS enrollment CLI + GUI.

**Status:** Linux is the supported platform; Windows is best-effort and not a
supported release target. [`v0.2.0`](https://github.com/dtg01100/configuratorlinux/releases/tag/v0.2.0)
is the first published release (2026-12-07), with a Windows MSI attached as a
best-effort artifact. Linux users build from source (see [Build](#build)); the
Windows CI workflow also produces MSI artifacts for tag pushes and manual
dispatch.

## Releases and artifacts

The latest release is
[`v0.2.0`](https://github.com/dtg01100/configuratorlinux/releases/tag/v0.2.0),
which carries the Windows MSI `configuratorlinux_0.2.0_x64_en-US.msi`. There is
no AppImage asset; the source at the tag builds with `cargo build --release`.

- **Source builds:** the current tree builds with `cargo build --release` (see
  [Build](#build)).
- **Windows installer (unsupported):** Windows is not a supported platform, but
  the project generally compiles there. The v0.2.0 MSI is attached to the
  release; for a newer artifact, run the `Windows` workflow manually (or push a
  `v*` tag) and download the `configuratorlinux-msi-<tag-or-sha>` artifact from
  the workflow run (Actions → Windows). Installing and uninstalling on a clean
  Windows machine remains a manual check.

> ## Windows (unsupported): SmartScreen warning
>
> The MSI built by CI is **unsigned**. When you launch `configuratorlinux.exe`
> for the first time, Windows SmartScreen will display **"Windows protected
> your PC"** with a **"More info"** link that lets you **"Run anyway"**. This
> is a known limitation until we acquire an Authenticode certificate (decision
> D4 — out of scope for v1).
>
> If you'd like to verify the binary matches the source you have, clone this
> repo at the commit you built and build it yourself with
> `cargo build --release`.

> **Linux packaging (AppImage) was dropped from `main` on 2026-10-15** (see
> CHANGELOG "Removed"). No AppImage asset was ever published. Linux users build
> directly with `cargo build --release` and install the resulting
> `configuratorlinux` binary wherever they like (e.g. `~/.local/bin/`). System
> GUI libraries are still required (see [Prerequisites](#prerequisites)).

## Screenshots

Rendered from the app itself, headless (`scripts/screenshots.sh` — Xvfb plus the
virtual bench for a live device row):

![Devices](docs/screenshots/01-devices.png)

![Supervised enrollment](docs/screenshots/03-enrollment.png)

The full set — Devices, Orgs, Enrollment (and its confirmation modal),
Firmware, Profiles, About — is in [`docs/screenshots/`](docs/screenshots/).
The pre-implementation design mockups remain in [`docs/ui/`](docs/ui/)
(`mockup.html`, `empty-states.html`, `modals.html`); where they disagree with a
PNG, the PNG is what ships.

## What is this

`configuratorlinux` is a Rust reimplementation of the supervised-enrollment subset
of Apple Configurator 2, targeting Linux with best-effort Windows support. The
official Apple Configurator ships for macOS only; this project fills the gap for
Linux admins running iOS fleets without a Mac VM.

Single-device flow only in v1. One tool invocation per device; bulk workflows compose
from the CLI subcommands via shell loops.

## Prerequisites

### Linux

`usbmuxd` daemon + iOS USB udev rules + GUI system libs:

```bash
# Debian / Ubuntu
sudo apt install usbmuxd libudev1 libwayland-client0 libxkbcommon0 libx11-6 libgl1
# Fedora
sudo dnf install usbmuxd systemd-libs libwayland-client libxkbcommon libX11 mesa-libGL
```

The udev rule for non-root device access ships in this repo:

```bash
sudo install -m 644 assets/linux/99-apple-device.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
sudo udevadm trigger
```

> On Linux there is no installer — the binary at `target/release/configuratorlinux`
> is the deliverable. Put it on your `PATH` (e.g. `install -m 755 target/release/configuratorlinux ~/.local/bin/`).

### Windows (unsupported)

Windows is not a supported platform; the build is best-effort.

Apple Mobile Device Support (bundled with iTunes, or install as a standalone
package). Without it, `lockdown` over USB will fail to enumerate devices.

Firmware restore is Linux-only in this build. On Windows,
`Capability::FirmwareRestoreIpsw` is `false`; restoring anyway would require
binding the recovery-mode device to WinUSB manually (for example with
Zadig/libwdi), which the app does not set up. Check/download firmware works on
both platforms.

## Build

```bash
cargo build            # debug
cargo build --release  # release
```

Windows MSIs are built by the [`Windows` CI workflow](.github/workflows/windows.yml)
(Windows is unsupported; the MSI is best-effort):
the `check` job runs on every pull request, tag push (`v*`), and manual
dispatch; the `msi` job runs only for `v*` tags and manual dispatch, after
`check` passes. It uploads `dist/*.msi` as the artifact
`configuratorlinux-msi-<tag-or-sha>` (30-day retention) — download it from the
workflow run (Actions → Windows). The workflow does not publish a GitHub
Release, and it does not install-test the MSI; that remains a manual check.

## Run

GUI (default):

```bash
cargo run
```

CLI subcommands:

```bash
cargo run -- device list
cargo run -- device info <UDID>
cargo run -- device pair <UDID>
cargo run -- --version
cargo run -- --help
```

The full CLI surface is documented in [`docs/specs/cli-reference.md`](docs/specs/cli-reference.md),
including the verbs that are stubbed or gated off in this build. Global flags
(`--config-dir <path>`, `--json`, `--no-color`, `-v`, `-h`, `-V`) go **before**
the subcommand; `configuratorlinux <subcommand> --help` prints that verb's
usage.

## Firmware

The sixth screen manages iOS firmware images: pick a device, let the app look
up its compatible builds from the public ipsw.me catalog, download one, and
check it against the device before anything is written.

**The contract that matters:** *Check firmware never modifies the device.*
Preflight reads the download's `BuildManifest.plist`, compares the board and
chip identity it finds there with what the device reports over lockdown, and
prints a pass/fail report. Nothing is sent to the device.

What `main` ships today:

- **Check firmware** — enabled.
- **Download** — enabled; streams to a per-run `.part` file and only renames it
  into place after the SHA-256 from the catalog matches. Before starting it
  checks free space in the firmware directory and refuses a second concurrent
  download of the same build. A 30 s connect timeout and 5 min idle-read
  timeout stop a silent server from pinning the fetch. A cancelled, failed,
  mismatched, or un-renamable download deletes its partial, and the message
  says whether that deletion succeeded. A catalog entry with no digest is
  refused and deleted, not saved; nothing resumes a partial.
- **Restore** / **Erase** — `Capability::FirmwareRestoreIpsw` is `true` on
  Linux only. Only `RestoreBehavior::Erase` is enabled and validated: on an
  iPad12,1 (2026-12-03), preflight, TSS, iBEC, restore ramdisk, `restored`,
  StartRestore, a 7,717,519,360-byte ASR at 100%, and reboot into
  27.2.1/24B156 completed, leaving the device at Setup Assistant
  (`Unactivated`; `BrickState true` at the Hello screen).
  `RestoreBehavior::Update` (super-restore, preserve data) is not validated
  and remains disabled/unreachable; it needs the preboard stashbag handshake,
  which is not implemented. On Windows the capability is `false`: WinUSB must
  be bound to the recovery-mode device manually, which the app does not do.
  The GUI is the only surface; there is no CLI firmware verb.
- **Cancel** — a restore in flight can be cancelled from the same button row;
  it halts at its next checkpoint, deletes the extracted filesystem image and
  reboots the device. A cancelled or failed restore can leave the device in
  recovery mode; this build has no "exit recovery" action, so reconnect the
  device and use a host tool that can drive iBoot (for example libirecovery or
  idevicerestore), or run the restore again.

Firmware internals live in `src/firmware/` (`catalog`, `download`, `ipsw`,
`preflight`, `restore`); the screen is `src/ui/firmware.rs`.

## Architecture

- `src/main.rs` — entry, dispatches GUI vs CLI
- `src/app.rs` — egui top-level app state, tokio + `AppMessage` channel
- `src/capabilities.rs` — runtime capability table (single source of truth)
- `src/cli/` — hand-rolled subcommand parser (no `clap` dependency): `device`, `org`, `enroll`, `profile`, `config`. Global flags (`--config-dir`, `--json`, `--no-color`, `-v`, `-h`, `-V`) are parsed in `src/main.rs` before dispatch; `<subcommand> --help` prints that verb's usage.
- `src/device/` — `Idevice` trait + `MockIdevice` (tests) + `ProdIdevice` (real)
  - `idevice_trait`, `idevice_impl`, `list`, `info`, `pairing`, `pairing_certs`, `mobile_config`, `activation`, `afc` (stub), `syslog` (stub)
- `src/enrollment/` — orchestrator + verify (DIY `MobileConfigService` over `idevice`'s lockdown socket)
- `src/profile/` — `.mobileconfig` + cloud-config builders
- `src/cloud_config.rs` — cloud-config payload schema (mirrors the sibling `ios-enroll` tool's supervised-enrollment payload)
- `src/keychain.rs`, `src/keybag.rs` — supervision cert chain + escalation keybag
- `src/org.rs`, `src/org_store.rs`, `src/skip_setup.rs` — org model + skip-pane mapping and presets
- `src/wifi.rs` — managed Wi-Fi `.mobileconfig` builder/parser; the profile lives beside the org JSON at 0600
- `src/ui/` — six egui screens (Devices, Orgs, Enrollment, Firmware, Profiles, About) + theme / toast / confirm / empty support modules
- `images/`, `assets/`, `packager.toml` — packaging inputs (Windows MSI only)

## Test

```bash
cargo test                 # all tests
cargo test --test smoke     # CLI smoke tests only
./scripts/virtual-smoke.sh  # the whole device surface, no device attached
```

The smoke test in `tests/smoke.rs` proves the binary builds and its top-level CLI
subcommands parse; unit and integration tests live beside the modules and in `tests/`.

**Validating without a device.** `tests/virtual_bench/` is a simulated iOS
device — a fake usbmuxd + lockdownd + MCInstall speaking the real wire
protocols on a Unix socket (TCP where that is usbmuxd's transport, i.e.
Windows). The tests run the actual binary against it
(through `USBMUXD_SOCKET_ADDRESS`), so pairing's trust handshake, the TLS
lockdown session, and the full supervised enrollment (PKCS#7 escalation,
cloud-config push, silent profile install, the `IsSupervised` verify poll)
are all exercised with no usbmuxd, no USB, and no hardware. The bench also
records every byte the binary sends and the tests assert on it — the saved
pair record must parse through the same loader a lockdown session uses,
and the profile must carry the org's MDM URL. See
[`docs/specs/test-strategy.md`](docs/specs/test-strategy.md) §"The virtual
bench". For the GUI, the ignored `manual_gui_bench` test holds a bench
socket open so `USBMUXD_SOCKET_ADDRESS=/tmp/vbench/usbmuxd.sock cargo run`
shows a live device in the actual app.

## Development

Run the local CI before committing:

```bash
./scripts/ci.sh          # Linux dev
.\scripts\ci.ps1         # Windows
```

Both run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all`,
`cargo build --release`. The Linux script also runs `scripts/check-windows.sh`, which
compiles and lints the Windows target (`x86_64-pc-windows-gnu`) when its std and
mingw are installed and skips with a message otherwise — the Windows build is
best-effort, so a Windows compile error should still not wait for a Windows
host to be noticed.

## Backup & migration

To move the install to a new machine:

```bash
# Copy the entire config directory
scp -r ~/.config/configuratorlinux/ newbox:.config/
```

All orgs, supervision cert chains, and profiles live there. Reinstalling the tool
does NOT rotate identity — UUIDs and cert fingerprints are stable across moves.

## License

MIT — see [`LICENSE`](LICENSE).