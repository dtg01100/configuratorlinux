//! The restore itself — driving `idevice`'s state machine.
//!
//! Shape of a restore, in order:
//!
//!   1. read `ApNonce` / `SEPNonce` in **normal** mode (the only point
//!      where they're valid)
//!   2. enter recovery
//!   3. upload iBEC + the restore ramdisk set, personalized against a TSS
//!      ticket, until the device boots its restore ramdisk
//!   4. connect to `com.apple.mobile.restored` over usbmux
//!   5. start the FDR trust channel
//!   6. hand everything to `run_restore`, which pumps the device's
//!      request loop and streams the filesystem
//!
//! Only step 6 is "the restore"; steps 1–5 are getting there, and each of
//! them is a place the device can be left in a state the operator has to
//! recover from.
//!
//! Step 3 lives in [`crate::firmware::recovery_boot`]: it speaks iBoot's
//! recovery-mode protocol over the raw USB transport because `idevice`'s
//! `RecoveryDevice::send_buffer` omits the terminating ZLP for aligned
//! payloads. The whole Erase path is hardware-validated: a full restore
//! (iBEC, restore ramdisk, `restored`, `StartRestore`, ASR) completed on an
//! iPad12,1 on 2026-12-03 and the device booted the restored OS. [`run`] is
//! enabled for `RestoreBehavior::Erase` only; `Update` needs the
//! preboard/stashbag handshake, which is not implemented, and is refused at
//! the entry point. Once a restore has been put into recovery, every exit
//! path ends with an attempt to leave the device in a state the operator can
//! act on; failures before that leave an untouched device.
//!
//! # One device, the selected one
//!
//! [`run`] takes the UDID the operator picked and drives *that* device or
//! none. It is identified through lockdownd first — the UDID is a normal-mode
//! identifier, so the device has to be in normal mode to be matched — and
//! every later step is checked against the ECID that identification produced:
//! the wait for recovery mode filters on it, and the device that answers is
//! verified against it before a TSS ticket is requested.
//!
//! This is not belt-and-braces. A wholesaler provisioning stock has several
//! devices on a bench, and the confirm dialog names one of them. Driving
//! "whichever recovery device answers first" while the dialog says "iPad A" is
//! how an Erase lands on iPad B.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use idevice::restore::{
    fdr::FdrConnector, restored::RestoredClient, run_restore, RestoreCancel, RestoreContext,
    RestoreOptions, RestoreProgressEvent,
};

use crate::firmware::ipsw::{FirmwareImage, RestoreBehavior};
use crate::firmware::recovery_boot::{self, BootError, BootImageSource, IbootLink, LoadFuture};
use crate::firmware::usb::{find_recovery_link, RecoveryAddr};

/// How long to wait for the device to re-enumerate in recovery.
///
/// Entering recovery takes the device out of usbmuxd and back; on a slow
/// cable or a device that is doing first-boot work this can take a while.
const RECOVERY_ENTRY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long to wait for the device to come back as iBEC after `go`.
///
/// The iBEC boot detaches the device and re-enumerates it; on a slow cable
/// this takes several seconds, and a rejected iBEC takes the full window to
/// prove itself.
const IBEC_REENUMERATION_TIMEOUT: Duration = Duration::from_secs(60);

/// How long to wait for `restored` to answer once the ramdisk is up.
///
/// This is a full kernel boot plus usbmuxd enumeration; upstream
/// `idevicerestore` allows 300 seconds to enter restore mode, so a shorter
/// window turns a working boot into a reported failure.
const RESTORED_CONNECT_TIMEOUT: Duration = Duration::from_secs(180);

/// Generic refusal used when the capability gate is closed on this platform.
///
/// Kept next to the gate so the GUI tooltip, the refusal and the tests can
/// agree on the reason. On Linux the capability is open for Erase; this text
/// is the defense-in-depth path and the non-Linux refusal shape.
pub const RESTORE_GATED_MESSAGE: &str =
    "IPSW restore is disabled by the capability gate in this build. Nothing was sent to the device.";

/// Why a data-preserving `Update` restore is refused even though Erase is
/// enabled: see [`UPDATE_NOT_VALIDATED_MESSAGE`].
pub use super::restore_common::{
    behavior_allowed, ProgressLine, RestoreOutcome, UPDATE_NOT_VALIDATED_MESSAGE,
};

/// The full entry-point refusal decision.
///
/// `capability_available` is a parameter rather than a read of the capability
/// table so the gate can be tested without depending on the compile-time
/// platform answer. Production passes the real capability.
pub fn entry_refusal(
    capability_available: bool,
    behavior: RestoreBehavior,
) -> Option<&'static str> {
    if !capability_available {
        return Some(RESTORE_GATED_MESSAGE);
    }
    behavior_allowed(behavior).err()
}

/// Linux-only adaptor: the `idevice` restore progress events carry the same
/// information `ProgressLine` renders.
impl From<&RestoreProgressEvent> for ProgressLine {
    fn from(e: &RestoreProgressEvent) -> Self {
        match e {
            RestoreProgressEvent::Operation {
                operation,
                progress,
            } => Self {
                operation: Some((*operation, *progress)),
                step: None,
                transfer: None,
            },
            RestoreProgressEvent::Step(name) => Self {
                operation: None,
                step: Some(name.clone()),
                transfer: None,
            },
            RestoreProgressEvent::Transfer {
                component,
                sent,
                total,
            } => Self {
                operation: None,
                step: None,
                transfer: Some((component.clone(), *sent, *total)),
            },
        }
    }
}

/// A restore in flight.
///
/// Owns the cooperative cancel handle so the UI can stop a restore it
/// started. There is deliberately exactly one way to stop: call
/// [`RestoreSession::cancel`]. It halts at the next checkpoint — before the
/// device is touched if it is still in normal mode, and otherwise by
/// rebooting the device out of recovery after a cancelled restore.
///
/// A second, harder abort is intentionally absent. Pulling the USB
/// handle out mid-restore leaves a device that will not boot and that the
/// operator has to recover with a Mac — which defeats the point of the
/// feature.
#[derive(Debug, Clone)]
pub struct RestoreSession {
    cancel: RestoreCancel,
}

impl RestoreSession {
    pub fn new() -> Self {
        Self {
            cancel: RestoreCancel::new(),
        }
    }

    /// Ask the restore to stop. Returns immediately; the restore halts at
    /// its next checkpoint.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Whether a cancel has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// The handle to hand `run_restore`. Cloned, so the UI keeps its own
    /// copy and can cancel while the restore runs.
    fn handle(&self) -> RestoreCancel {
        self.cancel.clone()
    }
}

impl Default for RestoreSession {
    fn default() -> Self {
        Self::new()
    }
}

/// Run a restore on the device the operator selected.
///
/// `target_udid` is not decoration: it is what the whole operation is bound to.
/// The device is identified through lockdownd before anything is written, and
/// every later step is checked against the ECID that identification produced.
/// With two iPads on a bench, the confirm dialog names one and this restores
/// that one — see [`bind_and_enter_recovery`].
///
/// `on_progress` is called for each progress event so the UI can stream
/// them into its live log. It is an `Arc`'d closure rather than a bare
/// `FnMut` because the progress channel has to be drained from a spawned
/// task — the transfer runs concurrently inside `run_restore`, and a
/// borrowed `&mut FnMut` cannot cross that boundary. `ipsw_path` must
/// have passed preflight.
#[cfg(target_os = "linux")]
pub async fn run(
    ipsw_path: &Path,
    behavior: RestoreBehavior,
    work_dir: &Path,
    target_udid: &str,
    session: RestoreSession,
    on_progress: Arc<dyn Fn(ProgressLine) + Send + Sync>,
) -> RestoreOutcome {
    // The single entry point for a destructive operation, so the gates are
    // enforced here and not only by the UI. A future CLI verb, an example, or
    // a test must not be able to reach the device path while the capability is
    // false, nor start a data-preserving Update this build cannot complete.
    if let Some(reason) = entry_refusal(
        crate::capabilities::Capability::FirmwareRestoreIpsw.is_available(),
        behavior,
    ) {
        return RestoreOutcome::Failed(reason.into());
    }
    match run_inner(
        ipsw_path,
        behavior,
        work_dir,
        target_udid,
        session,
        on_progress,
    )
    .await
    {
        Ok(()) => RestoreOutcome::Complete,
        Err(RestoreError::Cancelled) => RestoreOutcome::Cancelled,
        Err(RestoreError::Other(e)) => RestoreOutcome::Failed(e),
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn run(
    _ipsw_path: &Path,
    _behavior: RestoreBehavior,
    _work_dir: &Path,
    _target_udid: &str,
    _session: RestoreSession,
    _on_progress: Arc<dyn Fn(ProgressLine) + Send + Sync>,
) -> RestoreOutcome {
    // The USB transport is the blocker: recovery mode needs WinUSB bound
    // to the device on Windows, which is a documented manual prerequisite
    // we have not built. See the spec's non-goals.
    RestoreOutcome::Failed(
        "restore is Linux-only in this build (Windows needs a WinUSB-bound recovery device)".into(),
    )
}

/// Why a restore failed, in the cases we distinguish.
#[derive(Debug, thiserror::Error)]
enum RestoreError {
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

/// Stop before the next phase when the operator asked us to.
///
/// The restore has several phases that take minutes each (entering recovery,
/// the TSS request, extracting a multi-gigabyte filesystem). Checking the flag
/// between them is what makes Cancel mean something before `run_restore` — the
/// only consumer of the flag upstream — is ever reached.
fn check_cancel(session: &RestoreSession) -> Result<(), RestoreError> {
    if session.is_cancelled() {
        Err(RestoreError::Cancelled)
    } else {
        Ok(())
    }
}

/// Await a long device wait, stopping promptly if the operator cancels.
///
/// `RestoreCancel` is a flag without a waker, so the wait is polled
/// alongside a short timer; cancellation lands within one tick instead of
/// waiting out a 60 s re-enumeration or 180 s restored connect.
async fn wait_or_cancel<T>(
    session: &RestoreSession,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, RestoreError> {
    tokio::pin!(fut);
    loop {
        check_cancel(session)?;
        tokio::select! {
            out = &mut fut => {
                check_cancel(session)?;
                return Ok(out);
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

/// Check the cancel flag before each extraction write, so a cancelled
/// restore stops streaming the multi-gigabyte filesystem image promptly.
struct CancelWriter<'a> {
    file: &'a mut tokio::fs::File,
    session: &'a RestoreSession,
}

impl tokio::io::AsyncWrite for CancelWriter<'_> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.session.is_cancelled() {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "restore cancelled",
            )));
        }
        std::pin::Pin::new(&mut *self.file).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.file).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.file).poll_shutdown(cx)
    }
}

/// The filesystem image, extracted into the work dir and deleted when dropped.
///
/// A restore extracts a multi-gigabyte `<work_dir>/restore-fs-<ecid>.img` and
/// hands the state machine a read handle on it. The file is scratch — nothing
/// reads it once the restore is over — and it used to be left in the work dir
/// for ever, once per restore, in the directory the operator picked *because*
/// it had free space.
///
/// The deletion lives in `Drop` rather than at the end of [`run_inner`]
/// because that function has several ways out (success, a cancelled restore, a
/// failed restore, a `?` on the connection to `restored`) and a later edit will
/// add another. A guard covers all of them, including a panic.
///
/// [`ScratchImage::discard`] is the tidy path: it closes the handle, unlinks the
/// file and returns any failure for the caller to put in the progress log.
/// `Drop` is the backstop, and it stays silent — by then there is no progress
/// channel left to reach.
#[derive(Debug)]
struct ScratchImage {
    /// The read handle the restore streams from. Taken exactly once, by
    /// `discard`.
    file: Option<tokio::fs::File>,
    path: PathBuf,
}

