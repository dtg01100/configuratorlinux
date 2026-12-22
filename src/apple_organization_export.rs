//! Apple Configurator 2 `.organization` export — the inverse of
//! [`crate::apple_pkcs12`].
//!
//! The export is two parts:
//!
//! 1. A **PKCS#12 PFX blob** containing the supervision cert +
//!    matching private key, encrypted with Apple's hard-coded
//!    default password `"password"`. Built in-process by
//!    [`crate::apple_pkcs12_pure::encode_pfx`] (`p12-keystore`).
//!    Wire-format compatibility with Apple Configurator 2 is
//!    fenced by `tests/cert_interop.rs`, which round-trips through
//!    both `openssl pkcs12` and `p12-keystore` in all four
//!    encode × decode directions.
//!
//! 2. A **binary plist** whose top-level dict contains:
//!
//!    ```text
//!    name              String   — org display name
//!    UUID              String   — org UUID (lowercase hyphenated)
//!    mdmServer         String   — MDM enrollment URL
//!    address           String?  — optional contact
//!    phone             String?  — optional contact
//!    email             String?  — optional contact
//!    identityReference Data     — DER-encoded PKCS#12 PFX
//!    ```
//!
//! The output file uses the canonical `.organization` extension.
//! It is a byte-for-byte importable counterpart to what
//! [`crate::apple_pkcs12::import_into_store`] reads.
//!
//! The CN `Apple Configurator: <name> (<UUID>)` is the magic
//! string Apple Configurator 2 looks for to bind the identity to
//! a device's MDM enrollment, so the cert and the plist's UUID
//! must agree exactly. The cert subject is produced by
//! [`crate::keychain::generate_chain`] and the plist UUID is the
//! `org.id` of the source Org; the two are guaranteed consistent
//! when `enroll init` is the cert's origin (which is the
//! assumption the round-trip tests make).
//!
//! Exit codes for the CLI are documented on
//! [`crate::cli::org::run_export`].

use crate::apple_pkcs12::APPLE_PKCS12_PASSWORD;
use crate::apple_pkcs12_pure;
use crate::org::Org;
use crate::org_store::OrgStore;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Errors that can come out of the `.organization` export. Maps
/// directly onto the CLI exit code matrix documented in
/// `docs/specs/cli-reference.md` §org.
#[derive(Debug, Error)]
pub enum ExportError {
    /// No org with this id in the store. CLI exit 2 (the operator named
    /// a UUID that isn't here). A typed variant rather than an `Io`
    /// whose message the CLI greps: the exit code must not depend on the
    /// wording of an error string.
    #[error("org lookup failed: no org with id {0}")]
    OrgNotFound(uuid::Uuid),
    /// The org JSON exists but failed to load or validate (corrupt JSON,
    /// missing chain file, fingerprint mismatch). CLI exit 5.
    #[error("org load failed: {0}")]
    OrgLoad(String),
    /// The org JSON exists but the supervision cert chain
    /// (`root.pem` + `intermediate.key` under
    /// `<config_dir>/supervision/<uuid>/`) is missing. CLI
    /// exit 5.
    #[error("supervision chain missing: run `enroll init` first ({details})")]
    ChainMissing { details: String },
    /// The `--to` path's parent is missing and could not be
    /// created. CLI exit 5.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// The PKCS#12 build via `apple_pkcs12_pure::encode_pfx`
    /// failed, or the plist could not be serialised. CLI exit 5.
    #[error("pkcs12 export failed: {0}")]
    Pkcs12(String),
    /// The PFX read-back failed (p12-keystore couldn't re-parse
    /// the just-built file — should never happen in practice, but
    /// surfaced clearly if it does). CLI exit 5.
    #[error("pkcs12 read-back failed: {0}")]
    Readback(String),
}

/// Result of a successful export: the on-disk size of the
/// `.organization` file and the human-readable friendly summary
/// used by the CLI's text-mode output.
#[derive(Debug, Clone)]
pub struct ExportResult {
    pub path: PathBuf,
    pub size_bytes: u64,
    /// The org's display name, carried through from
    /// [`OrganizationFile`] so the CLI's text summary needs no second
    /// store read just to print it.
    pub org_name: String,
    /// "1 cert, 1 key" — Apple `.organization` files always
    /// carry a single-cert single-key PFX (the supervision cert
    /// plus its RSA/ECDSA private key), so this is fixed; we still
    /// parse the file to populate it rather than hardcode the
    /// string, so a future multi-cert variant doesn't surprise
    /// operators.
    pub cert_count: usize,
    pub key_count: usize,
}

