//! Supervised enrollment orchestrator.
//!
//! Implements Phase 4 Task 4.6's `enrollment::run`. The orchestrator
//! drives the device through the supervised-enrollment protocol in the
//! same order Apple's Configurator app does:
//!
//! 1. Open a lockdown handle to the device and activate it if fresh
//! 2. Build the cloud-config dict per [`crate::cloud_config`] and
//!    push it through `MobileConfigService.set_cloud_configuration`
//! 3. If the device already had a config, decide whether it matches
//! 4. When the org carries a vendor-signed MDM profile, build a keybag
//!    (intermediate key + cert concat) per [`crate::keybag`] and install
//!    that profile via `install_profile_silent` (which escalates first).
//!    If SCEP/MDM is unreachable before Setup Assistant, store the same
//!    bytes for post-setup installation instead.
//! 5. Poll `GetCloudConfiguration` via
//!    [`verify::wait_for_supervised_config`] to confirm supervision.
//!
//! Each step returns a [`StepStatus`] in the [`EnrollmentResult`] so
//! `enroll run` can render progress + a JSON summary.
//!
//! Per the plan, the orchestrator works against a `&dyn Idevice` so
//! it can be driven by the CLI (via `ProdIdevice`) or by
//! `MockIdevice` in unit/integration tests.

pub mod verify;

use crate::cloud_config::CloudConfigPayload;

/// Run-scoped switches the CLI exposes as flags (`enroll run --mdm-only`,
/// `--no-verify`). The full five-step run is the default; these narrow it
/// without changing its shape:
///
/// - `mdm_only` — the device is (presumed) already supervised: skip the
///   cloud-config/cert push and install only Wi-Fi + the vendor MDM
///   profile (the steps that need the supervision keybag). Pair still
///   gates the lockdown session; verify still confirms afterwards
///   unless `no_verify` is also set.
/// - `no_verify` — skip the `GetCloudConfiguration` supervision poll;
///   the verify step reports `Skipped` and the run can still succeed.
///
/// Both together are refused by the CLI before any device contact:
/// installing profiles on a device whose supervision was never confirmed
/// is the failure both flags exist to avoid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EnrollmentOpts {
    pub mdm_only: bool,
    pub no_verify: bool,
}
use crate::device::idevice_trait::{DeviceError, Idevice, LockdownHandle};
use crate::device::mobile_config::{MobileConfigError, MobileConfigServiceLike, SERVICE_NAME};
use crate::keybag;
use crate::org::Org;
use crate::org_store::OrgStore;
use serde::Serialize;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

/// Per-step outcome. Drives CLI progress + JSON shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Ok,
    Failed,
    Warning,
    Skipped,
}

