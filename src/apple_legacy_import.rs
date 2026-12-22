//! Adopt an org from the legacy `apple_device_cli` storage layout.
//!
//! The legacy `apple_device_cli` Python tool (see
//! `apple_device_cli/orgs/manager.py`,
//! `_import_from_organization`) wrote each org to its own
//! subdirectory:
//!
//! ```text
//! ~/.config/apple_device_cli/orgs/<sanitized-name>/
//!   cert.der          X.509 DER (RSA 2048 self-signed)
//!   key.der           PKCS#8 DER (RSA 2048 private key)
//!   org.json          { name, org_id, address, phone, email,
//!                       mdm_url, checkin_url, mdm_topic,
//!                       mdm_mobileconfig_path, created_at, ... }
//!   mdm.mobileconfig  the vendor-signed MDM profile (preserved byte for byte)
//! ```
//!
//! ## The critical design point: which UUID becomes the org id?
//!
//! There are two kinds of org in an `apple_device_cli` store, and
//! they carry their identity in different places:
//!
//! 1. **Adopted from Apple Configurator 2.** The cert came from an
//!    `.organization` file, so its subject CN carries the real Apple
//!    identity UUID at the end:
//!
//!    ```text
//!    CN=Apple Configurator: <name> (<UUID>), O=<name>, C=US
//!    ```
//!
//!    That UUID is what the device firmware chains a supervision cert
//!    to, so it must be the org id — anything else orphans devices
//!    supervised under the Apple identity.
//!
//! 2. **Minted by ios-enroll itself.** `apple_device_cli/orgs/identity.py`
//!    generates a self-signed RSA-2048 cert whose CN is just
//!    `Apple Configurator: <name>` — **no UUID**. The only identity
//!    the Python tool recorded is `org_id` in `org.json`, which is
//!    either a bare UUID or the MDM topic string
//!    `com.apple.mgmt.External.<uuid>`.
//!
//! So identity resolution is a ladder (see [`resolve_org_identity`]):
//! the CN UUID when present, then the UUID inside `org_id`, then a
//! value derived from the cert's SHA-256 so a store with neither is
//! still importable and still imports idempotently (the same cert
//! always maps to the same org id — never a fresh random one, which
//! would silently duplicate the org on every re-import).
//!
//! ## Batch import
//!
//! [`import_legacy_ios_enroll_store`] adopts a whole store
//! (`<orgs-dir>/*/`), not one org at a time. It is deliberately
//! fault-isolating: a store can legitimately contain a directory that
//! cannot be adopted — `NewTestOrg/` in a real store has `cert.der`
//! and `key.der` but no `org.json`, so it has no name and no MDM URL
//! — and one such directory must not abort the import of the rest.
//! Failures and skips are returned per directory so the CLI can print
//! them and the GUI can toast them.
//!
//! ## Storage layout produced
//!
//! Mirrors the existing [`crate::apple_pkcs12::import_into_store`]
//! shape: the cert is self-signed so the same single cert plays
//! both root and intermediate, and is written into both
//! `root.pem` / `intermediate.pem` so the `SupervisionChain` schema
//! is satisfied. The key lands in `intermediate.key`. The org JSON
//! itself is persisted at `<config_dir>/orgs/<uuid>.json` with the
//! cert-UUID as the org id.
//!
//! [`crate::apple_pkcs12::import_into_store`]: crate::apple_pkcs12::import_into_store

use crate::apple_pkcs12::{pem_encode_cert, pem_encode_pkcs8_private_key};
use base64::Engine;
// `OpensslRunner` was removed from this module's public API when
// `import_legacy_ios_enroll_dir` lost its runner parameter
// (the pure-Rust PKCS#12 migration in src/apple_pkcs12_pure.rs
// removed the only openssl dependency). The legacy cert.der +
// key.der imports never actually used `openssl` — they read the
// raw DER bytes directly.
use crate::org::{fingerprint_sha256, Org, OrgError, SupervisionChain};
use der::Decode;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use x509_cert::Certificate;

/// Shape of the legacy `apple_device_cli/orgs/<name>/org.json` we
/// care about. The sibling `mdm.mobileconfig` file is imported separately
/// because it carries the vendor's signature, APNs topic, and SCEP payload;
/// the scalar metadata fields are not needed once those exact bytes are kept.
#[derive(Debug, Deserialize)]
struct LegacyOrgJson {
    name: String,
    #[serde(default)]
    org_id: Option<String>,
    #[serde(default)]
    mdm_url: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    phone: Option<String>,
    #[serde(default)]
    email: Option<String>,
    /// Optional vendor profile path recorded by ios-enroll. It may be
    /// absolute or relative to this org directory.
    #[serde(default)]
    mdm_mobileconfig_path: Option<PathBuf>,
    /// Optional managed Wi-Fi `.mobileconfig` recorded by ios-enroll.
    #[serde(default)]
    wifi_config_path: Option<PathBuf>,
    /// Naive local timestamp (`2026-04-21T09:45:06.351058`), not RFC
    /// 3339 — parsed on a best-effort basis and otherwise replaced
    /// with the import time.
    #[serde(default)]
    created_at: Option<String>,
}

/// One directory that could not be adopted, with the reason it could
/// not. Returned (not raised) by the store-level import so a single
/// bad directory does not abort the batch.
#[derive(Debug)]
pub struct LegacyFailure {
    pub dir: std::path::PathBuf,
    pub message: String,
}

/// Result of adopting one legacy directory or a whole legacy store.
///
/// `imported` holds the orgs as they now exist in the store;
/// `overwritten` holds the ids that already existed before this call
/// (the destructive branch the CLI gates on `--yes`), and `skipped`
/// holds directories that carry no `org.json` at all — they are not
/// errors, they simply have no name or MDM URL to import.
#[derive(Debug, Default)]
pub struct LegacyStoreImport {
    pub imported: Vec<Org>,
    pub overwritten: Vec<Uuid>,
    pub skipped: Vec<PathBuf>,
    pub failures: Vec<LegacyFailure>,
    /// Ids that had to be derived from the certificate because the
    /// store recorded no identity for them. Reported so the operator
    /// knows those orgs won't match an Apple identity if the device
    /// was supervised through a different tool.
    pub derived: Vec<Uuid>,
}

impl LegacyStoreImport {
    /// `true` when the source yielded nothing at all, i.e. the caller
    /// should report failure rather than a successful empty import.
    pub fn is_empty(&self) -> bool {
        self.imported.is_empty()
    }
}

/// The directory an `ios-enroll` / `apple_device_cli` install writes
/// its orgs to: `$XDG_CONFIG_HOME/apple_device_cli/orgs`, or
/// `~/.config/apple_device_cli/orgs` when `XDG_CONFIG_HOME` is unset.
///
/// Returned whether or not it exists — callers use it for the "no
/// `--from-ios-enroll` value given, look in the standard place"
/// path and need to distinguish "not found" from "no default".
pub fn default_store_root() -> Option<std::path::PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = std::path::PathBuf::from(xdg);
        if p.is_absolute() {
            return Some(p.join("apple_device_cli").join("orgs"));
        }
    }
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .map(|h| h.join(".config").join("apple_device_cli").join("orgs"))
}

/// Is `path` a legacy org directory rather than a store of them?
/// `org.json` or `cert.der` is the marker; `NewTestOrg/`-style
/// directories that carry a cert but no metadata are still treated as
/// a single org so the caller gets the precise "missing org.json"
/// error instead of a confusing "not a store".
pub fn looks_like_legacy_org_dir(path: &Path) -> bool {
    path.is_dir() && (path.join("org.json").is_file() || path.join("cert.der").is_file())
}

