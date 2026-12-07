# Phase 4 — Supervised enrollment end-to-end (detailed)

**Status:** implementation-ready
**Builds on:** Phases 1, 2, 3. This is the centerpiece — combines device I/O, org storage, and cert chain generation into the supervised enrollment flow.
**Specs referenced:** [mobileconfig-schema.md Part B](../specs/mobileconfig-schema.md#part-b--cloud-config-dict-binary-plist), [lockdown-keys.md](../specs/lockdown-keys.md), [cli-reference.md §enroll](../specs/cli-reference.md).
**Reference implementation:** the sibling `ios-enroll` Python project (`apple_device_cli/enrollment/supervised.py` + `supervised_actions.py`, and `pymobiledevice3/services/mobile_config.py`). We port the protocol, not the code.

**Goal recap:** implement `MobileConfigService` against `idevice`'s raw lockdown socket abstraction. Drive the supervised-enrollment protocol from our Rust codebase, in pure Rust.

---

## Task 4.1: `MobileConfigServiceLike` trait extension

**Files:** Modify `src/device/idevice_trait.rs`.

**Step 1: Failing test** — extend the mock:

```rust
#[async_trait]
pub trait MobileConfigServiceLike: Send + Sync {
    async fn get_cloud_configuration(&self) -> Result<Option<plist::Dictionary>, DeviceError>;
    async fn set_cloud_configuration(&self, payload: plist::Dictionary) -> Result<(), DeviceError>;
    async fn escalate(&self, keybag: &[u8]) -> Result<(), DeviceError>;
    async fn install_profile(&self, payload: &[u8]) -> Result<(), DeviceError>;
    async fn install_profile_silent(&self, keybag: &[u8], payload: &[u8]) -> Result<(), DeviceError>;
}
```

**Step 2:** Add the trait + `MobileConfigError` enum:

```rust
#[derive(Debug, Error)]
pub enum MobileConfigError {
    #[error("CloudConfigurationAlreadyPresent")]
    AlreadyPresent,
    #[error("Device disconnected (broken pipe / connection reset)")]
    Disconnected,
    #[error("profile installation failed: {0}")]
    ProfileError(String),
    #[error("escalation failed: {0}")]
    EscalationFailed(String),
}
```

`AlreadyPresent` is the `ERROR_CLOUD_CONFIGURATION_ALREADY_PRESENT = 14002` from pymobiledevice3.

**Step 3: cargo test passes.**

**Commit:** `feat(device): MobileConfigServiceLike trait + MobileConfigError`

---

## Task 4.2: `Keybag::create()` in `src/keybag.rs`

**Files:** Create `src/keybag.rs`.

**Step 1: Failing test**

```rust
#[test]
fn keybag_concatenates_key_then_cert() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("k.pem");
    let cert_path = tmp.path().join("c.pem");
    let key_pem = test_pkcs8_pem();
    let cert_pem = test_cert_pem();
    std::fs::write(&key_path, &key_pem).unwrap();
    std::fs::write(&cert_path, &cert_pem).unwrap();
    let kb_path = tmp.path().join("keybag.pem");
    Keybag::create(&key_path, &cert_path, &kb_path).unwrap();
    let contents = std::fs::read_to_string(&kb_path).unwrap();
    assert!(contents.contains("PRIVATE KEY"));
    assert!(contents.contains("CERTIFICATE"));
    assert!(contents.find("PRIVATE KEY").unwrap() < contents.find("CERTIFICATE").unwrap());
}
```

**Step 2: Implement**

```rust
// src/keybag.rs
use std::path::Path;
pub struct Keybag;

impl Keybag {
    /// Build the PEM keybag file consumed by `MobileConfigService.escalate` and
    /// `install_profile_silent`. Format: PKCS#8 PEM private key, then PEM cert,
    /// concatenated. Both halves are present on disk (caller passes paths).
    pub fn create(key_pem_path: &Path, cert_pem_path: &Path, out: &Path) -> Result<(), KeybagError> {
        let mut key = std::fs::read(key_pem_path)?;
        let mut cert = std::fs::read(cert_pem_path)?;
        key.append(&mut cert);
        std::fs::write(out, key)?;
        Ok(())
    }
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(device): Keybag builder (PKCS8 key + cert → single PEM)`

---

## Task 4.3: Production `MobileConfigService` in `src/device/mobile_config.rs`

**Files:** Create `src/device/mobile_config.rs`.

**Step 1: Failing test** (mock-based, full sequence):

```rust
#[tokio::test]
async fn full_enrollment_flow_mock() {
    let mut mock = MockMobileConfigService::new();
    mock.expect("get_cloud_configuration").returning(|_| Ok(None));
    mock.expect("set_cloud_configuration").returning(|_| Ok(()));
    mock.expect("escalate").returning(|_| Ok(()));
    mock.expect("install_profile_silent").returning(|_, _| Ok(()));
    let _ = mock; // call flow
}
```

The actual implementation must speak binary plist over a TLS-protected socket. We start the service via `lockdown.StartService("com.apple.mobile.MCInstall")`, then `Idevice::send`/`recv` plist dicts.

**Step 2: Implement (sketch)**

```rust
// src/device/mobile_config.rs
const SERVICE_NAME: &str = "com.apple.mobile.MCInstall";

pub struct ProdMobileConfigService {
    stream: Box<dyn tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send>,
}

impl ProdMobileConfigService {
    pub async fn start(lockdown: &dyn LockdownClient) -> Result<Self, MobileConfigError> {
        let stream = lockdown.start_service(SERVICE_NAME).await?;
        Ok(Self { stream })
    }
    async fn send(&mut self, msg: plist::Dictionary) -> Result<(), MobileConfigError> { /* … */ }
    async fn recv(&mut self) -> Result<plist::Dictionary, MobileConfigError> { /* … */ }
}

#[async_trait]
impl MobileConfigServiceLike for ProdMobileConfigService {
    async fn get_cloud_configuration(&self) -> Result<Option<plist::Dictionary>, MobileConfigError> {
        let mut s = self.stream_clone();
        s.send(dict!{"RequestType": "GetCloudConfiguration"}).await?;
        let resp = s.recv().await?;
        match resp.get("Error") { Some(_) => Ok(None), None => Ok(Some(resp)) }
    }
    async fn set_cloud_configuration(&self, payload: plist::Dictionary) -> Result<(), MobileConfigError> {
        let mut msg = dict!{"RequestType": "SetCloudConfiguration"};
        msg.extend(payload);
        let mut s = self.stream_clone();
        s.send(msg).await?;
        let resp = s.recv().await?;
        if let Some(err) = resp.get("Error") {
            let code = err.as_i64().unwrap_or(0);
            if code == 14002 { return Err(MobileConfigError::AlreadyPresent); }
            return Err(MobileConfigError::ProfileError(format!("code {code}")));
        }
        Ok(())
    }
    async fn escalate(&self, keybag: &[u8]) -> Result<(), MobileConfigError> {
        let mut s = self.stream_clone();
        s.send(dict!{"RequestType": "ProceedWithKeybagMigration", "Keybag": plist::Value::Data(keybag.to_vec())}).await?;
        let resp = s.recv().await?;
        if resp.get("Error").is_some() { return Err(MobileConfigError::EscalationFailed("…".into())); }
        Ok(())
    }
    async fn install_profile(&self, payload: &[u8]) -> Result<(), MobileConfigError> {
        let mut s = self.stream_clone();
        s.send(dict!{"RequestType": "InstallProfile", "Payload": plist::Value::Data(payload.to_vec())}).await?;
        let resp = s.recv().await?;
        if resp.get("Error").is_some() { return Err(MobileConfigError::ProfileError("…".into())); }
        Ok(())
    }
    async fn install_profile_silent(&self, keybag: &[u8], payload: &[u8]) -> Result<(), MobileConfigError> {
        self.escalate(keybag).await?;
        let mut s = self.stream_clone();
        s.send(dict!{
            "RequestType": "InstallProfile",
            "Payload": plist::Value::Data(payload.to_vec()),
            "Purpose": "PostSetupInstallation",
        }).await?;
        let resp = s.recv().await?;
        if resp.get("Error").is_some() { return Err(MobileConfigError::ProfileError("…".into())); }
        Ok(())
    }
}
```

(`stream_clone` returns an owned async stream per call — depends on how `idevice::LockdownClient::start_service` returns its handle. May need `Mutex` or `Arc<Mutex<>>`.)

**Step 3: cargo test passes.**

**Commit:** `feat(device): MobileConfigService production impl`

> **Important:** the wire-format details (`RequestType` keys, response keys, error code 14002) are derived from `pymobiledevice3/services/mobile_config.py` and the libimobiledevice wiki. Verify each by reading the source during implementation; if the protocol has drifted between pymobiledevice3 and current iOS, adapt.

---

## Task 4.4: CloudConfigPayload builder in `src/cloud_config.rs`

**Files:** Create `src/cloud_config.rs`.

Per [mobileconfig-schema.md Part B](../specs/mobileconfig-schema.md#part-b--cloud-config-dict-binary-plist).

**Step 1: Failing test**

```rust
#[test]
fn cloud_config_payload_includes_required_keys() {
    let org = test_org_full();
    let payload = CloudConfigPayload::new(&org).with_skip_setup(&["appleid"]).build();
    assert_eq!(payload.get("OrganizationMagic").unwrap().as_string(), Some(org.id.hyphenated().to_string()));
    assert_eq!(payload.get("IsSupervised"), Some(&plist::Value::Boolean(true)));
    assert_eq!(payload.get("SkipSetup").unwrap().as_array().unwrap().len(), 1);
}
```

**Step 2: Implement**

```rust
// src/cloud_config.rs
pub struct CloudConfigPayload<'a> { org: &'a Org, extra: HashMap<String, plist::Value> }
impl<'a> CloudConfigPayload<'a> {
    pub fn new(org: &'a Org) -> Self { /* hardcoded required fields */ }
    pub fn with_skip_setup(mut self, panes: &[&str]) -> Self { /* map kebab → Apple keys */ }
    pub fn build(self) -> plist::Dictionary { /* merge org + extra */ }
    pub fn to_bytes(self) -> Result<Vec<u8>, ProfileError> {
        let dict = self.build();
        plist::to_vec_binary(&dict).map_err(Into::into)
    }
    pub fn root_cert_der(&self) -> Result<Vec<u8>, ProfileError> { /* PEM → DER */ }
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(profile): CloudConfigPayload builder`

---

## Task 4.5: `SkipSetupMapping` module in `src/skip_setup.rs`

**Files:** Create `src/skip_setup.rs`.

**Step 1:** Port the ~60-entry mapping from the sibling ios-enroll tool.

```rust
pub fn map(kebab: &str) -> Result<&'static str, SkipSetupError> {
    match kebab {
        "location" => Ok("Location"),
        "appleid" => Ok("AppleID"),
        // ...60 entries...
        _ => Err(SkipSetupError::Unknown(kebab.to_string())),
    }
}
```

**Step 2:** Tests: every key from the fixture list maps to a non-empty AppleKey; unknown keys fail.

**Commit:** `feat(skip_setup): kebab → Apple pane name mapping (~60 entries)`

---

## Task 4.6: `enrollment::run` orchestrator in `src/enrollment.rs`

**Files:** Create `src/enrollment.rs`.

Per the sibling ios-enroll tool's `do_supervised_pairing` path.

**Step 1: Failing test (full sequence mock)**

```rust
#[tokio::test]
async fn enrollment_run_full_path() {
    let mock_idevice = MockIdevice::with(|udid| match udid {
        "udid-x" => Ok(Box::new(MockLockdown::supervised("Acme Corp"))),
        _ => Err(DeviceError::DeviceNotFound(udid.into())),
    });
    let store = test_store_with_org(/* "Acme Corp" */);
    let result = enrollment::run(&mock_idevice, &store, "udid-x", org_id).await.unwrap();
    assert_eq!(result.steps.get("verify"), Some(&StepStatus::Ok));
}
```

**Step 2: Implement**

```rust
// src/enrollment.rs
pub async fn run(idev: &dyn Idevice, store: &OrgStore, udid: &str, org_id: Uuid) -> Result<EnrollmentResult, EnrollmentError> {
    let org = store.get(org_id).await?;
    let chain = org.supervision_chain.as_ref().ok_or(EnrollmentError::ChainNotGenerated)?;

    // Step 1: pair (assumed already paired — check via lockdown)
    let lockdown = idev.lockdown(udid).await?;
    ensure_paired(&lockdown).await?;

    // Step 2: build keybag
    let keybag_path = tempdir()?.path().join("keybag.pem");
    Keybag::create(&chain.intermediate_key_path, &chain.intermediate_path, &keybag_path)?;
    let keybag_bytes = tokio::fs::read(&keybag_path).await?;

    // Step 3: build artifacts
    let cloud_config_bytes = CloudConfigPayload::new(&org).build().to_bytes()?;
    let profile_bytes = ProfileBuilder::new(&org).build_bytes()?;

    // Step 4: start service + set cloud config
    let svc = ProdMobileConfigService::start(lockdown.as_ref()).await?;
    svc.set_cloud_configuration(cloud_config_bytes_to_dict(cloud_config_bytes)?).await
        .or_else(|e| match e {
            MobileConfigError::AlreadyPresent => {
                let existing = svc.get_cloud_configuration().await?;
                if let Some(existing) = existing {
                    if cloud_config_matches(&existing, &org) { Ok(()) }
                    else { Err(EnrollmentError::CloudConfigMismatch { existing }) }
                } else { Ok(()) }
            },
            other => Err(other.into()),
        })?;
    svc.install_profile_silent(&keybag_bytes, &profile_bytes).await?;

    // Step 5: verify
    let supervised = wait_for_supervised(idev, udid, Duration::from_secs(30)).await?;
    Ok(EnrollmentResult { steps: /* … */, supervised, /* … */ })
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(enrollment): supervised enrollment orchestrator`

---

## Task 4.7: `wait_for_supervised` in `src/enrollment/verify.rs`

**Files:** Create `src/enrollment/verify.rs`.

**Step 1: Failing test**

```rust
#[tokio::test]
async fn wait_for_supervised_returns_true_on_flip() {
    let mock = MockLockdown::with_value("IsSupervised", plist::Value::Boolean(true));
    let res = wait_for_supervised_with(mock, Duration::from_secs(5)).await.unwrap();
    assert!(res);
}
```

**Step 2: Implement**

```rust
pub async fn wait_for_supervised(idev: &dyn Idevice, udid: &str, timeout: Duration) -> Result<bool, VerifyError> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        match idev.lockdown(udid).await {
            Ok(lk) => match lk.get_value("IsSupervised").await {
                Ok(plist::Value::Boolean(true)) => return Ok(true),
                _ => tokio::time::sleep(Duration::from_millis(500)).await,
            },
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    Ok(false)
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(enrollment): wait_for_supervised polling`

---

## Task 4.8: `enroll run --org <uuid> --udid <udid>` CLI subcommand

**Files:** Modify `src/cli/enroll.rs`.

Per [cli-reference.md §enroll run](../specs/cli-reference.md).

**Step 1: Failing test**

**Step 2: Implement** text + JSON output, exit code mapping.

**Step 3: cargo test passes.**

**Commit:** `feat(cli): enroll run subcommand`

---

## Task 4.9: `enroll status --udid <udid>` CLI subcommand

**Files:** Modify `src/cli/enroll.rs`.

**Step 1:** Fetches `IsSupervised` + `OrganizationName` + `OrganizationMagic` via lockdown. Optionally probes the MDM server (out of scope for v1 — print "MDM enrolled: unknown").

**Step 2: cargo test passes.**

**Commit:** `feat(cli): enroll status subcommand`

---

## Task 4.10: `enroll re-enroll --udid <udid>` and `enroll activate --udid <udid>` subcommands

**Files:** Modify `src/cli/enroll.rs`.

**re-enroll:** call `MobileConfigService.remove_cloud_configuration` (or equivalent). The exact request type is `RemoveCloudConfiguration` — verify against `pymobiledevice3/services/mobile_config.py`'s `restore()` method or similar.

**activate:** call `MobileActivationService.activate()` (Phase 1's `mobileactivationd` service). Verify protocol against `pymobiledevice3/services/mobile_activation.py`.

**Step 1+2: Implement** each.

**Step 3: cargo test passes.**

**Commit:** `feat(cli): enroll re-enroll + activate subcommands`

---

## Task 4.11: GUI Enrollment screen — wire to enrollment::run

**Files:** Modify `src/ui/enrollment.rs`.

Per `docs/ui/mockup.html` (the Enrollment tab).

**Step 1:** Implement the 4-step stepper, the org + device selectors, the `Run enrollment` button. Clicking runs `enrollment::run` in a background task; the stepper UI updates as `EnrollmentResult` events stream in.

**Step 2:** Live log pane (existing from the mockup) consumes the same events.

**Step 3:** Manual verification on a real device.

**Commit:** `feat(ui): Enrollment screen wired to enrollment::run`

---

## Task 4.12: Real-device smoke script in `scripts/real-device-smoke.sh`

**Files:** Create `scripts/real-device-smoke.sh`.

**Step 1:** End-to-end script:

```bash
#!/usr/bin/env bash
set -euo pipefail
ORG_NAME="Acme Real Device Smoke"
ORG_UUID=$(./configuratorlinux org create --name "$ORG_NAME" --mdm-url https://mdm.example.com/mdm | grep -oE '[0-9a-f-]{36}')
./configuratorlinux enroll init --org "$ORG_UUID"
./configuratorlinux device list | head -1
# (user runs enroll run manually after approving the pair dialog)
```

**Step 2:** Run on a maintainer's machine once before declaring Phase 4 done.

**Commit:** `chore(scripts): real-device smoke script`

---

## Phase 4 acceptance

- All Phase 4 unit tests pass on CI
- `cargo run -- enroll run --org <uuid> --udid <udid>` on a real iPad:
  - Step 1 (Pair) ✓ (already paired)
  - Step 2 (Push cert + profile) ✓ (live log shows push + accept)
  - Step 3 (Verify) ✓ `IsSupervised=true` within 30s
  - Step 4 (MDM enroll) ✓ or `warning` (if MDM server is offline)
- After the run, the device shows "Supervised by: Acme Corp" in Settings → General → About → Supervision
- `cargo run -- enroll status --udid <udid>` confirms the device is supervised under our org's UUID
- The device, when next booted, shows the Setup Assistant panes our `SkipSetup` list excluded

When all acceptance boxes are checked, Phase 4 → done.