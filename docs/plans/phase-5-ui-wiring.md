# Phase 5 — UI screen wiring (detailed)

**Status:** implementation-ready
**Builds on:** Phases 1, 2, 3, 4 (every backend module has CLI subcommands; the GUI wraps them). The GUI itself can be implemented incrementally — the empty versions of each screen can land before the full backends exist.
**Specs referenced:** [cli-reference.md](../specs/cli-reference.md) (every GUI button calls one CLI subcommand internally), `docs/ui/mockup.html` (visual reference).

**Goal recap:** all screens functional (five at the time of this plan; Firmware was added later), every action gated by `Capability::is_available`. No fake buttons. The existing `src/capabilities.rs` enum is the source of truth — both GUI and CLI read from it.

---

## Architectural rule

> **The GUI is a thin shell over the CLI.** Every action the GUI can perform is one `configuratorlinux <subcommand>` invocation. The GUI never calls `OrgStore`, `MobileConfigService`, `ProfileBuilder`, etc. directly. This makes the CLI the implementation and the GUI a front-end — and tests for both sides come from the same `--json` outputs (per `cli-reference.md`).

In practice: the GUI subprocesses `configuratorlinux … --json` and parses the JSON output. For long-running ops (enrollment), the GUI subprocesses the CLI and reads structured progress events from its stderr.

---

## Task 5.1: Capability table rewire

**Files:** Modify `src/capabilities.rs`; Modify `src/app.rs`.

**Step 1:** Rewrite `Capability::is_available` to actually probe:

```rust
// src/capabilities.rs
pub fn is_available(cap: Capability) -> bool {
    match cap {
        Capability::EnumerateDevices => usbmuxd_reachable(),
        Capability::PairDevice => usbmuxd_reachable(),
        Capability::DeviceInfo => /* cached pair state */,
        Capability::AfcBrowse => /* cached pair state */,
        Capability::SyslogTail => /* cached pair state */,
        Capability::RestartDevice => /* cached pair state */,
        Capability::EnterRecovery => /* cached pair state */,
        Capability::Supervise => usbmuxd_reachable() && has_org_with_chain(),
        Capability::EnrollMdm => Capability::is_available(Capability::Supervise),
        Capability::StoreWifiProfile => false,   // not in v1
        Capability::EraseSupervision => false,   // not in v1
    }
}
```

**Step 2:** Tests mock `usbmuxd_reachable` and `has_org_with_chain` to return true/false.

**Commit:** `feat(capabilities): real is_available probes against runtime state`

---

## Task 5.2: Background-task infra in `src/app.rs`

**Files:** Modify `src/app.rs`.

**Step 1:** Add a `tokio::runtime::Runtime` field to `App` and helper:

```rust
fn spawn<F, T>(&self, fut: F) -> tokio::task::JoinHandle<T>
where F: std::future::Future<Output = T> + Send + 'static, T: Send + 'static
{ self.runtime.spawn(fut) }
```

**Step 2:** Add a `Messages` channel:

```rust
enum AppMessage { OrgList(Vec<Org>), DeviceList(Vec<DeviceSummary>), Toast(ToastKind, String), /* ... */ }
```

**Step 3:** Tests: spawn a task that sends a message, verify the receiver gets it.

**Commit:** `feat(ui): background-task runtime + message channel`

---

## Task 5.3: Devices screen — full implementation

**Files:** Modify `src/ui/devices.rs`.

**Step 1:** Replace the placeholder with:

- Polls every 2s via a background task: `tokio::spawn(async { loop { let devices = list_devices(&prod_idevice).await?; app_msg.send(...); sleep(2s).await; } })`
- Renders the table from `docs/ui/mockup.html`
- Action buttons enabled iff `Capability::is_available(<X>)`

**Step 2:** Headless test: build an `App` with a mock idevice, render the Devices panel, assert it contains the right rows.

**Commit:** `feat(ui): Devices screen polls and renders full state`

---

## Task 5.4: Devices screen — Info / AFC / Syslog / Restart actions

**Files:** Modify `src/ui/devices.rs`.

**Step 1:** Each action button triggers a CLI subprocess (or directly invokes the corresponding function — both paths acceptable; choose direct-invocation for performance):