/// Adopt whatever `path` points at: one legacy org directory, or a
/// whole `ios-enroll` store (`<path>/*/org.json`).
///
/// The two cases are told apart by shape rather than by a flag so
/// `--from-ios-enroll` accepts either without the operator having to
/// know which one they have.
pub fn import_legacy_ios_enroll_any(
    path: &Path,
    store: &crate::org_store::OrgStore,
    if_exists: crate::org_store::IfExists,
) -> Result<LegacyStoreImport, OrgError> {
    if !path.exists() {
        return Err(OrgError::SourceNotFound(path.to_path_buf()));
    }
    if looks_like_legacy_org_dir(path) {
        let (id, _source) = adopt_one(path, store, if_exists)?;
        return Ok(LegacyStoreImport {
            imported: vec![store.get(id)?],
            ..Default::default()
        });
    }
    if !path.is_dir() {
        return Err(OrgError::SourceNotFound(path.to_path_buf()));
    }
    let has_children = std::fs::read_dir(path)?
        .filter_map(|e| e.ok())
        .any(|e| looks_like_legacy_org_dir(&e.path()));
    if !has_children {
        return Err(OrgError::Invalid(format!(
            "{} contains no ios-enroll org directories (expected `org.json` + `cert.der` \
             either here or in a subdirectory)",
            path.display()
        )));
    }
    import_legacy_ios_enroll_store(path, store, if_exists)
}

/// Adopt every legacy org directory under `parent` into the store.
///
/// Fault-isolating per directory: an unreadable or metadata-less
/// directory lands in `skipped` / `failures` and the rest are still
/// imported. Directories are visited in sorted order so the report is
/// stable.
///
/// Two directories that resolve to the *same* org identity are a
/// collision, not two orgs: the second one used to replace the first and
/// the report still claimed both had landed (`count: 2`, one store row,
/// whichever cert `read_dir` order decided). The second directory is now
/// reported as a failure and never imported.
///
/// With [`crate::org_store::IfExists::Refuse`] the identities of the whole
/// batch are resolved (read-only) first, so an unconfirmed import refuses
/// before the first org is replaced.
pub fn import_legacy_ios_enroll_store(
    parent: &Path,
    store: &crate::org_store::OrgStore,
    if_exists: crate::org_store::IfExists,
) -> Result<LegacyStoreImport, OrgError> {
    if !parent.is_dir() {
        return Err(OrgError::SourceNotFound(parent.to_path_buf()));
    }
    let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(parent)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    let existing: std::collections::HashSet<Uuid> = store
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|o| o.id)
        .collect();

    if if_exists == crate::org_store::IfExists::Refuse {
        // Read-only pre-flight over the identities we can resolve; the
        // ones that fail resolution are reported per directory below.
        let mut ids = Vec::new();
        for dir in &dirs {
            if !dir.join("org.json").is_file() {
                continue;
            }
            if let Ok(id) = peek_legacy_org_id(dir) {
                ids.push(id);
            }
        }
        store.check_overwrites(&ids, if_exists)?;
    }

    let mut out = LegacyStoreImport::default();
    let mut seen: std::collections::HashMap<Uuid, std::path::PathBuf> =
        std::collections::HashMap::new();
    for dir in dirs {
        if !dir.join("org.json").is_file() {
            out.skipped.push(dir);
            continue;
        }
        // Resolve the identity before adopting, so a collision within
        // the batch is caught before the first copy is replaced.
        match peek_legacy_org_id(&dir) {
            Ok(id) => {
                if let Some(first) = seen.get(&id) {
                    out.failures.push(LegacyFailure {
                        dir: dir.clone(),
                        message: format!(
                            "same org identity {} as {} — import one of them, not both",
                            id.hyphenated(),
                            first.display()
                        ),
                    });
                    continue;
                }
                seen.insert(id, dir.clone());
            }
            Err(e) => {
                out.failures.push(LegacyFailure {
                    dir,
                    message: e.to_string(),
                });
                continue;
            }
        }
        match adopt_one(&dir, store, if_exists) {
            Ok((id, source)) => {
                if existing.contains(&id) {
                    out.overwritten.push(id);
                }
                if matches!(source, IdentitySource::DerivedFromCertificate) {
                    out.derived.push(id);
                }
                match store.get(id) {
                    Ok(org) => out.imported.push(org),
                    Err(e) => out.failures.push(LegacyFailure {
                        dir,
                        message: e.to_string(),
                    }),
                }
            }
            Err(e) => out.failures.push(LegacyFailure {
                dir,
                message: e.to_string(),
            }),
        }
    }
    out.imported
        .sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// Adopt one legacy org directory and return the id it landed on.
///
/// Split out from [`import_legacy_ios_enroll_dir`] so the batch path
/// can reuse the exact same validation, and so the single-dir entry
/// point stays a thin `Result<Org, OrgError>` wrapper.
fn adopt_one(
    path: &Path,
    store: &crate::org_store::OrgStore,
    if_exists: crate::org_store::IfExists,
) -> Result<(Uuid, IdentitySource), OrgError> {
    let (org, source) = import_legacy_ios_enroll_dir_with_source(path, store, if_exists)?;
    Ok((org.id, source))
}

/// The org id a legacy directory resolves to, read without writing
/// anything.
///
/// Uses the same identity ladder as the importer
/// ([`resolve_org_identity`]), so a pre-flight overwrite gate and the
/// import itself cannot disagree about which org a directory is. Only
/// `cert.der` and `org.json` are needed — deciding identity does not
/// touch the private key.
pub fn peek_legacy_org_id(path: &Path) -> Result<Uuid, OrgError> {
    let org_json_path = path.join("org.json");
    if !org_json_path.is_file() {
        return Err(OrgError::Invalid(format!(
            "missing org.json in legacy org dir {}",
            path.display()
        )));
    }
    let cert_path = path.join("cert.der");
    let cert_der = std::fs::read(&cert_path).map_err(|source| OrgError::CertFileUnreadable {
        path: cert_path.clone(),
        source,
    })?;
    let org_json_text = std::fs::read_to_string(&org_json_path)?;
    let meta: LegacyOrgJson = serde_json::from_str(&org_json_text).map_err(OrgError::Serde)?;
    let cert = Certificate::from_der(&cert_der)
        .map_err(|e| OrgError::Invalid(format!("cert DER parse: {e}")))?;
    let cn = cert_common_name(&cert)?;
    Ok(resolve_org_identity(&cn, meta.org_id.as_deref(), &cert_der).0)
}

/// The cert's subject CN, with an error that says what was missing.
pub(crate) fn cert_common_name(cert: &Certificate) -> Result<String, OrgError> {
    let cn = cert
        .tbs_certificate()
        .subject()
        .common_name()
        .map_err(|e| OrgError::Invalid(format!("cert subject CN: {e}")))?
        .ok_or_else(|| OrgError::Invalid("cert subject has no CN".into()))?;
    Ok(cn.value().into_owned())
}

