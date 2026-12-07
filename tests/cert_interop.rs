//! Wire-format interoperability fence for the pure-Rust PKCS#12
//! path (`src/apple_pkcs12_pure.rs`, which uses `p12-keystore`).
//!
//! This file uses `openssl pkcs12` as the **oracle**: a known-working
//! independent implementation of the same wire format (RFC 7292). The
//! point is that our own encoder and decoder are interchangeable
//! with openssl's in *both* directions. If a future change to the
//! `.organization` output — a different MAC algorithm, iteration
//! count, bag ordering, or encryption scheme — drifts away from what
//! Apple Configurator 2 accepts, one of these tests fails before the
//! drift reaches a real device.
//!
//! The four combinations under test:
//!
//!   1. `openssl_built_pfx_decodes_with_p12_keystore` — openssl
//!      encodes, our decoder reads. If this fails, our decoder is
//!      stricter than openssl and would reject real Apple exports.
//!
//!   2. `p12_keystore_built_pfx_decodes_with_openssl` — our encoder
//!      writes, openssl reads. If this fails, Apple Configurator 2
//!      (which uses OpenSSL-grade PKCS#12 handling) would reject our
//!      output.
//!
//!   3. `round_trip_cert_fingerprint_matches_across_implementations`
//!      — all four combinations must recover the *same* certificate
//!      by SHA-256 fingerprint. Passing both directions only proves
//!      the blobs are readable; this proves they carry identical
//!      content.
//!
//! Comparison is on a content-derived fingerprint (SHA-256 of the
//! decoded certificate DER), never the raw blob: two conforming PFX
//! encoders legitimately differ in salt, iteration count, and padding,
//! so byte equality would be the wrong assertion.
//!
//! These tests shell out to `openssl` as the oracle, which is
//! acceptable here and nowhere else in the crate: the oracle must be
//! an *independent* implementation or it proves nothing. They skip
//! themselves when `openssl` isn't on PATH.

use p12_keystore::{Certificate, KeyStore, KeyStoreEntry, PrivateKeyChain};
use sha2::{Digest, Sha256};
use std::process::Command;
use tempfile::tempdir;