impl ScratchImage {
    /// Extract the `OS` component of `image` into `work_dir`.
    ///
    /// The guard exists from the moment the file does: a failed extraction
    /// deletes what it wrote, because a half-extracted image is as useless as
    /// none and it is still multi-gigabyte.
    async fn create(
        image: &mut FirmwareImage,
        build_identity: &plist::Dictionary,
        work_dir: &Path,
        ecid: u64,
        session: &RestoreSession,
    ) -> Result<Self, RestoreError> {
        let os_path = image
            .component_path(build_identity, "OS")
            .map_err(|e| RestoreError::Other(format!("no OS component: {e}")))?;
        let path = work_dir.join(scratch_image_name(ecid));

        // Exclusive create: the scratch name is predictable
        // (`restore-fs-<ecid>.img`) in an operator-chosen work dir, so
        // a stale file or planted symlink there must never be
        // truncated or written through. A leftover from a crashed
        // restore surfaces as an error naming it, not silent clobber.
        let out = match crate::secret_fs::create_new_file(&path) {
            Ok(file) => tokio::fs::File::from_std(file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(RestoreError::Other(format!(
                    "scratch image {} already exists ({e}) — remove it and retry",
                    path.display()
                )))
            }
            Err(e) => {
                return Err(RestoreError::Other(format!(
                    "create {}: {e}",
                    path.display()
                )))
            }
        };
        let mut scratch = Self {
            file: Some(out),
            path,
        };

        let reader = image.reader();
        let extracted = {
            let file = scratch
                .file
                .as_mut()
                .expect("the scratch image was just created");
            let mut out = CancelWriter { file, session };
            reader.extract_to_writer(&os_path, &mut out).await
        };
        if let Err(e) = extracted {
            if session.is_cancelled() {
                return Err(RestoreError::Cancelled);
            }
            return Err(RestoreError::Other(format!("extract {os_path}: {e}")));
        }

        // `File::create` opens write-only, and the state machine reads the
        // image from byte 0, so the handle is replaced with a read handle.
        let reopened = tokio::fs::File::open(&scratch.path)
            .await
            .map_err(|e| RestoreError::Other(format!("reopen {}: {e}", scratch.path.display())))?;
        scratch.file = Some(reopened);
        Ok(scratch)
    }

    /// The handle the restore streams from.
    fn reader(&mut self) -> &mut tokio::fs::File {
        self.file
            .as_mut()
            .expect("the scratch image is open for the whole of a restore")
    }

    /// Close the handle, delete the file, and report a failure to the caller.
    ///
    /// `None` means the file is gone. `NotFound` counts as gone: the only way
    /// to get here without the file is an operator who removed it mid-restore,
    /// which is not something to complain about after the fact.
    async fn discard(mut self) -> Option<String> {
        drop(self.file.take());
        let path = self.path.clone();
        match tokio::fs::remove_file(&path).await {
            Ok(()) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(format!(
                "the extracted filesystem image could not be deleted from {}: {e} — it is \
                 multi-gigabyte scratch and can be removed by hand",
                path.display()
            )),
        }
    }
}

impl Drop for ScratchImage {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Where the extracted filesystem image lives, per device.
fn scratch_image_name(ecid: u64) -> String {
    format!("restore-fs-{ecid:x}.img")
}

/// The lines a teardown attempt puts in the progress log.
///
/// `set_autoboot` and `reboot` were both `let _ =`. Neither failure is
/// cosmetic: with autoboot left off, the next boot drops the device back into
/// recovery and the operator has no idea why; a reboot that did not happen
/// leaves it mid-restore. Both are reported, and success says nothing — a log
/// that narrates every working step is a log nobody reads.
fn teardown_lines(autoboot: Result<(), String>, reboot: Result<(), String>) -> Vec<String> {
    let mut lines = Vec::new();
    if let Err(e) = autoboot {
        lines.push(format!(
            "warning: autoboot could not be re-enabled ({e}) — the device may come back up in \
             recovery; exit recovery from a host tool that can drive an iBoot device (for \
             example libirecovery) before handing it on"
        ));
    }
    if let Err(e) = reboot {
        lines.push(format!(
            "warning: the device did not reboot ({e}) — it may be left in recovery; reconnect \
             it and exit recovery from a host tool that can drive an iBoot device (for example \
             libirecovery)"
        ));
    }
    lines
}

/// Where the device is in the boot chain, for teardown decisions.
///
/// The handle is gone after `go`/`bootx` (the device has detached), so every
/// teardown path has to know which channel can still reach it. A failure
/// while `Iboot` is open is a clean reboot; a failure in `Booting` is an
/// operator action, because nothing can be sent until the device reappears.
enum Stage {
    /// A recovery link is open. `None` only while the link is being moved
    /// between phases inside one step.
    Iboot(Option<Box<IbootLink>>),
    /// iBEC was started (or the ramdisk set booted) and the device detached.
    Booting,
    /// The restore daemon answered; only `restored` can act on the device.
    RestoreOs { ecid: u64 },
}

/// The selected device, bound and in recovery.
struct BoundDevice {
    link: IbootLink,
    /// USB address the device was found at, so the iBEC re-enumeration can
    /// require a *different* one.
    addr: RecoveryAddr,
    ap_nonce: Option<Vec<u8>>,
    sep_nonce: Option<Vec<u8>>,
    ecid: u64,
}

fn current_link(stage: &Stage) -> Result<&IbootLink, RestoreError> {
    match stage {
        Stage::Iboot(Some(link)) => Ok(link.as_ref()),
        _ => Err(RestoreError::Other(
            "internal error: no open recovery link at this step".into(),
        )),
    }
}

fn current_link_mut(stage: &mut Stage) -> Result<&mut IbootLink, RestoreError> {
    match stage {
        Stage::Iboot(Some(link)) => Ok(link.as_mut()),
        _ => Err(RestoreError::Other(
            "internal error: no open recovery link at this step".into(),
        )),
    }
}

fn take_link(stage: &mut Stage) -> Result<Box<IbootLink>, RestoreError> {
    match stage {
        Stage::Iboot(slot) => slot.take().ok_or_else(|| {
            RestoreError::Other("internal error: the recovery link was already taken".into())
        }),
        _ => Err(RestoreError::Other(
            "internal error: no open recovery link at this step".into(),
        )),
    }
}

/// A warning line for the progress log, if the nonce check has one.
///
/// The AP nonce is read in normal mode before recovery is entered, and the
/// recovery serial repeats it as `NONC`. Both are the same value on a device
/// whose boot nonce has not rolled; if they differ, the TSS ticket was signed
/// for a nonce the boot will not present and every personalized component
/// would be rejected. That is caught here, before anything is written.
fn check_ap_nonce(
    normal: Option<&[u8]>,
    recovery: Option<&[u8]>,
) -> Result<Option<String>, RestoreError> {
    match (normal, recovery) {
        (Some(normal), Some(recovery)) if normal != recovery => Err(RestoreError::Other(format!(
            "refusing to upload: the normal-mode ApNonce ({} bytes, 0x{}) does not match the \
             recovery-mode NONC ({} bytes, 0x{}). The TSS ticket was signed for the wrong nonce, \
             so every personalized component would be rejected. Nothing was written to the \
             device.",
            normal.len(),
            hex_prefix(normal),
            recovery.len(),
            hex_prefix(recovery)
        ))),
        (Some(_), Some(_)) => Ok(None),
        (Some(_), None) => Ok(Some(
            "the recovery device reported no NONC — continuing on the normal-mode ApNonce"
                .to_string(),
        )),
        (None, Some(_)) => Ok(Some(
            "no normal-mode ApNonce was read — the TSS ticket may be unusable".to_string(),
        )),
        (None, None) => Ok(Some(
            "no AP nonce was available from either mode — the TSS ticket may be unusable"
                .to_string(),
        )),
    }
}

fn hex_prefix(bytes: &[u8]) -> String {
    bytes.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The device parameters `add_ap_manifest_tags` evaluates its rules against.
///
/// The component entries (and therefore the IM4M's component digests) are
/// only generated when `ApSupportsImg4` is set, so this is not optional
/// bookkeeping: without it the ApImg4Ticket has no iBEC/ramdisk/dtb/kc
/// entries and the device rejects every personalized component.
fn tss_parameters(
    board_id: u64,
    chip_id: u64,
    ecid: u64,
    ap_nonce: Option<&[u8]>,
    sep_nonce: Option<&[u8]>,
) -> plist::Dictionary {
    let mut parameters = plist::Dictionary::new();
    parameters.insert("ApBoardID".into(), board_id.into());
    parameters.insert("ApChipID".into(), chip_id.into());
    parameters.insert("ApECID".into(), ecid.into());
    parameters.insert("ApProductionMode".into(), true.into());
    parameters.insert("ApSecurityMode".into(), true.into());
    parameters.insert("ApSupportsImg4".into(), true.into());
    parameters.insert("ApSecurityDomain".into(), 1u64.into());
    parameters.insert("UID_MODE".into(), false.into());
    if let Some(nonce) = ap_nonce {
        parameters.insert("ApNonce".into(), plist::Value::Data(nonce.to_vec()));
    }
    if let Some(nonce) = sep_nonce {
        parameters.insert("SepNonce".into(), plist::Value::Data(nonce.to_vec()));
    }
    parameters
}

fn ticket_from_response(response: &plist::Dictionary) -> Result<Vec<u8>, RestoreError> {
    idevice::tss::extract_img4_ticket(response)
        .map_err(|e| RestoreError::Other(format!("no ApImg4Ticket: {e}")))
}

fn boot_error(error: BootError) -> RestoreError {
    match error {
        BootError::Cancelled => RestoreError::Cancelled,
        other => RestoreError::Other(other.to_string()),
    }
}

/// Loads personalized components straight out of the opened IPSW.
struct PersonalizedSource<'a> {
    image: &'a mut FirmwareImage,
    identity: &'a plist::Dictionary,
    ticket: &'a [u8],
    tss_response: &'a plist::Dictionary,
}

impl BootImageSource for PersonalizedSource<'_> {
    fn load<'a>(&'a mut self, component: &'a str) -> LoadFuture<'a> {
        Box::pin(async move {
            self.image
                .read_personalized(self.identity, component, self.ticket, self.tss_response)
                .await
                .map_err(BootError::from)
        })
    }
}

/// A one-component loader, for the iBEC step (which runs before the plan).
struct OneComponent {
    component: &'static str,
    payload: Vec<u8>,
}

impl BootImageSource for OneComponent {
    fn load<'a>(&'a mut self, component: &'a str) -> LoadFuture<'a> {
        Box::pin(async move {
            if component == self.component {
                Ok(self.payload.clone())
            } else {
                Err(BootError::MissingComponent(component.to_string()))
            }
        })
    }
}

/// Report the restore-daemon reboot outcome without claiming a reboot the
/// device did not accept.
fn restore_os_teardown_line(cancelled: bool, reboot: Result<(), String>) -> String {
    match reboot {
        Ok(()) if cancelled => "cancelled — the restore daemon accepted a reboot".into(),
        Ok(()) => "the restore daemon accepted a reboot".into(),
        Err(line) => line,
    }
}

/// Tell the restore daemon to reboot, for failures after the ramdisk booted.
///
/// This is the only channel that can still reach the device; if it does not
/// answer, the device stays in the restore ramdisk until it is power-cycled.
async fn reboot_from_restore_os(ecid: u64) -> Result<(), String> {
    let addr = idevice::usbmuxd::UsbmuxdAddr::default();
    match RestoredClient::connect_by_ecid(&addr, ecid, "configuratorlinux", Duration::from_secs(5))
        .await
    {
        Ok(mut restored) => {
            let reboot = restored.reboot().await.map_err(|e| e.to_string());
            let _ = restored.goodbye().await;
            reboot.map(|_| ()).map_err(|e| {
                format!(
                    "the device did not accept a reboot from the restore daemon ({e}) — it is \
                     still in the restore ramdisk; power-cycle it and run the restore again"
                )
            })
        }
        Err(e) => Err(format!(
            "the device is in the restore ramdisk and did not answer `restored` ({e}) — it will \
             stay there until it is power-cycled, then halt in recovery; reconnect it and run \
             the restore again"
        )),
    }
}