/// Resolve the org id for a legacy org from the three possible
/// sources, in the order the module docs describe.
///
/// Public for the test suite and for `org import --from-ios-enroll`
/// diagnostics (`--json` reports which source was used).
pub fn resolve_org_identity(
    cn: &str,
    org_id: Option<&str>,
    cert_der: &[u8],
) -> (Uuid, IdentitySource) {
    // 1. Apple Configurator 2 identity, embedded in the cert CN.
    if let Some(uuid_str) = extract_uuid_from_cn(cn) {
        if let Ok(id) = Uuid::parse_str(&uuid_str) {
            return (
                coerce_v4(id, uuid_str.as_bytes()),
                IdentitySource::CertCommonName,
            );
        }
    }
    // 2. ios-enroll's own `org_id` (bare UUID, or
    //    `com.apple.mgmt.External.<uuid>`).
    if let Some(seed) = org_id.and_then(uuid_in_org_id) {
        return (
            coerce_v4(seed, seed.to_string().as_bytes()),
            IdentitySource::OrgJsonOrgId,
        );
    }
    // 3. Nothing recorded an identity: derive one from the cert so the
    //    same cert always maps to the same org.
    (
        stable_v4_uuid(cert_der),
        IdentitySource::DerivedFromCertificate,
    )
}

/// Where a legacy org's id came from. Surfaced so an operator (or
/// `--json` consumer) can tell an Apple identity apart from a value
/// that configuratorlinux invented on the fly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentitySource {
    /// UUID embedded in the cert's subject CN (Apple Configurator 2).
    CertCommonName,
    /// UUID taken from `org.json`'s `org_id` (ios-enroll minted).
    OrgJsonOrgId,
    /// Derived from the cert's SHA-256 because neither of the above
    /// was recorded.
    DerivedFromCertificate,
}

/// Pull a UUID out of an `org_id` value: a bare UUID, or the trailing
/// UUID of `com.apple.mgmt.External.<uuid>` (ios-enroll stores the MDM
/// topic there when the org was adopted from an Apple identity).
fn uuid_in_org_id(raw: &str) -> Option<Uuid> {
    let trimmed = raw.trim();
    if let Ok(id) = Uuid::parse_str(trimmed) {
        return Some(id);
    }
    trimmed
        .rsplit('.')
        .next()
        .and_then(|tail| Uuid::parse_str(tail).ok())
}

/// The schema requires a v4 UUID, and an Apple identity or an
/// ios-enroll `org_id` can in principle be another version. Keep the
/// value byte-for-byte when it is already v4 (that is the whole point
/// — it must match the identity the devices were supervised under);
/// otherwise derive a stable v4-shaped id from the value's text.
fn coerce_v4(id: Uuid, seed: &[u8]) -> Uuid {
    if id.get_version_num() == 4 {
        id
    } else {
        stable_v4_uuid(seed)
    }
}

/// Deterministic v4-shaped UUID from a seed: SHA-256, first 16 bytes,
/// with the version and variant bits forced. Used where no identity
/// was recorded, so re-importing the same cert always lands on the
/// same org instead of creating a duplicate.
fn stable_v4_uuid(seed: &[u8]) -> Uuid {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(seed);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    Uuid::from_bytes(bytes)
}

/// Adopt a legacy `apple_device_cli/orgs/<name>/` directory into
/// the canonical store. The org id comes from the identity ladder in
/// [`resolve_org_identity`] — the cert CN's Apple UUID when the cert
/// came from an `.organization`, otherwise the UUID in `org.json`'s
/// `org_id`.
///
/// Thin wrapper over [`import_legacy_ios_enroll_dir_with_source`] for
/// callers that only need the org.
#[cfg(test)]
pub fn import_legacy_ios_enroll_dir(
    path: &Path,
    store: &crate::org_store::OrgStore,
    if_exists: crate::org_store::IfExists,
) -> Result<Org, OrgError> {
    import_legacy_ios_enroll_dir_with_source(path, store, if_exists).map(|(org, _)| org)
}

/// Same as [`import_legacy_ios_enroll_dir`], but also reports where
/// the org's id came from. The batch importer uses the second value
/// to tell the operator when an id had to be derived from the cert
/// rather than read from a recorded identity.
pub fn import_legacy_ios_enroll_dir_with_source(
    path: &Path,
    store: &crate::org_store::OrgStore,
    if_exists: crate::org_store::IfExists,
) -> Result<(Org, IdentitySource), OrgError> {
    if !path.is_dir() {
        return Err(OrgError::SourceNotFound(path.to_path_buf()));
    }
    let cert_path = path.join("cert.der");
    let key_path = path.join("key.der");
    let org_json_path = path.join("org.json");
    if !cert_path.is_file() {
        return Err(OrgError::Invalid(format!(
            "missing cert.der in legacy org dir {}",
            path.display()
        )));
    }
    if !key_path.is_file() {
        return Err(OrgError::Invalid(format!(
            "missing key.der in legacy org dir {}",
            path.display()
        )));
    }
    if !org_json_path.is_file() {
        return Err(OrgError::Invalid(format!(
            "missing org.json in legacy org dir {}",
            path.display()
        )));
    }

    let cert_der = std::fs::read(&cert_path)?;
    let key_pkcs8_der = std::fs::read(&key_path)?;
    // The legacy tool wrote PKCS#8, but a `key.der` restored from elsewhere
    // may be PKCS#1 or SEC1 while still being PEM-wrapped as `PRIVATE KEY`
    // below. Reject it here, naming the real problem, instead of at the
    // first `escalate` on a device — long after the import "succeeded".
    crate::apple_pkcs12_pure::ensure_pkcs8(&key_pkcs8_der)?;
    let org_json_text = std::fs::read_to_string(&org_json_path)?;
    let meta: LegacyOrgJson = serde_json::from_str(&org_json_text).map_err(OrgError::Serde)?;

    if meta.name.trim().is_empty() {
        return Err(OrgError::EmptyName);
    }
    let mdm_url_str = meta
        .mdm_url
        .as_deref()
        .ok_or_else(|| OrgError::Invalid("org.json missing mdm_url".into()))?;
    let mdm_url = url::Url::parse(mdm_url_str)
        .map_err(|e| OrgError::Invalid(format!("invalid mdm_url {mdm_url_str:?}: {e}")))?;

    // Parse cert to extract subject CN + not_after.
    let cert = Certificate::from_der(&cert_der)
        .map_err(|e| OrgError::Invalid(format!("cert DER parse: {e}")))?;
    let cn_str = cert_common_name(&cert)?;

    // Identity ladder: Apple Configurator UUID in the CN, then
    // ios-enroll's own `org_id`, then a value derived from the cert.
    // See the module docs for why the CN does not always carry it.
    let (id, identity_source) = resolve_org_identity(&cn_str, meta.org_id.as_deref(), &cert_der);

    let not_after = cert_not_after_chrono(&cert)?;
    let now = chrono::Utc::now();
    let created_at = legacy_created_at(meta.created_at.as_deref()).unwrap_or(now);
    let fingerprint = fingerprint_sha256(&cert_der);

    // Mirror `apple_pkcs12::import_into_store`: gate the overwrite
    // before the first byte is written, then let the store stage the
    // chain and swap it in. The old code deleted the live org and its
    // supervision directory here and only then started writing, so any
    // failure below destroyed the org it was replacing.
    store.check_overwrites(&[id], if_exists)?;

    let cert_pem = pem_encode_cert(&cert_der);
    let key_pem = pem_encode_pkcs8_private_key(&key_pkcs8_der);
    // `mdm_mobileconfig_path` / `wifi_config_path` come from an
    // untrusted legacy directory. An explicit value keeps its old
    // missing-is-fatal contract; the default `<dir>/mdm.mobileconfig`
    // (and `wifi.mobileconfig`) is still optional. Both forms are
    // confined to this org directory, so an absolute path, `..`, or a
    // symlink cannot make the import read an arbitrary local file.
    let mdm_profile_path = confine_legacy_source_path(
        path,
        "mdm_mobileconfig_path",
        meta.mdm_mobileconfig_path
            .as_deref()
            .unwrap_or_else(|| Path::new("mdm.mobileconfig")),
        meta.mdm_mobileconfig_path.is_some(),
    )?;
    let mdm_profile_base64 = mdm_profile_path
        .map(|profile_path| {
            std::fs::read(profile_path)
                .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))
        })
        .transpose()?;
    let wifi_profile_path = confine_legacy_source_path(
        path,
        "wifi_config_path",
        meta.wifi_config_path
            .as_deref()
            .unwrap_or_else(|| Path::new("wifi.mobileconfig")),
        meta.wifi_config_path.is_some(),
    )?;
    let wifi_profile_bytes = wifi_profile_path.map(std::fs::read).transpose()?;
    let sup_dir = store.supervision_dir_for(id);
    let chain = SupervisionChain {
        root_path: sup_dir.join("root.pem"),
        intermediate_path: sup_dir.join("intermediate.pem"),
        intermediate_key_path: sup_dir.join("intermediate.key"),
        root_fingerprint_sha256: fingerprint.clone(),
        intermediate_fingerprint_sha256: fingerprint,
        intermediate_not_after: not_after,
        root_not_after: not_after,
    };
    let org = Org {
        id,
        name: meta.name.trim().to_string(),
        mdm_url,
        supervision_chain: Some(chain),
        skip_setup_panes: Vec::new(),
        mdm_unremovable: false,
        // Carried over from org.json: the legacy tool did record them
        // for orgs whose operator filled the form in, and dropping
        // them would silently lose the only copy.
        address: trim_to_none(meta.address),
        phone: trim_to_none(meta.phone),
        email: trim_to_none(meta.email),
        mdm_profile_base64,
        notes: None,
        created_at,
        updated_at: now,
    };
    org.validate_schema()?;
    let wifi_staging = store.begin_wifi_swap(id, wifi_profile_bytes.as_deref())?;
    let org = match store.save_with_new_chain(
        org,
        key_pem.as_bytes(),
        cert_pem.as_bytes(),
        cert_pem.as_bytes(),
    ) {
        Ok(org) => org,
        Err(error) => {
            wifi_staging.rollback();
            return Err(error);
        }
    };
    wifi_staging.commit();
    Ok((org, identity_source))
}

