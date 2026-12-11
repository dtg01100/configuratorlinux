//! Firmware management — IPSW restore for Linux.
//!
//! Port of the `idevice-tools restore` flow onto this app's device layer.
//! The `idevice` crate implements the *protocol* (iBoot/DFU commands,
//! BuildManifest parsing, IMG4 personalization, the `restored` message
//! loop, FDR, ASR) but deliberately leaves three things to the caller:
//!
//!   1. the raw USB transport for recovery/DFU mode — [`usb`]
//!   2. the firmware archive and its identity selection — [`ipsw`]
//!   3. the operator-facing checks that gate a destructive operation
//!      — [`preflight`]
//!
//! [`restore`] drives the restore itself once the above are in place.
//!
//! Why this exists at all: `capabilities.rs` used to claim IPSW restore was
//! impossible off a Mac, on the grounds that `idevicerestore` is
//! best-effort and breaks across iOS versions. That was true of the C
//! tool, which needed per-version patches for exactly the cases the Rust
//! stack handles (`DeviceGeneratedRequest` firmware data, `URLAsset`
//! proxying, iOS 18's `SupportedAsyncDataTypes`).
//!
//! Modules:
//! - [`usb`]       — `RecoveryTransport` over `nusb` (pure-Rust usbfs)
//! - [`ipsw`]     — open an IPSW, pick the build identity for a board
//! - [`preflight`] — device-free checks that must pass before restoring
//! - [`restore`]  — the `run_restore` orchestration
//! - [`catalog`]  — which firmware builds exist for a device
//! - [`download`] — fetching those builds

pub mod catalog;
pub mod download;
pub mod ipsw;
pub mod preflight;
#[cfg(target_os = "linux")]
pub mod recovery_boot;
#[cfg(target_os = "linux")]
pub mod restore;
#[cfg(not(target_os = "linux"))]
#[path = "restore_unsupported.rs"]
pub mod restore;
/// The types both `restore` modules expose; mounted under `restore` below so
/// callers keep saying `firmware::restore::…`.
mod restore_common;
#[cfg(test)]
mod testzip;
// The raw-USB transport needs `nusb`'s default-control-endpoint API, which is
// not exposed on Windows (it requires claiming an interface and going through
// that handle). Restore is Linux-only, so the transport is too; the Firmware
// screen still compiles because `restore` has a non-Linux stub.
#[cfg(target_os = "linux")]
pub mod usb;
