//! Device-side trait abstraction over the `idevice` crate.
//!
//! Per `docs/specs/test-strategy.md` Layer 3. Production implementations live in
//! `idevice_impl.rs` (real) and the test-only `MockIdevice` below.
//!
//! Why the trait + handle split:
//!   - `Idevice` is dyn-compatible (sync methods) so callers can hold `&dyn Idevice`
//!     for cheap enumeration.
//!   - `LockdownClient` (now `AsyncLockdown`) is async — can't be a trait object
//!     under Rust's object safety rules. We wrap it in `LockdownHandle`
//!     (cheap-to-clone Arc<dyn AsyncLockdown>) so callers get a uniform handle.

#[cfg(test)]
use crate::device::list::REFUSED_SESSION;
use async_trait::async_trait;
#[cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use thiserror::Error;

use super::mobile_config::MobileConfigServiceLike;

#[derive(Debug, Error)]
pub enum DeviceError {
    /// usbmuxd could not be reached at all: no socket, connection refused,
    /// timed out. Carries the transport detail so a log line says which.
    ///
    /// Carrying the detail is the point of the `String`: "usbmuxd is not
    /// running" was printed for a socket that existed and refused us, which
    /// sent the operator to restart a daemon that was already running.
    #[error("usbmuxd is not reachable: {0}")]
    UsbmuxdUnavailable(String),
    /// The daemon's socket is there but this user may not open it.
    ///
    /// Distinct from [`DeviceError::UsbmuxdUnavailable`] because the fix is
    /// the opposite: not "start usbmuxd" but "add this user to the group that
    /// owns `/var/run/usbmuxd`" (or fix the udev rule). Diagnosed from
    /// `io::ErrorKind::PermissionDenied`, never from an error string.
    #[error("permission denied on the usbmuxd socket: {0}")]
    PermissionDenied(String),
    /// The daemon listed the device but the device would not give us a
    /// lockdownd session — locked screen, setup wizard, stale pair record.
    ///
    /// A typed variant rather than a marker substring inside
    /// `Lockdown(String)`: the state column and the Pair button both key off
    /// this, and matching English text in two layers meant a reworded error
    /// silently moved a device between "locked" and "unpaired".
    #[error("the device refused the lockdown session: {0}")]
    SessionRefused(String),
    #[error("device {0} not found")]
    DeviceNotFound(String),
    /// The device is listed by usbmuxd but lockdownd is not served on it
    /// (recovery/DFU): the connect to the lockdown port is refused or
    /// rejected.
    #[error("device {0} is in recovery mode (lockdownd not available)")]
    RecoveryMode(String),
    /// The device is attached but this host has never completed the trust
    /// handshake, so there is no session to open. Distinct from
    /// [`DeviceError::Lockdown`] because the UI's fix is "press Pair",
    /// not "check the cable".
    #[error("device {0} is not paired with this host")]
    NotPaired(String),
    #[error("lockdown error: {0}")]
    Lockdown(String),
    /// The device answered but does not expose this key (or prohibits
    /// reading it). Distinct from [`DeviceError::Lockdown`] so optional
    /// reads can tolerate an absent key without swallowing a transport
    /// failure.
    #[error("lockdown value {0} is not available")]
    MissingKey(String),
    #[error("activation failed: {0}")]
    Activation(#[from] crate::device::activation::ActivationError),
    // Intentional API surface: the AFC and syslog browsers are documented
    // stubs (Phase 1) and report through these variants once wired up.
    #[allow(dead_code)]
    #[error("AFC error: {0}")]
    Afc(String),
    #[allow(dead_code)]
    #[error("syslog relay error: {0}")]
    Syslog(String),
    #[error("the user declined the trust prompt")]
    PairingRejected,
    #[error("timed out waiting for the trust prompt")]
    PairingTimeout,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    // Returned by the stub service paths (see `AsyncLockdown::start_service`)
    // until the Phase 1 service wiring lands.
    #[allow(dead_code)]
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
}

#[derive(Debug, Clone)]
pub struct UsbmuxdDeviceRecord {
    pub udid: String,
}

impl From<crate::device::mobile_config::MobileConfigError> for DeviceError {
    fn from(e: crate::device::mobile_config::MobileConfigError) -> Self {
        DeviceError::Lockdown(e.to_string())
    }
}

pub trait Idevice: Send + Sync {
    fn usbmuxd(&self) -> &dyn UsbmuxdClient;
    fn lockdown(&self, udid: &str) -> Result<LockdownHandle, DeviceError>;

