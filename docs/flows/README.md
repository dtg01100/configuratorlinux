# User Flows — `configuratorlinux`

This document enumerates every user-facing flow in the tool. Each flow has:
- **Trigger** — what starts it
- **Prerequisites** — what must already be true
- **Steps** — what the user does / what the system does
- **Success state** — what the user sees when it works
- **Error states** — known failure modes and how the user recovers

Key flows have visual diagrams in [`index.html`](./index.html). Flows the user
hits once or rarely are described in prose only.

---

## 0. Setup & first-run

### 0.1 — First launch (no orgs, no devices)

**Trigger:** user runs `configuratorlinux` for the first time on a fresh install.
**Prerequisites:** `usbmuxd` running on Linux; iTunes / Apple Mobile Device Support
installed on Windows.

**Steps:**
1. App starts. `Capabilities` table queries `usbmuxd` reachability, `idevice` library
   version, MDM URL health.
2. Top bar shows chips: `usbmuxd` (green/yellow/red), `idevice 0.1.65` (green),
   MDM URL (yellow/red).
3. Empty state on every screen:
   - **Devices:** "No devices connected. Plug in an iOS device."
   - **Orgs:** "No orgs yet. Click + New org to get started."
   - **Enrollment:** Targets panel disabled; "Pick an org and connect a device to begin."
   - **Profiles:** empty table with hint "Build a profile from the Orgs screen first."
   - **About:** full state, shows config dir paths.

**Success state:** user understands the app is running and what to do next.
**Error states:**
- `usbmuxd` chip red → user installs `usbmuxd` (Linux) or iTunes (Windows);
  restart the app.
- MDM URL chip red → user updates config (out of scope for v1).

### 0.2 — Set up a fresh org + supervised device

The end-to-end first-run happy path. This is the journey that gets a new device
into the user's MDM.

**Trigger:** user wants to supervise a fresh device into their MDM.
**Prerequisites:** device plugged in, `usbmuxd` running, host has at least one
publicly reachable MDM URL.

**Steps:**
1. **Orgs screen** → click `+ New org` → modal asks for name + MDM URL
   (plus optional notes and contact info) → submit.
   New org card appears with cert-chain status amber ("not generated").
2. **Orgs screen** → click `Generate cert chain` on the new org. `enroll init --org <id>`
   runs in the background. ~1–2 seconds. Cert chain status turns green.
3. **Orgs screen** → click `Build profile`. File save dialog → user picks location →
   `.mobileconfig` written. Toast "Profile built: /path/to/<org>-<date>.mobileconfig".
4. **Devices screen** → new device shows in the table as `unpaired` →
   click `Pair` → trust dialog appears on the device → user taps Trust + enters
   passcode → row turns `paired` (~3 seconds).
5. **Enrollment screen** → org selector (defaults to the only org) + device
   selector (defaults to the only paired device) → click `▶ Run enrollment`.
   Stepper advances through Pair → Push → Verify → MDM enroll. Live log scrolls.
6. **Devices screen** → device row gains a green dot indicating supervised.

**Success state:** device is supervised and enrolled in MDM. Total time ~30s.

**Error states:**
- 0.2.4 pairing rejected on device → row stays unpaired, toast "User rejected
  pairing on <name>" with a hint to try again.
- 0.2.5 enrollment fails at push step → live log turns red, stepper stops at
  "Push cert + profile" with status `failed`. User can re-run.
- 0.2.5 MDM enroll step fails (server unreachable) → toast "MDM unreachable";
  device is supervised but not MDM-enrolled. User can retry enrollment without
  re-supervising.

---

## 1. Device flows

### 1.1 — Auto-discover connected devices

**Trigger:** app start; every 2 seconds while Devices screen is visible.
**Prerequisites:** `usbmuxd` running.
**Steps:**
1. App polls `idevice::usbmuxd::UsbmuxdClient` for connected devices.
2. New device appears as a row in the table (state `unpaired`).
3. Disconnected device row is removed (or marked `gone` if it disappears
   mid-session — see 1.3).
**Success state:** table matches physical reality within ~2s.
**Errors:** `usbmuxd` not running → table shows "usbmuxd unreachable" banner
with a `Retry` button.

### 1.2 — Pair a new device

