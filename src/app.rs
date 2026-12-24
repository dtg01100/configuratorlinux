//! Top-level egui app state.
//!
//! The app owns:
//!   * an [`OrgStore`] (resolved from `directories::ProjectDirs` or `--config-dir`)
//!   * a [`tokio::runtime::Runtime`] for spawning background work
//!   * an [`mpsc::channel`](std::sync::mpsc) for child-task results
//!   * a [`ToastStack`](crate::ui::toast::ToastStack) of transient notifications
//!   * one state struct per screen (selections, scratch buffers, modal state)
//!
//! Each screen reads from these fields and dispatches work via
//! [`App::spawn`]. Heavy backend calls (`OrgStore::list`, `list_devices`,
//! `enrollment::run`) are pushed onto the runtime; their results arrive
//! on `rx` and are drained at the top of `update`.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::capabilities::Capability;
use crate::device::idevice_trait::Idevice;
use crate::device::list::{list_devices, DeviceSummary};
use crate::device::ProdIdevice;
use crate::enrollment::{EnrollmentResult, StepStatus};
use crate::org::Org;
use crate::org_store::OrgStore;
use crate::ui::devices::DevicesState;
use crate::ui::enrollment::EnrollmentState;
use crate::ui::firmware::FirmwareState;
use crate::ui::orgs::OrgsState;
use crate::ui::profiles::ProfilesState;
use crate::ui::theme;
use crate::ui::toast::{Toast, ToastKind, ToastStack};

// ── top-level Screen enum ─────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Devices,
    Orgs,
    Enrollment,
    Firmware,
    Profiles,
    About,
}

impl Screen {
    pub const ALL: &'static [Screen] = &[
        Screen::Devices,
        Screen::Orgs,
        Screen::Enrollment,
        Screen::Firmware,
        Screen::Profiles,
        Screen::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Screen::Devices => "Devices",
            Screen::Orgs => "Orgs",
            Screen::Enrollment => "Enrollment",
            Screen::Firmware => "Firmware",
            Screen::Profiles => "Profiles",
            Screen::About => "About",
        }
    }
}

// ── AppMessage: what background tasks send back ────────────────────

/// All inter-task messages. Variants are pushed onto `tx` from
/// `tokio::spawn`'d futures; `App::update` drains `rx` each frame.
#[derive(Debug)]
pub enum AppMessage {
    /// A list of devices was fetched.
    DeviceList(Vec<DeviceSummary>),
    /// A list of orgs was fetched from `OrgStore`.
    OrgList(Vec<Org>),
    /// The org-store poll failed; arms the retry gate like DevicePollFailed.
    OrgPollFailed(String),
    /// Single org mutation completed (create / delete / update).
    OrgMutated(Result<OrgMutation, String>),
    /// Enrollment orchestrator finished (one of pair/push/verify may have
    /// failed). Carries the run id so a result from a superseded run cannot
    /// clear a newer run's state.
    EnrollmentFinished {
        run_id: u64,
        result: Result<EnrollmentResult, String>,
    },
    /// Enrollment screen: one step of the live run started (`status: None`)
    /// or finished (`Some(status)`).
    EnrollmentStep {
        run_id: u64,
        step: usize,
        status: Option<StepStatus>,
    },
    /// Enrollment screen: a line for the live log of `run_id`.
    EnrollmentLog {
        run_id: u64,
        level: LogLevel,
        line: String,
    },
    /// Firmware screen: a line for the restore activity log. Separate from
    /// [`AppMessage::EnrollmentLog`] because it belongs to a different
    /// screen's log buffer.
    FirmwareLogLine(LogLevel, String),
    /// An error from a background task that doesn't fit elsewhere.
    BackgroundError(String),
    /// A user-facing outcome from a background task (toast).
    ToastResult(crate::ui::toast::ToastKind, String),
    /// Devices screen: the usbmuxd poll failed. Carries the reason so the
    /// empty state can name the actual problem (usbmuxd down, socket not
    /// ours to open, …) instead of telling the operator to start a daemon
    /// that may already be running.
    DevicePollFailed(String),
    /// Devices screen: one line from the syslog tail for `udid`.
    /// Lines are append-only and bounded by the panel (see
    /// `render_syslog_side`); a line for a device whose panel is no
    /// longer open is dropped by the handler.
    SyslogLine { udid: String, line: String },
    /// Devices screen: an AFC listing finished. `Ok(entries)` carries
    /// the formatted rows; `Err(message)` is the device failure to
    /// toast. A result for a panel that is no longer open is dropped
    /// by the handler.
    AfcListed {
        udid: String,
        path: String,
        result: Result<Vec<String>, String>,
    },
    /// Profiles screen: list of .mobileconfig files in the profiles dir.
    /// `generation` is the scan's sequence number; a list from an older
    /// scan is ignored so a scan that started before a delete cannot
    /// resurrect the deleted row after the post-delete refresh.
    ProfileList {
        generation: u64,
        profiles: Vec<ProfileEntry>,
    },
    /// Profile build completed.
    ProfileBuilt(Result<ProfileEntry, String>),
    /// Profile delete finished. The handler refreshes the list only after
    /// the file is actually gone, so a scan cannot race the delete and keep
    /// the deleted row on screen.
    ProfileDeleted(Result<String, String>),
    /// "Open in file manager" / "open file" succeeded or failed.
    OpenedFile(Result<(), String>),
    /// Devices screen: the pairing handshake finished for a UDID.
    /// Carries the UDID on success so the handler can refresh just
    /// that row, and an error message on failure.
    PairResult {
        udid: String,
        result: Result<(), String>,
    },
    /// Devices screen: a Reset/Restart/Recovery task finished. Clears the
    /// per-UDID in-flight guard and toasts the outcome.
    DeviceActionResult {
        udid: String,
        kind: crate::ui::toast::ToastKind,
        text: String,
    },
    /// Firmware screen: preflight finished. `Err` means we could not
    /// even reach a verdict (device unreachable, IPSW unreadable).
    ///
    /// Carries the inputs the verdict is about, because "ready to restore" is
    /// only true for that device + IPSW + behavior + work directory. The
    /// handler drops a result whose inputs no longer match what is on screen
    /// (the operator changed something while the check ran), and
    /// `board_ids` is the identity the check read, so a report for a different
    /// physical device wearing the same UDID is dropped too.
    FirmwareChecked {
        inputs: crate::ui::firmware::CheckInputs,
        board_ids: Option<(u64, u64)>,
        result: Result<crate::firmware::preflight::PreflightReport, String>,
    },
    /// Firmware screen: the operator picked an IPSW in the file dialog.
    FirmwarePathChosen(String),
    /// Firmware screen: the operator picked a work directory.
    WorkDirChosen(String),
    /// Firmware screen: the operator picked a directory for downloaded
    /// firmware.
    FirmwareDirChosen(String),
    /// Firmware screen: one rendered progress line from a running restore.
    FirmwareProgress(String),
    /// Firmware screen: the restore ended, one way or another.
    RestoreFinished {
        udid: String,
        device_name: String,
        ipsw: String,
        behavior: crate::firmware::ipsw::RestoreBehavior,
        outcome: crate::firmware::restore::RestoreOutcome,
    },
    /// Firmware screen: the device list from the firmware catalog
    /// arrived (or could not be fetched). `generation` identifies the fetch
    /// that produced it: a failure from an older fetch must not clear the
    /// state of a newer one that is still in flight.
    FirmwareCatalogLoaded {
        generation: u64,
        result: Result<crate::firmware::catalog::Catalog, String>,
    },
    /// Firmware screen: the build list for one device arrived (or could not
    /// be built). `identifier` keys the list; `udid` says which in-flight
    /// request it answers, and `generation` which fetch, so a late response
    /// for a previously selected device (or a superseded fetch) is dropped
    /// instead of rendered under the current one.
    FirmwareDeviceCatalogLoaded {
        generation: u64,
        udid: String,
        identifier: String,
        result: Result<crate::firmware::catalog::DeviceCatalog, String>,
    },
    /// Firmware screen: a device's board id and chip id were read (or
    /// could not be read).
    ///
    /// These identify the device even when it refuses the lockdown
    /// session, so they are what lets a locked device be matched
    /// against the catalog's board table.
    FirmwareDeviceBoardIds {
        /// Generation of the catalog fetch that read them; a superseded
        /// fetch must not overwrite/erase the newer fetch's cache.
        generation: u64,
        udid: String,
        board_ids: Option<(u64, u64)>,
    },
    /// Firmware screen: a download's progress moved.
    FirmwareDownloadProgress(crate::firmware::download::Progress),
    /// Firmware screen: a download finished successfully. Carries the
    /// path so the IPSW field can be filled in — but only when the device
    /// the download was started for is still the selected one, which is why
    /// the message carries that device and its product type.
    FirmwareDownloaded {
        path: String,
        label: String,
        /// UDID selected when the download was started.
        udid: Option<String>,
        /// Product type the download was for, for the log line.
        product_type: Option<String>,
    },
    /// Firmware screen: a download failed. The message says why — a
    /// digest mismatch also says the file was deleted.
    FirmwareDownloadFailed { label: String, error: String },
    /// Orgs screen: a batch import from an `ios-enroll` store
    /// finished. Carries counts for the summary toast; the org list
    /// is refreshed by the handler.
    LegacyStoreImported(Result<LegacyStoreSummary, String>),
    /// Orgs screen: an import was refused because it would replace
    /// existing orgs. The payload is everything needed to re-run it once
    /// the operator confirms; nothing has been written at this point.
    OrgImportNeedsConfirm(crate::ui::orgs::PendingImport),
}

/// What a batch `ios-enroll` store import brought in. Mirrors
/// [`crate::apple_legacy_import::LegacyStoreImport`] as plain counts
/// and display strings so the UI layer doesn't hold org structs.
#[derive(Debug, Clone, Default)]
pub struct LegacyStoreSummary {
    pub names: Vec<String>,
    pub overwritten: usize,
    pub skipped: usize,
    /// First few failure messages, `path: reason`.
    pub failures: Vec<String>,
    pub derived: usize,
}

impl LegacyStoreSummary {
    /// One-line headline for the toast.
    pub fn headline(&self) -> String {
        let mut s = format!(
            "imported {} from ios-enroll",
            crate::ui::plural(self.names.len(), "org", "orgs")
        );
        if self.overwritten > 0 {
            s.push_str(&format!(", {} overwritten", self.overwritten));
        }
        if self.skipped > 0 {
            s.push_str(&format!(", {} skipped", self.skipped));
        }
        if !self.failures.is_empty() {
            s.push_str(&format!(", {} failed", self.failures.len()));
        }
        s
    }
}

/// Outcome of a `org create` / `org delete` / `org update`.
#[derive(Debug, Clone)]
pub struct OrgMutation {
    pub verb: &'static str,
    pub org_name: String,
}

/// A handle a background task can use to wake the UI.
///
/// egui sleeps when there is nothing to do, so a task that finishes
/// while the app is idle has to ask for a repaint or its result is
/// never drawn. This is the idiomatic way to do that from outside the
/// UI thread.
///
/// The inner context is `None` until the first frame has run, in which
/// case there is nothing on screen to repaint and [`RepaintHandle::wake`]
/// is a no-op.
#[derive(Debug, Clone, Default)]
pub struct RepaintHandle(Option<egui::Context>);

impl RepaintHandle {
    /// Ask the UI to repaint now.
    pub fn wake(&self) {
        if let Some(ctx) = &self.0 {
            ctx.request_repaint();
        }
    }
}

