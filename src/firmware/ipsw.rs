//! Opening an IPSW and choosing the right build identity for a device.
//!
//! An IPSW is a zip whose `BuildManifest.plist` holds an array of
//! `BuildIdentities` — one per (board, chip, restore-behavior) combination
//! an iOS release was cut for. Restoring is therefore a three-way match:
//! the identity must match the device's board *and* chip *and* the
//! requested behavior. A restore silently picks the wrong one and the
//! device refuses it mid-restore, long after the operator committed.
//!
//! Everything here is offline: it reads the archive and answers questions
//! about it. No device contact. See [`crate::firmware::preflight`] for the
//! checks that do need a device.

use std::path::{Path, PathBuf};

use async_zip::base::read::seek::ZipFileReader;
use idevice::restore::ipsw::Ipsw;
use idevice::tss::select_build_identity;
use tokio::io::BufReader;

/// What the operator asked the restore to do.
///
/// The name matters: it is the value matched against a build identity's
/// `Info.RestoreBehavior`, so it has to match Apple's spelling exactly.
/// It is also the single most consequential word in the whole feature —
/// `Erase` destroys the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreBehavior {
    /// Keep user data. Requires the stashbag dance on Secure-in-
    /// Data-Protection devices.
    Update,
    /// Wipe the device. Supervision is orphaned and the device must be
    /// re-enrolled.
    Erase,
}

impl RestoreBehavior {
    /// The string Apple's manifests use in `Info.RestoreBehavior`.
    pub fn as_str(self) -> &'static str {
        match self {
            RestoreBehavior::Update => "Update",
            RestoreBehavior::Erase => "Erase",
        }
    }

    /// Whether this behavior destroys the device's contents. The UI
    /// gates its confirmation flow on this rather than on the variant,
    /// so adding a behavior can't accidentally skip the warning.
    pub fn is_destructive(self) -> bool {
        matches!(self, RestoreBehavior::Erase)
    }
}

impl std::fmt::Display for RestoreBehavior {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The firmware components a restore reads out of the IPSW, in the order
/// iBoot expects them during preflight.
///
/// `OS` is the filesystem image — the multi-gigabyte one that decides how
/// much work-dir space the operator actually needs.
pub const REQUIRED_COMPONENTS: &[&str] = &[
    "iBEC",
    "OS",
    "RestoreRamDisk",
    "RestoreDeviceTree",
    "RestoreKernelCache",
];

/// A fault while reading an IPSW.
#[derive(Debug, thiserror::Error)]
pub enum IpswError {
    #[error("cannot open {path}: {source}")]
    Open {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("no IPSW at {0}")]
    NotFound(String),
    #[error("this IPSW has no build identity for board {board:#x} / chip {chip:#x} ({behavior})")]
    NoMatchingIdentity {
        board: u64,
        chip: u64,
        behavior: RestoreBehavior,
    },
    #[error("build identity is missing the {0} component")]
    MissingComponent(String),
    /// The `idevice` restore library rejected something — a malformed
    /// manifest, a component that isn't in the archive, a read error.
    #[error("ipsw error: {0}")]
    Idevice(#[from] idevice::IdeviceError),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// An opened IPSW, plus what we learned from its manifest.
///
/// Holds an open `tokio::fs::File` behind the `Ipsw` reader, so it is
/// `Send` and can move to a background task — but it is *not* `Sync`, so
/// one restore owns one of these.
pub struct FirmwareImage {
    #[cfg(any(target_os = "linux", test))]
    ipsw: Ipsw<BufReader<tokio::fs::File>>,
    path: PathBuf,
    build_manifest: plist::Dictionary,
    archive_entries: std::collections::HashSet<String>,
}

impl std::fmt::Debug for FirmwareImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The manifest can be megabytes; don't dump it into a log line.
        f.debug_struct("FirmwareImage")
            .field("path", &self.path)
            .field("identities", &self.identity_count())
            .finish_non_exhaustive()
    }
}

impl FirmwareImage {
    /// Open a zipped `.ipsw` and read its `BuildManifest.plist`.
    ///
    /// Only a zip archive is accepted: the reader is a zip cursor over the
    /// file, so a directory of already-extracted contents (what an operator
    /// who unzipped once for `idevicerestore` will have on disk) fails as an
    /// archive error rather than being opened.
    pub async fn open(path: &Path) -> Result<Self, IpswError> {
        if !path.exists() {
            return Err(IpswError::NotFound(path.display().to_string()));
        }
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|source| IpswError::Open {
                path: path.display().to_string(),
                source,
            })?;
        let mut ipsw = Ipsw::new(BufReader::new(file)).await?;
        let build_manifest = ipsw.build_manifest().await?;
        let entries_file = tokio::fs::File::open(path)
            .await
            .map_err(|source| IpswError::Open {
                path: path.display().to_string(),
                source,
            })?;
        let zip = ZipFileReader::with_tokio(BufReader::new(entries_file))
            .await
            .map_err(|e| IpswError::Io(std::io::Error::other(format!("IPSW entry table: {e}"))))?;
        let archive_entries = zip
            .file()
            .entries()
            .iter()
            .filter_map(|e| e.filename().as_str().ok().map(str::to_string))
            .collect();
        Ok(Self {
            #[cfg(any(target_os = "linux", test))]
            ipsw,
            path: path.to_path_buf(),
            build_manifest,
            archive_entries,
        })
    }

