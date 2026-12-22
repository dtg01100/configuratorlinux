//! Org data model (Phase 2).
//!
//! Per `docs/specs/org-json-schema.md`. The `Org` struct represents one tenant
//! of the supervised-enrollment tool: a name, MDM URL, optional supervision
//! cert chain, skip-setup-pane list, and MDM-unremovable flag. The struct is
//! stored as JSON under `<config_dir>/orgs/<uuid>.json`.
//!
//! Validation rules:
//!   * `id` is a UUID v4 (the spec mandates the v4 variant)
//!   * `name` is non-empty after trimming and <= 200 chars
//!   * `mdm_url` parses via the `url` crate and uses `https`
//!   * `created_at` / `updated_at` parse as RFC 3339 (handled by `chrono` serde)
//!   * If `supervision_chain` is present, the cert files exist on disk and
//!     their DER SHA-256 fingerprints match the declared values
//!
//! Files failing validation do not auto-delete -- the CLI surfaces the failure
//! and the user can `org delete` to clean up.

use crate::wifi::WifiError;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Org {
    pub id: Uuid,
    pub name: String,
    #[serde(with = "url_serde")]
    pub mdm_url: url::Url,
    pub supervision_chain: Option<SupervisionChain>,
    pub skip_setup_panes: Vec<String>,
    pub mdm_unremovable: bool,
    /// Optional contact info surfaced to operators and round-tripped
    /// through Apple `.organization` imports / exports. All default
    /// to `None` so existing org JSONs without these fields
    /// deserialize cleanly (`#[serde(default)]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Vendor-signed MDM enrollment profile, stored inline so org JSON
    /// backups carry the exact CMS bytes. A server's APNs topic and SCEP
    /// payload cannot be synthesized from its enrollment URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mdm_profile_base64: Option<String>,
    /// Free-form operator notes (`org create --notes`, `org update
    /// --notes`). Local-only: not part of the Apple `.organization`
    /// payload, so export/import does not carry it. Empty strings
    /// collapse to `None` on write (see `trim_optional`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisionChain {
    pub root_path: PathBuf,
    pub intermediate_path: PathBuf,
    pub intermediate_key_path: PathBuf,
    pub root_fingerprint_sha256: String,
    pub intermediate_fingerprint_sha256: String,
    pub intermediate_not_after: DateTime<Utc>,
    pub root_not_after: DateTime<Utc>,
}

/// Patch struct for `OrgStore::update`. Each `Option` is "if set, replace".
/// `supervision_chain: Some(Some(c))` sets a new chain; `Some(None)` clears it.
/// Contact fields use the same nested-Option pattern: `Some(Some(s))` to set
/// a value, `Some(None)` to clear a value, `None` to leave it alone.
#[derive(Debug, Default, Clone)]
pub struct OrgPatch {
    pub name: Option<String>,
    pub mdm_url: Option<url::Url>,
    pub skip_setup_panes: Option<Vec<String>>,
    pub mdm_unremovable: Option<bool>,
    pub supervision_chain: Option<Option<SupervisionChain>>,
    pub address: Option<Option<String>>,
    pub phone: Option<Option<String>>,
    pub email: Option<Option<String>>,
    pub notes: Option<Option<String>>,
}

#[derive(Debug, Error)]
pub enum OrgError {
    #[error("invalid org: {0}")]
    Invalid(String),
    #[error("invalid MDM URL scheme: expected https, got {0}")]
    InvalidMdmUrlScheme(String),
    #[error("org name must not be empty")]
    EmptyName,
    #[error("org id is not UUID v4: {0}")]
    NonUuidV4(Uuid),
    #[error("cert fingerprint mismatch: expected {expected}, got {actual}")]
    FingerprintMismatch { expected: String, actual: String },
    #[error("cert file {path:?} not readable: {source}")]
    CertFileUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cert file {path:?} is not valid PEM: {message}")]
    InvalidPem { path: PathBuf, message: String },
    #[error("source file not found: {0}")]
    SourceNotFound(PathBuf),
    /// The import would replace orgs that already exist and the caller
    /// did not allow it. Raised *before* anything is written, so the
    /// operator's "I did not confirm that" is true.
    #[error(
        "refusing to overwrite {} existing org(s): {}",
        .0.len(),
        .0.iter().map(|id| id.hyphenated().to_string()).collect::<Vec<_>>().join(", ")
    )]
    OverwriteRefused(Vec<Uuid>),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("stored MDM profile is not valid base64: {0}")]
    InvalidMdmProfile(String),
    #[error("invalid Wi-Fi profile: {0}")]
    InvalidWifi(#[from] WifiError),
}