/// Apple Configurator's hard-coded default PKCS#12 password.
const APPLE_PASSWORD: &str = "password";
/// Test alias used to round-trip the org identity through PFX.
const TEST_ALIAS: &str = "apple-org-test";

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn openssl_available() -> bool {
    Command::new("openssl")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Generate a self-signed 2048-bit RSA cert + key on disk with
/// the system `openssl` CLI (the same shape our project uses for
/// its test certs). Returns PEM/DER paths and the SHA-256 of the
/// cert DER — `None` if openssl is unavailable or build failed.
struct TestInputs {
    cert_pem: std::path::PathBuf,
    key_pem: std::path::PathBuf,
    cert_der: Vec<u8>,
    cert_fp: String,
    key_pkcs8_der: Vec<u8>,
}

fn build_test_inputs(dir: &std::path::Path) -> Option<TestInputs> {
    let cert_pem = dir.join("cert.pem");
    let key_pem = dir.join("key.pem");
    let ok = Command::new("openssl")
        .args(["genrsa", "-out"])
        .arg(&key_pem)
        .args(["2048"])
        .output()
        .ok()?
        .status
        .success()
        && Command::new("openssl")
            .args(["req", "-new", "-x509", "-key"])
            .arg(&key_pem)
            .args(["-out"])
            .arg(&cert_pem)
            .args(["-days", "1", "-subj", "/CN=Oracle Probe"])
            .output()
            .ok()?
            .status
            .success();
    if !ok {
        return None;
    }
    let cert_der = Command::new("openssl")
        .args(["x509", "-in"])
        .arg(&cert_pem)
        .args(["-outform", "DER"])
        .output()
        .ok()
        .filter(|o| o.status.success())?
        .stdout;
    let key_pkcs8_der = Command::new("openssl")
        .args([
            "pkcs8",
            "-topk8",
            "-nocrypt",
            "-in",
            &key_pem.to_string_lossy(),
            "-outform",
            "DER",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())?
        .stdout;
    let cert_fp = sha256_hex(&cert_der);
    Some(TestInputs {
        cert_pem,
        key_pem,
        cert_der,
        cert_fp,
        key_pkcs8_der,
    })
}

/// Build PFX using `openssl pkcs12 -export` — the oracle
/// implementation's encoder.
fn build_pfx_openssl(
    cert_pem: &std::path::Path,
    key_pem: &std::path::Path,
    password: &str,
    dest_dir: &std::path::Path,
) -> Option<Vec<u8>> {
    let pfx = dest_dir.join("openssl.p12");
    let ok = Command::new("openssl")
        .args(["pkcs12", "-export", "-inkey"])
        .arg(key_pem)
        .args(["-in"])
        .arg(cert_pem)
        .args(["-out"])
        .arg(&pfx)
        .args(["-password"])
        .arg(format!("pass:{password}"))
        .output()
        .ok()?
        .status
        .success();
    if !ok {
        return None;
    }
    std::fs::read(&pfx).ok()
}

/// Build PFX using `p12-keystore::KeyStore::writer` (the
/// migration target).
fn build_pfx_p12_keystore(
    cert_der: &[u8],
    key_pkcs8_der: &[u8],
    password: &str,
) -> Result<Vec<u8>, String> {
    let cert =
        Certificate::from_der(cert_der).map_err(|e| format!("Certificate::from_der: {e}"))?;
    let chain = PrivateKeyChain::new(key_pkcs8_der, TEST_ALIAS.as_bytes(), vec![cert]);
    let mut ks = KeyStore::new();
    ks.add_entry(TEST_ALIAS, KeyStoreEntry::PrivateKeyChain(chain));
    ks.writer(password)
        .write()
        .map_err(|e| format!("KeyStore::writer.write: {e}"))
}

/// Decode a PFX with `openssl pkcs12`, returning the cert DER
/// bytes (the project mirrors this shape but doesn't reuse the
/// fn — kept self-contained so the probe is independent of
/// production code paths).
fn decode_cert_openssl(pfx_der: &[u8], password: &str) -> Result<Vec<u8>, String> {
    let tmp = tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let pfx_path = tmp.path().join("in.p12");
    let cert_path = tmp.path().join("out-cert.pem");
    std::fs::write(&pfx_path, pfx_der).map_err(|e| format!("write pfx: {e}"))?;
    let cert_out = Command::new("openssl")
        .args(["pkcs12", "-in"])
        .arg(&pfx_path)
        .args([
            "-nokeys",
            "-clcerts",
            "-password",
            &format!("pass:{password}"),
            "-out",
        ])
        .arg(&cert_path)
        .output()
        .map_err(|e| format!("spawn openssl pkcs12: {e}"))?;
    if !cert_out.status.success() {
        return Err(format!(
            "openssl pkcs12 decode failed: {}",
            String::from_utf8_lossy(&cert_out.stderr)
        ));
    }
    let der = Command::new("openssl")
        .args([
            "x509",
            "-in",
            cert_path.to_str().unwrap(),
            "-outform",
            "DER",
        ])
        .output()
        .map_err(|e| format!("spawn openssl x509: {e}"))?
        .stdout;
    Ok(der)
}

/// Decode a PFX with `p12-keystore::KeyStore::from_pkcs12`,
/// returning the leaf (entity) cert DER.
fn decode_cert_p12_keystore(pfx_der: &[u8], password: &str) -> Result<Vec<u8>, String> {
    let ks = KeyStore::from_pkcs12(pfx_der, password)
        .map_err(|e| format!("KeyStore::from_pkcs12: {e}"))?;
    let (_alias, keychain) = ks
        .private_key_chain()
        .ok_or_else(|| "no private key chain in keystore".to_string())?;
    let leaf = keychain
        .chain()
        .first()
        .ok_or_else(|| "private key chain has no leaf cert".to_string())?;
    Ok(leaf.as_der().to_vec())
}

// ── Tests ──────────────────────────────────────────────────────────────

#[test]
fn openssl_built_pfx_decodes_with_p12_keystore() {
    if !openssl_available() {
        eprintln!("openssl CLI not on PATH; skipping");
        return;
    }
    let scratch = tempdir().unwrap();
    let Some(inputs) = build_test_inputs(scratch.path()) else {
        eprintln!("openssl test input build failed; skipping");
        return;
    };

    let pfx = match build_pfx_openssl(
        &inputs.cert_pem,
        &inputs.key_pem,
        APPLE_PASSWORD,
        scratch.path(),
    ) {
        Some(b) => b,
        None => {
            eprintln!("openssl pfx build failed; skipping");
            return;
        }
    };

    let cert_der = match decode_cert_p12_keystore(&pfx, APPLE_PASSWORD) {
        Ok(b) => b,
        Err(e) => panic!(
            "p12-keystore could not decode openssl-built PFX\n  \
             cause: {e}\n  \
             PFX size: {} bytes\n  \
             → this is the migration blocker in the decode direction:\n  \
               our current openssl shell-out emits a PFX shape that the\n  \
               pure-Rust PKCS#12 reference rejects. The fix is on the\n  \
               openssl-export side (algorithm / iteration / bag ordering)\n  \
               — the migration target then matches the openssl output.",
            pfx.len(),
        ),
    };

    assert_eq!(
        sha256_hex(&cert_der),
        inputs.cert_fp,
        "p12-keystore-recovered cert must fingerprint-match the input cert"
    );
}

#[test]
fn p12_keystore_built_pfx_decodes_with_openssl() {
    let scratch = tempdir().unwrap();
    let inputs = build_test_inputs(scratch.path())
        .expect("openssl test input build (skipped above if openssl unavailable)");
    let pfx = build_pfx_p12_keystore(&inputs.cert_der, &inputs.key_pkcs8_der, APPLE_PASSWORD)
        .expect("p12-keystore PFX build");

    let cert_der = match decode_cert_openssl(&pfx, APPLE_PASSWORD) {
        Ok(b) => b,
        Err(_) => {
            if !openssl_available() {
                eprintln!("openssl CLI not on PATH; skipping");
                return;
            }
            panic!(
                "openssl could not decode p12-keystore-built PFX\n  \
                 PFX size: {} bytes\n  \
                 → this is the migration blocker in the encode direction:\n  \
                   p12-keystore's default PKCS#12 parameters (mac algorithm,\n  \
                   encryption algorithm, iteration count) produce a PFX\n  \
                   shape that openssl rejects. Fix on the p12-keystore\n  \
                   writer builder — configure mac_algorithm and\n  \
                   encryption_algorithm to match openssl defaults.",
                pfx.len(),
            );
        }
    };

    assert_eq!(
        sha256_hex(&cert_der),
        inputs.cert_fp,
        "openssl-recovered cert from p12-keystore PFX must match input"
    );
}

#[test]
fn round_trip_cert_fingerprint_matches_across_implementations() {
    if !openssl_available() {
        eprintln!("openssl CLI not on PATH; skipping");
        return;
    }
    let scratch = tempdir().unwrap();
    let inputs = build_test_inputs(scratch.path()).expect("openssl test input build");
    let openssl_pfx = build_pfx_openssl(
        &inputs.cert_pem,
        &inputs.key_pem,
        APPLE_PASSWORD,
        scratch.path(),
    )
    .expect("openssl PFX build");
    let p12_keystore_pfx =
        build_pfx_p12_keystore(&inputs.cert_der, &inputs.key_pkcs8_der, APPLE_PASSWORD)
            .expect("p12-keystore PFX build");

    let from_openssl_pfx_via_p12_keystore = decode_cert_p12_keystore(&openssl_pfx, APPLE_PASSWORD)
        .expect("p12-keystore decodes openssl PFX");
    let from_openssl_pfx_via_openssl =
        decode_cert_openssl(&openssl_pfx, APPLE_PASSWORD).expect("openssl decodes openssl PFX");
    let from_p12_keystore_pfx_via_p12_keystore =
        decode_cert_p12_keystore(&p12_keystore_pfx, APPLE_PASSWORD)
            .expect("p12-keystore decodes its own PFX");
    let from_p12_keystore_pfx_via_openssl = decode_cert_openssl(&p12_keystore_pfx, APPLE_PASSWORD)
        .expect("openssl decodes p12-keystore PFX");

    let fingerprints = [
        ("input cert", inputs.cert_fp.clone()),
        (
            "openssl(encode)→p12-keystore(decode)",
            sha256_hex(&from_openssl_pfx_via_p12_keystore),
        ),
        (
            "openssl(encode)→openssl(decode)",
            sha256_hex(&from_openssl_pfx_via_openssl),
        ),
        (
            "p12-keystore(encode)→p12-keystore(decode)",
            sha256_hex(&from_p12_keystore_pfx_via_p12_keystore),
        ),
        (
            "p12-keystore(encode)→openssl(decode)",
            sha256_hex(&from_p12_keystore_pfx_via_openssl),
        ),
    ];

    let reference = &fingerprints[0].1;
    for (label, fp) in &fingerprints[1..] {
        assert_eq!(
            fp, reference,
            "all four encode × decode combinations must yield the input cert fingerprint\n  \
             divergent path: {label}"
        );
    }
}