    /// Read lockdown values from a device that may refuse a session.
    ///
    /// A session failure — stale pair record, locked screen, setup wizard
    /// — does not stop lockdownd from answering individual `get_value`
    /// calls: the 2026-10-22 hardware session read `BoardId` and
    /// `HardwarePlatform` from an iPad7,11 whose session could not be
    /// started.
    ///
    /// Those two values are what identify the device for a firmware
    /// lookup, so refusing to answer because there is no session would
    /// make the firmware screen useless on exactly the devices an
    /// operator is most likely to be provisioning.
    ///
    /// Returns the values it could read. A key the device did not
    /// answer is simply absent — the caller decides what that means.
    fn lockdown_values(
        &self,
        udid: &str,
        keys: &[&str],
    ) -> Result<std::collections::HashMap<String, plist::Value>, DeviceError>;
}

pub trait UsbmuxdClient: Send + Sync {
    fn list_devices(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError>;
}

/// Async trait for the lockdown client. NOT dyn-compatible (async fn).
/// Wrap in `LockdownHandle` to use as a value.
#[async_trait]
pub trait AsyncLockdown: Send + Sync {
    async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError>;

    /// Start a lockdown service (e.g. `MobileConfigService::SERVICE_NAME`)
    /// and return a client for it. Mock impls return a scripted
    /// [`crate::device::mobile_config::MockMobileConfigService`]. The prod
    /// impl dials the real service socket (see
    /// [`ProdLockdown::start_service`](crate::device::idevice_impl::ProdLockdown)).
    async fn start_service(
        &self,
        name: &str,
    ) -> Result<Box<dyn MobileConfigServiceLike>, DeviceError>;

    /// Tail the syslog relay: each call returns the next complete log
    /// line (no trailing newline/NUL), or `Ok(None)` at EOF when the
    /// device drops the relay socket.
    ///
    /// Bytes are buffered internally across calls — lines straddle
    /// reads, and the relay frames each message `<line>\n\x00` — so
    /// the caller just consumes lines. The CLI loop and the GUI tail
    /// both drive this the same way.
    async fn syslog_next_line(&self) -> Result<Option<String>, DeviceError>;

    /// List one directory level over AFC: the entries at `path`, each
    /// with its `GetFileInfo` annotation when the device answered the
    /// stat. `.`/`..` are included as the device reports them. This
    /// is read-only — there is no write path behind it.
    ///
    /// The caller sequences recursion (the CLI's `--recursive`) off
    /// the returned entries' `is_dir()`.
    async fn afc_list(&self, path: &str) -> Result<Vec<crate::device::afc::AfcEntry>, DeviceError>;

    /// Tell the device to enter recovery mode (a lockdown
    /// `EnterRecovery` request). The device drops the session as it
    /// reboots into recovery, so the acknowledgement that comes back
    /// *before* the drop is the success signal — there is no further
    /// confirmation to wait for. The standalone verb requires `--yes`
    /// (a reboot interrupts in-flight enrollment/restore); the GUI
    /// gates its button behind a confirm dialog instead.
    async fn enter_recovery(&self) -> Result<(), DeviceError>;