/// Resolve a file path recorded in an untrusted legacy `org.json`
/// against the org directory, requiring the result to stay inside it.
///
/// `root` is the directory of the org being imported — never the whole
/// store — so a batch import confines each org to its own directory.
/// Relative values are joined to the canonical root; absolute values are
/// used as given. Both are then canonicalized, which resolves symlinks,
/// and the result must remain under the canonical root. That rejects an
/// absolute path or `../` escape as well as a symlink inside the
/// directory that points outside it. `field` names the offending
/// `org.json` key in the error.
///
/// `required` preserves the caller's missing-file contract: an explicit
/// path recorded in `org.json` is fatal when absent, while the default
/// `mdm.mobileconfig` / `wifi.mobileconfig` remains optional.
fn confine_legacy_source_path(
    root: &Path,
    field: &str,
    recorded: &Path,
    required: bool,
) -> Result<Option<PathBuf>, OrgError> {
    let canonical_root = std::fs::canonicalize(root)?;
    let candidate = if recorded.is_absolute() {
        recorded.to_path_buf()
    } else {
        canonical_root.join(recorded)
    };
    let canonical = match std::fs::canonicalize(&candidate) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return if required {
                Err(OrgError::SourceNotFound(candidate))
            } else {
                Ok(None)
            };
        }
        Err(error) => return Err(OrgError::Io(error)),
    };
    if !canonical.starts_with(&canonical_root) {
        return Err(OrgError::Invalid(format!(
            "{field} {} escapes legacy org dir {}",
            recorded.display(),
            canonical_root.display()
        )));
    }
    Ok(Some(canonical))
}

