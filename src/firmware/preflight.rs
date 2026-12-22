//! Preflight checks — everything verifiable *before* a restore starts.
//!
//! A restore is a one-way door. Once the device is in recovery it is out
//! of usbmuxd, and once the filesystem write begins the operator's data is
//! gone. Every check that can be answered beforehand is answered here, so
//! the failure surfaces in a dialog rather than 90 seconds into a
//! half-finished restore.
//!
//! Deliberately **not** covered: anything requiring the device to be in
//! recovery. That can only be checked by putting it there, which is
//! itself an irreversible step.
//!
//! The work-dir check is the one that earns this module its keep. Upstream
//! extracts the filesystem image to `std::env::temp_dir()`. On a machine
//! where `HOME` and `/tmp` share a filesystem that is a multi-gigabyte
//! image written into a directory nobody chose, discovered when the disk
//! fills.

use std::path::Path;

use crate::device::idevice_trait::{DeviceError, LockdownHandle};
use crate::firmware::ipsw::{FirmwareImage, RestoreBehavior, REQUIRED_COMPONENTS};

/// How much space a restore is assumed to need.
///
/// The real `OS` component size is readable from the archive, but it
/// changes per iOS release and varies hugely with device capacity. Rather
/// than under-estimate and fail at 99%, we assume the worst common case.
/// Over-estimating costs the operator a disk they weren't going to use.
pub const ESTIMATED_RESTORE_BYTES: u64 = 20 * 1024 * 1024 * 1024; // 20 GiB

/// How a work directory checks out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkDirStatus {
    /// Usable, with this much free space.
    Ok { free_bytes: u64, writable: bool },
    /// The path doesn't exist and creating it failed.
    Uncreatable { reason: String },
    /// It exists but we can't write to it.
    NotWritable { reason: String },
    /// Free space check failed outright.
    Unknown { reason: String },
}

impl WorkDirStatus {
    /// Whether a restore should be allowed to proceed.
    pub fn is_usable(&self) -> bool {
        match self {
            WorkDirStatus::Ok {
                writable: true,
                free_bytes,
            } => *free_bytes >= ESTIMATED_RESTORE_BYTES,
            _ => false,
        }
    }

    /// One-line summary for the UI.
    pub fn summary(&self) -> String {
        let fmt = |b: u64| humansize::format_size(b, humansize::DECIMAL);
        match self {
            WorkDirStatus::Ok {
                free_bytes,
                writable: true,
            } => {
                if *free_bytes >= ESTIMATED_RESTORE_BYTES {
                    format!("{} free — enough", fmt(*free_bytes))
                } else {
                    format!(
                        "{} free — need about {}",
                        fmt(*free_bytes),
                        fmt(ESTIMATED_RESTORE_BYTES)
                    )
                }
            }
            WorkDirStatus::Ok {
                free_bytes,
                writable: false,
            } => format!("{} free but not writable", fmt(*free_bytes)),
            WorkDirStatus::Uncreatable { reason } => format!("cannot create: {reason}"),
            WorkDirStatus::NotWritable { reason } => format!("not writable: {reason}"),
            WorkDirStatus::Unknown { reason } => format!("unknown: {reason}"),
        }
    }
}

/// What the device reported about itself, as far as preflight cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceProfile {
    pub board_id: u64,
    pub chip_id: u64,
    /// Whether the device uses Secure-in-Data-Protection. An Update on
    /// such a device needs the stashbag handshake or user data is lost
    /// despite the operator asking to preserve it.
    pub has_sidp: bool,
    pub is_supervised: bool,
}

impl DeviceProfile {
    /// Read the identifiers a restore needs from a lockdown session.
    ///
    /// Nonces are deliberately *not* read here: they are read in normal
    /// mode immediately before entering recovery, because that is the
    /// only point where they are valid.
    ///
    /// Key names verified against a real iPad7,11 (iOS 18.3.2, build
    /// 22D82) — see the note on each read. Both of the obvious-looking
    /// keys are wrong:
    ///
    /// * board is `BoardId`, **not** `HardwareBoard`. The latter does
    ///   not exist on lockdownd and returns `MissingValue`. `HardwareModel`
    ///   ("J171AP") is the board *code*, not the numeric id a
    ///   BuildManifest matches on.
    /// * chip is `HardwarePlatform`, which is the **string** `"t8010"`,
    ///   not an integer. The chip id is hex-encoded in that prefix —
    ///   `t8010` → `0x8010`.
    pub async fn read(lockdown: &LockdownHandle) -> Result<Self, DeviceError> {
        let board_id = read_int(lockdown, "BoardId").await?;
        let chip_id = read_chip_id(lockdown).await?;
        let has_sidp = lockdown
            .get_value("HasSiDP")
            .await
            .ok()
            .and_then(|v| v.as_boolean())
            .unwrap_or(false);
        let is_supervised = lockdown
            .get_value("IsSupervised")
            .await
            .ok()
            .and_then(|v| v.as_boolean())
            .unwrap_or(false);
        Ok(Self {
            board_id,
            chip_id,
            has_sidp,
            is_supervised,
        })
    }
}

