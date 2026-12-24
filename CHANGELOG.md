# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **The capability table is pinned to its transport by test.**
  `every_variant_is_gated_or_explained` enumerates all 17
  `Capability` variants: an available one must be either surfaced
  on About or named with the call site that gates on it (so a new
  stub cannot report `available` and fabricate output), and an
  unavailable one's tooltip must start with "Disabled:" (so a
  greyed button cannot carry a positive tooltip). The cfg-gated
  `FirmwareRestoreIpsw` arm is pinned to Linux the same way.
- **`enroll run --yes` now skips a real confirmation prompt.** It
  was accepted and ignored (with a "does nothing" note), so a script
  could not distinguish a confirmed run from an accidental one.
  Without `--yes`, `enroll run` prints the org/device plan and asks
  on stdin (`Proceed? [y/N]`); anything but `y`/`yes` — including
  EOF on piped stdin — aborts with exit 2 before the device is
  touched. With `--yes` the prompt is skipped entirely.
- **The GUI New-org modal collects contact info.** Address, phone,
  and email were CLI-only at creation (`org create --address/…`),
  so a GUI-created org could not carry them until Configure was
  opened. The modal now has the three optional fields (trimmed,
  empty stores nothing — the store's rules), and `docs/flows` no
  longer describes the modal as two fields.
- **The GUI Configure flow edits org name and MDM URL.** They were
  the last CLI-only org fields. The modal now seeds and edits both
  (name trimmed and capped at 200, https enforced in the form),
  Save patches them via `OrgPatch`, and the window title follows a
  rename. The vendor-profile guard stays in the store: changing
  the URL on an org with a vendor-signed MDM profile is refused
  there and surfaces as a background error naming the reason. The
  Configure button's hover text and section heading now list
  everything the modal edits.
- **The GUI Configure flow edits org contact info.** Address,
  phone, and email were the last org fields with no GUI control
  (CLI-only via `org create/update --address/--phone/--email`).
  The Configure modal now seeds and edits all three (trimmed,
  empty clears — the store's rules), Save patches them via
  `OrgPatch`, and the org card shows a row per set value.
- **The GUI Configure flow edits `mdm_unremovable`.** It was the
  last security-relevant org field with no GUI control (CLI-only via
  `org update --mdm-unremovable`), so a GUI-only operator could not
  make MDM non-removable. The Configure modal now has a checkbox
  seeded from the org, Save patches it via `OrgPatch`, and the org
  card shows an "MDM removal: disallowed" row when set.
- **Windows reports real free space.** `free_space_now` was
  Linux-only (`statvfs`); everywhere else it returned `Unsupported`,
  so the preflight work-dir verdict was always "unknown" and the
  download advisory refused nothing. Windows now probes
  `GetDiskFreeSpaceExW` (the `windows` crate's `unsafe fn`, via a
  second scoped `#[allow(unsafe_code)]` with a SAFETY comment in
  `firmware::preflight`), keeping the quota-aware bytes-available
  figure `f_bavail` reports. Other platforms still report
  `Unsupported` honestly.
- **Org notes are visible and editable in the GUI Configure flow.**
  They were write-only (the New-org form set them, nothing showed
  them). The Configure modal now seeds a multiline Notes field from
  the org, Save patches it (empty clears, 2000-char cap refused
  before any write), and the org card shows a Notes row when present.
- **The GUI New-org modal has a Notes field.** It previously
  collected only name + MDM URL, so an org created in the GUI could
  not carry notes the CLI can set. The field is trimmed, empty
  stores nothing, and the 2000-char cap is enforced in the form
  (matching `Org::validate_schema`).
- **`enroll init --intermediate-validity-years` caps the cert.** It
  was accepted and ignored (with a "does nothing" note), so a script
  asking for a 3-year identity got the 20-year default. The single
  self-signed cert is now valid for
  `min(root, intermediate)` years; a cap above `--root-validity-years`
  or a malformed value exits 2. Verified by
  `enroll_init_intermediate_validity_caps_the_cert`.
- **`org create --notes` persists.** The flag was accepted for
  compatibility but dropped (with a stderr note), because the org
  JSON had no notes field. `Org.notes` now exists (optional, trimmed,
  empty = absent, max 2000 chars), `org create --notes` stores it,
  `org update --notes <text>` sets it and `--notes ""` clears it, and
  `org list --json` surfaces it. Notes are local-only: they are not
  part of the Apple `.organization` payload, so export/import does
  not carry them. Verified by `org_notes_persist_and_clear`.
- **`enroll run --mdm-only` / `--no-verify` now do what they say.**
  Both were documented as accepted-but-ignored no-ops (with a stderr
  note), so a script passing `--mdm-only` got the full five-step run.
  An `EnrollmentOpts` now threads through the orchestrator:
  `--mdm-only` skips the cloud-config/cert push (`push: skipped`) and
  installs only Wi-Fi + the vendor MDM profile on a device presumed
  already supervised; `--no-verify` skips the supervision poll
  (`verify: skipped`). The intentional skips do not fail
  `is_success`; the JSON report carries `"mdm_only"`/`"no_verify"`.
  The combination is refused (exit 2) before anything runs —
  installing profiles on a device whose supervision was never
  confirmed is the failure both flags exist to avoid. `--yes` stays
  a reported no-op (there is no prompt to skip).
- **`device recovery <udid> --yes` enters recovery.** The last gated
  verb: `Capability::EnterRecovery` was false and no verb existed,
  because the only call site (`bind_and_enter_recovery` in the
  restore flow) was internal. `enter_recovery` now sends a real
  lockdown `EnterRecovery` request through the trait (the ack echo
  is the success signal; the device then reboots into recovery and
  drops the session). Because a reboot interrupts in-flight
  enrollment/restore, `--yes` is required — without it the CLI
  refuses (exit 2) before touching the device, and the GUI gates
  its Recovery button behind a confirm dialog. `--json` prints
  `{"udid": …, "recovery": "ok"}`; device-side failures exit 3. The
  Devices row now offers Recovery only on a paired, non-recovery
  device (it previously showed a no-op "Exit recovery" button on
  recovery devices). Verified by a virtual-bench e2e
  (`device_recovery_requires_yes_and_sends_enter_recovery`): the
  bench lockdownd acks and drops, and the refusal path sends
  nothing. No capability remains gated off in this build.
- **`device afc ls <udid> <path>` browses AFC read-only.** The verb
  was documented but gated off (`Capability::AfcBrowse` false,
  `src/device/afc.rs` a stub). `afc_list` now dials `com.apple.afc`
  over the same StartService transport as MCInstall and speaks the
  40-byte AFC packet framing (`ReadDir` names + per-entry
  `GetFileInfo` stats; codec unit-tested incl. length coherence and
  the `Status` error folding). The CLI prints one full path per
  entry (`.`/`..` dropped); `--recursive` descends into
  subdirectories, `--json` carries `kind`/`size`/`link_target` per
  entry. The Devices screen's AFC button opens the existing side
  panel and lists `/` into it. Verified by 9 new codec tests and a
  virtual-bench end-to-end test serving a scripted AFC tree
  (`device_afc_ls_lists_and_recurses`).
- **`device syslog <udid>` tails the relay.** The verb was documented
  but gated off (`Capability::SyslogTail` false) because nothing was
  wired to the syslog relay service. `syslog_next_line` now dials
  `com.apple.syslog_relay` over the same StartService transport as
  MCInstall and reassembles lines framed `<line>\n\x00` across read
  boundaries (unit tests pin the split, including a delimiter
  straddling a chunk boundary). The CLI prints each line to stdout as
  it arrives until the relay ends or the operator interrupts;
  `--filter <substring>` is repeatable and ANDed; `--no-color` is
  accepted (the stream is plain device text). The Devices screen's
  Syslog button opens the existing side panel and streams lines into
  it (bounded to the most recent 500). Verified by 6 new unit tests
  and a virtual-bench end-to-end test that serves scripted lines over
  a second service port and checks the tail prints exactly the
  matching lines.
- **`device restart <udid> --yes` is implemented.** The verb was
  documented but gated off (`Capability::RestartDevice` false, the GUI
  button greyed) because its handler fabricated an "acknowledged"
  result for a reboot that never happened. `restart_device` now sends
  a real MCInstall `RequestType = RestartDevice` request over the same
  transport as `EraseDevice`; the disconnect that follows as the
  device goes down is treated as success (protocol-level tests pin
  the wire shape and both disconnect directions). Because a reboot
  interrupts in-flight enrollment/restore, `--yes` is required —
  without it the CLI refuses (exit 2) before touching the device, and
  the GUI gates its Restart button behind the existing confirm dialog.
  `--json` prints `{"udid": …, "restart": "ok"}`; device-side failures
  exit 3. Verified by 3 new protocol tests, a mock call-count test,
  and a `cli_contract` refusal test.

### Security

- **Org chain paths are confined to the store.** `supervision_chain`
  paths in org JSON are untrusted input (the file may be imported or
  hand-edited); loads now canonicalize them and require them inside
  `<config>/supervision/<org-id>/` — `../`, cross-org, and symlink
  escapes are refused before any chain material is read. Backup
  imports confine to the backup root; the in-memory paths are
  rewritten to canonical on load so every consumer is safe.
- **Profile and cert writes are atomic.** `profile build` and the GUI
  profile builders no longer truncate-in-place (a failed write left a
  zero-length file); they use temp-file-plus-rename. Supervision cert
  writes in `keychain` and the staged chain install do the same.
- **Restore/download scratch files are created exclusively.** The
  predictable `restore-fs-<ecid>.img` and per-run `.part` names now
  use `create_new`, so a stale file or planted symlink is never
  clobbered or written through; a leftover scratch is reported by
  name for the operator to remove.
- **HTTP client build failures are errors, not panics.** The
  activation and firmware-download clients propagated `reqwest`
  build errors instead of `expect()`-panicking mid-operation.

### Added

- **`org export <uuid> --stdout` streams the `.organization` file.** The
  reference listed it as planned; the only way to get an Apple Configurator
  identity out of the tool was `--to <file>`, which meant landing a plist that
  embeds the supervision private key on disk before it could be piped to
  `scp`, `base64`, or another host. `--stdout` writes the same kind of file
  the `--to` mode writes (both call one builder, so their content cannot
  drift; the PKCS#12 is re-encrypted with a fresh salt each time, so the
  bytes differ run to run while the identity inside is identical) and
  moves the human summary to stderr so stdout is only the payload. `--to`
  and `--stdout` are mutually exclusive and exactly one is required;
  `--stdout --json` is refused, because the payload and a JSON document
  cannot share stdout. Verified by an integration test that pipes the
  bytes into `org import --from` and asserts the same UUID and cert
  fingerprint come back.

### Changed

- **GUI polish pass.** Missing-glyph tofu boxes are gone: Hack is now a
  proportional font fallback (fixes `→`, `●`, `○`, `↓`) and status marks
  use covered symbols (`✔`/`✖`). Top-bar tabs use the mockup's quiet
  active style instead of egui's stock teal selection colour. Enrollment's
  stepper cards stretch across the full row and the Targets / Live log
  cards keep a balanced width and height; Firmware's Target form is
  aligned in a card next to the Activity log, its work-dir warning wraps
  across the card, and the Firmware dir field grows with the window.
  About cards have consistent padding and State locations spans the full
  width. Firmware's confirm modal now has a backdrop, the correct title
  for Erase, and a danger-coloured confirm button. User-facing counts are
  pluralized (`1 device`, `2 orgs`). `scripts/screenshots.sh` hides the
  X11 cursor and names the demo profile with its org UUID so Profiles
  attributes it; the screenshots were regenerated.
- **Duplicated helpers are defined once.** No behavior, output, or
  CLI/API surface changed — only the source layout. The restore types
  both platform `restore` modules expose (`RestoreOutcome`,
  `ProgressLine`, the Update refusal, `behavior_allowed`) moved to
  `firmware::restore_common` and are re-exported from
  `firmware::restore` on every platform, so the Linux module and the
  non-Linux stub cannot drift; the platform-specific parts stay where
  they are. Same treatment for the `ActivationState` interpretation in
  `device::activation` (it was inlined twice, once in the poll loop),
  the board-set normalization in `firmware::catalog`, the
  `profile build` usage line, the single-thread runtime every
  one-shot `enroll` verb builds, `platform_string` (`capabilities`),
  `read_chain_pems` (`keychain`), and the two colour variants of the
  device-action button. The shared, formerly per-platform tests moved
  with the code.

## [0.2.0] — 2026-12-07

### Added

- **Real screenshots, generated headlessly.** `scripts/screenshots.sh` runs the
  compiled binary on Xvfb with the virtual bench supplying a paired device, a
  demo store (two orgs, a supervision chain, managed Wi-Fi, a built profile),
  clicks the six screens and writes `docs/screenshots/0*.png` at 1280x800. The
  README embeds two and links the rest; `docs/screenshots/README.md` documents
  regeneration and the nav-coordinate caveat. This replaces the old "PNGs need
  a desktop VM" note.
- **`enroll run --fail-on-mdm-error` does what the reference promised.** The
  flag was accepted and ignored, so a script could not tell a device that
  reached MDM from one whose profile was merely staged for Setup Assistant —
  both exited 0. With the flag, an `mdm_enroll` step that ends `warning` or
  `failed` now exits 4 and says so on stderr; without it the run keeps its
  documented behaviour (exit 0, `mdm_enroll: warning`). The other three
  `enroll run` flags (`--mdm-only`, `--no-verify`, `--yes`) remain documented
  no-ops.
- **`config log --follow` and `--level` work.** Both were documented and then
  left as warned no-ops. `--level <debug|info|warn|error>` now filters the tail
  by the level token's position (a message that says "ERROR" is still INFO),
  rejects an unknown level with exit 2, and `--follow`/`-f` prints the tail and
  then streams lines appended by another process (GUI session or concurrent
  verb) until interrupted, polling every 250 ms and restarting from the top on
  rotation/truncation. `--follow --json` is refused — one JSON document cannot
  become a stream — and `--follow` before the first run waits for the log file
  instead of exiting.
- **The virtual bench runs on Windows and speaks TCP.** The simulator bound a
  Unix socket unconditionally, which is usbmuxd's transport on Unix but not on
  Windows, where `idevice` uses TCP — so the suite could not run on the
  platform the release artifact targets. The mux/lockdown/MCInstall handlers
  are now generic over the stream, `Bench::spawn` binds a Unix socket on Unix
  and an ephemeral localhost TCP port elsewhere, and the tests still drive the
  unmodified binary through `$USBMUXD_SOCKET_ADDRESS`. A new
  `the_tcp_transport_carries_the_same_lifecycle` test exercises that path on
  Linux too (idevice treats `host:port` as TCP), so a Windows-transport
  failure no longer waits for a Windows machine to show up. Only the manual
  GUI bench keeps an explicit Unix socket path.
- **Managed Wi-Fi and Setup Assistant skip-pane configuration.** An org can
  store a managed Wi-Fi `.mobileconfig` beside its JSON
  (`<uuid>.wifi.mobileconfig`, mode 0600) from either credentials or an
  existing profile. Enrollment installs it after supervision and before the
  vendor MDM profile, so a fresh device has network when SCEP starts.
  `org set-wifi` / `org clear-wifi` are the CLI surface; the org card's
  **Configure…** dialog is the GUI surface. The same dialog edits skip panes,
  with `--skip-preset minimal|standard|all` (and preset buttons) in addition
  to individual `--skip-pane` flags. An `MDMErrorDomain` refusal is now
  deferred to Setup Assistant like a network failure instead of being
  reported as a profile install failure.
- **Device reset without reflashing.** `device reset <udid> --yes` sends
  MCInstall `EraseDevice`: all content and settings are erased, the installed
  iOS version stays, and the device returns to Setup Assistant. The Devices
  row has the same action in red, gated to paired supervised devices, behind a
  confirmation that requires typing `ERASE`.
- **Virtual bench: device-less validation of the whole device surface.**
  `tests/virtual_bench/` is a simulated iOS device — a fake usbmuxd,
  lockdownd and MCInstall server speaking the real wire protocols on a
  Unix socket. The tests spawn it and run **the compiled binary** against
  it through `USBMUXD_SOCKET_ADDRESS`, so with no usbmuxd, no USB and no
  hardware:
  - `device list` walks the real enumeration: a fresh device reads
    `unpaired` (the daemon's missing-pair-record path), a paired one
    reads `paired` with its full lockdown identity, a session-refusing
    one reads `locked`, and a daemon with nothing plugged in exits 4
    saying the daemon is fine.
  - `device pair` runs the real trust handshake end to end — the `Pair`
    request, the `PairingDialogResponsePending` resend loop, the escrow
    bag, and the pair-record save/read round trip through the bench's
    usbmuxd store. "Don't Trust" and an unanswered prompt are separate
    states with their own exit codes.
  - `enroll run` completes supervised enrollment over the wire: the TLS
    lockdown session, the `Escalate` → `EscalateResponse` →
    `ProceedWithKeybagMigration` PKCS#7 exchange, the cloud-config push
    (which flips the device's `IsSupervised`), the silent profile
    install, and the verify poll. A second run exercises the 14002
    already-supervised comparison path.
  - The bench is also a **wire-format oracle**: it records everything
    the binary sends and the tests assert on it. The saved pair record
    must parse through the same `PairingFile` loader the lockdown path
    uses; the escalation envelope must be a real DER SignedData; the
    installed profile must carry the org's MDM server URL; and the
    `Pair` request's `HostID` must be upper-case. Beyond shape, the
    bench **validates the pair record's certificate chain
    cryptographically** — root self-signed and CA:TRUE, host and device
    leaves signed by it with CA:FALSE, the device leaf carrying the
    key the device advertised — and refuses a bad one with
    `InvalidPairRecord`, exactly as the real iPad7,11 refused the
    `idevice` crate's broken chain (reintroducing that bug makes
    `device pair` fail against the bench with the same message).
    pymobiledevice3's independently-built chain passes the same
    checks, so the rules are the device's, not ours.
  - **Cross-validated against a third-party client.** Nothing in the
    ecosystem ships a device simulator (libimobiledevice has no tests
    at all; pymobiledevice3's tests need attached hardware; the
    `idevice` crate's lone protocol-adjacent test reads a real pair
    record off the host), so the bench is instead checked from the
    *client* side: `pymobiledevice3` — the protocol reference this
    project mirrors — connects to the bench through
    `USBMUXD_SOCKET_ADDRESS`. Four fidelity gaps the lenient Rust parser had
    been silently tolerating (`MessageType:
    "Attached"` on ListDevices entries, `MessageType: "Result"` on
    command replies, the `Request` echo on lockdownd replies, and the
    keyless `GetValue` that must return the full value map). All are fixed
    and now match real-daemon shapes. With them, the deepest
    interop works: pymobiledevice3 pairs with the bench under its own
    certificate chain, and this project's binary then opens a TLS
    lockdown session over the pair record *pymobiledevice3* saved.
    `./scripts/bench-crosscheck.sh` runs the whole chain, skipping with
    a message when pymobiledevice3 isn't installed.
  - `./scripts/virtual-smoke.sh` runs the bench suite (add `--full` for
    fmt + clippy + everything). The ignored `manual_gui_bench` test
    holds a bench open at `$VBENCH_SOCKET` so the GUI can be driven the
    same way.
  - Honest limits, documented in `docs/specs/test-strategy.md` §"The
    virtual bench": the bench validates our side of the wire against our
    model of a device. It cannot catch Apple changing the protocol, so
    the monthly real-device smoke stays.
- **Import from `ios-enroll`.** The Organizations screen can adopt the
  orgs from the sibling Python tool's store, which is the migration path
  off it:
  - **The whole store, in one action.** `Import ios-enroll…` reads
    `$XDG_CONFIG_HOME/apple_device_cli/orgs` (else
    `~/.config/apple_device_cli/orgs`), and only opens a folder picker
    when that is missing. Every org directory is adopted: name, MDM
    URL, contact fields (`address`, `phone`, `email`), `created_at`,
    and the supervision cert + key, re-encoded into the canonical
    `supervision/<uuid>/` layout.
  - **One bad directory does not sink the batch.** A directory with no
    `org.json` (nothing to name, nothing to enroll against) is reported
    as skipped; a directory whose cert fails to parse is reported as a
    failure; the rest still import. The results arrive as toasts and
    the org list refreshes.
  - **`org import --from-ios-enroll` takes the same store, or one org
    directory.** With no value it uses the standard location. Text and
    `--json` output both report what was imported, skipped and failed,
    and the overwrite gate still demands `--yes` before replacing an
    existing org.
- **Firmware download.** The Firmware screen can now find and fetch the
  firmware that fits a connected device:
  - **Compatible firmware, resolved from the device.** The build list
    comes from `ipsw.me`, whose per-device entries carry the same board
    id and chip id the device reports over lockdown (`BoardId` and the
    hex inside `HardwarePlatform`). Those two numbers identify the
    device, so the list is answerable without downloading anything
    first. Verified against the real iPad7,11: board `0x1c` / chip
    `0x8010` resolves to `iPad7,11`.
  - **It works on a locked device.** A device whose screen is locked
    refuses the lockdown session, so it reports no product type at
    all. lockdownd still answers individual value reads, so the
    firmware screen reads the board ids directly rather than giving
    up.
  - **Signed builds by default.** Apple stops signing a version a few
    weeks after release, and a stock device refuses an unsigned IPSW.
    The list shows the signed builds; a toggle reveals the rest,
    each labelled "not signed — cannot be restored".
  - **Verified downloads.** A download streams to a `.part` file and is
    renamed into place only after its SHA-256 matches the catalog. A
    mismatch deletes the file rather than leaving a corrupt IPSW for a
    later restore to trip over.
  - **A separate destination.** Downloads go to a dedicated "Firmware
    dir" (defaulting to the XDG data dir), not to the restore's "Work
    dir" — an IPSW is a long-lived artifact, while the work dir holds
    the restore's disposable scratch.
  - **A download can be stopped.** The row grows a Cancel button while
    the fetch is running. The cancel is raced against the chunk read, so
    it lands even when the server has stalled mid-body — the case a flag
    checked between chunks would never see on a 6–13 GB transfer. The
    partial file is deleted rather than kept: nothing here can resume a
    download, and a per-run `.part` a retry would not adopt is just the
    disk space the operator cancelled to get back.
- **`org set-wifi --password-stdin` keeps the Wi-Fi password out of shell
  history and process arguments; numeric flag ranges are checked.** The new
  flag reads one line from stdin and is mutually exclusive with `--password`.
  `enroll init --root-validity-years` above 200 and `enroll run --timeout`
  above 86400 now exit 2 instead of risking an overflow panic.
- **Destructive firmware restore is enabled for Erase, after a successful
  hardware run.** `Capability::FirmwareRestoreIpsw` is now available, but only
  `RestoreBehavior::Erase` is enabled/validated. On an iPad12,1 (2026-12-03),
  preflight, TSS, iBEC, restore ramdisk, `restored`, StartRestore, a
  7,717,519,360-byte ASR at 100%, and reboot into 27.2.1/24B156 all completed;
  the device finished at Setup Assistant (`Unactivated`; `BrickState true` at
  the Hello screen). `RestoreBehavior::Update` (super-restore, preserve data)
  is not validated and remains disabled/unreachable: it needs the preboard
  stashbag handshake, which is not implemented. Windows still needs WinUSB
  bound to the recovery-mode device as a manual prerequisite. The GUI is the
  surface; there is no CLI firmware verb.

### Fixed

- **Strong labels rendered dark on dark.** egui resolves `RichText::strong()` and
  `ui.strong()` to `visuals.strong_text_color()`, which is the *active widget's*
  foreground — and this theme set that to `BG` so primary buttons could place
  dark text on ACCENT. Every uncoloured strong label was therefore nearly
  invisible: the Recent enrollments header, and the Configure dialog's
  "Managed Wi-Fi" / "Setup Assistant skip panes" titles. The active foreground
  is now `FG` (primary buttons already set their dark text explicitly), with a
  test that the strong colour is readable.
- **A confirmation that required typing did not.** `ConfirmRequest::requires_typing`
  was accepted, tested — and never consulted by `show_confirm`, so one click on
  the Devices **Erase device** button (and the Firmware erase) confirmed the
  operation. The dialog now renders the expected phrase and **disables** the Yes
  button until the input matches, clearing the typed text whenever a dialog
  opens or closes so one confirmation cannot satisfy the next. A unit test pins
  the disabled/enabled transition.
- **Placeholders rendered like typed input.** egui draws `hint_text` with the
  style's text colour, and this theme overrides that to `FG`, so the New
  organization dialog looked pre-filled with "Acme Corp" and a real MDM URL,
  and the Devices filter looked like it already contained "Filter…". All seven
  hints now use `theme::hint(...)` (`FG_MUTED`).
- **Dialogs were not modal.** egui windows float; they do not make the screen
  behind them inert, so a click outside the Configure dialog landed on the org
  card's **Build profile** button underneath (a build toast appeared while the
  dialog stayed open). Confirm dialogs, New org, Configure and Build profile now
  draw a dimmed `theme::modal_backdrop` that swallows outside clicks — with a
  headless pointer test proving the button is clickable without it and not
  clickable with it.
- **Confirmation dialogs said "Delete" over every action.** `ConfirmRequest::danger()`
  overwrote the yes-label with "Delete", so `.yes_label("Run enrollment").danger()`
  produced a red **Delete** button on the supervised-enrollment confirm — and
  the same for "Erase device", "Replace chain" and "Overwrite". `danger()` now
  only supplies the default when no label was chosen, so builder order cannot
  change the verb.
- **The Devices state badge was a circle, not a pill.** `status_pill` drew
  through a `Frame`, and a table cell offers the whole row height, so the
  frame took it and `Rounding::same(999.0)` turned the 46x36 box into a
  circle with "paired" crammed inside — nothing like the mockup's oval. The
  pill now sizes itself to its galley and paints the rounded rect directly; a
  headless table-cell test pins width > 1.5x height and height < 24 px. The
  About screen's capability table also lists `FirmwareRestoreIpsw`, so that
  capability's status is visible alongside the others.
- **Built profiles showed `(unknown)` as their org.** Start-up spawns the org
  load and the profile scan together; when the scan won, it labelled every row
  `(unknown)` and nothing re-resolved them, so the Profiles table (and its org
  filter) could not say which org a `.mobileconfig` belonged to until a manual
  Refresh. Applying either list now re-resolves each row's org from the
  filename convention, in whichever order the two arrive. The comment that
  claimed a `<stem>.org.txt` sidecar did the job is gone — no code ever wrote
  or read one.
- **`config log` finally has a log to read.** The command documented a file at
  `<config_dir>/logs/configuratorlinux.log` that nothing ever wrote, so it
  always answered `(no logs yet)`. `main` now appends to it (0600, rotated to
  `.1` past 4 MiB) and records every invocation (command + verb + config dir,
  never flag values, so `org set-wifi --password …` cannot leak) plus
  `org create` / `org delete` / `org import` / `enroll init` / `enroll run` /
  `device pair` / `device reset` / `profile build` events. A run that cannot
  open the file logs to the console and continues.
- **Log lines no longer land on stdout.** `tracing_subscriber::fmt()` writes to
  stdout by default, so a `-v --json` run interleaved log lines with the JSON
  a script was parsing. The console layer now writes to stderr at `warn` by
  default (`debug` with `-v` or `RUST_LOG`), and only the file layer records
  `info`; a plain command stays as quiet as before. A smoke test parses stdout
  from `-v --json` and checks the human log went to stderr.
- **The tree did not compile for Windows.** The Windows MSI is the only
  release artifact, yet three platform-specific breaks had accumulated behind
  the Linux build: `config capabilities` opened `/var/run/usbmuxd`
  through `std::os::unix` unconditionally, the native pairing/device paths
  named `UsbmuxdAddr::UnixSocket` (a variant that is `cfg(unix)` in
  `idevice`), and `#![forbid(unsafe_code)]` rejected the Win32
  `ShellExecuteW` call the Windows "open file" path needs. The probe and both
  address fallbacks now use the platform default (Unix socket on Unix,
  localhost:27015 on Windows), and the one Win32 FFI call carries a scoped
  `#[allow(unsafe_code)]` with its SAFETY comment. The raw-USB restore
  transport is Linux-only by design; the Firmware screen now compiles against
  a non-Linux `restore` stub that refuses with the reason the capability
  tooltip already gives, instead of referencing a module that was compiled
  out. `scripts/check-windows.sh` (wired into `scripts/ci.sh`, and documented
  in RELEASING) now cross-compiles and lints the Windows target so the next
  drift is caught on the Linux box.
- **The probe ignored `$USBMUXD_SOCKET_ADDRESS`.** `config capabilities`
  hardcoded the system socket while every other path honours the env var, so
  a virtual-bench session reported usbmuxd unreachable while `device list`
  worked against it.
- **`config capabilities` reported the wrong `idevice` version.** The row was
  stamped from `CARGO_PKG_VERSION`, so it printed this project's `0.1.0`
  under an `idevice` label while Cargo had resolved `idevice` 0.1.65. The
  build script now reads the version from `Cargo.lock`
  (`CONFIGURATORLINUX_IDEVICE_VERSION`), and a test compares the stamped value
  with the lock file so a refactor cannot quietly go back to the app version.
  The CLI reference's `config capabilities` sample was rebuilt from the real
  output too — it had listed `afc_browse` and `syslog_tail` as available
  although both are gated off.
- **The About screen's Versions card was hardcoded and the `rustc` row was
  empty.** It printed literals (`idevice 0.1`, `eframe 0.29`, …) that drifted
  from `Cargo.lock` on every `cargo update`, and it read `rustc` from
  `CARGO_PKG_RUST_VERSION` — the declared MSRV, which this crate does not set,
  so the row rendered blank. Both now come from the build script: dependency
  versions are parsed out of `Cargo.lock` and `rustc` is `rustc --version`.
  Tests pin each row to the lock file.
- **The capability table denied a feature that ships.** `StoreWifiProfile` was
  still `false` with the tooltip "there is no builder and no UI for it yet",
  so `config capabilities` and the About screen reported managed Wi-Fi as
  unavailable while the builder, `org set-wifi`, the Configure… dialog, and
  the enrollment-time install were all in the tree. It is now available and
  the tooltip says what it does; the test that pinned `false` (and its
  "blames the orchestrator" half) pins the shipped behaviour instead.
- **The enrollment Targets card grew wider as org/device selections landed.**
  egui grid cells inherit a horizontal layout, so every label, dropdown, and
  button in that card was laid out in one row; a selected org name plus its
  36-character UUID then stretched the row past the panel. The card now stacks
  its controls vertically, each column is fixed to half the available width,
  and selected values show a shortened name plus an 8-character UUID prefix
  (the full value remains in the hover tooltip).
- **Other card grids no longer widen from long values.** The org key/value
  card, cert-chain modal, device info panel, About cards, recent-enrollment
  table, and org toolbars are capped to the viewport; long URLs, fingerprints,
  names, and UDIDs wrap or clip inside their column instead of stretching the
  card. The org action row wraps when the window is narrow.
- **The devices table overflowed at 800px and its header was hard to scan.** The
  seven columns are now four: State, Device (name plus short UDID and serial),
  Model / iOS, and an Actions dropdown. The per-row actions moved into that
  dropdown so the table no longer needs 900+ px of fixed minimums. Headers are
  uppercase monospace on a darker strip with a separator line.
- **The profiles table overflowed the same way.** Its six columns (file, org,
  built, size, hash, actions) are now four: Profile (file name plus org), Build
  (timestamp plus size), Checksum, and an Actions dropdown for Open / Reveal /
  Delete. The dropdown removes the fixed 200 px action column, and the header
  uses the same uppercase strip as Devices.
- **A paired device showed only Info in Actions.** The Reset action was gated on
  lockdown's `IsSupervised` key, which modern iOS omits (the live device reports
  `null` even when paired). Reset is now offered for any paired, normal device
  and lets MCInstall answer whether it accepts `EraseDevice`; the menu also
  hides actions that do not apply instead of listing a column of grey items.
- **Factory-fresh enrollment died with `activation server returned HTTP 400`.**
  The DRM handshake body was a binary plist, which `albert.apple.com` rejects;
  the session handshake must be an XML plist. The daemon can also return the
  activation-info as a dictionary rather than `Data`, which is now serialized
  to XML instead of failing. Session activation sends only `activation-info` —
  `InStoreActivation` and `AppleSerialNumber` belong to the legacy path. The
  HTTP error now includes the response body when Apple supplies one.
- **A firmware image could be downloaded over plain http.** Nothing checked the
  scheme of the catalog entry, and the client was not https-only, so a catalog
  entry (or a redirect from a good one) could serve an IPSW over a channel
  anything on the path could rewrite. The digest only proves the bytes match
  what the *catalog* claimed; it says nothing about who delivered them. A
  non-https or unparseable entry is now refused with `DownloadError::InsecureUrl`
  before a socket is opened, and the client itself is `.https_only(true)`, which
  also covers a plain-http redirect mid-fetch. Separately, a build whose
  `sha256sum` is not 64 hex characters now fails the catalog parse, naming the
  build — previously that was discovered at the comparison, i.e. after the whole
  6–13 GB fetch had landed and been deleted. An *absent* digest still parses and
  is still refused at download time with `MissingDigest`; the two are different
  failures.
- **A restore left a multi-gigabyte filesystem image in the work dir.** Every
  restore extracted `<work_dir>/restore-fs-<ecid>.img` (6–13 GB) and never
  deleted it, once per restore, in the directory the operator had chosen for its
  free space. The image is now owned by a guard that unlinks it on drop, so
  every exit path is covered — success, a cancelled restore, a failed restore,
  the `?` on the connection to `restored` (which also used to skip the teardown
  entirely), and a half-finished extraction; a deletion that fails is reported in
  the progress log rather than swallowed. The same pass stopped discarding
  teardown results: `set_autoboot(true)` and `reboot()` were both `let _ =`, so a
  device left with autoboot off went back into recovery on its next boot with
  nothing in the log to explain it. Both failures are now progress-log lines that
  name the recovery step.
- **`enroll init` destroyed the supervision chain it was supposed to rotate.**
  Running it a second time against an org that already had a chain deleted
  `supervision/<uuid>/` with `remove_dir_all`, generated new certs in its place,
  and then patched the org JSON through `store.update` — whose re-load re-hashed
  the *new* files against the *old* fingerprints still recorded in the JSON. So
  every rotation exited 5 with the supervision identity the devices were
  enrolled under already gone, no backup, and an org that no longer loaded at
  all. The chain is now generated into a private `supervision/.<uuid>.gen-*`
  staging directory and installed through `save_with_new_chain`, which parks the
  previous chain, renames the new one in, and only then rewrites the JSON (and
  puts the old chain back if the JSON write fails). `enroll init` also loads the
  org *without* validating the chain it is about to replace, so it now repairs
  an org whose key was deleted or whose fingerprints drifted — previously that
  state was unloadable and unrepairable from the CLI.
- **Four Devices actions were buttons that could do nothing.** AFC browse,
  Syslog, Restart and Exit-recovery all reported `available` in the capability
  table, so the buttons were live — but the handlers only fabricated output:
  Restart logged "restart acknowledged" for a reboot that was never sent, AFC
  and Syslog opened panels seeded with a stub line (AFC's pointed the operator
  at `dev/docs/specs`), and Exit-recovery toasted "acknowledged (stub)". All
  four are now `false` with a tooltip that says they are not implemented in this
  build, and a test pins both the gate and the tooltip wording. Info, Pair and
  the device list are unchanged.
- **The documented CLI contract did not exist in the binary.** The reference
  promised global `--config-dir` / `--json` / `--no-color` / `-v` / `-h` / `-V`
  before the subcommand, per-subcommand help, and `--version` with a commit
  hash; `main` dispatched on `argv[1]` alone, so any leading flag was "unknown
  subcommand", and `<verb> --help` *ran the verb* (`device list --help`
  enumerated devices; `org create --help --name …` created an org). The globals
  are now parsed before dispatch, every verb prints its own usage line on
  `-h`/`--help` and exits 0, `-v` sets debug logging, `-V` prints the build's
  commit hash, and `device list` / `device info` honour `--json` with the
  documented shapes. `device list -v` adds the serial and WiFi MAC columns.
