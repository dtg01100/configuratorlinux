# Phase 1 — Device enumeration & pairing (detailed)

**Status:** implementation-ready
**Builds on:** Phase 0 (scaffold compiles, tests run). New modules may be added.
**Specs referenced:** [lockdown-keys.md](../specs/lockdown-keys.md), [cli-reference.md §device](../specs/cli-reference.md), [test-strategy.md](../specs/test-strategy.md).

**Goal recap:** connect to a real iOS device over USB, list it, read its lockdown info, and pair it. Both via the GUI (Devices screen) and the CLI (`configuratorlinux device list`, `device info <udid>`, `device pair <udid>`).

**Why this comes first:** everything else depends on having a connected device. Pairing is the first thing the user does on a fresh device.

---

## Task 1.1: Verify the `idevice::usbmuxd` API and enable the feature

**Files:** `Cargo.toml`
**Why first:** we need to know what's actually exposed before writing code against it.

**Step 1: Find the `usbmuxd` module**

```bash
find ~/.cargo/registry/src -path '*idevice-0.1.65/src/usbmuxd.rs' -print 2>/dev/null
ls ~/.cargo/registry/src/*/idevice-0.1.65/src/usbmuxd* 2>/dev/null
```

If `usbmuxd.rs` is missing at the top level, it might be under `services/usbmuxd.rs`:

```bash
find ~/.cargo/registry/src -path '*idevice-0.1.65/src*usbmuxd*' -print
```

**Step 2: Check the public API**

```bash
head -60 ~/.cargo/registry/src/*/idevice-0.1.65/src/usbmuxd.rs 2>/dev/null
```

Record: `UsbmuxdClient::new()`, `UsbmuxdClient::list_devices()`, `UsbmuxdClient::connect(udid, port)` etc.

**Step 3: Confirm `usbmuxd` is a feature flag**

```bash
grep -A 2 'usbmuxd' ~/.cargo/registry/src/*/idevice-0.1.65/Cargo.toml | head -20
```

Three outcomes:
- A `usbmuxd` feature exists but is not in default → add `"usbmuxd"` to our `features = [...]` in `Cargo.toml`.
- The module exists without a feature gate → no Cargo change needed.
- The module doesn't exist → bump scope to "implement usbmuxd socket protocol ourselves" (realistically: ~1 week of work; defer to Phase 8+).

**Step 4: Apply the fix**

For case 1:
```toml
idevice = { version = "0.1", features = ["afc", "syslog_relay", "usbmuxd"] }
```

**Step 5: Verify**

```bash
cargo check
```

Expected: no `unresolved import idevice::usbmuxd` error.

**Commit:** `chore(deps): enable usbmuxd feature flag for idevice 0.1.65` (or appropriate message based on what was needed).

---

## Task 1.2: Define the `Idevice` trait in `src/device/idevice_trait.rs`

**Files:** Create `src/device/idevice_trait.rs`; Modify `src/device/mod.rs` (add `pub mod idevice_trait;`)
**Per the test-strategy spec.**

**Step 1: Write the failing test** in `src/device/idevice_trait.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mock_idevice_records_calls() {
        let m = MockIdevice::default();
        // call something on it
        let _ = m.usbmuxd().list_devices();
        assert_eq!(m.calls(), vec!["usbmuxd.list_devices"]);
    }
}
```