impl Org {
    /// Validate schema rules that don't depend on disk state. Cheap to run;
    /// called on every load and before save.
    pub fn validate_schema(&self) -> Result<(), OrgError> {
        if !is_uuid_v4(self.id) {
            return Err(OrgError::NonUuidV4(self.id));
        }
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            return Err(OrgError::EmptyName);
        }
        if self.name.chars().count() > 200 {
            return Err(OrgError::Invalid(format!(
                "name is {} chars (max 200)",
                self.name.chars().count()
            )));
        }
        if let Some(notes) = &self.notes {
            if notes.chars().count() > 2000 {
                return Err(OrgError::Invalid(format!(
                    "notes is {} chars (max 2000)",
                    notes.chars().count()
                )));
            }
        }
        if self.mdm_url.scheme() != "https" {
            return Err(OrgError::InvalidMdmUrlScheme(
                self.mdm_url.scheme().to_string(),
            ));
        }
        if let Some(profile) = &self.mdm_profile_base64 {
            base64::engine::general_purpose::STANDARD
                .decode(profile)
                .map_err(|e| OrgError::InvalidMdmProfile(e.to_string()))?;
        }
        Ok(())
    }

    /// Exact vendor-signed MDM profile bytes, when this org was imported
    /// with one. `None` means enrollment must use the cloud-config URL and
    /// let Setup Assistant enroll rather than inventing an APNs topic.
    pub fn mdm_profile_bytes(&self) -> Result<Option<Vec<u8>>, OrgError> {
        match &self.mdm_profile_base64 {
            Some(profile) => base64::engine::general_purpose::STANDARD
                .decode(profile)
                .map(Some)
                .map_err(|e| OrgError::InvalidMdmProfile(e.to_string())),
            None => Ok(None),
        }
    }

    /// Validate the supervision chain (fingerprint check + file existence).
    /// Phase 3 (Task 3.4) wires this into [`OrgStore::get`] / `list` — see
    /// [`OrgStore::load_validated`](crate::org_store::OrgStore::load_validated),
    /// which passes the store config dir so paths can be canonicalized.
    ///
    /// `config_dir` is the store root: every chain path must resolve
    /// inside `<config_dir>/supervision/<org-id>/`. The paths come from
    /// (possibly imported) JSON, so an org file pointing `root_path` at
    /// `/etc/...` or another org's key must not make the store read or
    /// sign with it. Relative JSON paths are resolved against the
    /// supervision root before the check.
    pub fn validate_chain(&self, config_dir: &Path) -> Result<(), OrgError> {
        let Some(chain) = &self.supervision_chain else {
            return Ok(());
        };
        let sup_root = config_dir.join("supervision");
        let org_dir = sup_root.join(self.id.hyphenated().to_string());
        check_fingerprint(
            &confine_chain_path(&org_dir, &sup_root, &chain.root_path)?,
            &chain.root_fingerprint_sha256,
        )?;
        check_fingerprint(
            &confine_chain_path(&org_dir, &sup_root, &chain.intermediate_path)?,
            &chain.intermediate_fingerprint_sha256,
        )?;
        Ok(())
    }

    /// Load and validate an org JSON from `path`, using `config_dir` as
    /// the root for chain-path confinement (see [`Self::validate_chain`]).
    /// Store-internal loads pass the store's own config dir; backup
    /// imports pass the *backup* root, whose layout mirrors the store's,
    /// so a backup's relative chain paths resolve inside the backup —
    /// never outside it via `../` or a symlink.
    ///
    /// After confinement passes, the in-memory chain paths are
    /// rewritten to the canonical `<config_dir>/supervision/<id>/`
    /// locations. Downstream readers (profile builder, cloud config,
    /// enrollment, export) use `chain.root_path` etc. directly, so
    /// canonicalizing here — at the one validated entry point — makes
    /// every consumer safe without threading `config_dir` through
    /// their signatures. Nothing on disk is rewritten; the next save
    /// persists the canonical spelling.
    pub fn load_validated(path: &Path, config_dir: &Path) -> Result<Self, OrgError> {
        let bytes = std::fs::read(path)?;
        let mut org: Org = serde_json::from_slice(&bytes)?;
        org.validate_schema()?;
        org.validate_chain(config_dir)?;
        if let Some(canonical) = org.chain_paths(config_dir) {
            org.supervision_chain = Some(canonical);
        }
        Ok(org)
    }

    /// Load an org JSON from a backup tree for `org import`.
    ///
    /// A copied backup keeps the *source* store's absolute chain paths,
    /// which are outside the backup tree. The backup layout mirrors the
    /// store, so the chain paths are rebased onto
    /// `<config_dir>/supervision/<id>/<canonical name>` before the
    /// regular confinement and fingerprint validation. Relative
    /// spellings resolve through the same rebase.
    pub fn load_for_import(path: &Path, config_dir: &Path) -> Result<Self, OrgError> {
        let bytes = std::fs::read(path)?;
        let mut org: Org = serde_json::from_slice(&bytes)?;
        org.validate_schema()?;
        let id = org.id;
        if let Some(chain) = org.supervision_chain.as_mut() {
            let dir = config_dir
                .join("supervision")
                .join(id.hyphenated().to_string());
            chain.root_path = dir.join("root.pem");
            chain.intermediate_path = dir.join("intermediate.pem");
            chain.intermediate_key_path = dir.join("intermediate.key");
        }
        org.validate_chain(config_dir)?;
        if let Some(canonical) = org.chain_paths(config_dir) {
            org.supervision_chain = Some(canonical);
        }
        Ok(org)
    }

    /// Load an org JSON with **schema validation only** — no chain
    /// fingerprint check and no path confinement.
    ///
    /// This is the raw entry point retained for callers that probe an
    /// external backup's chain files before importing them (the caller
    /// must confine the paths itself) and for tests. Store-internal
    /// loads go through [`OrgStore::load_validated`](crate::org_store::OrgStore::load_validated)
    /// instead, which confines chain paths to the store. Do not use
    /// this on store-resident orgs: the chain paths in the JSON are
    /// untrusted until confined.
    pub fn load(path: &Path) -> Result<Self, OrgError> {
        let bytes = std::fs::read(path)?;
        let org: Org = serde_json::from_slice(&bytes)?;
        org.validate_schema()?;
        Ok(org)
    }

    pub fn save(&self, path: &Path) -> Result<(), OrgError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        // Atomic 0600 replace. The JSON carries contact PII and a
        // possibly vendor-signed MDM profile, and a half-written file is
        // invisible to `OrgStore::list` (it skips unparseable JSON), so a
        // crash mid-write would look like the org vanished.
        crate::secret_fs::write_secret(path, &json)?;
        Ok(())
    }

    pub fn path_for(config_dir: &Path, id: Uuid) -> PathBuf {
        config_dir.join("orgs").join(format!("{id}.json"))
    }

    /// The canonical on-disk paths for this org's chain, derived from
    /// `config_dir` and the org id — never from the JSON's stored
    /// paths, which are untrusted input (see [`Self::validate_chain`]).
    /// Every consumer that reads chain material goes through here so a
    /// crafted org file cannot redirect reads (or the private-key
    /// write) outside `<config_dir>/supervision/<org-id>/`.
    pub fn chain_paths(&self, config_dir: &Path) -> Option<SupervisionChain> {
        self.supervision_chain.as_ref().map(|chain| {
            let dir = config_dir
                .join("supervision")
                .join(self.id.hyphenated().to_string());
            SupervisionChain {
                root_path: dir.join("root.pem"),
                intermediate_path: dir.join("intermediate.pem"),
                intermediate_key_path: dir.join("intermediate.key"),
                root_fingerprint_sha256: chain.root_fingerprint_sha256.clone(),
                intermediate_fingerprint_sha256: chain.intermediate_fingerprint_sha256.clone(),
                intermediate_not_after: chain.intermediate_not_after,
                root_not_after: chain.root_not_after,
            }
        })
    }
}