- **`config log --follow` / `--level` were silently ignored.** Both stay
  unimplemented (no log writer exists yet), but they now say so on stderr
  instead of returning an unfiltered tail that looks like a stream.
- **A burst of toasts could cover the window.** The stack had no length cap and
  its egui `Area`s were keyed by list index, so a batch import (one toast per
  org, all in one frame) could push the result the operator was waiting for off
  the bottom, and a surviving toast inherited the expired one's stored area
  state. The stack is capped at five newest and each toast now carries a stable
  sequence id.
- **`org import` overwrote the org it was supposedly asking about.** The
  overwrite gate ran *after* `dispatch_import`, which had already deleted and
  rewritten the org JSON, the supervision certs and the private key — so an
  unconfirmed import exited 2 with "Pass --yes to confirm" having already
  replaced everything it was declining to replace. The gate now lives in
  `OrgStore` (`IfExists::{Refuse,Replace}`), runs before the first write, and
  reports every colliding id at once; a batch import pre-flights the whole set,
  so a refusal never lands the first three orgs and then stops. The GUI had no
  gate at all: it now runs the same refused attempt and asks through the org
  confirmation dialog before re-running with `Replace`.
- **The supervision private key was world-readable.** `enroll init`, the legacy
  `ios-enroll` adopt, the `.organization` import and the store's own copy all
  wrote `supervision/<uuid>/intermediate.key` with `fs::write`, i.e. `0644`
  under a normal umask, and left `supervision/` and its per-org directory at
  `0755`. The key signs supervision profiles for every device the org owns, so
  any other local account — or any backup agent that uploads `~/.config` — owned
  the identity. A single `secret_fs` helper now writes secrets `0600` and
  directories `0700`, and re-applies the mode to an *existing* path (open(2)
  `mode` only applies on creation, so an already-loose key would otherwise stay
  loose for ever). Tests assert the mode bits, including from a 0644 source.