**Step 2: Run, expect failure** (`MockIdevice` doesn't exist).

**Step 3: Implement the trait + Mock**

```rust
// src/device/idevice_trait.rs
use async_trait::async_trait;
use std::path::Path;
use std::pin::Pin;
use std::sync::Mutex;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("usbmuxd is not running or not reachable")]
    UsbmuxdUnavailable,
    #[error("device {0} not found")]
    DeviceNotFound(String),
    #[error("lockdown error: {0}")]
    Lockdown(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[async_trait]
pub trait Idevice: Send + Sync {
    fn usbmuxd(&self) -> &dyn UsbmuxdClient;
    async fn lockdown(&self, udid: &str) -> Result<Box<dyn LockdownClient>, DeviceError>;
}

pub trait UsbmuxdClient: Send + Sync {
    fn list_devices(&self) -> Result<Vec<String>, DeviceError>;
}

#[async_trait]
pub trait LockdownClient: Send + Sync {
    async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError>;
    async fn start_service(&self, name: &str) -> Result<Box<dyn std::io::Read + std::io::Write + Send>, DeviceError>;
}

#[derive(Default)]
pub struct MockIdevice {
    inner: Mutex<MockIdeviceInner>,
}

#[derive(Default)]
struct MockIdeviceInner {
    recorded: Vec<String>,
}

impl MockIdevice {
    pub fn calls(&self) -> Vec<String> { self.inner.lock().unwrap().recorded.clone() }
    pub fn record(&self, call: &str) { self.inner.lock().unwrap().recorded.push(call.to_string()); }
}

impl Idevice for MockIdevice {
    fn usbmuxd(&self) -> &dyn UsbmuxdClient { self }
    async fn lockdown(&self, _udid: &str) -> Result<Box<dyn LockdownClient>, DeviceError> {
        self.record("lockdown");
        unimplemented!("per-test override")
    }
}

impl UsbmuxdClient for MockIdevice {
    fn list_devices(&self) -> Result<Vec<String>, DeviceError> {
        self.record("usbmuxd.list_devices");
        Ok(vec!["UDID-A".into(), "UDID-B".into()])
    }
}
```

**Step 4: `cargo test --lib device::idevice_trait::tests`** — pass.

**Commit:** `feat(device): Idevice trait + MockIdevice skeleton`

---

## Task 1.3: Production `Idevice` impl in `src/device/idevice_impl.rs`

**Files:** Create `src/device/idevice_impl.rs`; Modify `src/device/mod.rs`.

**Step 1: Write failing test**

```rust
#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn prod_idevice_usbmuxd_unreachable_yields_error() {
        // point at a port nothing listens on
        let dev = ProdIdevice::new(/* usbmuxd_addr */ "127.0.0.1:0");
        let res = dev.usbmuxd().list_devices();
        assert!(matches!(res, Err(DeviceError::UsbmuxdUnavailable)));
    }
}
```

**Step 2: Implement**

```rust
// src/device/idevice_impl.rs
use idevice::usbmuxd::UsbmuxdAddr;
use std::sync::Arc;

pub struct ProdIdevice {
    addr: UsbmuxdAddr,
    inner: Arc<idevice::usbmuxd::UsbmuxdClient>,
}

impl ProdIdevice {
    pub fn new(addr: impl Into<UsbmuxdAddr>) -> Self {
        let addr = addr.into();
        let inner = Arc::new(idevice::usbmuxd::UsbmuxdClient::new(addr.clone()));
        Self { addr, inner }
    }
}

impl Idevice for ProdIdevice {
    fn usbmuxd(&self) -> &dyn UsbmuxdClient { self.inner.as_ref() }
    async fn lockdown(&self, udid: &str) -> Result<Box<dyn LockdownClient>, DeviceError> {
        // build via idevice lockdown::LockdownClient::connect(usbmuxd, udid)
        idevice::lockdown::LockdownClient::connect(self.addr.clone(), udid.to_string())
            .await
            .map(|c| Box::new(c) as Box<dyn LockdownClient>)
            .map_err(|e| DeviceError::Lockdown(e.to_string()))
    }
}
```

(The exact `idevice` lockdown API depends on what's actually in 0.1.65 — adjust the import path if it lives under `services/lockdown.rs`.)

**Step 3: cargo test passes.**

**Commit:** `feat(device): production Idevice impl backed by idevice crate`

---

## Task 1.4: `DeviceInfo` struct + `fetch` in `src/device/info.rs`

**Files:** Create `src/device/info.rs`; per [lockdown-keys.md](../specs/lockdown-keys.md).

**Step 1: Write failing test** in `src/device/info.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::idevice_trait::tests::*;  // bring MockLockdown into scope
    use plist::Value;

    #[tokio::test]
    async fn fetches_documented_keys() {
        // Build a MockLockdown that returns canned values for each key
        let mock = build_mock_lockdown_with(|k| match k {
            "DeviceName" => Value::String("iPad-test".into()),
            "ProductType" => Value::String("iPad13,4".into()),
            "UniqueDeviceID" => Value::String("udid-x".into()),
            // ...
            _ => Value::String("".into()),
        });
        let info = DeviceInfo::fetch(&mock).await.unwrap();
        assert_eq!(info.device_name.as_deref(), Some("iPad-test"));
        assert_eq!(info.udid.as_deref(), Some("udid-x"));
    }
}
```

**Step 2: Implement**

```rust
// src/device/info.rs
use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct DeviceInfo {
    pub udid: Option<String>,
    pub device_name: Option<String>,
    pub product_type: Option<String>,
    pub product_version: Option<String>,
    pub build_version: Option<String>,
    pub serial_number: Option<String>,
    pub model_number: Option<String>,
    pub hardware_model: Option<String>,
    pub device_class: Option<String>,
    pub activation_state: Option<ActivationState>,
    pub is_supervised: Option<bool>,
    pub organization_name: Option<String>,
    pub organization_magic: Option<String>,
    pub wifi_mac_address: Option<String>,
    pub brick_state: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub enum ActivationState { Activated, Unactivated, Unknown }

impl DeviceInfo {
    pub async fn fetch(lockdown: &dyn LockdownClient) -> Result<Self, DeviceError> {
        let mut info = DeviceInfo::default();
        info.udid = Some(get_string(lockdown, "UniqueDeviceID").await?);
        info.device_name = get_string_opt(lockdown, "DeviceName").await?;
        info.product_type = get_string_opt(lockdown, "ProductType").await?;
        // ...every key from the spec
        info.is_supervised = get_bool_opt(lockdown, "IsSupervised").await?;
        info.organization_magic = get_string_opt(lockdown, "OrganizationMagic").await?;
        Ok(info)
    }
}

// helpers `get_string`, `get_string_opt`, `get_bool_opt` — use `get_value` + plist::Value match
```

**Step 3: cargo test passes.**

**Commit:** `feat(device): DeviceInfo fetch via lockdown`

---

## Task 1.5: `list_devices` in `src/device/list.rs`

**Files:** Create `src/device/list.rs`.

**Step 1: Failing test**

```rust
#[tokio::test]
async fn list_devices_parses_usbmuxd() {
    let dev = MockIdevice::default();
    let rows = list_devices(&dev).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r.udid == "UDID-A"));
}
```

**Step 2: Implement**

```rust
// src/device/list.rs
use crate::device::idevice_trait::{Idevice, DeviceError, LockdownClient};
use crate::device::info::DeviceInfo;

#[derive(Debug)]
pub struct DeviceSummary {
    pub udid: String,
    pub info: Option<DeviceInfo>,
    pub state: DeviceState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState { Paired, Unpaired, Recovery }

pub async fn list_devices(dev: &dyn Idevice) -> Result<Vec<DeviceSummary>, DeviceError> {
    let udids = dev.usbmuxd().list_devices()?;
    let mut out = Vec::with_capacity(udids.len());
    for udid in udids {
        let state = match dev.lockdown(&udid).await {
            Ok(_) => DeviceState::Unpaired,   // lockdown reachable = paired
            Err(DeviceError::Lockdown(_)) => DeviceState::Unpaired,
            Err(DeviceError::DeviceNotFound(_)) => DeviceState::Recovery,
            Err(e) => return Err(e),
        };
        let info = if state == DeviceState::Paired {
            let lk = dev.lockdown(&udid).await?;
            DeviceInfo::fetch(lk.as_ref()).await.ok()
        } else { None };
        out.push(DeviceSummary { udid, info, state });
    }
    Ok(out)
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(device): list_devices orchestrator`

---

## Task 1.6: `device list` CLI subcommand

**Files:** Create `src/cli/device.rs`; Modify `src/main.rs` (or `src/cli/mod.rs`).

**Per the cli-reference spec.**

**Step 1: Failing test**

```rust
#[test]
fn device_list_text_output_includes_udid_and_state() {
    let dev = MockIdevice::default();
    let s = device::render_list_text(&dev, false).unwrap();
    assert!(s.contains("UDID-A"));
    assert!(s.contains("unpaired"));
}
```

**Step 2: Implement**

```rust
// src/cli/device.rs
use clap::{Args, Subcommand};

#[derive(Subcommand)]
pub enum DeviceCmd { List, Info { udid: String }, Pair { udid: String }, /* ... */ }

pub fn run(cmd: &DeviceCmd, idev: &dyn Idevice, json: bool) -> Result<ExitCode, CliError> { /* ... */ }
```

**Step 3: cargo test passes.**

**Step 4: Add clap subcommand to `main.rs` (Typer-equivalent in Rust is `clap` with derive):**

```rust
// src/main.rs
use clap::{Parser, Subcommand};
#[derive(Parser)]
struct Cli { #[arg(long, global = true)] json: bool, #[command(subcommand)] cmd: Cmd }
#[derive(Subcommand)]
enum Cmd { Device(device::DeviceCmd), Org(org::OrgCmd), /* ... */ None /* launches GUI */ }
```

**Commit:** `feat(cli): device list/info/pair subcommands`

---

## Task 1.7: `device pair` via `idevicepair` subprocess

**Files:** Create `src/device/pairing.rs`.

**Step 1: Failing test** (use a fake `idevicepair` shell script that exits 0):

```rust
#[tokio::test]
async fn pair_via_subprocess_succeeds() {
    let fake_idevicepair = write_fake_script("exit 0\n");
    let res = pair_with_subprocess(&fake_idevicepair, "udid-x", Duration::from_secs(5)).await;
    assert!(res.is_ok());
}
```

**Step 2: Implement**

```rust
// src/device/pairing.rs
use tokio::process::Command;
pub async fn pair_with_subprocess(bin: &Path, udid: &str, timeout: Duration) -> Result<(), DeviceError> {
    let mut child = Command::new(bin).arg("--udid").arg(udid).spawn()?;
    let res = tokio::time::timeout(timeout, child.wait()).await
        .map_err(|_| DeviceError::Lockdown("pairing timed out".into()))??;
    if res.success() { Ok(()) } else { Err(DeviceError::Lockdown("pairing failed".into())) }
}
```

**Step 3: cargo test passes.**

**Step 4: Wire with discovery** for the `idevicepair` binary path. Default: `which idevicepair`. Override via `IDEVICEPAIR` env var.

**Commit:** `feat(device): subprocess pairing wrapper`

---

## Task 1.8: GUI Devices screen — wire to Phase 0 placeholder

**Files:** Modify `src/ui/devices.rs`; Modify `src/app.rs` (replace placeholder Screen::Devices body).

**Step 1: Implement** a minimal Devices panel that:
- Owns a `Vec<DeviceSummary>`
- Spawns a tokio task that polls `list_devices(&prod_idevice)` every 2s
- Renders a table

**Step 2: Manually verify** by running `cargo run` and plugging in a real iPad.

**Commit:** `feat(ui): Devices screen polls every 2s`

---

## Phase 1 acceptance

- `cargo test --lib device::` — all unit tests pass
- `cargo run -- device list` — lists a real device on a real iPad
- `cargo run -- device info <udid>` — prints every key from the spec
- `cargo run -- device pair <udid>` — succeeds when the user taps Trust on the device; fails with exit 3 on rejection
- GUI: Devices screen shows the same list with capability-gated actions (Info/AFC/Syslog enabled only when paired)

When all acceptance boxes are checked, Phase 1 → done.