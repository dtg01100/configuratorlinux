//! Post-enrollment verification: poll `IsSupervised` until the device
//! flips it to `true`, or the timeout elapses.
//!
//! Per `docs/specs/lockdown-keys.md` §verification and
//! `docs/specs/cli-reference.md` §enroll status. Implemented as a free
//! function so it composes cleanly with any caller that has an
//! `&dyn Idevice` (the CLI passes a `ProdIdevice`; the orchestrator
//! passes a `MockIdevice`).
//!
//! Semantics:
//!  * `Ok(true)` — saw `IsSupervised=true` within the timeout
//!  * `Ok(false)` — device connected but the key was still `false`
//!    at the deadline. Caller decides whether to retry, treat as
//!    warning, or surface as error.
//!  * `Err(DeviceError)` — couldn't even read the key (no lockdown,
//!    Disconnected, etc.). Caller surfaces.
//!
//! The default timeout matches the spec's 30s. We poll every 500ms.
//! The lockdown cache can be stale after a freshly-applied cloud
//! config; reopening a fresh handle per probe (`lockdown(udid)`)
//! handles that.

use crate::device::idevice_trait::DeviceError;
#[cfg(test)]
use crate::device::idevice_trait::Idevice;
use crate::device::mobile_config::{MobileConfigError, MobileConfigServiceLike};
use plist::Value;
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error("device error: {0}")]
    Device(#[from] DeviceError),
    #[error("MCInstall error: {0}")]
    MobileConfig(#[from] MobileConfigError),
}

/// Poll `IsSupervised` until it flips to `true` or `timeout` elapses.
///
/// `Ok(true)` = supervised confirmed. `Ok(false)` = probe loop ran
/// without seeing the flip. `Err(_)` = a transient error pushed us
/// out (rare; usually means the device vanished). Callers typically
/// treat `Ok(false)` as a soft warning and `Err(_)` as a hard fail.
#[cfg(test)]
pub async fn wait_for_supervised(
    idev: &dyn Idevice,
    udid: &str,
    timeout: Duration,
) -> Result<bool, VerifyError> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        match probe(idev, udid).await {
            Ok(true) => return Ok(true),
            Ok(false) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(_e) => {
                // device-side error: keep polling (lockdown cache
                // may be stale). The total timeout will cut us off.
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    Ok(false)
}

/// Poll the device's applied cloud configuration. On modern iOS the
/// lockdown `IsSupervised` key can remain absent even though
/// `GetCloudConfiguration` reports `IsSupervised=true`; the applied
/// configuration is the authoritative state after SetCloudConfiguration.
pub async fn wait_for_supervised_config(
    svc: &dyn MobileConfigServiceLike,
    timeout: Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<bool, VerifyError> {
    let start = Instant::now();
    let mut heard_from_device = false;
    let mut last_error = None;
    while start.elapsed() < timeout {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            break;
        }
        match svc.get_cloud_configuration().await {
            Ok(Some(config)) => {
                heard_from_device = true;
                last_error = None;
                if config.get("IsSupervised") == Some(&Value::Boolean(true)) {
                    return Ok(true);
                }
            }
            Ok(None) => {
                heard_from_device = true;
                last_error = None;
            }
            Err(error) => last_error = Some(error),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if heard_from_device {
        Ok(false)
    } else if let Some(error) = last_error {
        Err(VerifyError::MobileConfig(error))
    } else {
        Ok(false)
    }
}

/// One read: open a fresh lockdown handle, ask for `IsSupervised`.
#[cfg(test)]
async fn probe(idev: &dyn Idevice, udid: &str) -> Result<bool, DeviceError> {
    let lk = idev.lockdown(udid)?;
    match lk.get_value("IsSupervised").await? {
        Value::Boolean(true) => Ok(true),
        _ => Ok(false),
    }
}

/// Convenience wrapper that mirrors the `MockLockdown::with_value`
/// test style — single read, no retries. Returns the raw value so
/// unit tests can assert on the polling cadence.
#[cfg(test)]
pub async fn read_supervised_value(
    idev: &dyn Idevice,
    udid: &str,
) -> Result<Option<Value>, DeviceError> {
    let lk = idev.lockdown(udid)?;
    match lk.get_value("IsSupervised").await? {
        v @ Value::Boolean(_) => Ok(Some(v)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::idevice_trait::MockIdevice;
    use plist::Value;
    use std::time::Duration;
    #[tokio::test]
    async fn cloud_configuration_confirms_supervision_when_lockdown_key_is_missing() {
        let svc = crate::device::mobile_config::MockMobileConfigService::new().with_script(|s| {
            s.get_cloud_response = Some(plist::Dictionary::from_iter([(
                String::from("IsSupervised"),
                Value::Boolean(true),
            )]));
        });

        assert!(
            wait_for_supervised_config(&svc, Duration::from_millis(200), None)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn cloud_configuration_transport_errors_are_not_a_successful_timeout() {
        let svc = crate::device::mobile_config::MockMobileConfigService::new().with_script(|s| {
            s.get_cloud_fail = true;
        });

        assert!(matches!(
            wait_for_supervised_config(&svc, Duration::from_millis(200), None).await,
            Err(VerifyError::MobileConfig(_))
        ));
    }

    #[tokio::test]
    async fn a_transient_error_is_forgotten_after_the_device_answers() {
        struct FlakyService(std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl MobileConfigServiceLike for FlakyService {
            async fn get_cloud_configuration(
                &self,
            ) -> Result<Option<plist::Dictionary>, MobileConfigError> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    Err(MobileConfigError::Disconnected)
                } else {
                    Ok(None)
                }
            }
            async fn set_cloud_configuration(
                &self,
                _: plist::Dictionary,
            ) -> Result<(), MobileConfigError> {
                Ok(())
            }
            async fn escalate(&self, _: &[u8]) -> Result<(), MobileConfigError> {
                Ok(())
            }
            async fn install_profile(&self, _: &[u8]) -> Result<(), MobileConfigError> {
                Ok(())
            }
            async fn install_profile_silent(
                &self,
                _: &[u8],
                _: &[u8],
            ) -> Result<(), MobileConfigError> {
                Ok(())
            }
            async fn store_profile(&self, _: &[u8], _: &str) -> Result<(), MobileConfigError> {
                Ok(())
            }
            async fn erase_device(&self, _: bool, _: bool) -> Result<(), MobileConfigError> {
                Ok(())
            }
            async fn restart_device(&self) -> Result<(), MobileConfigError> {
                Ok(())
            }
        }

        let svc = FlakyService(std::sync::atomic::AtomicUsize::new(0));
        let ok = wait_for_supervised_config(&svc, Duration::from_millis(650), None)
            .await
            .expect("a responsive device must not surface the old transient error");
        assert!(!ok);
    }

    #[tokio::test]
    async fn a_cancelled_poll_stops_without_waiting_for_the_timeout() {
        let svc = crate::device::mobile_config::MockMobileConfigService::new();
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let start = std::time::Instant::now();
        let ok = wait_for_supervised_config(&svc, Duration::from_secs(30), Some(&cancel))
            .await
            .unwrap();
        assert!(!ok);
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn returns_true_when_immediate_flip() {
        let mut m = MockIdevice::default();
        // Use the default pairable UDID so MockIdevice::lockdown
        // can construct the lockdown handle for us during the
        // probe loop.
        m.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            Value::Boolean(true),
        );
        // Bound the test at 200ms — the mock returns true on first probe.
        let res = wait_for_supervised(&m, "00008110-001234ABCD", Duration::from_millis(200))
            .await
            .unwrap();
        assert!(res);
        // Suppress unused-mut: m is read by wait_for_supervised above.
        let _ = m.state();
    }

    #[tokio::test]
    async fn returns_false_when_never_flips() {
        let mut m = MockIdevice::default();
        m.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            Value::Boolean(false),
        );
        // Polls every 500ms; bound at 200ms so the test returns in
        // well under a second.
        let res = wait_for_supervised(&m, "00008110-001234ABCD", Duration::from_millis(200))
            .await
            .unwrap();
        assert!(!res);
    }

    #[tokio::test]
    async fn read_supervised_value_returns_some_on_present() {
        let mut m = MockIdevice::default();
        m.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            Value::Boolean(true),
        );
        let v = read_supervised_value(&m, "00008110-001234ABCD")
            .await
            .unwrap();
        assert_eq!(v, Some(Value::Boolean(true)));
    }

    #[tokio::test]
    async fn wait_returns_false_on_unknown_udid_after_timeout() {
        // Default MockIdevice has pairable_udids = ["00008110…"].
        // "nope" is not pairable, so lockdown returns DeviceNotFound.
        let m = MockIdevice::default();
        let start = std::time::Instant::now();
        let res = wait_for_supervised(&m, "nope", Duration::from_millis(200))
            .await
            .unwrap();
        // Probe is best-effort; on unreachable device we still time
        // out, just faster than we would for `false`. Both flavors
        // are Ok(false).
        assert!(!res);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        assert!(!m.state().lock().unwrap().lockdown_calls.is_empty());
        let last = m
            .state()
            .lock()
            .unwrap()
            .lockdown_calls
            .last()
            .unwrap()
            .clone();
        assert_eq!(last, "nope");
    }
}