- **A failed import destroyed the org it was restoring over.** The import
  deleted the destination org JSON and supervision directory and only then
  started copying, so a backup missing `intermediate.key` — which `Org::load`
  never checks, it fingerprints certs only — left the store with zero orgs and
  an orphaned cert pair. Every source file is now read first, the three PEMs are
  staged into `supervision/.<uuid>.new-*` and renamed into place, and the
  previous chain is parked until the org JSON is written (and put back if it is
  not). The org JSON is deleted only by `org delete`.
- **The debug log carried the supervision root private key.** `send_plist`
  logged the whole XML `Pair` request, whose `PairRecord` includes
  `RootPrivateKey` in PEM; the reply log carried the escrow bag. `RUST_LOG=debug`
  is what an operator reaches for when pairing fails, and that log is the kind
  of file that gets pasted into a ticket. Log lines now render a copy with
  `PairRecord`, `RootPrivateKey`, `HostPrivateKey` and `EscrowBag` replaced —
  recursively, so a key nested inside an array is redacted too — leaving the
  request type, protocol version and frame length for diagnosis.
- **`org delete` printed "✓ removed supervision chain" over a key that was
  still there.** The store swallowed the `remove_dir_all` error (`let _ =`) and
  the CLI printed the checkmark unconditionally, exit 0. The chain is now
  removed *before* the org JSON (a failure leaves the org listed and retryable
  rather than a stranded private key), the error propagates, and the success
  line is only printed for an org that had a chain.
