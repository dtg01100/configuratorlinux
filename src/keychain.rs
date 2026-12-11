//! Supervision cert generation (Phase 3 + Apple-compat follow-up).
//!
//! Generates a **single self-signed cert** whose subject matches the
//! exact format Apple Configurator 2 uses for a supervision identity:
//!
//! ```text
//! CN = "Apple Configurator: <name> (<UUID>)"
//! O  = <name>   (truncated to 64 chars per X.509 UPPER-BOUND)
//! C  = "US"
//! ```
//!
//! The cert is written to `root.pem` and `intermediate.pem` under
//! the supervision dir (the same PEM bytes — Apple uses one cert,
//! not a chain — but the `SupervisionChain` schema wants both
//! paths populated). The matching private key lands in
//! `intermediate.key`.
//!
//! Defaults match Apple Configurator 2:
//!   * Validity: 20 years
//!   * Key:     RSA-2048 (matches Apple Configurator 2's reference
//!     identity for fingerprint-stable re-enrollment)
//!
//! ECDSA P-256 is opt-in via `--key-type ecdsa-p256` for users who
//! prefer smaller, faster handshakes; Apple Configurator 2 itself
//! does not generate ECDSA identities, so the RSA default is the
//! one operators get for free.
//!
//! Re-running `enroll init` rotates the cert (the existing
//! supervision dir is wiped first), producing fresh fingerprints.
//! The `OrgStore::update` patch then writes the new
//! `SupervisionChain` onto the org JSON.

use crate::org::fingerprint_sha256;
use chrono::{DateTime, Utc};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair,
    KeyUsagePurpose, PKCS_RSA_SHA256,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use thiserror::Error;
use uuid::Uuid;

/// Key-algorithm choices for the supervision cert. `Rsa2048` is the
/// default because (a) Apple Configurator 2 itself generates RSA
/// identities and (b) the reference Apple Configurator identity was
/// RSA-2048 — keeping the default stable means re-enrolling a
/// device under a fresh cert doesn't churn the cert fingerprint
/// unless the operator explicitly asks for ECDSA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyType {
    /// 2048-bit RSA, signed with SHA-256. Apple Configurator 2's default.
    Rsa2048,
    /// NIST P-256 ECDSA. Smaller certs, faster handshakes; not what
    /// Apple generates by default.
    EcdsaP256,
}

impl KeyType {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyType::Rsa2048 => "rsa-2048",
            KeyType::EcdsaP256 => "ecdsa-p256",
        }
    }
}

