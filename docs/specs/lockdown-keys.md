# Spec 3 — Lockdown keys we read

**Status:** implementation-ready spec
**Authoritative for:** every `lockdown.GetValue(<key>)` call in the codebase. The allowlist is the `LOCKDOWN_KEYS: &[&str]` constant in [`src/device/info.rs`](../../src/device/info.rs), and the typed reader is `DeviceInfo` in the same file. (An earlier revision pointed at `src/device/lockdown_keys.rs` and a `LockdownKey` enum — neither exists; the constant plus a `&str` key is the implementation.)
**Reference:** Phase 1 (device enumeration + info), Phase 4 (supervision verification) and the firmware preflight of the implementation plan.

---

## Wire format

All keys are retrieved via `lockdown.GetValue(<key>)` — by name — and return a plist value (`plist::Value`). The real shape:

```rust
// src/device/info.rs

/// Lockdown keys `DeviceInfo::fetch` reads, in wire order.
pub const LOCKDOWN_KEYS: &[&str] = &[ "DeviceName", "ProductType", … ];

impl DeviceInfo {
    /// One `GetValue` per key; a missing key becomes `None` rather than
    /// failing the whole read.
    pub async fn fetch(lockdown: &LockdownHandle) -> Result<Self, DeviceError> { … }
}
```

`fetch` reads each name from `LOCKDOWN_KEYS`; a missing key or a wrong-typed value becomes `None` rather than failing the whole read (transport errors still propagate). Keys that are not in the constant are read ad hoc by the module that needs them (see the firmware rows below and the "not read" table).

---

## Keys

### Identity / display

| Key | Plist type | Rust type | Used by | Notes |
|---|---|---|---|---|
| `DeviceName` | string | `String` | Devices table, Info panel | User-set name, may be empty |
| `ProductType` | string | `String` | Devices table, model display | e.g. `iPad13,4`, `iPhone15,2` |
| `ProductVersion` | string | `String` | Devices table | iOS version, e.g. `17.5.1` |
| `BuildVersion` | string | `String` | Info panel | Firmware build, e.g. `21F90` |
| `SerialNumber` | string | `String` | Devices table | Hardware serial — `F2L…89A` |
| `UniqueDeviceID` | string | `String` | Primary key | UDID — 40 hex chars. Treat as opaque identifier. |
| `ModelNumber` | string | `String` | Info panel | Sales model, e.g. `MP2F3LL/A` |
| `HardwareModel` | string | `String` | Info panel | Board identifier, e.g. `J307AP` |
| `DeviceClass` | string | `String` | Capability check | `iPhone`, `iPad`, `iPod`, `iPadOS`, `AppleTV`, `Watch`. v1 supports iPhone + iPad only. |

### Activation / supervision

| Key | Plist type | Rust type | Used by | Notes |
|---|---|---|---|---|
| `ActivationState` | string | `enum ActivationState { Activated, Unactivated, Unknown }` | Pre-enrollment gate | If `Unactivated`, call `mobileactivationd.activate()` before enrollment |
| `IsSupervised` | boolean | `bool` | Phase 4 verification, firmware preflight | **The** key that confirms supervision. Polled for up to ~30s after `set_cloud_configuration`. |
| `BrickState` | boolean | `bool` | Devices table | True = device is bricked. Out of scope to fix; surface in UI. |

### Firmware identity (read by the preflight, not by `DeviceInfo::fetch`)

| Key | Plist type | Rust type | Used by | Notes |
|---|---|---|---|---|
| `BoardId` | integer | `u64` | Firmware catalog identity + preflight | e.g. `0x1c` on an iPad7,11. **Not** `HardwareBoard` (that key does not exist on lockdownd) and not `HardwareModel` (that is the board *code*, e.g. `J171AP`). |
| `HardwarePlatform` | string | `String` → `u64` chip id | Firmware catalog identity + preflight | The **string** `"t8010"`, not an integer. The chip id is the hex suffix (`t8010` → `0x8010`). |
| `HasSiDP` | boolean | `bool` | Firmware preflight | Selects the SEP/nonce branch of the restore personalization. Read-only. |

### Cloud / org

| Key | Plist type | Rust type | Used by | Notes |
|---|---|---|---|---|
| `OrganizationName` | string | `String` | Info panel, Devices table, status | Mirrors the applied cloud config's org name |
| `OrganizationMagic` | string | `String` | Info panel, Devices table, status | Mirrors the applied cloud config's org UUID |

Status and verification read the full applied cloud config through MCInstall `GetCloudConfiguration` (`src/cli/enroll.rs`, `src/enrollment/verify.rs`), not through a lockdown `OrganizationInfo` key.

### Network

| Key | Plist type | Rust type | Used by | Notes |
|---|---|---|---|---|
| `WiFiMACAddress` | string | `String` | Info panel | MAC of the Wi-Fi adapter |

---

## Keys we **don't** read (and why)