- **Two legacy directories with one identity reported two imports and stored
  one org.** `overwritten` was snapshotted before the loop, so a collision
  *within* a batch was invisible: the second directory replaced the first, the
  cert that survived depended on `read_dir` order, and `--json` said
  `count: 2`. The second directory is now a reported failure and the first
  import stands.
- **`org export` chose its exit code by matching an error message.** An unknown
  UUID produced `ExportError::Io("org lookup failed: …")` and the CLI grepped
  the string for exit 2. A reworded message would have silently turned a
  script-visible 2 into a 5. It is now `ExportError::OrgNotFound(Uuid)`, mapped
  by variant through an `export_exit_code` helper the tests call directly.
- **A second download of the same build could leave a truncated IPSW at the
  verified path.** The in-flight file was named `<name>.ipsw.part` — one
  deterministic name per build — so starting a second download of that build
  unlinked the first run's file and put its own in its place. The first run
  then hashed the bytes it had streamed itself (correct), renamed **the second
  run's half-written file** into `…_Restore.ipsw`, and reported success. Each
  run now writes `<name>.ipsw.<pid>-<seq>-<nanos>.part` and can only ever
  rename a file it wrote; the Download button is disabled while a build is in
  flight, and `spawn_download` refuses a duplicate outright. An abandoned
  partial is still reclaimed, but only once it is an hour old, so cleanup can
  never delete the file a running download is writing.
