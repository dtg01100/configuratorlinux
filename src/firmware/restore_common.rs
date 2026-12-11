//! The restore types both platform modules expose.
//!
//! `firmware::restore` is the Linux implementation on Linux and a refusal
//! stub everywhere else (see `restore_unsupported.rs`). The shared UI names
//! its types on every platform, so the definitions have to agree — they live
//! here once rather than being mirrored by hand in both modules.

use super::ipsw::RestoreBehavior;

/// Why a data-preserving `Update` restore is refused even though Erase is
/// enabled.
///
/// `Update` avoids wiping user data by running the preboard/stashbag
/// handshake before recovery; that handshake is not implemented in this
/// build. Only Erase has completed a full restore on hardware (iPad12,1,
/// 2026-12-03), so Update must not be reachable.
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

/// Where a restore ended up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// The device finished and is rebooting into the restored OS.
    ///
    /// Constructed only by the Linux restore path; on other platforms it is
    /// part of the outcome type the shared UI matches on.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Complete,
    /// The operator cancelled. If the device had already been put into
    /// recovery, it was rebooted out of it; cancelled before that, nothing
    /// was sent to the device.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Cancelled,
    /// Something failed. The device may be in recovery — the error text
    /// says which.
    Failed(String),
}

impl RestoreOutcome {
    /// Only the tests ask this; the UI matches on the variant itself.
    #[cfg(test)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_is_refused_everywhere() {
        assert!(behavior_allowed(RestoreBehavior::Erase).is_ok());
        let reason = behavior_allowed(RestoreBehavior::Update).unwrap_err();
        assert_eq!(reason, UPDATE_NOT_VALIDATED_MESSAGE);
        assert!(reason.contains("preboard"), "{reason}");
    }

    #[test]
    fn only_a_complete_restore_counts_as_success() {
        assert!(RestoreOutcome::Complete.is_success());
        assert!(!RestoreOutcome::Cancelled.is_success());
        assert!(!RestoreOutcome::Failed("x".into()).is_success());
    }

    #[test]
    fn a_progress_line_renders_its_most_specific_field() {
        let line = ProgressLine {
            operation: Some((7, 42)),
            step: Some("sending iBEC".into()),
            transfer: None,
        };
        assert_eq!(line.render(), "42% (operation 7)");
        let line = ProgressLine {
            operation: None,
            step: Some("sending iBEC".into()),
            transfer: None,
        };
        assert_eq!(line.render(), "step: sending iBEC");
        let line = ProgressLine {
            operation: None,
            step: None,
            transfer: Some(("asr".into(), 50, Some(200))),
        };
        assert_eq!(line.render(), "transferred asr 50/200 bytes (25%)");
        let line = ProgressLine {
            operation: None,
            step: None,
            transfer: Some(("asr".into(), 50, None)),
        };
        assert_eq!(line.render(), "transferred asr 50 bytes");
    }
}
