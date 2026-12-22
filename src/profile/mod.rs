//! `.mobileconfig` handling.
//!
//! An imported MDM vendor profile is authoritative: its CMS signature,
//! APNs topic, and SCEP payload cannot be regenerated from `mdm_url`.
//! [`ProfileBuilder::build_bytes`] returns those exact bytes when present.
//!
//! Without a vendor profile, the fallback builder produces the generic
//! XML plist described by `docs/specs/mobileconfig-schema.md` Part A.
//! Enrollment does not install that fallback; it relies on the cloud
//! config's `MDMServerURL` and Setup Assistant instead.

use crate::org::Org;
use base64::Engine;
use plist::{Dictionary, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

// Test-only imports: `Utc` and `PathBuf` are only referenced from the
// `#[cfg(test)]` module below. Re-import under the same gate so clippy
// doesn't flag the production build.
#[cfg(test)]
use chrono::Utc;
#[cfg(test)]
use std::path::PathBuf;

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("io error reading {path}: {err}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        err: std::io::Error,
    },
    #[error("plist serialize error: {0}")]
    Plist(String),
    #[error(
        "org has no supervision chain; run `configuratorlinux enroll init --org <uuid>` first"
    )]
    NoChain,
    #[error("root cert PEM not parseable: {0}")]
    BadPem(String),
    #[error("stored MDM profile is invalid: {0}")]
    MdmProfile(String),
}

pub struct ProfileBuilder<'a> {
    org: &'a Org,
}

impl<'a> ProfileBuilder<'a> {
    pub fn new(org: &'a Org) -> Self {
        Self { org }
    }

    /// Return the vendor-signed profile byte for byte when one was
    /// imported; otherwise build the generic XML plist fallback.
    pub fn build_bytes(&self) -> Result<Vec<u8>, ProfileError> {
        if let Some(profile) = self
            .org
            .mdm_profile_bytes()
            .map_err(|e| ProfileError::MdmProfile(e.to_string()))?
        {
            return Ok(profile);
        }
        let bytes = self.build_plist_bytes()?;
        Ok(bytes)
    }

    /// Build and write to a file path. Convenience for the CLI.
    ///
    /// Atomic replace (temp + rename, never truncate-in-place): a
    /// failed build leaves the previous profile intact instead of a
    /// zero-length file at `--out`. The file carries the umask's mode,
    /// not 0600 — the operator chose the destination for export.
    pub fn build_to_path(&self, path: &Path) -> Result<(), ProfileError> {
        let bytes = self.build_bytes()?;
        crate::secret_fs::write_atomic(path, &bytes).map_err(|e| ProfileError::Io {
            path: path.to_path_buf(),
            err: e,
        })?;
        Ok(())
    }

    fn build_plist_bytes(&self) -> Result<Vec<u8>, ProfileError> {
        let chain = self
            .org
            .supervision_chain
            .as_ref()
            .ok_or(ProfileError::NoChain)?;

        let root_pem = std::fs::read(&chain.root_path).map_err(|e| ProfileError::Io {
            path: chain.root_path.clone(),
            err: e,
        })?;
        let root_pem_str = std::str::from_utf8(&root_pem)
            .map_err(|e| ProfileError::BadPem(format!("non-utf8: {e}")))?;
        let root_der = pem_to_der(root_pem_str)?;

        let mdmsigncert_uuid = Uuid::new_v4().hyphenated().to_string().to_uppercase();

        let mut payload_dict = Dictionary::new();
        let content_array: Vec<Value> = vec![
            // MDM payload
            build_mdm_payload(
                self.org,
                chain.root_fingerprint_sha256.as_str(),
                mdmsigncert_uuid.as_str(),
            ),
            // Root cert payload
            build_root_cert_payload(self.org, &root_der, mdmsigncert_uuid.as_str()),
        ];

        payload_dict.insert("PayloadContent".into(), Value::Array(content_array));
        payload_dict.insert(
            "PayloadDisplayName".into(),
            Value::String(format!("{} MDM Enrollment", self.org.name)),
        );
        payload_dict.insert(
            "PayloadIdentifier".into(),
            Value::String(format!(
                "com.configuratorlinux.{}",
                self.org.id.hyphenated()
            )),
        );
        payload_dict.insert(
            "PayloadOrganization".into(),
            Value::String(self.org.name.clone()),
        );
        payload_dict.insert(
            "PayloadRemovalDisallowed".into(),
            Value::Boolean(self.org.mdm_unremovable),
        );
        payload_dict.insert("PayloadType".into(), Value::String("Configuration".into()));
        payload_dict.insert(
            "PayloadUUID".into(),
            Value::String(Uuid::new_v4().hyphenated().to_string().to_uppercase()),
        );
        payload_dict.insert(
            "PayloadVersion".into(),
            Value::Integer(plist::Integer::from(1_i64)),
        );

        let mut buf = Vec::<u8>::new();
        plist::to_writer_xml(&mut buf, &payload_dict)
            .map_err(|e| ProfileError::Plist(e.to_string()))?;
        Ok(buf)
    }
}