- **An IPSW the catalog has no digest for is refused instead of trusted.** A
  `sha256sum`-less catalog entry used to be renamed into place unverified, so a
  truncated body was indistinguishable from a good one. It is now an error, and
  the partial file is deleted. Every live catalog entry carries a digest, so
  nothing real is lost by refusing.
- **The restore is bound to the device the operator selected.** `restore::run`
  took no UDID: it drove the first device that answered — the first in
  recovery, or the first on USB — while the confirm dialog named the selection,
  so with two iPads on a bench an Erase could land on the wrong one. The
  selected UDID is now passed in, the device is identified through lockdownd
  before anything is written, the wait for recovery mode filters on its ECID,
  and the device that answers is checked against that ECID before a TSS ticket
  is requested. A selection that is absent, reachable only over Wi-Fi, or
  already in recovery (where it cannot be identified) is refused with a message
  naming it — never silently substituted.
- **A failed download kept rendering its old error on retry.** The progress
  message updated the row's byte counts but not its error, and the row picks
  its mark from the error first — so a healthy retry showed "✗ <old message>"
  for the whole fetch.
- **Restore and preflight never woke the UI.** Their progress lines, the
  preflight verdict, and the three native pickers' results all landed in the
  message channel with no repaint request, so "Checking…" and the live restore
  log only advanced when the mouse moved.