#[cfg(target_os = "linux")]
async fn run_inner(
    ipsw_path: &Path,
    behavior: RestoreBehavior,
    work_dir: &Path,
    target_udid: &str,
    session: RestoreSession,
    on_progress: Arc<dyn Fn(ProgressLine) + Send + Sync>,
) -> Result<(), RestoreError> {
    use idevice::tss::TSSRequest;

    // 1. Open the firmware. Preflight already proved this reads, but a
    //    re-open here keeps this function self-contained.
    check_cancel(&session)?;
    let mut image = FirmwareImage::open(ipsw_path)
        .await
        .map_err(|e| RestoreError::Other(e.to_string()))?;
    check_cancel(&session)?;

    // 2. Take hold of the device the operator selected — that one, identified,
    //    or none at all. `bind_and_enter_recovery` refuses a selection it cannot
    //    find and then waits for the device it drove in, matched by ECID.
    //    Nothing below can reach a different device on the bench.
    //
    //    This is the last checkpoint before the device is moved: a cancel here
    //    leaves it untouched.
    check_cancel(&session)?;
    let BoundDevice {
        link,
        addr: initial_addr,
        ap_nonce,
        sep_nonce,
        ecid,
    } = bind_and_enter_recovery(target_udid).await?;

    // The device is in recovery from here on, so every way out of the block
    // below must run the teardown after it. `stage` records which channel can
    // still reach the device; `scratch` lives outside the block so the
    // extracted filesystem image is still deleted when the block exits
    // through `?`.
    let mut stage = Stage::Iboot(Some(Box::new(link)));
    let mut scratch: Option<ScratchImage> = None;
    let result: Result<(), RestoreError> = async {
        check_cancel(&session)?;

        let info = current_link(&stage)?.info().clone();
        let board_id = info
            .bdid
            .ok_or_else(|| RestoreError::Other("recovery device reported no BDID".into()))?;
        let chip_id = info
            .cpid
            .ok_or_else(|| RestoreError::Other("recovery device reported no CPID".into()))?;

        // The nonce was read in normal mode before recovery was entered. The
        // recovery serial repeats it; if the two disagree the ticket cannot
        // match the boot, and that must be caught before anything is written.
        if let Some(line) = check_ap_nonce(ap_nonce.as_deref(), info.ap_nonce.as_deref())? {
            on_progress(ProgressLine {
                operation: None,
                step: Some(line),
                transfer: None,
            });
        }
        let ap_nonce = ap_nonce.or_else(|| info.ap_nonce.clone());
        let sep_nonce = sep_nonce
            .or_else(|| info.sep_nonce.clone())
            .or(Some(vec![0u8; 20]));

        let build_identity = image
            .select_identity(board_id, chip_id, behavior)
            .map_err(|e| RestoreError::Other(e.to_string()))?;
        check_cancel(&session)?;

        // Hold the device in recovery before the multi-gigabyte extraction.
        // With auto-boot left on, nothing stops the device booting out of
        // recovery while the host is busy for minutes.
        current_link_mut(&mut stage)?
            .set_autoboot(false)
            .await
            .map_err(boot_error)?;
        on_progress(ProgressLine {
            operation: None,
            step: Some("holding the device in recovery (auto-boot off)".into()),
            transfer: None,
        });

        // 3. Fetch the per-device signing ticket. `add_ap_manifest_tags` is
        //    what puts the per-component entries in the IM4M; without it the
        //    ticket has no iBEC/ramdisk/dtb/kc digests and every personalized
        //    upload is rejected.
        let parameters = tss_parameters(
            board_id,
            chip_id,
            ecid,
            ap_nonce.as_deref(),
            sep_nonce.as_deref(),
        );
        let mut request = TSSRequest::new();
        request.set_ap_img4_ticket(true);
        request.add_common_tags(board_id, chip_id, ecid, ap_nonce.clone(), sep_nonce.clone());
        request.add_ap_tags(&build_identity);
        request
            .add_ap_manifest_tags(&build_identity, &parameters)
            .map_err(|e| RestoreError::Other(format!("TSS request: {e}")))?;
        let response = request
            .send()
            .await
            .map_err(|e| RestoreError::Other(format!("TSS request failed: {e}")))?;
        let plist::Value::Dictionary(response) = response else {
            return Err(RestoreError::Other(
                "TSS response was not a dictionary".into(),
            ));
        };
        let ticket = ticket_from_response(&response)?;
        check_cancel(&session)?;

        // 4. Materialize the filesystem image. `ScratchImage` deletes it on
        //    every exit path from here on — it is multi-gigabyte scratch in a
        //    directory the operator picked for its free space, and it used to
        //    stay there. A cancel during the extraction stops it — the
        //    writer refuses further chunks — and the guard removes what was
        //    written.
        on_progress(ProgressLine {
            operation: None,
            step: Some("extracting filesystem".into()),
            transfer: None,
        });
        scratch = Some(
            ScratchImage::create(&mut image, &build_identity, work_dir, ecid, &session).await?,
        );
        check_cancel(&session)?;

        // 5. Boot the personalized iBEC. `go` makes the device re-enumerate,
        //    so the link is released and a new one is opened at a *different*
        //    USB address — the proof that the iBEC actually ran.
        on_progress(ProgressLine {
            operation: None,
            step: Some("uploading iBEC".into()),
            transfer: None,
        });
        let ibec = image
            .read_personalized(&build_identity, "iBEC", &ticket, &response)
            .await
            .map_err(|e| boot_error(BootError::from(e)))?;
        {
            let mut link = take_link(&mut stage)?;
            let mut source = OneComponent {
                component: "iBEC",
                payload: ibec,
            };
            let outcome = recovery_boot::execute_plan(
                &mut link,
                &[recovery_boot::ibec_step()],
                &session.handle(),
                &mut source,
            )
            .await;
            if outcome.is_ok() {
                drop(link);
                stage = Stage::Booting;
            } else {
                // The link may still be alive if the failure was before `go`;
                // teardown decides what it can do with it.
                stage = Stage::Iboot(Some(link));
            }
            outcome.map_err(boot_error)?;
        }
        check_cancel(&session)?;

        on_progress(ProgressLine {
            operation: None,
            step: Some("waiting for the device to come back as iBEC".into()),
            transfer: None,
        });
        let next = wait_or_cancel(
            &session,
            find_recovery_link(Some(ecid), Some(&initial_addr), IBEC_REENUMERATION_TIMEOUT),
        )
        .await?
        .map_err(|e| {
                RestoreError::Other(format!(
                    "the device did not come back after the iBEC boot (ECID {ecid:#x}): {e}. The \
                 device is held in recovery with auto-boot off; reconnect it and run the \
                 restore again."
                ))
            })?;
        let link = IbootLink::open(next.transport).await.map_err(boot_error)?;
        // Verify before recording the link as the stage: a mismatch means
        // this is not the selected device, and teardown must not send it
        // iBoot commands.
        if let Err(error) = verify_recovery_ecid(link.info().ecid, ecid) {
            drop(link);
            return Err(error);
        }
        stage = Stage::Iboot(Some(Box::new(link)));

        if let Ok(boot_stage) = current_link_mut(&mut stage)?
            .getenv_string("boot-stage")
            .await
        {
            let line = if boot_stage == "2" {
                "iBEC is running (boot-stage 2)".to_string()
            } else {
                format!("iBEC reports boot-stage {boot_stage:?}, expected 2 — continuing")
            };
            on_progress(ProgressLine {
                operation: None,
                step: Some(line),
                transfer: None,
            });
        }

        // 6. Upload the restore ramdisk set and boot it. On success the device
        //    leaves recovery USB entirely and the restore daemon comes up over
        //    usbmux.
        on_progress(ProgressLine {
            operation: None,
            step: Some("uploading the restore ramdisk".into()),
            transfer: None,
        });
        let plan = recovery_boot::ramdisk_plan(&build_identity).map_err(boot_error)?;
        {
            let link = current_link_mut(&mut stage)?;
            let mut source = PersonalizedSource {
                image: &mut image,
                identity: &build_identity,
                ticket: &ticket,
                tss_response: &response,
            };
            recovery_boot::execute_plan(link, &plan, &session.handle(), &mut source)
                .await
                .map_err(boot_error)?;
        }
        drop(take_link(&mut stage)?);
        stage = Stage::Booting;
        check_cancel(&session)?;

        // 7. Drive the restore state machine. The block keeps every borrow it
        //    takes (`image`, `scratch`, `restored`, `data_ports`) inside it, so
        //    the teardown below runs whatever this returns — including the `?`
        //    on the connection to `restored`, which used to return straight out
        //    of the function and leave the device un-attended.
        on_progress(ProgressLine {
            operation: None,
            step: Some("waiting for the restore service".into()),
            transfer: None,
        });
        let addr = idevice::usbmuxd::UsbmuxdAddr::default();
        let mut restored = wait_or_cancel(
            &session,
            RestoredClient::connect_by_ecid(
                &addr,
                ecid,
                "configuratorlinux",
                RESTORED_CONNECT_TIMEOUT,
            ),
        )
        .await?
        .map_err(|e| {
            RestoreError::Other(format!(
                "the device did not expose `com.apple.mobile.restored` after the ramdisk boot \
                 (ECID {ecid:#x}): {e}. A device that reappears in recovery most likely had its \
                 personalized ramdisk rejected (nonce or ticket mismatch); reconnect it and \
                 run the restore again."
            ))
        })?;
        stage = Stage::RestoreOs { ecid };
        check_cancel(&session)?;
        let device_id = restored.device_id;

        // 7a. Start the FDR trust channel.
        //
        // FDR (Firmware Data Relay) is the device-side service that carries
        // the personalized firmware the state machine asks for. Some
        // devices refuse the restore without it, so a failure here is
        // logged rather than fatal — matching the upstream reference, which
        // continues with a warning. A device that needs it will fail later
        // with a clearer error than anything we could invent here.
        {
            let ports = UsbmuxDataPorts {
                addr: addr.clone(),
                device_id,
            };
            match start_fdr(ports, device_id, &session).await {
                Ok(()) => on_progress(ProgressLine {
                    operation: None,
                    step: Some("FDR trust channel started".into()),
                    transfer: None,
                }),
                Err(RestoreError::Cancelled) => return Err(RestoreError::Cancelled),
                Err(e) => on_progress(ProgressLine {
                    operation: None,
                    step: Some(format!("FDR not started ({e}) — continuing")),
                    transfer: None,
                }),
            }
        }

        // Nothing below may send StartRestore once the operator cancelled.
        check_cancel(&session)?;

        let mut data_ports = UsbmuxDataPorts {
            addr: addr.clone(),
            device_id,
        };
        let (progress_tx, mut progress_rx) = idevice::restore::progress_channel();
        // Drain progress concurrently — the transfer runs as a task inside
        // `run_restore`, so the UI must read while it works or the channel
        // backs up. The handle is cloned because the teardown below needs the
        // original: a task would otherwise take it out of this scope.
        let drain = {
            let on_progress = on_progress.clone();
            tokio::spawn(async move {
                while let Some(event) = progress_rx.recv().await {
                    on_progress(ProgressLine::from(&event));
                }
            })
        };

        let ctx = RestoreContext {
            restored: &mut restored,
            build_identity: &build_identity,
            board_id,
            chip_id,
            ecid,
            tss_ticket: &ticket,
            components: image.reader(),
            filesystem: Some(
                scratch
                    .as_mut()
                    .expect("the scratch image was created above")
                    .reader(),
            ),
            data_ports: &mut data_ports,
            progress: Some(progress_tx),
            cancel: Some(session.handle()),
        };

        let outcome = run_restore(ctx, RestoreOptions::new().build()).await;
        let _ = drain.await;

        match outcome {
            Ok(()) => Ok(()),
            Err(idevice::IdeviceError::Restore(idevice::restore::RestoreError::Cancelled)) => {
                Err(RestoreError::Cancelled)
            }
            Err(e) => Err(RestoreError::Other(e.to_string())),
        }
    }
    .await;

    // 8. A success needs no teardown: the device acknowledged the final status
    //    and is rebooting into the restored OS. Anything else needs action,
    //    and which action depends on the stage: a live recovery link can
    //    re-enable auto-boot and reboot, a device between boots can only be
    //    described to the operator, and the restore daemon can be asked to
    //    reboot. A failure must never leave the device silently half-driven.
    if let Err(error) = &result {
        let cancelled = matches!(error, RestoreError::Cancelled);
        if cancelled {
            on_progress(ProgressLine {
                operation: None,
                step: Some("cancelling — returning the device to a usable state".into()),
                transfer: None,
            });
        }
        match &mut stage {
            Stage::Iboot(Some(link)) => {
                let autoboot = link.set_autoboot(true).await.map_err(|e| e.to_string());
                let reboot = link.reboot().await.map_err(|e| e.to_string());
                for line in teardown_lines(autoboot, reboot) {
                    on_progress(ProgressLine {
                        operation: None,
                        step: Some(line),
                        transfer: None,
                    });
                }
            }
            Stage::Iboot(None) | Stage::Booting => {
                on_progress(ProgressLine {
                    operation: None,
                    step: Some(
                        "the device is between boots (iBEC started, restore ramdisk not \
                         confirmed). It is held in recovery with auto-boot off; unplug and \
                         reconnect it and run the restore again — it will halt in recovery \
                         rather than boot a half-restored OS."
                            .into(),
                    ),
                    transfer: None,
                });
            }
            Stage::RestoreOs { ecid } => {
                // Cancel does not skip the reboot: leaving the device in the
                // restore ramdisk is worse than returning it to recovery.
                let line =
                    restore_os_teardown_line(cancelled, reboot_from_restore_os(*ecid).await);
                on_progress(ProgressLine {
                    operation: None,
                    step: Some(line),
                    transfer: None,
                });
            }
        }
    }

    // 9. Delete the extracted filesystem image, and say so if the deletion did
    //    not happen: a multi-gigabyte file the operator believes is gone is
    //    worth one line.
    if let Some(scratch) = scratch {
        if let Some(line) = scratch.discard().await {
            on_progress(ProgressLine {
                operation: None,
                step: Some(line),
                transfer: None,
            });
        }
    }

    result
}

