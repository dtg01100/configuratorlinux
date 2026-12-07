# Spec 5 — Test strategy

**Status:** implementation-ready spec
**Authoritative for:** the test harness architecture, mock structure, fixture locations, hermetic-vs-real-device split, and CI configuration.
**Reference:** testing phases of every plan section (especially Phase 1's mock-behind-trait requirement).

---

## Goals

1. **`cargo test` is fast, hermetic, and runs in CI without a device.** Every test that doesn't explicitly need a physical device must pass on a CI worker with no USB, no usbmuxd, no network access.
2. **The implementation is testable.** No module is "real-world-only" because it has no seam. Every external dependency goes through a trait.
3. **Failures pinpoint the bug.** A failing test should make the developer say "oh, I see" without having to read 200 lines of test setup.
4. **Real-device verification happens on a maintainer's machine** at a known cadence (not per-PR). Failures there trigger bug reports, not PR-blockers.
5. **The production wire path is validated without hardware.** The mock-trait tests cover the layers above the socket; the virtual bench (below) covers the socket itself — the real binary, the real `ProdIdevice`, the real plist/TLS bytes — against a simulated device.

---

## Test layers

```
┌──────────────────────────────────────────────────────────────┐
│  Layer 4 — Real device (manual, monthly cadence)            │
│    • Host with usbmuxd + 1-2 iOS devices                     │
│    • Smoke run through the CLI subcommands                   │
│    • Outcome: "v0.X still works on a real iPad"              │
│    • Also the only layer that verifies the bench's *model*   │
│      of what a device actually does                          │
├──────────────────────────────────────────────────────────────┤
│  Layer 3.5 — Virtual bench (in CI, ~15 s)                    │
│    • tests/virtual_bench/: fake usbmuxd + lockdownd +        │
│      MCInstall on a Unix socket (TCP on Windows)             │
│    • Runs the REAL binary via USBMUXD_SOCKET_ADDRESS         │
│    • Pairing, TLS lockdown sessions, supervised enrollment    │
│    • Wire-format oracle on everything the app sends          │
├──────────────────────────────────────────────────────────────┤
│  Layer 3 — Mock device tests (in CI, fast)                   │
│    • `MockIdevice` records request/response sequences         │
│    • Exercises the same code paths as real device            │
│    • Used by Phase 1 (device info), Phase 4 (enrollment)     │
├──────────────────────────────────────────────────────────────┤
│  Layer 2 — Pure-logic tests (in CI, fastest)                 │
│    • Profile building (plist serialization)                 │
│    • Org JSON parse/validate                                 │
│    • Cert chain generation + fingerprint computation         │
│    • SkipSetupMapping lookup + edge cases                    │
│    • Cloud config payload assembly                           │
│    • Used by Phase 2, 3, 5                                   │
├──────────────────────────────────────────────────────────────┤
│  Layer 1 — Type/compile tests (in CI, free)                  │
│    • Schema-derived types refuse invalid input at compile    │
│      time where possible (e.g. newtype!() for UUIDs)         │
│    • `cargo build --tests` exercises the wiring              │
└──────────────────────────────────────────────────────────────┘
```

Most tests are Layer 2 (pure logic). Layer 3 (mock device) is for any code that touches `idevice` directly. Layer 3.5 (virtual bench) drives the compiled binary over the real socket protocol. Layer 1 (compile) is everywhere.

---

## The virtual bench (Layer 3.5)

`tests/virtual_bench/` contains a **simulated iOS device**: a Unix-socket
server that speaks the three protocols the production binary speaks, from
the far side.

- **usbmuxd** — the 16-byte-header plist protocol (`ListDevices`,
  `ReadPairRecord`, `ReadBUID`, `SavePairRecord`, `Connect`), with an
  in-memory pair-record store standing in for `/var/lib/lockdown`.
- **lockdownd** — length-prefixed plist frames (`QueryType`, `GetValue`,
  `StartSession`, `StartService`, `Pair`), upgraded to TLS after
  `StartSession` exactly like a real device (the client's
  `NoServerNameVerification` accepts the bench's self-signed cert).
- **MCInstall** — the `Escalate` → `EscalateResponse` →
  `ProceedWithKeybagMigration` → `InstallProfileSilent` conversation, plus
  `SetCloudConfiguration` / `GetCloudConfiguration` with the 14002
  already-supervised refusal and the `IsSupervised` flip.

The tests spawn the bench, set `USBMUXD_SOCKET_ADDRESS` to its socket, and
run **the compiled binary** (`CARGO_BIN_EXE_…`) as a subprocess. Nothing
between the process boundary and the wire is mocked: the same
`ProdIdevice`, the same `idevice` crate, the same CLI dispatch and exit
codes a script would see.

The bench listens on a Unix domain socket on Unix, because that is how
usbmuxd is reached there. On Windows `idevice` reaches usbmuxd over TCP, so
`Bench::spawn` binds an ephemeral localhost TCP port instead and the tests
point `USBMUXD_SOCKET_ADDRESS` at `127.0.0.1:<port>`; the same simulated
device serves either transport. `Bench::spawn_tcp` is available on every
platform, and `the_tcp_transport_carries_the_same_lifecycle` runs on Linux
too — so a failure specific to the Windows transport is reproducible on the
Linux box. Only `manual_gui_bench` (an explicit socket path for a GUI
session) remains `#[cfg(unix)]`. `scripts/check-windows.sh` cross-compiles
the suite for Windows from the Linux CI, but running it still needs a
Windows host.

### What it proves that Layer 3 cannot

The mock-trait tests assert on *calls* ("the orchestrator invoked
`set_cloud_configuration`"). The bench asserts on *bytes*: the saved pair
record must parse through the same `PairingFile` loader the lockdown path
uses (the save→read round trip a real daemon owns), the escalation
`SignedRequest` must be a real DER SignedData envelope, the installed
profile must carry the org's MDM `ServerURL`, and the `Pair` request's
`HostID` must be upper-case. Both real-hardware regressions this project
has already hit are pinned **cryptographically**: the bench validates the
pair record's certificate chain exactly as a device does before showing
the trust prompt — root genuinely self-signed and CA:TRUE, host and
device leaves signed by that root with CA:FALSE, and the device leaf
carrying the key the device advertised — and answers a bad chain with
`InvalidPairRecord`, the same refusal the real iPad7,11 gave the
`idevice` crate's broken chain. A `pairing_certs` regression fails `device
pair` against the bench, not on a maintainer's iPad.

### Device states the bench can be put into

| State | How | What it exercises |
|---|---|---|
| Fresh / unpaired | default | `unpaired` classification, `NotPaired` exit 3 |
| Trust pending → accept | `PairOutcome::AcceptAfterPending` | the 1 s Pair resend loop, escrow bag, record save |
| Trust denied | `PairOutcome::Denied` | exit 3 + "declined the trust prompt" |
| Never answered | `PairOutcome::NeverAnswered` | `--timeout` bounds the whole conversation |
| Paired, then locked | pair, then `Bench::set_locked(true)` | `locked` state (never `unpaired`), session refusal exit 3 |
| Supervised | after `SetCloudConfiguration` | `IsSupervised` flip, `OrganizationName`/`Magic` served from the applied config |
| Re-enroll | second `enroll run` | MCInstall 14002 → the cloud-config comparison path |
| Daemon up, nothing plugged in | `BenchConfig::empty()` | exit 4 + "usbmuxd is running and lists no iOS device" |

### Cross-validation with third-party clients

Nothing else in the iOS-tooling ecosystem ships a device simulator you
can validate against:

- **libimobiledevice** has no `tests/` directory at all (verified against
  the repo tree); its testing is manual, on hardware.
- **pymobiledevice3** has `tests/`, but they are real-device integration
  tests — `tests/conftest.py` provides a `service_provider` fixture that
  connects over USB / `--rsd` / `--tunnel` to an attached device.
- **the `idevice` crate** has only pure-logic unit tests, one of which
  (`pairing_file.rs`) actually reads `/var/lib/lockdown/test.plist` from
  the host and is not hermetic. It does ship `usbmuxd::server` — but that
  is a message *model* (request decoding + response building enums), not
  a runnable muxer.
- **Corellium's `usbfluxd`** redirects the usbmuxd socket at real or
  Corellium-VM devices; useful only if you have (virtual) hardware.

So the cross-validation that exists is the inverse: **run an independent
*client* against the bench.** `pymobiledevice3` (already the protocol
reference this project mirrors) honors `USBMUXD_SOCKET_ADDRESS`, and its
mux/lockdown implementations were written from the real wire — they
reject reply shapes a real daemon would never produce. That is exactly
what it found the first time it was pointed at the bench, in order:

1. `ListDevices` entries must carry `MessageType: "Attached"` (the
   `idevice` deserializer ignores it; pymobiledevice3 walks every entry
   as a device-state message).
2. Command replies (`Connect`, `SavePairRecord`, `Listen`) must carry
   `MessageType: "Result"`.
3. lockdownd replies must echo the `Request` field.
4. A keyless `GetValue` must return the full value map.

None of these were product bugs — the binary is the *client* and is
correct against the lenient parser it uses — but each was a fidelity gap
between the bench and a real device, i.e. exactly the kind of thing that
would let a bench test pass while real hardware behaves differently.
With them fixed, the deepest interop closes: `pymobiledevice3 lockdown
pair` pairs with the bench using **its own** certificate chain, and this
project's binary then opens a TLS lockdown session over the pair record
*pymobiledevice3* saved — two independent stacks agreeing on one device.

`./scripts/bench-crosscheck.sh` runs that whole chain; it exits 0 with a
skip message when `pymobiledevice3` isn't installed, so it stays out of
CI while being one command for anyone who wants the extra oracle.

### The manual GUI bench

The `manual_gui_bench` test (ignored by default) holds a bench open at
`$VBENCH_SOCKET` (default `/tmp/vbench/usbmuxd.sock`) so the **GUI** can be
validated the same way — Devices table, Pair button, Enrollment stepper —
with no device on the bench:

```sh
cargo test --test virtual_bench manual_gui_bench -- --ignored &
USBMUXD_SOCKET_ADDRESS=/tmp/vbench/usbmuxd.sock cargo run
```

### What the bench deliberately does NOT prove

The bench implements *our model* of what a device does. It cannot catch
Apple changing lockdownd's behaviour (protocol drift on the device side),
and its pair-chain check covers the properties this repo has verified a
real device enforces — signature-level rejection of anything else
(timing windows, extension quirks, alg-suite restrictions beyond
sha256WithRSA) still belongs to hardware. Those remain Layer 4's job —
which is why the monthly real-device smoke stays on the calendar: it
validates the model the bench is built on.

---

## Mock layer (Layer 3)

### Trait definitions

```rust
// src/device/idevice_trait.rs

#[async_trait]
pub trait Idevice: Send + Sync {
    fn usbmuxd(&self) -> &dyn UsbmuxdClient;
    fn lockdown(&self, udid: &str) -> Pin<Box<dyn Future<Output = Result<Box<dyn LockdownClient>, DeviceError>> + Send + '_>>;
}

pub trait UsbmuxdClient: Send + Sync {
    fn list_devices(&self) -> Result<Vec<String>, DeviceError>;
    fn connect(&self, udid: &str, port: u16) -> Result<Box<dyn Read + Write + Send>, DeviceError>;
}

#[async_trait]
pub trait LockdownClient: Send + Sync {
    async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError>;
    async fn start_service(&self, name: &str) -> Result<Box<dyn MobileConfigServiceLike>, DeviceError>;
    async fn pair(&self) -> Result<Vec<u8>, DeviceError>;  // returns pair record
}

#[async_trait]
pub trait MobileConfigServiceLike: Send + Sync {
    async fn get_cloud_configuration(&self) -> Result<Option<plist::Dictionary>, DeviceError>;
    async fn set_cloud_configuration(&self, payload: plist::Dictionary) -> Result<(), DeviceError>;
    async fn escalate(&self, keybag_path: &Path) -> Result<(), DeviceError>;
    async fn install_profile(&self, payload: &[u8]) -> Result<(), DeviceError>;
    async fn install_profile_silent(&self, keybag_path: &Path, payload: &[u8]) -> Result<(), DeviceError>;
}
```

Production impls delegate to `idevice` crate. Test impls (`MockIdevice`, `MockLockdown`, `MockMobileConfigService`) live in `src/device/mock.rs` behind `#[cfg(test)]`.

### Mock patterns

Three styles, used where they fit:

1. **Recording mock** — captures all calls + arguments. Tests assert on the recorded calls.

   ```rust
   #[derive(Default)]
   struct RecordingLockdown {
       calls: Mutex<Vec<String>>,
       canned_responses: HashMap<String, plist::Value>,
   }

   #[async_trait]
   impl LockdownClient for RecordingLockdown {
       async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError> {
           self.calls.lock().unwrap().push(format!("get_value:{key}"));
           self.canned_responses.get(key).cloned().ok_or(DeviceError::UnknownKey)
       }
   }
   ```

2. **Sequence mock** — script-driven; each call consumes the next canned response, returns scripted errors in order.

   ```rust
   struct SequencedMock {
       script: Vec<MockResponse>,
   }

   enum MockResponse {
       Ok(plist::Value),
       Err(DeviceError),
       Then(Box<dyn FnOnce() -> MockResponse>),
   }
   ```

3. **Realistic mock** — implements behavior (e.g. `IsSupervised` flips to `true` after `set_cloud_configuration`), no script. Used when the test wants to verify "this sequence of operations produces this state."

---

## Fixture organization

```
tests/
├── fixtures/
│   ├── orgs/                  # org JSON files (see org-json-schema spec)
│   │   ├── valid-minimal.json
│   │   ├── valid-full.json
│   │   └── invalid-*.json
│   ├── profiles/              # .mobileconfig files (binary plist)
│   │   ├── valid-basic.mobileconfig
│   │   └── invalid-*.mobileconfig
│   ├── cloud_config/          # binary plist dicts
│   │   └── valid-minimal.bin
│   ├── lockdown/              # plist responses
│   │   ├── paired-info.plist
│   │   └── supervised-info.plist
│   ├── certs/                 # PEM certs + keys
│   │   ├── test-root.pem
│   │   ├── test-root.key
│   │   ├── test-intermediate.pem
│   │   └── test-intermediate.key
│   └── cli/                   # JSON outputs of CLI subcommands (golden)
│       ├── device-list.json
│       ├── org-list.json
│       └── enroll-run-success.json
└── integration/               # tests that span multiple modules (still in CI)
    ├── enrollment_smoke.rs
    ├── profile_install_smoke.rs
    └── cli_json_roundtrip.rs
```

Fixtures are committed. Adding a fixture requires a PR review (just like adding a function).

---

## What each test verifies

### Pure-logic tests (Layer 2)

| Test | Verifies | Notes |
|---|---|---|
| `org::Org::validate` | Schema validation rules | Loads each `tests/fixtures/orgs/invalid-*.json`; asserts `OrgError::Invalid` with the specific reason |
| `org::Org::validate` (positive) | Accepts valid files | `valid-minimal.json`, `valid-full.json` |
| `profile::ProfileBuilder::build_bytes` | `.mobileconfig` plist structure | Round-trips with a golden fixture |
| `cloud_config::CloudConfigPayload::to_bytes` | Cloud config plist | Same |
| `keychain::generate_chain` | rcgen produces valid chain | `openssl verify -CAfile root.pem intermediate.pem` succeeds |
| `keychain::fingerprint` | SHA-256 matches expectation | Known test vectors |
| `skip_setup::map` | Every kebab-case resolves | Valid against |
| `skip_setup::map` (negative) | Unknown kebab returns Err | |

### Mock-device tests (Layer 3)

| Test | Verifies | Notes |
|---|---|---|
| `device::list_devices` | Parses usbmuxd response | MockUsbmuxd returns fixed UDID list |
| `device::get_info` | Composes lockdown keys into DeviceInfo | MockLockdown returns canned values |
| `enrollment::run` (full path) | `set_cloud_configuration` + `install_profile_silent` + verify | Sequence mock asserts on bytes sent |
| `enrollment::run` (AlreadyPresent) | Reads back + verifies match | Mock returns AlreadyPresent, then canned config |
| `enrollment::run` (BrokenPipe) | Reconnects + re-verifies | Multi-call mock |
| `enrollment::verify` | Polls `IsSupervised` until true | Mock flips state after N calls |
| `enrollment::escalate` (signature) | Keybag signature matches test vector | Generate challenge → assert signature bytes |

### Integration tests (still in CI)

| Test | Verifies | Notes |
|---|---|---|
| `integration::enrollment_smoke` | End-to-end orchestrator using mocks | Run a complete `enroll run` against all mocks; verify result struct |
| `integration::cli_json_roundtrip` | Every CLI subcommand's `--json` output | Golden JSON comparison; if format changes, the diff is the change description |
| `integration::profile_install_smoke` | Build a profile, install via mock, verify bytes | Full Phase 4 path minus the device |

### Real-device tests (Layer 4, manual)

These are manual procedures; no tracked script automates them.

| Cadence | Procedure |
|---|---|
| Monthly | On a paired iPad, run `device list` → `org create` → `enroll init` → `enroll run` → `enroll status` and confirm each step against the device. |
| Per release | On a disposable device, run the Erase restore path end to end (Update remains unvalidated). Linux only in this build. |
| Per release | Repeat the enrollment smoke on a Windows host with Apple Mobile Device Support installed. |

Record the outcome with the release notes. If a run fails, file a bug.

---

## Test naming and structure

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{RecordingLockdown, fixture_path};

    #[test]
    fn validates_minimal_org() {
        let json = std::fs::read(fixture_path("orgs/valid-minimal.json")).unwrap();
        let org: Org = serde_json::from_slice(&json).unwrap();
        org.validate().expect("minimal org should be valid");
    }

    #[test]
    fn rejects_invalid_mdm_url_scheme() {
        let json = std::fs::read(fixture_path("orgs/invalid-mdm-url.json")).unwrap();
        let org: Org = serde_json::from_slice(&json).unwrap();
        assert!(matches!(org.validate(), Err(OrgError::InvalidMdmUrlScheme(_))));
    }
}
```

Conventions:
- Test names start with a verb: `validates_…`, `rejects_…`, `parses_…`, `round_trips_…`, `skips_when_disabled_…`
- One assertion per test where it makes sense (split long tests rather than chain assertions)
- Fixture paths come from `test_helpers::fixture_path(<name>)` — relative to `tests/fixtures/`
- Async tests use `#[tokio::test]` (the runtime is already in our deps)

---

## CI configuration

`scripts/ci.sh` (Linux) and `scripts/ci.ps1` (Windows) — see Phase 0 Task 0.7 of the implementation plan. Both run:

```
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
cargo build --release
```

### Test parallelism

`cargo test` defaults to one test per CPU. CI workers have 2-4. The mock-device tests are the slowest (each ~10ms; 100 of them = 1s). Pure-logic tests are microseconds.

If a test layer becomes slow enough to matter (~minutes), we'll add `cargo nextest` for sharding. Not now.

### Coverage

`cargo-llvm-cov` produces coverage reports. Run locally with:

```
cargo llvm-cov --html --open
```

Targets (informal, not blocking):
- `src/org_store.rs`, `src/org.rs`: 100% (data integrity matters)
- `src/keychain.rs`: 100% (cert math)
- `src/skip_setup.rs`: 100% (every kebab case covered)
- `src/enrollment/`: ≥90% (some branches only hit by real device errors)
- `src/ui/`: smoke only (UI test value is low; the CLI round-trips are the contract)

---

## What we explicitly do NOT test in CI

- **The device side of the wire.** The virtual bench runs our full
  production path against *our model* of a device; it cannot catch Apple
  changing lockdownd, or a device rejecting a chain the bench happily
  records. Real iOS hardware stays Layer 4 (maintainer's machine, monthly).
- **GUI rendering.** egui's own tests cover the framework. Our App/Screens code is too thin to be worth a UI snapshot test. The one GUI-adjacent device flow (the Devices/Enrollment screens against a live device) has a manual bench recipe (`manual_gui_bench`, above) rather than a screenshot harness.
- **Packaging bundles.** `cargo-packager` is tested upstream; we verify our `packager.toml` config parses locally before release.
- **Cross-compile.** CI workers don't have all targets. Per-target `cargo check --target <triple>` runs on a real device smoke host before release.

---

## Test fixtures: how to add one

1. Determine the layer: pure data → `tests/fixtures/<area>/<name>.{json,plist,pem}`; mock behavior → `src/device/mock.rs` adds a constructor.
2. Add the file.
3. Reference it in a test via `fixture_path(<area>/<name>)`.
4. If the fixture is a "golden" output (CLI JSON, profile bytes), the PR description must explain what change in the code necessitated the new fixture.

---

## Hermetic-test tooling

The crate has a single `dev-dependency` for tests:

```toml
[dev-dependencies]
tempfile = "3"
```

For golden-file comparison we use `insta` (snapshot testing) — added as dev-dep in Phase 0:

```toml
[dev-dependencies]
tempfile = "3"
insta = "1.40"
```

`insta` produces review-friendly snapshots. When intentional changes break snapshots:

```
INSTA_UPDATE=always cargo test
# review the .snap.new files
git add tests/snapshots/
```

Snapshots land in `tests/snapshots/` and are committed.