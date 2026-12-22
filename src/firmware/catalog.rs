//! The firmware catalog — which builds exist for a device, and which of
//! them are actually installable.
//!
//! The data comes from `https://api.ipsw.me/v4/`, a public JSON API with
//! no authentication. Two endpoints matter:
//!
//! * `GET /devices` — every product type, with the board ids of each
//! * `GET /device/{identifier}` — one product type and its full build list
//!
//! Why this source: it already encodes the compatibility question we would
//! otherwise have to answer ourselves. Each board in `/devices` carries
//! `bdid` (board id) and `cpid` (chip id) — **the same two numbers** the
//! device reports over lockdown (`BoardId`, and the hex inside
//! `HardwarePlatform`) and the same two `select_identity` matches against
//! a BuildManifest.
//!
//! Cross-checked against the real iPad7,11 from the 2026-10-22 hardware
//! session:
//!
//! ```text
//! lockdownd said:  BoardId 28, HardwarePlatform "t8010" -> chip 0x8010
//! ipsw.me says:    bdid 28,    platform "t8010"  -> cpid 32784 (0x8010)
//! ```
//!
//! So "which firmware fits this device" is answerable without
//! downloading anything. That is the difference between a download button
//! and a guessing game.
//!
//! Everything in this module is offline: it parses and filters payloads.
//! The HTTP call lives in [`crate::firmware::download`].

use serde::{Deserialize, Serialize};

/// The catalog API root.
pub const API_ROOT: &str = "https://api.ipsw.me/v4";

/// One product type's board variants.
///
/// A product type can have several boards — the iPhone 6s is `iPhone8,1`
/// with `N71AP` and `N71mAP`, differing only in chip id. `bdid` is shared
/// across them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardInfo {
    #[serde(default)]
    pub boardconfig: String,
    #[serde(default)]
    pub platform: String,
    /// Chip id, as the decimal value of the hex the device reports in
    /// `HardwarePlatform` (`t8010` -> 32784).
    #[serde(default)]
    pub cpid: u64,
    /// Board id — matches lockdownd's `BoardId`.
    #[serde(default)]
    pub bdid: u64,
}

impl BoardInfo {
    /// Whether this board is the one a device with these identifiers is.
    ///
    /// Both halves must match. A board id alone is not enough: the 6s
    /// family's two boards share `bdid` and differ only in `cpid`.
    pub fn matches(&self, board_id: u64, chip_id: u64) -> bool {
        self.bdid == board_id && self.cpid == chip_id
    }
}

/// The board-bearing fields `CatalogDevice` and `DeviceCatalog` both carry.
///
/// The two payload shapes duplicate these five fields, and the normalization
/// rule has to be identical in both or a device matches on one endpoint and
/// not the other.
struct BoardSet<'a> {
    boards: &'a [BoardInfo],
    boardconfig: &'a str,
    platform: &'a str,
    cpid: u64,
    bdid: u64,
}

impl BoardSet<'_> {
    /// The board variants, normalized.
    ///
    /// `boards` is authoritative when present. When it is not — some
    /// payloads only carry the flattened fields — synthesize a single
    /// board from them so callers never have to special-case the shape.
    fn effective(&self) -> Vec<BoardInfo> {
        if !self.boards.is_empty() {
            return self.boards.to_vec();
        }
        if self.bdid != 0 || self.cpid != 0 {
            return vec![BoardInfo {
                boardconfig: self.boardconfig.to_string(),
                platform: self.platform.to_string(),
                cpid: self.cpid,
                bdid: self.bdid,
            }];
        }
        Vec::new()
    }
}

/// One product type in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogDevice {
    pub name: String,
    pub identifier: String,
    /// Every board variant. Some older payloads only carry the flattened
    /// top-level `bdid`/`cpid`, so that is used as a fallback.
    #[serde(default)]
    pub boards: Vec<BoardInfo>,
    #[serde(default)]
    pub boardconfig: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub cpid: u64,
    #[serde(default)]
    pub bdid: u64,
}

impl CatalogDevice {
    /// The board variants, normalized — see [`BoardSet::effective`].
    pub fn effective_boards(&self) -> Vec<BoardInfo> {
        self.board_set().effective()
    }

    /// Whether any of this device's boards matches the given identifiers.
    pub fn matches_board(&self, board_id: u64, chip_id: u64) -> bool {
        self.effective_boards()
            .iter()
            .any(|b| b.matches(board_id, chip_id))
    }