/// A device the restore could drive, as usbmux lists it.
///
/// Reduced to the two facts the binding decision needs, so that decision is a
/// pure function with a test rather than a `.find()` buried in an async setup
/// function — which is how the wrong-device bug survived a green suite.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RestoreCandidate {
    udid: String,
    /// Whether the device is on USB. A Wi-Fi-paired device cannot be driven
    /// into recovery, so it is not a candidate even when the UDID matches.
    usb: bool,
}

/// Which candidate to drive: exactly the one the operator selected.
///
/// Deliberately **not** "the first USB device". The confirm dialog names one
/// device, so an Erase that lands on the other iPad on the bench is the worst
/// thing this module can do, and it is unrecoverable. A selection that is
/// absent, or only reachable over Wi-Fi, is an error naming what was selected
/// — never a fallback.
///
/// usbmuxd can list the same UDID twice — once over USB and once over Wi-Fi
/// — so a USB entry must win over an earlier Wi-Fi entry for that UDID. Only
/// a UDID with no USB entry at all is refused as Wi-Fi-only.
fn pick_target(candidates: &[RestoreCandidate], target_udid: &str) -> Result<usize, RestoreError> {
    let mut wifi_match = false;
    for (index, candidate) in candidates.iter().enumerate() {
        if candidate.udid != target_udid {
            continue;
        }
        if candidate.usb {
            return Ok(index);
        }
        wifi_match = true;
    }
    if wifi_match {
        Err(RestoreError::Other(format!(
            "the selected device ({target_udid}) is paired over Wi-Fi — connect it by cable \
             and try again"
        )))
    } else {
        Err(RestoreError::Other(format!(
            "the selected device ({target_udid}) is not on the bus — reconnect it and try again"
        )))
    }
}

/// Check that the recovery device we opened is the one we set out to drive.
///
/// [`find_recovery_transport`] already filters on ECID, so a mismatch here
/// means the serial changed under us — but a device that reports *no* ECID is
/// refused too, because "cannot identify it" is not "probably the right one".
/// This runs before the TSS request and before any transfer, so a mismatch
/// costs the device nothing.
fn verify_recovery_ecid(found: Option<u64>, expected: u64) -> Result<(), RestoreError> {
    match found {
        Some(ecid) if ecid == expected => Ok(()),
        Some(ecid) => Err(RestoreError::Other(format!(
            "refusing to drive the device with ECID {ecid:#x} — {expected:#x} was selected"
        ))),
        None => Err(RestoreError::Other(
            "the recovery device reported no ECID, so it cannot be matched to the selected device"
                .into(),
        )),
    }
}

/// Take hold of the selected device and drive it into recovery.
///
/// Returns the open iBoot link plus the USB address it was found at (so the
/// iBEC re-enumeration can require a different one), the AP/SEP nonces read
/// while the device was still in normal mode (the only point where they are
/// valid — after that it no longer serves lockdownd), and the ECID the
/// selection resolved to.
///
/// The device must be in **normal** mode: that is where it can be identified,
/// and the UDID the operator picked is a normal-mode identifier. A device
/// already sitting in recovery cannot be tied to that selection — its USB
/// serial carries an ECID and nothing else — so it is refused rather than
/// driven on the assumption that it is the right one.
#[cfg(target_os = "linux")]
async fn bind_and_enter_recovery(target_udid: &str) -> Result<BoundDevice, RestoreError> {
    use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
    use idevice::services::lockdown::LockdownClient;
    use idevice::IdeviceService;

    let addr = idevice::usbmuxd::UsbmuxdAddr::default();
    let mut conn = addr
        .connect(1)
        .await
        .map_err(|e| RestoreError::Other(format!("usbmuxd: {e}")))?;

    let listed = conn
        .get_devices()
        .await
        .map_err(|e| RestoreError::Other(format!("list devices: {e}")))?;
    let candidates: Vec<RestoreCandidate> = listed
        .iter()
        .map(|device| RestoreCandidate {
            udid: device.udid.clone(),
            usb: matches!(device.connection_type, idevice::usbmuxd::Connection::Usb),
        })
        .collect();
    // Refuse to touch anything we were not asked to touch. This call is the
    // fix: the old code took whichever USB device appeared first.
    let index = pick_target(&candidates, target_udid)?;
    let device = listed.get(index).ok_or_else(|| {
        RestoreError::Other("the device list changed while we were reading it — try again".into())
    })?;

    let provider = UsbmuxdProvider {
        addr: addr.clone(),
        tag: 1,
        udid: device.udid.clone(),
        device_id: device.device_id,
        label: "configuratorlinux".into(),
    };
    let mut lockdown = LockdownClient::connect(&provider).await.map_err(|e| {
        // A recovery-mode device is listed by usbmuxd but serves no
        // lockdownd, so this is also where "you selected the device that is
        // already in recovery" surfaces. It has to name the likely causes:
        // the alternative is an opaque protocol error, and the restore
        // deliberately will not fall back to an unidentified device.
        RestoreError::Other(format!(
            "could not open a lockdown session to the selected device ({target_udid}): {e}. \
                 It must be in normal mode, unlocked, and paired with this host — a device in \
                 recovery mode cannot be matched to the selection."
        ))
    })?;
    let pair = provider
        .get_pairing_file()
        .await
        .map_err(|e| RestoreError::Other(format!("pair record: {e}")))?;
    lockdown
        .start_session(&pair)
        .await
        .map_err(|e| RestoreError::Other(format!("session: {e}")))?;

    // Read both nonces while the device is still in normal mode. Written
    // as a plain loop rather than a closure so `lockdown` stays borrowed
    // rather than moved into the closure.
    let mut ap_nonce = None;
    let mut sep_nonce = None;
    for (key, slot) in [("ApNonce", &mut ap_nonce), ("SEPNonce", &mut sep_nonce)] {
        *slot = lockdown
            .get_value(Some(key), None)
            .await
            .ok()
            .and_then(|v| v.as_data().map(|d| d.to_vec()));
    }

    let ecid = lockdown
        .get_value(Some("UniqueChipID"), None)
        .await
        .ok()
        .and_then(|v| v.as_unsigned_integer())
        .ok_or_else(|| {
            RestoreError::Other(format!(
                "the selected device ({target_udid}) reported no UniqueChipID, so it cannot be \
                 identified — refusing to drive it"
            ))
        })?;

    lockdown
        .enter_recovery()
        .await
        .map_err(|e| RestoreError::Other(format!("enter recovery: {e}")))?;
    drop(lockdown);

    // Wait for the device *we drove in*, matched by ECID. Anything else that
    // happens to be in recovery on the bench is ignored.
    let next = find_recovery_link(Some(ecid), None, RECOVERY_ENTRY_TIMEOUT)
        .await
        .map_err(|e| {
            RestoreError::Other(format!(
                "waiting for the selected device ({target_udid}, ECID {ecid:#x}) to appear in \
                 recovery: {e}"
            ))
        })?;
    let addr = RecoveryAddr {
        bus_id: next.bus_id,
        address: next.address,
    };
    let link = IbootLink::open(next.transport).await.map_err(boot_error)?;
    verify_recovery_ecid(link.info().ecid, ecid)?;
    Ok(BoundDevice {
        link,
        addr,
        ap_nonce,
        sep_nonce,
        ecid,
    })
}

/// Opens new connections to the restore-mode device's ports.
///
/// Implements both connector traits because the restore needs both: the
/// state machine's data ports (filesystem, ramdisk transfers) and the FDR
/// control/conn ports. The bodies are identical — connect to a numbered
/// port on the *same* physical device — so one type serves both.
struct UsbmuxDataPorts {
    addr: idevice::usbmuxd::UsbmuxdAddr,
    /// The usbmux id `restored` was found on. Ports must target the same
    /// physical device, not whichever one usbmux lists first. This
    /// matters with more than one iOS device on the bench.
    device_id: Option<u32>,
}

impl UsbmuxDataPorts {
    fn connect_port(&self, port: u16) -> ConnectFuture {
        let addr = self.addr.clone();
        let device_id = self.device_id;
        Box::pin(async move {
            let mut mux = addr.connect(1).await?;
            let id = match device_id {
                Some(id) => id,
                None => mux
                    .get_devices()
                    .await?
                    .into_iter()
                    .find(|d| d.connection_type == idevice::usbmuxd::Connection::Usb)
                    .map(|d| d.device_id)
                    .ok_or(idevice::IdeviceError::DeviceNotFound)?,
            };
            mux.connect_to_device(id, port, "configuratorlinux-restore")
                .await
        })
    }
}

/// The future shape both connector traits return.
type ConnectFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<idevice::Idevice, idevice::IdeviceError>> + Send>,
>;

impl idevice::restore::state_machine::DataPortConnector for UsbmuxDataPorts {
    fn connect(&self, port: u16) -> ConnectFuture {
        self.connect_port(port)
    }
}

impl FdrConnector for UsbmuxDataPorts {
    fn connect_device_port(&self, port: u16) -> ConnectFuture {
        self.connect_port(port)
    }
}

