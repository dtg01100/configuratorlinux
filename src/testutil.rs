//! Shared test-only helpers.
//!
//! The integration tests shell out to `openssl` to cross-check the
//! pure-Rust outputs (CMS verify, cert text, PKCS#12 round-trips).
//! Every call site spawned the process, asserted success, and read
//! stdout by hand; these helpers centralize that so a missing binary
//! or a failed invocation reports uniformly. Production code is
//! pure-Rust and never calls openssl.

use std::process::Command;

/// Run `openssl <args>`, requiring success (output discarded).
/// Fixture-building invocations whose effect is a file on disk.
#[cfg(test)]
pub(crate) fn openssl_ok_status(args: &[&std::ffi::OsStr]) {
    let status = Command::new("openssl")
        .args(args)
        .status()
        .unwrap_or_else(|e| panic!("openssl {args:?} failed to spawn: {e}"));
    assert!(status.success(), "openssl {args:?} failed: {status}");
}

/// Run `openssl <args>` and return stdout as text, requiring success.
#[cfg(test)]
pub(crate) fn openssl_ok(args: &[&std::ffi::OsStr]) -> String {
    let out = Command::new("openssl")
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("openssl {args:?} failed to spawn: {e}"));
    assert!(
        out.status.success(),
        "openssl {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Is an `openssl` binary spawnable in this environment? The
/// optional-external-check sites guard on this so a missing openssl
/// skips the cross-check instead of failing the suite.
#[cfg(test)]
pub(crate) fn openssl_available() -> bool {
    Command::new("openssl").arg("version").output().is_ok()
}