#[derive(Debug, Error)]
pub enum EnrollmentError {
    #[error("org {0} not found")]
    OrgNotFound(Uuid),
    #[error("org has no supervision chain — run `enroll init --org <uuid>` first")]
    ChainNotGenerated,
    #[error("profile build failed: {0}")]
    ProfileBuild(#[from] crate::profile::ProfileError),
    #[error("cloud-config build failed: {0}")]
    CloudConfigBuild(#[from] crate::cloud_config::CloudConfigError),
    #[error("keybag build failed: {0}")]
    Keybag(#[from] keybag::KeybagError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("device error: {0}")]
    Device(#[from] DeviceError),
    #[error("device disconnected while talking to the device")]
    Disconnected,
    /// A MobileConfigService rejection (a device `Status=Error`, a
    /// protocol fault). Unlike [`EnrollmentError::Disconnected`] this is
    /// not a teardown, so it must never trigger the supervision-reboot
    /// recovery path.
    #[error("device protocol error: {0}")]
    MobileConfig(MobileConfigError),
    #[error("cloud config mismatch: {0}")]
    CloudConfigMismatch(String),
    #[error("supervision identity expired on {0}; re-run `enroll init` for this org to rotate it")]
    ChainExpired(String),
    #[error("verify step failed: {0}")]
    Verify(#[from] verify::VerifyError),
    #[error("org state error: {0}")]
    OrgState(#[from] crate::org::OrgError),
    #[error("Wi-Fi profile error: {0}")]
    Wifi(#[from] crate::wifi::WifiError),
    #[error("enrollment error: {0}")]
    Other(String),
}

/// Classify a MobileConfigService error.
///
/// Only a transport teardown means "the device went away" (the supervision
/// reboot `run_with_hooks` recovers from). A rejection — the device answered
/// `Status=Error`, said it needs network/Setup Assistant, or the protocol
/// exchange failed — is a hard error. Collapsing the two made every such
/// rejection look like an applied configuration.
impl From<MobileConfigError> for EnrollmentError {
    fn from(error: MobileConfigError) -> Self {
        match error {
            MobileConfigError::Disconnected => EnrollmentError::Disconnected,
            other => EnrollmentError::MobileConfig(other),
        }
    }
}

/// Aggregate result of an `enrollment::run` call. Used as the JSON
/// shape for `enroll run --json` and as the state object the GUI's
/// Enrollment stepper consumes.
#[derive(Debug, Serialize)]
pub struct EnrollmentResult {
    pub udid: String,
    pub device_name: String,
    pub org_id: String,
    pub pair: StepStatus,
    pub push: StepStatus,
    pub wifi: StepStatus,
    pub verify: StepStatus,
    pub mdm_enroll: StepStatus,
    pub elapsed_seconds: f64,
    pub errors: Vec<String>,
    /// True when the operator asked to stop and the run halted at a
    /// checkpoint. A cancelled run is not a success even if every step that
    /// did run was `Ok`.
    pub cancelled: bool,
    /// True when `--mdm-only` narrowed the run: the cloud-config/cert push
    /// was skipped because the device was presumed already supervised
    /// (only the profile installs ran). Serialized so scripts can see the
    /// narrowing was intentional rather than a partial run.
    pub mdm_only: bool,
    /// True when `--no-verify` skipped the supervision poll (`verify`
    /// reports `Skipped`).
    pub no_verify: bool,
    /// When the run finished. The GUI's history column renders this; it used
    /// to stamp every row with the render-time clock.
    pub finished_at: chrono::DateTime<chrono::Utc>,
}

impl EnrollmentResult {
    /// A run only succeeds when it was not cancelled, pair/push/verification
    /// actually ran without failing, Wi-Fi did not fail, and MDM enrollment
    /// did not fail. `mdm_enroll=Warning` is the expected deferred-install
    /// state when the device has no network. `wifi=Skipped` means the org
    /// configured no managed Wi-Fi; a skipped pair or push/verify means the
    /// step never ran (only reachable by cancelling or, for verify, by
    /// `--no-verify`) and is therefore not a success — except that the two
    /// intentional skips (`push` under `--mdm-only`, `verify` under
    /// `--no-verify`) do not fail the run, because the operator asked for
    /// exactly that narrowing.
    pub fn is_success(&self) -> bool {
        !self.cancelled
            && !matches!(self.pair, StepStatus::Failed | StepStatus::Skipped)
            && !matches!(self.push, StepStatus::Failed)
            && (self.mdm_only || self.push != StepStatus::Skipped)
            && !matches!(self.wifi, StepStatus::Failed)
            && !matches!(self.verify, StepStatus::Failed)
            && (self.no_verify || self.verify != StepStatus::Skipped)
            && !matches!(self.mdm_enroll, StepStatus::Failed)
    }
}

/// One step of a run, reported to an observer at its start and end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepUpdate {
    /// Zero-based step index in the order the GUI renders them:
    /// 0 pair, 1 push, 2 Wi-Fi, 3 verify, 4 MDM enroll.
    pub step: usize,
    /// `None` = the step just started; `Some(status)` = it finished.
    pub status: Option<StepStatus>,
}

/// Cooperative hooks for a caller that wants to watch or stop a run.
///
/// The CLI passes none (see [`run`]). The GUI uses both: the callback streams
/// live step progress, and the flag stops the run at the next checkpoint.
/// Cancellation is never checked in the middle of a device call, so the
/// device is not left half-way through a protocol exchange.
#[derive(Default)]
pub struct RunHooks<'a> {
    /// Polled between steps. When set, no further step starts and the result
    /// comes back with `cancelled = true`.
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
    /// Called when a step starts (`status: None`) and when it finishes.
    pub on_step: Option<&'a (dyn Fn(StepUpdate) + Send)>,
}

impl RunHooks<'_> {
    fn started(&self, step: usize) {
        if let Some(report) = self.on_step {
            report(StepUpdate { step, status: None });
        }
    }

    fn finished(&self, step: usize, status: StepStatus) {
        if let Some(report) = self.on_step {
            report(StepUpdate {
                step,
                status: Some(status),
            });
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    }
}

/// Drive the device through supervised enrollment.
///
/// The steps map to the CLI's 5-step output:
///   1. Pair           — activate if needed, then surface the device name
///   2. Push           — cloud-config, then optional vendor MDM profile
///   3. Wi-Fi          — install the org's managed Wi-Fi profile
///   4. Verify         — poll GetCloudConfiguration for up to `timeout`
///   5. MDM enroll     — Ok when installed or URL-only, Warning when the
///      vendor profile is staged for Setup Assistant, Failed on push failure
#[allow(dead_code)]
pub async fn run(
    idev: &dyn Idevice,
    store: &OrgStore,
    udid: &str,
    org_id: Uuid,
    timeout: Duration,
) -> Result<EnrollmentResult, EnrollmentError> {
    run_with_opts(
        idev,
        store,
        udid,
        org_id,
        timeout,
        EnrollmentOpts::default(),
        &RunHooks::default(),
    )
    .await
}

/// [`run`] with live step reporting and a cooperative cancel.
///
/// The GUI calls this so its stepper follows the run and its Abort button
/// can stop it at a checkpoint. Cancelling returns `Ok` with `cancelled =
/// true` (not an error): the steps that did run have real statuses, and the
/// caller needs those to render what happened.
#[allow(clippy::too_many_arguments)]
pub async fn run_with_hooks(
    idev: &dyn Idevice,
    store: &OrgStore,
    udid: &str,
    org_id: Uuid,
    timeout: Duration,
    hooks: &RunHooks<'_>,
) -> Result<EnrollmentResult, EnrollmentError> {
    run_with_opts(
        idev,
        store,
        udid,
        org_id,
        timeout,
        EnrollmentOpts::default(),
        hooks,
    )
    .await
}

/// [`run_with_hooks`] with run-narrowing switches (`--mdm-only` /
/// `--no-verify`). The CLI validates the combination before calling;
/// the GUI passes the default.
#[allow(clippy::too_many_arguments)]
pub async fn run_with_opts(
    idev: &dyn Idevice,
    store: &OrgStore,
    udid: &str,
    org_id: Uuid,
    timeout: Duration,
    opts: EnrollmentOpts,
    hooks: &RunHooks<'_>,
) -> Result<EnrollmentResult, EnrollmentError> {
    let started = std::time::Instant::now();
    if !store.exists(org_id) {
        return Err(EnrollmentError::OrgNotFound(org_id));
    }
    // Any other load failure (corrupt JSON, schema, broken chain) keeps its
    // real error so the CLI can report and classify it.
    let org = store.get(org_id)?;
    let chain = org
        .supervision_chain
        .as_ref()
        .ok_or(EnrollmentError::ChainNotGenerated)?;
    // The cloud configuration embeds this certificate and escalation
    // signs with its key. An expired identity is unusable, so refuse
    // before touching the device instead of failing deep in Escalate.
    if chain.root_not_after <= chrono::Utc::now() {
        return Err(EnrollmentError::ChainExpired(
            chain.root_not_after.format("%Y-%m-%d").to_string(),
        ));
    }

    // Build everything the run needs before touching the device, so a
    // validation/build failure cannot leave a started hook open or activate
    // a device for a run that cannot complete.
    //
    // Step 2: build the cloud config. A vendor-signed MDM profile is
    // optional: without one, MDMServerURL lets Setup Assistant enroll
    // after setup. Synthesizing an APNs topic from the org UUID produces
    // a profile servers such as SimpleMDM reject.
    //
    // `--mdm-only` skips the cloud-config build and push entirely: the
    // device is presumed already supervised, so only the profile
    // installs (Wi-Fi + MDM, below) run. The step still reports its
    // start/finish so the GUI stepper and the JSON shape keep five steps.
    let mdm_profile = enrollment_profile(&org)?;
    let wifi_profile = store
        .load_wifi(org.id)?
        .map(|config| config.profile_bytes())
        .transpose()?;
    let cloud_dict = if opts.mdm_only {
        None
    } else {
        Some(
            CloudConfigPayload::new(&org)
                .with_skip_setup(org.skip_setup_panes.iter().map(String::as_str))
                .build()?,
        )
    };

    // The keybag holds the supervision private key used by privileged
    // profile installs. Build it once when either Wi-Fi or MDM needs it.
    let keybag_bytes = if mdm_profile.is_some() || wifi_profile.is_some() {
        let keybag_dir = tempfile::Builder::new()
            .prefix("configuratorlinux-keybag-")
            .tempdir()?;
        let keybag_path = keybag_dir.path().join("keybag.pem");
        keybag::create(
            &chain.intermediate_key_path,
            &chain.intermediate_path,
            &keybag_path,
        )?;
        Some(tokio::fs::read(&keybag_path).await?)
    } else {
        None
    };

    // Step 1: pair — gate on lockdown(udid) returning successfully.
    // The plan treats "already paired" as the expected state. We
    // resolve and read the device name for the progress log.
    hooks.started(0);
    // Reassigned after a supervision reboot; every later device call uses
    // the current handle.
    let mut lockdown = idev
        .lockdown(udid)
        .inspect_err(|_| hooks.finished(0, StepStatus::Failed))?;
    let device_name = match lockdown.get_value("DeviceName").await {
        Ok(plist::Value::String(s)) => s,
        _ => udid.to_string(),
    };

    // A factory-fresh device does not expose MCInstall until it has been
    // activated. The Python reference flow activates first; skipping this
    // made `enroll run` fail with StartService/InvalidService before any
    // cloud configuration or profile was written.
    lockdown
        .ensure_activated()
        .await
        .inspect_err(|_| hooks.finished(0, StepStatus::Failed))?;
    let pair = StepStatus::Ok;
    hooks.finished(0, pair);

    if hooks.cancelled() {
        return Ok(cancelled_result(
            started,
            udid,
            device_name,
            org.id,
            pair,
            StepStatus::Skipped,
            StepStatus::Skipped,
            StepStatus::Skipped,
            StepStatus::Skipped,
            opts,
        ));
    }

    hooks.started(1);
    // Start the MCInstall service via lockdown.
    let mut svc = lockdown
        .start_service(SERVICE_NAME)
        .await
        .inspect_err(|_| hooks.finished(1, StepStatus::Failed))?;
    // Set cloud configuration. If the device already has one, decide
    // whether it matches our desired config. A mismatch is fatal before
    // escalation/profile staging: another org's device must not receive
    // this org's enrollment profile.
    //
    // The device often tears the service socket down while applying
    // supervision (it reboots). That is not a failure: `Disconnected`
    // here means "apply started", so reconnect to a fresh session and
    // confirm the configuration before doing anything else.
    let mut push = StepStatus::Ok;
    if let Some(cloud_dict) = &cloud_dict {
        match set_or_match_cloud(&*svc, cloud_dict).await {
            Ok(()) => {}
            Err(EnrollmentError::Disconnected) => {
                eprintln!(
                    "cloud configuration applied but the device dropped the service; \
                     reconnecting to confirm"
                );
                let (fresh_lockdown, fresh_svc, observed) =
                    reconnect_after_cloud_config(idev, udid, cloud_dict, RECONNECT_TIMEOUT)
                        .await
                        .inspect_err(|_| hooks.finished(1, StepStatus::Failed))?;
                // Replace the dead stream before the session that owns it.
                svc = fresh_svc;
                lockdown = fresh_lockdown;
                if !observed {
                    // The device is back but has not surfaced the applied
                    // config yet. Verification below makes the final call.
                    push = StepStatus::Warning;
                }
            }
            Err(error) => {
                hooks.finished(1, StepStatus::Failed);
                return Err(error);
            }
        }
    } else {
        push = StepStatus::Skipped;
    }

    // The cloud write is the push step's primary work. Finish the step here,
    // before the Wi-Fi step starts, so its finish event precedes Wi-Fi's and
    // the stepper never shows two steps at once. The vendor-profile install
    // below re-reports the step if it changes the outcome. Under
    // `--mdm-only` the push already finished as `Skipped` above; the
    // profile install below re-reports it so a failed install still lands
    // as `Failed` on the push row.
    hooks.finished(1, push);

    // Hold the current session open for the rest of the run: the service
    // stream is registered with the runtime this handle owns, so dropping
    // it would strand Wi-Fi/MDM/verify.
    let _session = &lockdown;

    // The cloud write did happen, even if the operator aborts now, so the
    // real push status (already reported above) is not `Skipped`.
    if hooks.cancelled() {
        return Ok(cancelled_result(
            started,
            udid,
            device_name,
            org.id,
            pair,
            push,
            StepStatus::Skipped,
            StepStatus::Skipped,
            StepStatus::Skipped,
            opts,
        ));
    }

    // Install managed Wi-Fi after supervision and before the MDM profile.
    // Setup Assistant cannot reach SCEP/MDM without a working network.
    hooks.started(2);
    let mut wifi_error = None;
    let wifi = match wifi_profile {
        Some(bytes) => {
            let keybag = keybag_bytes.as_deref().expect("keybag built for Wi-Fi");
            match svc.install_profile_silent(keybag, &bytes).await {
                Ok(()) => StepStatus::Ok,
                Err(error) => {
                    wifi_error = Some(error.to_string());
                    StepStatus::Failed
                }
            }
        }
        None => StepStatus::Skipped,
    };
    hooks.finished(2, wifi);

    // Do not start the (irreversible) MDM profile install after an abort.
    // The Wi-Fi install that just finished is reported as it happened, and
    // push was already reported above.
    if hooks.cancelled() {
        return Ok(cancelled_result(
            started,
            udid,
            device_name,
            org.id,
            pair,
            push,
            wifi,
            StepStatus::Skipped,
            StepStatus::Skipped,
            opts,
        ));
    }

    // Install the vendor MDM profile silently. If SCEP/MDM is unreachable
    // before Setup Assistant, stage the same bytes for post-setup install.
    let mut mdm_staged = false;
    let install_res = if let Some(profile_bytes) = mdm_profile {
        let keybag = keybag_bytes.as_deref().expect("keybag built for MDM");
        match install_or_stage_profile(&*svc, keybag, &profile_bytes).await {
            Ok(staged) => {
                mdm_staged = staged;
                Ok(())
            }
            Err(e) => Err(e),
        }
    } else {
        Ok(())
    };
    push = match (push, install_res) {
        (StepStatus::Failed, _) => StepStatus::Failed,
        (_, Ok(())) => push,
        (_, Err(e)) => {
            eprintln!("install_profile_silent failed: {e}");
            StepStatus::Failed
        }
    };
    // The push step includes the vendor-profile install, so its final status
    // is only known here.
    hooks.finished(1, push);

    // Step 5 mirrors the push outcome. A staged profile is a warning:
    // supervision succeeded, but MDM enrollment waits for Setup Assistant
    // and connectivity. Hardcoding Ok hid both real failures and this deferral.
    let mdm_enroll = match (push, mdm_staged) {
        (StepStatus::Failed, _) => StepStatus::Failed,
        (_, true) => StepStatus::Warning,
        (_, false) => StepStatus::Ok,
    };

    if hooks.cancelled() {
        return Ok(cancelled_result(
            started,
            udid,
            device_name,
            org.id,
            pair,
            push,
            wifi,
            StepStatus::Skipped,
            mdm_enroll,
            opts,
        ));
    }

    // Step 4: verify the applied cloud configuration. Modern iOS can
    // leave lockdown's `IsSupervised` key absent while MCInstall reports
    // the applied config as supervised. `--no-verify` skips the poll:
    // the step still reports its start/finish (as `Skipped`) so the
    // stepper and JSON stay five-step.
    hooks.started(3);
    let verify = if opts.no_verify {
        StepStatus::Skipped
    } else {
        match verify::wait_for_supervised_config(&*svc, timeout, hooks.cancel)
            .await
            .inspect_err(|_| hooks.finished(3, StepStatus::Failed))?
        {
            true => StepStatus::Ok,
            false if hooks.cancelled() => StepStatus::Skipped,
            false => StepStatus::Failed,
        }
    };
    hooks.finished(3, verify);
    if hooks.cancelled() {
        return Ok(cancelled_result(
            started,
            udid,
            device_name,
            org.id,
            pair,
            push,
            wifi,
            verify,
            StepStatus::Skipped,
            opts,
        ));
    }
    hooks.started(4);
    hooks.finished(4, mdm_enroll);

    let elapsed_seconds = started.elapsed().as_secs_f64();

    let mut errors = Vec::new();
    if matches!(push, StepStatus::Failed) {
        errors.push("push: cloud-config / MDM install failed".into());
    }
    if let Some(error) = wifi_error {
        errors.push(format!("wifi: managed Wi-Fi install failed: {error}"));
    }
    if matches!(verify, StepStatus::Warning | StepStatus::Failed) {
        errors.push("verify: device did not flip IsSupervised=true within timeout".into());
    }

    Ok(EnrollmentResult {
        udid: udid.to_string(),
        device_name,
        org_id: org.id.hyphenated().to_string(),
        pair,
        push,
        wifi,
        verify,
        mdm_enroll,
        elapsed_seconds,
        errors,
        cancelled: false,
        mdm_only: opts.mdm_only,
        no_verify: opts.no_verify,
        finished_at: chrono::Utc::now(),
    })
}

/// The result of a run stopped at a checkpoint: what finished is reported,
/// everything not started is `Skipped`, and `cancelled` says why.
#[allow(clippy::too_many_arguments)]
fn cancelled_result(
    started: std::time::Instant,
    udid: &str,
    device_name: String,
    org_id: Uuid,
    pair: StepStatus,
    push: StepStatus,
    wifi: StepStatus,
    verify: StepStatus,
    mdm_enroll: StepStatus,
    opts: EnrollmentOpts,
) -> EnrollmentResult {
    EnrollmentResult {
        udid: udid.to_string(),
        device_name,
        org_id: org_id.hyphenated().to_string(),
        pair,
        push,
        wifi,
        verify,
        mdm_enroll,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        errors: vec!["cancelled — stopped at the next checkpoint".into()],
        cancelled: true,
        mdm_only: opts.mdm_only,
        no_verify: opts.no_verify,
        finished_at: chrono::Utc::now(),
    }
}

/// The only profile enrollment may install is one supplied by the MDM
/// vendor. Its APNs topic and SCEP challenge are server-issued; a profile
/// synthesized from `mdm_url` cannot carry them.
fn enrollment_profile(org: &Org) -> Result<Option<Vec<u8>>, EnrollmentError> {
    org.mdm_profile_bytes()
        .map_err(|e| EnrollmentError::Other(format!("stored MDM profile: {e}")))
}

/// Try immediate privileged installation. If the device cannot reach
/// SCEP/MDM yet (common before Setup Assistant has WiFi), store the exact
/// vendor profile for post-setup installation instead of failing an
/// otherwise successful supervision.
async fn install_or_stage_profile(
    svc: &dyn MobileConfigServiceLike,
    keybag_bytes: &[u8],
    profile_bytes: &[u8],
) -> Result<bool, MobileConfigError> {
    match svc
        .install_profile_silent(keybag_bytes, profile_bytes)
        .await
    {
        Ok(()) => Ok(false),
        Err(install_error @ MobileConfigError::NeedsConnectivity(_))
        | Err(install_error @ MobileConfigError::NeedsSetupAssistant(_)) => {
            eprintln!(
                "install_profile_silent failed: {install_error}; storing for Setup Assistant"
            );
            if let Err(stage_error) = svc
                .store_profile(profile_bytes, "PostSetupInstallation")
                .await
            {
                return Err(MobileConfigError::ProfileError(format!(
                    "install failed: {install_error}; post-setup storage failed: {stage_error}"
                )));
            }
            Ok(true)
        }
        Err(other) => Err(other),
    }
}

/// How long a device may take to come back after applying supervision.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(45);
/// Cadence of the reconnect probes.
const RECONNECT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Set the device's cloud configuration. If it's already present
/// (typical on a re-enroll), compare with our desired config and
/// succeed silently on match, or fail with `CloudConfigMismatch`.
async fn set_or_match_cloud(
    svc: &dyn MobileConfigServiceLike,
    desired: &plist::Dictionary,
) -> Result<(), EnrollmentError> {
    match svc.set_cloud_configuration(desired.clone()).await {
        Ok(()) => Ok(()),
        Err(MobileConfigError::AlreadyPresent) => {
            let existing = svc.get_cloud_configuration().await?;
            match existing {
                Some(existing) if cloud_config_matches(&existing, desired) => Ok(()),
                Some(existing) => Err(cloud_config_mismatch_error(&existing, desired)),
                // No config returned despite AlreadyPresent: actually
                // do the promised one retry. If the device still refuses
                // the write and still won't show us what it has, the push
                // must not be reported as a success.
                None => match svc.set_cloud_configuration(desired.clone()).await {
                    Ok(()) => Ok(()),
                    Err(MobileConfigError::AlreadyPresent) => {
                        Err(EnrollmentError::CloudConfigMismatch(
                            "the device reports an existing cloud configuration but will \
                             not display it; re-supervise the device"
                                .into(),
                        ))
                    }
                    Err(e) => Err(e.into()),
                },
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// Wait for a device that dropped the MCInstall service while applying the
/// cloud configuration, then confirm it holds our config.
///
/// Returns the fresh lockdown handle and service to use for every later
/// step, plus whether the configuration was already observable (false means
/// the device is back but has not surfaced it yet; verification decides).
/// Every probe opens a new lockdown + MCInstall session — the old stream is
/// dead once the device reboots.
async fn reconnect_after_cloud_config(
    idev: &dyn Idevice,
    udid: &str,
    desired: &plist::Dictionary,
    timeout: Duration,
) -> Result<(LockdownHandle, Box<dyn MobileConfigServiceLike>, bool), EnrollmentError> {
    let deadline = Instant::now() + timeout;
    let mut last_error: Option<String> = None;
    let mut live: Option<(LockdownHandle, Box<dyn MobileConfigServiceLike>)> = None;
    loop {
        match idev.lockdown(udid) {
            Ok(lockdown) => match lockdown.start_service(SERVICE_NAME).await {
                Ok(svc) => match svc.get_cloud_configuration().await {
                    Ok(Some(existing)) if cloud_config_matches(&existing, desired) => {
                        return Ok((lockdown, svc, true));
                    }
                    Ok(Some(existing)) => {
                        return Err(cloud_config_mismatch_error(&existing, desired));
                    }
                    Ok(None) => {
                        live = Some((lockdown, svc));
                    }
                    Err(error) => {
                        last_error = Some(error.to_string());
                        live.take();
                    }
                },
                Err(error) => {
                    last_error = Some(error.to_string());
                    live.take();
                }
            },
            Err(error) => {
                last_error = Some(error.to_string());
                live.take();
            }
        }
        if Instant::now() >= deadline {
            if let Some((lockdown, svc)) = live {
                return Ok((lockdown, svc, false));
            }
            let detail = last_error
                .map(|error| format!("; last error: {error}"))
                .unwrap_or_default();
            return Err(EnrollmentError::Other(format!(
                "the device applied the cloud configuration but did not come back within \
                 {}s{detail}; reconnect it and check `enroll status`",
                timeout.as_secs()
            )));
        }
        tokio::time::sleep(RECONNECT_POLL_INTERVAL).await;
    }
}

/// Build the operator-facing mismatch error. A rotated supervisor
/// certificate is actionable ("re-supervise this device"); a different org
/// is a warning to stop before overwriting someone else's supervision.
fn cloud_config_mismatch_error(
    existing: &plist::Dictionary,
    desired: &plist::Dictionary,
) -> EnrollmentError {
    let reason = if supervisor_identity_differs(existing, desired) {
        "the supervision identity changed (the supervisor certificate was rotated); \
         this device must be re-supervised — run `enroll re-enroll --yes` for it, \
         then enroll it again"
    } else {
        "device already supervised by a different org"
    };
    EnrollmentError::CloudConfigMismatch(reason.to_string())
}

fn supervisor_identity_differs(existing: &plist::Dictionary, desired: &plist::Dictionary) -> bool {
    // A cert difference is a rotation only inside the same org; another
    // org's device must not be told to factory-erase itself.
    let same_org = matches!(
        (
            existing.get("OrganizationMagic"),
            desired.get("OrganizationMagic"),
        ),
        (Some(a), Some(b)) if a == b
    ) && existing.get("OrganizationName") == desired.get("OrganizationName");
    same_org
        && matches!(
            (
                existing.get("SupervisorHostCertificates"),
                desired.get("SupervisorHostCertificates"),
            ),
            (Some(existing_certs), Some(desired_certs)) if existing_certs != desired_certs
        )
}

/// A boolean's effective value: an absent key means `false` (the device
/// omits false flags), while a present non-boolean is a real difference.
fn boolean_or_false(dict: &plist::Dictionary, key: &str) -> Option<bool> {
    match dict.get(key) {
        Some(plist::Value::Boolean(value)) => Some(*value),
        None => Some(false),
        Some(_) => None,
    }
}

/// Compare two cloud config dicts on the keys that distinguish "our
/// org's supervision record" from another one. Mirrors the
/// `_cloud_config_matches` helper in the Python sibling.
fn cloud_config_matches(existing: &plist::Dictionary, desired: &plist::Dictionary) -> bool {
    for &key in &[
        "OrganizationMagic",
        "OrganizationName",
        "MDMServerURL",
        "ConfigurationSource",
    ] {
        if existing.get(key) != desired.get(key) {
            return false;
        }
    }

    // Any boolean the device omits is `false`, so a desired `false` that
    // is absent from its report is not a difference (the sibling's
    // `boolean_keys_with_false_default` rule).
    for &key in &[
        "AllowPairing",
        "CloudConfigurationUIComplete",
        "ConfigurationWasApplied",
        "IsMandatory",
        "IsMultiUser",
        "IsSupervised",
        "PostSetupProfileWasInstalled",
        "IsMDMUnremovable",
    ] {
        if boolean_or_false(existing, key) != boolean_or_false(desired, key) {
            return false;
        }
    }

    // The supervisor certificate is only comparable when the device echoes
    // it. Treating a rotated identity as a match would skip installing the
    // new root and fail later in `Escalate`.
    if let (Some(existing_certs), Some(desired_certs)) = (
        existing.get("SupervisorHostCertificates"),
        desired.get("SupervisorHostCertificates"),
    ) {
        if existing_certs != desired_certs {
            return false;
        }
    }

    // SkipSetup is a set: order does not matter and absence means empty.
    let skip = |dict: &plist::Dictionary| -> std::collections::BTreeSet<String> {
        dict.get("SkipSetup")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_string().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    skip(existing) == skip(desired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::idevice_trait::{AsyncLockdown, UsbmuxdClient, UsbmuxdDeviceRecord};
    use crate::device::mobile_config::MockMobileConfigService;
    use crate::keychain::{generate_chain, KeyType, KeychainOpts};
    use crate::org::{OrgPatch, SupervisionChain};
    use base64::Engine as _;
    use chrono::{TimeZone, Utc};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use url::Url;

    fn seed_org(tmp: &tempfile::TempDir) -> crate::org::Org {
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let sup = store.supervision_dir_for(org.id);
        // The enrollment orchestrator hands the intermediate
        // key/cert to `MobileConfigService.escalate`, which signs
        // the device's challenge with `p256::SecretKey` — i.e. the
        // CMS envelope path today only handles ECDSA P-256. The
        // CLI default for `enroll init` is RSA-2048 (matches
        // Apple Configurator 2), but the signing path needs a
        // follow-up to support RSA; this test fixture pins ECDSA
        // so the orchestration end-to-end test stays meaningful.
        let artifacts = generate_chain(
            &sup,
            KeychainOpts {
                org_name: "Acme".into(),
                org_id: org.id,
                key_type: KeyType::EcdsaP256,
                ..Default::default()
            },
        )
        .unwrap();
        let chain = SupervisionChain::from(artifacts);
        store
            .update(
                org.id,
                OrgPatch {
                    supervision_chain: Some(Some(chain)),
                    skip_setup_panes: Some(vec!["appleid".into()]),
                    ..Default::default()
                },
            )
            .unwrap();
        store.get(org.id).unwrap()
    }

    #[tokio::test]
    async fn cloud_config_matches_compares_organization_magic_and_name() {
        let mut a = plist::Dictionary::new();
        a.insert(
            "OrganizationMagic".into(),
            plist::Value::String("7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f".into()),
        );
        a.insert(
            "OrganizationName".into(),
            plist::Value::String("Acme".into()),
        );
        a.insert("IsSupervised".into(), plist::Value::Boolean(true));
        a.insert("SkipSetup".into(), plist::Value::Array(vec![]));
        let mut b = a.clone();
        assert!(cloud_config_matches(&a, &b));
        b.insert(
            "OrganizationName".into(),
            plist::Value::String("Other".into()),
        );
        assert!(!cloud_config_matches(&a, &b));
        b = a.clone();
        b.insert(
            "MDMServerURL".into(),
            plist::Value::String("https://other.example/mdm".into()),
        );
        assert!(!cloud_config_matches(&a, &b));
        b = a.clone();
        b.insert("IsMDMUnremovable".into(), plist::Value::Boolean(false));
        assert!(
            cloud_config_matches(&a, &b),
            "an absent false-default flag must match an explicit false"
        );
        b.insert("IsMDMUnremovable".into(), plist::Value::Boolean(true));
        assert!(!cloud_config_matches(&a, &b));
    }

    #[tokio::test]
    async fn cloud_config_matches_compares_skips_setup_order_independent() {
        let mut a = plist::Dictionary::new();
        a.insert("OrganizationMagic".into(), plist::Value::String("x".into()));
        a.insert(
            "SkipSetup".into(),
            plist::Value::Array(vec![
                plist::Value::String("AppleID".into()),
                plist::Value::String("TOS".into()),
            ]),
        );
        let mut b = a.clone();
        b.insert(
            "SkipSetup".into(),
            plist::Value::Array(vec![
                plist::Value::String("TOS".into()),
                plist::Value::String("AppleID".into()),
            ]),
        );
        assert!(cloud_config_matches(&a, &b));
    }

    #[tokio::test]
    async fn run_returns_chained_error_when_org_has_no_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        // No chain → expect ChainNotGenerated
        let mock = crate::device::idevice_trait::MockIdevice::default();
        let res = run(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(res, Err(EnrollmentError::ChainNotGenerated)));
    }

    #[tokio::test]
    async fn a_corrupt_org_is_reported_as_a_state_error_not_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        std::fs::write(
            store.orgs_dir().join(format!("{}.json", org.id)),
            b"{ broken",
        )
        .unwrap();
        let mock = crate::device::idevice_trait::MockIdevice::default();
        let res = run(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_secs(1),
        )
        .await;
        assert!(
            matches!(res, Err(EnrollmentError::OrgState(_))),
            "got {res:?}"
        );
    }

    #[test]
    fn only_a_deferred_mdm_install_may_warn_without_failing_enrollment() {
        let result = EnrollmentResult {
            udid: "u".into(),
            device_name: "d".into(),
            org_id: uuid::Uuid::new_v4().hyphenated().to_string(),
            pair: StepStatus::Ok,
            push: StepStatus::Ok,
            wifi: StepStatus::Skipped,
            verify: StepStatus::Ok,
            mdm_enroll: StepStatus::Warning,
            elapsed_seconds: 0.0,
            errors: Vec::new(),
            cancelled: false,
            mdm_only: false,
            no_verify: false,
            finished_at: chrono::Utc::now(),
        };
        assert!(result.is_success());

        let failed_verify = EnrollmentResult {
            verify: StepStatus::Failed,
            ..result
        };
        assert!(!failed_verify.is_success());
    }

    #[test]
    fn enrollment_without_a_vendor_profile_does_not_synthesize_one() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        assert!(enrollment_profile(&org).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_failed_immediate_install_stages_the_vendor_profile_for_setup() {
        let svc = crate::device::mobile_config::MockMobileConfigService::new().with_script(|s| {
            s.install_needs_connectivity = true;
        });

        assert!(install_or_stage_profile(&svc, b"keybag", b"vendor-profile")
            .await
            .unwrap());
        assert_eq!(svc.store_calls(), 1);
        assert_eq!(
            svc.stored_profiles(),
            vec![(
                b"vendor-profile".to_vec(),
                "PostSetupInstallation".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn a_non_network_install_failure_is_not_reported_as_staged() {
        let svc = crate::device::mobile_config::MockMobileConfigService::new().with_script(|s| {
            s.install_fail = true;
        });

        assert!(install_or_stage_profile(&svc, b"keybag", b"vendor-profile")
            .await
            .is_err());
        assert_eq!(svc.store_calls(), 0);
    }

    #[tokio::test]
    async fn run_activates_an_unactivated_device_before_opening_mcinstall() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "DeviceName".into()),
            plist::Value::String("Acme-iPad-07".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Unactivated".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            plist::Value::Boolean(true),
        );

        run(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
        )
        .await
        .expect("a fresh device must be activated before enrollment");

        let calls = mock.state().lock().unwrap().lockdown_calls.clone();
        let activation = calls
            .iter()
            .position(|c| c == "ensure_activated")
            .expect("enrollment must activate a fresh device");
        let mcinstall = calls
            .iter()
            .position(|c| c == "start_service:com.apple.mobile.MCInstall")
            .expect("enrollment must open MCInstall after activation");
        assert!(
            activation < mcinstall,
            "activation must precede MCInstall, saw: {calls:?}"
        );
    }

    #[tokio::test]
    async fn run_with_chain_drives_full_path() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        // Seed the mock's responses so the orchestrator's probe loop
        // (inside wait_for_supervised) sees IsSupervised=true on the
        // first poll, and DeviceName on the pair step. Note that
        // MockIdevice::lockdown also needs the UDID to be in
        // pairable_udids (default includes "00008110-001234ABCD").
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "DeviceName".into()),
            plist::Value::String("Acme-iPad-07".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            plist::Value::Boolean(true),
        );

        let res = run(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
        )
        .await
        .expect("run should succeed");

        // Pair/Verify should be Ok; Push records the calls we made.
        assert_eq!(res.pair, StepStatus::Ok);
        assert_eq!(res.verify, StepStatus::Ok);
        // The Org ID is generated by OrgStore::create — assert it
        // round-trips through the EnrollmentResult exactly.
        assert_eq!(res.org_id, org.id.hyphenated().to_string());
        // Touch Utc so the test compiles even if we re-touch this file.
        let _ = Utc.with_ymd_and_hms(2026, 10, 14, 11, 1, 30).unwrap();
    }

    /// `--mdm-only` skips the cloud-config push (step 2 reports
    /// `Skipped`) while the profile installs and verify still run; the
    /// narrowed run still succeeds. Seeded like
    /// `run_with_chain_drives_full_path`: no vendor profile, so the run
    /// is pair → (push skipped) → wifi skipped → verify → mdm ok.
    #[tokio::test]
    async fn mdm_only_skips_the_cloud_push_and_still_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            plist::Value::Boolean(true),
        );
        // Verify polls GetCloudConfiguration on the MCInstall service;
        // seed the shared script with a supervised config so the poll
        // sees the flip even though --mdm-only never pushed one.
        {
            let mut config = plist::Dictionary::new();
            config.insert("IsSupervised".into(), plist::Value::Boolean(true));
            mock.mc_script.lock().unwrap().get_cloud_response = Some(config);
        }

        let res = run_with_opts(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
            EnrollmentOpts {
                mdm_only: true,
                no_verify: false,
            },
            &RunHooks::default(),
        )
        .await
        .expect("mdm-only run should succeed");

        assert_eq!(res.push, StepStatus::Skipped, "the push must be skipped");
        assert_eq!(res.verify, StepStatus::Ok, "verify must still run");
        assert!(res.mdm_only && !res.no_verify);
        assert!(
            res.is_success(),
            "the narrowed run must still succeed: {res:?}"
        );
    }

    /// `--no-verify` skips the supervision poll (`verify` reports
    /// `Skipped`) and the run still succeeds. No `IsSupervised` seed:
    /// with the poll skipped there is nothing to answer.
    #[tokio::test]
    async fn no_verify_skips_the_poll_and_still_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );

        let res = run_with_opts(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
            EnrollmentOpts {
                mdm_only: false,
                no_verify: true,
            },
            &RunHooks::default(),
        )
        .await
        .expect("no-verify run should succeed");

        assert_eq!(res.push, StepStatus::Ok, "the push must still run");
        assert_eq!(res.verify, StepStatus::Skipped, "verify must be skipped");
        assert!(res.no_verify && !res.mdm_only);
        assert!(
            res.is_success(),
            "the narrowed run must still succeed: {res:?}"
        );
    }

    /// The counterpart: without `--no-verify`, a device that never flips
    /// `IsSupervised` fails the run (the poll the flag skips is the only
    /// thing standing between "run succeeded unverified" and a lie).
    #[tokio::test]
    async fn verify_failure_still_fails_the_run_without_no_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );
        // Seed an unsupervised cloud config; the mock keeps the seed
        // across the push (see `MockScript`), so the poll never flips.

        {
            let mut config = plist::Dictionary::new();
            config.insert("IsSupervised".into(), plist::Value::Boolean(false));
            mock.mc_script.lock().unwrap().get_cloud_response = Some(config);
        }

        let res = run(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(200),
        )
        .await
        .expect("run completes (with a failed verify)");

        assert_eq!(res.verify, StepStatus::Failed);
        assert!(
            !res.is_success(),
            "an unverified flip must not succeed: {res:?}"
        );
    }

    /// The GUI's stepper is driven by these events; without them it can only
    /// guess (and used to pin step 1 "ready to run" for the whole run).
    #[tokio::test]
    async fn run_with_hooks_reports_every_step_start_and_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "DeviceName".into()),
            plist::Value::String("Acme-iPad-07".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            plist::Value::Boolean(true),
        );

        let updates = std::sync::Mutex::new(Vec::new());
        let on_step = |update: StepUpdate| updates.lock().unwrap().push(update);
        let hooks = RunHooks {
            cancel: None,
            on_step: Some(&on_step),
        };
        let result = run_with_hooks(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
            &hooks,
        )
        .await
        .expect("run should succeed");

        assert!(!result.cancelled);
        assert!(
            result.finished_at <= Utc::now(),
            "the completion timestamp must be a real clock reading"
        );
        let events = updates.into_inner().unwrap();
        let started: Vec<usize> = events
            .iter()
            .filter(|u| u.status.is_none())
            .map(|u| u.step)
            .collect();
        assert_eq!(
            started,
            vec![0, 1, 2, 3, 4],
            "every step must announce its start, in order"
        );
        for step in 0..5 {
            assert!(
                events.iter().any(|u| u.step == step && u.status.is_some()),
                "step {step} never reported a finished status"
            );
        }
    }

    /// Steps must not interleave: every step's finish precedes the next
    /// step's start. The push step is re-reported after the vendor-profile
    /// install, so only its *first* finish is the boundary.
    #[tokio::test]
    async fn step_events_finish_before_the_next_step_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "DeviceName".into()),
            plist::Value::String("Acme-iPad-07".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "IsSupervised".into()),
            plist::Value::Boolean(true),
        );