    /// How many build identities the manifest advertises. More than one
    /// is normal — a single IPSW is cut for dozens of device variants.
    pub fn identity_count(&self) -> usize {
        self.build_manifest
            .get("BuildIdentities")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    }

    /// Pick the build identity for a board/chip pair and behavior.
    pub fn select_identity(
        &self,
        board_id: u64,
        chip_id: u64,
        behavior: RestoreBehavior,
    ) -> Result<plist::Dictionary, IpswError> {
        select_build_identity(
            &self.build_manifest,
            board_id,
            chip_id,
            Some(behavior.as_str()),
        )
        .cloned()
        .map_err(|_| IpswError::NoMatchingIdentity {
            board: board_id,
            chip: chip_id,
            behavior,
        })
    }

    /// Resolve a component's path inside the archive.
    pub fn component_path(
        &self,
        build_identity: &plist::Dictionary,
        component: &str,
    ) -> Result<String, IpswError> {
        idevice::restore::ipsw::component_path(build_identity, component)
            .map_err(|_| IpswError::MissingComponent(component.to_string()))
    }

    /// Which of [`REQUIRED_COMPONENTS`] the identity resolves *and* the
    /// archive actually contains. A manifest path with no matching zip
    /// entry is missing: the restore would fail after the device is in
    /// recovery.
    pub fn component_report(
        &self,
        build_identity: &plist::Dictionary,
    ) -> Vec<(String, Option<String>)> {
        REQUIRED_COMPONENTS
            .iter()
            .map(|c| {
                let path = self
                    .component_path(build_identity, c)
                    .ok()
                    .filter(|p| self.archive_entries.contains(p));
                ((*c).to_string(), path)
            })
            .collect()
    }

    /// Read one component's bytes — used for personalization (stitching a
    /// TSS ticket into an IMG4 image) before upload.
    #[cfg(any(target_os = "linux", test))]
    pub async fn read_component(
        &mut self,
        build_identity: &plist::Dictionary,
        component: &str,
    ) -> Result<Vec<u8>, IpswError> {
        Ok(self.ipsw.read_component(build_identity, component).await?)
    }

    /// Borrow the inner reader, for handing to `run_restore`'s
    /// `ComponentSource`.
    #[cfg(target_os = "linux")]
    pub(crate) fn reader(&mut self) -> &mut Ipsw<BufReader<tokio::fs::File>> {
        &mut self.ipsw
    }

    /// Read a component and stitch the TSS ticket into it.
    ///
    /// This is what the boot phase uploads: the fourcc retagging for the
    /// `Restore*` components, and the `IM4R` restore properties some
    /// components need (`<Component>-TBM` `ucon`/`ucer`, and the `snid`/
    /// `anid` nonce slot for `SEP`/`LLB` on devices that use nonce slots).
    #[cfg(any(target_os = "linux", test))]
    pub async fn read_personalized(
        &mut self,
        build_identity: &plist::Dictionary,
        component: &str,
        ticket: &[u8],
        tss_response: &plist::Dictionary,
    ) -> Result<Vec<u8>, IpswError> {
        let raw = self.read_component(build_identity, component).await?;
        let properties = restore_properties(build_identity, tss_response, component);
        idevice::restore::img4::stitch_component(
            &raw,
            ticket,
            idevice::restore::img4::restore_fourcc_override(component),
            &properties,
        )
        .map_err(IpswError::Idevice)
    }
}

