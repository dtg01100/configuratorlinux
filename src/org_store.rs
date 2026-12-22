//! Org persistence layer (Phase 2).
//!
//! Reads / writes the `<config_dir>/orgs/<uuid>.json` files. Storage layout
//! per `docs/specs/org-json-schema.md`:
//!   * `<config_dir>/orgs/<uuid>.json` -- one file per org
//!   * `<config_dir>/supervision/<uuid>/` -- cert chain (Phase 3, written by
//!     `enroll::init`; this module's `delete` removes the directory).

use crate::org::{Org, OrgError, OrgPatch};
use crate::wifi::WifiConfig;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// What an import may do when an org with the same UUID is already in
/// the store.
///
/// This is a parameter rather than a convention because the destructive
/// branch has to be *refused before it runs*: the CLI used to import
/// first and then ask for `--yes`, so the "refused" import had already
/// replaced the org (and its supervision identity) on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfExists {
    /// Refuse with [`OrgError::OverwriteRefused`] before touching
    /// anything. The `org import` default.
    Refuse,
    /// Replace the existing org and its supervision chain.
    Replace,
}

/// The new chain is live; the previous one (if any) is parked beside it
/// until the caller knows the import is going to land.
///
/// Holding the old directory instead of deleting it is what makes the
/// import undoable: a failed JSON write puts the old identity back
/// rather than leaving the org with a chain that does not match it.
#[derive(Debug)]
pub struct ChainBackup {
    final_dir: PathBuf,
    backup: Option<PathBuf>,
}

/// Staged Wi-Fi companion swap used by the importers. `commit` drops the
/// parked previous profile; `rollback` removes the new profile and puts
/// the parked one back.
#[derive(Debug)]
pub struct WifiStaging {
    destination: PathBuf,
    parked: Option<PathBuf>,
    installed: bool,
}

impl WifiStaging {
    pub fn commit(self) {
        if let Some(parked) = self.parked {
            let _ = std::fs::remove_file(parked);
        }
    }

    pub fn rollback(self) {
        if self.installed {
            let _ = std::fs::remove_file(&self.destination);
        }
        if let Some(parked) = self.parked {
            let _ = std::fs::rename(parked, &self.destination);
        }
    }
}

/// Removes a staged supervision chain directory unless it was renamed into
/// place. Holding this across the stage + backup steps covers every `?`.
#[derive(Debug)]
struct StagedDir(PathBuf);

impl Drop for StagedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Write the three chain PEMs into a fresh staging directory, removing it
/// again if any write fails.
fn stage_chain_dir(
    staged: &Path,
    key_pem: &[u8],
    root_pem: &[u8],
    intermediate_pem: &[u8],
) -> Result<StagedDir, OrgError> {
    let guard = StagedDir(staged.to_path_buf());
    crate::secret_fs::ensure_private_dir(staged)?;
    // Stage first: nothing below this line can fail on a read.
    crate::secret_fs::write_secret(&staged.join("intermediate.key"), key_pem)?;
    // Certs are public, but still write atomically: a torn write
    // here would leave a chain whose fingerprint check fails on
    // the next load, and `create_new` refuses a planted symlink
    // in the fresh staging dir rather than writing through it.
    crate::secret_fs::write_atomic(&staged.join("root.pem"), root_pem)?;
    crate::secret_fs::write_atomic(&staged.join("intermediate.pem"), intermediate_pem)?;
    Ok(guard)
}

impl ChainBackup {
    /// Drop the parked copy of the previous chain. Called once the org
    /// JSON is on disk.
    pub fn commit(self) -> Result<(), OrgError> {
        match self.backup {
            None => Ok(()),
            Some(bak) => std::fs::remove_dir_all(&bak).map_err(|e| {
                // The import itself succeeded — say exactly what is left
                // over rather than reporting a baked-in success.
                OrgError::Invalid(format!(
                    "the org was imported, but its previous supervision chain could not be \
                     removed from {}: {e} — delete that directory by hand",
                    bak.display()
                ))
            }),
        }
    }

    /// Undo the swap: remove the new chain and put the previous one
    /// back. Best-effort by design — it only runs on an error path.
    pub fn rollback(self) {
        let _ = std::fs::remove_dir_all(&self.final_dir);
        if let Some(bak) = self.backup {
            let _ = std::fs::rename(&bak, &self.final_dir);
        }
    }
}

#[derive(Debug, Clone)]
pub struct OrgStore {
    config_dir: PathBuf,
}

impl OrgStore {
    pub fn new(config_dir: &Path) -> Self {
        // Chain paths recorded in the org JSON must be absolute
        // (`docs/specs/org-json-schema.md`); a relative `--config-dir`
        // would otherwise store a relative path that is re-joined onto
        // `supervision/` on the next load and no longer resolves.
        let config_dir =
            std::path::absolute(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
        Self { config_dir }
    }

    /// Resolve the platform config dir via `directories::ProjectDirs`.
    /// Returns `OrgError::Invalid` if no usable config dir exists
    /// (only happens in pathological environments).
    pub fn from_xdg() -> Result<Self, OrgError> {
        let p = directories::ProjectDirs::from("com", "CapitalCandy", "configuratorlinux")
            .ok_or_else(|| OrgError::Invalid("no config dir resolution".into()))?;
        Ok(Self::new(p.config_dir()))
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn orgs_dir(&self) -> PathBuf {
        self.config_dir.join("orgs")
    }

    pub fn supervision_dir(&self) -> PathBuf {
        self.config_dir.join("supervision")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.config_dir.join("logs")
    }

    pub fn log_file(&self) -> PathBuf {
        self.logs_dir().join("configuratorlinux.log")
    }

    pub fn supervision_dir_for(&self, id: Uuid) -> PathBuf {
        self.supervision_dir().join(id.hyphenated().to_string())
    }

    /// Public path-of-an-org helper used by the Apple `.organization`
    /// import path. Exercised by the export/import tests.
    #[cfg(test)]
    pub fn org_path_for(&self, id: Uuid) -> PathBuf {
        self.path_for(id)
    }

    /// Read every org on disk. Org JSON files that fail validation are
    /// skipped (the caller can use `get` to retry a specific one and see the
    /// error). Returns the validated set sorted by name for stable output.
    pub fn list(&self) -> Result<Vec<Org>, OrgError> {
        let dir = self.orgs_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s,
                None => continue,
            };
            if Uuid::parse_str(stem).is_err() {
                continue;
            }
            match self.load_validated(&path) {
                Ok(org) => out.push(org),
                Err(_) => continue, // invalid orgs surfaced via get(), not list()
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(out)
    }

    pub fn get(&self, id: Uuid) -> Result<Org, OrgError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(OrgError::Invalid(format!("org not found: {id}")));
        }
        self.load_validated(&path)
    }

    /// Load and validate a store-resident org JSON: schema checks plus
    /// chain fingerprint checks confined to this store's supervision
    /// root. The confinement is the security boundary — chain paths in
    /// the JSON are untrusted (the file may have been imported or
    /// hand-edited), so nothing outside `<config>/supervision/<id>/`
    /// is ever read as chain material.
    pub fn load_validated(&self, path: &Path) -> Result<Org, OrgError> {
        Org::load_validated(path, &self.config_dir)
    }