/// An Apple `.organization` file held in memory: the bytes a `--stdout`
/// export writes, plus the PFX summary the text output prints and the
/// org's display name, which both text summaries print.
///
/// Split out of [`export_organization`] so the two output modes cannot
/// diverge in content: `--to <path>` and `--stdout` build the same plist
/// layout (name, UUID, mdmServer, identity) from one function, and only
/// the destination differs. The bytes are not literally identical across
/// calls — the PKCS#12 inside gets a fresh random salt/IV each encode —
/// but both carry the same cert + key and re-import to the same identity.
/// Carrying `org_name` here also retires the CLI's second store read (and
/// its dead `<unknown>` fallback) just to print the name. It also means
/// `--stdout` never creates a file — the plist embeds the supervision
/// private key, and a pipe is a better place for it than a temp file.
#[derive(Debug, Clone)]
pub struct OrganizationFile {
    pub bytes: Vec<u8>,
    pub org_name: String,
    pub cert_count: usize,
    pub key_count: usize,
}

/// Build the `.organization` bytes for `org_id` without touching the
/// filesystem.
///
/// Errors are the same as [`export_organization`] minus the ones that
/// only a write can produce.
pub fn export_organization_bytes(
    org_id: uuid::Uuid,
    store: &OrgStore,
) -> Result<OrganizationFile, ExportError> {
    // OrgStore::get does the schema + fingerprint validation; a missing
    // org is `OrgNotFound` (exit 2), while an existing file that fails to
    // load is a distinct load error (exit 5) — not "no such UUID".
    if !store.exists(org_id) {
        return Err(ExportError::OrgNotFound(org_id));
    }
    let org = store
        .get(org_id)
        .map_err(|e| ExportError::OrgLoad(e.to_string()))?;
    let chain = org
        .supervision_chain
        .as_ref()
        .ok_or_else(|| ExportError::ChainMissing {
            details: format!(
                "org {} has no supervision_chain (run `enroll init --org {}` first)",
                org.id.hyphenated(),
                org.id.hyphenated()
            ),
        })?;

    // The cert + key are the same on-disk bytes we use for the
    // reverse path: the Apple-compatible self-signed cert under
    // `root.pem` (== `intermediate.pem`, see keychain.rs) and
    // the private key under `intermediate.key`.
    let cert_pem_path = &chain.root_path;
    let key_pem_path = &chain.intermediate_key_path;
    if !cert_pem_path.is_file() {
        return Err(ExportError::ChainMissing {
            details: format!("root.pem not found at {}", cert_pem_path.display()),
        });
    }
    if !key_pem_path.is_file() {
        return Err(ExportError::ChainMissing {
            details: format!("intermediate.key not found at {}", key_pem_path.display()),
        });
    }

    // 1. Build the PKCS#12 PFX via `apple_pkcs12_pure::encode_pfx`
    //    (pure-Rust; uses `p12-keystore`). The friendly name in
    //    the PFX shows up in Keychain Access on macOS, so it
    //    should be human-readable. The password is Apple's
    //    default `password`; see APPLE_PKCS12_PASSWORD in
    //    crate::apple_pkcs12.
    //
    //    This used to be an `openssl pkcs12 -export` shell-out
    //    threaded through an `&OpensslRunner` parameter; see the
    //    oracle test in tests/cert_interop.rs for the proof that
    //    the pure-Rust path is wire-format compatible.
    let pfx_der = apple_pkcs12_pure::encode_pfx(cert_pem_path, key_pem_path, &org.name)
        .map_err(|e| ExportError::Pkcs12(format!("PFX encode: {e}")))?;

    // 2. Build the binary plist with the canonical Apple keys.
    let plist_bytes = build_organization_plist(&org, &pfx_der)?;

    // 3. Inspect the produced PFX so the text output's "N cert, M key"
    //    summary is read from the file rather than hardcoded.
    let (cert_count, key_count) = count_pfx_contents(&pfx_der)?;

    Ok(OrganizationFile {
        bytes: plist_bytes,
        org_name: org.name.clone(),
        cert_count,
        key_count,
    })
}