impl FromStr for KeyType {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rsa-2048" | "rsa" => Ok(KeyType::Rsa2048),
            "ecdsa-p256" | "ecdsa" | "p256" => Ok(KeyType::EcdsaP256),
            _ => Err(format!(
                "unknown key type {s:?} (expected 'rsa-2048' or 'ecdsa-p256')"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct KeychainOpts {
    /// How long the cert is valid for. Default 20 years (matches Apple).
    pub validity: chrono::Duration,
    /// Org name — used in the CN ("Apple Configurator: <name> (<UUID>)")
    /// and O (truncated to 64 chars).
    pub org_name: String,
    /// Org UUID — embedded in the CN in canonical lowercase-hyphenated
    /// form. Required: the cert is useless to the device without it.
    pub org_id: Uuid,
    /// Key algorithm. Default RSA-2048.
    pub key_type: KeyType,
}

impl Default for KeychainOpts {
    fn default() -> Self {
        Self {
            validity: chrono::Duration::days(365 * 20),
            org_name: "<org-name>".into(),
            org_id: Uuid::nil(),
            key_type: KeyType::Rsa2048,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeychainArtifacts {
    pub root_path: PathBuf,
    pub intermediate_path: PathBuf,
    pub intermediate_key_path: PathBuf,
    pub root_fingerprint_sha256: String,
    pub intermediate_fingerprint_sha256: String,
    pub root_not_after: DateTime<Utc>,
    pub intermediate_not_after: DateTime<Utc>,
}

/// Read back the three PEMs `generate_chain` wrote into its staging
/// directory, in the order `OrgStore::save_with_new_chain` expects
/// (intermediate key, root certificate, intermediate certificate).
pub fn read_chain_pems(a: &KeychainArtifacts) -> std::io::Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    Ok((
        std::fs::read(&a.intermediate_key_path)?,
        std::fs::read(&a.root_path)?,
        std::fs::read(&a.intermediate_path)?,
    ))
}

/// The persisted form of a freshly generated chain: identical fields,
/// but this is what `org.json` records. `From` collapses the
/// hand-written 7-field copies that lived at every generate site.
impl From<KeychainArtifacts> for crate::org::SupervisionChain {
    fn from(a: KeychainArtifacts) -> Self {
        Self {
            root_path: a.root_path,
            intermediate_path: a.intermediate_path,
            intermediate_key_path: a.intermediate_key_path,
            root_fingerprint_sha256: a.root_fingerprint_sha256,
            intermediate_fingerprint_sha256: a.intermediate_fingerprint_sha256,
            root_not_after: a.root_not_after,
            intermediate_not_after: a.intermediate_not_after,
        }
    }
}

#[derive(Debug, Error)]
pub enum KeychainError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("rcgen error: {0}")]
    Rcgen(String),
}

impl From<rcgen::Error> for KeychainError {
    fn from(e: rcgen::Error) -> Self {
        KeychainError::Rcgen(e.to_string())
    }
}

/// Build the canonical Apple-Configurator-2 supervision cert and
/// write it (plus the matching private key) into `dir` under the
/// standard `root.pem` / `intermediate.pem` / `intermediate.key`
/// filenames. The same PEM bytes are written to both `root.pem`
/// and `intermediate.pem` because the cert is self-signed — Apple
/// Configurator 2 doesn't use a chain — and the
/// `SupervisionChain` schema needs both paths populated.
pub fn generate_chain(dir: &Path, opts: KeychainOpts) -> Result<KeychainArtifacts, KeychainError> {
    // The chain's private key signs supervision profiles, so the
    // directory holding it is 0700 and the key file 0600
    // (`secret_fs`, which also tightens an existing looser path).
    crate::secret_fs::ensure_private_dir(dir)?;

    // Key generation. RSA path uses the `aws_lc_rs` rcgen feature
    // (Ring doesn't implement RSA keygen; see rcgen 0.13 key_pair.rs).
    let key = match opts.key_type {
        KeyType::Rsa2048 => KeyPair::generate_for(&PKCS_RSA_SHA256)?,
        KeyType::EcdsaP256 => KeyPair::generate()?,
    };

    let mut params = CertificateParams::new(vec![format!(
        "configuratorlinux-supervisor-{}",
        opts.org_id.hyphenated()
    )])?;
    let mut dn = DistinguishedName::new();
    // CN = "Apple Configurator: <name> (<UUID>)" — the magic string
    // that Apple Configurator 2 looks for to bind an identity to a
    // device's MDM enrollment. Lowercase hyphenated UUID is the
    // canonical form `apple_legacy_import::extract_uuid_from_cn`
    // also expects, so re-enrollment from a fresh cert picks up the
    // same identity.
    let cn = format!(
        "Apple Configurator: {} ({})",
        opts.org_name,
        opts.org_id.hyphenated()
    );
    dn.push(DnType::CommonName, cn);
    // X.509 UPPER-BOUND on UTA8String/PrintableString O is 64 chars.
    // Apple's own CN runs much longer than 64, but only the O is
    // bounded. Truncate at char boundaries (the org name is
    // typically ASCII but handle multibyte correctly).
    let org_truncated: String = opts.org_name.chars().take(64).collect();
    dn.push(DnType::OrganizationName, org_truncated);
    dn.push(DnType::CountryName, "US");
    params.distinguished_name = dn;
    // Apple Configurator's cert is a CA (the device chains its
    // supervision identity off it). Constrained(0) prevents the
    // cert from signing other CAs.
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];

    let not_after = Utc::now() + opts.validity;
    params.not_after = chrono_to_offset(not_after);

    let cert: Certificate = params.self_signed(&key)?;
    let cert_pem = cert.pem();
    let cert_der = cert.der().to_vec();

    // Apple uses a single self-signed cert; write it under both
    // names so the SupervisionChain schema (root + intermediate +
    // key) is satisfied and the export path can read either one.
    // Atomic writes: a torn cert write would leave a chain that
    // fails its fingerprint check on the next load.
    let root_path = dir.join("root.pem");
    let intermediate_path = dir.join("intermediate.pem");
    let intermediate_key_path = dir.join("intermediate.key");
    crate::secret_fs::write_atomic(&root_path, cert_pem.as_bytes())?;
    crate::secret_fs::write_atomic(&intermediate_path, cert_pem.as_bytes())?;
    crate::secret_fs::write_secret(&intermediate_key_path, key.serialize_pem().as_bytes())?;

    let root_fp = fingerprint_sha256(&cert_der);
    // Same cert is "intermediate" — fingerprint must match.
    let int_fp = root_fp.clone();

    Ok(KeychainArtifacts {
        root_path,
        intermediate_path,
        intermediate_key_path,
        root_fingerprint_sha256: root_fp,
        intermediate_fingerprint_sha256: int_fp,
        root_not_after: not_after,
        intermediate_not_after: not_after,
    })
}

/// Convert chrono::DateTime<Utc> to time::OffsetDateTime (rcgen's clock).
fn chrono_to_offset(t: DateTime<Utc>) -> time::OffsetDateTime {
    time::OffsetDateTime::from_unix_timestamp(t.timestamp())
        .expect("timestamp out of range for time::OffsetDateTime")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::org::SupervisionChain;
    use crate::org_store::OrgStore;

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn opts(name: &str) -> KeychainOpts {
        KeychainOpts {
            org_name: name.into(),
            org_id: uuid::Uuid::parse_str("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f").unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn root_and_intermediate_are_the_same_cert() {
        // Apple Configurator 2 uses one self-signed cert; we store
        // the same PEM under both names. Reading the files back
        // must yield byte-identical cert bodies.
        let tmp = temp_dir();
        let artifacts = generate_chain(tmp.path(), opts("Acme")).unwrap();
        let a = std::fs::read(&artifacts.root_path).unwrap();
        let b = std::fs::read(&artifacts.intermediate_path).unwrap();
        assert_eq!(
            a, b,
            "root.pem and intermediate.pem must be byte-identical for a self-signed cert"
        );
        assert_eq!(
            artifacts.root_fingerprint_sha256,
            artifacts.intermediate_fingerprint_sha256,
        );
    }

    #[cfg(unix)]
    mod key_file_modes {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn mode_of(path: &Path) -> u32 {
            std::fs::metadata(path).expect("stat").permissions().mode() & 0o777
        }

        #[test]
        fn a_generated_chain_leaves_the_key_0600_and_the_dir_0700() {
            let tmp = temp_dir();
            let dir = tmp.path().join("supervision").join("org-id");
            let artifacts = generate_chain(&dir, opts("Acme")).unwrap();
            assert_eq!(
                mode_of(&artifacts.intermediate_key_path),
                0o600,
                "the supervision private key must not be group/world readable"
            );
            assert_eq!(
                mode_of(&dir),
                0o700,
                "the directory holding the key must be owner-only"
            );
        }

        #[test]
        fn regenerating_tightens_a_pre_existing_loose_key_and_dir() {
            // The real regression: an install whose key was written by an
            // older build (0644) or restored from a backup keeps those
            // bits unless the writer sets them explicitly.
            let tmp = temp_dir();
            let dir = tmp.path().join("supervision").join("org-id");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let key = dir.join("intermediate.key");
            std::fs::write(&key, b"old key\n").unwrap();
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();

            let artifacts = generate_chain(&dir, opts("Acme")).unwrap();

            assert_eq!(mode_of(&artifacts.intermediate_key_path), 0o600);
            assert_eq!(mode_of(&dir), 0o700);
        }
    }

    #[test]
    fn cert_subject_matches_apple_format() {
        // The round-trip whole point: CN must be exactly
        // `Apple Configurator: <name> (<UUID>)` so the device
        // recognises it as a supervision identity.
        let tmp = temp_dir();
        let id = uuid::Uuid::parse_str("a1b2c3d4-e5f6-4789-8abc-def012345678").unwrap();
        let artifacts = generate_chain(
            tmp.path(),
            KeychainOpts {
                org_name: "Acme Corporation".into(),
                org_id: id,
                ..Default::default()
            },
        )
        .unwrap();

        if crate::testutil::openssl_available() {
            {
                let s = crate::testutil::openssl_ok(&[
                    "x509".as_ref(),
                    "-in".as_ref(),
                    artifacts.root_path.as_os_str(),
                    "-noout".as_ref(),
                    "-subject".as_ref(),
                    "-issuer".as_ref(),
                ]);
                let expected_cn =
                    "CN=Apple Configurator: Acme Corporation (a1b2c3d4-e5f6-4789-8abc-def012345678)";
                assert!(
                    s.contains(expected_cn),
                    "expected {expected_cn:?} in subject line, got:\n{s}"
                );
                // Self-signed: the subject and issuer RDN sequences
                // must be identical (only the leading "subject=" /
                // "issuer=" label differs). Compare with the label
                // stripped so a future openssl that adds more
                // fields doesn't false-fail the test.
                let subject = s
                    .lines()
                    .find(|l| l.starts_with("subject="))
                    .map(|l| l.trim_start_matches("subject=").to_string())
                    .unwrap_or_default();
                let issuer = s
                    .lines()
                    .find(|l| l.starts_with("issuer="))
                    .map(|l| l.trim_start_matches("issuer=").to_string())
                    .unwrap_or_default();
                assert_eq!(
                    subject, issuer,
                    "subject and issuer must be identical (self-signed); subject={subject:?} issuer={issuer:?}"
                );
            }
        }
    }

    #[test]
    fn cert_is_valid_for_about_20_years() {
        let tmp = temp_dir();
        let artifacts = generate_chain(tmp.path(), opts("Acme")).unwrap();
        let now = Utc::now();
        let expected = chrono::Duration::days(365 * 20);
        let actual = artifacts.root_not_after - now;
        let diff = (actual - expected).num_days().abs();
        assert!(
            diff <= 1,
            "cert validity should be ~20y (got {} days, expected ~{} days)",
            actual.num_days(),
            expected.num_days()
        );
    }

    #[test]
    fn root_signs_intermediate_and_openssl_verify_succeeds() {
        // With a self-signed cert, `openssl verify -CAfile root.pem
        // intermediate.pem` still works because the CAfile is the
        // same cert as the leaf. Smoke-test that.
        let tmp = temp_dir();
        let dir = tmp.path().to_path_buf();
        let artifacts = generate_chain(&dir, opts("Acme")).unwrap();
        for p in [
            &artifacts.root_path,
            &artifacts.intermediate_path,
            &artifacts.intermediate_key_path,
        ] {
            let meta = std::fs::metadata(p).unwrap();
            assert!(meta.len() > 0, "{p:?} should be non-empty");
        }
        if crate::testutil::openssl_available() {
            let s = crate::testutil::openssl_ok(&[
                "verify".as_ref(),
                "-CAfile".as_ref(),
                artifacts.root_path.as_os_str(),
                artifacts.intermediate_path.as_os_str(),
            ]);
            assert!(s.contains("OK"), "expected 'OK' in openssl output, got {s}");
        } else {
            eprintln!("openssl not available; falling back to fingerprint self-check");
            let pem_bytes = std::fs::read(&artifacts.intermediate_path).unwrap();
            let parsed = pem::parse(&pem_bytes).unwrap();
            let fp = fingerprint_sha256(parsed.contents());
            assert_eq!(fp, artifacts.intermediate_fingerprint_sha256);
        }
    }

    #[test]
    fn fingerprints_match_on_disk_files() {
        let tmp = temp_dir();
        let artifacts = generate_chain(tmp.path(), opts("Acme")).unwrap();
        for (path, expected) in [
            (&artifacts.root_path, &artifacts.root_fingerprint_sha256),
            (
                &artifacts.intermediate_path,
                &artifacts.intermediate_fingerprint_sha256,
            ),
        ] {
            let pem_bytes = std::fs::read(path).unwrap();
            let parsed = pem::parse(&pem_bytes).unwrap();
            let fp = fingerprint_sha256(parsed.contents());
            assert_eq!(&fp, expected, "fingerprint drift for {path:?}");
        }
    }

    #[test]
    fn not_after_timestamps_are_in_the_future_and_equal() {
        let tmp = temp_dir();
        let artifacts = generate_chain(tmp.path(), opts("Acme")).unwrap();
        let now = Utc::now();
        // Self-signed: root and intermediate are the same cert,
        // so both `not_after`s must be equal (not strictly
        // ordered as in the previous root+intermediate design).
        assert!(artifacts.root_not_after > now);
        assert!(artifacts.intermediate_not_after > now);
        assert_eq!(artifacts.root_not_after, artifacts.intermediate_not_after);
    }

    #[test]
    fn re_running_with_new_dir_yields_new_fingerprints() {
        let tmp = temp_dir();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        let a = generate_chain(&dir_a, opts("A")).unwrap();
        let b = generate_chain(&dir_b, opts("B")).unwrap();
        assert_ne!(a.root_fingerprint_sha256, b.root_fingerprint_sha256);
        assert_ne!(
            a.intermediate_fingerprint_sha256,
            b.intermediate_fingerprint_sha256
        );
    }

    #[test]
    fn artifacts_can_be_loaded_by_org_store_fingerprint_check() {
        let tmp = temp_dir();
        // Generate into the canonical supervision dir so the confinement
        // in `validate_chain` sees the store layout it enforces.
        let dir = tmp
            .path()
            .join("supervision")
            .join("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f");
        let artifacts = generate_chain(&dir, opts("Acme")).unwrap();
        let chain = SupervisionChain::from(artifacts.clone());
        let org = crate::org::Org {
            id: uuid::Uuid::parse_str("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f").unwrap(),
            name: "Acme".into(),
            mdm_url: url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            supervision_chain: Some(chain),
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        org.validate_schema().unwrap();
        org.validate_chain(tmp.path())
            .expect("chain should validate");

        let store = OrgStore::new(tmp.path());
        let path = store.orgs_dir().join(format!("{}.json", org.id));
        org.save(&path).unwrap();
        let loaded = store.get(org.id).unwrap();
        assert!(loaded.supervision_chain.is_some());
    }

    #[test]
    fn enroll_init_uses_apple_compatible_subject() {
        // Headline acceptance test for the cert format: the CN
        // must match Apple's magic prefix + paren'd UUID pattern,
        // the cert must be self-signed, validity must be ~20y, and
        // (by default) the key must be RSA 2048.
        let tmp = temp_dir();
        let id = uuid::Uuid::parse_str("a1b2c3d4-e5f6-4789-8abc-def012345678").unwrap();
        let artifacts = generate_chain(
            tmp.path(),
            KeychainOpts {
                org_name: "Acme Corp".into(),
                org_id: id,
                ..Default::default()
            },
        )
        .unwrap();
        if crate::testutil::openssl_available() {
            {
                let s = crate::testutil::openssl_ok(&[
                    "x509".as_ref(),
                    "-in".as_ref(),
                    artifacts.root_path.as_os_str(),
                    "-noout".as_ref(),
                    "-subject".as_ref(),
                    "-dates".as_ref(),
                    "-text".as_ref(),
                ]);
                let expected_cn =
                    "CN=Apple Configurator: Acme Corp (a1b2c3d4-e5f6-4789-8abc-def012345678)";
                assert!(s.contains(expected_cn), "expected {expected_cn:?} in:\n{s}");
                assert!(
                    s.contains("Issuer: CN=Apple Configurator: Acme Corp"),
                    "issuer CN should mirror the subject (self-signed):\n{s}"
                );
                let now = Utc::now();
                let year_plus_20 = (now + chrono::Duration::days(365 * 20))
                    .format("%Y")
                    .to_string();
                assert!(
                    s.contains(&year_plus_20),
                    "notAfter should be in {year_plus_20} (year of now+20y):\n{s}"
                );
                if s.contains("Public-Key:") {
                    let line = s
                        .lines()
                        .find(|l| l.contains("Public-Key:"))
                        .unwrap_or_default();
                    assert!(
                        line.contains("(2048 bit)"),
                        "default key should be RSA 2048, got line: {line}"
                    );
                }
            }
        }
    }

    #[test]
    fn ecdsa_p256_key_type_produces_ec_cert() {
        let tmp = temp_dir();
        let artifacts = generate_chain(
            tmp.path(),
            KeychainOpts {
                key_type: KeyType::EcdsaP256,
                ..opts("Acme")
            },
        )
        .unwrap();
        if crate::testutil::openssl_available() {
            {
                let s = crate::testutil::openssl_ok(&[
                    "x509".as_ref(),
                    "-in".as_ref(),
                    artifacts.root_path.as_os_str(),
                    "-noout".as_ref(),
                    "-text".as_ref(),
                ]);
                if s.contains("Public Key Algorithm:") {
                    let line = s
                        .lines()
                        .find(|l| l.contains("Public Key Algorithm:"))
                        .unwrap_or_default();
                    assert!(
                        line.to_lowercase().contains("ec"),
                        "expected ECDSA public key algorithm, got: {line}"
                    );
                }
            }
        }
    }

    #[test]
    fn key_type_parses_short_and_long_forms() {
        assert_eq!("rsa-2048".parse::<KeyType>().unwrap(), KeyType::Rsa2048);
        assert_eq!("rsa".parse::<KeyType>().unwrap(), KeyType::Rsa2048);
        assert_eq!("ecdsa-p256".parse::<KeyType>().unwrap(), KeyType::EcdsaP256);
        assert_eq!("ecdsa".parse::<KeyType>().unwrap(), KeyType::EcdsaP256);
        assert_eq!("p256".parse::<KeyType>().unwrap(), KeyType::EcdsaP256);
        assert!("nonsense".parse::<KeyType>().is_err());
    }

    #[test]
    fn org_name_longer_than_64_chars_truncates_in_org_field() {
        let tmp = temp_dir();
        let long_name = "X".repeat(200);
        let artifacts = generate_chain(
            tmp.path(),
            KeychainOpts {
                org_name: long_name,
                ..opts("Acme")
            },
        )
        .unwrap();
        if crate::testutil::openssl_available() {
            {
                let s = crate::testutil::openssl_ok(&[
                    "x509".as_ref(),
                    "-in".as_ref(),
                    artifacts.root_path.as_os_str(),
                    "-noout".as_ref(),
                    "-subject".as_ref(),
                ]);
                let o_marker = "O = ";
                if let Some(pos) = s.find(o_marker) {
                    let rest = &s[pos + o_marker.len()..];
                    let o_value = rest.lines().next().unwrap_or("").trim();
                    assert!(
                        o_value.chars().count() <= 64,
                        "O should be <= 64 chars, got {} chars: {o_value:?}",
                        o_value.chars().count()
                    );
                }
            }
        }
        let pem_bytes = std::fs::read(&artifacts.root_path).unwrap();
        let parsed = pem::parse(&pem_bytes).unwrap();
        assert!(!parsed.contents().is_empty());
    }
}