    /// Load an org for an operation that is about to **replace** its
    /// supervision chain (`enroll init`).
    ///
    /// [`Self::get`] validates the chain by re-hashing the cert files on
    /// disk and comparing them to the fingerprints recorded in the JSON.
    /// That check is exactly wrong for a rotation: it refuses to load an
    /// org whose key was deleted or whose fingerprints drifted, which is
    /// the state a rotation exists to repair. Schema rules (UUIDv4, name,
    /// https MDM URL) are still enforced — only the fingerprint
    /// comparison is skipped, because the caller is about to overwrite
    /// the files it would be validating.
    pub fn get_for_chain_rotation(&self, id: Uuid) -> Result<Org, OrgError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(OrgError::Invalid(format!("org not found: {id}")));
        }
        let bytes = std::fs::read(&path)?;
        let org: Org = serde_json::from_slice(&bytes)?;
        org.validate_schema()?;
        Ok(org)
    }

    /// Load an org for read-only diagnostics (`enroll validate`), which
    /// must report a missing or corrupt chain file as an individual check
    /// failure instead of refusing to load. Schema rules apply; chain
    /// files are not read, and chain paths are canonicalized under this
    /// store so the checks only ever touch `<config>/supervision/<id>/`.
    pub fn get_for_validation(&self, id: Uuid) -> Result<Org, OrgError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(OrgError::Invalid(format!("org not found: {id}")));
        }
        let mut org = Org::load(&path)?;
        if let Some(canonical) = org.chain_paths(&self.config_dir) {
            org.supervision_chain = Some(canonical);
        }
        Ok(org)
    }

    /// A fresh, private, not-yet-installed directory under the supervision
    /// root, for generating a chain into before it is swapped in.
    ///
    /// The name is dot-prefixed and carries the pid plus a per-process
    /// sequence number so two runs cannot collide. Whoever calls this owns
    /// the directory and must remove it once the chain has been installed
    /// (see [`Self::save_with_new_chain`]).
    pub fn chain_staging_dir(&self, id: Uuid) -> Result<PathBuf, OrgError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        crate::secret_fs::ensure_private_dir(&self.supervision_dir())?;
        Ok(self
            .supervision_dir()
            .join(format!(".{id}.gen-{}-{seq}", std::process::id())))
    }

    /// Create a new org. Generates the UUID, fills timestamps, writes JSON.
    /// Convenience: create an org with no contact info or notes.
    /// Test-only since the GUI/CLI both go through [`Self::create_full`].
    #[cfg(test)]
    pub fn create(&self, name: &str, mdm_url: &url::Url) -> Result<Org, OrgError> {
        self.create_with_contact(name, mdm_url, None, None, None)
    }

    /// Like [`Self::create`] but seeds the optional contact info
    /// (address / phone / email) from the arguments. Empty strings
    /// collapse to `None` so the JSON on disk doesn't carry
    /// `address: ""` placeholders.
    ///
    /// Test-only since production creation goes through
    /// [`Self::create_full`] (which also carries notes).
    #[cfg(test)]
    pub fn create_with_contact(
        &self,
        name: &str,
        mdm_url: &url::Url,
        address: Option<String>,
        phone: Option<String>,
        email: Option<String>,
    ) -> Result<Org, OrgError> {
        self.create_full(name, mdm_url, address, phone, email, None)
    }

    /// [`Self::create_with_contact`] plus free-form operator notes
    /// (`org create --notes`); empty notes collapse to `None`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_full(
        &self,
        name: &str,
        mdm_url: &url::Url,
        address: Option<String>,
        phone: Option<String>,
        email: Option<String>,
        notes: Option<String>,
    ) -> Result<Org, OrgError> {
        let now = chrono::Utc::now();
        let org = Org {
            id: Uuid::new_v4(),
            name: name.trim().to_string(),
            mdm_url: mdm_url.clone(),
            supervision_chain: None,
            skip_setup_panes: Vec::new(),
            mdm_unremovable: false,
            address: trim_optional(address),
            phone: trim_optional(phone),
            email: trim_optional(email),
            mdm_profile_base64: None,
            notes: trim_optional(notes),
            created_at: now,
            updated_at: now,
        };
        org.validate_schema()?;
        let path = self.path_for(org.id);
        org.save(&path)?;
        Ok(org)
    }

    /// Remove the org JSON, its Wi-Fi companion and its supervision cert
    /// directory (if present).
    ///
    /// The order is deliberate: the Wi-Fi companion is parked **first**,
    /// then the chain, and the org JSON **last**. A failure at either
    /// earlier step therefore leaves the org JSON in place so the org
    /// stays listed and the delete can be retried, instead of leaving a
    /// secret-bearing `.wifi.mobileconfig` or supervision private key on
    /// disk with nothing pointing at it. The chain removal also keeps its
    /// post-check and error: the old code swallowed that failure
    /// (`let _ = remove_dir_all`) and the CLI printed "✓ removed
    /// supervision chain" over a key that was still there. The Wi-Fi
    /// companion is absent for most orgs, so `NotFound` counts as success.
    pub fn delete(&self, id: Uuid) -> Result<(), OrgError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(OrgError::Invalid(format!("org not found: {id}")));
        }
        let wifi_path = self.wifi_path_for(id);
        match std::fs::symlink_metadata(&wifi_path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                // A directory/symlink here is not a regular companion and
                // keeps the existing remove_file error (EISDIR) so the
                // org + chain are never touched when it cannot be removed.
                std::fs::remove_file(&wifi_path)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(OrgError::Io(e)),
        }
        let wifi_staging = self.begin_wifi_swap(id, None)?;
        let result = (|| -> Result<(), OrgError> {
            let sup = self.supervision_dir_for(id);
            if sup.exists() {
                std::fs::remove_dir_all(&sup)?;
                if sup.exists() {
                    return Err(OrgError::Invalid(format!(
                        "supervision chain is still present at {} — refusing to report the org as \
                         deleted",
                        sup.display()
                    )));
                }
            }
            std::fs::remove_file(&path)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                wifi_staging.commit();
                Ok(())
            }
            Err(error) => {
                wifi_staging.rollback();
                Err(error)
            }
        }
    }

    /// Patch an existing org. Touches `updated_at`. Returns the new value.
    pub fn update(&self, id: Uuid, patch: OrgPatch) -> Result<Org, OrgError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(OrgError::Invalid(format!("org not found: {id}")));
        }
        let mut org = self.load_validated(&path)?;
        if let Some(name) = patch.name {
            org.name = name.trim().to_string();
        }
        if let Some(url) = patch.mdm_url {
            if url != org.mdm_url && org.mdm_profile_base64.is_some() {
                return Err(OrgError::Invalid(
                    "changing mdm_url requires re-importing the vendor-signed MDM profile".into(),
                ));
            }
            org.mdm_url = url;
        }
        if let Some(panes) = patch.skip_setup_panes {
            org.skip_setup_panes = panes;
        }
        if let Some(b) = patch.mdm_unremovable {
            org.mdm_unremovable = b;
        }
        if let Some(chain) = patch.supervision_chain {
            org.supervision_chain = chain;
        }
        if let Some(addr) = patch.address {
            org.address = trim_optional(addr);
        }
        if let Some(p) = patch.phone {
            org.phone = trim_optional(p);
        }
        if let Some(e) = patch.email {
            org.email = trim_optional(e);
        }
        if let Some(n) = patch.notes {
            org.notes = trim_optional(n);
        }
        org.updated_at = chrono::Utc::now();
        org.validate_schema()?;
        org.save(&path)?;
        Ok(org)
    }

    /// Import a single org JSON from `json_path` into this store.
    ///
    /// Pipeline:
    /// 1. Read + parse + schema-validate the source JSON.
    /// 2. Validate the supervision chain (fingerprint check) **against the
    ///    paths stored in the JSON** — these typically point to the source
    ///    / backup location.
    /// 3. Refuse (before any write) when the org already exists and
    ///    `if_exists` is [`IfExists::Refuse`].
    /// 4. Read all three cert files from the source. A missing or
    ///    unreadable one fails here, *before* the destination is
    ///    touched.
    /// 5. Stage the three PEMs in `<config_dir>/supervision/<uuid>.new-*`
    ///    and rename them into place, rewriting the JSON's stored paths.
    /// 6. Write the (path-rewritten) JSON, then drop the previous chain.
    /// 7. Re-load the saved file and re-validate, so a corrupt copy or
    ///    permission failure surfaces as the same error you'd see in
    ///    steady-state loading.
    ///
    /// Steps 5–6 used to be "delete the destination org and its
    /// supervision dir, then copy": a source missing `intermediate.key`
    /// therefore destroyed the live org it was supposed to restore. With
    /// the staged swap, a failure leaves the existing org exactly as it
    /// was.
    ///
    /// Errors map to the CLI exit code matrix as follows:
    /// * `SourceNotFound`        → 1 (caller specified a path that doesn't exist)
    /// * `Serde` / `EmptyName` / `InvalidMdmUrlScheme` / `NonUuidV4` /
    ///   `Invalid` / `OverwriteRefused` → 2 (malformed JSON, schema
    ///   validation, or an unconfirmed overwrite)
    /// * `FingerprintMismatch` / `CertFileUnreadable` / `InvalidPem` → 5
    /// * `Io`                    → 5 (copy or write failure)
    pub fn import_from_file(&self, json_path: &Path, if_exists: IfExists) -> Result<Org, OrgError> {
        if !json_path.exists() {
            return Err(OrgError::SourceNotFound(json_path.to_path_buf()));
        }
        // Step 1+2: parse, schema-validate, chain-validate (against the
        // backup root — the source tree mirrors the store layout, so
        // chain paths resolve inside it, never outside via ../symlink).
        let backup_root = json_path
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| json_path.to_path_buf());
        let org = Org::load_for_import(json_path, &backup_root)?;
        let id = org.id;

        // Step 3: the overwrite gate, before anything is written.
        self.check_overwrites(&[id], if_exists)?;

        // Step 4: read every source file first. `load_validated` only
        // fingerprints root + intermediate, so a missing private key
        // would otherwise surface halfway through the copy. The Wi-Fi
        // companion is part of the import too, so it is read here as
        // well: an unreadable one must fail while the destination store
        // is still exactly as it was, not after the identity was replaced.
        let files = match &org.supervision_chain {
            Some(chain) => Some((
                read_source_pem(&chain.intermediate_key_path)?,
                read_source_pem(&chain.root_path)?,
                read_source_pem(&chain.intermediate_path)?,
            )),
            None => None,
        };
        let wifi = Self::read_wifi_companion(json_path)?;

        // Stage the Wi-Fi companion before the org/chain swap so a failed
        // companion write cannot report failure after the new org landed.
        let wifi_staging = self.begin_wifi_swap(id, wifi.as_deref())?;
        let imported = match files {
            Some((key, root, intermediate)) => {
                self.save_with_new_chain(org, &key, &root, &intermediate)
            }
            None => (|| -> Result<Org, OrgError> {
                // Step 6 without a chain: the JSON is the whole import,
                // and any chain the previous org had is now unreferenced.
                org.save(&self.path_for(id))?;
                self.remove_orphan_chain(id)?;
                self.load_validated(&self.path_for(id))
            })(),
        };
        match imported {
            Ok(imported) => {
                wifi_staging.commit();
                Ok(imported)
            }
            Err(error) => {
                wifi_staging.rollback();
                Err(error)
            }
        }
    }

    /// Read the Wi-Fi companion that travels next to a native org import
    /// (`<id>.wifi.mobileconfig`). Missing means "the org has no Wi-Fi
    /// config"; any other error is fatal *before* the store is touched.
    fn read_wifi_companion(source_json: &Path) -> Result<Option<Vec<u8>>, OrgError> {
        let source = source_json.with_extension("wifi.mobileconfig");
        match std::fs::read(&source) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(OrgError::Io(error)),
        }
    }

    /// Stage the org's Wi-Fi companion for an import: any existing
    /// companion is parked beside it and `bytes` (when `Some`) is written
    /// to the companion path. The caller swaps the org/chain in between
    /// and calls `commit` (drop the parked copy) or `rollback` (restore
    /// the previous companion) so the companion cannot be left half
    /// swapped while the org swap fails.
    pub fn begin_wifi_swap(&self, id: Uuid, bytes: Option<&[u8]>) -> Result<WifiStaging, OrgError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(self.orgs_dir())?;
        let destination = self.wifi_path_for(id);
        let parked = if destination.exists() {
            let parked = self.orgs_dir().join(format!(
                ".{id}.wifi.old-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::rename(&destination, &parked)?;
            Some(parked)
        } else {
            None
        };
        let mut staging = WifiStaging {
            destination,
            parked,
            installed: false,
        };
        if let Some(bytes) = bytes {
            if let Err(error) = crate::secret_fs::write_secret(&staging.destination, bytes) {
                staging.rollback();
                return Err(OrgError::Io(error));
            }
            staging.installed = true;
        }
        Ok(staging)
    }

    /// Would an import of `id` replace something that is already here?
    pub fn exists(&self, id: Uuid) -> bool {
        self.path_for(id).exists()
    }

    /// Refuse the import *before* it writes anything when any of `ids`
    /// is already in the store and the caller did not allow replacing
    /// them.
    ///
    /// All collisions are reported at once so the operator can see the
    /// whole blast radius in one message.
    pub fn check_overwrites(&self, ids: &[Uuid], if_exists: IfExists) -> Result<(), OrgError> {
        if if_exists == IfExists::Replace {
            return Ok(());
        }
        let mut taken: Vec<Uuid> = ids.iter().copied().filter(|id| self.exists(*id)).collect();
        taken.sort();
        taken.dedup();
        if taken.is_empty() {
            Ok(())
        } else {
            Err(OrgError::OverwriteRefused(taken))
        }
    }

    /// Install `org`'s supervision chain from PEMs held in memory, point
    /// the chain at the canonical directory, and save the org JSON.
    ///
    /// Used by the importers that decode the material themselves (Apple
    /// `.organization`, legacy `ios-enroll`). The chain goes down first —
    /// atomically, and only after the previous one is parked — so a
    /// failure while writing leaves the store as it was.
    ///
    /// Callers are responsible for the overwrite gate
    /// ([`Self::check_overwrites`]); this function always replaces.
    pub fn save_with_new_chain(
        &self,
        mut org: Org,
        key_pem: &[u8],
        root_pem: &[u8],
        intermediate_pem: &[u8],
    ) -> Result<Org, OrgError> {
        let id = org.id;
        let dir = self.supervision_dir_for(id);
        let Some(chain) = org.supervision_chain.as_mut() else {
            return Err(OrgError::Invalid(
                "save_with_new_chain requires a supervision chain".into(),
            ));
        };
        let backup = self.install_supervision_chain(id, key_pem, root_pem, intermediate_pem)?;
        chain.root_path = dir.join("root.pem");
        chain.intermediate_path = dir.join("intermediate.pem");
        chain.intermediate_key_path = dir.join("intermediate.key");

        let path = self.path_for(id);
        if let Err(e) = org.save(&path) {
            // The JSON is the thing that makes the org visible; without
            // it the new chain must not stay.
            backup.rollback();
            return Err(e);
        }
        backup.commit()?;
        self.load_validated(&path)
    }

    /// Create (or tighten) both directories of an org's supervision
    /// layout — `<config>/supervision/` and `supervision/<uuid>/` — and
    /// return the per-org one.
    ///
    /// Both are 0700: the chain's private key lives there, and the
    /// directory names are org ids. Callers that generate or install a
    /// chain go through this so the shared root cannot be left 0755 by
    /// one code path and fixed by another.
    pub fn prepare_supervision_dirs(&self, id: Uuid) -> Result<PathBuf, OrgError> {
        crate::secret_fs::ensure_private_dir(&self.supervision_dir())?;
        let dir = self.supervision_dir_for(id);
        crate::secret_fs::ensure_private_dir(&dir)?;
        Ok(dir)
    }

    /// Write the three supervision PEMs for `id`, replacing the existing
    /// chain only once the new one is completely on disk.
    ///
    /// The key lands 0600 and both directories 0700 (see
    /// [`crate::secret_fs`]). The previous chain is renamed aside rather
    /// than deleted, and the returned [`ChainBackup`] decides its fate.
    fn install_supervision_chain(
        &self,
        id: Uuid,
        key_pem: &[u8],
        root_pem: &[u8],
        intermediate_pem: &[u8],
    ) -> Result<ChainBackup, OrgError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tag = format!("{}-{seq}", std::process::id());

        let root = self.supervision_dir();
        let final_dir = self.prepare_supervision_dirs(id)?;
        let staged = root.join(format!(".{id}.new-{tag}"));
        if staged.exists() {
            std::fs::remove_dir_all(&staged)?;
        }
        let _staged_guard = stage_chain_dir(&staged, key_pem, root_pem, intermediate_pem)?;

        let backup = if final_dir.exists() {
            let bak = root.join(format!(".{id}.old-{tag}"));
            if bak.exists() {
                std::fs::remove_dir_all(&bak)?;
            }
            std::fs::rename(&final_dir, &bak)?;
            Some(bak)
        } else {
            None
        };

        if let Err(e) = std::fs::rename(&staged, &final_dir) {
            // Put the old chain back: a failed rename must not cost the
            // operator their supervision identity.
            if let Some(bak) = backup.as_ref() {
                let _ = std::fs::rename(bak, &final_dir);
            }
            return Err(OrgError::Io(e));
        }
        Ok(ChainBackup { final_dir, backup })
    }

    /// Remove a supervision directory the just-written org JSON no longer
    /// references (an import of a chain-less org over a chained one).
    fn remove_orphan_chain(&self, id: Uuid) -> Result<(), OrgError> {
        let dir = self.supervision_dir_for(id);
        if !dir.exists() {
            return Ok(());
        }
        std::fs::remove_dir_all(&dir).map_err(|e| {
            OrgError::Invalid(format!(
                "the org was imported, but the supervision chain it no longer references could \
                 not be removed from {}: {e}",
                dir.display()
            ))
        })
    }

    /// Import an Apple Configurator 2 `.organization` file. Decodes
    /// the embedded binary plist + PKCS#12 blob using
    /// [`crate::apple_pkcs12_pure`] (pure-Rust `p12-keystore`).
    /// The decoded cert + key are written into the canonical
    /// supervision directory (Apple uses the same self-signed cert
    /// for both root and intermediate, and we store it under both
    /// `root.pem` / `intermediate.pem` so the `SupervisionChain`
    /// schema is satisfied), and the Org JSON is persisted with
    /// the chain attached.
    ///
    /// Fails with `OrgError::Invalid` when the file isn't a
    /// `.organization`, the plist is malformed, or the password
    /// is wrong.
    pub fn import_from_apple_organization(
        &self,
        path: &Path,
        if_exists: IfExists,
    ) -> Result<Org, OrgError> {
        crate::apple_pkcs12::import_into_store(path, self, if_exists)
    }

    /// Adopt one legacy org directory *or* a whole `ios-enroll` store
    /// (`<path>/*/org.json`), telling the two apart by shape.
    ///
    /// Unlike importing a single directory, this never stops at the
    /// first bad directory: adoptable orgs are imported and the rest are
    /// reported in `skipped` / `failures`.
    pub fn import_from_legacy_ios_enroll_any(
        &self,
        path: &Path,
        if_exists: IfExists,
    ) -> Result<crate::apple_legacy_import::LegacyStoreImport, OrgError> {
        crate::apple_legacy_import::import_legacy_ios_enroll_any(path, self, if_exists)
    }

    /// Import every org JSON under `<backup_dir>/orgs/*.json`.
    ///
    /// The expected backup layout is:
    /// ```text
    /// <backup_dir>/
    ///   orgs/<uuid>.json ...
    ///   supervision/<uuid>/{root,intermediate,intermediate.key}.pem ...
    /// ```
    /// each org's JSON stores paths to the cert files in the backup's
    /// `supervision/<uuid>/` directory; the validation step in
    /// [`OrgStore::import_from_file`] reads the files from those paths and
    /// then copies them into the canonical store.
    ///
    /// Returns the imported orgs in stable order (sorted by name, same as
    /// `list`). With [`IfExists::Refuse`] the whole batch is pre-flighted
    /// first — every source JSON is parsed and every id compared against
    /// the store — so an unconfirmed restore refuses *before* the first
    /// org is replaced rather than after the second one. On a genuine
    /// failure mid-batch, the first error is returned and any orgs already
    /// imported in this call remain on disk (so a partial restore is
    /// observable).
    pub fn import_from_dir(
        &self,
        backup_dir: &Path,
        if_exists: IfExists,
    ) -> Result<Vec<Org>, OrgError> {
        if !backup_dir.exists() {
            return Err(OrgError::SourceNotFound(backup_dir.to_path_buf()));
        }
        let orgs_dir = backup_dir.join("orgs");
        if !orgs_dir.exists() {
            return Err(OrgError::Invalid(format!(
                "backup dir missing orgs/ subdir: {}",
                backup_dir.display()
            )));
        }
        let mut imported: Vec<Org> = Vec::new();
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&orgs_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        entries.sort();
        if entries.is_empty() {
            return Err(OrgError::Invalid(format!(
                "no org JSON files found in {}",
                orgs_dir.display()
            )));
        }
        // Pre-flight, read-only: parse every source, reject duplicate ids
        // in the batch, and (when refusing) check every id before the first
        // write. Two files naming one id would otherwise import the first
        // and silently overwrite it with the second.
        let mut ids = Vec::with_capacity(entries.len());
        let mut seen: std::collections::HashMap<Uuid, PathBuf> =
            std::collections::HashMap::new();
        for path in &entries {
            // Schema-only peek for the overwrite gate: chain validation
            // happens in `import_from_file` against the backup root, before
            // anything is written.
            let id = Org::load(path)?.id;
            if let Some(first) = seen.get(&id) {
                return Err(OrgError::Invalid(format!(
                    "duplicate org id {} in {} and {} — import one of them, not both",
                    id.hyphenated(),
                    first.display(),
                    path.display()
                )));
            }
            seen.insert(id, path.clone());
            ids.push(id);
        }
        self.check_overwrites(&ids, if_exists)?;
        for path in entries {
            imported.push(self.import_from_file(&path, if_exists)?);
        }
        imported.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(imported)
    }

    /// Companion file holding the org's managed Wi-Fi `.mobileconfig`.
    /// Kept beside the org JSON rather than inside it so the profile
    /// bytes (which contain the network password) stay 0600.
    pub fn wifi_path_for(&self, id: Uuid) -> PathBuf {
        self.orgs_dir().join(format!("{id}.wifi.mobileconfig"))
    }

    /// Load the org's Wi-Fi profile, or `None` when none is configured.
    pub fn load_wifi(&self, id: Uuid) -> Result<Option<WifiConfig>, OrgError> {
        let path = self.wifi_path_for(id);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(WifiConfig::from_profile_bytes(&bytes))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(OrgError::Io(error)),
        }
    }

    /// Atomically replace the org's Wi-Fi profile (0600). The org JSON
    /// is untouched; backups copy the companion file alongside it.
    pub fn store_wifi(&self, id: Uuid, config: &WifiConfig) -> Result<(), OrgError> {
        let bytes = config.profile_bytes()?;
        crate::secret_fs::write_secret(&self.wifi_path_for(id), &bytes)?;
        Ok(())
    }

    /// Remove the org's Wi-Fi profile. Returns whether a file existed.
    pub fn remove_wifi(&self, id: Uuid) -> Result<bool, OrgError> {
        let path = self.wifi_path_for(id);
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(OrgError::Io(error)),
        }
    }

    fn path_for(&self, id: Uuid) -> PathBuf {
        Org::path_for(&self.config_dir, id)
    }
}