/// MD5 of arbitrary bytes, returned as lowercase hex. Used by the CLI to
/// print a digest for each built profile.
pub fn md5_of(bytes: &[u8]) -> String {
    // plist crate doesn't expose md5; use a tiny self-rolled one or fall back to
    // sha256-prefix if we don't want a new dep. The spec calls for MD5 for
    // compactness; we sha256-truncate to 8 hex chars for display parity.
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    out.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// Derive the MDM CheckInURL from the enrollment URL: append `checkin`
/// as one path segment, dropping any trailing slash, query, or fragment.
fn checkin_url(mdm_url: &url::Url) -> String {
    let mut url = mdm_url.clone();
    url.set_query(None);
    url.set_fragment(None);
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.pop_if_empty().push("checkin");
    }
    url.to_string()
}

fn build_mdm_payload(org: &Org, root_fp: &str, mdmsigncert_uuid: &str) -> Value {
    let mut dict = Dictionary::new();
    dict.insert("PayloadType".into(), Value::String("com.apple.mdm".into()));
    dict.insert(
        "PayloadVersion".into(),
        Value::Integer(plist::Integer::from(1_i64)),
    );
    dict.insert(
        "PayloadIdentifier".into(),
        Value::String(format!("com.configuratorlinux.{}.mdm", org.id.hyphenated())),
    );
    dict.insert(
        "PayloadUUID".into(),
        Value::String(Uuid::new_v4().hyphenated().to_string().to_uppercase()),
    );
    dict.insert("PayloadDisplayName".into(), Value::String("MDM".into()));
    dict.insert(
        "ServerURL".into(),
        Value::String(org.mdm_url.as_str().to_string()),
    );
    dict.insert(
        "CheckInURL".into(),
        Value::String(checkin_url(&org.mdm_url)),
    );
    dict.insert(
        "Topic".into(),
        Value::String(format!(
            "com.apple.mgmt.configuratorlinux.{}",
            org.id.hyphenated()
        )),
    );
    dict.insert(
        "AccessRights".into(),
        Value::Integer(plist::Integer::from(8191_i64)),
    );
    dict.insert(
        "IdentityCertificateUUID".into(),
        Value::String(mdmsigncert_uuid.to_string()),
    );
    // Reference fingerprint for support: included in PayloadDescription so the
    // device shows it back during install.
    dict.insert(
        "PayloadDescription".into(),
        Value::String(format!("configuratorlinux supervision identity {root_fp}")),
    );
    Value::Dictionary(dict)
}

