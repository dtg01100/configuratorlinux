//! PEM keybag builder for `MobileConfigService.escalate` and
//! `install_profile_silent`.
//!
//! Per the [pymobiledevice3 reference][1] and `supervised.py`:
//! the supervision identity file is a single PEM file containing
//! *first* a private key (PKCS#8 — PKCS#1 also accepted by
//! `load_pem_private_key`) and *then* the corresponding certificate.
//! The device reads both blocks back out and uses them to satisfy the
//! `Escalate` challenge-response that unlocks privileged operations.
//!
//! Generation order matters: at enrollment time we write the
//! intermediate's PKCS#8 key, then its cert, into one file and pass
//! that path to the service.
//!
//! [1]: pymobiledevice3/services/mobile_config.py

use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KeybagError {
    #[error("io error reading key or cert: {0}")]
    Io(#[from] std::io::Error),
    #[error("empty key file at {path}")]
    EmptyKey { path: std::path::PathBuf },
    #[error("empty cert file at {path}")]
    EmptyCert { path: std::path::PathBuf },
    #[error("keybag invalid: {0}")]
    Invalid(String),
}

/// Build the PEM keybag consumed by
/// `MobileConfigService.escalate` / `install_profile_silent`.
///
/// `key_pem_path` must contain a PEM private key (PKCS#8 preferred;
/// the device's PEM decoder accepts PKCS#1 too).
/// `cert_pem_path` must contain the matching PEM certificate.
///
/// The resulting file is the concatenation of `key || cert`. The
/// device reads the key from the first `-----BEGIN <KEY>-----` block
/// and the cert from the first `-----BEGIN CERTIFICATE-----` block.
pub fn create(key_pem_path: &Path, cert_pem_path: &Path, out: &Path) -> Result<(), KeybagError> {
    let mut key = std::fs::read(key_pem_path)?;
    let mut cert = std::fs::read(cert_pem_path)?;
    if key.is_empty() {
        return Err(KeybagError::EmptyKey {
            path: key_pem_path.to_path_buf(),
        });
    }
    if cert.is_empty() {
        return Err(KeybagError::EmptyCert {
            path: cert_pem_path.to_path_buf(),
        });
    }
    let prefix = String::from_utf8_lossy(&key);
    if !prefix.contains("PRIVATE KEY") {
        return Err(KeybagError::Invalid(format!(
            "no PRIVATE KEY block in {key_pem_path:?}"
        )));
    }
    let prefix_c = String::from_utf8_lossy(&cert);
    if !prefix_c.contains("CERTIFICATE") {
        return Err(KeybagError::Invalid(format!(
            "no CERTIFICATE block in {cert_pem_path:?}"
        )));
    }
    key.append(&mut cert);
    // The concatenation contains the supervision private key: write it
    // 0600 from the start, not at the umask's mercy.
    crate::secret_fs::write_secret(out, &key)?;
    Ok(())
}

/// Convenience: extract the DER-encoded cert bytes from a keybag file.
/// Used by [`CloudConfigPayload`] to populate
/// `SupervisorHostCertificates` (see [`crate::cloud_config`]).
///
/// We just slice out the cert PEM block and hand the contents (already
/// DER per the `pem` crate) back to the caller.
#[cfg(test)]
pub fn cert_der_from_keybag(keybag_path: &Path) -> Result<Vec<u8>, KeybagError> {
    let bytes = std::fs::read(keybag_path)?;
    let s = std::str::from_utf8(&bytes)
        .map_err(|e| KeybagError::Invalid(format!("non-utf8 keybag: {e}")))?;
    let begin = s
        .find("-----BEGIN CERTIFICATE-----")
        .ok_or_else(|| KeybagError::Invalid("no CERTIFICATE block in keybag".into()))?;
    let body_start = begin + "-----BEGIN CERTIFICATE-----".len();
    let end = s[body_start..]
        .find("-----END CERTIFICATE-----")
        .ok_or_else(|| KeybagError::Invalid("no CERTIFICATE END marker in keybag".into()))?
        + body_start;
    let block = &s[begin..end + "-----END CERTIFICATE-----".len()];
    let parsed =
        pem::parse(block).map_err(|e| KeybagError::Invalid(format!("pem parse failed: {e}")))?;
    Ok(parsed.into_contents())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two-byte minimal PEM blocks, parseable by `pem::parse` but not
    /// actually loadable keys/certs. The keybag builder doesn't need
    /// key/cert DER semantics — only the PEM markers — so this keeps
    /// tests hermetic and fast (no crypto init).
    const FAKE_KEY_PEM: &[u8] = b"-----BEGIN PRIVATE KEY-----\nZm9v\n-----END PRIVATE KEY-----\n";
    const FAKE_CERT_PEM: &[u8] = b"-----BEGIN CERTIFICATE-----\nYmFy\n-----END CERTIFICATE-----\n";

    #[test]
    fn keybag_concatenates_key_then_cert() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("k.pem");
        let cert_path = tmp.path().join("c.pem");
        let kb_path = tmp.path().join("keybag.pem");
        std::fs::write(&key_path, FAKE_KEY_PEM).unwrap();
        std::fs::write(&cert_path, FAKE_CERT_PEM).unwrap();
        create(&key_path, &cert_path, &kb_path).unwrap();
        let contents = std::fs::read_to_string(&kb_path).unwrap();
        assert!(contents.contains("PRIVATE KEY"));
        assert!(contents.contains("CERTIFICATE"));
        let key_pos = contents.find("PRIVATE KEY").unwrap();
        let cert_pos = contents.find("CERTIFICATE").unwrap();
        assert!(key_pos < cert_pos);
    }

    #[cfg(unix)]
    #[test]
    fn keybag_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("k.pem");
        let cert_path = tmp.path().join("c.pem");
        let kb_path = tmp.path().join("keybag.pem");
        std::fs::write(&key_path, FAKE_KEY_PEM).unwrap();
        std::fs::write(&cert_path, FAKE_CERT_PEM).unwrap();
        create(&key_path, &cert_path, &kb_path).unwrap();
        let mode = std::fs::metadata(&kb_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the keybag contains a private key");
    }

    #[test]
    fn keybag_rejects_missing_key_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cert_path = tmp.path().join("c.pem");
        std::fs::write(&cert_path, FAKE_CERT_PEM).unwrap();
        let res = create(
            &tmp.path().join("nope.pem"),
            &cert_path,
            &tmp.path().join("out"),
        );
        assert!(matches!(res, Err(KeybagError::Io(_))));
    }

    #[test]
    fn keybag_rejects_missing_cert_file() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("k.pem");
        std::fs::write(&key_path, FAKE_KEY_PEM).unwrap();
        let res = create(
            &key_path,
            &tmp.path().join("nope.pem"),
            &tmp.path().join("out"),
        );
        assert!(matches!(res, Err(KeybagError::Io(_))));
    }

    #[test]
    fn keybag_rejects_key_without_private_key_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("k.pem");
        let cert_path = tmp.path().join("c.pem");
        std::fs::write(&key_path, b"not a PEM key").unwrap();
        std::fs::write(&cert_path, FAKE_CERT_PEM).unwrap();
        let res = create(&key_path, &cert_path, &tmp.path().join("out"));
        assert!(matches!(res, Err(KeybagError::Invalid(_))));
    }

    #[test]
    fn keybag_rejects_cert_without_certificate_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("k.pem");
        let cert_path = tmp.path().join("c.pem");
        std::fs::write(&key_path, FAKE_KEY_PEM).unwrap();
        std::fs::write(&cert_path, b"not a PEM cert").unwrap();
        let res = create(&key_path, &cert_path, &tmp.path().join("out"));
        assert!(matches!(res, Err(KeybagError::Invalid(_))));
    }

    #[test]
    fn cert_der_from_keybag_extracts_cert_block() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("k.pem");
        let cert_path = tmp.path().join("c.pem");
        let kb_path = tmp.path().join("keybag.pem");
        std::fs::write(&key_path, FAKE_KEY_PEM).unwrap();
        std::fs::write(&cert_path, FAKE_CERT_PEM).unwrap();
        create(&key_path, &cert_path, &kb_path).unwrap();
        let der = cert_der_from_keybag(&kb_path).unwrap();
        // "bar" = b64-decoded = [0x6d, 0x61, 0x72] = "mar"... wait:
        // base64("bar") = "YmFy" -> [0x62, 0x61, 0x72]. Check.
        assert_eq!(der, b"bar");
    }
}
