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

pub use super::restore_common::{
    behavior_allowed, ProgressLine, RestoreOutcome, UPDATE_NOT_VALIDATED_MESSAGE,
};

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