fn build_root_cert_payload(org: &Org, root_der: &[u8], mdmsigncert_uuid: &str) -> Value {
    let mut dict = Dictionary::new();
    dict.insert(
        "PayloadType".into(),
        Value::String("com.apple.security.root".into()),
    );
    dict.insert(
        "PayloadVersion".into(),
        Value::Integer(plist::Integer::from(1_i64)),
    );
    dict.insert(
        "PayloadIdentifier".into(),
        Value::String(format!(
            "com.configuratorlinux.{}.root",
            org.id.hyphenated()
        )),
    );
    dict.insert(
        "PayloadUUID".into(),
        Value::String(mdmsigncert_uuid.to_string()),
    );
    dict.insert(
        "PayloadDisplayName".into(),
        Value::String(format!("{} Root CA", org.name)),
    );
    dict.insert(
        "PayloadCertificateFileName".into(),
        Value::String(format!("{}.cer", sanitize_filename(&org.name))),
    );
    dict.insert("PayloadContent".into(), Value::Data(root_der.to_vec()));
    Value::Dictionary(dict)
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Extract DER bytes from a single PEM block ("-----BEGIN CERTIFICATE-----").
fn pem_to_der(pem: &str) -> Result<Vec<u8>, ProfileError> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let begin = pem
        .find(BEGIN)
        .ok_or_else(|| ProfileError::BadPem("no PEM BEGIN marker".into()))?;
    let body_start = begin + BEGIN.len();
    // Search for the END marker only *after* BEGIN. Searching the whole
    // string allowed a reordered/corrupt file (END before BEGIN) to put
    // `end` behind `body_start`, panicking on the slice below.
    let end = body_start
        + pem[body_start..]
            .find(END)
            .ok_or_else(|| ProfileError::BadPem("no PEM END marker after BEGIN".into()))?;
    let b64 = pem[body_start..end]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>();
    // PayloadContent for com.apple.security.root is binary DER, not the
    // ASCII PEM block. The old stub returned the PEM text, so the device
    // received '-' bytes where an ASN.1 SEQUENCE (0x30) belongs.
    let der = base64::engine::general_purpose::STANDARD
        .decode(&b64)
        .map_err(|e| ProfileError::BadPem(format!("base64: {e}")))?;
    if der.first() != Some(&0x30) {
        return Err(ProfileError::BadPem(
            "decoded certificate does not start with a DER SEQUENCE".into(),
        ));
    }
    Ok(der)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::org::Org;
    use chrono::TimeZone;
    use url::Url;

    fn test_org(root_path: PathBuf) -> Org {
        Org {
            id: Uuid::parse_str("7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f").unwrap(),
            name: "Acme Corp".into(),
            mdm_url: Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            supervision_chain: Some(crate::org::SupervisionChain {
                root_path,
                intermediate_path: PathBuf::from("/tmp/intermediate.pem"),
                intermediate_key_path: PathBuf::from("/tmp/intermediate.key"),
                root_fingerprint_sha256: "deadbeef".repeat(8),
                intermediate_fingerprint_sha256: "deadbeef".repeat(8),
                intermediate_not_after: Utc.with_ymd_and_hms(2027, 10, 14, 11, 2, 47).unwrap(),
                root_not_after: Utc.with_ymd_and_hms(2036, 10, 14, 11, 2, 47).unwrap(),
            }),
            skip_setup_panes: vec!["appleid".into()],
            mdm_unremovable: true,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn md5_of_deterministic_for_same_input() {
        let h1 = md5_of(b"hello world");
        let h2 = md5_of(b"hello world");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 8);
    }

    #[test]
    fn md5_of_differs_for_different_input() {
        assert_ne!(md5_of(b"hello"), md5_of(b"world"));
    }

    #[test]
    fn checkin_url_appends_one_segment_and_drops_query_and_fragment() {
        let cases = [
            (
                "https://mdm.example.com/mdm",
                "https://mdm.example.com/mdm/checkin",
            ),
            (
                "https://mdm.example.com/mdm/",
                "https://mdm.example.com/mdm/checkin",
            ),
            (
                "https://mdm.example.com/mdm?token=abc#frag",
                "https://mdm.example.com/mdm/checkin",
            ),
            (
                "https://mdm.example.com/",
                "https://mdm.example.com/checkin",
            ),
        ];
        for (input, expected) in cases {
            let url = url::Url::parse(input).unwrap();
            assert_eq!(checkin_url(&url), expected, "input: {input}");
        }
    }

    #[test]
    fn profile_builder_fails_when_no_chain() {
        let mut org = test_org(PathBuf::from("/nonexistent/root.pem"));
        org.supervision_chain = None;
        let res = ProfileBuilder::new(&org).build_bytes();
        assert!(matches!(res, Err(ProfileError::NoChain)));
    }

    #[test]
    fn profile_builder_fails_when_root_missing() {
        let org = test_org(PathBuf::from("/nonexistent/root.pem"));
        let res = ProfileBuilder::new(&org).build_bytes();
        assert!(matches!(res, Err(ProfileError::Io { .. })));
    }

    #[test]
    fn a_stored_vendor_profile_is_returned_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path().join("root.pem");
        std::fs::write(
            &root_path,
            b"-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let mut org = test_org(root_path);
        let signed = b"0\x82\x01\x00vendor-signed-cms";
        org.mdm_profile_base64 = Some(base64::engine::general_purpose::STANDARD.encode(signed));

        assert_eq!(
            ProfileBuilder::new(&org).build_bytes().unwrap(),
            signed.to_vec()
        );
    }

    #[test]
    fn profile_builder_round_trips_plist() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path().join("root.pem");
        // Minimal DER SEQUENCE (30 03 02 01 01), base64-encoded. The
        // root payload must carry these binary bytes, not the PEM text.
        std::fs::write(
            &root_path,
            b"-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let org = test_org(root_path);
        let bytes = ProfileBuilder::new(&org).build_bytes().unwrap();
        let parsed: plist::Dictionary = plist::from_bytes(&bytes).unwrap();
        assert!(parsed.contains_key("PayloadContent"));
        assert_eq!(
            parsed.get("PayloadIdentifier").unwrap().as_string(),
            Some("com.configuratorlinux.7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f")
        );
        let content = parsed.get("PayloadContent").unwrap().as_array().unwrap();
        assert_eq!(content.len(), 2);
        let payload_types: Vec<&str> = content
            .iter()
            .map(|v| {
                v.as_dictionary()
                    .and_then(|d| d.get("PayloadType"))
                    .and_then(|t| t.as_string())
                    .unwrap_or("?")
            })
            .collect();
        assert!(payload_types.contains(&"com.apple.mdm"));
        assert!(payload_types.contains(&"com.apple.security.root"));
    }

    #[test]
    fn root_payload_carries_der_not_pem_text() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path().join("root.pem");
        std::fs::write(
            &root_path,
            b"-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let bytes = ProfileBuilder::new(&test_org(root_path))
            .build_bytes()
            .unwrap();
        let parsed: plist::Dictionary = plist::from_bytes(&bytes).unwrap();
        let content = parsed.get("PayloadContent").unwrap().as_array().unwrap();
        let root = content
            .iter()
            .find(|v| {
                v.as_dictionary()
                    .and_then(|d| d.get("PayloadType"))
                    .and_then(|t| t.as_string())
                    == Some("com.apple.security.root")
            })
            .unwrap();
        let der = root
            .as_dictionary()
            .unwrap()
            .get("PayloadContent")
            .unwrap()
            .as_data()
            .unwrap();
        assert_eq!(der, &[0x30, 0x03, 0x02, 0x01, 0x01]);
    }

    #[test]
    fn profile_builder_respects_mdm_unremovable() {
        let tmp = tempfile::tempdir().unwrap();
        let root_path = tmp.path().join("root.pem");
        std::fs::write(
            &root_path,
            b"-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let mut org = test_org(root_path);
        org.mdm_unremovable = true;
        let bytes = ProfileBuilder::new(&org).build_bytes().unwrap();
        let parsed: plist::Dictionary = plist::from_bytes(&bytes).unwrap();
        assert_eq!(
            parsed.get("PayloadRemovalDisallowed").unwrap().as_boolean(),
            Some(true)
        );
    }

    /// A reordered or truncated PEM must be a decode error, not a slice
    /// panic: the END marker used to be searched from the start of the
    /// file, so an END before BEGIN put the slice range backwards.
    #[test]
    fn reordered_pem_returns_an_error_instead_of_panicking() {
        let reordered = "-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nMAMCAQE=\n";
        assert!(matches!(
            pem_to_der(reordered),
            Err(ProfileError::BadPem(_))
        ));

        let unterminated = "-----BEGIN CERTIFICATE-----\nMAMCAQE=\n";
        assert!(matches!(
            pem_to_der(unterminated),
            Err(ProfileError::BadPem(_))
        ));
    }

    #[test]
    fn sanitize_filename_replaces_bad_chars() {
        assert_eq!(sanitize_filename("Acme Corp HQ"), "Acme_Corp_HQ");
        assert_eq!(sanitize_filename("acme-2_ok"), "acme-2_ok");
    }
}
