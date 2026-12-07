//! The restore entry points on platforms where it is not implemented.
//!
//! `firmware::restore` drives raw-USB recovery/DFU through `nusb`, and its
//! transport only exists on Linux: Windows needs the recovery device bound to
//! WinUSB (Zadig/libwdi) before `nusb` can claim it — a manual prerequisite
//! this build does not set up, and the reason `Capability::FirmwareRestoreIpsw`
//! is false there. On Linux the capability is enabled for `Erase`, which
//! completed a full restore on an iPad12,1 (2026-12-03); data-preserving
//! `Update` is not validated there either. macOS is not a release target.
//!
//! The GUI and `AppMessage` still name these types on every platform, because
//! the Firmware screen is the same screen everywhere. This module keeps that
//! code compiling without pretending a restore can run: [`run`] returns
//! [`RestoreOutcome::Failed`] with the actual reason, and the capability table
//! keeps the button greyed.

use std::path::Path;
use std::sync::Arc;

use crate::firmware::ipsw::RestoreBehavior;

/// Why a data-preserving `Update` restore is refused on this platform too.
///
/// Mirrors the Linux module: Update needs the preboard/stashbag handshake,
/// which is not implemented, and only Erase was validated on hardware. The
/// shared UI names this message and the helper below, so both platform
/// modules have to expose them even though Windows cannot start a restore at
/// all.
pub const UPDATE_NOT_VALIDATED_MESSAGE: &str = "Update (data-preserving) restore is not enabled \
     in this build: it requires the preboard/stashbag handshake, which is not implemented, and \
     only Erase has completed a full restore on real hardware (iPad12,1, 2026-12-03). Nothing was \
     sent to the device.";

/// Whether Erase is the only behavior this build implements end to end.
pub fn behavior_allowed(behavior: RestoreBehavior) -> Result<(), &'static str> {
    match behavior {
        RestoreBehavior::Erase => Ok(()),
        RestoreBehavior::Update => Err(UPDATE_NOT_VALIDATED_MESSAGE),
    }
}

/// Where a restore ended up. Mirrors the Linux type; on this platform only
/// [`RestoreOutcome::Failed`] can actually be produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// The device finished and is rebooting into the restored OS.
    ///
    /// Linux parity variant: constructed only by the Linux restore path,
    /// but part of the platform-independent outcome type the UI matches on.
    #[allow(dead_code)]
    Complete,
    /// The operator cancelled.
    ///
    /// Linux parity variant; see [`RestoreOutcome::Complete`].
    #[allow(dead_code)]
    Cancelled,
    /// Something failed. The device may be in recovery — the error text says
    /// which.
    Failed(String),
}

impl RestoreOutcome {
    // Linux parity helper: the shared restore UI only calls this on the
    // platform that can actually produce `Complete`.
    #[allow(dead_code)]
    pub fn is_success(&self) -> bool {
        matches!(self, RestoreOutcome::Complete)
    }
}

/// A progress line, in the shape the UI log wants.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressLine {
    /// The device's own restore-operation percentage, when it reported one.
    pub operation: Option<(u64, u64)>,
    /// A host-side step name.
    pub step: Option<String>,
    /// Bytes streamed, when the total is known.
    pub transfer: Option<(String, u64, Option<u64>)>,
}

impl ProgressLine {
    /// Render for the live log.
    pub fn render(&self) -> String {
        if let Some((op, pct)) = self.operation {
            return format!("{pct}% (operation {op})");
        }
        if let Some(step) = &self.step {
            return format!("step: {step}");
        }
        if let Some((component, sent, total)) = &self.transfer {
            return match total {
                Some(t) if *t > 0 => format!(
                    "transferred {component} {}/{t} bytes ({:.0}%)",
                    sent,
                    *sent as f64 * 100.0 / *t as f64
                ),
                _ => format!("transferred {component} {sent} bytes"),
            };
        }
        String::new()
    }
}

/// The cancel handle the UI holds while a restore runs.
///
/// There is nothing to cancel here, so the type exists only so the shared UI
/// code can name it. [`RestoreSession::cancel`] is a no-op.
#[derive(Debug, Clone, Default)]
pub struct RestoreSession;

impl RestoreSession {
    pub fn new() -> Self {
        Self
    }

    /// Ask the restore to stop. Returns immediately; there is no restore.
    pub fn cancel(&self) {}

    /// Whether a cancel has been requested. Never, on this platform.
    // Linux parity method: the shared UI checks the restore session, which
    // on this platform is a no-op handle.
    #[allow(dead_code)]
    pub fn is_cancelled(&self) -> bool {
        false
    }
}

/// Run a restore on the device the operator selected.
///
/// Always [`RestoreOutcome::Failed`]: the raw-USB transport a restore needs
/// is Linux-only in this build.
pub async fn run(
    _ipsw_path: &Path,
    _behavior: RestoreBehavior,
    _work_dir: &Path,
    _target_udid: &str,
    _session: RestoreSession,
    _on_progress: Arc<dyn Fn(ProgressLine) + Send + Sync>,
) -> RestoreOutcome {
    RestoreOutcome::Failed(
        "restore is Linux-only in this build (Windows needs a WinUSB-bound recovery device)".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_is_refused_even_where_the_usb_path_does_not_exist() {
        assert!(behavior_allowed(RestoreBehavior::Erase).is_ok());
        let reason = behavior_allowed(RestoreBehavior::Update).unwrap_err();
        assert!(reason.contains("preboard"), "{reason}");
    }

    #[test]
    fn only_a_complete_restore_counts_as_success() {
        assert!(RestoreOutcome::Complete.is_success());
        assert!(!RestoreOutcome::Cancelled.is_success());
        assert!(!RestoreOutcome::Failed("x".into()).is_success());
    }

    #[tokio::test]
    async fn run_refuses_instead_of_pretending() {
        let outcome = run(
            Path::new("/tmp/none.ipsw"),
            RestoreBehavior::Update,
            Path::new("/tmp"),
            "udid",
            RestoreSession::new(),
            Arc::new(|_| {}),
        )
        .await;
        match outcome {
            RestoreOutcome::Failed(reason) => {
                assert!(
                    reason.contains("Linux-only"),
                    "the failure must say why, got: {reason}"
                );
            }
            other => panic!("a restore cannot succeed here, got {other:?}"),
        }
    }
}
