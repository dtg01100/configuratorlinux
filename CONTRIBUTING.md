# Contributing

Thanks for helping. This project is a Rust reimplementation of the
supervised-enrollment subset of Apple Configurator 2, targeting Linux with a
best-effort Windows build.

## Prerequisites

- Rust 1.85 or newer (`rust-version` in `Cargo.toml`).
- **Linux:** `usbmuxd`, the udev rule in `assets/linux/99-apple-device.rules`,
  and the GUI system libraries listed in the README's Prerequisites section.
- **Windows (unsupported, best-effort):** Rust plus Apple Mobile Device
  Support for device communication; building the MSI also needs
  `cargo-packager` (see `docs/RELEASING.md`). Firmware restore is not
  available on Windows in this build.
- Optional: `xvfb-run`, `xdotool`, and `ffmpeg` for regenerating screenshots.

## Build and test

```bash
cargo build
cargo test --all
cargo test --test smoke
./scripts/virtual-smoke.sh
./scripts/ci.sh
```

- `cargo test --test smoke` covers the CLI smoke path only.
- `./scripts/virtual-smoke.sh` runs the production binary against the virtual
  bench (a simulated device on a socket); no hardware or `usbmuxd` required.
  Add `--full` to include formatting, clippy, and the full test suite.
- `./scripts/ci.sh` is the local Linux gate: `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test --all`,
  the Windows cross-target check, and `cargo build --release`.
- `./scripts/screenshots.sh` regenerates `docs/screenshots/` from the real GUI
  headlessly. Commit the resulting PNGs with any UI change.

Hardware tests are marked `#[ignore]` because they need a real device. They are
destructive; the restore test additionally requires explicit environment
consent (`CONFIGURATORLINUX_HW_ALLOW_ERASE=1` together with the IPSW, UDID, and
work-dir variables). Do not run them on a device whose data you need, and do not
put real UDIDs, serials, pairing records, keys, certificates, or
`.organization` files into commits, issues, or test fixtures.

## Expectations for changes

- Run `cargo fmt` and clippy with `-D warnings`; keep tests green.
- Prefer a small, focused change per pull request.
- Add user-visible behavior to the `[Unreleased]` section of `CHANGELOG.md`.
- Keep documentation in sync with behavior: README, `docs/specs/`, and the
  screenshot descriptions when the UI changes.
- Ensure the Windows target still compiles when possible:
  `./scripts/check-windows.sh` cross-checks it from Linux and skips with a
  message when the cross toolchain is not installed.
- Do not commit secrets or real device data (see `SECURITY.md`).
- Match the commit style already used in the history, for example
  `feat(firmware): …`, `fix(import): …`, `docs: …`, `ci: …`, `test: …`,
  `refactor: …`, or `chore: …`.