fn is_uuid_v4(id: Uuid) -> bool {
    // UUID layout (per RFC 4122 sec 4.4): time_hi_and_reserved bits 12..15 must be 0b0100 (v4)
    // and clock_seq_hi_and_reserved bits 6..7 must be 0b10 (RFC 4122 variant).
    let bytes = id.as_bytes();
    (bytes[6] & 0xF0) == 0x40 && (bytes[8] & 0xC0) == 0x80
}

/// Resolve a chain path recorded in (untrusted) org JSON to the file it
/// names, requiring the result to stay inside `org_dir`.
///
/// Absolute paths are used as given; relative paths are resolved
/// against the root that matches their spelling: `supervision/<id>/...`
/// is relative to the config root, `<id>/...` to `supervision/`. The
/// candidate is canonicalized — resolving symlinks — and must remain
/// under the canonical `org_dir`. A missing file surfaces as
/// [`OrgError::CertFileUnreadable`] via the fingerprint check's read;
/// here a canonicalization failure for a path that does exist is a
/// plain `Invalid`, and a not-yet-created chain path (rotation before
/// the files land) canonicalizes to its lexical resolution so the
/// subsequent read reports the real error.
fn confine_chain_path(
    org_dir: &Path,
    sup_root: &Path,
    recorded: &Path,
) -> Result<PathBuf, OrgError> {
    let candidate = if recorded.is_absolute() {
        recorded.to_path_buf()
    } else if recorded
        .components()
        .next()
        .is_some_and(|c| c.as_os_str() == "supervision")
    {
        sup_root.parent().unwrap_or(sup_root).join(recorded)
    } else {
        sup_root.join(recorded)
    };
    let canonical = match std::fs::canonicalize(&candidate) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
        Err(e) => {
            return Err(OrgError::Invalid(format!(
                "chain path {}: {e}",
                recorded.display()
            )))
        }
    };
    let canonical_org_dir =
        std::fs::canonicalize(org_dir).unwrap_or_else(|_| org_dir.to_path_buf());
    if !canonical.starts_with(&canonical_org_dir) {
        return Err(OrgError::Invalid(format!(
            "chain path {} escapes the org's supervision directory {}",
            recorded.display(),
            org_dir.display()
        )));
    }
    Ok(canonical)
}