/// The `IM4R` restore properties for one component.
///
/// Mirrors `idevicerestore`'s `img4_stitch_component`: the nonce-slot
/// integer comes first (`snid` for `SEP`/`SepStage1`, `anid` for `LLB`),
/// then the `ucon`/`ucer` blobs from a `<Component>-TBM` entry in the TSS
/// response. Most components need neither, in which case this is empty and
/// the stitched container has no `IM4R` element at all.
#[cfg(any(target_os = "linux", test))]
pub fn restore_properties(
    build_identity: &plist::Dictionary,
    tss_response: &plist::Dictionary,
    component: &str,
) -> Vec<idevice::restore::img4::RestoreProperty> {
    use idevice::restore::img4::RestoreProperty;

    let info = build_identity.get("Info").and_then(|v| v.as_dictionary());
    let requires_nonce_slot = info
        .and_then(|i| i.get("RequiresNonceSlot"))
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);

    let mut properties = Vec::new();

    if requires_nonce_slot {
        let slot = match component {
            "SEP" | "SepStage1" => {
                Some((*b"snid", nonce_slot_id(info, "SepNonceSlotID").unwrap_or(2)))
            }
            "LLB" => Some((*b"anid", nonce_slot_id(info, "ApNonceSlotID").unwrap_or(0))),
            _ => None,
        };
        if let Some((fourcc, value)) = slot {
            properties.push(RestoreProperty::Integer { fourcc, value });
        }
    }

    let tbm_key = format!("{component}-TBM");
    if let Some(tbm) = tss_response
        .get(tbm_key.as_str())
        .and_then(|v| v.as_dictionary())
    {
        for (key, fourcc) in [("ucon", *b"ucon"), ("ucer", *b"ucer")] {
            if let Some(data) = tbm.get(key).and_then(|v| v.as_data()) {
                properties.push(RestoreProperty::OctetString {
                    fourcc,
                    value: data.to_vec(),
                });
            }
        }
    }

    properties
}

