//! End-to-end smoke test for `org import --from <file.organization>`.
//!
//! Builds a real PKCS#12 blob with the system `openssl`, wraps it
//! in an Apple-style `.organization` binary plist, runs the binary
//! against it, and verifies the supervision chain was written.
//!
//! Skipped on non-Unix and when `openssl` isn't on PATH (CI on
//! Windows would have nothing to vendor and no system openssl).

#![cfg(not(target_os = "windows"))]

use std::path::Path;
use std::process::Command;

fn openssl_available() -> bool {
    Command::new("openssl")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn build_pkcs12(dir: &Path, password: &str) -> Option<Vec<u8>> {
    let key = dir.join("key.pem");
    let cert = dir.join("cert.pem");
    let pfx = dir.join("out.p12");
    let ok = Command::new("openssl")
        .args(["genrsa", "-out"])
        .arg(&key)
        .args(["2048"])
        .output()
        .ok()?
        .status
        .success()
        && Command::new("openssl")
            .args(["req", "-new", "-x509", "-key"])
            .arg(&key)
            .args(["-out"])
            .arg(&cert)
            .args([
                "-days",
                "3650",
                "-subj",
                "/CN=Apple Configurator: Apple Org Import Smoke (11111111-2222-4333-8444-555555555555)",
            ])
            .output()
            .ok()?
            .status
            .success()
        && Command::new("openssl")
            .args(["pkcs12", "-export", "-inkey"])
            .arg(&key)
            .args(["-in"])
            .arg(&cert)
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

fn build_organization_plist(dir: &Path, pfx_der: &[u8]) -> std::path::PathBuf {
    let path = dir.join("smoke.organization");
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "name".into(),
        plist::Value::String("Smoke Apple Org".into()),
    );
    dict.insert(
        "UUID".into(),
        plist::Value::String("11111111-2222-4333-8444-555555555555".into()),
    );
    dict.insert(
        "mdmServer".into(),
        plist::Value::String("https://mdm.smoke.example.com/mdm".into()),
    );
    dict.insert(
        "identityReference".into(),
        plist::Value::Data(pfx_der.to_vec()),
    );
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict)).unwrap();
    std::fs::write(&path, &buf).unwrap();
    path
}

#[test]
#[cfg(not(target_os = "windows"))]
fn apple_organization_import_writes_supervision_chain() {
    if !openssl_available() {
        eprintln!("openssl CLI not on PATH; skipping");
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let pfx = match build_pkcs12(scratch.path(), "password") {
        Some(b) => b,
        None => {
            eprintln!("openssl pkcs12 build failed; skipping");
            return;
        }
    };
    let org_file = build_organization_plist(scratch.path(), &pfx);
    let config_dir = scratch.path().join("config");

    let output = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .arg("org")
        .arg("import")
        .arg("--from")
        .arg(&org_file)
        .arg("--yes")
        .arg("--config-dir")
        .arg(&config_dir)
        .output()
        .expect("binary should run");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "org import --from .organization should succeed; exit={:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code()
    );
    // Org JSON must be in canonical location.
    let orgs_dir = config_dir.join("orgs");
    assert!(
        orgs_dir
            .join("11111111-2222-4333-8444-555555555555.json")
            .exists(),
        "org JSON should be written; orgs_dir contents: {:?}",
        std::fs::read_dir(&orgs_dir)
            .map(|rd| rd.flatten().count())
            .unwrap_or(0)
    );
    // Supervision chain directory must exist.
    let sup_dir = config_dir
        .join("supervision")
        .join("11111111-2222-4333-8444-555555555555");
    assert!(
        sup_dir.join("root.pem").exists(),
        "root.pem missing in {sup_dir:?}"
    );
    assert!(
        sup_dir.join("intermediate.pem").exists(),
        "intermediate.pem missing in {sup_dir:?}"
    );
    assert!(
        sup_dir.join("intermediate.key").exists(),
        "intermediate.key missing in {sup_dir:?}"
    );
    // Cert + key must be non-empty.
    for name in ["root.pem", "intermediate.pem", "intermediate.key"] {
        let meta = std::fs::metadata(sup_dir.join(name)).unwrap();
        assert!(
            meta.len() > 0,
            "{name} should be non-empty (got {} bytes)",
            meta.len()
        );
    }
    // The private key must not be readable by other local accounts, and
    // its directory must be owner-only (audit P0-2). Checked here because
    // this is the one test that drives the real binary end-to-end.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| {
            std::fs::metadata(p)
                .expect("stat supervision artifact")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(
            mode(&sup_dir.join("intermediate.key")),
            0o600,
            "the imported supervision key must be 0600"
        );
        assert_eq!(mode(&sup_dir), 0o700, "the chain dir must be 0700");
    }
    // Org JSON must contain the supervision_chain block.
    let raw = std::fs::read_to_string(orgs_dir.join("11111111-2222-4333-8444-555555555555.json"))
        .unwrap();
    assert!(
        raw.contains("supervision_chain"),
        "org JSON should mention supervision_chain; got: {raw}"
    );
}