    /// Activate the device if it is fresh. Returns `true` when this call
    /// changed it from `Unactivated` to `Activated`, `false` when it was
    /// already active. Supervised enrollment requires this before MCInstall
    /// becomes available on a factory-fresh device.
    async fn ensure_activated(&self) -> Result<bool, DeviceError>;
}

/// Handle returned by `Idevice::lockdown`. Cheap to clone (Arc inside).
#[derive(Clone)]
pub struct LockdownHandle {
    inner: Arc<dyn AsyncLockdown>,
}

impl LockdownHandle {
    pub fn new(inner: Arc<dyn AsyncLockdown>) -> Self {
        Self { inner }
    }
    pub async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError> {
        self.inner.get_value(key).await
    }
    pub async fn start_service(
        &self,
        name: &str,
    ) -> Result<Box<dyn MobileConfigServiceLike>, DeviceError> {
        self.inner.start_service(name).await
    }
    pub async fn syslog_next_line(&self) -> Result<Option<String>, DeviceError> {
        self.inner.syslog_next_line().await
    }
    pub async fn afc_list(
        &self,
        path: &str,
    ) -> Result<Vec<crate::device::afc::AfcEntry>, DeviceError> {
        self.inner.afc_list(path).await
    }
    pub async fn enter_recovery(&self) -> Result<(), DeviceError> {
        self.inner.enter_recovery().await
    }
    pub async fn ensure_activated(&self) -> Result<bool, DeviceError> {
        self.inner.ensure_activated().await
    }
}

// ──────────── Mock implementation ────────────
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MockIdeviceState {
    pub listed: Vec<String>,
    pub lockdown_calls: Vec<String>,
    pub get_value_calls: Vec<String>,
}

#[cfg(test)]
pub struct MockIdevice {
    state: Arc<Mutex<MockIdeviceState>>,
    pub responses: HashMap<(String, String), plist::Value>,
    pub listed_udids: Vec<String>,
    pub pairable_udids: Vec<String>,
    /// When set, `lockdown()` fails with this instead of returning a
    /// handle. Lets tests cover the "attached but no session" branch of
    /// `list_devices`, which the real iPad7,11 exercised.
    pub lockdown_error: Option<MockLockdownError>,
    /// Scripted syslog lines the mock relay hands out, in order.
    /// Mutable so a test can queue more lines after constructing the
    /// mock (e.g. lines that "arrive" after the first batch).
    pub syslog_lines: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    /// Scripted AFC directory listings, keyed by path. The mock's
    /// `afc_list` returns the entries for the requested path.
    pub afc_dirs:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<crate::device::afc::AfcEntry>>>>,
    /// Script applied to every MCInstall service this mock hands out
    /// (the enrollment verify poll reads `get_cloud_response`). Shared
    /// so a test can script one supervised device across reconnects.
    pub mc_script: Arc<std::sync::Mutex<crate::device::mobile_config::MockScript>>,
}

/// How a mocked `lockdown()` call fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum MockLockdownError {
    /// Has a pair record but lockdownd refused the session (locked
    /// screen, setup wizard).
    RefusedSession,
    /// The device is listed but its lockdown port is not served — a
    /// recovery/DFU device, which usbmuxd still enumerates.
    Recovery,
    /// A transport-level failure — neither paired nor locked.
    Transport,
}

#[cfg(test)]
impl Default for MockIdevice {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockIdeviceState::default())),
            responses: HashMap::new(),
            listed_udids: vec!["00008110-001234ABCD".into()],
            pairable_udids: vec!["00008110-001234ABCD".into()],
            lockdown_error: None,
            syslog_lines: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            afc_dirs: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            mc_script: Arc::new(std::sync::Mutex::new(
                crate::device::mobile_config::MockScript::default(),
            )),
        }
    }
}

#[cfg(test)]
impl MockIdevice {
    pub fn state(&self) -> Arc<Mutex<MockIdeviceState>> {
        self.state.clone()
    }
    /// Build a `LockdownHandle` directly from a (udid, responses) pair,
    /// bypassing the MockIdevice.lockdown() call. Useful in tests where
    /// the test code wants to construct a handle without going through
    /// the mock's lockdown_calls tracking.
    pub fn build_handle(
        &self,
        udid: &str,
        responses: HashMap<(String, String), plist::Value>,
    ) -> LockdownHandle {
        LockdownHandle::new(Arc::new(MockLockdown {
            udid: udid.to_string(),
            state: self.state.clone(),
            responses,
            syslog_lines: self.syslog_lines.clone(),
            afc_dirs: self.afc_dirs.clone(),
            mc_script: self.mc_script.clone(),
        }))
    }
}

#[cfg(test)]
impl Idevice for MockIdevice {
    fn usbmuxd(&self) -> &dyn UsbmuxdClient {
        self
    }
    fn lockdown(&self, udid: &str) -> Result<LockdownHandle, DeviceError> {
        self.state
            .lock()
            .unwrap()
            .lockdown_calls
            .push(udid.to_string());
        // Lets a test simulate "has a pair record, but lockdownd refuses
        // the session" — the real-device case that made `list` render a
        // paired iPad as `unpaired`. `MockIdevice` could not previously
        // express this, which is why no test covered it.
        if let Some(err) = self.lockdown_error.as_ref() {
            return Err(match err {
                MockLockdownError::RefusedSession => {
                    DeviceError::SessionRefused(REFUSED_SESSION.into())
                }
                MockLockdownError::Transport => {
                    DeviceError::Lockdown("device socket io failed".into())
                }
                MockLockdownError::Recovery => {
                    DeviceError::RecoveryMode(udid.to_string())
                }
            });
        }
        if !self.pairable_udids.contains(&udid.to_string()) {
            return Err(DeviceError::DeviceNotFound(udid.to_string()));
        }
        Ok(LockdownHandle::new(Arc::new(MockLockdown {
            udid: udid.to_string(),
            state: self.state.clone(),
            responses: self.responses.clone(),
            syslog_lines: self.syslog_lines.clone(),
            afc_dirs: self.afc_dirs.clone(),
            mc_script: self.mc_script.clone(),
        })))
    }