/// A cloneable message sender that wakes the UI after a successful send.
///
/// Background tasks clone `app.tx` instead of a bare `Sender`; a result
/// that lands while egui is asleep then still asks for a repaint instead
/// of waiting for the next input event.
#[derive(Debug, Clone)]
pub struct AppTx {
    tx: Sender<AppMessage>,
    ctx: Arc<std::sync::Mutex<Option<egui::Context>>>,
}

impl AppTx {
    /// Returns whether the message was queued (the receiver is gone after
    /// shutdown). Wakes the UI when it was.
    pub fn send(&self, msg: AppMessage) -> bool {
        if self.tx.send(msg).is_err() {
            return false;
        }
        if let Ok(slot) = self.ctx.lock() {
            if let Some(ctx) = slot.as_ref() {
                ctx.request_repaint();
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Ok,
    Err,
    Accent,
}

impl LogLevel {
    pub fn color(self) -> egui::Color32 {
        match self {
            LogLevel::Info => theme::FG_MUTED,
            LogLevel::Ok => theme::SUCCESS,
            LogLevel::Err => theme::ERROR,
            LogLevel::Accent => theme::ACCENT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProfileEntry {
    pub path: PathBuf,
    pub org_name: String,
    pub built_at: Option<chrono::DateTime<chrono::Utc>>,
    pub size_bytes: u64,
    pub fingerprint_short: String,
}

// ── App ────────────────────────────────────────────────────────────

pub struct App {
    pub selected_screen: Screen,

    // Backends.
    pub store: Arc<OrgStore>,
    pub idevice: Arc<dyn Idevice>,

    // Async plumbing.
    pub runtime: tokio::runtime::Runtime,
    pub tx: AppTx,
    pub rx: Receiver<AppMessage>,
    /// The egui context, captured on the first frame.
    ///
    /// Background tasks need it to wake the UI: egui sleeps when
    /// nothing is happening, so a task that finishes while the app is
    /// idle has to ask for a repaint or its result is never drawn.
    /// See [`App::repaint`].
    ctx: Option<egui::Context>,

    // Cached data (re-populated by background tasks).
    pub orgs: Vec<Org>,
    pub devices: Vec<DeviceSummary>,
    pub last_device_poll: Option<Instant>,
    pub last_org_poll: Option<Instant>,
    pub profiles: Vec<ProfileEntry>,
    /// Sequence number of the newest profile scan.
    ///
    /// `ProfileList` carries the generation it was started with; only the
    /// newest scan may replace the list, so a scan that started before a
    /// delete cannot resurrect the deleted row when it finishes late.
    pub profiles_scan_generation: u64,

    // Transient UI. ToastStack (not a bare Vec) owns the cap and the
    // repeat suppression — every `self.toasts.push(...)` goes through it.
    pub toasts: ToastStack,

    // Per-screen state.
    pub devices_state: DevicesState,
    pub orgs_state: OrgsState,
    pub enrollment_state: EnrollmentState,
    pub firmware_state: FirmwareState,
    pub profiles_state: ProfilesState,
}

impl App {
    /// Build an app with the production device backend. Used by `main.rs`.
    pub fn new(config_dir_override: Option<PathBuf>) -> Self {
        let store = match config_dir_override {
            Some(p) => OrgStore::new(&p),
            None => OrgStore::from_xdg().unwrap_or_else(|_| {
                // Fall back to a tmp dir if ProjectDirs fails (sandbox
                // environments with no HOME). The app still runs.
                let tmp = std::env::temp_dir().join("configuratorlinux-fallback");
                let _ = std::fs::create_dir_all(&tmp);
                OrgStore::new(&tmp)
            }),
        };
        Self::with_store_and_idevice(Arc::new(store), Arc::new(ProdIdevice::new()))
    }

    /// Test-only constructor: a real `OrgStore` over `tmp` + a mock idevice.
    #[cfg(test)]
    pub fn for_testing(tmp: &std::path::Path, idevice: Arc<dyn Idevice>) -> Self {
        Self::with_store_and_idevice(Arc::new(OrgStore::new(tmp)), idevice)
    }

    fn with_store_and_idevice(store: Arc<OrgStore>, idevice: Arc<dyn Idevice>) -> Self {
        let (raw_tx, rx) = mpsc::channel();
        let tx = AppTx {
            tx: raw_tx,
            ctx: Arc::new(std::sync::Mutex::new(None)),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("build tokio runtime");
        // Initial first-run detection: empty orgs = first run.
        let first_run = store.list().map(|o| o.is_empty()).unwrap_or(true);
        let mut app = Self {
            selected_screen: if first_run {
                Screen::Orgs
            } else {
                Screen::Devices
            },
            store,
            idevice,
            runtime,
            tx,
            rx,
            orgs: Vec::new(),
            devices: Vec::new(),
            ctx: None,
            last_device_poll: None,
            last_org_poll: None,
            profiles: Vec::new(),
            profiles_scan_generation: 0,
            toasts: ToastStack::default(),
            devices_state: DevicesState::default(),
            orgs_state: OrgsState::default(),
            enrollment_state: EnrollmentState::default(),
            firmware_state: FirmwareState {
                firmware_dir: default_firmware_dir(),
                ..FirmwareState::default()
            },
            profiles_state: ProfilesState::default(),
        };
        // Kick off the first data load so screens render with content.
        app.refresh_orgs();
        app.refresh_devices();
        app.refresh_profiles();
        app
    }

    // ── background-task helpers ───────────────────────────────────

    /// Spawn a future on the app's runtime. The future must be `'static`;
    /// clone any `Arc`s it needs before calling.
    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.runtime.spawn(fut);
    }

    /// Build a `.mobileconfig` profile for one org on a blocking thread
    /// and post the result as [`AppMessage::ProfileBuilt`].
    ///
    /// Both build entry points (the orgs card button and the profiles
    /// screen modal) funnel here: the bodies were identical except the
    /// profiles copy stubbed `fingerprint_short` with "—" and used `Utc::now()`
    /// for `built_at`, while orgs read the real mtime and first 4 bytes
    /// of SHA-256. One implementation, so the two screens cannot drift.
    pub fn spawn_profile_build(&self, id: uuid::Uuid) {
        let store = self.store.clone();
        let tx = self.tx.clone();
        self.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let org = store.get(id).map_err(|e| e.to_string())?;
                if org.supervision_chain.is_none() {
                    return Err("run `enroll init` first".to_string());
                }
                let dir = store.config_dir().join("profiles");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
                let stem = profile_file_stem(&org, &date);
                let path = dir.join(format!("{stem}.mobileconfig"));
                let bytes = crate::profile::ProfileBuilder::new(&org)
                    .build_bytes()
                    .map_err(|e| e.to_string())?;
                crate::secret_fs::write_atomic(&path, &bytes).map_err(|e| e.to_string())?;
                let md = std::fs::metadata(&path).map_err(|e| e.to_string())?;
                let built_at = chrono::DateTime::<chrono::Utc>::from(
                    md.modified().unwrap_or(std::time::SystemTime::now()),
                );
                // First 4 bytes of SHA-256 → 8 hex chars.
                use sha2::{Digest, Sha256};
                let mut h = Sha256::new();
                h.update(&bytes);
                let digest = h.finalize();
                let fingerprint_short: String = digest[..4]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
                    + "…";
                Ok(ProfileEntry {
                    path,
                    org_name: org.name.clone(),
                    built_at: Some(built_at),
                    size_bytes: md.len(),
                    fingerprint_short,
                })
            })
            .await;
            match res {
                Ok(Ok(p)) => {
                    let _ = tx.send(AppMessage::ProfileBuilt(Ok(p)));
                }
                Ok(Err(e)) => {
                    let _ = tx.send(AppMessage::ProfileBuilt(Err(e)));
                }
                Err(e) => {
                    let _ = tx.send(AppMessage::ProfileBuilt(Err(e.to_string())));
                }
            }
        });
    }

    /// A cloneable handle that wakes the UI.
    ///
    /// A spawned future cannot borrow `&self`. This hands back a
    /// [`RepaintHandle`] — an owned `egui::Context` clone, which is
    /// cheap, `Send`, and callable from a background task.
    pub fn repaints(&self) -> RepaintHandle {
        RepaintHandle(self.ctx.clone())
    }

    /// Record the egui context and make it visible to `tx` sends.
    fn remember_ctx(&mut self, ctx: &egui::Context) {
        self.ctx = Some(ctx.clone());
        if let Ok(mut slot) = self.tx.ctx.lock() {
            *slot = Some(ctx.clone());
        }
    }

    /// Test-only seam: capture `ctx` the way the first frame does.
    ///
    /// `App::update` is the only production caller that stores the
    /// context, and it needs an `eframe::Frame`, which cannot be built
    /// off the winit thread. Tests that care whether a background task
    /// actually wakes the UI therefore need this: without a captured
    /// context, [`App::repaints`] hands out a no-op
    /// [`RepaintHandle`] and the wake under test cannot be observed at
    /// all.
    #[cfg(test)]
    pub(crate) fn attach_context_for_test(&mut self, ctx: &egui::Context) {
        self.remember_ctx(ctx);
    }

    /// Test-only seam: peek at queued background messages.
    ///
    /// `Receiver::try_recv` takes `&self`, so this borrows rather than
    /// consuming the receiver, and — unlike [`App::drain_messages`] — it
    /// does **not** request a repaint. That matters: a test asking
    /// "did the task wake the UI?" must not wake the UI itself while
    /// checking whether the task ran.
    #[cfg(test)]
    pub(crate) fn rx_for_test(&self) -> &Receiver<AppMessage> {
        &self.rx
    }

    /// Drain pending background messages and apply them to the app
    /// state. Called at the top of every `update` frame.
    ///
    /// egui is event-driven: after a frame is painted the app goes
    /// idle until something asks for a repaint. A background task that
    /// posts a message therefore does **not** wake the UI up on its
    /// own — the message sits in the channel until some other event
    /// (a mouse move, a resize, a timer) causes another frame.
    ///
    /// That is invisible for the device and org polls, because those
    /// are kicked off from inside `update` and so always have a frame
    /// pending. It is very visible for a button-initiated background
    /// task: click "Refresh firmware catalog", the fetch completes in
    /// 300 ms, and the screen still reads "Loading firmware
    /// catalog…" because nothing ever asked for a repaint.
    ///
    /// So: if we drained anything, ask for a repaint. The message that
    /// just arrived changes what should be on screen, and the screen
    /// has to be told.
    fn drain_messages(&mut self, ctx: &egui::Context) {
        let mut got_any = false;
        while let Ok(msg) = self.rx.try_recv() {
            tracing::debug!("drain: applying a message");
            self.apply_message(msg);
            got_any = true;
        }
        if got_any {
            tracing::debug!("drain: requesting repaint");
            ctx.request_repaint();
        }
    }

    fn apply_message(&mut self, msg: AppMessage) {
        match msg {
            AppMessage::DeviceList(devs) => {
                self.devices = devs;
                self.devices_state.last_poll_error = None;
                self.devices_state.last_refresh_ago = "just now".into();
                self.last_device_poll = Some(Instant::now());
                // A preflight verdict is about a connected device. If the
                // selected one has gone, the verdict must not stay on screen
                // next to a Restore button.
                if let Some(selected) = self.firmware_state.selected_device.clone() {
                    if !self.devices.iter().any(|d| d.udid == selected) {
                        self.firmware_state.clear_report();
                    }
                }
            }
            AppMessage::DevicePollFailed(e) => {
                // Keep the last good list on screen; the reason rides in the
                // empty state and in a toast. The field behind "last polled"
                // was never assigned, so that line ended in a dangling
                // "last polled " on every screen.
                self.devices_state.last_poll_error = Some(e.clone());
                self.devices_state.last_refresh_ago = "just now".into();
                // Arm the 2-second poll gate on failure too. Leaving this
                // None spawned a fresh device poll on every frame while
                // usbmuxd was down — a CPU spin behind the error toast.
                self.last_device_poll = Some(Instant::now());
                self.toasts.push(Toast::new(ToastKind::Error, e));
            }
            AppMessage::SyslogLine { udid, line } => {
                // Append to the open panel for this device. A closed
                // panel drops the line — the tail task notices the
                // close on its next send failure and exits.
                if let Some(panel) = self.devices_state.syslog_panel.as_mut() {
                    if panel.udid == udid {
                        panel.lines.push(line);
                        // Bounded: the panel shows the most recent
                        // lines, not a full session history.
                        const MAX_PANEL_LINES: usize = 500;
                        if panel.lines.len() > MAX_PANEL_LINES {
                            let drop = panel.lines.len() - MAX_PANEL_LINES;
                            panel.lines.drain(..drop);
                        }
                    }
                }
            }
            AppMessage::AfcListed { udid, path, result } => {
                // Fill the open panel for this device/path. A closed
                // panel drops the result; a failure toasts instead of
                // leaving the panel silently empty.
                let open_for = self
                    .devices_state
                    .afc_panel
                    .as_ref()
                    .is_some_and(|p| p.udid == udid && p.path == path);
                if open_for {
                    match result {
                        Ok(entries) => {
                            if let Some(panel) = self.devices_state.afc_panel.as_mut() {
                                panel.entries = entries;
                            }
                        }
                        Err(e) => {
                            self.toast(ToastKind::Error, format!("AFC list of {path} failed: {e}"));
                        }
                    }
                }
            }
            AppMessage::OrgList(orgs) => self.apply_org_list(orgs),
            AppMessage::OrgPollFailed(e) => {
                // Arm the 5-second poll gate on failure too; leaving it
                // unset respawned store.list on every frame while the store
                // was unreadable.
                self.last_org_poll = Some(Instant::now());
                self.toasts.push(Toast::new(ToastKind::Error, e));
            }
            AppMessage::OrgMutated(Ok(m)) => {
                self.toasts.push(Toast::new(
                    ToastKind::Success,
                    format!("{}: {}", m.verb, m.org_name),
                ));
                self.refresh_orgs();
            }
            AppMessage::OrgMutated(Err(e)) => {
                self.toasts
                    .push(Toast::new(ToastKind::Error, format!("org error: {e}")));
            }
            AppMessage::LegacyStoreImported(Ok(summary)) => {
                self.toasts.push(Toast::new(
                    if summary.failures.is_empty() {
                        ToastKind::Success
                    } else {
                        ToastKind::Warning
                    },
                    summary.headline(),
                ));
                for failure in summary.failures.iter().take(3) {
                    self.toasts
                        .push(Toast::new(ToastKind::Error, failure.clone()));
                }
                if summary.derived > 0 {
                    self.toasts.push(Toast::new(
                        ToastKind::Info,
                        format!(
                            "{} had no recorded identity; ids derived from their certificates",
                            crate::ui::plural(summary.derived, "org", "orgs")
                        ),
                    ));
                }
                self.refresh_orgs();
            }
            AppMessage::LegacyStoreImported(Err(e)) => {
                self.toasts.push(Toast::new(
                    ToastKind::Error,
                    format!("ios-enroll import: {e}"),
                ));
            }
            AppMessage::OrgImportNeedsConfirm(pending) => {
                let body = pending.overwrite_summary();
                self.orgs_state.confirm_import.open(
                    crate::ui::confirm::ConfirmRequest::new("Overwrite existing orgs?", body)
                        .yes_label("Overwrite")
                        .danger(),
                );
                self.orgs_state.pending_import = Some(pending);
            }
            AppMessage::EnrollmentFinished { run_id, result } => {
                // A result for a run this screen no longer owns must not clear
                // the current run's flags or land in its history. This is the
                // guard that makes an abort/restart sequence safe.
                if self.enrollment_state.active_run != Some(run_id) {
                    return;
                }
                self.enrollment_state.active_run = None;
                self.enrollment_state.cancel = None;
                self.enrollment_state.abort_requested = false;
                self.enrollment_state.running = false;
                // No step is in progress once the run has reported. Without
                // this an early error (a `started` with no matching finish)
                // left the idle stepper highlighting that step.
                self.enrollment_state.live_active = None;
                match result {
                    Ok(r) => {
                        // Newest-first history. history[0] doubles as the
                        // "last result" the stepper renders.
                        let cancelled = r.cancelled;
                        self.enrollment_state.history.insert(0, r);
                        self.enrollment_state.history.truncate(20);
                        let r = &self.enrollment_state.history[0];
                        let (kind, text) = if cancelled {
                            (
                                ToastKind::Warning,
                                format!(
                                    "enrollment stopped at the next checkpoint: {}",
                                    r.device_name
                                ),
                            )
                        } else {
                            (
                                if r.is_success() {
                                    ToastKind::Success
                                } else {
                                    ToastKind::Error
                                },
                                format!(
                                    "enrollment: {} ({:.1}s)",
                                    r.device_name, r.elapsed_seconds
                                ),
                            )
                        };
                        self.toasts.push(Toast::new(kind, text));
                    }
                    Err(e) => {
                        // The run ended before producing a result (an early
                        // device/IO failure). Say so in the log as well, so
                        // the pane does not stop on a bare "started" line.
                        self.enrollment_state
                            .log_line(LogLevel::Err, format!("enrollment failed: {e}"));
                        self.toasts
                            .push(Toast::new(ToastKind::Error, format!("enrollment: {e}")));
                    }
                }
            }
            AppMessage::EnrollmentStep {
                run_id,
                step,
                status,
            } => {
                if self.enrollment_state.active_run != Some(run_id) {
                    return;
                }
                if step >= self.enrollment_state.live_steps.len() {
                    return;
                }
                match status {
                    Some(s) => {
                        self.enrollment_state.live_steps[step] = Some(s);
                        if self.enrollment_state.live_active == Some(step) {
                            self.enrollment_state.live_active = None;
                        }
                    }
                    None => self.enrollment_state.live_active = Some(step),
                }
            }
            AppMessage::EnrollmentLog {
                run_id,
                level,
                line,
            } => {
                if self.enrollment_state.active_run != Some(run_id) {
                    return;
                }
                self.enrollment_state.log_line(level, line);
            }
            AppMessage::FirmwareLogLine(level, line) => {
                self.firmware_state.log_line(level, line);
            }
            AppMessage::BackgroundError(e) => {
                self.toasts.push(Toast::new(ToastKind::Error, e));
            }
            AppMessage::ToastResult(kind, text) => {
                self.toast(kind, text);
            }
            AppMessage::ProfileList {
                generation,
                profiles,
            } => {
                // Only the newest scan may move the list. A scan started
                // before a delete can still be running when the delete's
                // refresh completes; applying its list afterwards would
                // resurrect the row the operator just deleted.
                if generation != self.profiles_scan_generation {
                    return;
                }
                self.apply_profile_list(profiles);
            }
            AppMessage::ProfileBuilt(Ok(p)) => {
                self.toasts.push(Toast::new(
                    ToastKind::Success,
                    format!("built {}", p.path.display()),
                ));
                self.refresh_profiles();
            }
            AppMessage::ProfileBuilt(Err(e)) => {
                self.toasts
                    .push(Toast::new(ToastKind::Error, format!("build: {e}")));
            }
            AppMessage::ProfileDeleted(Ok(path)) => {
                // The file is gone now, so the refresh cannot race the
                // delete and resurrect the row.
                self.toasts
                    .push(Toast::new(ToastKind::Success, format!("deleted {path}")));
                self.refresh_profiles();
            }
            AppMessage::ProfileDeleted(Err(e)) => {
                self.toasts
                    .push(Toast::new(ToastKind::Error, format!("delete: {e}")));
            }
            AppMessage::OpenedFile(Ok(())) => {}
            AppMessage::OpenedFile(Err(e)) => {
                self.toasts
                    .push(Toast::new(ToastKind::Warning, format!("open: {e}")));
            }
            AppMessage::PairResult { udid, result } => {
                self.devices_state.action_finished(&udid);
                match result {
                    Ok(()) => {
                        self.toasts
                            .push(Toast::new(ToastKind::Success, format!("paired {udid}")));
                        // Re-poll so this device flips from "unpaired" to
                        // "paired" and Info / AFC / Syslog buttons enable.
                        self.refresh_devices();
                    }
                    Err(e) => {
                        self.toasts
                            .push(Toast::new(ToastKind::Error, format!("pair: {e}")));
                    }
                }
            }
            AppMessage::DeviceActionResult { udid, kind, text } => {
                self.devices_state.action_finished(&udid);
                self.toasts.push(Toast::new(kind, text));
            }
            AppMessage::FirmwareChecked {
                inputs,
                board_ids,
                result,
            } => {
                // A result is only about the inputs it was started with. The
                // operator can change the device, IPSW, behavior or work dir
                // while the check runs, and the response then describes
                // something no longer on screen — drop it rather than enable
                // Restore on a verdict for another device.
                self.firmware_state.checking = false;
                let current = crate::ui::firmware::CheckInputs::from_state(&self.firmware_state);
                if inputs != current {
                    self.firmware_state.log_line(
                        LogLevel::Info,
                        "preflight result discarded — the device, firmware, behavior or work \
                         directory changed while it ran",
                    );
                    return;
                }
                // The same UDID can, at most, mean a device was reconnected;
                // it must still be the same board/chip the verdict was about.
                if let (Some(checked), Some(current_ids)) = (
                    board_ids,
                    self.firmware_state
                        .device_board_ids
                        .get(&inputs.udid)
                        .copied(),
                ) {
                    if checked != current_ids {
                        self.firmware_state.log_line(
                            LogLevel::Info,
                            "preflight result discarded — the connected device's board ids \
                             changed while it ran",
                        );
                        return;
                    }
                }
                match result {
                    Ok(report) => {
                        self.firmware_state.report = Some(report);
                        self.firmware_state.report_inputs = Some(inputs);
                    }
                    Err(e) => {
                        self.firmware_state.clear_report();
                        self.firmware_state
                            .log
                            .push((LogLevel::Err, format!("check failed: {e}")));
                        self.toasts
                            .push(Toast::new(ToastKind::Error, format!("firmware check: {e}")));
                    }
                }
            }
            AppMessage::FirmwarePathChosen(path) => {
                self.firmware_state.ipsw_path = path;
                // A different IPSW invalidates any existing report.
                self.firmware_state.clear_report();
            }
            AppMessage::FirmwareCatalogLoaded { generation, result } => {
                // A response from a fetch that has since been superseded must
                // not touch the screen: an older fetch's failure used to
                // clear `catalog_request` and strand the newer fetch's
                // per-device response.
                if generation != self.firmware_state.catalog_generation {
                    return;
                }
                match result {
                    Ok(catalog) => {
                        self.firmware_state.catalog = Some(catalog);
                        // A per-device build list is still on the way: keep
                        // the loading line up until that request completes,
                        // or the screen briefly claims "No firmware listed".
                        if self.firmware_state.catalog_request.is_none() {
                            self.firmware_state.catalog_loading = false;
                        }
                    }
                    Err(e) => {
                        // The task stops here, so no per-device response is
                        // coming for this generation.
                        self.firmware_state.catalog_loading = false;
                        self.firmware_state.catalog_request = None;
                        self.firmware_state
                            .log_line(LogLevel::Err, format!("catalog: {e}"));
                        self.toasts.push(Toast::new(
                            ToastKind::Error,
                            format!("firmware catalog: {e}"),
                        ));
                    }
                }
            }
            AppMessage::FirmwareDeviceCatalogLoaded {
                generation,
                udid,
                identifier,
                result,
            } => {
                // Only the response for the request that is actually in
                // flight may move the screen. A late answer for a device the
                // operator has already moved off — or for a superseded fetch
                // — is dropped, since rendering it would show (and let them
                // download) another model's builds.
                if generation != self.firmware_state.catalog_generation {
                    return;
                }
                if self.firmware_state.catalog_request.as_deref() != Some(udid.as_str()) {
                    return;
                }
                self.firmware_state.catalog_request = None;
                self.firmware_state.catalog_loading = false;
                match result {
                    Ok(dev) if dev.identifier == identifier => {
                        self.firmware_state.device_catalog = Some((identifier, dev));
                    }
                    // A payload whose own identifier disagrees with the list
                    // it came from cannot be attributed; keep the old answer
                    // off the screen rather than showing the wrong device.
                    Ok(_) => {}
                    Err(e) => {
                        self.firmware_state.device_catalog = None;
                        self.firmware_state
                            .log_line(LogLevel::Err, format!("{identifier}: {e}"));
                        self.toasts.push(Toast::new(
                            ToastKind::Error,
                            format!("firmware for {identifier}: {e}"),
                        ));
                    }
                }
            }
            AppMessage::FirmwareDeviceBoardIds {
                generation,
                udid,
                board_ids,
            } => {
                // Same discipline as the catalog messages: only the newest
                // fetch may touch the cache, so an older fetch's failed read
                // cannot erase the pair a newer fetch just stored.
                if generation != self.firmware_state.catalog_generation {
                    return;
                }
                match board_ids {
                    Some(ids) => {
                        self.firmware_state.device_board_ids.insert(udid, ids);
                    }
                    None => {
                        self.firmware_state.device_board_ids.remove(&udid);
                    }
                }
            }
            AppMessage::FirmwareDownloadProgress(progress) => {
                // Keep one live row per download rather than a log line
                // per chunk — a 12 GB download produces thousands of
                // chunks.
                let label = progress.label.clone();
                let done = progress.done;
                let total = progress.total;
                let existing = self
                    .firmware_state
                    .downloads
                    .iter_mut()
                    .find(|d| d.label == label);
                match existing {
                    Some(d) => {
                        d.done = done;
                        d.total = total;
                        d.active = true;
                        // A retry reuses the row. Clearing the stored error is
                        // what stops the row rendering "✗ <old failure>" for
                        // the whole of the retry — the mark is chosen by
                        // `error.is_some()` before anything else.
                        d.error = None;
                    }
                    None => {
                        self.firmware_state
                            .downloads
                            .push(crate::ui::firmware::DownloadState {
                                label,
                                done,
                                total,
                                active: true,
                                error: None,
                            })
                    }
                }
            }
            AppMessage::FirmwareDownloaded {
                path,
                label,
                udid,
                product_type,
            } => {
                self.firmware_state
                    .downloads
                    .retain(|d| d.label != label || d.active);
                if let Some(d) = self
                    .firmware_state
                    .downloads
                    .iter_mut()
                    .find(|d| d.label == label)
                {
                    d.active = false;
                }
                // The task is over, so there is nothing left to cancel.
                self.firmware_state.download_sessions.remove(&label);
                self.firmware_state
                    .log
                    .push((LogLevel::Ok, format!("downloaded {label}")));
                // Point the IPSW field at what we just fetched, so the
                // existing Check firmware / Restore flow works on it
                // without the operator re-typing a path — but only when the
                // device this build was fetched for is still the selected one.
                // A build for the iPad that was on screen five minutes ago must
                // not silently become the firmware field for the iPhone now.
                if udid.is_some() && self.firmware_state.selected_device == udid {
                    self.firmware_state.ipsw_path = path;
                    self.firmware_state.clear_report();
                } else {
                    let for_device = product_type
                        .as_deref()
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default();
                    self.firmware_state.log_line(
                        LogLevel::Info,
                        format!(
                            "downloaded {label}{for_device} — the firmware field was left alone \
                             because the selected device is not the one it was fetched for"
                        ),
                    );
                }
                // A new file exists in the firmware dir, so the row that
                // offers Download for it must now offer Use.
                self.firmware_state.invalidate_on_disk();
                self.toasts.push(Toast::new(
                    ToastKind::Success,
                    format!("downloaded {label}"),
                ));
            }
            AppMessage::FirmwareDownloadFailed { label, error } => {
                if let Some(d) = self
                    .firmware_state
                    .downloads
                    .iter_mut()
                    .find(|d| d.label == label)
                {
                    d.active = false;
                    d.error = Some(error.clone());
                }
                // The task has reported, so its cancel handle is spent. Left in
                // the map it would keep a dead row's Cancel button alive.
                self.firmware_state.download_sessions.remove(&label);
                self.firmware_state
                    .log
                    .push((LogLevel::Err, format!("{label}: {error}")));
                self.toasts.push(Toast::new(
                    ToastKind::Error,
                    format!("download {label}: {error}"),
                ));
            }
            AppMessage::WorkDirChosen(path) => {
                self.firmware_state.work_dir = path;
                self.firmware_state.clear_report();
            }
            AppMessage::FirmwareDirChosen(path) => {
                self.firmware_state.firmware_dir = path;
                // Different directory, different answers to "is this build
                // already here?".
                self.firmware_state.invalidate_on_disk();
            }
            AppMessage::FirmwareProgress(line) => {
                self.firmware_state.log_line(LogLevel::Info, line);
            }
            AppMessage::RestoreFinished {
                udid,
                device_name,
                ipsw,
                behavior,
                outcome,
            } => {
                use crate::firmware::restore::RestoreOutcome;
                self.firmware_state.running = false;
                self.firmware_state.pending_session = None;
                let (ok, text) = match outcome {
                    RestoreOutcome::Complete => (true, "restore complete".to_string()),
                    RestoreOutcome::Cancelled => (
                        false,
                        "cancelled — if the device is in recovery, exit recovery from a host \
                         tool that can drive it before handing it on"
                            .to_string(),
                    ),
                    RestoreOutcome::Failed(e) => (false, e),
                };
                let level = if ok { LogLevel::Ok } else { LogLevel::Err };
                self.firmware_state.log.push((level, text.clone()));
                self.firmware_state.history.insert(
                    0,
                    crate::ui::firmware::RestoreRecord {
                        udid,
                        device_name: device_name.clone(),
                        ipsw: ipsw.clone(),
                        behavior,
                        outcome: text.clone(),
                        ok,
                    },
                );
                self.firmware_state.history.truncate(20);
                self.toasts.push(Toast::new(
                    if ok {
                        ToastKind::Success
                    } else {
                        ToastKind::Error
                    },
                    format!("{behavior} {device_name}: {text}"),
                ));
                // The device rebooted; its firmware changed, so the table
                // is stale. Re-poll rather than leave a lie on screen.
                self.refresh_devices();
            }
        }
    }

    // ── background-task triggers ──────────────────────────────────

    pub fn refresh_devices(&mut self) {
        // Arm the poll gate when the poll starts so an in-flight/hung poll
        // is not respawned on every repaint.
        self.last_device_poll = Some(Instant::now());
        let idev = self.idevice.clone();
        let tx = self.tx.clone();
        self.spawn(async move {
            // list_devices is sync (builds its own runtime internally).
            // We wrap it in spawn_blocking so the GUI thread stays free.
            let res = tokio::task::spawn_blocking(move || list_devices(&*idev)).await;
            match res {
                Ok(Ok(devs)) => {
                    let _ = tx.send(AppMessage::DeviceList(devs));
                }
                // The enumeration error is the useful half: it says whether
                // usbmuxd is missing, refusing this user, or just empty.
                Ok(Err(e)) => {
                    let _ = tx.send(AppMessage::DevicePollFailed(e.to_string()));
                }
                Err(e) => {
                    let _ = tx.send(AppMessage::BackgroundError(format!("device poll: {e}")));
                }
            }
        });
    }

    pub fn refresh_orgs(&mut self) {
        // Arm the poll gate when the poll starts, mirroring refresh_devices.
        self.last_org_poll = Some(Instant::now());
        let store = self.store.clone();
        let tx = self.tx.clone();
        self.spawn(async move {
            let res = tokio::task::spawn_blocking(move || store.list()).await;
            match res {
                Ok(Ok(orgs)) => {
                    let _ = tx.send(AppMessage::OrgList(orgs));
                }
                Ok(Err(e)) => {
                    let _ = tx.send(AppMessage::OrgPollFailed(format!("orgs: {e}")));
                }
                Err(e) => {
                    let _ = tx.send(AppMessage::OrgPollFailed(format!("orgs join: {e}")));
                }
            }
        });
    }

    /// Apply a fresh org list and re-resolve the org name on every profile.
    ///
    /// The first org load and the first profile scan are spawned together at
    /// start-up, so the scan can finish first and label every row
    /// "(unknown)". Relabelling when the orgs land (and again when a profile
    /// list lands) makes the order irrelevant.
    fn apply_org_list(&mut self, orgs: Vec<Org>) {
        self.orgs = orgs;
        self.last_org_poll = Some(Instant::now());
        self.relabel_profiles();
    }

    fn apply_profile_list(&mut self, profiles: Vec<ProfileEntry>) {
        self.profiles = profiles;
        self.relabel_profiles();
    }

    /// Recompute each profile's org name from its filename against the
    /// current org list; leaves `(unknown)` in place when nothing matches.
    fn relabel_profiles(&mut self) {
        for entry in &mut self.profiles {
            if let Some(name) = org_name_for_profile_path(&entry.path, &self.orgs) {
                entry.org_name = name;
            }
        }
    }

    pub fn refresh_profiles(&mut self) {
        let orgs = self.orgs.clone();
        let tx = self.tx.clone();
        let store_root = self.store.config_dir().to_path_buf();
        self.profiles_scan_generation += 1;
        let generation = self.profiles_scan_generation;
        self.spawn(async move {
            let res =
                tokio::task::spawn_blocking(move || scan_profile_files(&store_root, &orgs)).await;
            match res {
                Ok(p) => {
                    let _ = tx.send(AppMessage::ProfileList {
                        generation,
                        profiles: p,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AppMessage::BackgroundError(format!("profiles: {e}")));
                }
            }
        });
    }

    /// Push a toast from the UI thread.
    pub fn toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.toasts.push(Toast::new(kind, text));
    }

    /// Helper: capability probe. Wraps `Capability::is_available` so
    /// screens don't have to know the module path.
    pub fn can(&self, cap: Capability) -> bool {
        cap.is_available()
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new(None)
    }
}

// ── App impl — eframe::App ─────────────────────────────────────────

/// Does the app need to keep repainting while work is in flight?
///
/// Extracted from `update` so the truth table is testable without a
/// frame: an egui app that is not busy must be allowed to sleep, and one
/// whose screen shows a live log or an indeterminate "Checking…" state
/// must keep drawing. Getting this wrong in the *narrow* direction leaves
/// the log frozen; in the *wide* direction it burns CPU at idle, so both
/// directions are pinned by `wants_periodic_repaint_truth_table`.
fn wants_periodic_repaint(
    enrollment_running: bool,
    firmware_checking: bool,
    firmware_running: bool,
) -> bool {
    enrollment_running || firmware_checking || firmware_running
}

const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(2);
const ORG_POLL_INTERVAL: Duration = Duration::from_secs(5);

fn remaining_poll_delay(last: Option<Instant>, interval: Duration) -> Duration {
    last.map(|t| interval.saturating_sub(t.elapsed()))
        .unwrap_or(Duration::ZERO)
}

/// How long until the next device or org poll is due.
fn next_poll_delay(last_device_poll: Option<Instant>, last_org_poll: Option<Instant>) -> Duration {
    remaining_poll_delay(last_device_poll, DEVICE_POLL_INTERVAL)
        .min(remaining_poll_delay(last_org_poll, ORG_POLL_INTERVAL))
}

/// Ask egui to wake in time for the next frame: every 250ms while
/// long-running work is in flight, otherwise when the next poll is due.
/// Without the idle deadline the app sleeps forever after the first
/// frame, so the periodic polls never run while the operator is idle.
fn request_next_repaint(
    ctx: &egui::Context,
    busy: bool,
    last_device_poll: Option<Instant>,
    last_org_poll: Option<Instant>,
) {
    let delay = if busy {
        Duration::from_millis(250)
    } else {
        next_poll_delay(last_device_poll, last_org_poll)
    };
    ctx.request_repaint_after(delay);
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Hold on to the context so background tasks can wake the UI.
        // See `App::repaint` for why that matters.
        self.remember_ctx(ctx);

        // Drain background messages first so the screen renders the
        // freshest data each frame.
        self.drain_messages(ctx);

        // Per-screen periodic poll.
        if self
            .last_device_poll
            .map(|t| t.elapsed().as_secs() >= 2)
            .unwrap_or(true)
        {
            self.refresh_devices();
        }
        if self
            .last_org_poll
            .map(|t| t.elapsed().as_secs() >= 5)
            .unwrap_or(true)
        {
            self.refresh_orgs();
        }
        let busy = wants_periodic_repaint(
            self.enrollment_state.running,
            self.firmware_state.checking,
            self.firmware_state.running,
        );
        // While work is in flight repaint every 250ms so the live log
        // animates and "Checking…" keeps drawing. When idle, wake for the
        // next poll deadline so device/org status still refreshes.
        //
        // This is belt-and-braces, not the fix for a stuck screen: a
        // frame loop cannot start itself, so a task that finishes
        // while the app is asleep still has to post its own wake — see
        // `spawn_preflight` in `ui::firmware`.
        request_next_repaint(ctx, busy, self.last_device_poll, self.last_org_poll);

        // Top nav bar.
        egui::TopBottomPanel::top("nav")
            .frame(
                egui::Frame::none()
                    .fill(theme::PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .inner_margin(egui::Margin::symmetric(16.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "configuratorlinux · v{}",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .monospace()
                        .color(theme::FG_MUTED)
                        .size(12.0),
                    );
                    ui.separator();
                    // Tabs use the mockup's quiet active style (BG fill +
                    // border) rather than egui's stock blue-teal selection
                    // colour, which is not in our palette.
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for screen in Screen::ALL {
                            let selected = self.selected_screen == *screen;
                            if theme::nav_tab(ui, screen.label(), selected) {
                                self.selected_screen = *screen;
                            }
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // We can't cheaply probe usbmuxd without blocking,
                        // so the chip just shows a static dot — the real
                        // status comes from `Capability::is_available`.
                        let dev_count = self.devices.len();
                        let _ = self.idevice.usbmuxd(); // keep trait import warm
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(crate::ui::plural(
                                    dev_count, "device", "devices",
                                ))
                                .monospace()
                                .size(11.0)
                                .color(theme::FG_MUTED),
                            )
                            .wrap(),
                        );
                    });
                });
            });

        // Status bar.
        egui::TopBottomPanel::bottom("statusbar")
            .frame(
                egui::Frame::none()
                    .fill(theme::PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .inner_margin(egui::Margin::symmetric(16.0, 6.0)),
            )
            .show(ctx, |ui| {
                // Report what the device poller actually observed. The old
                // probe here was hardcoded `true`, so the bar said "ok"
                // while the screen and toasts reported a broken socket.
                let usbmuxd = usbmuxd_status(
                    self.devices_state.last_poll_error.is_some(),
                    self.last_device_poll.is_some(),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "config: {}",
                                self.store.config_dir().display()
                            ))
                            .monospace()
                            .size(11.0)
                            .color(theme::FG_MUTED),
                        )
                        .wrap(),
                    );
                    ui.separator();
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "{} · {} · usbmuxd: {}",
                                crate::ui::plural(self.orgs.len(), "org", "orgs"),
                                crate::ui::plural(self.profiles.len(), "profile", "profiles"),
                                usbmuxd,
                            ))
                            .monospace()
                            .size(11.0)
                            .color(theme::FG_MUTED),
                        )
                        .wrap(),
                    );
                });
            });

        // Central screen.
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::same(20.0)),
            )
            .show(ctx, |ui| match self.selected_screen {
                Screen::Devices => crate::ui::devices::show(ui, self),
                Screen::Orgs => crate::ui::orgs::show(ui, self),
                Screen::Enrollment => crate::ui::enrollment::show(ui, self),
                Screen::Firmware => crate::ui::firmware::show(ui, self),
                Screen::Profiles => crate::ui::profiles::show(ui, self),
                Screen::About => crate::ui::about::show(ui, self),
            });

        // Toasts (rendered last so they sit above everything).
        crate::ui::toast::show_toasts(ctx, &mut self.toasts);
    }
}