| Key | Reason |
|---|---|
| `TotalBytes`, `TotalSystemAvailableBytes` | Not read; storage capacity is not surfaced yet. |
| `BluetoothMAC` | Not read; Bluetooth MAC is not surfaced. |
| `HostAttached` | Not read; device presence comes from usbmuxd enumeration, not a lockdown key. |
| `PairRecord` | Not a `GetValue` key in this code; the client builds the `PairRecord` sub-dictionary in the `Pair` request (`src/device/pairing.rs`). |
| `PasswordProtected` | Not read as a key; the string is the Pair error code returned by the device (`src/device/pairing.rs`). |
| `OrganizationInfo` | Not read; status/verification use MCInstall `GetCloudConfiguration` plus `OrganizationName`/`OrganizationMagic`. |
| `DeviceCertificate`, `HostCertificate`, `HostPrivateKey`, `DevicePublicKey`, `RootCertificate`, `RootPrivateKey` | Used by `lockdown Pair` handshake. The Rust `idevice` crate handles this internally; we don't call these directly. |
| `GetValue`, `SetValue`, `RemoveValue`, `Request`, `Pair`, `Unpair`, `StartService`, `StartSession` | These are lockdown protocol message names, not info keys. |
| `BasebandVersion`, `BasebandCertSerialNumber`, `BasebandChipID` | Cellular modem info, irrelevant for supervised-enrollment tool. |
| `SIMStatus`, `SIMTrayStatus`, `SubscriberCarrierNetwork` | Out of scope. |
| `DiagnosticReports`, `CrashLogs` | Privacy-sensitive; we use the dedicated `syslog_relay` and `crashreportcopymobile` services if needed. |
| `iTunesHasConnected`, `iTunesVersion`, `iCloudHasEnabled`, etc. | User privacy / behavior data; we don't collect these. |
| `BatteryCurrentCapacity`, `BatteryIsCharging` | Lives in IORegistry, not lockdown. Use `idevice::dvt` if needed. |

---

## Operations

### Listing

`device list` (CLI) and the GUI's Devices screen poll every 2 seconds:

```rust
// src/device/list.rs
for udid in usbmuxd_client.list_devices()? {
    let lockdown = create_lockdown(udid).await?;
    let info = DeviceInfo::fetch(&lockdown).await?;
    // render row
}
```

`DeviceInfo::fetch` reads the keys above directly, returning an `Option` per key (missing keys and wrong-typed values become `None`, so they don't fail the whole fetch).

### Read-on-demand

`device info <udid>` (CLI) and the Info side panel call `get_value` for all keys and pretty-print. Format:

```
DeviceName            Acme-iPad-07
ProductType           iPad13,4
ProductVersion        17.5.1
BuildVersion          21F90
SerialNumber          F2LXY9ABCDE
UniqueDeviceID        00008110-001234ABCD
ModelNumber           MP2F3LL/A
HardwareModel         J307AP
DeviceClass           iPad
ActivationState       Activated
IsSupervised          true
OrganizationName      Acme Corp
OrganizationMagic     7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f
...
```

### Verification (Phase 4)

After `set_cloud_configuration` + install, the enrollment loop checks the applied state in two ways: `wait_for_supervised_config` polls the MCInstall cloud configuration (authoritative on modern iOS), and `wait_for_supervised` polls lockdown `IsSupervised` as a fallback:

```rust
// src/enrollment/verify.rs
pub async fn wait_for_supervised(
    idev: &dyn Idevice,
    udid: &str,
    timeout: Duration,
) -> Result<bool, VerifyError> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        match probe(idev, udid).await {
            Ok(true) => return Ok(true),
            Ok(false) | Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    Ok(false)  // caller decides: success-with-warning vs failure
}

pub async fn wait_for_supervised_config(
    svc: &dyn MobileConfigServiceLike,
    timeout: Duration,
) -> Result<bool, VerifyError> { /* polls GetCloudConfiguration for IsSupervised */ }
```

`probe` opens a fresh lockdown handle and calls `get_value("IsSupervised")`; there is no `LockdownKey` enum. Default timeout: 30 seconds. On timeout: the device may have applied the cloud config but the lockdown cache is stale; a fresh handle per probe (and the cloud-config check) handles that.

---

## Errors

| Error | Cause | CLI exit |
|---|---|---|
| `GetValueUnknownKey` | Device returned a "GetProhibited" / "UnknownRequest" error for the key | 3 |
| `GetValueWrongType` | Returned plist value's type doesn't match what we expected (e.g. `IsSupervised` came back as a string) | 3 |
| `LockdownDisconnected` | Connection reset during the call | 3 |
| `Timeout` | Device didn't respond in time (rare; usually means device is locked) | 3 |

The hermetic tests provide canned responses for known UDIDs.

---

## Test fixtures (planned — not present yet)

`tests/fixtures/lockdown/` does not exist yet; the current tests build canned lockdown responses in code. A future fixture set would be:
- `paired-jailbroken-info.plist` — full DeviceInfo blob for a fake jailbroken-style iPad (testing; not real)
- `supervised-info.plist` — has `IsSupervised=true`, `OrganizationName`/`OrganizationMagic` populated
- `unactivated-info.plist` — `ActivationState=Unactivated`
- `recovery-info.plist` — missing several keys (because device is in Recovery, lockdownd isn't responding properly)

When added, tests would load these via the `MockLockdown` and verify the parser produces the right `DeviceInfo`.