#[cfg(any(target_os = "linux", test))]
fn nonce_slot_id(info: Option<&plist::Dictionary>, key: &str) -> Option<u64> {
    info.and_then(|i| i.get(key))
        .and_then(|v| v.as_unsigned_integer())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware::testzip::ZipBuilder;

    /// The components the fixture gives every identity by default.
    ///
    /// `iBEC` is in here because it is the component the boot phase uploads
    /// first; an identity without it cannot reach `restored`.
    const TEST_COMPONENTS: &[(&str, &str)] = &[
        ("iBEC", "iBEC.img4"),
        ("OS", "cryptexd/filestore/0123456789abcdef.dmg"),
        ("RestoreRamDisk", "ramdisk.release"),
        ("RestoreDeviceTree", "DeviceTree.release"),
        ("RestoreKernelCache", "kernelcache.release"),
    ];

    /// Build a minimal but structurally valid zipped IPSW.
    ///
    /// Mirrors a real `BuildManifest.plist` closely enough to exercise
    /// identity selection: `BuildIdentities` is an **array** of dicts
    /// (a dictionary here — the shape some manifests use — makes every
    /// lookup fail), each carrying `ApBoardID` / `ApChipID` and an
    /// `Info.RestoreBehavior`.
    fn write_test_ipsw(path: &Path, board_id: u64, chip_id: u64, behaviors: &[&str]) {
        let payloads: Vec<(&str, &[u8])> = TEST_COMPONENTS
            .iter()
            .map(|(_, p)| (*p, b"x".as_slice()))
            .collect();
        write_test_ipsw_with(
            path,
            board_id,
            chip_id,
            behaviors,
            TEST_COMPONENTS,
            &payloads,
        );
    }

    /// The fixture builder with the component list (and optional payloads)
    /// under the caller's control, so a test can omit a required component or
    /// put real bytes behind a manifest path.
    fn write_test_ipsw_with(
        path: &Path,
        board_id: u64,
        chip_id: u64,
        behaviors: &[&str],
        components: &[(&str, &str)],
        payloads: &[(&str, &[u8])],
    ) {
        let identity = |behavior: &str| -> plist::Value {
            let mut manifest = plist::Dictionary::new();
            for (component, component_path) in components {
                let mut info = plist::Dictionary::new();
                info.insert("Path".into(), (*component_path).into());
                let mut node = plist::Dictionary::new();
                node.insert("Info".into(), info.into());
                manifest.insert((*component).to_string(), node.into());
            }
            let mut info = plist::Dictionary::new();
            info.insert("RestoreBehavior".into(), behavior.into());

            let mut id = plist::Dictionary::new();
            id.insert("ApBoardID".into(), board_id.into());
            id.insert("ApChipID".into(), chip_id.into());
            id.insert("ApSecurityMode".into(), true.into());
            id.insert("UniqueBuildID".into(), "ABCD1234-0000".into());
            id.insert("Info".into(), info.into());
            id.insert("Manifest".into(), manifest.into());
            id.into()
        };

        let mut root = plist::Dictionary::new();
        root.insert(
            "BuildIdentities".into(),
            plist::Value::Array(behaviors.iter().map(|b| identity(b)).collect()),
        );

        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &root).unwrap();

        let mut zip = ZipBuilder::new();
        zip.add("BuildManifest.plist", &bytes);
        for (name, payload) in payloads {
            zip.add(name, payload);
        }
        std::fs::write(path, zip.finish()).unwrap();
    }

    fn write_components(path: &Path, components: &[(&str, &str)]) {
        let payloads: Vec<(&str, &[u8])> = components
            .iter()
            .map(|(_, p)| (*p, b"x".as_slice()))
            .collect();
        write_test_ipsw_with(path, 0x08, 0x8010, &["Erase"], components, &payloads);
    }

    #[test]
    fn behavior_spelling_matches_apple_manifests() {
        // These strings are matched against `Info.RestoreBehavior` in the
        // manifest, so their exact spelling is part of the contract.
        assert_eq!(RestoreBehavior::Update.as_str(), "Update");
        assert_eq!(RestoreBehavior::Erase.as_str(), "Erase");
    }

    #[test]
    fn only_erase_is_destructive() {
        assert!(RestoreBehavior::Erase.is_destructive());
        assert!(!RestoreBehavior::Update.is_destructive());
    }

    #[tokio::test]
    async fn missing_ipsw_is_reported_not_panicked() {
        let err = FirmwareImage::open(Path::new("/nonexistent/test.ipsw"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, IpswError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn garbage_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("garbage.ipsw");
        std::fs::write(&p, b"this is not a zip archive").unwrap();
        let err = FirmwareImage::open(&p).await.unwrap_err();
        // Whatever idevice reports, it must be an error rather than a
        // panic — the operator picks this file, so a bad one is expected.
        assert!(!err.to_string().is_empty());
    }

    // ── identity selection ────────────────────────────────────────
    //
    // These are the checks that keep a restore from picking the wrong
    // build. Picking wrong is not a small error: the device rejects it
    // mid-restore, after the operator committed and the device is
    // already in recovery.

    #[tokio::test]
    async fn erase_and_update_identities_are_selected_separately() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("both.ipsw");
        write_test_ipsw(&p, 0x08, 0x8010, &["Erase", "Update"]);

        let img = FirmwareImage::open(&p).await.unwrap();
        assert_eq!(img.identity_count(), 2);

        let erase = img
            .select_identity(0x08, 0x8010, RestoreBehavior::Erase)
            .unwrap();
        let update = img
            .select_identity(0x08, 0x8010, RestoreBehavior::Update)
            .unwrap();

        // Both resolve — and they are genuinely the same identity here
        // because the fixture gives them identical manifests. The point
        // is that neither behavior falls through to the other.
        assert!(!erase.is_empty());
        assert!(!update.is_empty());
    }

    #[tokio::test]
    async fn update_fails_against_an_erase_only_manifest() {
        // The negative control that matters most. An IPSW cut only for
        // "Erase" must NOT silently satisfy an Update request — that
        // would wipe a device the operator asked to preserve.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("erase-only.ipsw");
        write_test_ipsw(&p, 0x08, 0x8010, &["Erase"]);

        let img = FirmwareImage::open(&p).await.unwrap();
        assert!(img
            .select_identity(0x08, 0x8010, RestoreBehavior::Erase)
            .is_ok());
        let err = img
            .select_identity(0x08, 0x8010, RestoreBehavior::Update)
            .unwrap_err();
        assert!(
            matches!(err, IpswError::NoMatchingIdentity { .. }),
            "expected NoMatchingIdentity, got {err:?}"
        );
    }

    #[tokio::test]
    async fn wrong_board_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("board08.ipsw");
        write_test_ipsw(&p, 0x08, 0x8010, &["Erase", "Update"]);

        let img = FirmwareImage::open(&p).await.unwrap();
        let err = img
            .select_identity(0x0A, 0x8010, RestoreBehavior::Update)
            .unwrap_err();
        assert!(matches!(err, IpswError::NoMatchingIdentity { .. }));
    }

    #[tokio::test]
    async fn wrong_chip_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("chip8010.ipsw");
        write_test_ipsw(&p, 0x08, 0x8010, &["Erase", "Update"]);

        let img = FirmwareImage::open(&p).await.unwrap();
        let err = img
            .select_identity(0x08, 0x8020, RestoreBehavior::Update)
            .unwrap_err();
        assert!(matches!(err, IpswError::NoMatchingIdentity { .. }));
    }

    #[tokio::test]
    async fn component_report_resolves_every_required_component() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("components.ipsw");
        write_test_ipsw(&p, 0x08, 0x8010, &["Erase"]);

        let img = FirmwareImage::open(&p).await.unwrap();
        let id = img
            .select_identity(0x08, 0x8010, RestoreBehavior::Erase)
            .unwrap();
        let report = img.component_report(&id);

        assert_eq!(report.len(), REQUIRED_COMPONENTS.len());
        for (name, path) in &report {
            assert!(path.is_some(), "{name} did not resolve a path");
        }
    }

    #[tokio::test]
    async fn a_manifest_path_missing_from_the_archive_is_reported_missing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("missing-entry.ipsw");
        let payloads: Vec<(&str, &[u8])> = TEST_COMPONENTS
            .iter()
            .filter(|(name, _)| *name != "iBEC")
            .map(|(_, path)| (*path, b"x".as_slice()))
            .collect();
        write_test_ipsw_with(&p, 0x08, 0x8010, &["Erase"], TEST_COMPONENTS, &payloads);

        let img = FirmwareImage::open(&p).await.unwrap();
        let id = img
            .select_identity(0x08, 0x8010, RestoreBehavior::Erase)
            .unwrap();
        let report = img.component_report(&id);
        let ibec = report.iter().find(|(name, _)| name == "iBEC").unwrap();
        assert!(
            ibec.1.is_none(),
            "a manifest path with no archive entry must be reported missing"
        );
        for (name, path) in &report {
            if name != "iBEC" {
                assert!(path.is_some(), "{name} should be present");
            }
        }
    }

    #[tokio::test]
    async fn missing_component_is_reported_by_name() {
        // A component the identity lacks must name itself in the error —
        // "some component is missing" sends the operator hunting.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sparse.ipsw");
        write_test_ipsw(&p, 0x08, 0x8010, &["Erase"]);

        let img = FirmwareImage::open(&p).await.unwrap();
        let id = img
            .select_identity(0x08, 0x8010, RestoreBehavior::Erase)
            .unwrap();
        let err = img.component_path(&id, "NotARealComponent").unwrap_err();
        assert!(
            err.to_string().contains("NotARealComponent"),
            "error should name the component, got: {err}"
        );
    }

    #[tokio::test]
    async fn a_manifest_with_no_identities_opens_but_matches_nothing() {
        // The operator can hand us any zip. Opening must not panic, and
        // identity count must be honest about there being none.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("empty.ipsw");

        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &plist::Dictionary::new()).unwrap();

        let mut zip = ZipBuilder::new();
        zip.add("BuildManifest.plist", &bytes);
        std::fs::write(&p, zip.finish()).unwrap();

        let img = FirmwareImage::open(&p).await.unwrap();
        assert_eq!(img.identity_count(), 0);
        assert!(img
            .select_identity(0x08, 0x8010, RestoreBehavior::Erase)
            .is_err());
    }

    // ── boot components and personalization ───────────────────────
    //
    // The boot phase uploads iBEC first. If the identity has no iBEC the
    // device can never reach `restored`, and the failure would otherwise
    // land after recovery was entered. These pin the preflight refusal and
    // the IMG4 shaping of the components the boot sends.

    #[test]
    fn ibec_is_a_required_component() {
        assert!(
            REQUIRED_COMPONENTS.contains(&"iBEC"),
            "the boot phase uploads iBEC before anything else"
        );
    }

    #[tokio::test]
    async fn an_ipsw_without_ibec_fails_preflight() {
        use crate::firmware::preflight::{self, DeviceProfile};

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("no-ibec.ipsw");
        let components: Vec<(&str, &str)> = TEST_COMPONENTS
            .iter()
            .copied()
            .filter(|(name, _)| *name != "iBEC")
            .collect();
        write_components(&p, &components);

        let img = FirmwareImage::open(&p).await.unwrap();
        let device = DeviceProfile {
            board_id: 0x08,
            chip_id: 0x8010,
            has_sidp: false,
            is_supervised: false,
        };
        let report = preflight::run(&img, Some(&device), RestoreBehavior::Erase, dir.path()).await;

        let components = report
            .checks
            .iter()
            .find(|c| c.label == "Components")
            .expect("preflight must check components");
        assert!(!components.passed, "{components:?}");
        assert!(
            components.detail.contains("iBEC"),
            "the missing component must be named, got: {}",
            components.detail
        );
        assert!(
            report.blockers().iter().any(|c| c.label == "Components"),
            "a missing iBEC must block the restore"
        );
    }

    /// Minimal DER helpers for the IMG4 assertions.
    fn tlv_at(buf: &[u8], off: usize) -> (u8, usize, usize) {
        let tag = buf[off];
        let mut i = off + 1;
        let first = buf[i];
        i += 1;
        let len = if first < 0x80 {
            first as usize
        } else {
            let n = (first & 0x7f) as usize;
            let mut len = 0usize;
            for _ in 0..n {
                len = (len << 8) | buf[i] as usize;
                i += 1;
            }
            len
        };
        (tag, i, i + len)
    }

    fn der_len(len: usize) -> Vec<u8> {
        if len < 0x80 {
            return vec![len as u8];
        }
        let bytes = len.to_be_bytes();
        let first = bytes.iter().position(|b| *b != 0).unwrap();
        let significant = &bytes[first..];
        let mut out = vec![0x80 | significant.len() as u8];
        out.extend_from_slice(significant);
        out
    }

    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend_from_slice(&der_len(content.len()));
        out.extend_from_slice(content);
        out
    }

    /// A structurally valid `IM4P` with the given fourcc.
    fn im4p(fourcc: &[u8; 4]) -> Vec<u8> {
        let mut seq = Vec::new();
        seq.extend_from_slice(&der_tlv(0x16, b"IM4P"));
        seq.extend_from_slice(&der_tlv(0x16, fourcc));
        seq.extend_from_slice(&der_tlv(0x04, b"payload-bytes"));
        der_tlv(0x30, &seq)
    }

    /// The fourcc of the IM4P embedded in a stitched IMG4.
    fn stitched_fourcc(img4: &[u8]) -> [u8; 4] {
        let (tag, start, _) = tlv_at(img4, 0);
        assert_eq!(tag, 0x30, "IMG4 is a SEQUENCE");

        let (tag, magic_start, _) = tlv_at(img4, start);
        assert_eq!(tag, 0x16);
        assert_eq!(&img4[magic_start..magic_start + 4], b"IMG4");

        let (tag, im4p_start, _) = tlv_at(img4, magic_start + 4);
        assert_eq!(tag, 0x30, "the second element is the IM4P");

        let (tag, inner_magic, _) = tlv_at(img4, im4p_start);
        assert_eq!(tag, 0x16);
        assert_eq!(&img4[inner_magic..inner_magic + 4], b"IM4P");

        let (tag, fourcc_start, _) = tlv_at(img4, inner_magic + 4);
        assert_eq!(tag, 0x16);
        let mut fourcc = [0u8; 4];
        fourcc.copy_from_slice(&img4[fourcc_start..fourcc_start + 4]);
        fourcc
    }

    async fn personalized(
        dir: &Path,
        component: &str,
        tss_response: &plist::Dictionary,
    ) -> Vec<u8> {
        let components: Vec<(&str, &str)> = TEST_COMPONENTS
            .iter()
            .copied()
            .filter(|(name, _)| {
                matches!(
                    *name,
                    "iBEC" | "RestoreRamDisk" | "RestoreDeviceTree" | "RestoreKernelCache"
                )
            })
            .collect();
        let ibec = im4p(b"ibec");
        let ramdisk = im4p(b"rdsk");
        let devicetree = im4p(b"dtre");
        let kernel = im4p(b"krnl");
        let payloads: Vec<(&str, &[u8])> = vec![
            ("iBEC.img4", ibec.as_slice()),
            ("ramdisk.release", ramdisk.as_slice()),
            ("DeviceTree.release", devicetree.as_slice()),
            ("kernelcache.release", kernel.as_slice()),
        ];
        let p = dir.join(format!("{component}.ipsw"));
        write_test_ipsw_with(&p, 0x08, 0x8010, &["Erase"], &components, &payloads);

        let mut img = FirmwareImage::open(&p).await.unwrap();
        let id = img
            .select_identity(0x08, 0x8010, RestoreBehavior::Erase)
            .unwrap();
        img.read_personalized(&id, component, b"TICKET", tss_response)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn personalization_retags_restore_components_only() {
        use idevice::restore::img4::restore_fourcc_override;

        let dir = tempfile::tempdir().unwrap();
        let tss = plist::Dictionary::new();

        // These two must be retagged for iBoot to accept them.
        for (component, expected) in [
            ("RestoreDeviceTree", *b"rdtr"),
            ("RestoreKernelCache", *b"rkrn"),
        ] {
            assert!(restore_fourcc_override(component).is_some());
            let img4 = personalized(dir.path(), component, &tss).await;
            assert_eq!(stitched_fourcc(&img4), expected, "{component}");
        }

        // These two keep the fourcc they ship with.
        for (component, expected) in [("iBEC", *b"ibec"), ("RestoreRamDisk", *b"rdsk")] {
            assert!(restore_fourcc_override(component).is_none());
            let img4 = personalized(dir.path(), component, &tss).await;
            assert_eq!(stitched_fourcc(&img4), expected, "{component}");
        }
    }

    #[tokio::test]
    async fn personalization_embeds_the_ticket_and_tbm_properties() {
        let dir = tempfile::tempdir().unwrap();
        let mut tbm = plist::Dictionary::new();
        tbm.insert("ucon".into(), plist::Value::Data(vec![0xAA, 0xBB]));
        tbm.insert("ucer".into(), plist::Value::Data(vec![0xCC]));
        let mut tss = plist::Dictionary::new();
        tss.insert("RestoreDeviceTree-TBM".into(), tbm.into());

        let img4 = personalized(dir.path(), "RestoreDeviceTree", &tss).await;
        assert_eq!(stitched_fourcc(&img4), *b"rdtr");

        // Outer SEQUENCE -> IMG4 magic -> IM4P element -> ticket -> IM4R.
        let (_, outer_content, _) = tlv_at(&img4, 0);
        let (_, magic_start, _) = tlv_at(&img4, outer_content);
        let (tag, _, im4p_end) = tlv_at(&img4, magic_start + 4);
        assert_eq!(tag, 0x30, "the second element is the IM4P");

        let (tag, ticket_start, ticket_end) = tlv_at(&img4, im4p_end);
        assert_eq!(tag, 0xA0, "the ticket is [0] EXPLICIT");
        assert_eq!(&img4[ticket_start..ticket_end], b"TICKET");

        let (tag, im4r_start, im4r_end) = tlv_at(&img4, ticket_end);
        assert_eq!(tag, 0xA1, "restore properties are [1] EXPLICIT");
        let im4r = &img4[im4r_start..im4r_end];
        assert!(contains(im4r, b"ucon"), "ucon missing from IM4R");
        assert!(contains(im4r, b"ucer"), "ucer missing from IM4R");
        assert!(
            contains(im4r, &[0xAA, 0xBB]),
            "ucon value missing from IM4R"
        );
        assert!(contains(im4r, &[0xCC]), "ucer value missing from IM4R");
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn restore_properties_read_tbm_blobs() {
        use idevice::restore::img4::RestoreProperty;

        let mut tbm = plist::Dictionary::new();
        tbm.insert("ucon".into(), plist::Value::Data(vec![1, 2, 3]));
        tbm.insert("ucer".into(), plist::Value::Data(vec![4, 5]));
        let mut tss = plist::Dictionary::new();
        tss.insert("RestoreSEP-TBM".into(), tbm.into());

        let props = restore_properties(&plist::Dictionary::new(), &tss, "RestoreSEP");
        assert_eq!(props.len(), 2, "{props:?}");
        match (&props[0], &props[1]) {
            (
                RestoreProperty::OctetString { fourcc, value },
                RestoreProperty::OctetString {
                    fourcc: second,
                    value: second_value,
                },
            ) => {
                assert_eq!(fourcc, b"ucon");
                assert_eq!(value, &vec![1, 2, 3]);
                assert_eq!(second, b"ucer");
                assert_eq!(second_value, &vec![4, 5]);
            }
            other => panic!("expected two octet-string properties, got {other:?}"),
        }
    }

    #[test]
    fn restore_properties_emit_the_nonce_slot_integer() {
        use idevice::restore::img4::RestoreProperty;

        let identity = |entries: &[(&str, plist::Value)]| {
            let mut info = plist::Dictionary::new();
            for (key, value) in entries {
                info.insert((*key).to_string(), value.clone());
            }
            let mut id = plist::Dictionary::new();
            id.insert("Info".into(), info.into());
            id
        };
        let tss = plist::Dictionary::new();

        // Defaults from idevicerestore's img4_stitch_component.
        let id = identity(&[("RequiresNonceSlot", true.into())]);
        match &restore_properties(&id, &tss, "SEP")[..] {
            [RestoreProperty::Integer { fourcc, value }] => {
                assert_eq!(fourcc, b"snid");
                assert_eq!(*value, 2);
            }
            other => panic!("expected one snid integer, got {other:?}"),
        }
        match &restore_properties(&id, &tss, "LLB")[..] {
            [RestoreProperty::Integer { fourcc, value }] => {
                assert_eq!(fourcc, b"anid");
                assert_eq!(*value, 0);
            }
            other => panic!("expected one anid integer, got {other:?}"),
        }

        // The manifest's slot id overrides the default.
        let id = identity(&[
            ("RequiresNonceSlot", true.into()),
            ("SepNonceSlotID", 7u64.into()),
        ]);
        match &restore_properties(&id, &tss, "SEP")[..] {
            [RestoreProperty::Integer { fourcc, value }] => {
                assert_eq!(fourcc, b"snid");
                assert_eq!(*value, 7);
            }
            other => panic!("expected one snid integer, got {other:?}"),
        }
    }

    #[test]
    fn restore_properties_are_absent_without_tbm_or_nonce_slots() {
        // A device that does not use nonce slots and a component without a
        // TBM entry must produce no IM4R at all, not an empty one.
        let id = plist::Dictionary::new();
        let tss = plist::Dictionary::new();
        assert!(restore_properties(&id, &tss, "iBEC").is_empty());
        assert!(restore_properties(&id, &tss, "SEP").is_empty());

        // RequiresNonceSlot applies only to SEP/SepStage1/LLB.
        let mut info = plist::Dictionary::new();
        info.insert("RequiresNonceSlot".into(), true.into());
        let mut id = plist::Dictionary::new();
        id.insert("Info".into(), info.into());
        assert!(restore_properties(&id, &tss, "iBEC").is_empty());
    }
}
