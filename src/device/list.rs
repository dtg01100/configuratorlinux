//! Device enumeration orchestrator.

use crate::device::idevice_trait::{DeviceError, Idevice};
use crate::device::info::{fetch as fetch_device_info, DeviceInfo};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct DeviceSummary {
    pub udid: String,
    pub info: Option<DeviceInfo>,
    /// "paired" | "unpaired" | "recovery"
    pub state: String,
}

/// Enumerate connected devices via the trait; for each, attempt to read
/// lockdown info. Failures on individual devices don't blank the whole list.
///
/// The enumeration itself is *not* swallowed: a usbmuxd that cannot be
/// reached (or a socket this user may not open) used to collapse into an
/// empty `Vec`, which the CLI rendered as "(no devices connected — start
/// usbmuxd and plug in an iOS device)" and exit 4. With the daemon running
/// but refusing us, or a device attached but unlocked-out, that message is
/// actively wrong, so the error is now returned and the caller decides how to
/// report it.
///
/// The state column is derived from what `lockdown` reports, and the
/// distinction matters: a device that usbmuxd lists but that we've never
/// trusted reads as `unpaired` (offer Pair), while one that lockdown
/// accepted and answered is `paired`. A session refusal is its own state
/// (`locked`), matched on [`DeviceError::SessionRefused`] rather than on
/// whether an error message happened to contain a phrase.
pub fn list_devices(dev: &dyn Idevice) -> Result<Vec<DeviceSummary>, DeviceError> {
    let records = dev.usbmuxd().list_devices()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(DeviceError::Io)?;
    Ok(records
        .into_iter()
        .map(|rec| {
            let (info, state) = match dev.lockdown(&rec.udid) {
                Ok(lk) => match rt.block_on(fetch_device_info(&lk)) {
                    Ok(info) => (Some(info), "paired".to_string()),
                    Err(e) => (None, state_for_lockdown_error(&e)),
                },
                // No lockdown session at all. In practice this is a
                // device in recovery/DFU, which usbmuxd lists but which
                // lockdownd does not serve.
                Err(DeviceError::DeviceNotFound(_)) => (None, "recovery".to_string()),
                // Everything else that stopped us opening a session goes
                // through the classifier. Routing it to a literal
                // "unpaired" here is what made a paired-but-locked
                // device read as unpaired: the refusal arrives as
                // `DeviceError::Lockdown`, hit this arm, and skipped
                // `state_for_lockdown_error` entirely.
                Err(e) => (None, state_for_lockdown_error(&e)),
            };
            DeviceSummary {
                udid: rec.udid,
                info,
                state,
            }
        })
        .collect())
}

/// The human detail carried by [`DeviceError::SessionRefused`].
///
/// One constant so the mock and the production mapper say the same thing.
/// It is *not* matched on any more: the classification is the variant.
pub const REFUSED_SESSION: &str =
    "the device is locked, or still in Setup Assistant — unlock it and retry";