fn check_fingerprint(path: &Path, expected: &str) -> Result<(), OrgError> {
    let pem_bytes = std::fs::read(path).map_err(|source| OrgError::CertFileUnreadable {
        path: path.to_path_buf(),
        source,
    })?;
    let parsed = pem::parse(&pem_bytes).map_err(|e| OrgError::InvalidPem {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    if parsed.tag() != "CERTIFICATE" {
        return Err(OrgError::InvalidPem {
            path: path.to_path_buf(),
            message: format!(
                "expected CERTIFICATE PEM block, got {}",
                parsed.tag()
            ),
        });
    }
    let actual = fingerprint_sha256(parsed.contents());
    // The digest is compared by value, not by presentation: an imported
    // org JSON may spell it uppercase or colon-separated. `fingerprint_sha256`
    // always emits lowercase hex.
    if normalize_fingerprint(&actual) != normalize_fingerprint(expected) {
        return Err(OrgError::FingerprintMismatch {
            expected: expected.to_string(),
            actual,
        });
    }
    Ok(())
}

/// Canonical form for fingerprint comparison: strip the separators a
/// human (or another tool) may have inserted and lower-case the hex.
pub fn normalize_fingerprint(fingerprint: &str) -> String {
    fingerprint
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn fingerprint_sha256(der: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(der);
    let out = h.finalize();
    out.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Serde adapter so `Org::mdm_url` round-trips through JSON as a plain string.
mod url_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(url: &url::Url, s: S) -> Result<S::Ok, S::Error> {
        url.as_str().serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<url::Url, D::Error> {
        let s = String::deserialize(d)?;
        url::Url::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_minimal() -> Org {
        Org {
            id: Uuid::parse_str("7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f").unwrap(),
            name: "Acme Corp".into(),
            mdm_url: url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: DateTime::parse_from_rfc3339("2026-10-12T09:14:22Z")
                .unwrap()
                .with_timezone(&Utc),
            updated_at: DateTime::parse_from_rfc3339("2026-10-12T09:14:22Z")
                .unwrap()
                .with_timezone(&Utc),
        }
    }

    #[test]
    fn accepts_minimal_org() {
        let org = valid_minimal();
        assert!(org.validate_schema().is_ok());
    }

    #[test]
    fn rejects_non_https_mdm_url() {
        let mut org = valid_minimal();
        org.mdm_url = url::Url::parse("http://mdm.example.com/mdm").unwrap();
        assert!(matches!(
            org.validate_schema(),
            Err(OrgError::InvalidMdmUrlScheme(_))
        ));
    }

    #[test]
    fn rejects_empty_name() {
        let mut org = valid_minimal();
        org.name = "   ".into();
        assert!(matches!(org.validate_schema(), Err(OrgError::EmptyName)));
    }

    #[test]
    fn rejects_overlong_name() {
        let mut org = valid_minimal();
        org.name = "x".repeat(201);
        assert!(matches!(org.validate_schema(), Err(OrgError::Invalid(_))));
    }

    #[test]
    fn rejects_non_uuid_v4() {
        let mut org = valid_minimal();
        org.id = Uuid::parse_str("6f3a1e62-1c8b-11ef-9c8b-3f8c1a4d5e6f").unwrap();
        assert!(matches!(org.validate_schema(), Err(OrgError::NonUuidV4(_))));
    }

    #[test]
    fn accepts_uuid_v4_with_canonical_form() {
        let org = valid_minimal();
        assert!(is_uuid_v4(org.id));
    }

    #[test]
    fn round_trips_json() {
        let org = valid_minimal();
        let json = serde_json::to_string(&org).unwrap();
        let back: Org = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, org.id);
        assert_eq!(back.name, org.name);
        assert_eq!(back.mdm_url, org.mdm_url);
    }

    #[test]
    fn save_then_load_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let org = valid_minimal();
        let path = Org::path_for(tmp.path(), org.id);
        org.save(&path).unwrap();
        let back = Org::load(&path).unwrap();
        assert_eq!(back.id, org.id);
        assert_eq!(back.name, org.name);
    }

    /// The org JSON carries contact PII and a possibly vendor-signed MDM
    /// profile, and a half-written file is skipped by `OrgStore::list` —
    /// so it is written 0600 with no temp file left beside it.
    #[cfg(unix)]
    #[test]
    fn save_writes_an_owner_only_file_and_leaves_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let org = valid_minimal();
        let path = Org::path_for(tmp.path(), org.id);

        // A loose file from an older build must be tightened on rewrite.
        org.save(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        org.save(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the org JSON must be owner-only");

        let leftovers: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn mdm_profile_bytes_round_trip_without_reencoding_the_signed_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let mut org = valid_minimal();
        let signed_profile = b"0\x82\x01\x00signed-cms-bytes";
        org.mdm_profile_base64 =
            Some(base64::engine::general_purpose::STANDARD.encode(signed_profile));
        let path = Org::path_for(tmp.path(), org.id);
        org.save(&path).unwrap();

        let back = Org::load(&path).unwrap();
        assert_eq!(
            back.mdm_profile_bytes().unwrap(),
            Some(signed_profile.to_vec())
        );
    }

    #[test]
    fn an_invalid_stored_mdm_profile_is_rejected_on_load() {
        let tmp = tempfile::tempdir().unwrap();
        let mut org = valid_minimal();
        org.mdm_profile_base64 = Some("not base64!".into());
        let path = Org::path_for(tmp.path(), org.id);
        org.save(&path).unwrap();

        let error = Org::load(&path).unwrap_err();
        assert!(error.to_string().contains("MDM profile"), "{error}");
    }

    #[test]
    fn fingerprint_helper_is_deterministic() {
        let bytes = b"hello world";
        let a = fingerprint_sha256(bytes);
        let b = fingerprint_sha256(bytes);
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        // Known SHA-256 of "hello world"
        assert_eq!(
            a,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn contact_fields_round_trip() {
        // When set, the new optional contact fields must survive a
        // JSON round-trip; when unset, they must deserialize from a
        // JSON object that omits them entirely (backward compat).
        let mut org = valid_minimal();
        org.address = Some("123 Main St".into());
        org.phone = Some("555-1212".into());
        org.email = Some("it@example.com".into());
        let json = serde_json::to_string(&org).unwrap();
        assert!(json.contains("\"address\":\"123 Main St\""));
        assert!(json.contains("\"phone\":\"555-1212\""));
        assert!(json.contains("\"email\":\"it@example.com\""));
        let back: Org = serde_json::from_str(&json).unwrap();
        assert_eq!(back.address.as_deref(), Some("123 Main St"));
        assert_eq!(back.phone.as_deref(), Some("555-1212"));
        assert_eq!(back.email.as_deref(), Some("it@example.com"));

        // Backward compat: a JSON without the new fields
        // deserializes into `None`s.
        let bare = r#"{
            "id": "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f",
            "name": "Acme Corp",
            "mdm_url": "https://mdm.acme.example.com/mdm",
            "supervision_chain": null,
            "skip_setup_panes": [],
            "mdm_unremovable": false,
            "created_at": "2026-10-12T09:14:22Z",
            "updated_at": "2026-10-12T09:14:22Z"
        }"#;
        let parsed: Org = serde_json::from_str(bare).unwrap();
        assert!(parsed.address.is_none());
        assert!(parsed.phone.is_none());
        assert!(parsed.email.is_none());
    }

    #[test]
    fn contact_fields_not_required_by_schema() {
        // All three fields are optional; setting none of them
        // should pass schema validation.
        let org = valid_minimal();
        assert!(org.validate_schema().is_ok());
    }

    /// Imported org JSON can spell the digest uppercase or with colons;
    /// that is presentation, not identity. The stored value must still
    /// validate against the cert on disk.
    #[test]
    fn fingerprint_comparison_accepts_uppercase_and_colon_separated_forms() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("root.pem");
        let der = vec![0x30, 0x00, 0xde, 0xad, 0xbe, 0xef];
        std::fs::write(
            &path,
            pem::encode(&pem::Pem::new("CERTIFICATE", der.clone())),
        )
        .unwrap();
        let canonical = fingerprint_sha256(&der);
        let pretty: String = canonical
            .as_bytes()
            .chunks(2)
            .map(|pair| std::str::from_utf8(pair).unwrap().to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(":");

        check_fingerprint(&path, &pretty).expect("case and separators are presentation");

        // A genuinely different digest still fails.
        let wrong = "0".repeat(64);
        assert!(matches!(
            check_fingerprint(&path, &wrong),
            Err(OrgError::FingerprintMismatch { .. })
        ));
    }

    #[test]
    fn normalize_fingerprint_strips_separators_and_lowercases() {
        assert_eq!(normalize_fingerprint("AB:CD:EF 01"), "abcdef01".to_string());
    }

    #[test]
    fn check_fingerprint_rejects_a_non_certificate_pem_even_with_a_matching_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("root.pem");
        let der = vec![0x30, 0x00, 0xde, 0xad];
        std::fs::write(
            &path,
            pem::encode(&pem::Pem::new("PRIVATE KEY", der.clone())),
        )
        .unwrap();
        let matching = fingerprint_sha256(&der);
        let err = check_fingerprint(&path, &matching)
            .expect_err("a private key must not pass as a certificate");
        assert!(matches!(err, OrgError::InvalidPem { .. }), "got {err:?}");
        assert!(err.to_string().contains("PRIVATE KEY"), "got {err}");
    }
}