// ── free helpers ───────────────────────────────────────────────────

/// Where downloaded firmware is saved by default.
///
/// The XDG data dir (`~/.local/share/configuratorlinux/firmware` on
/// Linux), not the config dir. Firmware images are large, long-lived
/// artifacts — they are data, not settings — and the config dir is the
/// kind of directory a user is right to clear out when tidying up.
///
/// Falls back to the temp dir when the platform gives us no data dir
/// (sandboxed environments with no HOME). The directory is created
/// lazily by the download, so an unused fallback costs nothing.
pub fn default_firmware_dir() -> String {
    directories::ProjectDirs::from("com", "CapitalCandy", "configuratorlinux")
        .map(|p| p.data_dir().join("firmware"))
        .unwrap_or_else(|| std::env::temp_dir().join("configuratorlinux-firmware"))
        .to_string_lossy()
        .to_string()
}

/// usbmuxd status shown in the status bar, derived from the poller's own
/// result rather than a fake always-true probe. Kept pure so the three
/// states are pinned by a test.
fn usbmuxd_status(poll_failed: bool, polled: bool) -> &'static str {
    if poll_failed {
        "unreachable"
    } else if polled {
        "ok"
    } else {
        "pending"
    }
}

/// Filename-safe form of one component of a profile file name.
///
/// The profile *builders* (`ui::orgs`, `ui::profiles`) and the *scanner*
/// must agree on this: otherwise every org whose name contains a space or
/// `&` builds `Acme-Corp-…` and the scanner, comparing against `Acme Corp`,
/// labels the row "(unknown)".
pub fn sanitize_profile_component(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The file stem for a newly built profile: `<sanitized name>-<org uuid>-<date>`.
///
/// The UUID makes attribution unambiguous: it cannot collide with an org
/// whose name is a prefix ("Acme" / "Acme Corp"), and it survives a rename.
pub fn profile_file_stem(org: &Org, date: &str) -> String {
    format!(
        "{}-{}-{date}",
        sanitize_profile_component(&org.name),
        org.id.hyphenated()
    )
}

/// The org a built profile belongs to.
///
/// New files carry the org UUID (`<name>-<uuid>-<date>.mobileconfig`), so
/// they are matched by id. Files written before that convention fall back to
/// the sanitized-name prefix, longest first, so "Acme" cannot claim
/// "Acme-Corp-…". Returns `None` when nothing matches, or when two orgs match
/// equally well and the guess would be a coin flip.
fn org_name_for_profile_path(path: &std::path::Path, orgs: &[Org]) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;

    // `<name>-<date>` and `<name>-<uuid>-<date>` both end in `-YYYY-MM-DD`;
    // strip that so the id check compares the part the id actually ends.
    if let Some(stem_body) = strip_suffix_from_date(stem) {
        for org in orgs {
            let id = org.id.hyphenated().to_string();
            if stem_body.ends_with(&format!("-{id}")) {
                return Some(org.name.clone());
            }
        }
    }

    let mut best: Option<(usize, &Org)> = None;
    for org in orgs {
        let prefix = format!("{}-", sanitize_profile_component(&org.name));
        if !stem.starts_with(&prefix) {
            continue;
        }
        match best {
            Some((len, _)) if len > prefix.len() => {}
            // Two orgs whose sanitized names have the same length are
            // indistinguishable here; borrowing either name would be a guess.
            Some((len, _)) if len == prefix.len() => return None,
            _ => best = Some((prefix.len(), org)),
        }
    }
    best.map(|(_, org)| org.name.clone())
}