- `Info` → opens the Info side panel showing every key from the lockdown-keys spec
- `AFC` → opens a side panel with the AFC path browser (Phase 1's `device afc ls`)
- `Syslog` → opens a streaming log pane (Phase 1's `device syslog`)
- `Restart` → confirm modal → restart

**Step 2:** Per-action headless test where applicable.

**Commit:** `feat(ui): Devices screen per-row actions`

---

## Task 5.5: Orgs screen — full implementation

**Files:** Modify `src/ui/orgs.rs`.

Already partially wired in Phase 2 Task 2.10-2.12. Add:

- Polls `OrgStore::list()` every 5s (org changes are rare; no need for 2s)
- Cert status indicator per card (Phase 3's enrollment::init result)

**Step 1: Implement.**

**Step 2: Tests + manual verification.**

**Commit:** `feat(ui): Orgs screen polls and renders cert status`

---

## Task 5.6: Enrollment screen — full implementation

**Files:** Modify `src/ui/enrollment.rs`.

Per `docs/ui/mockup.html` (the Enrollment tab).

**Step 1:** Implement:
- Org selector (dropdown of all orgs)
- Device selector (dropdown of all paired devices)
- 4-step stepper (Pair → Push → Verify → MDM enroll) — state per step (pending / active / done / failed)
- Run button calls `enrollment::run` in a background task
- Live log pane receives progress events
- Recent enrollments table (read from a small SQLite-like sidecar or just the log file)

**Step 2:** Headless test: mock enrollment::run, drive the screen through completion.

**Commit:** `feat(ui): Enrollment screen full wiring`

---

## Task 5.7: Profiles screen — full implementation

**Files:** Modify `src/ui/profiles.rs`.

Per `docs/ui/mockup.html` (the Profiles tab).

**Step 1:** Implement:
- Org selector
- List of `.mobileconfig` files in `~/Downloads/` (or whatever path we saved to)
- For now: each profile is its own file at a known location; we list them by glob
- Open button → `xdg-open <path>` on Linux / `start <path>` on Windows
- Rebuild button → if cert chain has changed, regenerate the file

**Step 2:** Tests + manual verification.

**Commit:** `feat(ui): Profiles screen lists + opens + rebuilds profiles`

---

## Task 5.8: About screen — full implementation

**Files:** Modify `src/ui/about.rs`.

Per `docs/ui/mockup.html` (the About tab).

**Step 1:** Implement:
- Versions: hardcoded + read from `Cargo.toml` (via `env!("CARGO_PKG_VERSION")`)
- Capabilities: live via `Capability::is_available`
- State locations: read from `OrgStore::from_xdg()` config dir

**Step 2:** Tests: each section renders.

**Commit:** `feat(ui): About screen versions + capabilities + state locations`

---

## Task 5.9: Capability gating in GUI

**Files:** Modify `src/ui/*`.

**Step 1:** Centralize: every action button checks `if Capability::is_available(...)` before rendering as enabled. If false, render disabled with a hover tooltip explaining why.

```rust
let can_pair = Capability::is_available(Capability::PairDevice);
ui.add_enabled(can_pair, egui::Button::new("Pair"))
    .on_hover_text(if can_pair { "Pair this device" } else { "Pair unavailable: usbmuxd not running" });
```

**Step 2:** Tests: with capabilities stubbed to false, buttons render disabled.

**Commit:** `feat(ui): capability gating on every action button`

---

## Task 5.10: Toast notifications

**Files:** Modify `src/ui/toast.rs` (new).

**Step 1:** Implement a small toast component:

```rust
pub fn show_toast(ctx: &egui::Context, kind: ToastKind, text: &str) {
    // egui::Window::new("toast") at top-right, auto-dismiss after 5s
}
```

**Step 2:** Wire from `AppMessage::Toast`.

**Commit:** `feat(ui): toast notifications for CLI subprocess results`

---

## Task 5.11: Confirm modals (Delete org, Restart device, etc.)

**Files:** Modify `src/ui/confirm.rs` (new).

**Step 1:** Implement a generic confirm modal:

```rust
pub fn show_confirm(ctx: &egui::Context, title: &str, body: &str, on_yes: impl FnOnce()) -> bool
```

Returns true if the user clicked Yes; the closure runs.

**Step 2:** Replace every "are you sure?" prompt with this.

**Commit:** `feat(ui): generic confirm modal`

---

## Task 5.12: Empty-state variants

**Files:** Modify `src/ui/*.rs`.

The mockup currently shows populated state. Empty-state variants are the next thing Phase 5 needs.

**Step 1: Implement empty states** per `docs/flows/README.md` §0.1:

- Devices: "No devices connected. Plug in an iOS device."
- Orgs: "No orgs yet. Click + New org to get started."
- Enrollment: "Pick an org and connect a device to begin."
- Profiles: "Build a profile from the Orgs screen first."

**Step 2: Add a fixture-driven render test** for each empty state.

**Commit:** `feat(ui): empty-state variants for every screen`

---

## Task 5.13: First-run launcher

**Files:** Modify `src/main.rs`.

**Step 1:** When the user invokes `configuratorlinux` with no args:

- If `OrgStore::list()` returns empty → show the Orgs screen with the empty-state modal already open
- Else → show the last-viewed screen

**Step 2:** Tests.

**Commit:** `feat(ui): first-run shows Orgs screen with New-org modal open`

---

## Task 5.14: Headless render tests using `egui_kittest` or manual inspection

**Files:** Modify `tests/ui/`.

**Step 1:** Use `egui_kittest` (pure Rust egui test harness) to assert render output:

```rust
#[test]
fn devices_screen_renders_known_state() {
    let mut harness = Harness::new(|ctx| devices::panel(ctx, &mock_state()));
    harness.run();
    harness.fit_size();
    assert!(harness.query_by_label("Acme-iPad-07").is_some());
}
```

(If `egui_kittest` isn't suitable, fall back to screenshot-comparison via `egui::Context::run` + image diff.)

**Step 2:** One test per screen.

**Commit:** `test(ui): headless render test per screen`

---

## Phase 5 acceptance

- All Phase 5 unit + UI tests pass on CI
- `cargo run` (no args) launches the GUI
- First-run: Orgs screen visible, "+ New org" modal auto-opens
- Empty states render correctly
- All action buttons gated by capability state
- Manual verification on a real device: plug in iPad, see it appear in Devices screen within 2s, pair, see it go green, navigate to Enrollment, run enrollment, see the stepper advance and the device become supervised
- Disabled buttons have hover tooltips explaining why
- Toasts appear for CLI subprocess results

When all acceptance boxes are checked, Phase 5 → done.