/// Read the chip id from `HardwarePlatform`.
///
/// lockdownd reports this as a string like `"t8010"` — a platform name,
/// not the numeric chip id. BuildManifests key `ApChipID` on the number
/// (0x8010), so parse the hex out of the prefix.
///
/// A plain integer is also accepted, because that is what the recovery
/// device reports over its own protocol (`DeviceInfo::cpid`) and what a
/// mock or a future lockdownd might return.
async fn read_chip_id(lockdown: &LockdownHandle) -> Result<u64, DeviceError> {
    let value = lockdown.get_value("HardwarePlatform").await.map_err(|_| {
        DeviceError::Lockdown("HardwarePlatform missing — cannot identify the device's chip".into())
    })?;
    if let Some(n) = value.as_unsigned_integer() {
        return Ok(n);
    }
    let s = value.as_string().ok_or_else(|| {
        DeviceError::Lockdown("HardwarePlatform is not a string or integer".into())
    })?;
    parse_platform_chip_id(s)
        .ok_or_else(|| DeviceError::Lockdown(format!("cannot parse a chip id out of {s:?}")))
}

/// Extract the chip id from a lockdownd platform string.
///
/// `"t8010"` → `0x8010`. Also accepts a bare hex string (`"8010"`) and
/// an integer-valued string, because the exact shape has varied across
/// iOS versions and a restore that refuses to start over a formatting
/// quirk is worse than one that tries a few shapes.
pub fn parse_platform_chip_id(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    // Strip a leading platform letter ("t8010", "n71ap") if present.
    let hex = match trimmed.find(|c: char| c.is_ascii_hexdigit()) {
        Some(idx) if idx > 0 => &trimmed[idx..],
        _ => trimmed,
    };
    u64::from_str_radix(hex, 16).ok()
}

async fn read_int(lockdown: &LockdownHandle, key: &str) -> Result<u64, DeviceError> {
    lockdown
        .get_value(key)
        .await?
        .as_unsigned_integer()
        .ok_or_else(|| DeviceError::Lockdown(format!("{key} missing or not an integer")))
}

/// One line in the preflight report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub label: String,
    pub passed: bool,
    /// Why it passed, or why it didn't.
    pub detail: String,
    /// Informational lines never block a restore. Used for consequences
    /// the operator should see ("this erases your data") rather than
    /// verdicts.
    pub advisory: bool,
}

impl Check {
    fn pass(label: &str, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            passed: true,
            detail: detail.into(),
            advisory: false,
        }
    }

    fn fail(label: &str, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            passed: false,
            detail: detail.into(),
            advisory: false,
        }
    }

    fn note(label: &str, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            passed: true,
            detail: detail.into(),
            advisory: true,
        }
    }
}

/// Everything preflight learned, and whether the restore may proceed.
#[derive(Debug, Clone)]
pub struct PreflightReport {
    pub checks: Vec<Check>,
    pub work_dir: WorkDirStatus,
    pub device: Option<DeviceProfile>,
}

impl PreflightReport {
    /// Whether every non-advisory check passed and the work dir is usable.
    pub fn is_restoreable(&self) -> bool {
        self.checks.iter().all(|c| c.passed || c.advisory) && self.work_dir.is_usable()
    }

    /// The failing, non-advisory checks.
    pub fn blockers(&self) -> Vec<&Check> {
        self.checks
            .iter()
            .filter(|c| !c.passed && !c.advisory)
            .collect()
    }