**Trigger:** user clicks `Pair` on an unpaired row in Devices.
**Steps:**
1. App runs the lockdown `Pair` handshake in-process (the `idevice`
   crate's `LockdownClient::pair`) — no helper process.
2. iOS shows the "Trust This Computer?" dialog with Passcode entry.
3. User taps Trust + enters passcode on the device.
4. The pairing record is stored through usbmuxd → row state changes to
   `paired`.
**Errors:**
- User taps Don't Trust → the device rejects the request → row stays
  unpaired, toast "Pairing rejected on device". User can re-trigger.
- Device times out (no tap) → the handshake times out after 120s → row
  stays unpaired, toast "Pairing timed out".
- Wrong passcode → user re-tries on device.

### 1.3 — Device unplugs mid-session

**Trigger:** USB cable unplugged.
**Steps:**
1. Polling detects device gone within 2s.
2. Row is removed from the table.
3. If the device was the active selection in Enrollment, the org selector
   clears and the Run button is disabled.
4. If enrollment was running, it's aborted with error "Device disconnected".
**Errors:** none expected; this is normal operation.

### 1.4 — View device info

**Trigger:** user clicks `Info` on a paired row.
**Steps:** side panel opens with all `lockdown` keys: DeviceName, ProductType,
ProductVersion, BuildVersion, SerialNumber, UDID, ModelNumber, HardwareModel,
DeviceClass, ActivationState, SupervisionState (false → not supervised, true →
supervised). Close button collapses panel.

### 1.5 — Browse device filesystem (AFC)

**Trigger:** user clicks `AFC` on a paired row.
**Steps:** the side panel lists `/` read-only over `com.apple.afc`
(`ReadDir` names plus a `GetFileInfo` stat per entry). Out of scope: writing,
uploading, path navigation beyond the root listing, file preview. The CLI
twin is `device afc ls <udid> <path> [--json] [--recursive]`. A listing that
fails toasts the AFC error instead of leaving the panel silently empty;
a stat the device does not answer leaves the bare name.

### 1.6 — Tail device syslog

**Trigger:** user clicks `Syslog` on a paired row.
**Steps:** the `com.apple.syslog_relay` stream connects and lines append
live to the bounded side panel (most recent 500 kept). There is no filter
control in the GUI — filtering is a CLI feature (`device syslog <udid>
[--filter <substring>]… [--no-color]`, repeatable and ANDed). Closing the
panel (or the device dropping the relay) ends the tail; a device-side
failure toasts. Lines are reassembled across reads from the relay's
`<line>\n\0` framing.

### 1.7 — Restart device

**Trigger:** user clicks `Restart` on a paired row.
**Steps:** confirmation modal "Restart <name>? The device will reboot."
Confirm → MCInstall `RestartDevice` is sent → the device drops off the
service socket as it goes down, which counts as success → the app toasts
and refreshes the device list. A device-side rejection toasts the error
instead. The CLI twin is `device restart <udid> --yes [--json]` (refuses
exit 2 without `--yes`).

### 1.8 — Enter recovery

**Trigger:** user clicks `Recovery` on a paired, non-recovery row.
**Steps:** confirmation modal "Enter recovery?" → the lockdown
`EnterRecovery` request is sent → the device acks (the success signal),
reboots into recovery, and drops the session → the app toasts and
refreshes the device list. The CLI twin is
`device recovery <udid> --yes [--json]` (refuses exit 2 without `--yes`).
There is no "exit recovery" action: a device already in recovery shows no
Recovery button, and leaving recovery after a cancelled or failed restore
still means reconnecting the device and using a host tool that can drive
iBoot (for example libirecovery or idevicerestore), or running the restore
again. Entering DFU still requires the user to do it physically before a
host tool can act on the device.

### 1.9 — Check / download / restore firmware

**Trigger:** user opens the `Firmware` screen, picks a device, and clicks
`Check firmware`.

**Prerequisites:** a paired device; an IPSW file chosen (or downloaded from the
catalog first); a work directory the restore may write to.

**Steps:**
1. `Check firmware` reads the device's `BoardId` / `HardwarePlatform` /
   `HasSiDP` / `IsSupervised` over lockdown, looks the compatible builds up in
   the public ipsw.me catalog, and reports which builds match. Every device
   read is a `GetValue` — this step never writes to the device.
2. If nothing is downloaded yet, the catalog rows offer `Download`. A download
   streams into `<name>.ipsw.<run>.part` and is renamed into place only after
   its SHA-256 matches the catalog entry; a catalog row without a digest is
   refused and the partial is deleted. A download in flight can be cancelled
   from its row — the cancel is raced against the chunk read, so it lands even
   if the server has stalled — and the partial is deleted rather than kept,
   because a download does not resume. The catalog entry's URL must be https;
   a non-https or unparseable one is refused before any request is made, and a
   build whose digest is not 64 hex characters fails the catalog parse rather
   than being offered for a 12 GB fetch it could never pass.
3. With an IPSW selected, `Check firmware` parses `BuildManifest.plist`,
   compares board / chip against the device, and paints a pass/fail
   report with one line per check.
4. `Restore` / `Erase` are enabled on `main` and in `v0.2.0` for
   `RestoreBehavior::Erase` only. One full destructive
   restore was validated on an iPad12,1 (2026-12-03): preflight, TSS, iBEC,
   restore ramdisk, `restored`,
   StartRestore, a 7,717,519,360-byte ASR at 100%, and reboot into
   27.2.1/24B156, ending at Setup Assistant (`Unactivated`; `BrickState true`
   at the Hello screen). `RestoreBehavior::Update` (super-restore, preserve
   data) is not validated and remains disabled/unreachable because its preboard
   stashbag handshake is not implemented. On Windows the capability is `false`;
   WinUSB must be bound to the recovery-mode device manually. The GUI is the
   only surface; there is no CLI firmware verb. A restore extracts the filesystem image into the work dir and
   deletes it when the restore ends, whatever the outcome; a failing teardown
   (`set_autoboot`/`reboot`) is a line in the live log, not silence.

**Success state:** a green report listing every check, and a downloaded file
whose digest matched.

**Error states:** no device selected → the report explains that; unknown board →
reported as a dead end (not an endless "looking up…"); download failure → a row
in the Downloads list plus a toast; digest mismatch → the `.part` is deleted and
the row reports the mismatch.

---

## 2. Org flows

### 2.1 — Create org

**Trigger:** user clicks `+ New org`.
**Steps:** modal with name + MDM URL, plus optional notes and contact
info (address / phone / email). Submit creates
`~/.config/configuratorlinux/orgs/<uuid>.json`. New org card appears with cert
chain status amber.

### 2.2 — List orgs

**Trigger:** user navigates to Orgs screen.
**Steps:** reads every file in `~/.config/configuratorlinux/orgs/`, parses JSON,
renders cards. Capability: `ManageOrgs` (always available).

### 2.3 — View org details

**Trigger:** user clicks an org card (or card is already expanded on the Orgs
screen — it's always expanded in v1).
**Steps:** shows name, UUID, MDM URL, cert chain status, profile history, action
buttons. Edit is out of scope v1 (delete + recreate instead).

### 2.4 — Generate supervision cert chain

**Trigger:** user clicks `Generate cert chain` on an org card with amber status.
**Steps:** `rcgen` generates root CA (10-year validity) + intermediate (1-year)
signed by root. Writes PEM files to `~/.config/configuratorlinux/supervision/<uuid>/`.
Card status turns green. Capability: `Supervise`.

### 2.5 — Build .mobileconfig

**Trigger:** user clicks `Build profile` on an org card with green cert status.
**Steps:** file save dialog (defaults to `~/Downloads/<org-name>-<date>.mobileconfig`).
`plist` crate writes the payload (MDM enrollment + skip-pane + supervision cert
reference). Toast on success. The profile also appears in the Profiles screen.

### 2.6 — Delete org

**Trigger:** user clicks `Delete` on an org card.
**Steps:** confirmation modal: "Delete org '<name>'? This removes the org JSON
**and** its supervision cert chain. Devices supervised under this org will become
orphaned." Confirm → org JSON + supervision dir removed. Card disappears.
Capability: `ManageOrgs`.

---

## 3. Enrollment flows

### 3.1 — Run enrollment on a paired device

**Trigger:** user picks org + device on Enrollment screen, clicks `▶ Run enrollment`.
**Prerequisites:** device paired; org has cert chain; org has a built profile
(profile can be auto-built as part of the run if missing — see 3.1a).
**Steps:**
1. Stepper: step 1 (Pair) → marked done (already paired).
2. Step 2 (Push cert + profile) becomes active. Live log: `→ handshake`,
   `✓ lockdown paired`, `→ reading SupervisionState`, `SupervisionState = false`,
   `→ pushing root.pem + intermediate.pem`, `✓ cert chain accepted`,
   `→ pushing <profile>.mobileconfig`.
3. The app installs the profile silently through MCInstall
   (`install_profile_silent`); there is no on-device Install prompt to tap.
4. Step 3 (Verify supervised) becomes active. App polls `lockdown`'s
   `SupervisionState` key — expect `true` within ~5s.
5. Step 4 (MDM enroll) becomes active. Device reaches out to MDM server
   automatically. App polls MDM enrollment status from server (or accepts
   that this is the device's responsibility).
6. Final state: stepper all green, recent-enrollments row added to bottom table.

**Success state:** device supervised + MDM-enrolled.
**Errors:**
- 3.1.2 cert chain push rejected → step 2 marked failed with red status, log
  explains. User can re-run.
- 3.1.2 the silent profile install is refused → step 2 marked failed, log
  names the MCInstall error. User re-runs.
- 3.1.4 verification timeout (SupervisionState stays `false` after 30s) → step 3
  marked failed. User re-runs.
- 3.1.5 MDM server unreachable → step 4 marked warning (not failed). Device is
  supervised but not MDM-enrolled. User can retry MDM enrollment without
  re-supervising (separate flow: 3.2).

### 3.1a — Auto-build profile as part of enrollment

**Trigger:** enrollment runs and the org has no `.mobileconfig` yet.
**Steps:** same as 3.1, but before step 2, the app calls `profile build --org <id>`
internally with a temp path. The temp profile is then pushed. No toast for the
build; the resulting profile still appears in the Profiles screen.

### 3.2 — Re-enroll a supervised device into MDM (without re-supervising)

**Trigger:** device is already supervised but MDM enrollment is missing or
expired. User picks org + device, clicks `▶ Run enrollment`.
**Steps:** same as 3.1 but step 2 skips cert push (already done), step 3 is
already passing. Only step 4 (MDM enroll) runs.

### 3.3 — Cancel enrollment mid-run

**Trigger:** user clicks `Aborted` button during 3.1 (button enabled while
enrollment is running).
**Steps:** confirmation modal "Abort enrollment? Device state is <current>."
Confirm → current step aborts. Stepper returns to that step's state. Live log
shows `…aborted by user…`.

### 3.4 — Enrollment failure / retry

**Trigger:** enrollment failed in step 2, 3, or 4.
**Steps:** stepper shows red status on the failed step. Live log has the failure.
`▶ Run enrollment` button is enabled (not disabled) so the user can retry
without re-pairing or rebuilding anything.

---

## 4. Profile flows

### 4.1 — Build profile outside enrollment

**Trigger:** user clicks `Build profile` on an org card or `+ Build new` on
Profiles screen.
**Steps:** file save dialog → `.mobileconfig` written → row added to Profiles
screen table.

### 4.2 — Open / inspect profile

**Trigger:** user clicks `Open` on a Profiles row.
**Steps:** opens the file with the OS default handler (text editor on Linux,
Configurator 2 on macOS for cross-checking). v1 limitation: only the Open
action; structured viewer is out of scope.

### 4.3 — Delete profile

**Trigger:** user clicks `Delete` on a Profiles row.
**Steps:** confirmation modal "Delete <file>? The profile is also removed from
the list. Devices that already have it installed are unaffected." Confirm →
file removed → row removed.

### 4.4 — Re-build profile (after cert chain rotation)

**Trigger:** user rotated the cert chain (deleted + recreated the org, or
re-ran `enroll init` in v2+).
**Steps:** the previous profile still has the old cert's fingerprint baked into
its `PayloadContent`. Apps call this out: a warning banner on the Profiles
screen lists any profile whose embedded cert doesn't match the current
cert chain. Action: `Rebuild`. Capability: `ManageProfiles`.

---

## 5. Settings & maintenance flows

### 5.1 — View About / capabilities

**Trigger:** user navigates to About screen.
**Steps:** shows versions, capabilities (live: usbmuxd reachable, pair available,
etc.), state locations. Updates on screen focus.

### 5.2 — Backup / migration to a new machine

**Trigger:** user wants to move to a new host.
**Steps:** user copies `~/.config/configuratorlinux/` (Linux) or
`%APPDATA%\configuratorlinux\` (Windows) to the new machine. Installs the tool.
All orgs/cert chains/profiles are intact. No tool-level export/import in v1
(the directory copy IS the backup).

### 5.3 — Rotate supervision cert chain (intentional)

**Trigger:** compromised cert, expired intermediate, or org rebuild.
**Steps:** user deletes the org (`org delete`) → re-creates with the same name →
`enroll init --org <new-uuid>`. All previously supervised devices are now
orphaned under the old UUID. To re-supervise, user must re-run enrollment on
each device, which generates a new supervision record.

### 5.4 — View log file

**Trigger:** user clicks the log path in the status bar (or About screen).
**Steps:** opens the log file in the OS default app (text editor / Console).

---

## 6. Error & recovery flows

### 6.1 — `usbmuxd` not running

**Trigger:** capabilities check fails on startup or polling cycle.
**Steps:** top bar `usbmuxd` chip turns red. Devices table shows banner
"`usbmuxd` is not running. Start it: `sudo systemctl start usbmuxd` (Linux) or
install Apple Mobile Device Support (Windows)." All device-side actions are
disabled. Org-side actions remain available.

### 6.2 — Device disconnected mid-enrollment

See 1.3 + 3.3 — enrollment aborts, user retries when device reconnects.

### 6.3 — Pairing rejected

See 1.2 — user can re-trigger.

### 6.4 — MDM server unreachable

See 3.1 step 5. Device is supervised. Re-enroll separately (3.2) once MDM
is reachable.

### 6.5 — Cert chain expired (intermediate past 1-year validity)

**Trigger:** app starts; `enroll init --org <id>` is more than 365 days ago.
**Steps:** the org card shows red cert-status with `expired <date> — rotate`.
Profile list flags any profile whose embedded cert chain no longer matches.
Action: `Rotate cert chain` (delete + re-init). Supervised devices are
orphaned; re-supervise to recover.

### 6.6 — Activation Lock on the device

**Trigger:** user plugs in a device that's Find My iPhone locked.
**Steps:** pairing succeeds but certain operations (supervise, erase) require
the Apple ID of the previous owner. App surfaces the message clearly. Out of
scope v1: there's no "bypass activation lock" path. User must unlock the
device first.

---

## 7. CLI flows

The CLI is a **sibling front-end over the same in-process backends** as the
GUI — the GUI does not shell out to these subcommands (see
[`../specs/cli-reference.md`](../specs/cli-reference.md) §GUI-to-CLI binding).
Below is the CLI surface that exists in this build, grouped by domain. Global
flags (`--config-dir`, `--json`, `--no-color`, `-v`, `-h`, `-V`) go before the
subcommand.

```
configuratorlinux
  --version                         # version + commit hash
  --help
  device list                       # lists connected devices
  device info <udid>                # prints all lockdown keys
  device pair <udid>                # runs the lockdown trust handshake
  device restart <udid> --yes       # MCInstall RestartDevice (reboot)
  device recovery <udid> --yes      # lockdown EnterRecovery
  device syslog <udid>              # tails the syslog relay to stdout
  device afc ls <udid> <path>       # read-only AFC listing
  device reset <udid> --yes         # MCInstall EraseDevice (content + settings)
  org list                          # prints org name + UUID
  org create --name <n> --mdm-url <u>
  org delete <uuid> --yes
  org update <uuid> [--name …]
  org import (--from | --from-dir | --from-ios-enroll) [--yes]
  org export <uuid> --to <path.organization>
  org set-wifi <uuid> [--ssid … --password … | --path <profile>]
  org clear-wifi <uuid>
  enroll init --org <uuid>          # generates (or rotates) the supervision cert chain
  enroll validate --org <uuid>      # dry-run checks, no device
  enroll run --org <uuid> --udid <udid>    # single-device supervised enrollment
  enroll status --udid <udid>
  enroll activate --udid <udid>
  enroll re-enroll --udid <udid> [--yes]
  profile build <org-uuid> --out <path>
  config where | capabilities | log [--tail <n>] [--follow] [--level <lvl>]
```

Not implemented in this build: `enroll run --yes` (accepted but does
nothing — there is no confirmation prompt to skip — and reported as
such on stderr).

CLI exit codes: 0 success, 1 generic error, 2 user input error, 3 device error,
4 usbmuxd/network error, 5 cert/profile error. The GUI does not parse them — it
calls the same backends directly — but scripts and the integration tests do.

---

## Out of scope flows (v1)

- Bulk / multi-device enrollment (one tool invocation for many devices)
- DEP / ASM / Apple Business Manager enrollment
- Standalone Wi-Fi profile push outside enrollment (managed Wi-Fi is implemented
  and installed as part of enrollment; pushing an ad-hoc Wi-Fi profile is out
  of scope)
- App Store app installation
- iCloud / Find My / Activation Lock interaction beyond reading
- Supervised enrollment of devices in Recovery / DFU mode (out of scope; the
  device must leave recovery first, typically with a host iBoot tool)
- Profile delivery to devices over the network (USB-attached only)