- **Orgs created by `ios-enroll` could not be imported at all.** The
  importer demanded an Apple identity UUID in the cert's subject CN, but
  the legacy tool mints its certs as plain
  `CN=Apple Configurator: <name>` — so every org the Python tool created
  itself failed with "cert subject CN does not contain Apple identity
  UUID". The id now falls back to `org.json`'s `org_id` (bare UUID or
  `com.apple.mgmt.External.<uuid>`), and to a deterministic
  certificate-derived UUID if even that is missing. Orgs whose cert did
  come from an Apple `.organization` still take the CN UUID, which is
  the identity devices were supervised under.
- **A background task's result now reaches the screen.** egui sleeps
  when there is nothing to do, so a task that finished after the
  button click that started it had to ask for a repaint or its result
  sat unseen in the message channel. Background tasks now wake the UI
  when they finish.
- **Lockdown reads no longer panic from a background task.**
  `ProdIdevice::lockdown` drives its own runtime, and calling it from
  inside a tokio worker panicked with "Cannot start a runtime from
  within a runtime". It now runs on a blocking thread.
- **Pairing was rejected by the device.** A modern iPad answered every
  `Pair` request with `InvalidPairRecord`, before it ever showed "Trust
  This Computer?", for two independent reasons:
  - **The record's certificate chain was invalid.** The `idevice`
    crate's own pairing code signs the host certificate *with the root's
    key and certificate* — `RootCertificate` and `HostCertificate` came
    out byte-identical — and marks all three certificates `CA:TRUE`.
    The chain is now built here instead, mirroring pymobiledevice3's
    certificate-authority construction: a self-signed root, host and device
    leaves signed by it,
    `CA:FALSE` on the leaves with a critical `KeyUsage`, and the device
    leaf carrying the public key the device advertises.
  - **`HostID` was lower-case.** lockdownd wants the canonical upper-case
    UUID and treats anything else as an invalid record. Verified on an
    iPad7,11 (18.3.2): the same request pairs with an upper-case
    `HostID` and fails with `InvalidPairRecord` with a lower-case one.
- **A paired device reported "the device refused the session".** Every
  read that needed a session failed on a correctly paired device.
  `LockdownClient::start_session` returns `Result<bool>` where the bool
  is *`legacy`* — whether the device needs pre-TLS SSL — not success, so
  a perfectly good session (`Ok(false)` on any modern iOS) was read as a
  refusal. Success is `Ok(_)`; only `Err` is a failure. `device info`,
  `enroll status` and the Devices screen now work against a paired
  device.
- **`enroll re-enroll --json` no longer bypasses the destructive confirmation.**
  The command performs a full MCInstall `EraseDevice` (all content and
  settings, then Setup Assistant), not a cloud-configuration-only reset.
  `--yes` is now required unconditionally — `--json` only changes the output
  format — and the reference says so.
- **`org update --address/--phone/--email` are applied instead of silently
  dropped.** Passing an empty string clears the field.
- **`config log -f` works, and the log/help usage lines show the implemented
  flags.** `-f` is the documented short form of `--follow`, and the usage
  output now includes `--level` and `--follow`, not only `--tail`.
- **Top-level help lists `device reset` and `org set-wifi`/`org clear-wifi`.**
  The verbs worked but were missing from the subcommand summary.
- **A malformed `--timeout` or `--root-validity-years` is a usage error.**
  A missing value, non-numeric text, or a value below 1 now exits 2 instead
  of silently falling back to the default.
- **`enroll run` reports the real pair-step status and warns for flags it
  ignores.** The pair step shows its actual result, and
  `--mdm-only`/`--no-verify`/`--yes` print a `note: … does nothing` on stderr
  instead of disappearing; `enroll init --intermediate-validity-years` does
  the same.
- **`enroll status` no longer prints stale "Phase 4" text.** The `MDM enrolled`
  row reads `unknown (not probed)`.
- **Files holding identities and personal data are owner-only and replaced
  atomically.** Exported `.organization` files and org JSON are now mode 0600
  on Unix and written through a temp file plus rename, so a failed write cannot
  truncate the previous copy. Supervision private keys and contact details are
  no longer world-readable, and key/secret writes no longer leave a
  half-written file.
- **Re-initialising an org's supervision chain now stages and rolls back like
  `enroll init`, and new certs carry the org's real UUID.** Replacing the chain
  restores the previous identity on failure, and the generated cert is bound to
  the org UUID instead of an all-zero placeholder.
- **The Profiles screen's "+ Build new" no longer crashes; Cancel on the Pair
  dialog really cancels; confirm dialogs stay visible when the device list
  empties.**
- **Firmware builds stay tied to the device they were fetched for, and profile
  rows attribute correctly.** Switching devices no longer offers a wrong-model
  Download; rows resolve their org via the sanitised name/UUID, and deleting a
  built profile refreshes only after the delete completes.
- **Enrollment progress now reflects what actually happened.** Abort requests
  cooperative cancellation between steps instead of only changing the UI, log
  timestamps are real push times, the stepper follows actual progress, and
  recent rows show real completion times.
- **Firmware downloads fail cleanly and cannot hang.** Partials are deleted on
  network, write, digest, and rename failures, with a message saying whether
  deletion worked; the client has connect and idle-read timeouts; a second
  concurrent download of the same build is refused; free space is checked
  before the fetch; and stale preflight verdicts are dropped when the device,
  IPSW, or work dir changes.
- **Restore execution is cancellable and finishes cleanly.** Cancellation is
  honoured at every expensive checkpoint, recovery warnings are reserved for a
  failed or cancelled teardown instead of a clean end, and USB bulk transfers
  honour a timeout instead of hanging.
- **CLI usage errors no longer panic or look successful.** A missing `device`
  verb prints usage and exits 2 while `device --help` stays 0; value flags
  accept `=` and reject dangling values; `config log --tail` is validated and
  capped, with `-n` as an alias; `device info` accepts flags before or after
  the UDID; the MDM probe resolves and actually connects; mutually exclusive
  flags are rejected; profile-build exit codes distinguish invalid data (2)
  from missing-chain/I/O (5); `org set-wifi --path` rejects credential flags;
  `device pair --timeout` is capped; device errors map to exit 3.
- **Enrollment and protocol handling is safer.** A disconnect while the device
  applies cloud config is treated as "apply started" and the run reconnects;
  cancellation is checked before the irreversible MDM install; rotated
  supervision certs are reported as a cloud-config mismatch; cancelled runs are
  not successful; expired supervision identities are refused before touching a
  device; Wi-Fi wrapper and payload identifiers are distinct; activation error
  bodies cannot panic on multibyte text; erase treats write-side disconnects as
  success; stored fingerprints accept uppercase/colon-separated forms; PEM
  parsing no longer panics on reordered markers.

### Changed