        let updates = std::sync::Mutex::new(Vec::new());
        let on_step = |update: StepUpdate| updates.lock().unwrap().push(update);
        let hooks = RunHooks {
            cancel: None,
            on_step: Some(&on_step),
        };
        let result = run_with_hooks(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
            &hooks,
        )
        .await
        .expect("run should succeed");
        assert!(result.is_success());

        let events = updates.into_inner().unwrap();
        for step in 0..4 {
            let finish = events
                .iter()
                .position(|u| u.step == step && u.status.is_some())
                .unwrap_or_else(|| panic!("step {step} never reported a finish: {events:?}"));
            let next_start = events
                .iter()
                .position(|u| u.step == step + 1 && u.status.is_none())
                .unwrap_or_else(|| panic!("step {} never reported a start: {events:?}", step + 1));
            assert!(
                finish < next_start,
                "step {step} finished after step {} started: {events:?}",
                step + 1
            );
        }
    }

    /// Abort must actually stop the orchestrator, and say so in the result —
    /// it used to be a UI-only flag while the run kept enrolling devices.
    #[tokio::test]
    async fn a_cancel_flag_stops_before_the_next_step_and_marks_the_result() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "DeviceName".into()),
            plist::Value::String("Acme-iPad-07".into()),
        );
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );

        // Set before the run so it halts at the first checkpoint (after pair,
        // before MCInstall is opened).
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let hooks = RunHooks {
            cancel: Some(&cancel),
            on_step: None,
        };
        let result = run_with_hooks(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
            &hooks,
        )
        .await
        .expect("a cancelled run is a result, not an error");

        assert!(result.cancelled, "the result must say it was stopped");
        assert_eq!(result.pair, StepStatus::Ok);
        assert_eq!(result.push, StepStatus::Skipped);
        assert_eq!(result.verify, StepStatus::Skipped);
        assert!(
            result.errors.iter().any(|e| e.contains("cancelled")),
            "the reason must be in the result: {:?}",
            result.errors
        );
        let calls = mock.state().lock().unwrap().lockdown_calls.clone();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("start_service:com.apple.mobile.MCInstall")),
            "a cancelled run must not touch MCInstall after the checkpoint: {calls:?}"
        );
    }

    // ── cloud-config comparison ────────────────────────────────────

    #[test]
    fn absent_false_booleans_are_not_a_mismatch() {
        let mut existing = plist::Dictionary::new();
        existing.insert("OrganizationMagic".into(), plist::Value::String("x".into()));
        existing.insert("IsSupervised".into(), plist::Value::Boolean(true));

        let mut desired = existing.clone();
        // The desired payload always carries the false flags; the device
        // may omit them from GetCloudConfiguration.
        desired.insert("IsMultiUser".into(), plist::Value::Boolean(false));
        desired.insert("IsMDMUnremovable".into(), plist::Value::Boolean(false));
        assert!(
            cloud_config_matches(&existing, &desired),
            "an absent false flag must match an explicit false"
        );

        // The same omission for a desired true is a real difference.
        let mut desired_true = desired.clone();
        desired_true.insert("IsMultiUser".into(), plist::Value::Boolean(true));
        assert!(!cloud_config_matches(&existing, &desired_true));
    }

    #[test]
    fn a_rotated_supervisor_certificate_is_a_rotation_aware_mismatch() {
        let mut existing = plist::Dictionary::new();
        existing.insert("OrganizationMagic".into(), plist::Value::String("x".into()));
        existing.insert("IsSupervised".into(), plist::Value::Boolean(true));
        existing.insert(
            "SupervisorHostCertificates".into(),
            plist::Value::Array(vec![plist::Value::Data(vec![0x30, 0x01])]),
        );

        let mut desired = existing.clone();
        desired.insert(
            "SupervisorHostCertificates".into(),
            plist::Value::Array(vec![plist::Value::Data(vec![0x30, 0x02])]),
        );

        assert!(!cloud_config_matches(&existing, &desired));
        let message = cloud_config_mismatch_error(&existing, &desired).to_string();
        assert!(message.contains("identity changed"), "{message}");
        assert!(message.contains("re-supervised"), "{message}");

        // Different certs under another org are NOT a rotation: the operator
        // must not be told to factory-erase someone else's device.
        let mut other_org = desired.clone();
        other_org.insert(
            "OrganizationMagic".into(),
            plist::Value::String("y".into()),
        );
        let message = cloud_config_mismatch_error(&existing, &other_org).to_string();
        assert!(message.contains("different org"), "{message}");
        assert!(!message.contains("re-supervised"), "{message}");

        // Same certificate still matches.
        assert!(cloud_config_matches(&existing, &existing));
    }

    #[test]
    fn configuration_source_is_part_of_the_match() {
        let mut existing = plist::Dictionary::new();
        existing.insert("OrganizationMagic".into(), plist::Value::String("x".into()));
        existing.insert("IsSupervised".into(), plist::Value::Boolean(true));
        existing.insert(
            "ConfigurationSource".into(),
            plist::Value::Integer(1.into()),
        );
        let mut desired = existing.clone();
        desired.insert(
            "ConfigurationSource".into(),
            plist::Value::Integer(2.into()),
        );
        assert!(!cloud_config_matches(&existing, &desired));
    }

    // ── is_success ─────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn result_with(
        pair: StepStatus,
        push: StepStatus,
        wifi: StepStatus,
        verify: StepStatus,
        mdm_enroll: StepStatus,
        cancelled: bool,
    ) -> EnrollmentResult {
        EnrollmentResult {
            udid: "u".into(),
            device_name: "d".into(),
            org_id: uuid::Uuid::new_v4().hyphenated().to_string(),
            pair,
            push,
            wifi,
            verify,
            mdm_enroll,
            elapsed_seconds: 0.0,
            errors: Vec::new(),
            cancelled,
            mdm_only: false,
            no_verify: false,
            finished_at: Utc::now(),
        }
    }

    #[test]
    fn a_cancelled_run_is_not_a_success_even_when_its_steps_were_ok() {
        let cancelled = result_with(
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::Skipped,
            StepStatus::Skipped,
            StepStatus::Skipped,
            true,
        );
        assert!(!cancelled.is_success());
    }

    #[test]
    fn skipped_push_or_verify_fails_but_an_unconfigured_wifi_is_fine() {
        assert!(result_with(
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::Skipped,
            StepStatus::Ok,
            StepStatus::Ok,
            false,
        )
        .is_success());
        assert!(!result_with(
            StepStatus::Ok,
            StepStatus::Skipped,
            StepStatus::Skipped,
            StepStatus::Ok,
            StepStatus::Skipped,
            false,
        )
        .is_success());
        assert!(!result_with(
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::Skipped,
            StepStatus::Skipped,
            StepStatus::Ok,
            false,
        )
        .is_success());
        assert!(!result_with(
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::Failed,
            false,
        )
        .is_success());
    }

    // ── supervision reboot (disconnect after apply) ───────────────

    /// A device whose MCInstall service is scripted by a shared mock and
    /// which can be "reconnected" any number of times. `MockIdevice`
    /// discards the service it hands out, so it cannot express the
    /// reboot-after-apply path.
    struct ReconnectingDevice {
        svc: MockMobileConfigService,
        lockdowns: Arc<AtomicUsize>,
    }

    impl UsbmuxdClient for ReconnectingDevice {
        fn list_devices(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
            Ok(Vec::new())
        }
    }

    impl Idevice for ReconnectingDevice {
        fn usbmuxd(&self) -> &dyn UsbmuxdClient {
            self
        }

        fn lockdown(&self, _udid: &str) -> Result<LockdownHandle, DeviceError> {
            self.lockdowns.fetch_add(1, Ordering::SeqCst);
            Ok(LockdownHandle::new(Arc::new(ReconnectingLockdown {
                svc: self.svc.clone(),
            })))
        }

        fn lockdown_values(
            &self,
            _udid: &str,
            _keys: &[&str],
        ) -> Result<HashMap<String, plist::Value>, DeviceError> {
            Ok(HashMap::new())
        }
    }

    struct ReconnectingLockdown {
        svc: MockMobileConfigService,
    }

    #[async_trait::async_trait]
    impl AsyncLockdown for ReconnectingLockdown {
        async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError> {
            if key == "DeviceName" {
                Ok(plist::Value::String("Reconnect-iPad".into()))
            } else {
                Err(DeviceError::Lockdown(format!(
                    "no canned response for {key}"
                )))
            }
        }

        async fn start_service(
            &self,
            _name: &str,
        ) -> Result<Box<dyn MobileConfigServiceLike>, DeviceError> {
            Ok(Box::new(self.svc.clone()))
        }

        async fn syslog_next_line(&self) -> Result<Option<String>, DeviceError> {
            // The enrollment reconnect tests never tail syslog; the
            // empty relay reads as EOF.
            Ok(None)
        }

        async fn afc_list(
            &self,
            _path: &str,
        ) -> Result<Vec<crate::device::afc::AfcEntry>, DeviceError> {
            // The enrollment tests never browse AFC.
            Ok(Vec::new())
        }

        async fn enter_recovery(&self) -> Result<(), DeviceError> {
            // The enrollment tests never enter recovery.
            Ok(())
        }

        async fn ensure_activated(&self) -> Result<bool, DeviceError> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn a_disconnect_while_applying_cloud_config_reconnects_and_continues() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());
        let svc = MockMobileConfigService::new().with_script(|script| {
            script.set_cloud_disconnect = true;
        });
        let device = ReconnectingDevice {
            svc: svc.clone(),
            lockdowns: Arc::new(AtomicUsize::new(0)),
        };

        let result = run(
            &device,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
        )
        .await
        .expect("a supervision reboot must not fail the run");

        assert_eq!(svc.set_cloud_calls(), 1);
        assert!(
            device.lockdowns.load(Ordering::SeqCst) >= 2,
            "the run must open a fresh lockdown session after the disconnect"
        );
        assert_eq!(result.push, StepStatus::Ok);
        assert_eq!(result.verify, StepStatus::Ok);
        assert!(!result.cancelled);
        assert!(result.is_success());
    }

    /// A device *rejection* of the cloud-config write is not a supervision
    /// reboot. Only a socket teardown may take the reconnect path; a
    /// `Status=Error` (surfaced as `Protocol`) must fail the run immediately,
    /// before any Wi-Fi/MDM profile install.
    #[tokio::test]
    async fn a_cloud_config_rejection_fails_without_a_reconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let mut org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());
        // An MDM profile makes a started silent install observable, so "no
        // install was attempted" is a real assertion rather than a vacuous
        // one.
        org.mdm_profile_base64 =
            Some(base64::engine::general_purpose::STANDARD.encode(b"vendor-profile"));
        org.save(&store.orgs_dir().join(format!("{}.json", org.id)))
            .unwrap();

        let svc = MockMobileConfigService::new().with_script(|script| {
            script.set_cloud_protocol_error = true;
        });
        let device = ReconnectingDevice {
            svc: svc.clone(),
            lockdowns: Arc::new(AtomicUsize::new(0)),
        };

        let error = run(
            &device,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
        )
        .await
        .expect_err("a device rejection is a hard failure");

        assert!(
            matches!(
                &error,
                EnrollmentError::MobileConfig(MobileConfigError::Protocol(_))
            ),
            "a rejection must stay a hard error, got {error:?}"
        );
        assert_eq!(
            device.lockdowns.load(Ordering::SeqCst),
            1,
            "a rejection must not open a second lockdown session"
        );
        assert_eq!(svc.set_cloud_calls(), 1);
        assert_eq!(
            svc.install_silent_calls(),
            0,
            "a rejected cloud config must not start the Wi-Fi/MDM profile installs"
        );
        assert_eq!(svc.store_calls(), 0);
    }

    /// Abort after the Wi-Fi step must not start the MDM profile install.
    /// `install_fail` makes a started install observable as `push=Failed`.
    #[tokio::test]
    async fn abort_before_the_mdm_install_skips_it_and_reports_the_real_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let mut org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());
        org.mdm_profile_base64 =
            Some(base64::engine::general_purpose::STANDARD.encode(b"vendor-profile"));
        org.save(&store.orgs_dir().join(format!("{}.json", org.id)))
            .unwrap();

        let svc = MockMobileConfigService::new().with_script(|script| {
            script.install_fail = true;
        });
        let device = ReconnectingDevice {
            svc: svc.clone(),
            lockdowns: Arc::new(AtomicUsize::new(0)),
        };

        let cancel = AtomicBool::new(false);
        let on_step = |update: StepUpdate| {
            if update.step == 2 && update.status.is_none() {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let hooks = RunHooks {
            cancel: Some(&cancel),
            on_step: Some(&on_step),
        };
        let result = run_with_hooks(
            &device,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
            &hooks,
        )
        .await
        .expect("a cancelled run is a result, not an error");

        assert!(result.cancelled);
        assert_eq!(
            result.push,
            StepStatus::Ok,
            "the cloud write happened before the abort"
        );
        assert_eq!(result.wifi, StepStatus::Skipped);
        assert_eq!(result.mdm_enroll, StepStatus::Skipped);
        assert!(!result.is_success(), "an aborted run is never a success");
    }

    /// The push step is finished once after the cloud write and re-reported
    /// after the vendor-profile install. A failed install must reach the UI
    /// as a second `finished(1, Failed)` after Wi-Fi, not leave the live
    /// stepper claiming the push succeeded.
    #[tokio::test]
    async fn a_failed_vendor_install_re_reports_the_push_step_as_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());
        org.mdm_profile_base64 =
            Some(base64::engine::general_purpose::STANDARD.encode(b"vendor-profile"));
        org.save(&store.orgs_dir().join(format!("{}.json", org.id)))
            .unwrap();

        let svc = MockMobileConfigService::new().with_script(|script| {
            script.install_fail = true;
        });
        let device = ReconnectingDevice {
            svc: svc.clone(),
            lockdowns: Arc::new(AtomicUsize::new(0)),
        };

        let updates = std::sync::Mutex::new(Vec::new());
        let on_step = |update: StepUpdate| updates.lock().unwrap().push(update);
        let hooks = RunHooks {
            cancel: None,
            on_step: Some(&on_step),
        };
        let result = run_with_hooks(
            &device,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(500),
            &hooks,
        )
        .await
        .expect("a failed install is a reported step, not a run error");

        assert_eq!(result.push, StepStatus::Failed);
        assert!(!result.is_success());

        let events = updates.into_inner().unwrap();
        let finishes: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, update)| update.step == 1 && update.status.is_some())
            .map(|(index, _)| index)
            .collect();
        assert!(
            finishes.len() >= 2,
            "push must be re-reported after the install: {events:?}"
        );
        assert_eq!(
            events[finishes[0]].status,
            Some(StepStatus::Ok),
            "the cloud write itself succeeded"
        );
        let wifi_done = events
            .iter()
            .position(|update| update.step == 2 && update.status.is_some())
            .expect("the Wi-Fi step finished");
        let last = *finishes.last().unwrap();
        assert!(
            last > wifi_done,
            "the re-report must follow the Wi-Fi step: {events:?}"
        );
        assert_eq!(events[last].status, Some(StepStatus::Failed));
    }

    // ── balanced hooks on early failures ─────────────────────────

    #[tokio::test]
    async fn invalid_cloud_config_is_refused_before_hooks_or_device_contact() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());
        store
            .update(
                org.id,
                crate::org::OrgPatch {
                    skip_setup_panes: Some(vec!["not-a-real-pane".into()]),
                    ..Default::default()
                },
            )
            .unwrap();

        let mock = crate::device::idevice_trait::MockIdevice::default();
        let updates = std::sync::Mutex::new(Vec::new());
        let on_step = |update: StepUpdate| updates.lock().unwrap().push(update);
        let hooks = RunHooks {
            cancel: None,
            on_step: Some(&on_step),
        };
        let res = run_with_hooks(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_secs(1),
            &hooks,
        )
        .await;
        assert!(
            matches!(res, Err(EnrollmentError::CloudConfigBuild(_))),
            "got {res:?}"
        );
        assert!(
            updates.into_inner().unwrap().is_empty(),
            "a config build failure must not report a started step"
        );
        assert!(
            mock.state().lock().unwrap().lockdown_calls.is_empty(),
            "a config build failure must not touch the device"
        );
    }

    #[tokio::test]
    async fn a_failed_pair_finishes_the_started_step_as_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());
        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.lockdown_error = Some(crate::device::idevice_trait::MockLockdownError::Transport);

        let updates = std::sync::Mutex::new(Vec::new());
        let on_step = |update: StepUpdate| updates.lock().unwrap().push(update);
        let hooks = RunHooks {
            cancel: None,
            on_step: Some(&on_step),
        };
        let res = run_with_hooks(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_secs(1),
            &hooks,
        )
        .await;
        assert!(res.is_err(), "pair failure is an error: {res:?}");
        let events = updates.into_inner().unwrap();
        assert_eq!(events.len(), 2, "started and finished pair: {events:?}");
        assert_eq!(events[0].step, 0);
        assert!(events[0].status.is_none());
        assert_eq!(events[1].step, 0);
        assert_eq!(events[1].status, Some(StepStatus::Failed));
    }

    // ── cancelled verify poll ────────────────────────────────────

    #[tokio::test]
    async fn a_cancel_during_verify_returns_a_cancelled_result() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());

        let mut mock = crate::device::idevice_trait::MockIdevice::default();
        mock.responses.insert(
            ("00008110-001234ABCD".into(), "ActivationState".into()),
            plist::Value::String("Activated".into()),
        );
        {
            let mut config = plist::Dictionary::new();
            config.insert("IsSupervised".into(), plist::Value::Boolean(false));
            mock.mc_script.lock().unwrap().get_cloud_response = Some(config);
        }

        let cancel = AtomicBool::new(false);
        let on_step = |update: StepUpdate| {
            if update.step == 3 && update.status.is_none() {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let hooks = RunHooks {
            cancel: Some(&cancel),
            on_step: Some(&on_step),
        };
        let result = run_with_hooks(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_secs(30),
            &hooks,
        )
        .await
        .expect("a cancelled run is a result, not an error");

        assert!(result.cancelled, "the result must say it was stopped");
        assert_eq!(result.verify, StepStatus::Skipped);
        assert_eq!(result.mdm_enroll, StepStatus::Skipped);
    }

    // ── expired identity preflight ─────────────────────────────────

    #[tokio::test]
    async fn an_expired_supervision_identity_is_refused_before_touching_the_device() {
        let tmp = tempfile::tempdir().unwrap();
        let org = seed_org(&tmp);
        let store = OrgStore::new(tmp.path());
        let mut chain = org.supervision_chain.clone().unwrap();
        chain.root_not_after = Utc::now() - chrono::Duration::days(1);
        store
            .update(
                org.id,
                OrgPatch {
                    supervision_chain: Some(Some(chain)),
                    ..Default::default()
                },
            )
            .unwrap();

        let mock = crate::device::idevice_trait::MockIdevice::default();
        let error = run(
            &mock,
            &store,
            "00008110-001234ABCD",
            org.id,
            Duration::from_millis(100),
        )
        .await
        .expect_err("an expired identity must be refused");
        assert!(
            matches!(error, EnrollmentError::ChainExpired(_)),
            "expected ChainExpired, got {error:?}"
        );
        assert!(
            mock.state().lock().unwrap().lockdown_calls.is_empty(),
            "preflight must fail before any device call"
        );
    }
}