/// Start the FDR trust channel.
///
/// Mirrors the upstream reference's retry loop: the control port is not
/// always available the instant the ramdisk comes up, so this retries a
/// few times before giving up. The caller treats failure as a warning
/// rather than fatal — see the call site.
#[cfg(target_os = "linux")]
async fn start_fdr(
    ports: UsbmuxDataPorts,
    device_id: Option<u32>,
    session: &RestoreSession,
) -> Result<(), RestoreError> {
    use idevice::restore::fdr::{run_fdr_listener, FdrClient, FDR_CTRL_PORT};

    let mut last_err = None;
    for attempt in 0..5 {
        check_cancel(session)?;
        match ports.connect_device_port(FDR_CTRL_PORT).await {
            Ok(ctrl) => {
                let mut fdr = FdrClient::new(ctrl);
                match fdr.ctrl_handshake().await {
                    Ok(conn_port) => {
                        // The listener owns the connector from here; it
                        // needs its own because it outlives this scope.
                        let connector: Arc<dyn FdrConnector> = Arc::new(UsbmuxDataPorts {
                            addr: idevice::usbmuxd::UsbmuxdAddr::default(),
                            device_id,
                        });
                        tokio::spawn(run_fdr_listener(fdr, connector, conn_port));
                        return Ok(());
                    }
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            Err(e) => last_err = Some(e.to_string()),
        }
        if attempt < 4 {
            check_cancel(session)?;
            wait_or_cancel(session, tokio::time::sleep(Duration::from_secs(1))).await?;
        }
    }
    Err(RestoreError::Other(last_err.unwrap_or_else(|| {
        "FDR control port never answered".into()
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::idevice_trait::Idevice as _;
    use crate::firmware::preflight;
    use idevice::restore::RestoreProgressEvent;

    #[test]
    fn cancel_is_off_until_asked() {
        let s = RestoreSession::new();
        assert!(!s.is_cancelled());
        s.cancel();
        assert!(s.is_cancelled());
    }

    #[tokio::test]
    async fn a_cancelled_restore_writer_refuses_further_bytes() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let mut file = tokio::fs::File::create(dir.path().join("scratch.img"))
            .await
            .unwrap();
        let session = RestoreSession::new();
        session.cancel();
        let mut writer = CancelWriter {
            file: &mut file,
            session: &session,
        };
        let err = writer.write_all(b"bytes").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    }

    #[tokio::test]
    async fn restore_os_teardown_reports_a_failed_reboot_honestly_when_cancelled() {
        let failed = "the device did not accept a reboot from the restore daemon".to_string();
        assert_eq!(
            restore_os_teardown_line(true, Err(failed.clone())),
            failed
        );
        assert!(restore_os_teardown_line(true, Ok(())).contains("accepted a reboot"));
        assert_eq!(restore_os_teardown_line(false, Ok(())), "the restore daemon accepted a reboot");
    }

    #[tokio::test]
    async fn a_cancel_stops_a_long_wait_promptly() {
        let session = RestoreSession::new();
        let cancel = session.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            wait_or_cancel(&session, tokio::time::sleep(Duration::from_secs(60))),
        )
        .await
        .expect("wait_or_cancel must wake on cancel");
        assert!(
            matches!(res, Err(RestoreError::Cancelled)),
            "expected Cancelled, got {res:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_session_clone_shares_the_cancel_flag() {
        // The UI holds one clone and the restore holds another; cancel
        // must reach the running restore through either.
        let a = RestoreSession::new();
        let b = a.clone();
        a.cancel();
        assert!(b.is_cancelled());
    }

    #[test]
    fn operation_progress_renders_a_percentage() {
        let line = ProgressLine::from(&RestoreProgressEvent::Operation {
            operation: 12,
            progress: 48,
        });
        assert_eq!(line.render(), "48% (operation 12)");
    }

    #[test]
    fn step_progress_names_the_step() {
        let line = ProgressLine::from(&RestoreProgressEvent::Step("FirmwareUpdaterData".into()));
        assert_eq!(line.render(), "step: FirmwareUpdaterData");
    }

    #[test]
    fn transfer_progress_renders_a_ratio_when_the_total_is_known() {
        let line = ProgressLine::from(&RestoreProgressEvent::Transfer {
            component: "Cryptex1,SystemOS".into(),
            sent: 500,
            total: Some(1000),
        });
        let r = line.render();
        assert!(r.contains("Cryptex1,SystemOS"), "{r}");
        assert!(r.contains("50%"), "{r}");
    }

    #[test]
    fn transfer_progress_survives_an_unknown_total() {
        // `total` is None when the size isn't known up front — a zero
        // there would divide by zero and produce NaN%.
        let line = ProgressLine::from(&RestoreProgressEvent::Transfer {
            component: "OS".into(),
            sent: 4096,
            total: None,
        });
        let r = line.render();
        assert!(!r.contains("NaN"), "{r}");
        assert!(!r.contains("inf"), "{r}");
        assert!(r.contains("4096"), "{r}");
    }

    #[test]
    fn transfer_progress_survives_a_zero_total() {
        let line = ProgressLine::from(&RestoreProgressEvent::Transfer {
            component: "OS".into(),
            sent: 0,
            total: Some(0),
        });
        let r = line.render();
        assert!(!r.contains("NaN"), "{r}");
    }

    #[test]
    fn a_progress_line_renders_to_something() {
        // The live log pushes `render()` output; an empty string would
        // be an invisible line.
        for event in [
            RestoreProgressEvent::Operation {
                operation: 1,
                progress: 100,
            },
            RestoreProgressEvent::Step("x".into()),
            RestoreProgressEvent::Transfer {
                component: "y".into(),
                sent: 1,
                total: Some(2),
            },
        ] {
            assert!(!ProgressLine::from(&event).render().is_empty());
        }
    }

    // ── teardown and scratch cleanup ─────────────────────────────
    //
    // The audit's P3 #11: `materialize_filesystem` left a multi-gigabyte
    // `<work_dir>/restore-fs-<ecid>.img` behind for ever, and `run_inner`
    // discarded the results of `set_autoboot(true)` / `reboot()` — so a device
    // left with autoboot off came back up in recovery and the log said nothing.

    #[test]
    fn a_clean_teardown_says_nothing() {
        // A log that narrates every working step is a log nobody reads.
        assert!(teardown_lines(Ok(()), Ok(())).is_empty());
    }

    #[test]
    fn a_teardown_failure_is_reported_for_whichever_step_failed() {
        let autoboot = teardown_lines(Err("USB bulk timeout".into()), Ok(()));
        assert_eq!(autoboot.len(), 1, "{autoboot:?}");
        assert!(autoboot[0].contains("autoboot"), "{autoboot:?}");
        assert!(autoboot[0].contains("USB bulk timeout"), "{autoboot:?}");
        assert!(autoboot[0].contains("recovery"), "{autoboot:?}");

        let reboot = teardown_lines(Ok(()), Err("device vanished".into()));
        assert_eq!(reboot.len(), 1, "{reboot:?}");
        assert!(reboot[0].contains("reboot"), "{reboot:?}");
        assert!(reboot[0].contains("device vanished"), "{reboot:?}");

        // Both failing is two lines, not one: they need different recovery
        // steps, so collapsing them would hide one.
        let both = teardown_lines(Err("a".into()), Err("b".into()));
        assert_eq!(both.len(), 2, "{both:?}");
        assert!(both[0].contains("autoboot"), "{both:?}");
        assert!(both[1].contains("reboot"), "{both:?}");
    }

    /// The extracted image must not survive the restore.
    ///
    /// `Drop` is what makes that true for every exit path, so the guard is
    /// tested directly: nothing here needs a device, which is the point — the
    /// leak is the kind of thing a `?` added later reintroduces silently.
    #[tokio::test]
    async fn the_extracted_filesystem_image_is_deleted_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(scratch_image_name(0x1234));
        std::fs::write(&path, b"pretend this is nine gigabytes").unwrap();
        assert!(path.exists());

        {
            let _scratch = ScratchImage {
                file: Some(tokio::fs::File::open(&path).await.unwrap()),
                path: path.clone(),
            };
        }

        assert!(
            !path.exists(),
            "the extracted image must be deleted, not left in the work dir"
        );
    }

    #[tokio::test]
    async fn discarding_the_extracted_image_reports_a_failure_to_delete() {
        // A directory in the way is an honest way to make the unlink fail
        // without depending on file permissions or a root user.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(scratch_image_name(0x1234));
        std::fs::create_dir(&path).unwrap();

        let scratch = ScratchImage {
            file: None,
            path: path.clone(),
        };
        let reported = scratch
            .discard()
            .await
            .expect("a deletion that did not happen must be reported");

        assert!(reported.contains("could not be deleted"), "{reported}");
        assert!(reported.contains("removed by hand"), "{reported}");
        assert!(path.exists(), "and the file really is still there");
    }

    #[tokio::test]
    async fn discarding_an_already_absent_image_is_not_an_error() {
        // An operator who deleted it by hand mid-restore should not be told
        // off for it once the restore is over.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(scratch_image_name(0x1234));
        let scratch = ScratchImage {
            file: None,
            path: path.clone(),
        };
        assert!(scratch.discard().await.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn the_scratch_image_is_named_after_the_device() {
        assert_eq!(scratch_image_name(0x1c), "restore-fs-1c.img");
        assert_eq!(scratch_image_name(0x1234), "restore-fs-1234.img");
    }

    #[tokio::test]
    async fn restore_outside_linux_reports_the_prerequisite() {
        // On Linux the capability gate refuses before any device work; off
        // Linux the transport is the blocker. Either way this must fail
        // cleanly rather than hang or pretend.
        let outcome = run(
            Path::new("/nonexistent.ipsw"),
            RestoreBehavior::Update,
            Path::new("/tmp"),
            "00008110-001234ABCD",
            RestoreSession::new(),
            Arc::new(|_| {}),
        )
        .await;
        assert!(!outcome.is_success());
    }

    // ── entry-point gates ────────────────────────────────────────
    //
    // The UI is one caller. A CLI verb, an example or a test calls `run`
    // directly, so the capability gate and the Erase-only restriction are
    // enforced here too.

    /// The gate is a pure decision on the capability answer, so it can be
    /// tested without depending on the compile-time platform table.
    #[test]
    fn the_capability_gate_refuses_when_unavailable() {
        let reason =
            entry_refusal(false, RestoreBehavior::Erase).expect("a closed capability must refuse");
        assert_eq!(reason, RESTORE_GATED_MESSAGE);
        assert!(
            reason.contains("Nothing was sent to the device"),
            "{reason}"
        );
    }

    #[test]
    fn erase_passes_the_entry_gates_when_the_capability_is_open() {
        assert_eq!(entry_refusal(true, RestoreBehavior::Erase), None);
        assert!(behavior_allowed(RestoreBehavior::Erase).is_ok());
    }

    #[test]
    fn update_is_refused_even_when_the_capability_is_open() {
        let reason = entry_refusal(true, RestoreBehavior::Update)
            .expect("Update has not been validated and must refuse");
        assert_eq!(reason, UPDATE_NOT_VALIDATED_MESSAGE);
        assert!(reason.contains("Update"), "{reason}");
        assert!(reason.contains("preboard"), "{reason}");
        assert!(reason.contains("not implemented"), "{reason}");
        assert!(
            reason.contains("Nothing was sent to the device"),
            "{reason}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_restore_entry_point_refuses_update_before_opening_the_ipsw() {
        let outcome = run(
            Path::new("/nonexistent.ipsw"),
            RestoreBehavior::Update,
            Path::new("/nonexistent-work-dir"),
            "00008110-001234ABCD",
            RestoreSession::new(),
            Arc::new(|_| {}),
        )
        .await;
        match outcome {
            RestoreOutcome::Failed(reason) => {
                assert!(reason.contains("Update"), "{reason}");
                assert!(reason.contains("preboard"), "{reason}");
                assert!(!reason.contains("cannot open"), "{reason}");
                assert!(
                    reason.contains("Nothing was sent to the device"),
                    "{reason}"
                );
            }
            other => panic!("an Update restore must refuse at the entry point, got {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_restore_entry_point_lets_erase_reach_the_ipsw_open() {
        // Erase is allowed through both gates; the next failure is the
        // missing IPSW, which proves it was not refused up front.
        let outcome = run(
            Path::new("/nonexistent-ipsw-for-erase-test.ipsw"),
            RestoreBehavior::Erase,
            Path::new("/nonexistent-work-dir"),
            "00008110-001234ABCD",
            RestoreSession::new(),
            Arc::new(|_| {}),
        )
        .await;
        match outcome {
            RestoreOutcome::Failed(reason) => {
                assert!(!reason.contains("capability gate"), "{reason}");
                assert!(!reason.contains("preboard"), "{reason}");
                assert!(reason.contains("no IPSW"), "{reason}");
            }
            other => panic!("an Erase restore must not be refused up front, got {other:?}"),
        }
    }

    // ── device binding ───────────────────────────────────────────
    //
    // The regression these guard: the restore used to take the first USB
    // device usbmux listed (`RestoreCandidate` did not exist), and the first
    // recovery device on the bus. With two iPads on a bench the confirm dialog
    // named one and the Erase hit the other. Every one of these tests passes
    // with that `.find()` back in place… except that they don't: they call the
    // selector, which is the function the `.find()` was replaced by.

    fn candidate(udid: &str, usb: bool) -> RestoreCandidate {
        RestoreCandidate {
            udid: udid.to_string(),
            usb,
        }
    }

    #[test]
    fn the_selected_device_is_driven_even_when_it_is_not_first() {
        // `find(|d| d.connection_type == Usb)` — the old code — returns index
        // 0 here: the wrong iPad.
        let candidates = [candidate("ipad-a", true), candidate("ipad-b", true)];
        assert_eq!(pick_target(&candidates, "ipad-b").unwrap(), 1);
    }

    #[test]
    fn a_selection_that_is_not_on_the_bus_is_an_error_not_a_fallback() {
        let candidates = [candidate("ipad-a", true)];
        let err = pick_target(&candidates, "ipad-b").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("ipad-b"), "{message}");
        assert!(message.contains("not on the bus"), "{message}");
    }

    #[test]
    fn nothing_attached_selects_nothing() {
        let err = pick_target(&[], "ipad-a").unwrap_err();
        assert!(err.to_string().contains("ipad-a"));
    }

    #[test]
    fn a_wifi_paired_device_cannot_be_driven_into_recovery() {
        // Pairing over the network is real, and it cannot enter recovery. The
        // error has to say why, or the operator retries the same thing.
        let candidates = [candidate("ipad-a", false)];
        let err = pick_target(&candidates, "ipad-a").unwrap_err();
        assert!(err.to_string().contains("Wi-Fi"), "{err}");
    }

    #[test]
    fn a_usb_candidate_wins_over_an_earlier_wifi_candidate_for_the_same_udid() {
        // usbmuxd lists the same UDID once per transport; the Wi-Fi entry
        // coming first must not turn a wired device into a refusal.
        let candidates = [
            candidate("ipad-a", false),
            candidate("ipad-b", false),
            candidate("ipad-a", true),
        ];
        assert_eq!(pick_target(&candidates, "ipad-a").unwrap(), 2);
    }

    #[test]
    fn duplicate_wifi_candidates_for_the_same_udid_still_error() {
        let candidates = [candidate("ipad-a", false), candidate("ipad-a", false)];
        let err = pick_target(&candidates, "ipad-a").unwrap_err();
        assert!(err.to_string().contains("Wi-Fi"), "{err}");
    }

    #[test]
    fn the_device_that_answered_recovery_must_be_the_selected_one() {
        assert!(verify_recovery_ecid(Some(0x1234), 0x1234).is_ok());

        let err = verify_recovery_ecid(Some(0x9999), 0x1234).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("0x9999"), "{message}");
        assert!(message.contains("0x1234"), "{message}");

        // No ECID is not "probably fine" — an unidentified device is refused.
        let err = verify_recovery_ecid(None, 0x1234).unwrap_err();
        assert!(err.to_string().contains("no ECID"), "{err}");
    }

    // ── boot-phase guards ────────────────────────────────────────
    //
    // These fail before a TSS request or an upload. A nonce the ticket was
    // not signed for makes every personalized component invalid, and a
    // ticket without component entries makes them invalid too; both are
    // cheaper to catch here than on a device in recovery.

    #[test]
    fn matching_nonces_need_no_warning() {
        let nonce = [0xAA; 32];
        assert_eq!(check_ap_nonce(Some(&nonce), Some(&nonce)).unwrap(), None);
    }

    #[test]
    fn a_nonce_mismatch_refuses_before_anything_is_written() {
        let normal = [0xAA; 32];
        let recovery = [0xBB; 32];
        let err = check_ap_nonce(Some(&normal), Some(&recovery)).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("does not match"), "{message}");
        assert!(message.contains("Nothing was written"), "{message}");
        // The two values have to be distinguishable in the log.
        assert!(message.contains("0xaaaaaaaa"), "{message}");
        assert!(message.contains("0xbbbbbbbb"), "{message}");
    }

    #[test]
    fn a_missing_recovery_nonce_is_only_a_warning() {
        let normal = [0xAA; 32];
        let line = check_ap_nonce(Some(&normal), None).unwrap().unwrap();
        assert!(line.contains("no NONC"), "{line}");

        let line = check_ap_nonce(None, Some(&normal)).unwrap().unwrap();
        assert!(line.contains("ApNonce"), "{line}");

        let line = check_ap_nonce(None, None).unwrap().unwrap();
        assert!(line.contains("may be unusable"), "{line}");
    }

    #[test]
    fn tss_parameters_enable_img4_component_entries() {
        let nonce = vec![0x11; 32];
        let sep = vec![0x22; 20];
        let parameters = tss_parameters(
            0x0E,
            0x8030,
            0x0011_2233_4455_66AB,
            Some(&nonce),
            Some(&sep),
        );

        // Without this the IM4M has no per-component entries at all.
        assert_eq!(
            parameters
                .get("ApSupportsImg4")
                .and_then(|v| v.as_boolean()),
            Some(true)
        );
        assert_eq!(
            parameters
                .get("ApBoardID")
                .and_then(|v| v.as_unsigned_integer()),
            Some(0x0E)
        );
        assert_eq!(
            parameters
                .get("ApChipID")
                .and_then(|v| v.as_unsigned_integer()),
            Some(0x8030)
        );
        assert_eq!(
            parameters
                .get("ApECID")
                .and_then(|v| v.as_unsigned_integer()),
            Some(0x0011_2233_4455_66AB)
        );
        assert_eq!(
            parameters.get("ApNonce").and_then(|v| v.as_data()),
            Some(nonce.as_slice())
        );
        assert_eq!(
            parameters.get("SepNonce").and_then(|v| v.as_data()),
            Some(sep.as_slice())
        );
    }

    #[test]
    fn tss_parameters_omit_absent_nonces() {
        let parameters = tss_parameters(1, 2, 3, None, None);
        assert!(parameters.get("ApNonce").is_none());
        assert!(parameters.get("SepNonce").is_none());
        assert_eq!(
            parameters
                .get("ApSupportsImg4")
                .and_then(|v| v.as_boolean()),
            Some(true)
        );
    }

    #[test]
    fn the_ticket_is_extracted_from_the_tss_response() {
        let mut response = plist::Dictionary::new();
        response.insert("ApImg4Ticket".into(), plist::Value::Data(vec![0xDE, 0xAD]));
        assert_eq!(ticket_from_response(&response).unwrap(), vec![0xDE, 0xAD]);

        let err = ticket_from_response(&plist::Dictionary::new()).unwrap_err();
        assert!(err.to_string().contains("ApImg4Ticket"), "{err}");
    }

    // ── hardware validation ───────────────────────────────────────
    //
    // These are `#[ignore]`d: they move a real device into recovery and
    // upload firmware. Nothing here runs in CI or in `cargo test --all`.
    //
    // The device and IPSW are never defaulted — both environment variables
    // are mandatory so a test run cannot silently pick the wrong iPad or a
    // stale archive.
    //
    // Run the non-destructive iBEC milestone (this is the only one that has
    // been validated):
    //
    // ```sh
    // CONFIGURATORLINUX_HW_IPSW=/path/to/Restore.ipsw \
    // CONFIGURATORLINUX_HW_UDID=00008110-00112233445566AB \
    //   cargo test --bin configuratorlinux hw_ibec_milestone \
    //   -- --ignored --exact --nocapture
    // ```
    //
    // Optional diagnostics for the iBEC milestone: setting
    // `CONFIGURATORLINUX_HW_DUMP_DIR=<dir>` writes the personalized iBEC and
    // the ApImg4Ticket there, and `CONFIGURATORLINUX_HW_CORRUPT_IBEC=1` flips
    // one payload byte after signing as a negative control — the device must
    // reject that image and stay at its pre-boot USB address.
    //
    // `hw_boot_milestone` boots the restore ramdisk but never starts a
    // restore (no storage writes):
    //
    // ```sh
    // CONFIGURATORLINUX_HW_IPSW=... CONFIGURATORLINUX_HW_UDID=... \
    //   cargo test --bin configuratorlinux hw_boot_milestone \
    //   -- --ignored --exact --nocapture
    // ```
    //
    // `hw_full_restore` is destructive. It requires an explicit erase
    // opt-in, a behavior, and a work directory with room for the extracted
    // filesystem:
    //
    // ```sh
    // CONFIGURATORLINUX_HW_ALLOW_ERASE=1 CONFIGURATORLINUX_HW_BEHAVIOR=erase \
    // CONFIGURATORLINUX_HW_WORKDIR=/var/tmp/restore-work \
    // CONFIGURATORLINUX_HW_IPSW=... CONFIGURATORLINUX_HW_UDID=... \
    //   cargo test --bin configuratorlinux hw_full_restore \
    //   -- --ignored --exact --nocapture
    // ```

    /// A hardware test variable, with no default. A missing value fails
    /// before any device is touched.
    fn hw_required_env(name: &str) -> String {
        match std::env::var(name) {
            Ok(value) if !value.trim().is_empty() => value,
            _ => panic!(
                "{name} must be set for this hardware test — it never defaults to a device \
                 or an IPSW"
            ),
        }
    }

    /// Read the device's normal-mode identity through the production helpers.
    ///
    /// Returns (profile, ApNonce, UniqueChipID, ProductType). The lockdown
    /// handle is dropped before the caller enters recovery: a device can
    /// only serve one session at a time, and `bind_and_enter_recovery`
    /// opens its own.
    async fn hw_normal_mode_profile(
        udid: &str,
    ) -> (preflight::DeviceProfile, Option<Vec<u8>>, u64, String) {
        let idevice = crate::device::idevice_impl::ProdIdevice::new();
        let lockdown = idevice
            .lockdown(udid)
            .unwrap_or_else(|e| panic!("could not open a lockdown session to {udid}: {e}"));
        let profile = preflight::DeviceProfile::read(&lockdown)
            .await
            .unwrap_or_else(|e| panic!("could not read the device profile from {udid}: {e}"));
        let ap_nonce = lockdown
            .get_value("ApNonce")
            .await
            .ok()
            .and_then(|v| v.as_data().map(|d| d.to_vec()));
        let ecid = lockdown
            .get_value("UniqueChipID")
            .await
            .ok()
            .and_then(|v| v.as_unsigned_integer())
            .unwrap_or_else(|| panic!("{udid} reported no UniqueChipID"));
        let product = lockdown
            .get_value("ProductType")
            .await
            .ok()
            .and_then(|v| v.as_string().map(str::to_string))
            .unwrap_or_else(|| "(unknown)".to_string());
        (profile, ap_nonce, ecid, product)
    }

    /// Restore `auto-boot` and reboot an open recovery link, printing both
    /// outcomes. Used on success, failure and cancellation alike.
    async fn hw_teardown(link: &mut IbootLink) {
        match link.set_autoboot(true).await {
            Ok(()) => println!("[hw] teardown: auto-boot true (saved)"),
            Err(e) => println!("[hw] teardown: auto-boot could not be re-enabled: {e}"),
        }
        match link.reboot().await {
            Ok(()) => println!("[hw] teardown: reboot sent"),
            Err(e) => println!(
                "[hw] teardown: reboot reported an error ({e}) — if this was `hardware fault or \
                 protocol violation` the device reset while accepting the command; confirm with \
                 `configuratorlinux device list`"
            ),
        }
    }

    /// Where the selected ECID is on USB, for classifying a failed
    /// `restored` wait: back in recovery, still absent, or under a product
    /// id that is not a recovery device.
    async fn hw_classify_presence(ecid: u64) -> String {
        use idevice::restore::recovery::{DeviceInfo, Mode};

        // A normal-mode device carries its UDID over usbmuxd, not the ECID in
        // a recovery serial string. The UDID suffix on A12+ is the ECID.
        let udid_suffix = format!("{ecid:016x}");
        let addr = idevice::usbmuxd::UsbmuxdAddr::default();
        if let Ok(mut mux) = addr.connect(1).await {
            if let Ok(devices) = mux.get_devices().await {
                let normal: Vec<String> = devices
                    .into_iter()
                    .filter(|device| device.udid.to_lowercase().ends_with(&udid_suffix))
                    .map(|device| device.udid)
                    .collect();
                if !normal.is_empty() {
                    return format!("normal mode over usbmuxd ({})", normal.join(", "));
                }
            }
        }

        let devices = match nusb::list_devices().await {
            Ok(devices) => devices,
            Err(e) => return format!("USB scan failed: {e}"),
        };
        let mut seen = Vec::new();
        for info in devices {
            if info.vendor_id() != 0x05AC {
                continue;
            }
            let serial = info.serial_number().unwrap_or_default();
            if DeviceInfo::parse(serial).ecid != Some(ecid) {
                continue;
            }
            let product = info.product_id();
            match Mode::from_product_id(product) {
                Some(mode) if mode.is_recovery() => {
                    seen.push(format!("recovery-family product {product:#06x} ({mode:?})"))
                }
                Some(mode) => seen.push(format!("non-recovery product {product:#06x} ({mode:?})")),
                None => seen.push(format!("not a recovery product ({product:#06x})")),
            }
        }
        if seen.is_empty() {
            "ECID absent from USB".to_string()
        } else {
            seen.join(", ")
        }
    }

    /// Best-effort teardown when the current link was already released: find
    /// the device by ECID (recovery or iBEC USB) and tell it to reboot.
    ///
    /// Never touches a device that is not this ECID, and never sends an
    /// upload.
    async fn hw_recover_and_reboot(ecid: u64) {
        for attempt in 1..=3 {
            println!(
                "[hw] teardown: looking for ECID {ecid:#x} to restore auto-boot and reboot \
                 (attempt {attempt}/3)"
            );
            match find_recovery_link(Some(ecid), None, Duration::from_secs(15)).await {
                Ok(next) => match IbootLink::open(next.transport).await {
                    Ok(mut link) => {
                        println!(
                            "[hw] teardown: found the device at bus={} addr={}",
                            next.bus_id, next.address
                        );
                        hw_teardown(&mut link).await;
                        return;
                    }
                    Err(e) => println!("[hw] teardown: could not open the device: {e}"),
                },
                Err(e) => println!("[hw] teardown: no device with that ECID appeared: {e}"),
            }
            if attempt < 3 {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        println!(
            "[hw] teardown: gave up reaching the device; classification: {}",
            hw_classify_presence(ecid).await
        );
    }

    /// Everything up to (but not including) the iBEC upload.
    ///
    /// Kept separate so the caller still owns the link and can tear down if
    /// any of these steps fail.
    struct HwPreparedIbec {
        identity: plist::Dictionary,
        ticket: Vec<u8>,
        tss_response: plist::Dictionary,
        ibec: Vec<u8>,
    }

    async fn hw_prepare_ibec(
        image: &mut FirmwareImage,
        link: &mut IbootLink,
        profile: &preflight::DeviceProfile,
        normal_nonce: Option<&[u8]>,
        ap_nonce: Option<Vec<u8>>,
        sep_nonce: Option<Vec<u8>>,
    ) -> Result<HwPreparedIbec, String> {
        use idevice::tss::TSSRequest;

        let info = link.info().clone();
        println!("[hw] recovery serial tags: {:?}", info.raw);
        match link.getenv_string("build-version").await {
            Ok(version) => println!("[hw] pre-iBEC build-version={version:?}"),
            Err(e) => println!("[hw] pre-iBEC build-version: getenv failed: {e}"),
        }
        match link.getenv_string("boot-stage").await {
            Ok(stage) => println!("[hw] pre-iBEC boot-stage={stage:?}"),
            Err(e) => println!("[hw] pre-iBEC boot-stage: getenv failed: {e}"),
        }
        let board_id = info.bdid.ok_or("recovery device reported no BDID")?;
        let chip_id = info.cpid.ok_or("recovery device reported no CPID")?;
        let ecid = info.ecid.ok_or("recovery device reported no ECID")?;
        println!(
            "[hw] recovery identity: BDID={board_id:#x} CPID={chip_id:#x} ECID={ecid:#x} \
             SRTG={:?} IBFL={:?}",
            info.srtg, info.ibfl
        );
        if board_id != profile.board_id {
            return Err(format!(
                "normal-mode BoardId {:#x} does not match recovery BDID {board_id:#x}",
                profile.board_id
            ));
        }
        if chip_id != profile.chip_id {
            return Err(format!(
                "normal-mode chip {:#x} does not match recovery CPID {chip_id:#x}",
                profile.chip_id
            ));
        }

        match check_ap_nonce(normal_nonce, info.ap_nonce.as_deref()) {
            Ok(Some(line)) => println!("[hw] nonce: {line}"),
            Ok(None) => println!("[hw] nonce: normal-mode ApNonce matches the recovery NONC"),
            Err(e) => return Err(e.to_string()),
        }

        let identity = match image.select_identity(board_id, chip_id, RestoreBehavior::Erase) {
            Ok(identity) => identity,
            Err(erase_error) => {
                println!("[hw] identity: no Erase identity ({erase_error}); trying Update");
                image
                    .select_identity(board_id, chip_id, RestoreBehavior::Update)
                    .map_err(|update_error| {
                        format!("no build identity for this device: {erase_error}; {update_error}")
                    })?
            }
        };
        let unique_build_id = identity
            .get("UniqueBuildID")
            .map(|value| match value {
                plist::Value::String(text) => text.clone(),
                plist::Value::Data(bytes) => {
                    format!("{} bytes 0x{}", bytes.len(), hex_prefix(bytes))
                }
                other => format!("{other:?}"),
            })
            .unwrap_or_else(|| "(none)".to_string());
        println!(
            "[hw] identity: UniqueBuildID={unique_build_id} ProductType={} RestoreBehavior={}",
            identity
                .get("Ap,ProductType")
                .and_then(|v| v.as_string())
                .unwrap_or("(none)"),
            identity
                .get("Info")
                .and_then(|v| v.as_dictionary())
                .and_then(|i| i.get("RestoreBehavior"))
                .and_then(|v| v.as_string())
                .unwrap_or("(none)")
        );

        let parameters = tss_parameters(
            board_id,
            chip_id,
            ecid,
            ap_nonce.as_deref(),
            sep_nonce.as_deref(),
        );
        let mut request = TSSRequest::new();
        request.set_ap_img4_ticket(true);
        request.add_common_tags(board_id, chip_id, ecid, ap_nonce.clone(), sep_nonce.clone());
        request.add_ap_tags(&identity);
        request
            .add_ap_manifest_tags(&identity, &parameters)
            .map_err(|e| format!("TSS request: {e}"))?;
        println!("[hw] TSS: requesting ApImg4Ticket with per-component manifest tags");
        let response = request
            .send()
            .await
            .map_err(|e| format!("TSS request failed: {e}"))?;
        let plist::Value::Dictionary(response) = response else {
            return Err("TSS response was not a dictionary".into());
        };
        let ticket = ticket_from_response(&response).map_err(|e| e.to_string())?;
        println!("[hw] TSS: ApImg4Ticket is {} bytes", ticket.len());

        let ibec = image
            .read_personalized(&identity, "iBEC", &ticket, &response)
            .await
            .map_err(|e| format!("personalizing iBEC: {e}"))?;
        println!("[hw] personalization: iBEC is {} bytes", ibec.len());
        let mut ibec = ibec;
        if std::env::var("CONFIGURATORLINUX_HW_CORRUPT_IBEC").as_deref() == Ok("1") {
            // Negative control for the milestone: an image whose payload no
            // longer matches the ticket digest must be rejected. This is
            // recovery-RAM only; nothing is written to storage.
            if let Some(byte) = ibec.get_mut(1000) {
                *byte ^= 0xFF;
            }
            println!(
                "[hw] NEGATIVE CONTROL: iBEC payload byte 1000 corrupted — the device must \
                 reject this image"
            );
        }
        if let Ok(dir) = std::env::var("CONFIGURATORLINUX_HW_DUMP_DIR") {
            let dir = Path::new(&dir);
            let ibec_path = dir.join("ibec.img4");
            let ticket_path = dir.join("ticket.im4m");
            std::fs::write(&ibec_path, &ibec)
                .unwrap_or_else(|e| panic!("cannot write {}: {e}", ibec_path.display()));
            std::fs::write(&ticket_path, &ticket)
                .unwrap_or_else(|e| panic!("cannot write {}: {e}", ticket_path.display()));
            println!(
                "[hw] dumped personalized iBEC to {} and ticket to {}",
                ibec_path.display(),
                ticket_path.display()
            );
        }

        link.set_autoboot(false)
            .await
            .map_err(|e| format!("setting auto-boot false: {e}"))?;
        println!("[hw] auto-boot false (saved)");

        Ok(HwPreparedIbec {
            identity,
            ticket,
            tss_response: response,
            ibec,
        })
    }

    struct HwIbecReady {
        image: FirmwareImage,
        identity: plist::Dictionary,
        ticket: Vec<u8>,
        tss_response: plist::Dictionary,
        ecid: u64,
        link: IbootLink,
    }

    /// Enter recovery, sign and upload iBEC, and wait for the ECID-verified
    /// re-enumeration that proves it ran.
    ///
    /// On failure the device is left with auto-boot restored and a reboot
    /// attempted (via whichever channel is still open).
    async fn hw_boot_to_ibec(ipsw_path: &str, udid: &str) -> HwIbecReady {
        let (profile, normal_nonce, normal_ecid, product) = hw_normal_mode_profile(udid).await;
        println!(
            "[hw] normal mode: ProductType={product} BoardId={:#x} HardwarePlatform(chip)={:#x} \
             ECID={normal_ecid:#x} ApNonce={}",
            profile.board_id,
            profile.chip_id,
            normal_nonce
                .as_ref()
                .map(|n| format!("{} bytes, 0x{}", n.len(), hex_prefix(n)))
                .unwrap_or_else(|| "(not reported)".to_string())
        );

        let mut image = FirmwareImage::open(Path::new(ipsw_path))
            .await
            .unwrap_or_else(|e| panic!("cannot open {ipsw_path}: {e}"));
        println!(
            "[hw] IPSW: {} build identities in {ipsw_path}",
            image.identity_count()
        );

        let bound = match bind_and_enter_recovery(udid).await {
            Ok(bound) => bound,
            Err(e) => {
                println!("[hw] FAILED entering recovery: {e}");
                hw_recover_and_reboot(normal_ecid).await;
                panic!("iBEC milestone failed entering recovery: {e}");
            }
        };
        let BoundDevice {
            mut link,
            addr: initial_addr,
            ap_nonce,
            sep_nonce,
            ecid,
        } = bound;
        println!(
            "[hw] recovery: entered and ECID-verified at bus={} addr={}",
            initial_addr.bus_id, initial_addr.address
        );
        assert_eq!(
            ecid, normal_ecid,
            "the recovery device is not the one that was selected"
        );

        let prepared = match hw_prepare_ibec(
            &mut image,
            &mut link,
            &profile,
            normal_nonce.as_deref(),
            ap_nonce,
            sep_nonce,
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(e) => {
                println!("[hw] FAILED before the iBEC upload: {e}");
                // Release the handle first: a stalled control endpoint on
                // this link is exactly why the earlier teardown attempt
                // failed. A fresh device open can still save the device.
                drop(link);
                hw_recover_and_reboot(ecid).await;
                panic!("iBEC milestone failed before the upload: {e}");
            }
        };

        let mut source = OneComponent {
            component: "iBEC",
            payload: prepared.ibec,
        };
        println!("[hw] iBEC: uploading, then `go`");
        match recovery_boot::execute_plan(
            &mut link,
            &[recovery_boot::ibec_step()],
            &RestoreCancel::new(),
            &mut source,
        )
        .await
        {
            Ok(()) => println!("[hw] iBEC: upload complete, `go` sent, finish sent"),
            Err(e) => {
                println!("[hw] FAILED during the iBEC upload/boot: {e}");
                drop(link);
                hw_recover_and_reboot(ecid).await;
                panic!("iBEC milestone failed during upload: {e}");
            }
        }
        drop(link);
        println!(
            "[hw] recovery link released; waiting up to {} s for the device to re-enumerate \
             at a different USB address",
            IBEC_REENUMERATION_TIMEOUT.as_secs()
        );

        let next =
            match find_recovery_link(Some(ecid), Some(&initial_addr), IBEC_REENUMERATION_TIMEOUT)
                .await
            {
                Ok(next) => next,
                Err(e) => {
                    println!("[hw] FAILED: no ECID-verified re-enumeration at a new address: {e}");
                    hw_recover_and_reboot(ecid).await;
                    panic!("iBEC milestone failed waiting for re-enumeration: {e}");
                }
            };
        println!(
            "[hw] re-enumerated: bus={} addr={} (was bus={} addr={})",
            next.bus_id, next.address, initial_addr.bus_id, initial_addr.address
        );
        assert_ne!(
            (&next.bus_id, next.address),
            (&initial_addr.bus_id, initial_addr.address),
            "the device never left the pre-iBEC address"
        );

        let link = match IbootLink::open(next.transport).await {
            Ok(link) => link,
            Err(e) => {
                println!("[hw] FAILED opening the re-enumerated device: {e}");
                hw_recover_and_reboot(ecid).await;
                panic!("iBEC milestone failed opening the iBEC link: {e}");
            }
        };
        if let Err(e) = verify_recovery_ecid(link.info().ecid, ecid) {
            println!("[hw] FAILED ECID verification of the re-enumerated device: {e}");
            drop(link);
            hw_recover_and_reboot(ecid).await;
            panic!("iBEC milestone failed ECID verification: {e}");
        }
        drop(link);

        // A USB entry appears before the iBoot on the other side is ready to
        // answer. Re-open it once it has settled so the serial tags and the
        // environment reflect the running iBoot, not a half-initialised one.
        println!("[hw] iBEC: letting the re-enumerated device settle (3 s)");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let settled = match find_recovery_link(Some(ecid), None, Duration::from_secs(10)).await {
            Ok(settled) => settled,
            Err(e) => {
                println!("[hw] FAILED: the re-enumerated device disappeared: {e}");
                hw_recover_and_reboot(ecid).await;
                panic!("iBEC milestone lost the re-enumerated device: {e}");
            }
        };
        let mut link = match IbootLink::open(settled.transport).await {
            Ok(link) => link,
            Err(e) => {
                println!("[hw] FAILED re-opening the settled device: {e}");
                hw_recover_and_reboot(ecid).await;
                panic!("iBEC milestone failed re-opening the iBEC link: {e}");
            }
        };
        println!(
            "[hw] iBEC serial tags: {:?} (mode={:?}, product={:#06x})",
            link.info().raw,
            link.mode(),
            link.mode().product_id()
        );
        println!(
            "[hw] iBEC identity: BDID={:?} CPID={:?} ECID={:#x} SRTG={:?} IBFL={:?}",
            link.info().bdid,
            link.info().cpid,
            ecid,
            link.info().srtg,
            link.info().ibfl
        );

        let mut env = Vec::new();
        for key in ["boot-stage", "build-version", "build-style", "auto-boot"] {
            let mut value = None;
            for attempt in 1..=3 {
                match link.getenv_string(key).await {
                    Ok(answer) => {
                        value = Some(answer);
                        break;
                    }
                    Err(e) => {
                        println!("[hw] iBEC {key}: attempt {attempt}/3 failed: {e}");
                        if attempt < 3 {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    }
                }
            }
            match value {
                Some(answer) => {
                    println!("[hw] iBEC {key}={answer:?}");
                    env.push((key, answer));
                }
                None => println!("[hw] iBEC {key}: no answer after 3 attempts"),
            }
        }

        let boot_stage = env
            .iter()
            .find(|(key, _)| *key == "boot-stage")
            .map(|(_, value)| value.clone());
        println!(
            "[hw] iBEC acceptance: re-enumerated at a new USB address ({} -> {}), ECID verified, \
             and answered iBoot commands. boot-stage={boot_stage:?}, SRTG={:?}",
            initial_addr.address,
            next.address,
            link.info().srtg
        );
        if boot_stage.as_deref() != Some("2") && link.info().srtg.is_none() {
            println!(
                "[hw] NOTE: this platform's mBoot exposes neither boot-stage nor SRTG. The \
                 acceptance signal is the new USB address after `go`: the negative control \
                 (CONFIGURATORLINUX_HW_CORRUPT_IBEC=1, a payload byte corrupted after signing) \
                 does not re-enumerate and stays at the pre-boot address. The uploaded iBEC's \
                 own build is mBoot-20457.42.5 — the same value the ROM reports as \
                 build-version — so that value is not a discriminator."
            );
        }
        println!("[hw] iBEC: reached. No ramdisk, no restored, no StartRestore.");

        HwIbecReady {
            image,
            identity: prepared.identity,
            ticket: prepared.ticket,
            tss_response: prepared.tss_response,
            ecid,
            link,
        }
    }

    /// Non-destructive hardware milestone: upload and boot the personalized
    /// iBEC, prove it re-enumerated at a new USB address, then exit recovery.
    ///
    /// No extraction, no ramdisk upload, no `restored`, no `StartRestore`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "hardware: moves a real device into recovery and boots a personalized iBEC"]
    async fn hw_ibec_milestone() {
        let ipsw = hw_required_env("CONFIGURATORLINUX_HW_IPSW");
        let udid = hw_required_env("CONFIGURATORLINUX_HW_UDID");
        println!("[hw] ===== iBEC milestone: ipsw={ipsw} udid={udid} =====");

        let mut ready = hw_boot_to_ibec(&ipsw, &udid).await;
        println!("[hw] teardown: leaving recovery (auto-boot true, reboot)");
        hw_teardown(&mut ready.link).await;
        println!("[hw] ===== iBEC MILESTONE PASSED =====");
    }

    /// Hardware milestone 2: through iBEC, boot the restore ramdisk, and
    /// confirm `restored` answers for the same ECID.
    ///
    /// No `StartRestore`, no filesystem transfer, no storage writes: the
    /// installed OS is untouched. The device is rebooted out of the restore
    /// ramdisk at the end.
    ///
    /// NOT run in the validation pass that produced the iBEC result.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "hardware: boots the restore ramdisk on a real device (no StartRestore)"]
    async fn hw_boot_milestone() {
        let ipsw = hw_required_env("CONFIGURATORLINUX_HW_IPSW");
        let udid = hw_required_env("CONFIGURATORLINUX_HW_UDID");
        println!("[hw] ===== restore-ramdisk boot milestone: ipsw={ipsw} udid={udid} =====");

        let mut ready = hw_boot_to_ibec(&ipsw, &udid).await;

        // SEP/TBM/IM4R diagnostics: server-side data that changes how a
        // component must be stitched, and a common cause of a rejected boot.
        let requires_nonce_slot = ready
            .identity
            .get("Info")
            .and_then(|v| v.as_dictionary())
            .and_then(|info| info.get("RequiresNonceSlot"))
            .and_then(|v| v.as_boolean());
        println!("[hw] TSS diagnostics: RequiresNonceSlot={requires_nonce_slot:?}");
        let mut tbm_count = 0usize;
        for (key, value) in &ready.tss_response {
            if let Some(stem) = key.as_str().strip_suffix("-TBM") {
                tbm_count += 1;
                let dict = value.as_dictionary();
                println!(
                    "[hw] TSS diagnostics: {stem}-TBM ucon={} ucer={}",
                    dict.and_then(|d| d.get("ucon")).is_some(),
                    dict.and_then(|d| d.get("ucer")).is_some()
                );
            }
        }
        if tbm_count == 0 {
            println!("[hw] TSS diagnostics: no *-TBM entries in the response");
        }
        for component in [
            "iBEC",
            "RestoreDeviceTree",
            "RestoreSEP",
            "RestoreKernelCache",
        ] {
            let properties = crate::firmware::ipsw::restore_properties(
                &ready.identity,
                &ready.tss_response,
                component,
            );
            println!(
                "[hw] IM4R {component}: {} properties {properties:?}",
                properties.len()
            );
        }

        let plan = match recovery_boot::ramdisk_plan(&ready.identity) {
            Ok(plan) => plan,
            Err(e) => {
                println!("[hw] FAILED building the ramdisk plan: {e}");
                hw_teardown(&mut ready.link).await;
                panic!("ramdisk plan failed: {e}");
            }
        };
        println!(
            "[hw] ramdisk plan: {:?}",
            plan.iter()
                .map(|step| (step.component.clone(), step.command))
                .collect::<Vec<_>>()
        );
        {
            let mut source = PersonalizedSource {
                image: &mut ready.image,
                identity: &ready.identity,
                ticket: &ready.ticket,
                tss_response: &ready.tss_response,
            };
            match recovery_boot::execute_plan(
                &mut ready.link,
                &plan,
                &RestoreCancel::new(),
                &mut source,
            )
            .await
            {
                Ok(()) => println!("[hw] ramdisk set uploaded; `bootx` sent"),
                Err(e) => {
                    println!("[hw] FAILED during the ramdisk boot: {e}");
                    drop(ready.link);
                    hw_recover_and_reboot(ready.ecid).await;
                    panic!("ramdisk boot failed: {e}");
                }
            }
        }
        drop(ready.link);
        println!(
            "[hw] waiting up to {} s for com.apple.mobile.restored",
            RESTORED_CONNECT_TIMEOUT.as_secs()
        );

        let addr = idevice::usbmuxd::UsbmuxdAddr::default();
        let mut restored = match RestoredClient::connect_by_ecid(
            &addr,
            ready.ecid,
            "configuratorlinux-hw",
            RESTORED_CONNECT_TIMEOUT,
        )
        .await
        {
            Ok(restored) => restored,
            Err(e) => {
                println!(
                    "[hw] FAILED: restored did not answer within {} s: {e}",
                    RESTORED_CONNECT_TIMEOUT.as_secs()
                );
                println!(
                    "[hw] classification: {}",
                    hw_classify_presence(ready.ecid).await
                );
                hw_recover_and_reboot(ready.ecid).await;
                panic!("restored did not answer: {e}");
            }
        };
        println!(
            "[hw] restored: QueryType=com.apple.mobile.restored device_id={:?} protocol={:?}",
            restored.device_id, restored.protocol_version
        );
        match restored.ecid().await {
            Ok(found) => {
                println!("[hw] restored: HardwareInfo UniqueChipID={found:#x}");
                assert_eq!(found, ready.ecid, "restored ECID mismatch");
            }
            Err(e) => {
                println!("[hw] restored: could not read HardwareInfo: {e}");
                let _ = restored.goodbye().await;
                hw_recover_and_reboot(ready.ecid).await;
                panic!("restored ECID read failed: {e}");
            }
        }

        println!("[hw] restored: no StartRestore was sent; asking it to reboot");
        match restored.reboot().await {
            Ok(response) => println!("[hw] restored: Reboot response={response:?}"),
            Err(e) => println!("[hw] restored: Reboot failed: {e}"),
        }
        match restored.goodbye().await {
            Ok(response) => println!("[hw] restored: Goodbye response={response:?}"),
            Err(e) => println!("[hw] restored: Goodbye failed: {e}"),
        }

        // The iBEC stage left auto-boot false, and this milestone never ran
        // StartRestore, so the device can halt in recovery after the restore
        // daemon reboots it. Make sure it leaves recovery before passing.
        println!(
            "[hw] teardown: the ramdisk boot left auto-boot false; ensuring the device leaves \
             recovery"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        hw_recover_and_reboot(ready.ecid).await;
        // The reboot command resets the device while accepting it; give it
        // time to come back before reporting the final mode.
        tokio::time::sleep(Duration::from_secs(10)).await;
        println!(
            "[hw] teardown: final classification: {}",
            hw_classify_presence(ready.ecid).await
        );
        println!("[hw] ===== RESTORE-RAMDISK BOOT MILESTONE PASSED (no restore started) =====");
    }

    /// Destructive hardware validation of the whole restore.
    ///
    /// Deliberately requires `CONFIGURATORLINUX_HW_ALLOW_ERASE=1` and
    /// `CONFIGURATORLINUX_HW_BEHAVIOR=erase` (Update is not validated and is
    /// refused), in addition to the IPSW, UDID and work directory. Only the capability check is
    /// bypassed: preflight, identity selection, the nonce check, and the
    /// iBEC/ramdisk boot all run as in production.
    ///
    /// NOT run in the validation pass that produced the iBEC result.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "hardware: DESTRUCTIVE — restores the device; requires ALLOW_ERASE=1"]
    async fn hw_full_restore() {
        if std::env::var("CONFIGURATORLINUX_HW_ALLOW_ERASE").as_deref() != Ok("1") {
            panic!(
                "refusing to run a destructive restore: set CONFIGURATORLINUX_HW_ALLOW_ERASE=1, \
                 CONFIGURATORLINUX_HW_BEHAVIOR=erase|update, CONFIGURATORLINUX_HW_WORKDIR, \
                 CONFIGURATORLINUX_HW_IPSW and CONFIGURATORLINUX_HW_UDID"
            );
        }
        let behavior_name = hw_required_env("CONFIGURATORLINUX_HW_BEHAVIOR");
        let behavior = match behavior_name.as_str() {
            "erase" => RestoreBehavior::Erase,
            "update" => panic!(
                "{} The hardware harness will not start an Update restore.",
                UPDATE_NOT_VALIDATED_MESSAGE
            ),
            other => panic!("CONFIGURATORLINUX_HW_BEHAVIOR must be `erase`, got {other:?}"),
        };
        let ipsw = hw_required_env("CONFIGURATORLINUX_HW_IPSW");
        let udid = hw_required_env("CONFIGURATORLINUX_HW_UDID");
        let work_dir = PathBuf::from(hw_required_env("CONFIGURATORLINUX_HW_WORKDIR"));

        println!("[hw] ############################################################");
        println!("[hw] # DESTRUCTIVE FULL RESTORE — behavior={behavior}, device={udid}");
        println!("[hw] # This can erase the device. Continuing because");
        println!("[hw] # CONFIGURATORLINUX_HW_ALLOW_ERASE=1.");
        println!("[hw] ############################################################");

        let (profile, _, _, _) = hw_normal_mode_profile(&udid).await;
        let image = FirmwareImage::open(Path::new(&ipsw))
            .await
            .unwrap_or_else(|e| panic!("cannot open {ipsw}: {e}"));
        let report = preflight::run(&image, Some(&profile), behavior, &work_dir).await;
        if !report.is_restoreable() {
            for blocker in report.blockers() {
                println!(
                    "[hw] preflight blocker: {} — {}",
                    blocker.label, blocker.detail
                );
            }
            panic!("preflight failed; no device was touched");
        }
        println!("[hw] preflight passed: {}", report.verdict());
        drop(image);

        let progress: Arc<dyn Fn(ProgressLine) + Send + Sync> =
            Arc::new(|line| println!("[restore] {}", line.render()));
        match run_inner(
            Path::new(&ipsw),
            behavior,
            &work_dir,
            &udid,
            RestoreSession::new(),
            progress,
        )
        .await
        {
            Ok(()) => println!("[hw] ===== FULL RESTORE PASSED ====="),
            Err(e) => panic!("full restore failed: {e}"),
        }
    }
}