/// Collapse an empty or whitespace-only optional string to `None` so
/// `org.json` fields like `"address": ""` don't persist as empty
/// strings in the canonical org.
fn trim_to_none(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Parse the legacy `created_at` (`2026-04-21T09:45:06.351058`, naive
/// local, no offset) as UTC. Deliberately lossy: the value is
/// provenance, not identity, so anything unparseable falls back to
/// the import time rather than failing the import.
fn legacy_created_at(raw: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = raw?;
    chrono::NaiveDateTime::parse_from_str(raw.trim(), "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|naive| naive.and_utc())
}

/// Apple Configurator 2 supervision cert subjects include the org
/// name and the identity UUID, wrapped in parens, at the end of the
/// CN, like:
///
/// ```text
/// Apple Configurator: Acme Corporation Inc (A1B2C3D4-E5F6-4789-8ABC-DEF012345678)
/// ```
///
/// We accept `rfind('(')` so names that happen to contain a literal
/// `(...)` elsewhere (vanishingly rare in real Apple Configurator 2
/// subjects, but cheap to handle) still match the trailing identity
/// UUID. The candidate is required to be exactly 36 chars long and
/// to match the canonical 8-4-4-4-12 hex layout. We lowercase the
/// result so the org id is canonical regardless of how Apple
/// formatted the CN on a particular host.
pub(crate) fn extract_uuid_from_cn(cn: &str) -> Option<String> {
    let open = cn.rfind('(')?;
    // `(` is ASCII, so `open + 1` is a char boundary; from here on work on
    // bytes. Slicing the `&str` at fixed byte offsets panics when the CN
    // contains a multi-byte character (an imported cert is untrusted
    // input), which the hex check alone would never reach.
    let rest = &cn.as_bytes()[open + 1..];
    // Need exactly 36 bytes + a `)` immediately after.
    if rest.len() != 37 || rest[36] != b')' {
        return None;
    }
    let candidate = &rest[..36];
    // Format: 8-4-4-4-12 hex
    const LENGTHS: [usize; 5] = [8, 4, 4, 4, 12];
    let mut pos = 0usize;
    for (i, &len) in LENGTHS.iter().enumerate() {
        if i > 0 {
            if candidate.get(pos) != Some(&b'-') {
                return None;
            }
            pos += 1;
        }
        let chunk = candidate.get(pos..pos + len)?;
        if !chunk.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        pos += len;
    }
    let candidate = std::str::from_utf8(candidate).ok()?;
    Some(candidate.to_ascii_lowercase())
}

/// Convert an X.509 `Time` value (which can be either `UTCTime`
/// or `GeneralizedTime` per RFC 5280) to `chrono::DateTime<Utc>`.
pub(crate) fn cert_not_after_chrono(
    cert: &Certificate,
) -> Result<chrono::DateTime<chrono::Utc>, OrgError> {
    use chrono::TimeZone;
    let validity = cert.tbs_certificate().validity();
    let dur = validity.not_after.to_unix_duration();
    let secs = i64::try_from(dur.as_secs())
        .map_err(|e| OrgError::Invalid(format!("cert not_after out of range: {e}")))?;
    let nanos = dur.subsec_nanos();
    chrono::Utc
        .timestamp_opt(secs, nanos)
        .single()
        .ok_or_else(|| OrgError::Invalid("cert not_after is not a valid timestamp".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::org_store::{IfExists, OrgStore};
    use crate::testutil::openssl_ok_status;

    /// Build a one-off `apple_device_cli`-style org directory under
    /// `dir` using a freshly minted RSA-2048 cert whose subject CN
    /// carries the supplied UUID. Returns the legacy dir's path.
    ///
    /// `name` is the org display name; `cn_name` is the substring
    /// that goes between `Apple Configurator: ` and ` (<UUID>)` in
    /// the cert's CN. The CN must stay under 64 chars per RFC 5280,
    /// so callers that want a long display name can pass a short
    /// `cn_name` (the legacy Apple Configurator 2 export itself
    /// keeps the CN name short relative to the org name in some
    /// setups).
    fn build_legacy_dir_with_cn(
        dir: &Path,
        name: &str,
        cn_name: &str,
        uuid_str: &str,
        mdm_url: &str,
    ) {
        let org_dir = dir.join(name);
        std::fs::create_dir_all(&org_dir).unwrap();
        let key_pem = org_dir.join("key.pem");
        let cert_pem = org_dir.join("cert.pem");
        let cert_der = org_dir.join("cert.der");
        let key_der = org_dir.join("key.der");

        // 1. 2048-bit RSA key (PEM).
        openssl_ok_status(&[
            "genrsa".as_ref(),
            "-out".as_ref(),
            key_pem.as_os_str(),
            "2048".as_ref(),
        ]);
        // 2. Self-signed cert with the supplied UUID in the CN.
        //    CN max length is 64 chars (RFC 5280); use a short name
        //    so the test fixtures fit.
        let subj = format!("/CN=Apple Configurator: {cn_name} ({uuid_str})/O={cn_name}/C=US");
        openssl_ok_status(&[
            "req".as_ref(),
            "-new".as_ref(),
            "-x509".as_ref(),
            "-key".as_ref(),
            key_pem.as_os_str(),
            "-out".as_ref(),
            cert_pem.as_os_str(),
            "-days".as_ref(),
            "7300".as_ref(),
            "-subj".as_ref(),
            subj.as_ref(),
        ]);
        // 3. Convert PEM → DER.
        openssl_ok_status(&[
            "x509".as_ref(),
            "-in".as_ref(),
            cert_pem.as_os_str(),
            "-outform".as_ref(),
            "DER".as_ref(),
            "-out".as_ref(),
            cert_der.as_os_str(),
        ]);
        // 4. Convert PKCS#8 RSA key → PKCS#8 DER (this is the shape
        //    the legacy `apple_device_cli` tool wrote: `PrivateFormat.PKCS8`).
        openssl_ok_status(&[
            "pkcs8".as_ref(),
            "-topk8".as_ref(),
            "-nocrypt".as_ref(),
            "-in".as_ref(),
            key_pem.as_os_str(),
            "-outform".as_ref(),
            "DER".as_ref(),
            "-out".as_ref(),
            key_der.as_os_str(),
        ]);

        // The legacy manager records this path in org.json, so a realistic
        // fixture must have the file even when a test does not inspect it.
        std::fs::write(org_dir.join("mdm.mobileconfig"), b"fixture-vendor-profile").unwrap();

        // 5. org.json — same shape as `apple_device_cli/orgs/manager.py:save`.
        let json = serde_json::json!({
            "name": name,
            "org_id": "3B69E9EA-EB66-46C2-938D-11BFE41EAF6D", // ios-enroll internal, NOT Apple identity
            "address": "1 Example St, Example, VT 00000",
            "phone": "555-0100",
            "email": "admin@example.com",
            "mdm_url": mdm_url,
            "checkin_url": "https://mdm.example.com/checkin/ignored",
            "mdm_topic": "com.apple.mgmt.External.11112222-3333-4444-8555-666677778888",
            "identity_ref": null,
            "mdm_description": null,
            "mdm_mobileconfig_path": org_dir.join("mdm.mobileconfig").display().to_string(),
            "created_at": "2026-04-21T09:45:06.351058",
        });
        std::fs::write(
            org_dir.join("org.json"),
            serde_json::to_string_pretty(&json).unwrap(),
        )
        .unwrap();
    }

    fn build_legacy_dir(dir: &Path, name: &str, uuid_str: &str, mdm_url: &str) {
        // Default: the CN name matches the directory / org.json
        // name. Callers that need a longer display name should use
        // `build_legacy_dir_with_cn` directly.
        build_legacy_dir_with_cn(dir, name, name, uuid_str, mdm_url);
    }

    /// Overwrite one string field in a fixture's `org.json`.
    fn set_org_json_field(org_dir: &Path, field: &str, value: &str) {
        let path = org_dir.join("org.json");
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json[field] = serde_json::Value::String(value.to_string());
        std::fs::write(path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    }

    #[test]
    fn legacy_ios_enroll_falls_back_to_org_id_when_cn_has_no_uuid() {
        // This is the real `ios-enroll` shape: `identity.py` mints the
        // cert with `CN=Apple Configurator: <name>` and no UUID, so
        // the only identity on disk is `org.json`'s `org_id`.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Acme Corporation",
            "Acme",
            "11111111-2222-4333-8444-555555555555",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Acme Corporation");
        // Re-mint the cert with a CN that carries no UUID, the way
        // the Python tool does it.
        openssl_ok_status(&[
            "req".as_ref(),
            "-new".as_ref(),
            "-x509".as_ref(),
            "-key".as_ref(),
            org_dir.join("key.pem").as_os_str(),
            "-out".as_ref(),
            org_dir.join("cert.pem").as_os_str(),
            "-days".as_ref(),
            "365".as_ref(),
            "-subj".as_ref(),
            "/CN=Apple Configurator: Acme/O=Acme Corporation/C=US".as_ref(),
        ]);
        openssl_ok_status(&[
            "x509".as_ref(),
            "-in".as_ref(),
            org_dir.join("cert.pem").as_os_str(),
            "-outform".as_ref(),
            "DER".as_ref(),
            "-out".as_ref(),
            org_dir.join("cert.der").as_os_str(),
        ]);
        // Rewrite org.json with the MDM-topic form of the org id, which
        // is what the live store actually contains.
        let org_json = serde_json::json!({
            "name": "Acme Corporation",
            "org_id": "com.apple.mgmt.External.11112222-3333-4444-8555-666677778888",
            "address": "1 Example St, Example, VT 00000",
            "phone": "555-0100",
            "email": "admin@example.com",
            "mdm_url": "https://mdm.example.com/mdm",
            "created_at": "2026-05-01T10:25:36.481054",
        });
        std::fs::write(
            org_dir.join("org.json"),
            serde_json::to_string_pretty(&org_json).unwrap(),
        )
        .unwrap();

        let org = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace)
            .expect("a cert without a CN UUID must still import via org_id");
        assert_eq!(
            org.id,
            Uuid::parse_str("11112222-3333-4444-8555-666677778888").unwrap(),
            "id must come from org.json org_id when the CN carries no UUID"
        );
        // Contact fields survive the import.
        assert_eq!(
            org.address.as_deref(),
            Some("1 Example St, Example, VT 00000")
        );
        assert_eq!(org.phone.as_deref(), Some("555-0100"));
        assert_eq!(org.email.as_deref(), Some("admin@example.com"));
    }

    #[test]
    fn legacy_import_preserves_the_vendor_signed_mdm_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Signed Org",
            "Sgn",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Signed Org");
        let signed = b"0\x82\x01\x00vendor-signed-cms";
        std::fs::write(org_dir.join("mdm.mobileconfig"), signed).unwrap();

        let org = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap();
        assert_eq!(org.mdm_profile_bytes().unwrap(), Some(signed.to_vec()));
        let reloaded = store.get(org.id).unwrap();
        assert_eq!(reloaded.mdm_profile_bytes().unwrap(), Some(signed.to_vec()));
    }

    #[test]
    fn legacy_import_uses_the_recorded_profile_path_when_it_is_not_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Path Org",
            "Path",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Path Org");
        // Inside the org directory: a recorded absolute path that
        // canonicalizes under the source root is still honored.
        let custom_profile = org_dir.join("vendor-profile.cms");
        let signed = b"custom-vendor-signed-cms";
        std::fs::write(&custom_profile, signed).unwrap();
        let mut org_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(org_dir.join("org.json")).unwrap()).unwrap();
        org_json["mdm_mobileconfig_path"] =
            serde_json::Value::String(custom_profile.display().to_string());
        std::fs::write(
            org_dir.join("org.json"),
            serde_json::to_vec_pretty(&org_json).unwrap(),
        )
        .unwrap();

        let org = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap();
        assert_eq!(org.mdm_profile_bytes().unwrap(), Some(signed.to_vec()));
    }

    #[test]
    fn legacy_import_fails_when_the_recorded_profile_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Missing Profile",
            "Miss",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Missing Profile");
        std::fs::remove_file(org_dir.join("mdm.mobileconfig")).unwrap();

        let error = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap_err();
        assert!(matches!(error, OrgError::SourceNotFound(_)), "{error}");
        assert!(store.list().unwrap().is_empty());
    }

    /// An absolute path in `org.json` outside the org directory is a
    /// path escape: reject it before reading or persisting anything.
    #[test]
    #[cfg(unix)]
    fn legacy_import_rejects_an_absolute_profile_path_outside_the_org_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Escape Org",
            "Esc",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Escape Org");
        set_org_json_field(&org_dir, "mdm_mobileconfig_path", "/etc/passwd");

        let error = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap_err();
        assert!(matches!(error, OrgError::Invalid(_)), "{error}");
        assert!(
            error.to_string().contains("mdm_mobileconfig_path"),
            "the error must name the offending field, got: {error}"
        );
        assert!(
            store.list().unwrap().is_empty(),
            "an escaped profile path must not persist an org"
        );
    }

    /// A `../` value in `org.json` is a path escape even when the target
    /// exists and is readable.
    #[test]
    fn legacy_import_rejects_a_parent_dir_profile_path() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Parent Org",
            "Par",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Parent Org");
        std::fs::write(tmp.path().join("outside.mobileconfig"), b"external").unwrap();
        set_org_json_field(&org_dir, "wifi_config_path", "../outside.mobileconfig");

        let error = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap_err();
        assert!(matches!(error, OrgError::Invalid(_)), "{error}");
        assert!(
            error.to_string().contains("wifi_config_path"),
            "the error must name the offending field, got: {error}"
        );
        assert!(store.list().unwrap().is_empty());
    }

    /// A symlink inside the org directory that points outside it must be
    /// rejected after resolution, even though the recorded path itself is
    /// a harmless relative name.
    #[test]
    #[cfg(unix)]
    fn legacy_import_rejects_a_symlink_that_escapes_the_org_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Link Org",
            "Ln",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Link Org");
        let outside = tmp.path().join("secret.mobileconfig");
        std::fs::write(&outside, b"external-secret").unwrap();
        std::os::unix::fs::symlink(&outside, org_dir.join("wifi.mobileconfig")).unwrap();
        set_org_json_field(&org_dir, "wifi_config_path", "wifi.mobileconfig");

        let error = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap_err();
        assert!(matches!(error, OrgError::Invalid(_)), "{error}");
        assert!(
            error.to_string().contains("wifi_config_path"),
            "the error must name the offending field, got: {error}"
        );
        assert!(store.list().unwrap().is_empty());
    }

    /// The default (unrecorded) optional profiles still skip when absent
    /// rather than failing the import.
    #[test]
    fn legacy_import_skips_missing_optional_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "No Profiles",
            "NoP",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("No Profiles");
        std::fs::remove_file(org_dir.join("mdm.mobileconfig")).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(org_dir.join("org.json")).unwrap()).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("mdm_mobileconfig_path");
        std::fs::write(
            org_dir.join("org.json"),
            serde_json::to_vec_pretty(&json).unwrap(),
        )
        .unwrap();

        let org = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap();
        assert_eq!(org.mdm_profile_bytes().unwrap(), None);
        assert!(store.load_wifi(org.id).unwrap().is_none());
    }

    /// A bad path fails only its own org; the rest of the store still
    /// imports.
    #[test]
    fn store_import_reports_an_escaped_profile_path_without_aborting() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir(
            tmp.path(),
            "Acme",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.acme.example.com/mdm",
        );
        build_legacy_dir_with_cn(
            tmp.path(),
            "Escapee",
            "Escp",
            "a2b8d4f1-e3c4-4a90-b6d8-7e2f9c0a3b41",
            "https://mdm.example.com/mdm",
        );
        let escapee = tmp.path().join("Escapee");
        let outside = tmp.path().join("elsewhere.mobileconfig");
        std::fs::write(&outside, b"outside").unwrap();
        set_org_json_field(
            &escapee,
            "mdm_mobileconfig_path",
            &outside.display().to_string(),
        );

        let report = import_legacy_ios_enroll_store(tmp.path(), &store, IfExists::Replace).unwrap();
        let names: Vec<&str> = report.imported.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["Acme"]);
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert_eq!(report.failures[0].dir, escapee);
        assert!(
            report.failures[0].message.contains("mdm_mobileconfig_path"),
            "failure should name the field, got: {}",
            report.failures[0].message
        );
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn legacy_import_preserves_the_managed_wifi_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Wifi Org",
            "Wifi",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Wifi Org");
        let wifi = crate::wifi::build_profile("Wifi Org", "Acme-Corp", "secret", "WPA2").unwrap();
        std::fs::write(org_dir.join("wifi.mobileconfig"), &wifi).unwrap();
        let mut org_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(org_dir.join("org.json")).unwrap()).unwrap();
        // A relative path recorded in org.json must still resolve
        // against the org directory.
        org_json["wifi_config_path"] = serde_json::Value::String("wifi.mobileconfig".into());
        std::fs::write(
            org_dir.join("org.json"),
            serde_json::to_vec_pretty(&org_json).unwrap(),
        )
        .unwrap();

        let org = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap();
        let loaded = store.load_wifi(org.id).unwrap().expect("wifi imported");
        assert_eq!(loaded.ssid.as_deref(), Some("Acme-Corp"));
        assert_eq!(loaded.encryption.as_deref(), Some("WPA2"));
        assert_eq!(loaded.profile_bytes().unwrap(), wifi);
        // The Wi-Fi companion holds the PSK and is written 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.wifi_path_for(org.id))
                .expect("stat the wifi companion")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn legacy_ios_enroll_derives_a_stable_id_when_nothing_is_recorded() {
        // No CN UUID and no `org_id` at all: the id is derived from the
        // certificate, and re-importing must land on the same org
        // instead of creating a duplicate.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir_with_cn(
            tmp.path(),
            "Orphan Org",
            "Orph",
            "11111111-2222-4333-8444-555555555555",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Orphan Org");
        openssl_ok_status(&[
            "req".as_ref(),
            "-new".as_ref(),
            "-x509".as_ref(),
            "-key".as_ref(),
            org_dir.join("key.pem").as_os_str(),
            "-out".as_ref(),
            org_dir.join("cert.pem").as_os_str(),
            "-days".as_ref(),
            "365".as_ref(),
            "-subj".as_ref(),
            "/CN=Orphan Org/O=Orphan/C=US".as_ref(),
        ]);
        openssl_ok_status(&[
            "x509".as_ref(),
            "-in".as_ref(),
            org_dir.join("cert.pem").as_os_str(),
            "-outform".as_ref(),
            "DER".as_ref(),
            "-out".as_ref(),
            org_dir.join("cert.der").as_os_str(),
        ]);
        std::fs::write(
            org_dir.join("org.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "name": "Orphan Org",
                "mdm_url": "https://mdm.example.com/mdm",
            }))
            .unwrap(),
        )
        .unwrap();

        let (first, source) =
            import_legacy_ios_enroll_dir_with_source(&org_dir, &store, IfExists::Replace).unwrap();
        assert_eq!(source, IdentitySource::DerivedFromCertificate);
        assert_eq!(first.id.get_version_num(), 4, "derived id must be v4");
        let second = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap();
        assert_eq!(first.id, second.id, "re-import must be idempotent");
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn uuid_in_org_id_accepts_bare_and_topic_forms() {
        assert_eq!(
            uuid_in_org_id("3B69E9EA-EB66-46C2-938D-11BFE41EAF6D").unwrap(),
            Uuid::parse_str("3b69e9ea-eb66-46c2-938d-11bfe41eaf6d").unwrap()
        );
        assert_eq!(
            uuid_in_org_id("com.apple.mgmt.External.11112222-3333-4444-8555-666677778888").unwrap(),
            Uuid::parse_str("11112222-3333-4444-8555-666677778888").unwrap()
        );
        assert!(uuid_in_org_id("not-an-id").is_none());
    }

    #[test]
    fn store_import_isolates_bad_directories() {
        // A whole store: two adoptable orgs, one directory with no
        // org.json (`NewTestOrg/` in the real store), one with a
        // corrupt certificate. The batch must import the two and
        // report the other two without aborting.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir(
            tmp.path(),
            "Acme",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.acme.example.com/mdm",
        );
        build_legacy_dir(
            tmp.path(),
            "Beta",
            "a2b8d4f1-e3c4-4a90-b6d8-7e2f9c0a3b41",
            "https://mdm.example.com/mdm",
        );
        // No org.json: nothing to name, nothing to enroll against.
        let no_meta = tmp.path().join("NewTestOrg");
        std::fs::create_dir_all(&no_meta).unwrap();
        std::fs::write(no_meta.join("cert.der"), b"\x30\x00").unwrap();
        // org.json but an unparseable cert.
        let bad_cert = tmp.path().join("Broken");
        std::fs::create_dir_all(&bad_cert).unwrap();
        std::fs::write(bad_cert.join("cert.der"), b"not a cert").unwrap();
        std::fs::write(bad_cert.join("key.der"), b"not a key").unwrap();
        std::fs::write(
            bad_cert.join("org.json"),
            r#"{"name":"Broken","mdm_url":"https://mdm.example.com/mdm"}"#,
        )
        .unwrap();

        let report = import_legacy_ios_enroll_store(tmp.path(), &store, IfExists::Replace).unwrap();
        let names: Vec<&str> = report.imported.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["Acme", "Beta"]);
        assert_eq!(report.skipped, vec![no_meta.clone()]);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].dir, bad_cert);
        assert!(
            report.failures[0].message.contains("cert"),
            "failure should name the cert, got: {}",
            report.failures[0].message
        );
        assert_eq!(store.list().unwrap().len(), 2);
    }

    #[test]
    fn a_refused_legacy_import_leaves_the_existing_org_alone() {
        // The single-directory entry point (`--from-ios-enroll <dir>`)
        // gates the same way the batch and native paths do: a refused
        // import must not have replaced the supervision key.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let uuid = "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f";
        let org_dir = tmp.path().join("Acme");
        build_legacy_dir(tmp.path(), "Acme", uuid, "https://mdm.acme.example.com/mdm");
        let first = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace).unwrap();
        let key = first
            .supervision_chain
            .as_ref()
            .expect("imported org has a chain")
            .intermediate_key_path
            .clone();
        let key_before = std::fs::read(&key).unwrap();

        // Re-issue the source identity so a replacement would show up as
        // different key bytes.
        build_legacy_dir(tmp.path(), "Acme", uuid, "https://mdm.acme.example.com/mdm");

        let err = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Refuse)
            .expect_err("an existing org must be refused");

        assert!(
            matches!(err, OrgError::OverwriteRefused(_)),
            "expected OverwriteRefused, got {err:?}"
        );
        assert_eq!(
            std::fs::read(&key).unwrap(),
            key_before,
            "a refused import must not have replaced the supervision key"
        );
    }

    #[test]
    fn two_directories_with_one_identity_import_once() {
        // The audit's P2 #6: two legacy dirs resolving to the same org
        // id reported `count: 2`, landed ONE org, and whichever cert
        // read_dir order put last silently replaced the first. The
        // report must say what the store actually contains.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let uuid = "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f";
        build_legacy_dir_with_cn(
            tmp.path(),
            "Acme",
            "Acme",
            uuid,
            "https://mdm.acme.example.com/mdm",
        );
        // A re-issued cert for the same Apple identity. The CN name has
        // to stay short (RFC 5280 caps it at 64 chars) — that is a
        // fixture constraint, not the thing under test.
        build_legacy_dir_with_cn(
            tmp.path(),
            "Acme Reissued",
            "Acmeb",
            uuid,
            "https://mdm.acme.example.com/mdm",
        );

        let report = import_legacy_ios_enroll_store(tmp.path(), &store, IfExists::Replace).unwrap();

        assert_eq!(
            report.imported.len(),
            1,
            "one identity must land exactly once, got {:?}",
            report
                .imported
                .iter()
                .map(|o| o.name.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(report.failures.len(), 1, "the collision must be reported");
        assert!(
            report.failures[0].message.contains("same org identity"),
            "the failure should name the collision, got: {}",
            report.failures[0].message
        );
    }

    #[test]
    fn import_any_accepts_single_dir_and_store_root() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        build_legacy_dir(
            tmp.path(),
            "Acme",
            "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
            "https://mdm.acme.example.com/mdm",
        );
        // Single org directory.
        let single =
            import_legacy_ios_enroll_any(&tmp.path().join("Acme"), &store, IfExists::Replace)
                .unwrap();
        assert_eq!(single.imported.len(), 1);
        // The parent store root, on a second (empty) store.
        let store2 = OrgStore::new(&tmp.path().join("cfg2"));
        let batch = import_legacy_ios_enroll_any(tmp.path(), &store2, IfExists::Replace).unwrap();
        assert_eq!(batch.imported.len(), 1);
        assert_eq!(batch.imported[0].id, single.imported[0].id);
        // A directory with neither shape gets a pointed error.
        let empty = tmp.path().join("not-a-store");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(matches!(
            import_legacy_ios_enroll_any(&empty, &store, IfExists::Replace),
            Err(OrgError::Invalid(_))
        ));
    }

    #[test]
    fn extract_uuid_from_cn_accepts_apple_format() {
        let cn = "Apple Configurator: Acme Corporation Inc (A1B2C3D4-E5F6-4789-8ABC-DEF012345678)";
        let got = extract_uuid_from_cn(cn).unwrap();
        assert_eq!(got, "a1b2c3d4-e5f6-4789-8abc-def012345678");
    }

    #[test]
    fn extract_uuid_from_cn_rejects_non_uuid() {
        assert!(extract_uuid_from_cn("Some Org Without UUID").is_none());
        assert!(extract_uuid_from_cn("Name (not-a-uuid)").is_none());
        // Right length, wrong positions of `-`.
        assert!(extract_uuid_from_cn("Name (a1b2c3d4.e5f6.4789.8abc.def012345678)").is_none());
    }

    /// A cert CN is untrusted input. 37 *bytes* after `(` whose byte 8 lands
    /// inside a multi-byte character used to panic the byte-indexed slice;
    /// it must simply be "not a UUID".
    #[test]
    fn extract_uuid_from_cn_does_not_panic_on_multibyte_input() {
        let cn = format!("Apple Configurator: Org (1234567€{})", "x".repeat(26));
        assert_eq!(cn.rfind('(').map(|i| cn[i + 1..].len()), Some(37));
        assert!(extract_uuid_from_cn(&cn).is_none());

        // Same shape, but the multi-byte character straddles the second
        // chunk boundary (byte 13), which the old loop sliced at.
        let cn = format!("Org (12345678-ab€{})", "x".repeat(22));
        assert_eq!(cn.rfind('(').map(|i| cn[i + 1..].len()), Some(37));
        assert!(extract_uuid_from_cn(&cn).is_none());
    }

    #[test]
    fn extract_uuid_from_cn_lowercases() {
        let cn = "Org Name (AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE)";
        let got = extract_uuid_from_cn(cn).unwrap();
        assert_eq!(got, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    }

    #[test]
    fn legacy_ios_enroll_happy_path() {
        // End-to-end happy path: build a temp legacy dir with a real
        // cert+key, import it, assert the canonical org shape.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let uuid_str = "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f";
        build_legacy_dir(
            tmp.path(),
            "Acme",
            uuid_str,
            "https://mdm.acme.example.com/mdm",
        );
        let org = import_legacy_ios_enroll_dir(&tmp.path().join("Acme"), &store, IfExists::Replace)
            .expect("import should succeed");
        assert_eq!(
            org.id,
            Uuid::parse_str(uuid_str).unwrap(),
            "org id must come from cert CN, not from org.json org_id"
        );
        assert_eq!(org.name, "Acme");
        assert_eq!(org.mdm_url.as_str(), "https://mdm.acme.example.com/mdm");
        assert!(org.supervision_chain.is_some());
        let chain = org.supervision_chain.as_ref().unwrap();
        // Cert was self-signed: same fingerprint for root + intermediate.
        assert_eq!(
            chain.root_fingerprint_sha256,
            chain.intermediate_fingerprint_sha256
        );
        assert!(chain
            .root_fingerprint_sha256
            .chars()
            .all(|c| c.is_ascii_hexdigit()));
        assert_eq!(chain.root_fingerprint_sha256.len(), 64);
        // Files exist on disk.
        assert!(chain.root_path.is_file());
        assert!(chain.intermediate_path.is_file());
        assert!(chain.intermediate_key_path.is_file());
        // …and the private key is not readable by other local accounts
        // (P0-2: the legacy writer used fs::write and left it 0644).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| {
                std::fs::metadata(p)
                    .expect("stat the supervision artifact")
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(mode(&chain.intermediate_key_path), 0o600);
            assert_eq!(
                mode(chain.intermediate_key_path.parent().expect("chain dir")),
                0o700
            );
        }
        // The PEM bodies match the imported cert+key DER.
        let on_disk_pem = std::fs::read_to_string(&chain.root_path).unwrap();
        let on_disk_der = pem::parse(&on_disk_pem).unwrap();
        assert_eq!(on_disk_der.tag(), "CERTIFICATE");
        assert_eq!(
            fingerprint_sha256(on_disk_der.contents()),
            chain.root_fingerprint_sha256
        );
        let key_pem = std::fs::read_to_string(&chain.intermediate_key_path).unwrap();
        let key_block = pem::parse(&key_pem).unwrap();
        assert_eq!(key_block.tag(), "PRIVATE KEY");
        assert!(!key_block.contents().is_empty());
        // Round-trip via store: list/get returns the same org.
        let reloaded = store.get(org.id).unwrap();
        assert_eq!(reloaded.id, org.id);
        assert_eq!(reloaded.name, org.name);
        assert_eq!(reloaded.mdm_url, org.mdm_url);
    }

    /// The legacy writer emitted PKCS#8, but a `key.der` restored from
    /// elsewhere may be PKCS#1. That used to import "successfully" (the
    /// bytes were merely re-labelled `PRIVATE KEY` in PEM) and only fail
    /// later inside `escalate`; it must be refused at import, before
    /// anything is persisted.
    #[test]
    fn legacy_import_rejects_a_pkcs1_key() {
        let tmp = tempfile::tempdir().unwrap();
        build_legacy_dir_with_cn(
            tmp.path(),
            "Pkcs1 Org",
            "Pkcs1",
            "11112222-3333-4444-8555-666677778888",
            "https://mdm.example.com/mdm",
        );
        let org_dir = tmp.path().join("Pkcs1 Org");
        // Re-encode the fixture's key as traditional PKCS#1 DER.
        openssl_ok_status(&[
            "rsa".as_ref(),
            "-in".as_ref(),
            org_dir.join("key.pem").as_os_str(),
            "-traditional".as_ref(),
            "-outform".as_ref(),
            "DER".as_ref(),
            "-out".as_ref(),
            org_dir.join("key.der").as_os_str(),
        ]);

        let store = OrgStore::new(&tmp.path().join("cfg"));
        let error = import_legacy_ios_enroll_dir(&org_dir, &store, IfExists::Replace)
            .expect_err("a PKCS#1 key must not import");
        assert!(
            error.to_string().contains("PKCS#8"),
            "the error must name the real problem, got: {error}"
        );
        assert!(
            store.list().unwrap().is_empty(),
            "a rejected key must leave nothing in the store"
        );
    }

    #[test]
    fn legacy_ios_enroll_missing_files_errors() {
        // Dir with only cert.der — missing key.der and org.json.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let bad = tmp.path().join("Half");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("cert.der"), b"\x30\x00").unwrap();
        let res = import_legacy_ios_enroll_dir(&bad, &store, IfExists::Replace);
        match res {
            Err(OrgError::Invalid(msg)) => {
                assert!(
                    msg.contains("key.der"),
                    "error should mention missing key.der, got: {msg}"
                );
            }
            other => panic!("expected OrgError::Invalid, got {other:?}"),
        }
    }

    #[test]
    fn legacy_ios_enroll_overwrites_existing() {
        // Re-importing the same legacy dir overwrites the previous
        // canonical org + supervision chain cleanly.
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let uuid_str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        build_legacy_dir(
            tmp.path(),
            "Acme",
            uuid_str,
            "https://mdm.acme.example.com/mdm",
        );

        let first =
            import_legacy_ios_enroll_dir(&tmp.path().join("Acme"), &store, IfExists::Replace)
                .unwrap();
        let second =
            import_legacy_ios_enroll_dir(&tmp.path().join("Acme"), &store, IfExists::Replace)
                .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.name, second.name);
        assert_eq!(first.mdm_url, second.mdm_url);
        assert_eq!(
            first
                .supervision_chain
                .as_ref()
                .unwrap()
                .root_fingerprint_sha256,
            second
                .supervision_chain
                .as_ref()
                .unwrap()
                .root_fingerprint_sha256
        );
        assert_eq!(store.list().unwrap().len(), 1);
    }
}
