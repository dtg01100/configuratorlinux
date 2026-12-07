//! Stamp the binary with the commit it was built from.
//!
//! `docs/specs/cli-reference.md` promises `-V`/`--version` prints the version
//! *and a commit hash*. There is no `clap`/`build-info` dependency here, so the
//! hash comes from `git rev-parse` at build time and is baked in as
//! `CONFIGURATORLINUX_GIT_HASH`. A build outside a git checkout (a source
//! tarball, a vendored tree) reports `unknown` rather than inventing one.
//!
//! Failure of the `git` call is not an error: it must never break the build.

use std::process::Command;

include!("src/build_info.rs");

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // The capabilities report prints the resolved `idevice` version; re-stamp
    // it when a dependency update moves the lock file.
    println!("cargo:rerun-if-changed=Cargo.lock");
    // Re-stamp when the checked-out commit changes.
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads");

    let hash = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=CONFIGURATORLINUX_GIT_HASH={hash}");

    // Versions the About screen shows. They used to be literals ("0.1",
    // "0.29", ...), which silently drift on `cargo update`, and `rustc` was
    // `CARGO_PKG_RUST_VERSION` — the *declared* MSRV, which this crate does
    // not set, so the row rendered empty.
    let lock = std::fs::read_to_string("Cargo.lock").unwrap_or_default();
    for package in ["idevice", "eframe", "egui", "plist", "rcgen", "tokio"] {
        let version =
            locked_package_version(&lock, package).unwrap_or_else(|| "unknown".to_string());
        let var = format!(
            "CONFIGURATORLINUX_{}_VERSION",
            package.to_uppercase().replace('-', "_")
        );
        println!("cargo:rustc-env={var}={version}");
    }

    let rustc = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string()))
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            text.split_whitespace().nth(1).map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=CONFIGURATORLINUX_RUSTC_VERSION={rustc}");
}