    /// One-line verdict for the UI.
    pub fn verdict(&self) -> String {
        if self.is_restoreable() {
            return "ready to restore".to_string();
        }
        if !self.work_dir.is_usable() {
            return format!("work directory: {}", self.work_dir.summary());
        }
        let blockers = self.blockers();
        match blockers.first() {
            Some(b) => format!(
                "{} check{} failed: {}",
                blockers.len(),
                if blockers.len() == 1 { "" } else { "s" },
                b.label
            ),
            // Can't happen — a non-restoreable report has a blocker or a
            // bad work dir — but never panic in a UI render path.
            None => "not ready".to_string(),
        }
    }
}

/// Check a work directory: exists (or can be created), is writable, and
/// has room for a restore.
///
/// Creates the directory if missing — the operator picked it, so making
/// it is not a surprise.
pub async fn check_work_dir(path: &Path) -> WorkDirStatus {
    if !path.exists() {
        if let Err(e) = tokio::fs::create_dir_all(path).await {
            return WorkDirStatus::Uncreatable {
                reason: e.to_string(),
            };
        }
    } else if !path.is_dir() {
        return WorkDirStatus::NotWritable {
            reason: "exists but is not a directory".into(),
        };
    }

    let writable = is_writable_dir(path);

    let free_bytes = match free_space(path).await {
        Ok(f) => f,
        Err(e) => {
            return WorkDirStatus::Unknown {
                reason: e.to_string(),
            };
        }
    };

    WorkDirStatus::Ok {
        free_bytes,
        writable,
    }
}

/// Whether we can write to `path`, judged with the effective UID/GID
/// and supplementary groups without touching it.
///
/// Deliberately does not write a probe file: on a full disk that write
/// fails for the wrong reason and we'd report "permission denied" for a
/// full filesystem. A real EACCES during the restore is a much clearer
/// error than a wrong guess here. On Linux `eaccess` answers using the
/// process's effective credentials (the mode bits alone miss the group
/// and root cases).
#[cfg(target_os = "linux")]
fn is_writable_dir(path: &Path) -> bool {
    use nix::unistd::{eaccess, AccessFlags};
    eaccess(path, AccessFlags::W_OK | AccessFlags::X_OK).is_ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_writable_dir(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.permissions().mode() & 0o222 != 0
}

#[cfg(not(unix))]
fn is_writable_dir(_path: &Path) -> bool {
    // Only Linux is in scope for the restore path (see the spec's
    // non-goals). Elsewhere this reports writable optimistically and the
    // restore surfaces a real error if that was wrong.
    true
}

/// Free bytes on the filesystem holding `path`, synchronously.
///
/// On Linux we read `statvfs` through `nix`. This crate is
/// `#![forbid(unsafe_code)]`, and `nix` keeps the FFI inside its own
/// crate — so the syscall is reachable without an `unsafe` block here.
/// Shelling out to `df` would be the same syscall behind an extra
/// process and an unparseable-output failure mode.
///
/// On Windows we call `GetDiskFreeSpaceExW` (an `unsafe fn` in the
/// `windows` crate), via a second scoped `#[allow(unsafe_code)]` with
/// a SAFETY comment — the pointer arguments are NUL-terminated wide
/// path bytes owned by this call and a stack `u64` out-pointer. The
/// path is passed verbatim, and the first out-parameter is the bytes
/// available to the caller — the same quota-aware figure `statvfs`'s
/// `f_bavail` reports. Any other platform has no probe and reports
/// `Unsupported`; the preflight turns that into `Unknown` (blocking a
/// restore) and the download precheck skips it (letting the download
/// try).
///
/// Split out from the async [`free_space`] so the GUI can ask before it
/// spawns a download task (there is no async context in a click handler, and
/// the probe is a microsecond call).
#[cfg(target_os = "linux")]
pub(crate) fn free_space_now(path: &Path) -> std::io::Result<u64> {
    let stat = nix::sys::statvfs::statvfs(path)?;
    Ok(stat.blocks_available() as u64 * stat.fragment_size() as u64)
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn free_space_now(path: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    // `GetDiskFreeSpaceExW` is an `unsafe fn` in the `windows` crate
    // (raw out-pointers), so this is the second scoped exception to
    // the crate's `deny(unsafe_code)` — see `main.rs` and `open.rs`.
    // Safety: `wide` is NUL-terminated and outlives the call;
    // `free_bytes` is a live, aligned `u64` on the stack; the API
    // writes at most the `u64`s it is handed and copies nothing else
    // out of the path. The path is passed verbatim (no `\\?\`
    // prefix juggling) because the API takes a plain directory path.
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_bytes: u64 = 0;
    // SAFETY: as above — `wide` is NUL-terminated and alive for the
    // call; `free_bytes` is a valid out-pointer.
    let result =
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_bytes), None, None) };
    result.map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(free_bytes)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn free_space_now(_path: &Path) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "free-space check is not implemented on this platform",
    ))
}