/// Top-level entry point for the file mode: build the bytes, then write
/// them to `dest_path`.
///
/// Errors:
/// * `Org` not found in the store → [`ExportError::OrgNotFound`]
///   (exit 2).
/// * `enroll init` hasn't been run, or the on-disk cert / key is
///   missing → [`ExportError::ChainMissing`] (exit 5).
/// * The PKCS#12 build via [`crate::apple_pkcs12_pure::encode_pfx`]
///   failed — including a supervision key that isn't PKCS#8 —
///   → [`ExportError::Pkcs12`] (exit 5).
/// * plist write / read-back → [`ExportError::Io`] (exit 5).
pub fn export_organization(
    org_id: uuid::Uuid,
    store: &OrgStore,
    dest_path: &Path,
) -> Result<ExportResult, ExportError> {
    let file = export_organization_bytes(org_id, store)?;

    // Write to disk (creating parent dirs if needed).
    //
    // The plist embeds a PKCS#12 built with Apple's *public* default
    // password, so the file is the supervision private key: another
    // local account that can read it owns the identity. `write_secret`
    // lands it 0600 and replaces atomically, so a failed export cannot
    // truncate a previous good copy.
    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }
    crate::secret_fs::write_secret(dest_path, &file.bytes)?;

    Ok(ExportResult {
        path: dest_path.to_path_buf(),
        size_bytes: file.bytes.len() as u64,
        org_name: file.org_name,
        cert_count: file.cert_count,
        key_count: file.key_count,
    })
}

/// Count the number of X.509 certs and private keys in a PFX
/// blob by decoding it with `p12-keystore` (pure-Rust). Used only
/// for the text output; not on the critical path.
fn count_pfx_contents(pfx_der: &[u8]) -> Result<(usize, usize), ExportError> {
    use p12_keystore::KeyStoreEntry;

    let ks = p12_keystore::KeyStore::from_pkcs12(pfx_der, APPLE_PKCS12_PASSWORD)
        .map_err(|e| ExportError::Readback(format!("PFX readback: {e}")))?;
    let mut cert_count = 0usize;
    let mut key_count = 0usize;
    for (_alias, entry) in ks.entries() {
        match entry {
            KeyStoreEntry::Certificate(_) => cert_count += 1,
            KeyStoreEntry::PrivateKeyChain(chain) => {
                key_count += 1;
                // The chain here includes the leaf cert plus
                // any intermediates / root. Count the whole
                // chain so the text summary reflects Apple
                // Configurator's "N cert, M key" output when a
                // .organization's intermediate certs are
                // embedded alongside the leaf.
                cert_count += chain.chain().len();
            }
            KeyStoreEntry::Secret(_) => {}
        }
    }
    Ok((cert_count, key_count))
}