    fn board_set(&self) -> BoardSet<'_> {
        BoardSet {
            boards: &self.boards,
            boardconfig: &self.boardconfig,
            platform: &self.platform,
            cpid: self.cpid,
            bdid: self.bdid,
        }
    }
}

/// One downloadable firmware build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareEntry {
    pub identifier: String,
    pub version: String,
    pub buildid: String,
    #[serde(default)]
    pub filesize: u64,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub sha256sum: String,
    #[serde(default)]
    pub sha1sum: String,
    #[serde(default)]
    pub md5sum: String,
    /// Whether Apple still signs this build.
    ///
    /// **This is the field that decides whether a build can be restored.**
    /// Apple stops signing a version a few weeks after release, and an
    /// unsigned IPSW is refused by the device. For `iPhone15,2` the
    /// catalog listed 69 builds of which only 2 were still signed.
    #[serde(default)]
    pub signed: bool,
    #[serde(default)]
    pub releasedate: String,
}

/// Catalog fields arrive from an external JSON feed. Strip anything
/// that could turn `{identifier}_{version}_{buildid}` into a path —
/// a compromised feed must not make `destination_for` write or delete
/// files outside the chosen firmware directory.
fn path_component(raw: &str) -> String {
    let safe: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ',') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // A run of dots is never part of a legitimate version/build name;
    // collapsing it removes ".." segments without affecting "18.3.2".
    let safe = safe.replace("..", "_");
    if safe.is_empty() || safe == "." || safe == ".." {
        "_".into()
    } else {
        safe
    }
}

impl FirmwareEntry {
    /// Whether this build can be installed on a stock device.
    ///
    /// Only the signing status decides this. Whether the build exists and
    /// matches the device is a separate question, answered by the catalog
    /// lookup.
    pub fn is_installable(&self) -> bool {
        self.signed
    }

    /// The file name to save this build as.
    ///
    /// Apple's own CDN names the file
    /// `{identifier}_{version}_{buildid}_Restore.ipsw`, and that name
    /// carries the three facts that matter when someone is looking at a
    /// directory full of them. Reuse it rather than inventing one.
    pub fn file_name(&self) -> String {
        format!(
            "{}_{}_{}_Restore.ipsw",
            path_component(&self.identifier),
            path_component(&self.version),
            path_component(&self.buildid)
        )
    }

    /// Human-readable size, e.g. "11.6 GB".
    pub fn size_display(&self) -> String {
        humansize::format_size(self.filesize, humansize::DECIMAL)
    }

    /// Whether this looks like a beta / release-candidate build.
    ///
    /// Betas carry a build id with a trailing letter (`24B5110a`) and a
    /// version string that is not a plain dotted number. Neither is
    /// guaranteed, so this is a hint for the UI, never a filter.
    pub fn is_prerelease(&self) -> bool {
        let plain = self.version.trim();
        let dotted = plain
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
        !dotted
            || self
                .buildid
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphabetic())
    }
}