    /// Read values from the mock's scripted responses.
    ///
    /// Unlike [`MockIdevice::lockdown`], this succeeds even when the
    /// mock is set to refuse a session — that is the whole point of
    /// it. A device that refuses the session still answers
    /// `get_value`, and the firmware lookup depends on that.
    fn lockdown_values(
        &self,
        udid: &str,
        keys: &[&str],
    ) -> Result<std::collections::HashMap<String, plist::Value>, DeviceError> {
        self.state
            .lock()
            .unwrap()
            .lockdown_calls
            .push(udid.to_string());
        if !self.pairable_udids.contains(&udid.to_string()) {
            return Err(DeviceError::DeviceNotFound(udid.to_string()));
        }
        let mut out = std::collections::HashMap::new();
        for key in keys {
            if let Some(v) = self.responses.get(&(udid.to_string(), (*key).to_string())) {
                out.insert((*key).to_string(), v.clone());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
impl UsbmuxdClient for MockIdevice {
    fn list_devices(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
        let mut s = self.state.lock().unwrap();
        s.listed.push("list_devices".into());
        Ok(self
            .listed_udids
            .iter()
            .map(|udid| UsbmuxdDeviceRecord { udid: udid.clone() })
            .collect())
    }
}

#[cfg(test)]
pub struct MockLockdown {
    pub udid: String,
    state: Arc<Mutex<MockIdeviceState>>,
    pub responses: HashMap<(String, String), plist::Value>,
    pub syslog_lines: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    pub afc_dirs:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<crate::device::afc::AfcEntry>>>>,
    /// Shared MCInstall script (see `MockIdevice::mc_script`).
    pub mc_script: Arc<std::sync::Mutex<crate::device::mobile_config::MockScript>>,
}

#[cfg(test)]
impl MockLockdown {
    /// Helper: build a `MockMobileConfigService` fresh (kept for
    /// callers that want an unscripted service).
    #[allow(dead_code)]
    fn fresh_service() -> Box<dyn MobileConfigServiceLike> {
        Box::new(super::mobile_config::MockMobileConfigService::new())
    }

    /// Build the service handing out the shared script (verify poll).
    fn scripted_service(
        script: Arc<std::sync::Mutex<crate::device::mobile_config::MockScript>>,
    ) -> Box<dyn MobileConfigServiceLike> {
        Box::new(super::mobile_config::MockMobileConfigService::new().with_shared_script(script))
    }
}

#[async_trait]
#[cfg(test)]
impl AsyncLockdown for MockLockdown {
    async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError> {
        self.state
            .lock()
            .unwrap()
            .get_value_calls
            .push(key.to_string());
        self.responses
            .get(&(self.udid.clone(), key.to_string()))
            .cloned()
            .ok_or_else(|| DeviceError::MissingKey(key.to_string()))
    }

    async fn start_service(
        &self,
        _name: &str,
    ) -> Result<Box<dyn MobileConfigServiceLike>, DeviceError> {
        // We track the start-service invocation in the shared mock
        // state so integration tests can assert that the orchestrator
        // requested the right service name. We don't currently
        // differentiate per-name — both lockdown and
        // mobileconfigd start through the same code path on the
        // device — so we just bump a counter and return a fresh mock.
        self.state
            .lock()
            .unwrap()
            .lockdown_calls
            .push(format!("start_service:{_name}"));
        Ok(Self::scripted_service(self.mc_script.clone()))
    }

    async fn syslog_next_line(&self) -> Result<Option<String>, DeviceError> {
        self.state
            .lock()
            .unwrap()
            .lockdown_calls
            .push("syslog_next_line".into());
        Ok(self.syslog_lines.lock().unwrap().pop_front())
    }

    async fn afc_list(&self, path: &str) -> Result<Vec<crate::device::afc::AfcEntry>, DeviceError> {
        self.state
            .lock()
            .unwrap()
            .lockdown_calls
            .push(format!("afc_list:{path}"));
        self.afc_dirs
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| DeviceError::Afc(format!("no such AFC path: {path}")))
    }

    async fn enter_recovery(&self) -> Result<(), DeviceError> {
        self.state
            .lock()
            .unwrap()
            .lockdown_calls
            .push("enter_recovery".into());
        Ok(())
    }

    async fn ensure_activated(&self) -> Result<bool, DeviceError> {
        self.state
            .lock()
            .unwrap()
            .lockdown_calls
            .push("ensure_activated".into());
        match self
            .responses
            .get(&(self.udid.clone(), "ActivationState".into()))
        {
            Some(plist::Value::String(state)) if state == "Activated" => Ok(false),
            Some(plist::Value::String(state)) if state == "Unactivated" => Ok(true),
            Some(_) => Err(DeviceError::Lockdown(
                "ActivationState is not a string".into(),
            )),
            None => Err(DeviceError::Lockdown(
                "no canned response for ActivationState".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::Value;

    #[test]
    fn mock_lists_canned_udids() {
        let m = MockIdevice::default();
        let devices = m.usbmuxd().list_devices().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].udid, "00008110-001234ABCD");
        assert_eq!(m.state().lock().unwrap().listed, vec!["list_devices"]);
    }

    #[tokio::test]
    async fn mock_lockdown_returns_canned_value() {
        let mut m = MockIdevice::default();
        m.responses.insert(
            ("00008110-001234ABCD".into(), "DeviceName".into()),
            Value::String("Acme-iPad-07".into()),
        );
        let lk = m.lockdown("00008110-001234ABCD").unwrap();
        let v = lk.get_value("DeviceName").await.unwrap();
        assert_eq!(v, Value::String("Acme-iPad-07".into()));
    }

    #[test]
    fn mock_lockdown_rejects_unknown_udid() {
        let m = MockIdevice::default();
        assert!(matches!(
            m.lockdown("nonexistent"),
            Err(DeviceError::DeviceNotFound(_))
        ));
    }

    /// Values must be readable from a device that refuses the session.
    ///
    /// A locked device — or one still on the setup screen — refuses
    /// `start_session`, and `MockIdevice::lockdown` returns an error
    /// for it. But lockdownd still answers `get_value` on such a
    /// device, and the firmware lookup depends on that: the board id
    /// and chip id are how a locked device is identified.
    ///
    /// Verified on the real iPad7,11 (2026-10-22), which refused its
    /// session yet still answered `BoardId` and `HardwarePlatform`.
    #[test]
    fn values_are_readable_from_a_device_that_refuses_the_session() {
        let mut m = MockIdevice {
            pairable_udids: vec!["udid-a".into()],
            lockdown_error: Some(MockLockdownError::RefusedSession),
            ..Default::default()
        };
        m.responses.insert(
            ("udid-a".into(), "BoardId".into()),
            Value::Integer(28.into()),
        );
        m.responses.insert(
            ("udid-a".into(), "HardwarePlatform".into()),
            Value::String("t8010".into()),
        );

        // The session path fails, as it should.
        assert!(m.lockdown("udid-a").is_err());

        // The values path succeeds.
        let values = m
            .lockdown_values("udid-a", &["BoardId", "HardwarePlatform"])
            .expect("values must be readable without a session");
        assert_eq!(
            values.get("BoardId").and_then(|v| v.as_unsigned_integer()),
            Some(28)
        );
        assert_eq!(
            values.get("HardwarePlatform").and_then(|v| v.as_string()),
            Some("t8010")
        );
    }

    /// A key the device does not answer is absent, not an error.
    ///
    /// The caller decides what a missing key means; the read itself
    /// should not fail because one key was unavailable.
    #[test]
    fn a_missing_key_is_absent_rather_than_an_error() {
        let mut m = MockIdevice {
            pairable_udids: vec!["udid-a".into()],
            ..Default::default()
        };
        m.responses.insert(
            ("udid-a".into(), "BoardId".into()),
            Value::Integer(28.into()),
        );

        let values = m
            .lockdown_values("udid-a", &["BoardId", "HardwarePlatform"])
            .unwrap();
        assert!(values.contains_key("BoardId"));
        assert!(!values.contains_key("HardwarePlatform"));
    }
}