- **The binary no longer shells out to anything.** Two more
  subprocess dependencies are gone, on top of the `openssl` removal
  below:
  - **Pairing is native.** The Devices screen's `Pair` button used to
    spawn the libimobiledevice `idevicepair` CLI (and shell out to
    `which`/`where` to find it). It now runs the lockdown `Pair`
    handshake in-process, via the `idevice` crate's `pair` feature.
    The device still shows "Trust This Computer?"; we send the
    `Pair` request, wait for the answer, and hand the resulting
    pairing record to usbmuxd — the same on-disk store
    libimobiledevice's `idevicepair` writes to, so records stay
    interchangeable. This is what makes pairing work on Windows,
    where `idevicepair` was never installed anyway.
  - **"Open file" talks to the OS directly.** The Profiles screen's
    `Open` / `Reveal` actions used to spawn `xdg-open` (Linux) or
    `open` (macOS). On Linux they now call the XDG Desktop Portal
    (`org.freedesktop.portal.OpenURI`) over the session bus — the
    same call a Flatpak app makes — and on Windows they call
    `ShellExecuteW`. macOS is not a release target for this project
    and the AppKit route needs the main thread, so macOS now
    reports that the action is unsupported instead of spawning
    `/usr/bin/open`.
    - `ashpd` is pulled in with `default-features = false` and the
      `async-std` feature on purpose. `rfd` (the file picker) already
      depends on ashpd, and ashpd's `tokio` feature switches the
      *shared* `zbus` to tokio-based I/O — which would break rfd's
      synchronous picker (it blocks on `pollster`, with no tokio
      context). Staying on zbus's async-io backend keeps both
      callers working.
  - `DeviceError::Subprocess` is removed (nothing spawns processes
    any more) and two pairing-specific variants replace it:
    `DeviceError::PairingRejected` and `DeviceError::PairingTimeout`.

- **PKCS#12 handling is now pure Rust.** `.organization` encode and
  decode both run in-process through `p12-keystore` instead of
  shelling out to `openssl pkcs12`. Consequences:
  - The vendored-OpenSSL code is **deleted**, taking the Windows
    OpenSSL vendoring pipeline with it: no more slproweb installer
    download at first run, no Inno Setup extraction, and no SHA-256
    verification of the downloaded `.exe`. Nothing in the binary
    invokes `openssl` any more.
  - The `&OpensslRunner` parameter is gone from
    `export_organization`, `decode_pfx`, `import_into_store`,
    `OrgStore::import_from_apple_organization`,
    `OrgStore::import_from_legacy_ios_enroll`, and
    `apple_legacy_import::import_legacy_ios_enroll_dir`.
  - `ExportError::Openssl` is renamed to `ExportError::Pkcs12`.
  - `p12-keystore` is pinned to `=0.2.1`. That is the last release
    built on the stable `cms 0.2` / `der 0.7` / `pkcs12 0.1`
    toolchain, which cargo dual-versions cleanly alongside this
    crate's `cms 0.3.0-rc.0`. 0.3.0+ jumped to a pre-release
    `cms 0.3.0-pre.1` whose `hybrid-array` expectations don't
    compile in this dep tree — so **don't relax the `=` pin**
    without re-testing the build.
  - Wire-format compatibility is fenced by interop tests:
    three tests round-trip a cert through both `openssl pkcs12` and
    `p12-keystore` in all four encode × decode directions and
    require an identical certificate SHA-256 fingerprint. A future
    change to the PFX shape that Apple Configurator 2 wouldn't accept
    fails there first.

### Fixed

- PKCS#12 decode errors now distinguish "wrong password" from
  "malformed file". Previously the distinction came from substring-
  matching the upstream `Display` string, which happened to work
  against `p12-keystore 0.2.1`'s "MAC tag mismatch" but would have
  silently degraded if that wording changed. Classification is now on
  the typed error variant. The one variant that carries no type at all
  (`Pkcs5Error(String)` — p12-keystore flattens `pkcs5::Error` into a
  string before we see it) is reported as "wrong password, or the file
  is corrupt" rather than guessed at from its wording.
- Supervision private keys are validated as PKCS#8 on both the encode
  and decode paths. A `-----BEGIN PRIVATE KEY-----` header wrapping
  PKCS#1 or SEC1 bytes previously round-tripped into
  `ApplePkcs12Identity::key_pkcs8_der` mislabelled as PKCS#8, and
  would only fail much later and far less legibly in the CMS signing
  path (`escalate`). The check is structural — PKCS#8's second DER
  element is an AlgorithmIdentifier SEQUENCE where PKCS#1 and SEC1
  have an INTEGER — so it needs no per-algorithm parser.

### Added

- `configuratorlinux device pair <udid>` — the CLI half of the
  pairing flow described in `docs/specs/cli-reference.md`, which was
  documented but never implemented. Runs the lockdown trust handshake
  in-process; the device shows "Trust This Computer?" and the
  operator taps Trust on the device. `--timeout <seconds>`
  (default 60) bounds the wait for that answer. Exit codes: 0
  success, 2 unknown UDID, 3 user rejected or timed out, 4 usbmuxd
  unreachable.
- Headless layout-regression tests:
  every screen renders through `egui::Context::run` at 800 / 1000 / 1200 /
  1500 px and asserts nothing paints past the viewport's right edge, plus
  guard tests that the narrow-viewport fixes didn't delete widgets.
- `org import` CLI subcommand and GUI "Import…" button: adopt an Org JSON
  (+ its supervision cert chain) from another location into the canonical
  config dir. Single-file (`--from <org.json>`) and full-backup
  (`--from-dir <backup>`) modes. Idempotent re-import with `--yes`/GUI
  confirmation. Fingerprint-validated on import (exit 5 on chain error).
- `rfd = "0.15"` GUI dependency for native file / directory pickers on the
  Orgs screen.