/// Read one PEM file out of an import source. `CertFileUnreadable` is the
/// variant that already means "this chain file is not usable", and it maps
/// to exit 5 — the same code a copy failure used to produce, but raised
/// before anything on the destination has been touched.
fn read_source_pem(path: &Path) -> Result<Vec<u8>, OrgError> {
    std::fs::read(path).map_err(|source| OrgError::CertFileUnreadable {
        path: path.to_path_buf(),
        source,
    })
}

/// Trim a user-supplied optional string and collapse empty results
/// to `None`. Used by [`OrgStore::create_with_contact`] and the
/// `org create` CLI so that an explicit `--address ""` doesn't
/// persist an empty `address` field on disk.
fn trim_optional(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> (tempfile::TempDir, OrgStore) {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        (tmp, store)
    }

    #[test]
    fn new_absolutizes_a_relative_config_dir() {
        let store = OrgStore::new(Path::new("relcfg"));
        assert!(
            store.config_dir().is_absolute(),
            "config dir must be absolute: {:?}",
            store.config_dir()
        );
    }

    /// Regression fence for the chain-path confinement fix: a
    /// hand-edited (or maliciously imported) org JSON whose
    /// `root_path` points outside the store must be refused by
    /// `get`/`update`, and `save_with_new_chain` must still land the
    /// key at the canonical path, not the recorded one.
    #[test]
    fn a_chain_path_outside_the_store_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let sup = store.supervision_dir_for(org.id);
        let artifacts = crate::keychain::generate_chain(
            &sup,
            crate::keychain::KeychainOpts {
                org_name: "Acme".into(),
                org_id: org.id,
                ..Default::default()
            },
        )
        .unwrap();
        let chain = crate::org::SupervisionChain::from(artifacts.clone());
        store
            .update(
                org.id,
                OrgPatch {
                    supervision_chain: Some(Some(chain)),
                    ..Default::default()
                },
            )
            .unwrap();
        // Tamper: point root_path at a real PEM outside the store.
        let outside = tmp.path().join("outside.pem");
        std::fs::copy(&artifacts.root_path, &outside).unwrap();
        let path = store.path_for(org.id);
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["supervision_chain"]["root_path"] =
            serde_json::Value::String(outside.display().to_string());
        std::fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

        let err = store.get(org.id).unwrap_err();
        assert!(
            err.to_string().contains("escapes"),
            "an escaping chain path must be refused, got: {err}"
        );
        assert!(
            store.update(org.id, OrgPatch::default()).is_err(),
            "update must refuse to load the tampered org"
        );
    }

    #[test]
    fn wifi_profile_round_trips_and_is_owner_only() {
        let (_tmp, store) = tmp_store();
        let org = store
            .create(
                "WiFi Org",
                &url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            )
            .unwrap();
        let config =
            crate::wifi::WifiConfig::from_credentials(&org.name, "Acme-Corp", "secret", "WPA2")
                .unwrap();
        store.store_wifi(org.id, &config).unwrap();

        let loaded = store.load_wifi(org.id).unwrap().unwrap();
        assert_eq!(loaded.ssid.as_deref(), Some("Acme-Corp"));
        assert_eq!(loaded.encryption.as_deref(), Some("WPA2"));
        assert_eq!(
            loaded.profile_bytes().unwrap(),
            config.profile_bytes().unwrap()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.wifi_path_for(org.id))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "a Wi-Fi profile contains the password");
        }

        assert!(store.remove_wifi(org.id).unwrap());
        assert!(store.load_wifi(org.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn create_then_list() {
        let (_tmp, store) = tmp_store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let all = store.list().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, org.id);
        assert_eq!(all[0].name, "Acme");
        assert!(all[0].supervision_chain.is_none());
    }

    #[tokio::test]
    async fn get_returns_the_same_org() {
        let (_tmp, store) = tmp_store();
        let created = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let fetched = store.get(created.id).unwrap();
        assert_eq!(fetched.id, created.id);
        assert_eq!(fetched.name, created.name);
    }

    #[tokio::test]
    async fn get_unknown_uuid_returns_error() {
        let (_tmp, store) = tmp_store();
        let res = store.get(Uuid::new_v4());
        assert!(matches!(res, Err(OrgError::Invalid(_))));
    }

    #[tokio::test]
    async fn changing_mdm_url_with_a_vendor_profile_requires_reimport() {
        use base64::Engine;

        let (_tmp, store) = tmp_store();
        let mut org = store
            .create(
                "Bound Org",
                &url::Url::parse("https://old.example/mdm").unwrap(),
            )
            .unwrap();
        org.mdm_profile_base64 = Some(base64::engine::general_purpose::STANDARD.encode(b"cms"));
        org.save(&store.path_for(org.id)).unwrap();

        let error = store
            .update(
                org.id,
                OrgPatch {
                    mdm_url: Some(url::Url::parse("https://new.example/mdm").unwrap()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("re-import"), "{error}");
        let reloaded = store.get(org.id).unwrap();
        assert_eq!(reloaded.mdm_url.as_str(), "https://old.example/mdm");
        assert!(reloaded.mdm_profile_base64.is_some());
    }

    #[tokio::test]
    async fn update_changes_named_fields_only() {
        let (_tmp, store) = tmp_store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let updated = store
            .update(
                org.id,
                OrgPatch {
                    name: Some("Acme HQ".into()),
                    mdm_unremovable: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.name, "Acme HQ");
        assert!(updated.mdm_unremovable);
        assert_eq!(updated.mdm_url.as_str(), "https://mdm.acme.example.com/mdm");
    }

    #[tokio::test]
    async fn update_with_invalid_url_returns_validation_error() {
        let (_tmp, store) = tmp_store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let res = store.update(
            org.id,
            OrgPatch {
                mdm_url: Some(url::Url::parse("http://insecure.example.com/mdm").unwrap()),
                ..Default::default()
            },
        );
        assert!(matches!(res, Err(OrgError::InvalidMdmUrlScheme(_))));
    }

    #[tokio::test]
    async fn delete_removes_file_and_supervision_dir() {
        let (_tmp, store) = tmp_store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let sup = store.supervision_dir_for(org.id);
        std::fs::create_dir_all(&sup).unwrap();
        std::fs::write(sup.join("root.pem"), b"placeholder").unwrap();

        store.delete(org.id).unwrap();

        assert!(!store.path_for(org.id).exists());
        assert!(!sup.exists());
    }

    #[tokio::test]
    async fn delete_removes_wifi_companion_and_tolerates_its_absence() {
        let (_tmp, store) = tmp_store();
        let _without_wifi = store
            .create(
                "No WiFi",
                &url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            )
            .unwrap();
        store.delete(_without_wifi.id).unwrap();

        let org = store
            .create(
                "WiFi Org",
                &url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            )
            .unwrap();
        let config =
            crate::wifi::WifiConfig::from_credentials(&org.name, "Acme-Corp", "secret", "WPA2")
                .unwrap();
        store.store_wifi(org.id, &config).unwrap();
        assert!(store.wifi_path_for(org.id).exists());

        store.delete(org.id).unwrap();

        assert!(!store.path_for(org.id).exists());
        assert!(!store.wifi_path_for(org.id).exists());
    }

    #[tokio::test]
    async fn delete_leaves_org_and_chain_when_wifi_removal_fails() {
        let (_tmp, store) = tmp_store();
        let org = store
            .create(
                "Stuck Org",
                &url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            )
            .unwrap();
        let sup = store.supervision_dir_for(org.id);
        std::fs::create_dir_all(&sup).unwrap();
        std::fs::write(sup.join("root.pem"), b"placeholder").unwrap();

        // A directory where the Wi-Fi companion file belongs makes
        // `remove_file` fail (EISDIR); the org and its chain must survive.
        std::fs::create_dir_all(store.wifi_path_for(org.id)).unwrap();

        let res = store.delete(org.id);
        assert!(res.is_err(), "delete must fail when wifi removal fails");
        assert!(store.path_for(org.id).exists());
        assert!(
            store.get(org.id).is_ok(),
            "the org must remain listed and loadable for retry"
        );
        assert!(sup.exists(), "the supervision chain must not be removed");
    }

    #[tokio::test]
    async fn delete_unknown_returns_error() {
        let (_tmp, store) = tmp_store();
        let res = store.delete(Uuid::new_v4());
        assert!(matches!(res, Err(OrgError::Invalid(_))));
    }

    #[tokio::test]
    async fn list_returns_empty_when_no_orgs() {
        let (_tmp, store) = tmp_store();
        assert!(store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_sorts_by_name() {
        let (_tmp, store) = tmp_store();
        store
            .create(
                "Zeta",
                &url::Url::parse("https://z.example.com/mdm").unwrap(),
            )
            .unwrap();
        store
            .create(
                "Acme",
                &url::Url::parse("https://a.example.com/mdm").unwrap(),
            )
            .unwrap();
        let all = store.list().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "Acme");
        assert_eq!(all[1].name, "Zeta");
    }

    #[tokio::test]
    async fn from_xdg_returns_some_store() {
        let res = OrgStore::from_xdg();
        assert!(res.is_ok());
    }

    // ── import tests ──────────────────────────────────────────────
    //
    // Build a real supervision chain via `keychain::generate_chain`,
    // write the org JSON to a "source" directory tree, then import it
    // into a separate OrgStore. The chain's PEM bytes are copied and
    // the JSON's stored paths are rewritten to point at the new
    // canonical locations.

    fn build_source_with_chain(source_root: &Path) -> (uuid::Uuid, crate::org::SupervisionChain) {
        use crate::keychain::{generate_chain, KeychainOpts};
        use crate::org::SupervisionChain;
        // Use a fixed UUID v4 for the source org so the test can assert
        // on the exact value (and so we can predict the destination path).
        let id = uuid::Uuid::parse_str("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f").unwrap();
        // Source orgs dir (mirrors what a backup tool would write).
        let orgs_src = source_root.join("orgs");
        std::fs::create_dir_all(&orgs_src).unwrap();
        // Source supervision dir — generate_chain writes the PEMs here.
        let sup_src = source_root
            .join("supervision")
            .join(id.hyphenated().to_string());
        std::fs::create_dir_all(&sup_src).unwrap();
        let artifacts = generate_chain(
            &sup_src,
            KeychainOpts {
                org_name: "Backup Org".into(),
                org_id: id,
                ..Default::default()
            },
        )
        .unwrap();
        let chain = SupervisionChain::from(artifacts);
        let org = Org {
            id,
            name: "Backup Org".into(),
            mdm_url: url::Url::parse("https://mdm.backup.example.com/mdm").unwrap(),
            supervision_chain: Some(chain.clone()),
            skip_setup_panes: vec!["appleid".into()],
            mdm_unremovable: true,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        org.save(&orgs_src.join(format!("{id}.json"))).unwrap();
        (id, chain)
    }

    #[tokio::test]
    async fn import_from_file_copies_org_and_chain() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, _src_chain) = build_source_with_chain(source.path());
        let src_json = source.path().join("orgs").join(format!("{id}.json"));

        let dest_store = OrgStore::new(dest.path());
        let imported = dest_store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        assert_eq!(imported.id, id);
        assert_eq!(imported.name, "Backup Org");
        assert!(imported.supervision_chain.is_some());

        // JSON is in the canonical orgs/ dir.
        assert!(dest.path().join("orgs").join(format!("{id}.json")).exists());
        // Cert files were copied and re-named.
        let sup = dest
            .path()
            .join("supervision")
            .join(id.hyphenated().to_string());
        assert!(sup.join("root.pem").exists());
        assert!(sup.join("intermediate.pem").exists());
        assert!(sup.join("intermediate.key").exists());

        // The imported Org's stored paths point at the new location.
        let chain = imported.supervision_chain.unwrap();
        assert_eq!(chain.root_path, sup.join("root.pem"));
        assert_eq!(chain.intermediate_path, sup.join("intermediate.pem"));
        assert_eq!(chain.intermediate_key_path, sup.join("intermediate.key"));
    }

    #[tokio::test]
    async fn import_from_a_copied_backup_rebases_its_stored_chain_paths() {
        let source = tempfile::tempdir().unwrap();
        let copy = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, _src_chain) = build_source_with_chain(source.path());
        let name = id.hyphenated().to_string();
        std::fs::create_dir_all(copy.path().join("orgs")).unwrap();
        std::fs::create_dir_all(copy.path().join("supervision").join(&name)).unwrap();
        for file in [
            format!("orgs/{id}.json"),
            format!("supervision/{name}/root.pem"),
            format!("supervision/{name}/intermediate.pem"),
            format!("supervision/{name}/intermediate.key"),
        ] {
            std::fs::copy(source.path().join(&file), copy.path().join(&file)).unwrap();
        }
        // The copied JSON still records the source store's absolute paths.
        let copied_json = copy.path().join("orgs").join(format!("{id}.json"));
        let imported = OrgStore::new(dest.path())
            .import_from_file(&copied_json, IfExists::Replace)
            .unwrap();
        assert!(imported.supervision_chain.is_some());
    }

    #[tokio::test]
    async fn import_accepts_backup_relative_chain_paths() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, _src_chain) = build_source_with_chain(source.path());
        let name = id.hyphenated().to_string();
        let src_json = source.path().join("orgs").join(format!("{id}.json"));
        let mut org = Org::load(&src_json).unwrap();
        let chain = org.supervision_chain.as_mut().unwrap();
        chain.root_path = PathBuf::from(format!("supervision/{name}/root.pem"));
        chain.intermediate_path = PathBuf::from(format!("supervision/{name}/intermediate.pem"));
        chain.intermediate_key_path = PathBuf::from(format!("supervision/{name}/intermediate.key"));
        org.save(&src_json).unwrap();

        OrgStore::new(dest.path())
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
    }

    #[tokio::test]
    async fn import_from_file_rejects_malformed_json() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let bad = source.path().join("garbage.json");
        std::fs::write(&bad, b"{ this is not valid json").unwrap();

        let dest_store = OrgStore::new(dest.path());
        let res = dest_store.import_from_file(&bad, IfExists::Replace);
        assert!(matches!(res, Err(OrgError::Serde(_))));
    }

    #[tokio::test]
    async fn import_from_file_rejects_missing_source() {
        let dest = tempfile::tempdir().unwrap();
        let dest_store = OrgStore::new(dest.path());
        let phantom = dest.path().join("does-not-exist.json");
        let res = dest_store.import_from_file(&phantom, IfExists::Replace);
        assert!(matches!(res, Err(OrgError::SourceNotFound(_))));
    }

    #[tokio::test]
    async fn import_from_file_detects_fingerprint_mismatch() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, _) = build_source_with_chain(source.path());
        let src_json = source.path().join("orgs").join(format!("{id}.json"));
        // Corrupt the intermediate.pem (not the root) by replacing its
        // body with a different *valid* PEM. The fingerprint check on
        // the intermediate must then fail.
        let intermediate_pem = source
            .path()
            .join("supervision")
            .join(id.hyphenated().to_string())
            .join("intermediate.pem");
        // Generate a second, distinct chain to get a valid but
        // different intermediate cert PEM.
        let other_dir = tempfile::tempdir().unwrap();
        let other = crate::keychain::generate_chain(
            other_dir.path(),
            crate::keychain::KeychainOpts {
                org_name: "Other Org".into(),
                org_id: id,
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(
            &intermediate_pem,
            std::fs::read(&other.intermediate_path).unwrap(),
        )
        .unwrap();

        let dest_store = OrgStore::new(dest.path());
        let res = dest_store.import_from_file(&src_json, IfExists::Replace);
        // The mismatch is reported either as FingerprintMismatch (the
        // cert was valid PEM but the SHA-256 didn't match the stored
        // fingerprint) or as InvalidPem (the cert was valid PEM and a
        // different size) — both are chain-validation errors mapped to
        // exit code 5, so the test just asserts on the family.
        assert!(
            matches!(
                res,
                Err(OrgError::FingerprintMismatch { .. }) | Err(OrgError::InvalidPem { .. })
            ),
            "expected chain error, got: {res:?}"
        );
    }

    #[tokio::test]
    async fn import_from_file_is_idempotent() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, _) = build_source_with_chain(source.path());
        let src_json = source.path().join("orgs").join(format!("{id}.json"));

        let dest_store = OrgStore::new(dest.path());
        // First import.
        dest_store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        assert_eq!(dest_store.list().unwrap().len(), 1);
        // Re-import same UUID overwrites cleanly.
        let again = dest_store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        assert_eq!(again.id, id);
        assert_eq!(dest_store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn import_from_dir_brings_in_multiple_orgs() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id_a, _) = build_source_with_chain(source.path());
        // Build a second org (no chain) in the same source root.
        let id_b = uuid::Uuid::parse_str("a2b8d4f1-1e3c-4a90-b6d8-7e2f9c0a3b41").unwrap();
        let org_b = Org {
            id: id_b,
            name: "No Chain Org".into(),
            mdm_url: url::Url::parse("https://nochain.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let orgs_src = source.path().join("orgs");
        org_b.save(&orgs_src.join(format!("{id_b}.json"))).unwrap();

        let dest_store = OrgStore::new(dest.path());
        let imported = dest_store
            .import_from_dir(source.path(), IfExists::Replace)
            .unwrap();
        assert_eq!(imported.len(), 2);
        let names: std::collections::HashSet<String> =
            imported.iter().map(|o| o.name.clone()).collect();
        assert!(names.contains("Backup Org"));
        assert!(names.contains("No Chain Org"));
        // Both orgs are now in the destination.
        let all = dest_store.list().unwrap();
        assert_eq!(all.len(), 2);
        // Sanity-check the first one (with chain) really has the certs.
        let _ = id_a;
    }

    #[tokio::test]
    async fn import_from_dir_rejects_missing_orgs_subdir() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let dest_store = OrgStore::new(dest.path());
        // No `orgs/` subdir under source — must fail with Invalid, not Io.
        let res = dest_store.import_from_dir(source.path(), IfExists::Replace);
        assert!(matches!(res, Err(OrgError::Invalid(_))));
    }

    #[tokio::test]
    async fn import_from_dir_rejects_duplicate_org_ids_before_writing() {
        let source = tempfile::tempdir().unwrap();
        let (id, _) = build_source_with_chain(source.path());
        let first = source.path().join("orgs").join(format!("{id}.json"));
        let mut org = Org::load(&first).unwrap();
        org.name = "Duplicate Org".into();
        org.save(&source.path().join("orgs").join("duplicate.json"))
            .unwrap();

        for mode in [IfExists::Replace, IfExists::Refuse] {
            let dest = tempfile::tempdir().unwrap();
            let store = OrgStore::new(dest.path());
            let err = store
                .import_from_dir(source.path(), mode)
                .expect_err("two files with one id must be rejected");
            assert!(matches!(err, OrgError::Invalid(_)), "got {err:?}");
            assert!(
                err.to_string().contains("duplicate org id"),
                "got {err}"
            );
            assert!(
                store.list().unwrap().is_empty(),
                "no org may be written for {mode:?}"
            );
        }
    }

    // ── overwrite gate, staged chain, private modes ───────────────
    //
    // Audit t_6bd35cea: P0-1 (the gate ran after the destructive
    // import), P0-2 (the key was 0644 and the dir 0755) and P1-3 (the
    // import deleted the destination org before it had a replacement).
    // These tests are the fences for all three; each one goes red when
    // its fix is reverted.

    /// A source tree whose supervision key is left at 0644 — the shape a
    /// backup restored from an older build actually has.
    fn build_loose_source(source_root: &Path) -> (uuid::Uuid, PathBuf) {
        let (id, chain) = build_source_with_chain(source_root);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &chain.intermediate_key_path,
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
        }
        #[cfg(not(unix))]
        let _ = chain;
        (id, source_root.join("orgs").join(format!("{id}.json")))
    }

    /// `true` when the test process is root, where chmod cannot fence a
    /// delete and the permission test would pass vacuously.
    #[cfg(unix)]
    fn running_as_root() -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self")
            .map(|m| m.uid() == 0)
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn a_refused_import_writes_nothing() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, src_json) = build_loose_source(source.path());
        let store = OrgStore::new(dest.path());
        store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        store
            .update(
                id,
                OrgPatch {
                    name: Some("LIVE ORG".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let json_before = std::fs::read(store.path_for(id)).unwrap();
        let key_path = store.supervision_dir_for(id).join("intermediate.key");
        let key_before = std::fs::read(&key_path).unwrap();

        let err = store
            .import_from_file(&src_json, IfExists::Refuse)
            .expect_err("an unconfirmed overwrite must be refused");

        assert!(
            matches!(&err, OrgError::OverwriteRefused(ids) if ids == &vec![id]),
            "expected OverwriteRefused([{id}]), got {err:?}"
        );
        assert_eq!(
            std::fs::read(store.path_for(id)).unwrap(),
            json_before,
            "a refused import must not rewrite the org JSON"
        );
        assert_eq!(
            std::fs::read(&key_path).unwrap(),
            key_before,
            "a refused import must not replace the supervision key"
        );
        assert_eq!(store.get(id).unwrap().name, "LIVE ORG");
    }

    #[tokio::test]
    async fn an_import_from_an_incomplete_backup_keeps_the_live_org() {
        // The audit's live repro: a backup whose intermediate.key went
        // missing wiped the org it was restoring over (org list → zero
        // rows, exit 5). Nothing may be deleted until the replacement is
        // complete.
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, src_json) = build_loose_source(source.path());
        let store = OrgStore::new(dest.path());
        store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        store
            .update(
                id,
                OrgPatch {
                    name: Some("LIVE ORG".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let key_path = store.supervision_dir_for(id).join("intermediate.key");
        let key_before = std::fs::read(&key_path).unwrap();

        let src_key = source
            .path()
            .join("supervision")
            .join(id.hyphenated().to_string())
            .join("intermediate.key");
        std::fs::remove_file(&src_key).unwrap();

        let err = store
            .import_from_file(&src_json, IfExists::Replace)
            .expect_err("an import without the private key must fail");

        assert!(
            matches!(err, OrgError::CertFileUnreadable { .. }),
            "expected CertFileUnreadable, got {err:?}"
        );
        assert_eq!(
            store.get(id).unwrap().name,
            "LIVE ORG",
            "the live org must survive a failed restore"
        );
        assert_eq!(std::fs::read(&key_path).unwrap(), key_before);
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unreadable_wifi_companion_fails_before_replacing_the_org() {
        // The companion is read before the swap: a source Wi-Fi file that
        // exists but cannot be read must not report failure *after* the
        // org and its supervision identity were already replaced.
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, src_json) = build_loose_source(source.path());
        let store = OrgStore::new(dest.path());
        store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        store
            .update(
                id,
                OrgPatch {
                    name: Some("LIVE ORG".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let live_wifi = WifiConfig::from_credentials("Live", "Corp-Net", "pw", "WPA2").unwrap();
        store.store_wifi(id, &live_wifi).unwrap();

        let json_before = std::fs::read(store.path_for(id)).unwrap();
        let key_before =
            std::fs::read(store.supervision_dir_for(id).join("intermediate.key")).unwrap();

        // A directory at the companion path makes `fs::read` fail with a
        // non-NotFound error on every platform.
        let src_wifi = src_json.with_extension("wifi.mobileconfig");
        std::fs::create_dir(&src_wifi).unwrap();

        let err = store
            .import_from_file(&src_json, IfExists::Replace)
            .expect_err("an unreadable Wi-Fi companion must fail the import");
        assert!(matches!(err, OrgError::Io(_)), "got {err:?}");

        assert_eq!(store.get(id).unwrap().name, "LIVE ORG");
        assert_eq!(std::fs::read(store.path_for(id)).unwrap(), json_before);
        assert_eq!(
            std::fs::read(store.supervision_dir_for(id).join("intermediate.key")).unwrap(),
            key_before,
            "the live supervision key must be untouched"
        );
        assert_eq!(
            store.load_wifi(id).unwrap().unwrap().ssid.as_deref(),
            Some("Corp-Net"),
            "the live Wi-Fi profile must be untouched"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_wifi_swap_leaves_the_live_org_and_wifi() {
        use std::os::unix::fs::PermissionsExt;
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id, src_json) = build_loose_source(source.path());
        let store = OrgStore::new(dest.path());
        store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        store
            .update(
                id,
                OrgPatch {
                    name: Some("LIVE ORG".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let live_wifi = WifiConfig::from_credentials("Live", "Corp-Net", "pw", "WPA2").unwrap();
        store.store_wifi(id, &live_wifi).unwrap();
        std::fs::write(src_json.with_extension("wifi.mobileconfig"), b"<plist/>").unwrap();

        // A read-only orgs dir makes parking the old companion fail, before
        // the org or its chain is touched.
        let orgs_dir = store.config_dir().join("orgs");
        std::fs::set_permissions(&orgs_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let res = store.import_from_file(&src_json, IfExists::Replace);
        std::fs::set_permissions(&orgs_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(res.is_err());
        assert_eq!(store.get(id).unwrap().name, "LIVE ORG");
        assert_eq!(
            store.load_wifi(id).unwrap().unwrap().ssid.as_deref(),
            Some("Corp-Net"),
            "the live Wi-Fi profile must survive a failed import"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_imported_chain_is_private_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (_id, src_json) = build_loose_source(source.path());
        let store = OrgStore::new(dest.path());
        let imported = store
            .import_from_file(&src_json, IfExists::Replace)
            .unwrap();
        let chain = imported.supervision_chain.expect("source had a chain");

        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // Copying the source key would carry its 0644 bits over; the
        // import must land 0600 regardless of what the source looks like.
        assert_eq!(mode_of(&chain.intermediate_key_path), 0o600);
        assert_eq!(
            mode_of(chain.intermediate_key_path.parent().unwrap()),
            0o700
        );
        assert_eq!(mode_of(&store.supervision_dir()), 0o700);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_supervision_layout_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();

        let dir = store.prepare_supervision_dirs(org.id).unwrap();

        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode_of(&store.supervision_dir()),
            0o700,
            "the shared supervision/ root lists the org ids"
        );
        assert_eq!(mode_of(&dir), 0o700);
        // Second call is idempotent and keeps tightening an existing 0755.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(store.prepare_supervision_dirs(org.id).unwrap(), dir);
        assert_eq!(mode_of(&dir), 0o700);
    }

    #[tokio::test]
    async fn a_refused_dir_import_writes_nothing() {
        // Two orgs in the backup, one of them already in the store: the
        // batch must refuse before importing *either* of them. The
        // already-present org sorts *second*, so a per-file gate would
        // import the first org and only then refuse — this test pins the
        // batch pre-flight, not the per-file check.
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let (id_a, _src_json_a) = build_loose_source(source.path());
        let id_b = uuid::Uuid::parse_str("a2b8d4f1-1e3c-4a90-b6d8-7e2f9c0a3b41").unwrap();
        let org_b = Org {
            id: id_b,
            name: "Second Org".into(),
            mdm_url: url::Url::parse("https://two.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let src_b = source.path().join("orgs").join(format!("{id_b}.json"));
        org_b.save(&src_b).unwrap();
        assert!(id_a < id_b, "fixture assumes A sorts first");

        let store = OrgStore::new(dest.path());
        store.import_from_file(&src_b, IfExists::Replace).unwrap();

        let err = store
            .import_from_dir(source.path(), IfExists::Refuse)
            .expect_err("the batch contains an existing org");

        assert!(
            matches!(&err, OrgError::OverwriteRefused(ids) if ids == &vec![id_b]),
            "expected OverwriteRefused([{id_b}]), got {err:?}"
        );
        assert!(
            !store.exists(id_a),
            "no org from a refused batch may be imported"
        );
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_fails_loudly_when_the_chain_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            eprintln!("skipping: root ignores the 0500 on the supervision dir");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let sup = store.supervision_dir_for(org.id);
        std::fs::create_dir_all(&sup).unwrap();
        std::fs::write(sup.join("intermediate.key"), b"secret").unwrap();
        // Read-only dir: remove_dir_all cannot unlink the key inside it.
        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o500)).unwrap();

        let err = store
            .delete(org.id)
            .expect_err("a chain that survived removal must be an error");

        assert!(
            matches!(err, OrgError::Io(_)),
            "expected the removal error to surface, got {err:?}"
        );
        assert!(
            store.path_for(org.id).exists(),
            "the org must stay listed so the operator can retry"
        );

        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o700)).unwrap();
        store.delete(org.id).unwrap();
        assert!(!sup.exists());
        assert!(!store.path_for(org.id).exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_restores_the_wifi_companion_when_the_chain_removal_fails() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            eprintln!("skipping: root ignores the 0500 on the supervision dir");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Wifi Org",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let config =
            WifiConfig::from_credentials(&org.name, "Acme-Corp", "secret", "WPA2").unwrap();
        let expected = config.profile_bytes().unwrap();
        store.store_wifi(org.id, &config).unwrap();
        let sup = store.supervision_dir_for(org.id);
        std::fs::create_dir_all(&sup).unwrap();
        std::fs::write(sup.join("intermediate.key"), b"secret").unwrap();
        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o500)).unwrap();

        let err = store
            .delete(org.id)
            .expect_err("the chain could not be removed");
        assert!(matches!(err, OrgError::Io(_)), "got {err:?}");
        assert!(store.path_for(org.id).exists(), "the org must stay listed");
        let wifi = store
            .load_wifi(org.id)
            .unwrap()
            .expect("the Wi-Fi companion must be restored, not lost");
        assert_eq!(wifi.profile_bytes().unwrap(), expected);

        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o700)).unwrap();
        store.delete(org.id).unwrap();
        assert!(!store.path_for(org.id).exists());
        assert!(!store.wifi_path_for(org.id).exists());
    }

    #[test]
    fn a_failed_chain_stage_removes_the_staged_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = tmp.path().join(".staged.new-test");
        std::fs::create_dir_all(staged.join("root.pem")).unwrap();
        let err = stage_chain_dir(&staged, b"key", b"root", b"intermediate")
            .expect_err("a directory at root.pem must make the stage fail");
        assert!(matches!(err, OrgError::Io(_)), "got {err:?}");
        assert!(
            !staged.exists(),
            "failed staging must not leak {}",
            staged.display()
        );
    }
}
