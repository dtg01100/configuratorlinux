//! Apple Configurator 2 `.organization` supervision-identity import.
//!
//! An Apple `.organization` file is a binary plist whose top-level dict
//! contains (see `apple_device_cli/orgs/manager.py`,
//! `_import_from_organization`):
//!   - `name`              : String   — org display name
//!   - `UUID`              : String   — Apple-internal org UUID
//!   - `mdmServer`         : String   — MDM enrollment URL
//!   - `address`/`phone`/`email` : String (optional, surfaced on Org)
//!   - `identityReference` : Data | String — DER-encoded PKCS#12 PFX
//!
//! The PKCS#12 blob is encrypted under Apple's hard-coded default
//! password `"password"`. PBES2 (PBKDF2 + AES-256-CBC) for the
//! `ShroudedKeyBag`, plain `CertBag` for the certificate. Decoded
//! via [`crate::apple_pkcs12_pure`] — pure Rust, using the
//! `p12-keystore` crate.
//!
//! ## Library choice
//!
//! An earlier revision shelled out to `openssl pkcs12`, vendoring
//! OpenSSL on Windows because it isn't preinstalled there. That is
//! gone: `p12-keystore` does the same work in-process, so the
//! Windows installer download, its SHA-256 verification step, and the
//! whole `openssl_vendor` module were deleted along with it.
//!
//! We could not use the RustCrypto `pkcs12` crate directly because it
//! pins a pre-release `cms` / `der` / `x509-cert` toolchain
//! (`cms = 0.3.0-pre.1`) that doesn't compile alongside this crate's
//! own `cms 0.3.0-rc.0` — its `hybrid-array` expectations conflict.
//! `p12-keystore 0.2.1` is pinned exactly (`=0.2.1`) because it is
//! the last release built on the older, stable `cms 0.2` / `der 0.7`
//! / `pkcs12 0.1` toolchain, which cargo dual-versions cleanly
//! alongside ours. See `tests/cert_interop.rs` for the four-way
//! encode × decode interoperability fence that keeps the two
//! implementations interchangeable, and the module docs in
//! [`crate::apple_pkcs12_pure`] for the current shape.

use crate::apple_pkcs12_pure;
use crate::org::OrgError;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use der::Decode;
use std::path::Path;
use x509_cert::Certificate;

/// Apple Configurator's hard-coded default PKCS#12 password.
pub const APPLE_PKCS12_PASSWORD: &str = "password";

/// Metadata extracted from the top-level `.organization` plist.
#[derive(Debug, Clone)]
pub struct AppleOrgMeta {
    pub name: String,
    pub uuid: String,
    pub mdm_url: Option<String>,
    /// Optional contact fields, populated from the plist's
    /// `address` / `phone` / `email` keys. Apple Configurator 2
    /// always emits these as `String` plist values when set;
    /// missing keys decode as `None`.
    pub address: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    /// Raw DER bytes of the embedded PKCS#12 PFX.
    pub pfx_der: Vec<u8>,
}

/// Decoded supervision identity extracted from the PKCS#12 PFX.
#[derive(Debug, Clone)]
pub struct ApplePkcs12Identity {
    pub cert_der: Vec<u8>,
    pub key_pkcs8_der: Vec<u8>,
}

// ── Plist layer ────────────────────────────────────────────────────