/// Map a lockdown read failure onto the state column.
///
/// Only a genuine "never trusted this host" is `unpaired`. A device that
/// refused its session gets `locked`, because that is what the operator has
/// to fix — otherwise they waste time pairing a device that is already
/// paired. Matched on the typed variant, so rewording the detail text cannot
/// move a device between states.
fn state_for_lockdown_error(e: &DeviceError) -> String {
    match e {
        DeviceError::RecoveryMode(_) => "recovery".to_string(),
        DeviceError::NotPaired(_) => "unpaired".to_string(),
        // A session refusal is its own state
        // (`locked`), matched on [`DeviceError::SessionRefused`] rather than on
        // whether an error message happened to contain a phrase.
        DeviceError::SessionRefused(_) => "locked".to_string(),
        _ => "unpaired".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::idevice_trait::{MockIdevice, UsbmuxdClient, UsbmuxdDeviceRecord};
    use plist::Value;

    // ── state classification ──────────────────────────────────────
    //
    // The regression these guard: `ProdIdevice::lockdown` used to return
    // `NotImplemented`, and `list_devices` folded every non-NotFound
    // error into "unpaired". Every real device therefore rendered
    // unpaired and every paired-only action stayed disabled. A device
    // that has genuinely never been trusted and a device whose lockdown
    // call failed for any other reason must stay distinguishable.

    #[test]
    fn missing_pair_record_reads_as_unpaired() {
        // The device is attached and listed, but this host has no pair
        // record. "Unpaired" is the actionable claim: press Pair.
        assert_eq!(
            state_for_lockdown_error(&DeviceError::NotPaired("udid-a".into())),
            "unpaired"
        );
    }

    // ── end-to-end through list_devices ──────────────────────────
    //
    // The unit tests above call `state_for_lockdown_error` directly, and
    // they all passed while a real paired iPad still rendered as
    // `unpaired` — because `list_devices` had its own
    // `Err(_) => "unpaired"` arm that never called the classifier. These
    // go through the real function.

    #[test]
    fn list_devices_reports_a_paired_locked_device_as_locked() {
        // The live-device regression, end to end: this iPad has a pair
        // record and refuses its session.
        let mut m = MockIdevice::default();
        m.lockdown_error = Some(crate::device::idevice_trait::MockLockdownError::RefusedSession);
        let out = list_devices(&m).expect("enumeration must succeed");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].state, "locked", "got {:?}", out[0].state);
    }

    #[test]
    fn list_devices_does_not_call_a_transport_failure_locked() {
        let mut m = MockIdevice::default();
        m.lockdown_error = Some(crate::device::idevice_trait::MockLockdownError::Transport);
        let out = list_devices(&m).expect("enumeration must succeed");
        assert_eq!(out[0].state, "unpaired");
    }

    #[test]
    fn list_devices_still_reports_a_missing_device_as_recovery() {
        // usbmuxd lists it, lockdownd does not serve it -> recovery.
        let mut m = MockIdevice::default();
        m.pairable_udids = vec![];
        let out = list_devices(&m).expect("enumeration must succeed");
        assert_eq!(out[0].state, "recovery");
    }

    #[test]
    fn list_devices_reports_a_refused_lockdown_connect_as_recovery() {
        // What a listed recovery-mode device does: usbmuxd knows the
        // device, but connecting to lockdownd's port is refused.
        let mut m = MockIdevice::default();
        m.lockdown_error = Some(crate::device::idevice_trait::MockLockdownError::Recovery);
        let out = list_devices(&m).expect("enumeration must succeed");
        assert_eq!(out[0].state, "recovery");
    }

    #[test]
    fn a_paired_but_sessionsless_device_is_locked_not_unpaired() {
        // The regression: a device that has a pair record but cannot start
        // a session rendered as "unpaired", telling the operator to pair a
        // device that is already paired.
        let e = DeviceError::SessionRefused(REFUSED_SESSION.into());
        assert_eq!(state_for_lockdown_error(&e), "locked");
    }

    /// Rewording the detail text must not move the device between states.
    ///
    /// This is the whole reason the refusal is a typed variant: while it was
    /// a phrase inside `Lockdown(String)`, `state_for_lockdown_error` matched
    /// the phrase, and any change to the message silently reclassified a
    /// locked device as unpaired.
    #[test]
    fn a_session_refusal_is_locked_whatever_its_detail_says() {
        for detail in [
            "",
            "something entirely different",
            "the device refused the session",
        ] {
            let e = DeviceError::SessionRefused(detail.into());
            assert_eq!(
                state_for_lockdown_error(&e),
                "locked",
                "detail {detail:?} changed the classification"
            );
        }
    }

    #[test]
    fn an_unrelated_lockdown_failure_does_not_claim_locked() {
        // A transport failure is not a locked screen, and calling it one
        // sends the operator to unlock a device that is not locked.
        let e = DeviceError::Lockdown("device socket io failed".into());
        assert_eq!(state_for_lockdown_error(&e), "unpaired");
    }

    #[test]
    fn generic_lockdown_failure_falls_back_to_unpaired() {
        // A transient protocol error carries no pairing information, so it
        // falls through to the same bucket rather than inventing a new
        // state. Documented here because the alternative — an `unknown`
        // state — would need its own colour and legend entry for a case
        // that clears on the next poll.
        let e = DeviceError::Lockdown("unexpected response from device".into());
        assert_eq!(state_for_lockdown_error(&e), "unpaired");
    }

    #[test]
    fn a_locked_device_never_renders_as_recovery() {
        // Recovery is reserved for "usbmuxd lists it, lockdownd does not
        // serve it". A lockdown error means lockdownd answered.
        assert_ne!(
            state_for_lockdown_error(&DeviceError::SessionRefused("x".into())),
            "recovery"
        );
        assert_ne!(
            state_for_lockdown_error(&DeviceError::Lockdown("locked".into())),
            "recovery"
        );
    }

    #[test]
    fn list_returns_one_summary_per_usbmuxd_record() {
        let mut m = MockIdevice::default();
        m.listed_udids = vec!["udid-a".into(), "udid-b".into()];
        m.pairable_udids = vec!["udid-a".into()];
        m.responses.insert(
            ("udid-a".into(), "DeviceName".into()),
            Value::String("iPad-test".into()),
        );
        m.responses.insert(
            ("udid-a".into(), "UniqueDeviceID".into()),
            Value::String("udid-a".into()),
        );

        let summaries = list_devices(&m).expect("enumeration must succeed");
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].udid, "udid-a");
        assert_eq!(summaries[0].state, "paired");
        assert!(summaries[0].info.is_some());
        assert_eq!(summaries[1].udid, "udid-b");
        assert_eq!(summaries[1].state, "recovery");
        assert!(summaries[1].info.is_none());
    }

    /// An enumeration failure is an error, not an empty device list.
    ///
    /// `device list` used to print "(no devices connected — start usbmuxd and
    /// plug in an iOS device)" for a usbmuxd that was running but refusing
    /// this user, because `list_devices` folded the error into `Vec::new()`.
    /// Two different problems, one message, and it pointed at the wrong fix.
    #[test]
    fn an_enumeration_failure_is_returned_not_folded_into_an_empty_list() {
        struct Down;
        impl UsbmuxdClient for Down {
            fn list_devices(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
                Err(DeviceError::UsbmuxdUnavailable("connection refused".into()))
            }
        }
        struct Denied;
        impl UsbmuxdClient for Denied {
            fn list_devices(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
                Err(DeviceError::PermissionDenied("EACCES".into()))
            }
        }
        // A trait object can't be handed to `list_devices` (it needs a full
        // `Idevice`), so the assertion is on the seam that was lossy: the
        // error must reach the caller. `MockIdevice` exercises the rest.
        assert!(matches!(
            Down.list_devices(),
            Err(DeviceError::UsbmuxdUnavailable(_))
        ));
        assert!(matches!(
            Denied.list_devices(),
            Err(DeviceError::PermissionDenied(_))
        ));
    }

    /// End-to-end through `list_devices` with an enumeration failure: the
    /// error survives, and the caller sees a reason instead of an empty list.
    #[test]
    fn list_devices_propagates_the_enumeration_error() {
        struct BrokenIdevice;
        impl UsbmuxdClient for BrokenIdevice {
            fn list_devices(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
                Err(DeviceError::PermissionDenied(
                    "Permission denied (os error 13)".into(),
                ))
            }
        }
        impl Idevice for BrokenIdevice {
            fn usbmuxd(&self) -> &dyn UsbmuxdClient {
                self
            }
            fn lockdown(&self, udid: &str) -> Result<crate::device::LockdownHandle, DeviceError> {
                Err(DeviceError::DeviceNotFound(udid.to_string()))
            }
            fn lockdown_values(
                &self,
                _udid: &str,
                _keys: &[&str],
            ) -> Result<std::collections::HashMap<String, plist::Value>, DeviceError> {
                Err(DeviceError::NotImplemented("test stub"))
            }
        }

        match list_devices(&BrokenIdevice) {
            Err(DeviceError::PermissionDenied(detail)) => {
                assert!(detail.contains("Permission denied"), "{detail}");
            }
            other => panic!(
                "an enumeration failure must surface as an error, got {:?}",
                other.map(|v| v.len())
            ),
        }
    }
}