/// Whether `digest` is a SHA-256 digest spelled the way the catalog spells it:
/// exactly 64 hexadecimal characters.
///
/// The catalog's `sha256sum` is what the download is verified against, so a
/// malformed digest cannot be compared with anything: a build carrying one can
/// never be verified — and finding that out at the comparison means finding it
/// out after the whole 6–13 GB fetch. [`Catalog::parse_device`] therefore
/// refuses the payload, which fails the build *before* the download button is
/// ever offered.
///
/// Be precise about what the digest proves. It detects truncation and
/// corruption in transit, and it detects bytes that do not match the catalog's
/// claim. It is **not** an Apple signature: the digest and the URL come from
/// the same unauthenticated ipsw.me payload, so a compromised or corrupted feed
/// supplies a digest that matches whatever it serves. The guarantee is "these
/// bytes are the ones this catalog named", not "these bytes are Apple's".
///
/// Upper case is accepted: the comparison is `eq_ignore_ascii_case`, and the
/// live API has no obligation to spell it one way.
pub fn is_sha256_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A product type plus its builds — the payload of `/device/{identifier}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCatalog {
    pub name: String,
    pub identifier: String,
    #[serde(default)]
    pub boards: Vec<BoardInfo>,
    #[serde(default)]
    pub boardconfig: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub cpid: u64,
    #[serde(default)]
    pub bdid: u64,
    #[serde(default)]
    pub firmwares: Vec<FirmwareEntry>,
}

impl DeviceCatalog {
    /// The board variants, normalized the same way as
    /// [`CatalogDevice::effective_boards`].
    #[cfg(test)]
    pub fn effective_boards(&self) -> Vec<BoardInfo> {
        self.board_set().effective()
    }

    /// Whether any of this device's boards matches the given identifiers.
    #[cfg(test)]
    pub fn matches_board(&self, board_id: u64, chip_id: u64) -> bool {
        self.effective_boards()
            .iter()
            .any(|b| b.matches(board_id, chip_id))
    }

    #[cfg(test)]
    fn board_set(&self) -> BoardSet<'_> {
        BoardSet {
            boards: &self.boards,
            boardconfig: &self.boardconfig,
            platform: &self.platform,
            cpid: self.cpid,
            bdid: self.bdid,
        }
    }

    /// The builds that are compatible with this device.
    ///
    /// "Compatible" is a build cut for this product type. The
    /// `signed_only` filter is a separate, stricter question — whether
    /// the device will still accept it — so it is a parameter rather
    /// than a hard-coded rule. Design decision (2026-10-30): signed
    /// builds by default, with the unsigned ones available behind a
    /// toggle and labelled.
    ///
    /// Ordering is newest first: `releasedate` descending, with the API's
    /// order as the tiebreaker for equal dates. The live feed always carries
    /// a date; an entry whose date is missing sorts to the bottom rather than
    /// keeping its position.
    pub fn compatible(&self, signed_only: bool) -> Vec<&FirmwareEntry> {
        let mut selected: Vec<&FirmwareEntry> = self
            .firmwares
            .iter()
            .filter(|f| !signed_only || f.is_installable())
            .collect();

        // Stable sort by release date, descending. `sort_by` is stable,
        // so equal dates keep the API's order.
        selected.sort_by(|a, b| b.releasedate.cmp(&a.releasedate));
        selected
    }
}

/// The whole catalog: every known product type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub devices: Vec<CatalogDevice>,
}

impl Catalog {
    /// Parse the `/devices` payload.
    pub fn parse_devices(body: &str) -> Result<Self, CatalogError> {
        let devices: Vec<CatalogDevice> = serde_json::from_str(body)
            .map_err(|e| CatalogError::Parse(format!("device list: {e}")))?;
        Ok(Self { devices })
    }

    /// Parse the `/device/{identifier}` payload.
    ///
    /// Every build in the payload must carry a usable digest: an entry whose
    /// `sha256sum` is well-formed or absent, never malformed. See
    /// [`is_sha256_digest`] for why that is checked here rather than at the
    /// comparison.
    pub fn parse_device(body: &str) -> Result<DeviceCatalog, CatalogError> {
        let dev: DeviceCatalog =
            serde_json::from_str(body).map_err(|e| CatalogError::Parse(format!("device: {e}")))?;
        for build in &dev.firmwares {
            // An empty digest is "the feed did not give us one", which the
            // download refuses with its own message. A malformed one is a
            // different answer entirely: it *looks* verifiable and is not.
            if !build.sha256sum.is_empty() && !is_sha256_digest(&build.sha256sum) {
                return Err(CatalogError::Parse(format!(
                    "{} {} ({}): sha256sum {:?} is not a 64-character hex digest, so the build \
                     cannot be verified",
                    build.identifier, build.version, build.buildid, build.sha256sum
                )));
            }
        }
        Ok(dev)
    }

    /// Find a product type by its identifier, e.g. `iPad7,11`.
    #[cfg(test)]
    pub fn by_identifier(&self, identifier: &str) -> Option<&CatalogDevice> {
        self.devices
            .iter()
            .find(|d| d.identifier.eq_ignore_ascii_case(identifier))
    }

    /// Find the product type that a device's identifiers belong to.
    ///
    /// This is the lookup that makes "compatible firmware" answerable
    /// from a connected device: match the board id and chip id the device
    /// reported against the catalog's board table.
    pub fn by_board(&self, board_id: u64, chip_id: u64) -> Option<&CatalogDevice> {
        self.devices
            .iter()
            .find(|d| d.matches_board(board_id, chip_id))
    }

    /// How many product types the catalog knows.
    pub fn len(&self) -> usize {
        self.devices.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }
}

/// A fault while reading the catalog.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("the firmware catalog returned an unexpected response: {0}")]
    Parse(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A payload shaped like the real `/devices` response, trimmed to the
    /// fields the code reads.
    const DEVICES_JSON: &str = r#"[
      {"name":"iPhone 14 Pro","identifier":"iPhone15,2",
       "boards":[{"boardconfig":"D73AP","platform":"","cpid":33056,"bdid":12}],
       "boardconfig":"D73AP","platform":"","cpid":33056,"bdid":12},
      {"name":"iPad 7 (WiFi)","identifier":"iPad7,11",
       "boards":[{"boardconfig":"J171AP","platform":"t8010","cpid":32784,"bdid":28}],
       "boardconfig":"J171AP","platform":"t8010","cpid":32784,"bdid":28},
      {"name":"iPhone 6s","identifier":"iPhone8,1",
       "boards":[{"boardconfig":"N71AP","platform":"s8000","cpid":32768,"bdid":4},
                 {"boardconfig":"N71mAP","platform":"s8003","cpid":32771,"bdid":4}],
       "boardconfig":"N71AP","platform":"s8000","cpid":32768,"bdid":4}
    ]"#;

    fn device_json() -> String {
        serde_json::json!({
            "name": "iPad 7 (WiFi)",
            "identifier": "iPad7,11",
            "boards": [{"boardconfig":"J171AP","platform":"t8010","cpid":32784,"bdid":28}],
            "firmwares": [
                {"identifier":"iPad7,11","version":"18.3.2","buildid":"22D82",
                 "filesize":1234567890,
                 "url":"https://updates.cdn-apple.com/x/iPad7,11_18.3.2_22D82_Restore.ipsw",
                 "sha256sum":"abc123abc123abc123abc123abc123abc123abc123abc123abc123abc123abcd",
                 "signed":true,
                 "releasedate":"2026-03-01T00:00:00Z"},
                {"identifier":"iPad7,11","version":"18.3","buildid":"22D66",
                 "filesize":1234567890,
                 "url":"https://updates.cdn-apple.com/x/iPad7,11_18.3_22D66_Restore.ipsw",
                 "sha256sum":"def456def456def456def456def456def456def456def456def456def456defa",
                 "signed":false,
                 "releasedate":"2026-02-01T00:00:00Z"},
                {"identifier":"iPad7,11","version":"18.4 beta 2","buildid":"22E1234b",
                 "filesize":1234567890,
                 "url":"https://updates.cdn-apple.com/x/iPad7,11_18.4beta2_22E1234b_Restore.ipsw",
                 "sha256sum":"789abc789abc789abc789abc789abc789abc789abc789abc789abc789abc789a",
                 "signed":true,
                 "releasedate":"2026-04-01T00:00:00Z"}
            ]
        })
        .to_string()
    }

    #[test]
    fn the_device_list_parses() {
        let cat = Catalog::parse_devices(DEVICES_JSON).unwrap();
        assert_eq!(cat.len(), 3);
        assert!(!cat.is_empty());
    }

    #[test]
    fn a_malformed_device_list_is_an_error_not_a_panic() {
        // The catalog is a third-party endpoint. It can serve HTML, a
        // truncated body, or a shape we do not expect. None of those may
        // take the app down.
        let err = Catalog::parse_devices("<html>502 Bad Gateway</html>").unwrap_err();
        assert!(matches!(err, CatalogError::Parse(_)));
    }

    #[test]
    fn a_device_is_found_by_its_product_type() {
        let cat = Catalog::parse_devices(DEVICES_JSON).unwrap();
        let d = cat.by_identifier("iPad7,11").expect("iPad7,11 in catalog");
        assert_eq!(d.name, "iPad 7 (WiFi)");
    }

    #[test]
    fn a_device_is_found_by_the_board_ids_it_reports() {
        // The lookup that makes compatibility answerable from a live
        // device: board id + chip id -> product type.
        let cat = Catalog::parse_devices(DEVICES_JSON).unwrap();
        let d = cat.by_board(28, 0x8010).expect("iPad7,11 by board");
        assert_eq!(d.identifier, "iPad7,11");
    }

    #[test]
    fn the_board_ids_match_what_the_real_device_reported() {
        // The real iPad7,11 reported BoardId 28 and HardwarePlatform
        // "t8010" -> chip 0x8010. The catalog must agree, or the
        // compatibility lookup is worthless.
        let cat = Catalog::parse_devices(DEVICES_JSON).unwrap();
        let d = cat.by_identifier("iPad7,11").unwrap();
        let board = &d.effective_boards()[0];
        assert_eq!(board.bdid, 28);
        assert_eq!(board.cpid, 0x8010);
    }

    #[test]
    fn an_unknown_board_matches_nothing() {
        let cat = Catalog::parse_devices(DEVICES_JSON).unwrap();
        assert!(cat.by_board(0xDEAD, 0xBEEF).is_none());
    }

    #[test]
    fn a_multi_board_device_matches_either_of_its_boards() {
        // The iPhone 6s is one product type with two boards that share a
        // board id and differ in chip id. Matching on board id alone
        // would be ambiguous in principle; both halves must match.
        let cat = Catalog::parse_devices(DEVICES_JSON).unwrap();
        assert_eq!(
            cat.by_board(4, 0x8000).map(|d| d.identifier.as_str()),
            Some("iPhone8,1")
        );
        assert_eq!(
            cat.by_board(4, 0x8003).map(|d| d.identifier.as_str()),
            Some("iPhone8,1")
        );
        assert!(cat.by_board(4, 0x9999).is_none());
    }

    #[test]
    fn signed_only_filters_out_unsigned_builds() {
        let dev = Catalog::parse_device(&device_json()).unwrap();
        let signed: Vec<&FirmwareEntry> = dev.compatible(true);
        assert_eq!(signed.len(), 2);
        assert!(signed.iter().all(|f| f.signed));
    }

    #[test]
    fn unsigned_builds_are_available_when_asked_for() {
        // Design decision: signed by default, with a toggle that reveals
        // the unsigned ones — labelled, not hidden, so the operator can
        // see what exists.
        let dev = Catalog::parse_device(&device_json()).unwrap();
        assert_eq!(dev.compatible(false).len(), 3);
    }

    #[test]
    fn builds_are_ordered_newest_first() {
        let dev = Catalog::parse_device(&device_json()).unwrap();
        let versions: Vec<&str> = dev
            .compatible(false)
            .iter()
            .map(|f| f.version.as_str())
            .collect();
        assert_eq!(versions, vec!["18.4 beta 2", "18.3.2", "18.3"]);
    }

    #[test]
    fn a_build_is_named_the_way_apple_names_it() {
        // The CDN's own filename carries the product type, version and
        // build — the three facts that matter when someone is looking at
        // a directory full of IPSWs.
        let dev = Catalog::parse_device(&device_json()).unwrap();
        assert_eq!(
            dev.firmwares[0].file_name(),
            "iPad7,11_18.3.2_22D82_Restore.ipsw"
        );
    }

    #[test]
    fn a_hostile_catalog_entry_cannot_escape_the_firmware_dir() {
        let entry = FirmwareEntry {
            identifier: "../..".into(),
            version: "..".into(),
            buildid: "/etc/passwd".into(),
            filesize: 1,
            url: "https://example.invalid/x.ipsw".into(),
            sha256sum: String::new(),
            sha1sum: String::new(),
            md5sum: String::new(),
            signed: true,
            releasedate: String::new(),
        };
        let name = entry.file_name();
        assert!(!name.contains('/'), "got: {name}");
        assert!(!name.contains(".."), "got: {name}");
    }

    #[test]
    fn a_prerelease_is_recognised() {
        let dev = Catalog::parse_device(&device_json()).unwrap();
        let beta = dev
            .firmwares
            .iter()
            .find(|f| f.version.contains("beta"))
            .unwrap();
        let release = dev
            .firmwares
            .iter()
            .find(|f| f.version == "18.3.2")
            .unwrap();
        assert!(beta.is_prerelease());
        assert!(!release.is_prerelease());
    }

    #[test]
    fn a_prerelease_suffix_after_the_version_is_recognised() {
        let entry = FirmwareEntry {
            identifier: "iPad7,11".into(),
            version: "18.4 RC".into(),
            buildid: "22E1234".into(),
            filesize: 1,
            url: String::new(),
            sha256sum: String::new(),
            sha1sum: String::new(),
            md5sum: String::new(),
            signed: true,
            releasedate: String::new(),
        };
        assert!(
            entry.is_prerelease(),
            "a suffix after the version must not be dropped"
        );
        let stable = FirmwareEntry {
            version: "18.3.2".into(),
            buildid: "22D82".into(),
            ..entry
        };
        assert!(!stable.is_prerelease());
    }

    #[test]
    fn an_unsigned_build_is_not_installable() {
        let dev = Catalog::parse_device(&device_json()).unwrap();
        let unsigned = dev.firmwares.iter().find(|f| !f.signed).unwrap();
        assert!(!unsigned.is_installable());
    }

    #[test]
    fn a_device_without_a_boards_array_still_resolves_its_board() {
        // Some payloads only carry the flattened fields. The code must
        // not depend on `boards` being present.
        let json = serde_json::json!({
            "name": "iPad 7 (WiFi)",
            "identifier": "iPad7,11",
            "boardconfig": "J171AP", "platform": "t8010",
            "cpid": 32784, "bdid": 28,
            "firmwares": []
        })
        .to_string();
        let dev = Catalog::parse_device(&json).unwrap();
        assert!(dev.matches_board(28, 0x8010));
        assert_eq!(dev.effective_boards().len(), 1);
    }

    #[test]
    fn a_device_with_no_usable_board_information_matches_nothing() {
        // Rather than matching board 0 / chip 0 by accident.
        let json = serde_json::json!({
            "name": "Mystery", "identifier": "Mystery1,1", "firmwares": []
        })
        .to_string();
        let dev = Catalog::parse_device(&json).unwrap();
        assert!(!dev.matches_board(0, 0));
        assert!(dev.effective_boards().is_empty());
    }

    // ── digest validation ────────────────────────────────────────
    //
    // A build's `sha256sum` is what the download is verified against. A
    // malformed one can never match, so the only question is whether the
    // operator finds out before or after a 12 GB fetch. These pin "before".

    #[test]
    fn a_sha256_digest_is_sixty_four_hex_characters() {
        assert!(is_sha256_digest(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        // Upper case is a spelling, not a different digest.
        assert!(is_sha256_digest(
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF"
        ));
    }

    #[test]
    fn a_malformed_digest_is_not_a_digest() {
        let good = "a".repeat(64);
        assert!(!is_sha256_digest(&good[..63]), "63 characters is truncated");
        assert!(!is_sha256_digest(&format!("{good}a")), "65 is not 64");
        assert!(
            !is_sha256_digest(&good.replace('a', "g")),
            "a non-hex character means this was never a digest"
        );
        assert!(!is_sha256_digest(""), "absent is absent, not valid");
        // The shape the real feed would never send, and the shape a
        // hand-edited test fixture used to.
        assert!(!is_sha256_digest("abc123"));
    }

    #[test]
    fn a_build_with_a_malformed_digest_fails_the_parse() {
        // Fail closed, at parse, naming the build: the alternative is
        // offering a download whose digest can never match, so the whole
        // 6–13 GB lands on disk and is then deleted.
        let json = serde_json::json!({
            "name": "iPad 7 (WiFi)",
            "identifier": "iPad7,11",
            "firmwares": [
                {"identifier":"iPad7,11","version":"18.3.2","buildid":"22D82",
                 "url":"https://updates.cdn-apple.com/x/a.ipsw",
                 "sha256sum":"deadbeef","signed":true}
            ]
        })
        .to_string();
        let err = Catalog::parse_device(&json).unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, CatalogError::Parse(_)), "{message}");
        for needle in ["18.3.2", "22D82", "deadbeef", "cannot be verified"] {
            assert!(message.contains(needle), "{needle} missing from {message}");
        }
    }

    #[test]
    fn a_build_with_no_digest_still_parses_and_is_refused_later() {
        // Two different failures, deliberately kept apart. An absent digest
        // is the feed's omission, and the download refuses the file with
        // `MissingDigest` (download.rs). A malformed one is a broken claim,
        // refused here. Neither may be silently offered as downloadable.
        let json = serde_json::json!({
            "name": "iPad 7 (WiFi)",
            "identifier": "iPad7,11",
            "firmwares": [
                {"identifier":"iPad7,11","version":"18.3.2","buildid":"22D82",
                 "url":"https://updates.cdn-apple.com/x/a.ipsw","signed":true}
            ]
        })
        .to_string();
        let dev = Catalog::parse_device(&json).expect("an absent digest is not a parse error");
        assert_eq!(dev.firmwares.len(), 1);
        assert!(dev.firmwares[0].sha256sum.is_empty());
    }
}