/// Extract `name`, `UUID`, `mdmServer`, and `identityReference` from
/// a `plist::Value`. Returns a clear error for any structural
/// problem. `identityReference` is accepted as either a Data blob
/// (Apple's `<data>` form) or a String (sometimes used as inline
/// base64 in older exports).
fn parse_apple_dict(value: &plist::Value) -> Result<AppleOrgMeta, OrgError> {
    let dict = value
        .as_dictionary()
        .ok_or_else(|| OrgError::Invalid("plist root is not a dict".into()))?;
    let name = dict
        .get("name")
        .and_then(|v| v.as_string().map(|s| s.to_string()))
        .ok_or_else(|| OrgError::Invalid("name missing".into()))?;
    if name.trim().is_empty() {
        return Err(OrgError::EmptyName);
    }
    let uuid = dict
        .get("UUID")
        .and_then(|v| v.as_string().map(|s| s.to_string()))
        .ok_or_else(|| OrgError::Invalid("UUID missing".into()))?;
    let mdm_url = dict
        .get("mdmServer")
        .and_then(|v| v.as_string().map(|s| s.to_string()));
    // Apple Configurator 2 always writes these as String when set.
    // Missing keys → None; an empty string is collapsed to None so
    // we don't carry `address: ""` placeholders through to disk.
    let address = dict
        .get("address")
        .and_then(|v| v.as_string().map(|s| s.to_string()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let phone = dict
        .get("phone")
        .and_then(|v| v.as_string().map(|s| s.to_string()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let email = dict
        .get("email")
        .and_then(|v| v.as_string().map(|s| s.to_string()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let identity = dict
        .get("identityReference")
        .ok_or_else(|| OrgError::Invalid("identityReference missing".into()))?;
    let pfx_der = extract_identity_ref(identity)
        .ok_or_else(|| OrgError::Invalid("identityReference invalid type".into()))?;
    if pfx_der.is_empty() {
        return Err(OrgError::Invalid("identityReference blob is empty".into()));
    }
    Ok(AppleOrgMeta {
        name,
        uuid,
        mdm_url,
        address,
        phone,
        email,
        pfx_der,
    })
}

fn extract_identity_ref(value: &plist::Value) -> Option<Vec<u8>> {
    if let Some(bytes) = value.as_data() {
        return Some(bytes.to_vec());
    }
    if let Some(s) = value.as_string() {
        let cleaned: String = s.split_whitespace().collect();
        return BASE64.decode(cleaned).ok();
    }
    None
}

/// Parse the top-level `.organization` binary plist.
pub fn parse_organization_file(path: &Path) -> Result<AppleOrgMeta, OrgError> {
    let value = plist::Value::from_file(path)
        .map_err(|e| OrgError::Invalid(format!("not a binary plist: {e}")))?;
    parse_apple_dict(&value)
}

#[cfg(test)]
pub fn parse_organization_bytes(bytes: &[u8]) -> Result<AppleOrgMeta, OrgError> {
    let mut cursor = std::io::Cursor::new(bytes);
    let value = plist::Value::from_reader(&mut cursor)
        .map_err(|e| OrgError::Invalid(format!("not a binary plist: {e}")))?;
    parse_apple_dict(&value)
}

/// Decode a PKCS#12 PFX blob using
/// [`crate::apple_pkcs12_pure`] (pure-Rust; uses `p12-keystore`).
/// Returns the supervision cert (DER) and the matching private
/// key (PKCS#8 DER). Surfaces `OrgError::Invalid` on wrong
/// password or malformed PFX with operator-friendly messaging.
///
/// Previously this took an `&OpensslRunner` and shelled out to
/// `openssl pkcs12 -nokeys` / `-nocerts`. The migration target
/// (and the round-trip oracle test in `tests/cert_interop.rs`)
/// proves the pure-Rust path is wire-format compatible.
pub fn decode_pfx(pfx_der: &[u8], password: &str) -> Result<ApplePkcs12Identity, OrgError> {
    apple_pkcs12_pure::decode_pfx(pfx_der, password)
}

/// Drive the full `.organization` → Org flow end-to-end: parse the
/// plist metadata, decode the PKCS#12 blob, gate the overwrite, then
/// hand the cert + key to the store, which writes them into the canonical
/// supervision directory (Apple's export uses the same
/// self-signed-as-both-root-and-intermediate layout, so the root and
/// intermediate are the same PEM) and persists the Org JSON with the
/// `SupervisionChain` attached.
///
/// The gate runs before any write and the store stages the chain before
/// replacing it, so a refused or failed import leaves the existing org —
/// and its private key — exactly as it was.
///
/// Previously took `&OpensslRunner` for the PFX decode; the
/// pure-Rust migration removes that need entirely (no
/// `&OpensslRunner` parameter on this function).
pub fn import_into_store(
    path: &Path,
    store: &crate::org_store::OrgStore,
    if_exists: crate::org_store::IfExists,
) -> Result<crate::org::Org, OrgError> {
    let meta = parse_organization_file(path)?;
    let identity = decode_pfx(&meta.pfx_der, APPLE_PKCS12_PASSWORD)?;
    let id: uuid::Uuid = meta
        .uuid
        .parse()
        .map_err(|_| OrgError::Invalid(format!("UUID invalid: {}", meta.uuid)))?;
    let now = chrono::Utc::now();
    let mdm_url = meta
        .mdm_url
        .as_deref()
        .ok_or_else(|| OrgError::Invalid("mdmServer missing in .organization".into()))?;

    // Refuse before the first byte lands.
    store.check_overwrites(&[id], if_exists)?;

    let cert_pem = pem_encode_cert(&identity.cert_der);
    let key_pem = pem_encode_pkcs8_private_key(&identity.key_pkcs8_der);
    let fingerprint = crate::org::fingerprint_sha256(&identity.cert_der);
    let cert = Certificate::from_der(&identity.cert_der)
        .map_err(|e| OrgError::Invalid(format!("cert DER parse: {e}")))?;
    let cn = crate::apple_legacy_import::cert_common_name(&cert)?;
    let cn_uuid = crate::apple_legacy_import::extract_uuid_from_cn(&cn).ok_or_else(|| {
        OrgError::Invalid(format!(
            "cert subject CN has no Apple identity UUID: {cn}"
        ))
    })?;
    let cn_id = uuid::Uuid::parse_str(&cn_uuid)
        .map_err(|e| OrgError::Invalid(format!("cert subject CN UUID invalid: {e}")))?;
    if cn_id != id {
        return Err(OrgError::Invalid(format!(
            ".organization UUID {} does not match cert subject CN UUID {}",
            id.hyphenated(),
            cn_id.hyphenated()
        )));
    }
    let not_after = crate::apple_legacy_import::cert_not_after_chrono(&cert)?;

    // Apple's `.organization` exports use a single self-signed cert that
    // plays both root and intermediate; we keep the same single-cert shape
    // and store it under both file names so the `SupervisionChain`
    // fingerprint checks are satisfied (they are per-path).
    let sup_dir = store.supervision_dir_for(id);
    let chain = crate::org::SupervisionChain {
        root_path: sup_dir.join("root.pem"),
        intermediate_path: sup_dir.join("intermediate.pem"),
        intermediate_key_path: sup_dir.join("intermediate.key"),
        root_fingerprint_sha256: fingerprint.clone(),
        intermediate_fingerprint_sha256: fingerprint,
        intermediate_not_after: not_after,
        root_not_after: not_after,
    };
    let org = crate::org::Org {
        id,
        name: meta.name.trim().to_string(),
        mdm_url: url::Url::parse(mdm_url)
            .map_err(|e| OrgError::Invalid(format!("invalid mdm_url: {e}")))?,
        supervision_chain: Some(chain),
        skip_setup_panes: Vec::new(),
        mdm_unremovable: false,
        address: meta.address,
        phone: meta.phone,
        email: meta.email,
        mdm_profile_base64: None,
        notes: None,
        created_at: now,
        updated_at: now,
    };
    org.validate_schema()?;
    store.save_with_new_chain(
        org,
        key_pem.as_bytes(),
        cert_pem.as_bytes(),
        cert_pem.as_bytes(),
    )
}

// ── PEM helpers ────────────────────────────────────────────────────

pub fn pem_encode_cert(der: &[u8]) -> String {
    pem::encode(&pem::Pem::new("CERTIFICATE", der.to_vec()))
}

pub fn pem_encode_pkcs8_private_key(der: &[u8]) -> String {
    pem::encode(&pem::Pem::new("PRIVATE KEY", der.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_pfx() -> Vec<u8> {
        vec![0x30, 0x03, 0x02, 0x01, 0x03] // SEQUENCE { INTEGER 3 }
    }

    #[test]
    fn parse_organization_data_variant() {
        let pfx = fake_pfx();
        let mut dict = plist::Dictionary::new();
        dict.insert("name".into(), plist::Value::String("Acme".into()));
        dict.insert(
            "UUID".into(),
            plist::Value::String("a3b9c2d1-4f60-4a82-9c4f-1a2b3c4d5e6f".into()),
        );
        dict.insert(
            "mdmServer".into(),
            plist::Value::String("https://mdm.acme.example.com/mdm".into()),
        );
        dict.insert("address".into(), plist::Value::String("123 Main St".into()));
        dict.insert("phone".into(), plist::Value::String("555-1212".into()));
        dict.insert("email".into(), plist::Value::String("it@acme.com".into()));
        dict.insert("identityReference".into(), plist::Value::Data(pfx));
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict)).unwrap();
        let meta = parse_organization_bytes(&buf).unwrap();
        assert_eq!(meta.name, "Acme");
        assert_eq!(meta.uuid, "a3b9c2d1-4f60-4a82-9c4f-1a2b3c4d5e6f");
        assert_eq!(
            meta.mdm_url.as_deref(),
            Some("https://mdm.acme.example.com/mdm")
        );
        assert_eq!(meta.address.as_deref(), Some("123 Main St"));
        assert_eq!(meta.phone.as_deref(), Some("555-1212"));
        assert_eq!(meta.email.as_deref(), Some("it@acme.com"));
        assert_eq!(meta.pfx_der, fake_pfx());
    }

    #[test]
    fn parse_organization_missing_contact_fields_yields_none() {
        let pfx = fake_pfx();
        let mut dict = plist::Dictionary::new();
        dict.insert("name".into(), plist::Value::String("Acme".into()));
        dict.insert(
            "UUID".into(),
            plist::Value::String("a3b9c2d1-4f60-4a82-9c4f-1a2b3c4d5e6f".into()),
        );
        dict.insert(
            "mdmServer".into(),
            plist::Value::String("https://mdm.acme.example.com/mdm".into()),
        );
        dict.insert("identityReference".into(), plist::Value::Data(pfx));
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict)).unwrap();
        let meta = parse_organization_bytes(&buf).unwrap();
        assert!(meta.address.is_none());
        assert!(meta.phone.is_none());
        assert!(meta.email.is_none());
    }

    #[test]
    fn parse_organization_empty_contact_strings_collapse_to_none() {
        let pfx = fake_pfx();
        let mut dict = plist::Dictionary::new();
        dict.insert("name".into(), plist::Value::String("Acme".into()));
        dict.insert(
            "UUID".into(),
            plist::Value::String("a3b9c2d1-4f60-4a82-9c4f-1a2b3c4d5e6f".into()),
        );
        dict.insert("address".into(), plist::Value::String("   ".into()));
        dict.insert("phone".into(), plist::Value::String(String::new()));
        dict.insert("email".into(), plist::Value::String(String::new()));
        dict.insert("identityReference".into(), plist::Value::Data(pfx));
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict)).unwrap();
        let meta = parse_organization_bytes(&buf).unwrap();
        assert!(meta.address.is_none());
        assert!(meta.phone.is_none());
        assert!(meta.email.is_none());
    }

    #[test]
    fn parse_organization_string_variant() {
        let pfx = fake_pfx();
        let b64 = BASE64.encode(&pfx);
        let mut dict = plist::Dictionary::new();
        dict.insert("name".into(), plist::Value::String("Acme".into()));
        dict.insert(
            "UUID".into(),
            plist::Value::String("a3b9c2d1-4f60-4a82-9c4f-1a2b3c4d5e6f".into()),
        );
        dict.insert("identityReference".into(), plist::Value::String(b64));
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict)).unwrap();
        let meta = parse_organization_bytes(&buf).unwrap();
        assert_eq!(meta.name, "Acme");
        assert_eq!(meta.pfx_der, fake_pfx());
    }

    #[test]
    fn parse_organization_rejects_garbage() {
        let garbage = b"NOT A PLIST".to_vec();
        let res = parse_organization_bytes(&garbage);
        assert!(matches!(res, Err(OrgError::Invalid(_))));
    }

    #[test]
    fn parse_organization_missing_identity_reference() {
        let mut dict = plist::Dictionary::new();
        dict.insert("name".into(), plist::Value::String("x".into()));
        dict.insert("UUID".into(), plist::Value::String("u".into()));
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict)).unwrap();
        let res = parse_organization_bytes(&buf);
        assert!(matches!(res, Err(OrgError::Invalid(_))));
    }

    #[test]
    fn parse_organization_empty_name_rejected() {
        let mut dict = plist::Dictionary::new();
        dict.insert("name".into(), plist::Value::String("   ".into()));
        dict.insert("UUID".into(), plist::Value::String("u".into()));
        dict.insert(
            "identityReference".into(),
            plist::Value::Data(b"x".to_vec()),
        );
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &plist::Value::Dictionary(dict)).unwrap();
        let res = parse_organization_bytes(&buf);
        assert!(matches!(res, Err(OrgError::EmptyName)));
    }

    #[test]
    fn parse_organization_file_not_found() {
        let res = parse_organization_file(std::path::Path::new(
            "/definitely/does/not/exist.organization",
        ));
        assert!(matches!(res, Err(OrgError::Invalid(_))));
    }

    #[test]
    fn decode_pfx_surfaces_invalid_for_garbage_pfx() {
        // Once we had a stub here; now it runs the pure-Rust
        // decoder and surfaces any failure as a clear
        // `OrgError::Invalid` (not a panic). The error-message
        // taxonomy (wrong password vs malformed blob) and the
        // PKCS#8 key check are covered in
        // `crate::apple_pkcs12_pure::tests`.
        let res = decode_pfx(&[0u8; 8], "password");
        assert!(matches!(res, Err(OrgError::Invalid(_))));
    }

    #[test]
    fn pem_round_trip_cert() {
        // Smoke test that the PEM helpers work (covers the GUI write
        // path once the PKCS#12 decode ships).
        let der = vec![0x30, 0x82, 0x01, 0x02, 0x00, 0x00];
        let pem_str = pem_encode_cert(&der);
        assert!(pem_str.starts_with("-----BEGIN CERTIFICATE-----"));
        let parsed = pem::parse(pem_str.as_bytes()).unwrap();
        assert_eq!(parsed.contents(), der.as_slice());

        let pem_key = pem_encode_pkcs8_private_key(&der);
        assert!(pem_key.starts_with("-----BEGIN PRIVATE KEY-----"));
        let parsed = pem::parse(pem_key.as_bytes()).unwrap();
        assert_eq!(parsed.contents(), der.as_slice());
    }

    #[test]
    fn import_uses_the_certificates_real_not_after() {
        use crate::keychain::{generate_chain, KeyType, KeychainOpts};
        let tmp = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::parse_str("7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f").unwrap();
        let artifacts = generate_chain(
            &tmp.path().join("gen"),
            KeychainOpts {
                validity: chrono::Duration::days(30),
                org_name: "Short Lived".into(),
                org_id: id,
                key_type: KeyType::EcdsaP256,
            },
        )
        .unwrap();
        let pfx = crate::apple_pkcs12_pure::encode_pfx(
            &artifacts.root_path,
            &artifacts.intermediate_key_path,
            "Short Lived",
        )
        .unwrap();
        let cert_pem_bytes = std::fs::read(&artifacts.root_path).unwrap();
        let cert_block = pem::parse(&cert_pem_bytes).unwrap();
        let cert = Certificate::from_der(cert_block.contents()).unwrap();
        let expected = crate::apple_legacy_import::cert_not_after_chrono(&cert).unwrap();

        let mut dict = plist::Dictionary::new();
        dict.insert("name".into(), plist::Value::String("Short Lived".into()));
        dict.insert(
            "UUID".into(),
            plist::Value::String(id.hyphenated().to_string()),
        );
        dict.insert(
            "mdmServer".into(),
            plist::Value::String("https://mdm.example.com/mdm".into()),
        );
        dict.insert("identityReference".into(), plist::Value::Data(pfx));
        let path = tmp.path().join("short.organization");
        plist::to_writer_binary(
            &mut std::fs::File::create(&path).unwrap(),
            &plist::Value::Dictionary(dict),
        )
        .unwrap();

        let store = crate::org_store::OrgStore::new(&tmp.path().join("cfg"));
        let org = store
            .import_from_apple_organization(&path, crate::org_store::IfExists::Replace)
            .unwrap();
        let chain = org.supervision_chain.unwrap();
        assert_eq!(chain.root_not_after, expected);
        assert_eq!(chain.intermediate_not_after, expected);
        assert!(
            chain.root_not_after < chrono::Utc::now() + chrono::Duration::days(400),
            "notAfter must come from the certificate, not a hardcoded 10 years"
        );
    }

    #[test]
    fn import_rejects_a_plist_uuid_that_differs_from_the_cert_cn_uuid() {
        use crate::keychain::{generate_chain, KeyType, KeychainOpts};
        let tmp = tempfile::tempdir().unwrap();
        let cert_id = uuid::Uuid::parse_str("7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f").unwrap();
        let plist_id = uuid::Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee").unwrap();
        let artifacts = generate_chain(
            &tmp.path().join("gen"),
            KeychainOpts {
                validity: chrono::Duration::days(30),
                org_name: "Mismatch Org".into(),
                org_id: cert_id,
                key_type: KeyType::EcdsaP256,
            },
        )
        .unwrap();
        let pfx = crate::apple_pkcs12_pure::encode_pfx(
            &artifacts.root_path,
            &artifacts.intermediate_key_path,
            "Mismatch Org",
        )
        .unwrap();
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "name".into(),
            plist::Value::String("Mismatch Org".into()),
        );
        dict.insert(
            "UUID".into(),
            plist::Value::String(plist_id.hyphenated().to_string()),
        );
        dict.insert(
            "mdmServer".into(),
            plist::Value::String("https://mdm.example.com/mdm".into()),
        );
        dict.insert("identityReference".into(), plist::Value::Data(pfx));
        let path = tmp.path().join("mismatch.organization");
        plist::to_writer_binary(
            &mut std::fs::File::create(&path).unwrap(),
            &plist::Value::Dictionary(dict),
        )
        .unwrap();
        let store = crate::org_store::OrgStore::new(&tmp.path().join("cfg"));
        let err = store
            .import_from_apple_organization(&path, crate::org_store::IfExists::Replace)
            .expect_err("a UUID/cert CN mismatch must be rejected");
        assert!(
            err.to_string().contains("does not match cert subject CN UUID"),
            "got: {err}"
        );
        assert!(store.list().unwrap().is_empty());
    }
}