/// Strip a trailing `-YYYY-MM-DD` from a profile file stem.
///
/// Splits from the right so a name containing hyphens (`Acme-Corp`) is not
/// mistaken for part of the date.
fn strip_suffix_from_date(stem: &str) -> Option<&str> {
    let (rest, _day) = stem.rsplit_once('-')?;
    let (rest, _month) = rest.rsplit_once('-')?;
    let (rest, _year) = rest.rsplit_once('-')?;
    Some(rest)
}

/// Scan `<config_dir>/profiles/*.mobileconfig` and build a [`ProfileEntry`]
/// for each. Synchronous — must be called from `spawn_blocking`.
pub fn scan_profile_files(config_dir: &std::path::Path, orgs: &[Org]) -> Vec<ProfileEntry> {
    let dir = config_dir.join("profiles");
    if !dir.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("mobileconfig") {
            continue;
        }
        let md = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size_bytes = md.len();
        let built_at = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| chrono::DateTime::<chrono::Utc>::from_timestamp(d.as_secs() as i64, 0));
        // The org is recovered from the filename convention
        // (`<name>-<uuid>-<YYYY-MM-DD>.mobileconfig`, with a name-prefix
        // fallback for files built before the id was part of the name).
        // There is no sidecar.
        let org_name =
            org_name_for_profile_path(&path, orgs).unwrap_or_else(|| "(unknown)".to_string());
        let fingerprint_short = short_fingerprint(&path);
        out.push(ProfileEntry {
            path,
            org_name,
            built_at,
            size_bytes,
            fingerprint_short,
        });
    }
    // Sort newest first.
    out.sort_by(|a, b| b.path.cmp(&a.path));
    out
}