/// Build the Apple `.organization` binary plist from the source
/// `Org` and the PFX DER bytes.
fn build_organization_plist(org: &Org, pfx_der: &[u8]) -> Result<Vec<u8>, ExportError> {
    let mut dict = plist::Dictionary::new();
    dict.insert("name".into(), plist::Value::String(org.name.clone()));
    // Apple writes the UUID in lowercase hyphenated form; this
    // matches the CN we wrote into the cert, so re-imports
    // produce a matching `UUID` field.
    dict.insert(
        "UUID".into(),
        plist::Value::String(org.id.hyphenated().to_string()),
    );
    dict.insert(
        "mdmServer".into(),
        plist::Value::String(org.mdm_url.to_string()),
    );
    if let Some(addr) = &org.address {
        dict.insert("address".into(), plist::Value::String(addr.clone()));
    }
    if let Some(phone) = &org.phone {
        dict.insert("phone".into(), plist::Value::String(phone.clone()));
    }
    if let Some(email) = &org.email {
        dict.insert("email".into(), plist::Value::String(email.clone()));
    }
    dict.insert(
        "identityReference".into(),
        plist::Value::Data(pfx_der.to_vec()),
    );
    let mut buf = Vec::with_capacity(pfx_der.len() + 256);
    plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict))
        .map_err(|e| ExportError::Io(std::io::Error::other(format!("plist encode: {e}"))))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple_pkcs12::{decode_pfx, parse_organization_bytes, APPLE_PKCS12_PASSWORD};
    use crate::keychain::{generate_chain, KeychainOpts};
    use crate::org::SupervisionChain;
    use crate::org_store::IfExists;
    use chrono::Utc;

    /// Build a fresh Apple-compatible cert + supervision chain,
    /// persist them through an `OrgStore`, and return the
    /// in-memory `Org`, the store, and the on-disk path of the
    /// supervision dir (for cleanup if needed).
    fn build_test_org_with_chain(tmp: &Path, name: &str, mdm_url: &str) -> (Org, OrgStore) {
        let id = uuid::Uuid::parse_str("a1b2c3d4-e5f6-4789-8abc-def012345678").unwrap();
        let sup_dir = tmp.join("supervision").join(id.hyphenated().to_string());
        let artifacts = generate_chain(
            &sup_dir,
            KeychainOpts {
                org_name: name.into(),
                org_id: id,
                ..Default::default()
            },
        )
        .expect("generate_chain should succeed for a fresh cert");
        let chain = SupervisionChain::from(artifacts.clone());
        let store = OrgStore::new(tmp);
        let org = Org {
            id,
            name: name.into(),
            mdm_url: url::Url::parse(mdm_url).unwrap(),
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
        org.save(&store.org_path_for(id)).unwrap();
        (org, store)
    }

    #[test]
    fn round_trip_preserves_identity() {
        // Headline acceptance test: build a fresh org, export
        // it, re-import it via the canonical import path, and
        // assert the identity (UUID + cert fingerprint) is
        // preserved exactly. The name is preserved too as a
        // sanity check.
        let tmp = tempfile::tempdir().unwrap();
        let (original, store) =
            build_test_org_with_chain(tmp.path(), "Acme Corp", "https://mdm.acme.example.com/mdm");

        // Export to a temp file.
        let dest = tmp.path().join("Acme.organization");
        let res = export_organization(original.id, &store, &dest)
            .expect("export should succeed for a fresh org with a chain");
        assert!(dest.is_file(), "export should have written the file");
        assert!(res.size_bytes > 0);

        // The exported file must be a valid binary plist with
        // the canonical Apple keys. (We use parse_organization_bytes
        // from apple_pkcs12 which is the inverse of what we just
        // produced — if the format is correct, it parses.)
        let bytes = std::fs::read(&dest).unwrap();
        let meta = parse_organization_bytes(&bytes).expect("exported file must parse");
        assert_eq!(meta.name, original.name);
        assert_eq!(meta.uuid, original.id.hyphenated().to_string());
        assert_eq!(meta.mdm_url.as_deref(), Some(original.mdm_url.as_str()));

        // The PFX inside `identityReference` must decode with
        // Apple's default password and produce a cert whose
        // SHA-256 fingerprint matches the original.
        let id = decode_pfx(&meta.pfx_der, APPLE_PKCS12_PASSWORD)
            .expect("exported PFX must decode with Apple's default password");
        let exported_fp = crate::org::fingerprint_sha256(&id.cert_der);
        let original_chain = original.supervision_chain.as_ref().unwrap();
        assert_eq!(
            exported_fp, original_chain.root_fingerprint_sha256,
            "exported cert fingerprint must match the source cert's"
        );

        // Re-import the exported file into a fresh store and
        // assert the resulting org's identity matches.
        let import_store = OrgStore::new(&tmp.path().join("reimport"));
        let reimported = import_store
            .import_from_apple_organization(&dest, IfExists::Replace)
            .expect("re-import must succeed");
        assert_eq!(reimported.id, original.id, "UUID must be preserved");
        assert_eq!(reimported.name, original.name, "name must be preserved");
        let reimported_chain = reimported.supervision_chain.as_ref().unwrap();
        assert_eq!(
            reimported_chain.root_fingerprint_sha256, original_chain.root_fingerprint_sha256,
            "cert fingerprint must be preserved across export → re-import"
        );
    }

    #[test]
    fn exported_organization_is_valid_plist() {
        let tmp = tempfile::tempdir().unwrap();
        let (org, store) =
            build_test_org_with_chain(tmp.path(), "Plist Test", "https://mdm.example.com/mdm");
        let dest = tmp.path().join("plist.organization");
        export_organization(org.id, &store, &dest).unwrap();

        // Parse the file as a binary plist via the `plist` crate
        // directly and assert the structural shape.
        let value =
            plist::Value::from_file(&dest).expect("exported file must be a parseable binary plist");
        let dict = value.as_dictionary().expect("top-level must be a dict");
        assert!(dict.contains_key("name"));
        assert!(dict.contains_key("UUID"));
        assert!(dict.contains_key("mdmServer"));
        assert!(dict.contains_key("identityReference"));
        // The identityReference is the PKCS#12 blob — a
        // non-empty `<data>` plist value.
        let pfx = dict
            .get("identityReference")
            .unwrap()
            .as_data()
            .expect("identityReference must be a data blob");
        assert!(!pfx.is_empty(), "identityReference must be non-empty");
        // The data starts with the PKCS#12 SEQUENCE tag (0x30).
        assert_eq!(pfx[0], 0x30, "PFX should start with SEQUENCE tag");
    }

    /// The `.organization` file embeds the supervision private key
    /// (wrapped in a PKCS#12 whose password is Apple's public constant), so
    /// it must never be group/world readable — including when it replaces
    /// a looser file left by an older build.
    #[cfg(unix)]
    #[test]
    fn the_exported_organization_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (org, store) = build_test_org_with_chain(
            tmp.path(),
            "Mode Test",
            "https://mdm.mode-test.example.com/mdm",
        );
        let dest = tmp.path().join("mode.organization");

        std::fs::write(&dest, b"stale").unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644)).unwrap();

        export_organization(org.id, &store, &dest).unwrap();

        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the export holds the private key");
        assert!(
            std::fs::metadata(&dest).unwrap().len() > b"stale".len() as u64,
            "the export must replace the stale file"
        );
    }

    #[test]
    fn exported_pkcs12_decodes_with_apple_password() {
        // The PKCS#12 we put inside the `.organization` plist
        // must be parseable with Apple's default password; the
        // matching key must also be a valid PKCS#8 DER.
        let tmp = tempfile::tempdir().unwrap();
        let (org, store) = build_test_org_with_chain(
            tmp.path(),
            "Cert Test",
            "https://mdm.cert-test.example.com/mdm",
        );
        let dest = tmp.path().join("cert.organization");
        export_organization(org.id, &store, &dest).unwrap();

        let bytes = std::fs::read(&dest).unwrap();
        let meta = parse_organization_bytes(&bytes).unwrap();
        let id = decode_pfx(&meta.pfx_der, APPLE_PKCS12_PASSWORD)
            .expect("exported PFX must decode with Apple's default password");
        // The cert DER starts with SEQUENCE (0x30).
        assert_eq!(id.cert_der[0], 0x30);
        // The key DER starts with SEQUENCE (0x30).
        assert_eq!(id.key_pkcs8_der[0], 0x30);
        // The cert's SHA-256 matches the source org's
        // root_fingerprint_sha256.
        let original_chain = org.supervision_chain.as_ref().unwrap();
        assert_eq!(
            crate::org::fingerprint_sha256(&id.cert_der),
            original_chain.root_fingerprint_sha256
        );
    }

    #[test]
    fn export_with_optional_address_phone_email() {
        // Build an org with contact info, export, re-import,
        // assert the contact fields survive the round trip.
        let tmp = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee").unwrap();
        let sup_dir = tmp
            .path()
            .join("supervision")
            .join(id.hyphenated().to_string());
        let artifacts = generate_chain(
            &sup_dir,
            KeychainOpts {
                org_name: "Contact Org".into(),
                org_id: id,
                ..Default::default()
            },
        )
        .unwrap();
        let chain = SupervisionChain::from(artifacts.clone());
        let store = OrgStore::new(tmp.path());
        let org = Org {
            id,
            name: "Contact Org".into(),
            mdm_url: url::Url::parse("https://mdm.contact.example.com/mdm").unwrap(),
            supervision_chain: Some(chain),
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: Some("123 Main St".into()),
            phone: Some("555-1212".into()),
            email: Some("it@example.com".into()),
            mdm_profile_base64: None,
            notes: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        org.save(&store.org_path_for(id)).unwrap();
        let dest = tmp.path().join("Contact.organization");
        export_organization(org.id, &store, &dest).unwrap();

        // Re-import and check the contact fields.
        let reimported = store
            .import_from_apple_organization(&dest, IfExists::Replace)
            .expect("re-import with contact fields should succeed");
        assert_eq!(reimported.address.as_deref(), Some("123 Main St"));
        assert_eq!(reimported.phone.as_deref(), Some("555-1212"));
        assert_eq!(reimported.email.as_deref(), Some("it@example.com"));
        // Identity still preserved.
        assert_eq!(reimported.id, id);
    }

    #[test]
    fn export_without_chain_returns_chain_missing_error() {
        // An org with no supervision chain must surface a clear
        // error (mapped to exit 5 in the CLI).
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "NoChain",
                &url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            )
            .unwrap();
        let dest = tmp.path().join("nope.organization");
        let res = export_organization(org.id, &store, &dest);
        match res {
            Err(ExportError::ChainMissing { details }) => {
                assert!(
                    details.contains("enroll init"),
                    "chain-missing error should suggest `enroll init`, got: {details}"
                );
            }
            other => panic!("expected ChainMissing, got {other:?}"),
        }
        assert!(!dest.exists(), "no file should be written on chain-missing");
    }

    #[test]
    fn export_existing_but_unloadable_org_returns_load_error() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let id = uuid::Uuid::parse_str("a1b2c3d4-e5f6-4789-8abc-def012345678").unwrap();
        std::fs::create_dir_all(store.config_dir().join("orgs")).unwrap();
        std::fs::write(
            store.config_dir().join("orgs").join(format!("{id}.json")),
            b"{ not valid json",
        )
        .unwrap();
        let res = export_organization_bytes(id, &store);
        assert!(
            matches!(res, Err(ExportError::OrgLoad(_))),
            "a corrupt stored org is a load error, not OrgNotFound: {res:?}"
        );
    }

    #[test]
    fn export_unknown_org_returns_org_not_found() {
        // Looking up a UUID that doesn't exist should fail
        // before any file is written, with the typed variant the CLI
        // maps to exit 2. (This used to be an `Io` error whose message
        // the CLI matched on.)
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let dest = tmp.path().join("missing.organization");
        let missing = uuid::Uuid::new_v4();
        let res = export_organization(missing, &store, &dest);
        match res {
            Err(ExportError::OrgNotFound(id)) => assert_eq!(id, missing),
            other => panic!("expected OrgNotFound, got {other:?}"),
        }
        assert!(
            !dest.exists(),
            "no file should be written for an unknown org"
        );
    }

    #[test]
    fn exported_pfx_reports_one_cert_and_one_key() {
        // `count_pfx_contents` drives the "(N cert, M key)" text
        // output. It counts entries in the PFX we just built, so a
        // regression here (say, counting the chain twice, or
        // returning zeros) would be invisible to the round-trip
        // assertions — which only look at the certificate
        // fingerprint. Apple uses a single self-signed identity, so
        // the expected counts are exactly (1, 1).
        let tmp = tempfile::tempdir().unwrap();
        let (org, store) =
            build_test_org_with_chain(tmp.path(), "Count Org", "https://mdm.count.example.com/mdm");
        let dest = tmp.path().join("count.organization");
        let res = export_organization(org.id, &store, &dest).expect("export should succeed");

        assert_eq!(
            res.cert_count, 1,
            "a single self-signed Apple identity is one certificate"
        );
        assert_eq!(
            res.key_count, 1,
            "a single self-signed Apple identity is one private key"
        );

        // And the counter agrees when pointed at the raw PFX, not
        // just via the ExportResult plumbing.
        let bytes = std::fs::read(&dest).unwrap();
        let meta = parse_organization_bytes(&bytes).unwrap();
        assert_eq!(
            count_pfx_contents(&meta.pfx_der).expect("readback should succeed"),
            (1, 1),
            "count_pfx_contents must agree with the ExportResult counts"
        );
    }

    #[test]
    fn build_organization_plist_round_trips_through_parser() {
        // The plist we produce must be parseable by apple_pkcs12's
        // own parser; if not, no real Apple device will read it.
        let id = uuid::Uuid::parse_str("a1b2c3d4-e5f6-4789-8abc-def012345678").unwrap();
        let org = Org {
            id,
            name: "P".into(),
            mdm_url: url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: Some("addr".into()),
            phone: Some("phone".into()),
            email: Some("e@x.com".into()),
            mdm_profile_base64: None,
            notes: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let pfx_der = vec![0x30, 0x82, 0x01, 0x00, 0x00];
        let bytes = build_organization_plist(&org, &pfx_der).unwrap();
        let meta = parse_organization_bytes(&bytes).unwrap();
        assert_eq!(meta.name, "P");
        assert_eq!(meta.uuid, id.hyphenated().to_string());
        assert_eq!(meta.address.as_deref(), Some("addr"));
        assert_eq!(meta.phone.as_deref(), Some("phone"));
        assert_eq!(meta.email.as_deref(), Some("e@x.com"));
        // The PFX bytes we put in come out unchanged.
        assert_eq!(meta.pfx_der, pfx_der);
    }
}