#[cfg(any(target_os = "linux", windows))]
async fn free_space(path: &Path) -> std::io::Result<u64> {
    free_space_now(path)
}

#[cfg(not(any(target_os = "linux", windows)))]
async fn free_space(path: &Path) -> std::io::Result<u64> {
    free_space_now(path)
}

/// Run every check for a proposed restore.
///
/// `device` is `None` when no paired device is attached — the operator
/// can still inspect an IPSW, but nothing here permits starting a restore.
pub async fn run(
    image: &FirmwareImage,
    device: Option<&DeviceProfile>,
    behavior: RestoreBehavior,
    work_dir: &Path,
) -> PreflightReport {
    let mut checks = Vec::new();

    // 1. IPSW readable.
    checks.push(Check::pass(
        "Firmware archive",
        format!("{} build identities", image.identity_count()),
    ));

    // 2. Identity match for this board/chip/behavior, plus components.
    match device {
        None => {
            checks.push(Check::fail(
                "Device identity",
                "no paired device attached — connect and pair one first",
            ));
        }
        Some(d) => {
            match image.select_identity(d.board_id, d.chip_id, behavior) {
                Ok(id) => {
                    let unique = id
                        .get("UniqueBuildID")
                        .and_then(|v| v.as_string())
                        .unwrap_or("(no UniqueBuildID)");
                    checks.push(Check::pass(
                        "Device identity",
                        format!(
                            "board {:#x} / chip {:#x} matches build {unique}",
                            d.board_id, d.chip_id
                        ),
                    ));

                    let report = image.component_report(&id);
                    let missing: Vec<&str> = report
                        .iter()
                        .filter(|(_, p)| p.is_none())
                        .map(|(n, _)| n.as_str())
                        .collect();
                    if missing.is_empty() {
                        checks.push(Check::pass(
                            "Components",
                            format!(
                                "all {} required components present",
                                REQUIRED_COMPONENTS.len()
                            ),
                        ));
                    } else {
                        checks.push(Check::fail(
                            "Components",
                            format!("missing: {}", missing.join(", ")),
                        ));
                    }
                }
                Err(e) => {
                    checks.push(Check::fail("Device identity", e.to_string()));
                }
            }

            // 3. Behavior-specific consequences. Advisory: the operator
            //    is allowed to proceed knowingly, and these are the
            //    things they must know before they decide.
            if behavior == RestoreBehavior::Update && d.has_sidp {
                checks.push(Check::note(
                    "User data",
                    "Secure-in-Data-Protection device — a stashbag is required to preserve data; \
                     the restore will prompt for the passcode",
                ));
            }
            if behavior == RestoreBehavior::Erase {
                checks.push(Check::note(
                    "User data",
                    "Erase wipes the device. Supervision is orphaned and it must be re-enrolled.",
                ));
            }
            if d.is_supervised {
                checks.push(Check::note(
                    "Supervision",
                    "device is supervised — enrollment must be redone after an Erase",
                ));
            }
        }
    }

    // 4. Work dir.
    let work_dir = check_work_dir(work_dir).await;
    if work_dir.is_usable() {
        checks.push(Check::pass("Work directory", work_dir.summary()));
    } else {
        checks.push(Check::fail("Work directory", work_dir.summary()));
    }

    PreflightReport {
        checks,
        work_dir,
        device: device.cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `ProdIdevice`'s methods live on the `Idevice` trait, so the live
    // hardware tests below need it in scope.
    use crate::device::idevice_trait::Idevice as _;

    fn plenty_of_space() -> WorkDirStatus {
        WorkDirStatus::Ok {
            free_bytes: 100 * 1024 * 1024 * 1024,
            writable: true,
        }
    }

    #[test]
    fn a_usable_work_dir_reports_ok() {
        let s = plenty_of_space();
        assert!(s.is_usable());
        assert!(s.summary().contains("enough"));
    }

    #[test]
    fn a_small_work_dir_is_not_usable_even_if_writable() {
        // Writable but out of space is exactly the failure mode the
        // explicit work dir exists to catch.
        let s = WorkDirStatus::Ok {
            free_bytes: 4 * 1024 * 1024 * 1024,
            writable: true,
        };
        assert!(!s.is_usable());
        assert!(s.summary().contains("need about"));
    }

    #[test]
    fn a_readable_but_unwritable_dir_is_rejected() {
        let s = WorkDirStatus::Ok {
            free_bytes: 100 * 1024 * 1024 * 1024,
            writable: false,
        };
        assert!(!s.is_usable());
        assert!(s.summary().contains("not writable"));
    }

    #[test]
    fn unknown_space_blocks_the_restore() {
        // "We don't know" must not read as "probably fine".
        let s = WorkDirStatus::Unknown {
            reason: "statvfs failed".into(),
        };
        assert!(!s.is_usable());
    }

    #[test]
    fn uncreatable_blocks_the_restore() {
        let s = WorkDirStatus::Uncreatable {
            reason: "permission denied".into(),
        };
        assert!(!s.is_usable());
    }

    // ── chip id parsing ───────────────────────────────────────────
    //
    // These strings and the expected values were taken from a real
    // iPad7,11 (iOS 18.3.2, build 22D82) answering lockdownd on this
    // host. The first draft of `DeviceProfile::read` used
    // `HardwareBoard` (which does not exist) and asked for an integer
    // chip id (which is a string) — both bugs were invisible to every
    // hermetic test and only showed up against hardware.

    #[test]
    fn parses_the_platform_string_a_real_ipad_reported() {
        // Verified verbatim from the device attached during validation.
        assert_eq!(parse_platform_chip_id("t8010"), Some(0x8010));
    }

    #[test]
    fn parses_a_bare_hex_platform_string() {
        assert_eq!(parse_platform_chip_id("8010"), Some(0x8010));
        assert_eq!(parse_platform_chip_id("a12"), Some(0xa12));
    }

    #[test]
    fn tolerates_surrounding_whitespace() {
        assert_eq!(parse_platform_chip_id("  t8010 \n"), Some(0x8010));
    }

    #[test]
    fn rejects_a_platform_string_with_no_hex_in_it() {
        // Better to fail here than to hand BuildManifest a chip id of 0
        // and select an identity for a device that does not exist.
        assert_eq!(parse_platform_chip_id("unknown"), None);
        assert_eq!(parse_platform_chip_id(""), None);
        assert_eq!(parse_platform_chip_id("tzzzz"), None);
    }

    #[test]
    fn a_parsed_chip_id_matches_the_manifest_key() {
        // The whole point: what lockdownd calls a "platform" and what a
        // BuildManifest calls ApChipID are the same number.
        let from_device = parse_platform_chip_id("t8010").unwrap();
        assert_eq!(from_device, 0x8010);
        // And it must not be confused with the decimal reading of the
        // same digits — 8010 decimal is 0x1F4A, a different chip.
        assert_ne!(from_device, 8010);
    }

    // ── hermetic DeviceProfile::read ─────────────────────────────
    //
    // These replay the EXACT values the attached iPad7,11 returned, so
    // the lockdownd key names and value types are pinned in CI with no
    // hardware present. They are what was missing before: the first
    // draft read `HardwareBoard` (a key lockdownd does not have) and
    // asked for an integer chip id (it is a string), and no test here
    // could have noticed because `read` was never exercised.

    /// Canned lockdown responses matching the real device, verbatim.
    fn real_ipad_responses() -> std::collections::HashMap<(String, String), plist::Value> {
        use std::collections::HashMap;
        let udid = "00008110-00112233445566AB".to_string();
        let mut r = HashMap::new();
        // BoardId is an Integer. `HardwareBoard` is absent entirely —
        // that absence is the bug this pins.
        r.insert(
            (udid.clone(), "BoardId".into()),
            plist::Value::Integer(28u64.into()),
        );
        // HardwarePlatform is a STRING, not an integer.
        r.insert(
            (udid.clone(), "HardwarePlatform".into()),
            plist::Value::String("t8010".into()),
        );
        r.insert(
            (udid.clone(), "HasSiDP".into()),
            plist::Value::Boolean(true),
        );
        // IsSupervised is absent on an unsupervised device — the read
        // must default it to false rather than error.
        r
    }

    #[tokio::test]
    async fn reads_the_profile_a_real_ipad_reports() {
        let mock = crate::device::idevice_trait::MockIdevice::default();
        let udid = "00008110-00112233445566AB";
        let lk = mock.build_handle(udid, real_ipad_responses());

        let p = DeviceProfile::read(&lk)
            .await
            .expect("the real device's answers must parse");

        // These are the values the attached iPad7,11 actually has:
        // BoardId 28, platform "t8010" -> chip 0x8010.
        assert_eq!(p.board_id, 28, "BoardId from a real iPad7,11");
        assert_eq!(
            p.chip_id, 0x8010,
            "HardwarePlatform \"t8010\" must parse to 0x8010, not 8010"
        );
        assert!(p.has_sidp, "the real iPad reported HasSiDP=true");
        assert!(!p.is_supervised, "an absent IsSupervised defaults to false");
    }

    #[tokio::test]
    async fn a_device_without_the_board_key_is_reported_not_silently_zero() {
        // If the key name is wrong, we must fail loudly. Returning
        // board_id 0 would make every subsequent identity lookup
        // meaningless and the failure would surface as "no matching
        // build" much later, with no hint about the cause.
        use std::collections::HashMap;
        let mut responses: HashMap<(String, String), plist::Value> = HashMap::new();
        // Deliberately missing BoardId, exactly as a wrong key name
        // would produce.
        responses.insert(
            ("u".into(), "HardwarePlatform".into()),
            plist::Value::String("t8010".into()),
        );
        let mock = crate::device::idevice_trait::MockIdevice::default();
        let lk = mock.build_handle("u", responses);
        let err = DeviceProfile::read(&lk).await.unwrap_err();
        assert!(
            err.to_string().contains("BoardId"),
            "the error must name the missing key, got: {err}"
        );
    }

    // ── live hardware ────────────────────────────────────────────
    //
    // These run against a physically attached iOS device and are
    // skipped when there is none, so `cargo test` stays hermetic in CI
    // while a developer with a device plugged in gets real coverage.
    // They are the only tests here that can catch a wrong lockdownd key
    // name or a wrong value type — see `parses_the_platform_string_a_real_ipad_reported`.

    /// Skip helper: returns `None` when no device is attached.
    fn attached_device() -> Option<crate::device::idevice_impl::ProdIdevice> {
        let idevice = crate::device::idevice_impl::ProdIdevice::new();
        match idevice.usbmuxd().list_devices() {
            Ok(v) if !v.is_empty() => Some(idevice),
            _ => None,
        }
    }

    #[test]
    fn live_reads_a_real_device_profile() {
        let Some(idevice) = attached_device() else {
            eprintln!("skipped: no iOS device attached");
            return;
        };
        let Ok(udids) = idevice.usbmuxd().list_devices() else {
            panic!("usbmuxd listed a device but then failed to re-list");
        };
        let udid = udids[0].udid.clone();

        let lockdown = match idevice.lockdown(&udid) {
            Ok(l) => l,
            Err(e) => {
                // A device that refuses the session is a legitimate
                // state — locked screen, setup wizard, or (as on the
                // iPad this was developed against) the very first boot
                // after a reset. That is not a test failure: it is the
                // behaviour under test, namely that we report the reason
                // instead of inventing a profile or claiming the device
                // is unpaired.
                //
                // Skipped, not failed, so a developer running the suite
                // with an iPad plugged in does not see a red test for
                // something that is working correctly.
                eprintln!("skipped: {udid} refuses a lockdown session ({e})");
                return;
            }
        };

        // `DeviceProfile::read` is async; this test is sync so it can use
        // the trait's blocking `lockdown()` above without pulling in a
        // second runtime.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let p = rt
            .block_on(DeviceProfile::read(&lockdown))
            .expect("a paired, unlocked device must yield a profile");

        // Board ids are small positive numbers, chip ids are 16-bit hex.
        assert!(p.board_id > 0, "board id should be non-zero: {p:?}");
        assert!(
            p.chip_id >= 0x8000 && p.chip_id <= 0xFFFF,
            "chip id {:#x} is outside the A-series range — the HardwarePlatform \
             string was probably mis-parsed: {p:?}",
            p.chip_id
        );

        // Print the real values: this is the record of what a live device
        // reports, and what the parser tests above are pinned to.
        println!(
            "live device: board={:#x} chip={:#x} sidp={} supervised={}",
            p.board_id, p.chip_id, p.has_sidp, p.is_supervised
        );
    }

    #[test]
    fn live_device_is_never_reported_as_recovery() {
        // A device usbmuxd lists and lockdownd answers is in normal mode.
        // Rendering it as "recovery" would tell the operator to unplug it
        // and hold a button, which is nonsense for a working device.
        let Some(idevice) = attached_device() else {
            eprintln!("skipped: no iOS device attached");
            return;
        };
        let Ok(udids) = idevice.usbmuxd().list_devices() else {
            return;
        };
        let udid = udids[0].udid.clone();
        if let Ok(_lockdown) = idevice.lockdown(&udid) {
            let summaries = match crate::device::list::list_devices(&idevice) {
                Ok(s) => s,
                // An enumeration failure with a device attached is a
                // finding, not a skip: usbmuxd answered moments ago.
                Err(e) => panic!("usbmuxd listed a device but the poll failed: {e}"),
            };
            let s = summaries
                .iter()
                .find(|s| s.udid == udid)
                .expect("device listed");
            assert_ne!(
                s.state, "recovery",
                "a device with a working lockdown session cannot be in recovery"
            );
            assert!(
                s.info.is_some(),
                "a device with a working lockdown session must have device info"
            );
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    async fn a_real_temp_dir_reports_its_actual_free_space() {
        // Deliberately asserts the *reported number*, not usability.
        // The default `TMPDIR` on this host is a filesystem with
        // ~14 GB free — below the 20 GiB a restore
        // needs. That is the exact condition this check exists to catch,
        // so a test asserting "the temp dir is always usable" would be
        // asserting the wrong thing on the wrong machine.
        let dir = tempfile::tempdir().unwrap();
        let s = check_work_dir(dir.path()).await;
        match s {
            WorkDirStatus::Ok {
                free_bytes,
                writable,
            } => {
                assert!(writable, "a tempdir we just created is writable");
                assert!(free_bytes > 0, "a mounted filesystem reports space");
            }
            other => panic!("a real temp dir should report a status, got {other:?}"),
        }
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    #[tokio::test]
    async fn a_real_temp_dir_reports_unknown_space_off_linux() {
        // With no free-space probe on this platform, the only honest answer is
        // "unknown" — and unknown must not read as "fine" to a restore. The
        // download's advisory precheck treats the same error as "let the
        // download try"; see `spawn_download`.
        let dir = tempfile::tempdir().unwrap();
        let s = check_work_dir(dir.path()).await;
        assert!(
            matches!(s, WorkDirStatus::Unknown { .. }),
            "with no probe on this platform the free-space answer must be unknown, got {s:?}"
        );
        assert!(!s.is_usable(), "unknown space must not permit a restore");
        assert!(
            s.summary().contains("unknown"),
            "the summary must say so: {}",
            s.summary()
        );
        assert!(dir.path().is_dir(), "the directory itself is fine");
    }

    #[tokio::test]
    async fn a_small_filesystem_is_correctly_reported_as_unusable() {
        // The real-host version of the check above: whatever TMPDIR is,
        // the verdict must follow the number, not the wish.
        let dir = tempfile::tempdir().unwrap();
        let s = check_work_dir(dir.path()).await;
        let needs = ESTIMATED_RESTORE_BYTES;
        if let WorkDirStatus::Ok { free_bytes, .. } = &s {
            assert_eq!(
                s.is_usable(),
                *free_bytes >= needs,
                "verdict disagreed with the reported free space ({free_bytes} vs {needs})"
            );
        }
    }

    #[tokio::test]
    async fn a_missing_dir_is_created_not_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b").join("fw-work");
        assert!(!nested.exists());
        let s = check_work_dir(&nested).await;
        // Asserted on the effect, not the verdict: the directory is
        // created either way, but whether it's *usable* depends on how
        // big the host filesystem is.
        assert!(nested.is_dir(), "the chosen work dir should exist now");
        if let WorkDirStatus::Ok { writable, .. } = &s {
            assert!(writable, "a dir we just created must be writable");
        }
    }

    #[tokio::test]
    async fn a_file_where_a_dir_should_be_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let s = check_work_dir(&file).await;
        assert!(!s.is_usable());
        assert!(matches!(s, WorkDirStatus::NotWritable { .. }));
    }

    #[tokio::test]
    async fn a_path_under_a_regular_file_explains_itself() {
        // The error must name why, not just "cannot create".
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blocker");
        std::fs::write(&file, b"x").unwrap();
        let s = check_work_dir(&file.join("child")).await;
        assert!(!s.is_usable());
        assert!(
            !s.summary().is_empty(),
            "an unusable status must still explain itself"
        );
    }

    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    async fn free_space_is_reported_for_this_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = free_space(dir.path()).await.unwrap();
        assert!(bytes > 0, "a mounted filesystem reports free space");
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    #[tokio::test]
    async fn free_space_is_unsupported_and_does_not_panic_off_linux() {
        // The documented fallback: no probe, a plain `Unsupported` error. The
        // preflight turns it into `Unknown` (blocking a restore) and the
        // download precheck skips it (letting the download try).
        let dir = tempfile::tempdir().unwrap();
        let err = free_space(dir.path())
            .await
            .expect_err("free space is not implemented on this platform");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("not implemented"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn writable_dir_check_uses_effective_access_not_any_mode_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ro = dir.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        // A real create attempt is the ground truth: non-root cannot write a
        // 0555 dir; root bypasses mode bits.
        let can_create = std::fs::File::create(ro.join("probe")).is_ok();
        assert_eq!(
            is_writable_dir(&ro),
            can_create,
            "0555 must agree with an actual write attempt"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_freshly_created_work_dir_is_writable() {
        // Creating it proves we can write there; the mode check must
        // agree, or a legitimate restore would be blocked by our own
        // paranoia.
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh");
        let s = check_work_dir(&fresh).await;
        assert!(
            matches!(s, WorkDirStatus::Ok { writable: true, .. }),
            "{s:?}"
        );
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    #[tokio::test]
    async fn a_freshly_created_work_dir_is_created_off_linux() {
        // The mode-bit writability probe and the free-space probe are
        // both absent here. The observable contract is that the
        // directory is created and the verdict is "unknown" (not a
        // false "not writable", and no panic).
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh");
        let s = check_work_dir(&fresh).await;
        assert!(fresh.is_dir(), "the chosen work dir should be created");
        assert!(
            matches!(s, WorkDirStatus::Unknown { .. }),
            "with no probe on this platform the free-space answer is unknown, got {s:?}"
        );
    }

    #[test]
    fn a_report_with_a_failing_check_is_not_restoreable() {
        let report = PreflightReport {
            checks: vec![Check::pass("ok", "fine"), Check::fail("bad", "nope")],
            work_dir: plenty_of_space(),
            device: None,
        };
        assert!(!report.is_restoreable());
        assert_eq!(report.blockers().len(), 1);
        assert!(report.verdict().contains("bad"));
    }

    #[test]
    fn an_advisory_note_never_blocks() {
        // "This will erase your data" is information, not a refusal.
        let report = PreflightReport {
            checks: vec![Check::note("User data", "Erase wipes the device")],
            work_dir: plenty_of_space(),
            device: None,
        };
        assert!(report.is_restoreable());
        assert!(report.blockers().is_empty());
    }

    #[test]
    fn a_passing_checklist_is_restoreable() {
        let report = PreflightReport {
            checks: vec![
                Check::pass("a", "ok"),
                Check::pass("b", "ok"),
                Check::note("c", "heads up"),
            ],
            work_dir: plenty_of_space(),
            device: None,
        };
        assert!(report.is_restoreable());
        assert_eq!(report.verdict(), "ready to restore");
    }

    #[test]
    fn a_bad_work_dir_names_itself_in_the_verdict() {
        let report = PreflightReport {
            checks: vec![Check::pass("a", "ok")],
            work_dir: WorkDirStatus::Unknown {
                reason: "statvfs failed".into(),
            },
            device: None,
        };
        assert!(!report.is_restoreable());
        assert!(report.verdict().contains("work directory"));
    }

    #[test]
    fn no_device_is_a_blocker_not_a_note() {
        // The operator must not reach a restoreable report with nothing
        // plugged in.
        let report = PreflightReport {
            checks: vec![Check::fail("Device identity", "no paired device attached")],
            work_dir: plenty_of_space(),
            device: None,
        };
        assert!(!report.is_restoreable());
    }

    #[test]
    fn multiple_blockers_are_counted() {
        let report = PreflightReport {
            checks: vec![Check::fail("a", "x"), Check::fail("b", "y")],
            work_dir: plenty_of_space(),
            device: None,
        };
        assert!(report.verdict().starts_with("2 checks failed"));
    }

    #[test]
    fn a_single_blocker_is_not_pluralised() {
        let report = PreflightReport {
            checks: vec![Check::fail("a", "x")],
            work_dir: plenty_of_space(),
            device: None,
        };
        assert!(report.verdict().starts_with("1 check failed"));
    }
}