fn short_fingerprint(path: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    let Ok(bytes) = std::fs::read(path) else {
        return "—".to_string();
    };
    let mut h = Sha256::new();
    h.update(&bytes);
    let digest = h.finalize();
    // First 4 bytes -> 8 hex chars, then ellipsis.
    let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}…")
}

// ── tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::idevice_trait::MockIdevice;
    use tempfile::tempdir;

    fn build() -> (tempfile::TempDir, App) {
        let tmp = tempdir().unwrap();
        let mut m = MockIdevice::default();
        m.listed_udids = vec!["udid-x".into()];
        let app = App::for_testing(tmp.path(), Arc::new(m));
        (tmp, app)
    }

    fn acme(app: &App) -> Org {
        let mdm: url::Url = "https://mdm.acme.example/mdm".parse().unwrap();
        app.store
            .create_with_contact("Acme Corp", &mdm, None, None, None)
            .expect("create org")
    }

    fn write_profile(dir: &std::path::Path, org: &Org) -> std::path::PathBuf {
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let path = profiles.join(format!(
            "{}.mobileconfig",
            profile_file_stem(org, "2026-12-01")
        ));
        std::fs::write(&path, b"profile bytes").unwrap();
        path
    }

    fn write_legacy_profile(dir: &std::path::Path, stem: &str) -> std::path::PathBuf {
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let path = profiles.join(format!("{stem}.mobileconfig"));
        std::fs::write(&path, b"profile bytes").unwrap();
        path
    }

    /// Start-up spawns the org load and the profile scan together, so the
    /// scan can finish first and label every row "(unknown)" — which is what
    /// the Profiles screen showed. The org list landing must relabel them.
    #[test]
    fn a_profile_scanned_before_the_orgs_load_is_relabelled_when_they_arrive() {
        let (tmp, mut app) = build();
        let org = acme(&app);
        write_profile(tmp.path(), &org);

        // The scan ran with no orgs known yet.
        let scanned = scan_profile_files(tmp.path(), &[]);
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].org_name, "(unknown)");
        app.apply_profile_list(scanned);

        app.apply_org_list(vec![org]);
        assert_eq!(
            app.profiles[0].org_name, "Acme Corp",
            "the row must pick up the org that arrived after the scan"
        );
    }

    /// The opposite order must work too (orgs first, scan second).
    #[test]
    fn a_profile_scanned_after_the_orgs_load_is_labelled_immediately() {
        let (tmp, mut app) = build();
        let org = acme(&app);
        write_profile(tmp.path(), &org);
        app.apply_org_list(vec![org]);
        let scanned = scan_profile_files(tmp.path(), &app.orgs);
        app.apply_profile_list(scanned);
        assert_eq!(app.profiles[0].org_name, "Acme Corp");
    }

    /// Builders sanitize the name (`Acme Corp` -> `Acme-Corp`) and embed the
    /// org UUID. The scanner must use the same rules, or every built profile
    /// for a name with a space reads "(unknown)" and its org says it was
    /// never built.
    #[test]
    fn a_built_profile_is_attributed_to_its_org() {
        let (tmp, mut app) = build();
        let org = acme(&app);
        let path = write_profile(tmp.path(), &org);
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            file.starts_with("Acme-Corp-"),
            "the builder must sanitize the name: {file}"
        );
        assert!(
            file.contains(&org.id.hyphenated().to_string()),
            "the filename must carry the org id: {file}"
        );

        app.apply_org_list(vec![org]);
        app.apply_profile_list(scan_profile_files(tmp.path(), &app.orgs));
        assert_eq!(app.profiles[0].org_name, "Acme Corp");
    }

    /// Files built before the UUID was part of the name fall back to the
    /// sanitized prefix. Longest name wins, so "Acme" cannot claim
    /// "Acme-Corp-…".
    #[test]
    fn a_legacy_profile_goes_to_the_longest_matching_sanitized_name() {
        let (tmp, mut app) = build();
        let mdm: url::Url = "https://mdm.acme.example/mdm".parse().unwrap();
        let short = app.store.create("Acme", &mdm).unwrap();
        let long = app.store.create("Acme Corp", &mdm).unwrap();
        app.apply_org_list(vec![short.clone(), long.clone()]);

        write_legacy_profile(tmp.path(), "Acme-Corp-2026-12-01");
        write_legacy_profile(tmp.path(), "Acme-2026-12-01");
        let mut scanned = scan_profile_files(tmp.path(), &app.orgs);
        scanned.sort_by(|a, b| a.path.cmp(&b.path));
        let by_file = |name: &str| {
            scanned
                .iter()
                .find(|p| p.path.file_name().unwrap().to_string_lossy() == name)
                .map(|p| p.org_name.clone())
                .expect("profile scanned")
        };
        assert_eq!(by_file("Acme-Corp-2026-12-01.mobileconfig"), "Acme Corp");
        assert_eq!(by_file("Acme-2026-12-01.mobileconfig"), "Acme");
    }

    /// The list refreshes only after the delete task reports, so a scan can
    /// never race the removal and resurrect the row.
    #[test]
    fn a_profile_delete_refreshes_after_the_delete_reports() {
        let (tmp, mut app) = build();
        let org = acme(&app);
        app.orgs = vec![org.clone()];
        let path = write_profile(tmp.path(), &org);
        // Drain the start-up scan so the next ProfileList can only come from
        // the delete handler.
        drain_until_profile_list(&mut app);
        app.profiles = scan_profile_files(tmp.path(), &app.orgs);
        assert_eq!(app.profiles.len(), 1);

        std::fs::remove_file(&path).unwrap();
        app.apply_message(AppMessage::ProfileDeleted(Ok(path.display().to_string())));

        let list = drain_until_profile_list(&mut app);
        assert!(
            list.is_empty(),
            "the delete report must refresh the list: {list:?}"
        );
        assert!(
            app.toasts.iter().any(|t| t.text.starts_with("deleted ")),
            "the success toast must fire on the actual delete"
        );
    }

    /// A scan that started before a delete must not resurrect the deleted
    /// row when it finishes after the post-delete refresh. Only the newest
    /// generation may replace the list.
    #[test]
    fn an_older_profile_scan_cannot_resurrect_a_deleted_profile() {
        let (tmp, mut app) = build();
        let org = acme(&app);
        app.orgs = vec![org.clone()];
        let path = write_profile(tmp.path(), &org);
        // Retire the start-up scan and settle on the row it found.
        drain_until_profile_list(&mut app);
        app.profiles = scan_profile_files(tmp.path(), &app.orgs);
        assert_eq!(app.profiles.len(), 1);

        // What the pre-delete scan read, and the generation it belongs to.
        let stale_profiles = app.profiles.clone();
        let stale_generation = app.profiles_scan_generation;

        std::fs::remove_file(&path).unwrap();
        app.apply_message(AppMessage::ProfileDeleted(Ok(path.display().to_string())));
        let newest = drain_until_profile_list(&mut app);
        assert!(newest.is_empty(), "the delete refresh must see no file");
        assert!(app.profiles.is_empty());

        // The older scan now delivers its list, which still contains the
        // deleted row: it must be dropped, not applied.
        app.apply_message(AppMessage::ProfileList {
            generation: stale_generation,
            profiles: stale_profiles,
        });
        assert!(
            app.profiles.is_empty(),
            "an older scan must not resurrect the deleted row: {:?}",
            app.profiles
        );
    }

    fn drain_until_profile_list(app: &mut App) -> Vec<ProfileEntry> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match app.rx_for_test().try_recv() {
                Ok(AppMessage::ProfileList {
                    generation,
                    profiles,
                }) => {
                    if generation == app.profiles_scan_generation {
                        app.apply_profile_list(profiles.clone());
                    }
                    return profiles;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::TryRecvError::Empty)
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => panic!("no profile list arrived: {e:?}"),
            }
        }
    }

    /// A file that matches no org keeps the honest label rather than
    /// borrowing a neighbour's name.
    #[test]
    fn an_unmatched_profile_stays_unknown() {
        let (tmp, mut app) = build();
        let profiles = tmp.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(profiles.join("someone-elses.mobileconfig"), b"x").unwrap();
        app.apply_org_list(vec![acme(&app)]);
        app.apply_profile_list(scan_profile_files(tmp.path(), &app.orgs));
        assert_eq!(app.profiles[0].org_name, "(unknown)");
    }

    #[test]
    fn default_screen_is_devices() {
        let (_t, app) = build();
        // Without a runtime in tests we don't trigger the first-run
        // path (it requires a store.list() that uses sync fs).
        assert!(matches!(
            app.selected_screen,
            Screen::Devices | Screen::Orgs
        ));
    }

    #[test]
    fn drain_messages_does_not_panic_when_empty() {
        let (_t, mut app) = build();
        app.drain_messages(&egui::Context::default());
    }

    /// A message that arrives from a background task must wake the UI.
    ///
    /// egui only repaints when something asks it to. A button-initiated
    /// background task (the firmware catalog fetch) posts a message
    /// long after the click's frame was painted, so without an explicit
    /// repaint request the result sits in the channel and the screen
    /// keeps showing "Loading…".
    ///
    /// This is the regression that made the catalog fetch look broken:
    /// the network call succeeded and the UI never showed it.
    #[test]
    fn draining_a_message_requests_a_repaint() {
        let (_t, mut app) = build();
        let generation = app.firmware_state.catalog_generation;
        assert!(app.tx.send(AppMessage::FirmwareCatalogLoaded {
            generation,
            result: Ok(crate::firmware::catalog::Catalog {
                devices: Vec::new(),
            }),
        }));

        let ctx = egui::Context::default();
        // Paint one frame first, so egui's own initial repaint is
        // consumed. After that, `has_requested_repaint_for` is false
        // until somebody asks — which is exactly the state the app is
        // in when it has gone to sleep.
        let _ = ctx.run(egui::RawInput::default(), |_| {});

        let mut requested = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.drain_messages(ctx);
            requested = ctx.has_requested_repaint_for(&ctx.viewport_id());
        });
        assert!(
            requested,
            "draining a message must request a repaint, or the UI stays stale"
        );
        assert!(
            !app.firmware_state.catalog_loading,
            "the loading flag must clear once the catalog arrives"
        );
    }

    /// A background task that finishes while the app is asleep must wake
    /// it up.
    ///
    /// This is the bug that made the firmware catalog fetch look
    /// broken: the fetch succeeded in 300 ms, the result sat in the
    /// channel, and the screen kept saying "Loading firmware
    /// catalog…" — because egui had gone to sleep and nothing asked it
    /// for a repaint.
    ///
    /// The fix is `App::repaints()`, which hands a background task an
    /// owned `egui::Context` it can call `request_repaint` on.
    #[test]
    fn a_repaint_handle_wakes_the_ui() {
        let (_t, mut app) = build();
        let ctx = egui::Context::default();

        // Before the first frame there is no context, so the handle is
        // inert — and that must not panic.
        let handle = RepaintHandle::default();
        handle.wake();

        // After a frame, the handle carries the context and a wake
        // requests a repaint.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.attach_context_for_test(ctx);
        });
        let handle = app.repaints();
        let mut requested = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            handle.wake();
            requested = ctx.has_requested_repaint_for(&ctx.viewport_id());
        });
        assert!(
            requested,
            "RepaintHandle::wake must request a repaint, or the UI stays asleep"
        );
    }

    #[test]
    fn sending_through_app_tx_wakes_the_ui() {
        let (_t, mut app) = build();
        let ctx = egui::Context::default();
        let tx = app.tx.clone();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.attach_context_for_test(ctx);
        });
        // Consume egui's initial-repaint state; the app is now asleep.
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let mut requested = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(tx.send(AppMessage::DeviceList(vec![])));
            requested = ctx.has_requested_repaint_for(&ctx.viewport_id());
        });
        assert!(requested, "a background send must wake the UI");
    }

    #[test]
    fn apply_message_records_device_list() {
        let (_t, mut app) = build();
        app.apply_message(AppMessage::DeviceList(vec![]));
        assert!(app.devices.is_empty());
        assert!(app.last_device_poll.is_some());
        assert_eq!(app.devices_state.last_refresh_ago, "just now");
    }

    #[test]
    fn a_failed_poll_updates_the_status_line_and_collapses_its_error() {
        let (_t, mut app) = build();
        for _ in 0..12 {
            app.apply_message(AppMessage::DevicePollFailed("socket missing".into()));
        }
        assert_eq!(app.devices_state.last_refresh_ago, "just now");
        assert_eq!(app.toasts.len(), 1, "identical poll errors must not stack");
        assert!(
            app.last_device_poll.is_some(),
            "a failed poll must still arm the retry gate"
        );
        assert_eq!(
            usbmuxd_status(
                app.devices_state.last_poll_error.is_some(),
                app.last_device_poll.is_some()
            ),
            "unreachable"
        );
    }

    #[test]
    fn a_background_toast_result_reaches_the_stack() {
        let (_t, mut app) = build();
        app.apply_message(AppMessage::ToastResult(
            crate::ui::toast::ToastKind::Success,
            "exported 2 org(s)".into(),
        ));
        assert_eq!(app.toasts.len(), 1);
        assert_eq!(app.toasts[0].text, "exported 2 org(s)");
    }

    #[test]
    fn usbmuxd_status_tracks_the_poll_result() {
        assert_eq!(usbmuxd_status(false, false), "pending");
        assert_eq!(usbmuxd_status(false, true), "ok");
        assert_eq!(usbmuxd_status(true, true), "unreachable");
    }

    #[test]
    fn apply_message_records_org_list() {
        let (_t, mut app) = build();
        app.apply_message(AppMessage::OrgList(vec![]));
        assert!(app.orgs.is_empty());
        assert!(app.last_org_poll.is_some());
    }

    #[test]
    fn a_device_action_result_clears_the_in_flight_guard() {
        let (_t, mut app) = build();
        let udid = "00008110-001234AABBCCDDEEFF998877665544ABCD";
        assert!(app.devices_state.begin_action(udid));
        assert!(
            !app.devices_state.begin_action(udid),
            "a second action on the same UDID must be refused while in flight"
        );
        app.apply_message(AppMessage::DeviceActionResult {
            udid: udid.into(),
            kind: ToastKind::Error,
            text: "restart failed: boom".into(),
        });
        assert!(!app.devices_state.is_busy(udid));
        assert_eq!(app.toasts.len(), 1);

        assert!(app.devices_state.begin_action(udid));
        app.apply_message(AppMessage::PairResult {
            udid: udid.into(),
            result: Err("trust denied".into()),
        });
        assert!(
            !app.devices_state.is_busy(udid),
            "a failed pair must clear the guard too"
        );
    }

    #[test]
    fn a_failed_org_poll_arms_the_retry_gate() {
        let (_t, mut app) = build();
        app.last_org_poll = None;
        app.apply_message(AppMessage::OrgPollFailed("orgs: denied".into()));
        assert!(
            app.last_org_poll.is_some(),
            "a failed org poll must still arm the 5s retry gate"
        );
        assert_eq!(app.toasts.len(), 1);
    }

    #[test]
    fn apply_enrollment_result_pushes_toast_and_history() {
        let (_t, mut app) = build();
        let r = enrollment_result(false);
        app.enrollment_state.active_run = Some(1);
        app.enrollment_state.running = true;
        app.apply_message(AppMessage::EnrollmentFinished {
            run_id: 1,
            result: Ok(r),
        });
        assert!(!app.enrollment_state.running);
        assert!(app.enrollment_state.active_run.is_none());
        assert_eq!(app.enrollment_state.history.len(), 1);
        assert!(!app.toasts.is_empty());
    }

    fn enrollment_result(cancelled: bool) -> EnrollmentResult {
        EnrollmentResult {
            udid: "u".into(),
            device_name: "dev".into(),
            org_id: "id".into(),
            pair: StepStatus::Ok,
            push: StepStatus::Ok,
            wifi: StepStatus::Skipped,
            verify: if cancelled {
                StepStatus::Skipped
            } else {
                StepStatus::Ok
            },
            mdm_enroll: StepStatus::Skipped,
            elapsed_seconds: 0.0,
            errors: Vec::new(),
            cancelled,
            mdm_only: false,
            no_verify: false,
            finished_at: chrono::Utc::now(),
        }
    }

    /// A result from a run this screen no longer owns must not clear the
    /// current run's flags or enter its history (the abort/restart race).
    #[test]
    fn a_finished_result_from_a_superseded_run_is_ignored() {
        let (_t, mut app) = build();
        app.enrollment_state.active_run = Some(2);
        app.enrollment_state.running = true;
        app.enrollment_state.abort_requested = true;
        app.enrollment_state.live_active = Some(2);

        app.apply_message(AppMessage::EnrollmentFinished {
            run_id: 1,
            result: Ok(enrollment_result(true)),
        });

        assert!(
            app.enrollment_state.running,
            "a stale result must not end the current run"
        );
        assert!(app.enrollment_state.abort_requested);
        assert!(app.enrollment_state.history.is_empty());
        assert_eq!(
            app.enrollment_state.live_active,
            Some(2),
            "a stale result must not clear the newer run's active step"
        );

        app.apply_message(AppMessage::EnrollmentFinished {
            run_id: 2,
            result: Ok(enrollment_result(true)),
        });
        assert!(!app.enrollment_state.running);
        assert_eq!(app.enrollment_state.history.len(), 1);
        assert!(app.enrollment_state.history[0].cancelled);
    }

    /// The stepper follows the orchestrator's step events, and a stale run's
    /// events cannot move it.
    #[test]
    fn enrollment_step_progress_is_keyed_to_the_active_run() {
        let (_t, mut app) = build();
        app.enrollment_state.active_run = Some(2);
        app.enrollment_state.running = true;

        app.apply_message(AppMessage::EnrollmentStep {
            run_id: 1,
            step: 0,
            status: None,
        });
        assert_eq!(
            app.enrollment_state.live_active, None,
            "a stale run's step must not become active"
        );

        app.apply_message(AppMessage::EnrollmentStep {
            run_id: 2,
            step: 2,
            status: None,
        });
        assert_eq!(app.enrollment_state.live_active, Some(2));
        app.apply_message(AppMessage::EnrollmentStep {
            run_id: 2,
            step: 2,
            status: Some(StepStatus::Ok),
        });
        assert_eq!(app.enrollment_state.live_steps[2], Some(StepStatus::Ok));
        assert_eq!(app.enrollment_state.live_active, None);

        // The push step is re-reported after the vendor-profile install; a
        // second finish must overwrite the status, not be ignored or
        // appended as a duplicate.
        app.apply_message(AppMessage::EnrollmentStep {
            run_id: 2,
            step: 1,
            status: Some(StepStatus::Ok),
        });
        app.apply_message(AppMessage::EnrollmentStep {
            run_id: 2,
            step: 1,
            status: Some(StepStatus::Failed),
        });
        assert_eq!(app.enrollment_state.live_steps[1], Some(StepStatus::Failed));
    }

    /// A finished run leaves no step highlighted, even when it failed
    /// between a step's start and its finish.
    #[test]
    fn enrollment_finished_clears_the_active_step() {
        for result in [
            Ok(enrollment_result(false)),
            Err("device went away".to_string()),
        ] {
            let (_t, mut app) = build();
            app.enrollment_state.active_run = Some(1);
            app.enrollment_state.running = true;
            app.enrollment_state.live_active = Some(1);
            app.apply_message(AppMessage::EnrollmentFinished { run_id: 1, result });
            assert!(!app.enrollment_state.running);
            assert_eq!(
                app.enrollment_state.live_active, None,
                "the idle stepper must have no active step"
            );
        }
    }

    /// A device-catalog response for a previous device must not be shown
    /// under the current one, nor clear the current request's spinner.
    #[test]
    fn a_late_firmware_catalog_for_another_device_is_ignored() {
        let (_t, mut app) = build();
        app.firmware_state.selected_device = Some("new".into());
        app.firmware_state.catalog_request = Some("new".into());
        app.firmware_state.catalog_loading = true;
        app.firmware_state.catalog_generation = 7;
        let generation = app.firmware_state.catalog_generation;

        app.apply_message(AppMessage::FirmwareDeviceCatalogLoaded {
            generation,
            udid: "old".into(),
            identifier: "iPad7,11".into(),
            result: Ok(device_catalog("iPad7,11")),
        });
        assert!(
            app.firmware_state.catalog_loading,
            "a stale response must not end the current request"
        );
        assert!(app.firmware_state.device_catalog.is_none());

        app.apply_message(AppMessage::FirmwareDeviceCatalogLoaded {
            generation,
            udid: "new".into(),
            identifier: "iPad13,4".into(),
            result: Ok(device_catalog("iPad13,4")),
        });
        assert!(!app.firmware_state.catalog_loading);
        assert_eq!(
            app.firmware_state
                .device_catalog_for("iPad13,4")
                .map(|d| d.identifier.as_str()),
            Some("iPad13,4")
        );
        assert!(app.firmware_state.device_catalog_for("iPad7,11").is_none());
    }

    /// A response for the *current* UDID but a superseded generation must be
    /// ignored: the UDID guard alone is not enough, since two fetches for the
    /// same device can overlap.
    #[test]
    fn a_stale_generation_device_response_for_the_same_udid_is_ignored() {
        let (_t, mut app) = build();
        app.firmware_state.selected_device = Some("dev".into());
        app.firmware_state.catalog_request = Some("dev".into());
        app.firmware_state.catalog_loading = true;
        app.firmware_state.catalog_generation = 5;

        app.apply_message(AppMessage::FirmwareDeviceCatalogLoaded {
            generation: 4,
            udid: "dev".into(),
            identifier: "iPad13,4".into(),
            result: Ok(device_catalog("iPad13,4")),
        });
        assert!(
            app.firmware_state.catalog_loading,
            "a stale generation must not end the current request"
        );
        assert_eq!(app.firmware_state.catalog_request.as_deref(), Some("dev"));
        assert!(app.firmware_state.device_catalog.is_none());

        app.apply_message(AppMessage::FirmwareDeviceCatalogLoaded {
            generation: 5,
            udid: "dev".into(),
            identifier: "iPad13,4".into(),
            result: Ok(device_catalog("iPad13,4")),
        });
        assert!(!app.firmware_state.catalog_loading);
        assert!(app.firmware_state.device_catalog_for("iPad13,4").is_some());
    }

    /// Board ids from a superseded fetch must not overwrite or erase the pair
    /// stored by the current fetch.
    #[test]
    fn a_stale_generation_board_id_response_is_ignored() {
        let (_t, mut app) = build();
        app.firmware_state.catalog_generation = 5;
        app.firmware_state
            .device_board_ids
            .insert("dev".into(), (0x0d, 0x8112));

        app.apply_message(AppMessage::FirmwareDeviceBoardIds {
            generation: 4,
            udid: "dev".into(),
            board_ids: Some((0xff, 0xff)),
        });
        app.apply_message(AppMessage::FirmwareDeviceBoardIds {
            generation: 4,
            udid: "dev".into(),
            board_ids: None,
        });
        assert_eq!(
            app.firmware_state.device_board_ids.get("dev"),
            Some(&(0x0d, 0x8112)),
            "a stale fetch must neither overwrite nor erase the cache"
        );

        // The current generation still applies, both ways.
        app.apply_message(AppMessage::FirmwareDeviceBoardIds {
            generation: 5,
            udid: "dev".into(),
            board_ids: Some((0x0e, 0x8010)),
        });
        assert_eq!(
            app.firmware_state.device_board_ids.get("dev"),
            Some(&(0x0e, 0x8010))
        );
        app.apply_message(AppMessage::FirmwareDeviceBoardIds {
            generation: 5,
            udid: "dev".into(),
            board_ids: None,
        });
        assert!(!app.firmware_state.device_board_ids.contains_key("dev"));
    }

    /// An older fetch's failure must not clear the request of a newer fetch
    /// that is still in flight — that used to drop the newer device list and
    /// leave the screen on "No firmware listed" until a manual refresh.
    #[test]
    fn a_stale_catalog_failure_does_not_strand_the_newer_device_fetch() {
        let (_t, mut app) = build();
        app.firmware_state.selected_device = Some("new".into());
        app.firmware_state.catalog_request = Some("new".into());
        app.firmware_state.catalog_loading = true;
        app.firmware_state.catalog_generation = 2;
        let current = app.firmware_state.catalog_generation;

        // The older fetch (generation 1) failed after the newer one started.
        app.apply_message(AppMessage::FirmwareCatalogLoaded {
            generation: 1,
            result: Err("network blip".into()),
        });
        assert_eq!(
            app.firmware_state.catalog_request.as_deref(),
            Some("new"),
            "a stale failure must not clear the newer request"
        );
        assert!(
            app.firmware_state.catalog_loading,
            "the newer fetch is still loading"
        );

        // The newer fetch's device list then arrives and must be applied.
        app.apply_message(AppMessage::FirmwareDeviceCatalogLoaded {
            generation: current,
            udid: "new".into(),
            identifier: "iPad13,4".into(),
            result: Ok(device_catalog("iPad13,4")),
        });
        assert!(!app.firmware_state.catalog_loading);
        assert_eq!(
            app.firmware_state
                .device_catalog_for("iPad13,4")
                .map(|d| d.identifier.as_str()),
            Some("iPad13,4"),
            "the newer fetch's list must survive the older failure"
        );
    }

    fn device_catalog(identifier: &str) -> crate::firmware::catalog::DeviceCatalog {
        crate::firmware::catalog::DeviceCatalog {
            name: identifier.into(),
            identifier: identifier.into(),
            boards: Vec::new(),
            boardconfig: String::new(),
            platform: String::new(),
            cpid: 0,
            bdid: 0,
            firmwares: Vec::new(),
        }
    }

    #[test]
    fn confirm_request_danger_flag() {
        let req = crate::ui::confirm::ConfirmRequest::new("t", "b").danger();
        assert!(req.danger);
        let mut state = crate::ui::confirm::ConfirmState::default();
        state.open(req);
        assert!(state.is_open());
    }

    /// A preflight verdict is only about the inputs it was started with.
    ///
    /// The operator can change the device, IPSW, behavior or work dir while
    /// the check runs (the selectors stay interactive). The response then
    /// describes something no longer on screen, and installing it would enable
    /// Restore on a verdict for another device — the exact bypass the capability
    /// gate exists to prevent.
    #[test]
    fn a_preflight_result_for_inputs_that_changed_is_discarded() {
        let (_tmp, mut app) = build();
        app.firmware_state.selected_device = Some("udid-x".into());
        app.firmware_state.ipsw_path = "/fw/new.ipsw".into();
        app.firmware_state.work_dir = "/tmp".into();
        app.firmware_state.checking = true;

        let stale = crate::ui::firmware::CheckInputs {
            udid: "udid-x".into(),
            ipsw_path: "/fw/old.ipsw".into(),
            work_dir: "/tmp".into(),
            behavior: crate::firmware::ipsw::RestoreBehavior::Update,
        };
        app.apply_message(AppMessage::FirmwareChecked {
            inputs: stale,
            board_ids: None,
            result: Err("should never surface".into()),
        });

        assert!(!app.firmware_state.checking, "the spinner must stop");
        assert!(app.firmware_state.report.is_none());
        assert!(app.firmware_state.report_inputs.is_none());
        assert!(
            app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("discarded")),
            "the drop must be visible: {:?}",
            app.firmware_state.log
        );
        assert!(
            !app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("should never surface")),
            "the stale failure must not be reported as the current one"
        );
    }

    /// Unplugging the selected device must drop its verdict, or the report
    /// stays on screen beside a Restore button for a device that is gone.
    #[test]
    fn losing_the_selected_device_drops_the_preflight_report() {
        let (_tmp, mut app) = build();
        app.firmware_state.selected_device = Some("udid-x".into());
        app.firmware_state.report_inputs = Some(crate::ui::firmware::CheckInputs {
            udid: "udid-x".into(),
            ipsw_path: "/fw/x.ipsw".into(),
            work_dir: "/tmp".into(),
            behavior: crate::firmware::ipsw::RestoreBehavior::Update,
        });

        app.apply_message(AppMessage::DeviceList(Vec::new()));

        assert!(app.firmware_state.report.is_none());
        assert!(app.firmware_state.report_inputs.is_none());
    }

    /// A retry must not keep rendering the previous attempt's failure.
    ///
    /// `FirmwareDownloadProgress` updates the existing row in place, and the
    /// row picks its mark from `error.is_some()` before it looks at `active` —
    /// so a stale error made a perfectly healthy retry render as "✗ <old
    /// message>" for the whole of a multi-gigabyte fetch.
    #[test]
    fn a_retry_clears_the_previous_failure() {
        let (_t, mut app) = build();
        let label = "iPad7,11_18.3.2_22D82_Restore.ipsw".to_string();
        let progress = |done: u64| {
            AppMessage::FirmwareDownloadProgress(crate::firmware::download::Progress {
                done,
                total: 4096,
                label: label.clone(),
            })
        };

        // First attempt gets a row, then fails.
        app.apply_message(progress(100));
        app.apply_message(AppMessage::FirmwareDownloadFailed {
            label: label.clone(),
            error: "digest mismatch".into(),
        });
        assert!(app.firmware_state.downloads[0].error.is_some());

        // The retry must clear it, not inherit it.
        app.apply_message(progress(1024));

        let row = &app.firmware_state.downloads[0];
        assert_eq!(row.label, label);
        assert!(row.active);
        assert_eq!(row.done, 1024);
        assert!(
            row.error.is_none(),
            "the retry must not inherit the old error: {:?}",
            row.error
        );
    }

    /// A finished download has nothing left to cancel.
    ///
    /// The row's Cancel button is driven by the handle map, so a handle that
    /// outlives its task either offers a cancel that cannot arrive or (worse)
    /// leaves a stale row on screen. Both completion messages drop it.
    #[test]
    fn a_finished_download_drops_its_cancel_handle() {
        let (_t, mut app) = build();
        let label = "iPad7,11_18.3.2_22D82_Restore.ipsw".to_string();
        let progress = |done: u64| {
            AppMessage::FirmwareDownloadProgress(crate::firmware::download::Progress {
                done,
                total: 4096,
                label: label.clone(),
            })
        };

        for outcome in [
            AppMessage::FirmwareDownloaded {
                path: "/tmp/x.ipsw".into(),
                label: label.clone(),
                udid: None,
                product_type: None,
            },
            AppMessage::FirmwareDownloadFailed {
                label: label.clone(),
                error: "cancelled by the operator; the partial file was deleted".into(),
            },
        ] {
            // A run in flight: the row exists and its handle is registered.
            app.apply_message(progress(1));
            app.firmware_state.download_sessions.insert(
                label.clone(),
                crate::firmware::download::DownloadSession::new(),
            );
            assert!(
                app.firmware_state.download_sessions.contains_key(&label),
                "the row must have a live handle before it finishes"
            );

            app.apply_message(outcome);

            assert!(
                app.firmware_state.download_sessions.is_empty(),
                "a finished download has nothing left to cancel"
            );
        }
    }

    /// Both messages that can change "is this build already here?" must drop
    /// the cache: a finished download writes a file, and re-picking the
    /// directory (including the same one, as a refresh) re-answers the
    /// question.
    ///
    /// `FirmwareState::invalidate_on_disk`'s own test calls it directly, so
    /// without this test the two call sites in `apply_message` are unpinned —
    /// the row would keep offering Download for a file already on disk.
    #[test]
    fn the_download_and_directory_messages_drop_the_on_disk_cache() {
        let (tmp, mut app) = build();
        let entry = firmware_entry();
        let dir = tmp.path().to_string_lossy().to_string();
        app.firmware_state.firmware_dir = dir.clone();

        // Prime a cached `false`, then create the file behind the app's back
        // so only an invalidation can change the answer.
        assert!(!app.firmware_state.is_on_disk(&entry));
        let path = crate::firmware::download::destination_for(tmp.path(), &entry);
        std::fs::write(&path, b"ipsw").unwrap();

        app.apply_message(AppMessage::FirmwareDownloaded {
            path: path.to_string_lossy().to_string(),
            label: entry.file_name(),
            udid: None,
            product_type: None,
        });
        assert!(
            app.firmware_state.is_on_disk(&entry),
            "a finished download must drop the cached answer"
        );

        // Re-picking the same directory is the operator's refresh gesture, and
        // the directory key cannot differ — only the explicit invalidation can
        // make the new answer visible.
        std::fs::remove_file(&path).unwrap();
        app.apply_message(AppMessage::FirmwareDirChosen(dir));
        assert!(
            !app.firmware_state.is_on_disk(&entry),
            "re-picking the directory must drop the cached answer"
        );
    }

    fn firmware_entry() -> crate::firmware::catalog::FirmwareEntry {
        crate::firmware::catalog::FirmwareEntry {
            identifier: "iPad7,11".into(),
            version: "18.3.2".into(),
            buildid: "22D82".into(),
            filesize: 1024,
            url: "https://example.invalid/x.ipsw".into(),
            sha256sum: "0".repeat(64),
            sha1sum: String::new(),
            md5sum: String::new(),
            signed: true,
            releasedate: String::new(),
        }
    }

    #[test]
    fn log_level_colors_distinct() {
        let colors = [
            LogLevel::Info.color(),
            LogLevel::Ok.color(),
            LogLevel::Err.color(),
            LogLevel::Accent.color(),
        ];
        for i in 0..colors.len() {
            for j in (i + 1)..colors.len() {
                assert_ne!(colors[i], colors[j]);
            }
        }
    }

    /// The periodic-repaint gate must cover every in-flight screen and
    /// nothing else.
    ///
    /// Narrowing it (firmware flags ignored) leaves a multi-second
    /// preflight drawing a frozen "Checking…" for its whole duration;
    /// widening it (always true) pins a core while the app sits idle.
    /// Both directions are asserted, not only the one U-P1-2 needed.
    #[test]
    fn wants_periodic_repaint_truth_table() {
        // (enrollment running, firmware checking, firmware restoring)
        let cases = [
            (false, false, false, false),
            (true, false, false, true),
            (false, true, false, true),
            (false, false, true, true),
            (true, true, false, true),
            (true, false, true, true),
            (false, true, true, true),
            (true, true, true, true),
        ];
        for (enrolling, checking, restoring, expected) in cases {
            assert_eq!(
                wants_periodic_repaint(enrolling, checking, restoring),
                expected,
                "enrollment={enrolling} checking={checking} restoring={restoring}"
            );
        }
    }

    #[test]
    fn next_poll_delay_is_the_earlier_of_the_device_and_org_deadlines() {
        let now = Instant::now();
        assert!(
            next_poll_delay(Some(now), Some(now)) <= Duration::from_secs(2),
            "the 2s device poll is the earlier deadline"
        );
        let overdue_device = now - Duration::from_secs(3);
        assert_eq!(
            next_poll_delay(Some(overdue_device), Some(now)),
            Duration::ZERO,
            "an overdue device poll is due now"
        );
        let overdue_org = now - Duration::from_secs(6);
        assert_eq!(
            next_poll_delay(Some(now), Some(overdue_org)),
            Duration::ZERO,
            "an overdue org poll is due now"
        );
        assert_eq!(next_poll_delay(None, None), Duration::ZERO);
    }

    #[test]
    fn an_idle_app_requests_a_repaint_for_the_next_poll() {
        let ctx = egui::Context::default();
        let now = Instant::now();
        let mut requested = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            request_next_repaint(ctx, false, Some(now), Some(now));
            requested = ctx.has_requested_repaint_for(&ctx.viewport_id());
        });
        assert!(
            requested,
            "without a wake at the poll deadline the idle app never polls"
        );
    }
}