- Legacy `apple_device_cli/orgs/<name>/` (ios-enroll) org import:
  `configuratorlinux org import --from-ios-enroll <dir>` adopts the
  layout the original ios-enroll Python tool wrote (`cert.der` +
  `key.der` + `org.json`) into the canonical store. The Apple identity
  UUID is extracted from the cert's subject CN — `CN=Apple Configurator:
  <name> (<UUID>)` — not from `org.json`'s `org_id` field (which is an
  ios-enroll-internal value), so re-enrolling devices preserves the
  original cert chain and the same identity UUID (devices don't get
  re-minted under a new cert). JSON output adds the `format:
  "ios-enroll-legacy"` discriminator and the existing
  `apple_organization: bool` stays `false` (it's the legacy
  Python-tool layout, not an Apple Configurator 2 export).
- Apple Configurator 2 `.organization` file detection **and full PKCS#12
  decode** on the `org import` CLI and GUI. The file extension and a
  plist-with-`identityReference` sniff are routed to
  `OrgStore::import_from_apple_organization`; the plist metadata
  (`name`, `UUID`, `mdmServer`) is parsed and validated; the embedded
  PBES2 PKCS#12 blob is decoded in-process (pure Rust — see the
  "Changed" entry above; it was the system `openssl` CLI on
  Linux/macOS and a SHA-256-verified vendored `openssl.exe` on Windows
  when this feature was first written). Wrong password surfaces as a
  clear `OrgError::Invalid`.
- `org export <UUID> --to <path.organization>` — round-trip partner to
  `org import`. Builds a PKCS#12 PFX (password `"password"`, the Apple
  default) from the org's supervision chain, wraps it in a binary plist
  with the canonical Apple keys (`name`, `UUID`, `mdmServer`, optional
  `address`/`phone`/`email`, `identityReference` as `<data>`), writes
  to disk. End-to-end proven: `enroll init` → `org export` → `org
  import` preserves UUID + cert fingerprint byte-for-byte.
- Optional `address` / `phone` / `email` on the `Org` struct (all
  `Option<String>`, backward compatible). Imported `.organization`
  files populate them; new `org create --address … --phone … --email …`
  accepts them. Exported `.organization` files include them when set.
- `enroll init` now generates certs in Apple Configurator 2 format:
  `CN=Apple Configurator: <name> (<UUID>), O=<name>, C=US`,
  self-signed, **20-year** default validity, **RSA-2048** default
  key type. New `--key-type {rsa-2048|ecdsa-p256}` flag for opt-in
  ECDSA P-256 (needed by the Phase 4 `escalate()` signing path until
  the CMS layer is generalized to RSA). Subject format is the
  reverse-engineered Apple-Configurator-2 magic prefix documented in
  `docs/specs/apple-organization-format.md`.
- Apple Configurator 2 `.organization` import works on every platform with
  no external tooling: the PKCS#12 blob is decoded in-process. It previously
  required the system `openssl` on Linux/macOS and a downloaded,
  silently-installed OpenSSL on Windows.

### Fixed

- GUI layout overflowed the window at narrow viewport widths. Every screen
  now wraps instead of overflowing:
  - Status bar (app version / device count) and the org + profile count
    footer row use `horizontal_wrapped` with wrapping labels.
  - Devices toolbar (`N connected · last polled …` + filter + refresh)
    stacks instead of colliding.
  - Org card headers wrap, so the `Delete` / `Build profile` /
    `Generate cert chain` actions stay on screen for long org names.
  - Enrollment stepper (Prepare → Assign Org → Apply → Verify) wraps
    within an explicitly-widthed layout region instead of growing past the
    central panel.
  - Empty-state subtitles wrap.
  - Toasts size to `min(340, screen.width() - 24)` and wrap their body, so
    they no longer hang off the right edge on small windows.

### Fixed

- `enroll` and `profile` subcommands could not find the org store unless
  `--config-dir` was passed. The entry point hands every subcommand a `None`
  default, and only `org` / `config` fell back to
  `OrgStore::from_xdg()` — so the README's `profile build <UUID> --out
  <path>`, `enroll init --org <UUID>`, and `org create`'s own "Next: run
  …" hint all failed with `error: no config dir (pass --config-dir)`.
  Both now resolve the XDG config dir like `org` / `config` do.
- `profile build` printed a mangled size: `(4.13 kB, bytes)`. Now
  `(4.13 kB, 4129 bytes)`.

### Fixed

- **A misspelt flag is now a usage error, not a silent no-op.** Every verb
  accepted any `--flag` it did not recognise and ignored it, so
  `org create --name Acme --mdm-url … --adress "1 Main St"` created the org
  with the address dropped, and `enroll init --key-typ ecdsa-p256` rotated the
  supervision chain with the default key type instead of the one asked for.
  Each verb now carries a table of the flags it accepts (plus the global
  flags), rejects anything else with `error: unknown flag --x for <verb>` and
  its own usage line, and exits 2 *before* the verb runs — so a typo cannot
  have a side effect. A flag the reference documents as accepted-but-ignored
  (`org create --notes`) stays accepted and now says on stderr that it stores
  nothing.
- **`device pair --timeout` bounds the whole attempt.** The deadline was only
  checked after a reply arrived, so a peer that accepted the connection and
  then said nothing — a wedged usbmuxd, a half-open connection to a device
  that has gone away — left the flag bounding nothing and the verb hanging.
  The pairing conversation now runs inside `tokio::time::timeout_at`, so a
  silent peer fails as `PairingTimeout`. That also bounds host-key generation,
  which is the slow part of a debug build; `--timeout 300` is the documented
  answer to it.
- **`device list` blamed usbmuxd for every failure.** An enumeration error was
  folded into an empty list, so the verb printed "(no devices connected —
  start usbmuxd and plug in an iOS device)" and exited 4 whether the daemon
  was missing, running with nothing attached, or running but not openable by
  this user — and pointed at the wrong fix for two of the three. The
  enumeration error is now returned and reported by cause: `usbmuxd is not
  reachable: <transport detail>` versus `permission denied on the usbmuxd
  socket: <detail>` (with a hint naming the group / udev rule). The exit code
  stays 4 for the class; the message is what distinguishes them.
- **The device state column keyed off English text.** `DeviceError` gained
  typed `UsbmuxdUnavailable`, `PermissionDenied` and `SessionRefused`
  variants, and the classifier now derives device state
  from the variant instead of matching the message. The one classification
  that still read text — `NotPaired`, inferred from the daemon's wording
  because `idevice` exposes no variant for it — is now classified **by
  construction** instead: a pair-record read on a device already known
  attached fails only when there is no usable record, so any
  `UnexpectedResponse` from that read *is* `NotPaired`, whatever it says;
  transport faults
  keep their own variants. A reworded upstream message can no longer move
  a device between `unpaired` and `locked`, and a record that fails to
  parse now offers Pair instead of reporting a generic lockdown fault.
- **`PairingChain`'s `Debug` printed its two PEM private keys.** A panicking
  assertion or a `{chain:?}` log line rendered them as decimal `Vec<u8>`
  arrays — key material in a support ticket. `Debug` is hand-written now and
  reports sizes; the keys render as `<redacted N bytes>`.
- **The Firmware screen `stat`'d every build row every frame.** The "already
  downloaded" answer was a `stat` per row, and the screen renders every build
  at 60 fps — thousands of syscalls a second on the UI thread for an answer
  that changes only when the directory changes or a download finishes. The
  answers are cached in `FirmwareState`, and the cache is dropped on
  `FirmwareDirChosen`, on `FirmwareDownloaded`, and whenever `firmware_dir`
  differs from the directory the answers were computed for.

### Removed

- AppImage build (Linux packaging now targets Windows MSI only). `packager.toml`
  no longer configures `[appimage]`; the `formats` list is `["wix"]` and the
  `cargo packager -f wix` Windows MSI build is the sole release artifact.
  `docs/RELEASING.md` and `README.md` updated. No `cargo-packager` Linux
  install is required to build a release.

## [0.1.0] — 2026-10-14

Initial release. Single-device supervised iOS enrollment, Linux (AppImage) and Windows (MSI, unsigned) bundles.

> **Publication note:** the `v0.1.0` tag exists only in local history. It was
> never pushed, there is no GitHub Release or binary asset for it, and the
> changelog entry is kept as history rather than as a download claim.

### Added

- Initial project scaffold (`cargo build`, `cargo test`, `cargo run` work).
- CLI subcommands:
  - `device list` / `device info <UDID>` — USB device enumeration + lockdown introspection.
  - `device pair <UDID>` — wraps `idevicepair` for pairing prompt.
  - `org list` / `org create --name --mdm-url` / `org delete <UUID>` / `org update <UUID>`.
  - `profile build <UUID> --out <path>` — produces a `.mobileconfig` containing MDM + skip-setup payloads.
  - `enroll init --org <UUID>` — generates the per-org supervision cert chain (root + intermediate) with `rcgen`.
  - `enroll run --org --udid` — DIY `MobileConfigService` (`com.apple.mobile.MCInstall`) implementation that escalates via a keybag, sets cloud config, and installs the profile silently.
  - `enroll validate`, `enroll status`, `enroll activate`, `enroll re-enroll`.
  - `keychain` — local state inspection helpers.
- GUI shell (egui 0.29 / eframe 0.29, dark theme, capability-gated controls):
  - **Devices** screen — live 2s polling, side panel, action menu.
  - **Orgs** screen — list + new-org modal + delete confirm.
  - **Enrollment** screen — stepper (Prepare → Assign Org → Apply → Verify) with live log.
  - **Profiles** screen — on-disk profile browser + build trigger.
  - **About** screen — version table, capability summary, state-location paths.
- Support modules: theme, toast, confirm dialog, empty-state helpers, shimmers.
- Async runtime wiring (`tokio` + `AppMessage` channel).
- Runtime capability table (`src/capabilities.rs`) — every UI control gates on `Capability::is_available`.
- Local CI scripts: `scripts/ci.sh` (Linux), `scripts/ci.ps1` (Windows).
- `packager.toml` — cargo-packager v0.11.8 config for AppImage (Linux) and WiX MSI (Windows).
- `assets/linux/99-apple-device.rules` — udev rules for non-root iOS USB access.
- `LICENSE` (MIT), `CHANGELOG.md`, `docs/RELEASING.md`, `docs/screenshots/README.md`.
- All-platform docs: design (`docs/ui/mockup.html`, `empty-states.html`, `modals.html`), flows (`docs/flows/README.md`, `index.html`), specs (`docs/specs/`), phase plans (`docs/plans/`).

### Known limitations

- macOS is not supported (Apple Configurator 2 covers it; D1 decision).
- No DEP / Apple Business Manager / ASM enrollment — needs Apple-account tokens + server component (v2+).
- No bulk operations — single-device flow only in v1; bulk composes via shell loops around the CLI (D5.1 decision).
- Windows MSI is **unsigned** — SmartScreen will show "Windows protected your PC" on first run; user clicks "More info" → "Run anyway" (D4 decision, no Authenticode certificate available).
- AppImage on Linux does not bundle system GUI libs (libwayland, libX11, libGL, libudev1); install them via your distro package manager. udev rule must be installed manually — `scripts/` does not run post-install on AppImage.
- No `crates.io` publish — `publish = false` in `Cargo.toml` is intentional (D3 decision).
- No docs site (mdbook) — README + `docs/` is enough for v1 (D2 decision).
