//! Firmware screen — the Configurator "Restore" action, in the GUI.
//!
//! Shape follows the Enrollment screen: selectors → run → live log.
//! A restore is a 10–40 minute operation with a cancel button, which is
//! why it gets a screen rather than a Devices-table row action or a side
//! panel.
//!
//! What ships enabled here is **Check firmware** plus **Erase**, the one
//! restore behavior validated end to end on hardware (iPad12,1,
//! 2026-12-03). Erase is gated on
//! [`Capability::FirmwareRestoreIpsw`], on a connected device, and on a
//! restoreable preflight report whose inputs still match the screen. The
//! data-preserving **Restore/Update** behavior is shown disabled: it needs
//! the preboard/stashbag handshake, which is not implemented, and the
//! restore entry point refuses it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, RichText, Ui};

use crate::app::{App, AppMessage, LogLevel};
use crate::capabilities::Capability;
use crate::firmware::catalog::{Catalog, DeviceCatalog, FirmwareEntry};
use crate::firmware::download;
use crate::firmware::ipsw::RestoreBehavior;
use crate::firmware::preflight::{self, PreflightReport};
use crate::ui::confirm::ConfirmRequest;
use crate::ui::theme;

/// The inputs one preflight verdict belongs to.
///
/// Carried in [`crate::app::AppMessage::FirmwareChecked`] so a result for a
/// device, IPSW, behavior or work directory the operator has moved off is
/// dropped instead of rendered under the current one — and stored beside the
/// report so the restore entry point can assert it is still restoring what was
/// checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckInputs {
    pub udid: String,
    pub ipsw_path: String,
    pub work_dir: String,
    pub behavior: RestoreBehavior,
}

impl CheckInputs {
    /// The inputs currently on screen, normalized the way preflight receives
    /// them (paths trimmed).
    pub fn from_state(state: &FirmwareState) -> Self {
        Self {
            udid: state.selected_device.clone().unwrap_or_default(),
            ipsw_path: state.ipsw_path.trim().to_string(),
            work_dir: state.work_dir.trim().to_string(),
            behavior: state.behavior.unwrap_or(RestoreBehavior::Erase),
        }
    }
}

/// Only Erase is validated in this build.
///
/// Update (labelled "Restore" in older builds) preserves user data through the
/// preboard/stashbag handshake, which is not implemented. The restore entry
/// point refuses it as well; this is the UI half of that restriction.
fn behavior_selectable(behavior: RestoreBehavior) -> bool {
    matches!(behavior, RestoreBehavior::Erase)
}

/// Whether the Restore/Erase button may become enabled.
///
/// Kept pure so the behavior restriction is testable without a frame.
fn restore_ready(
    can_restore: bool,
    behavior: RestoreBehavior,
    has_device: bool,
    inputs_current: bool,
    report_restoreable: bool,
    busy: bool,
) -> bool {
    can_restore
        && behavior_selectable(behavior)
        && has_device
        && inputs_current
        && report_restoreable
        && !busy
}

/// Per-screen state.
#[derive(Debug, Default)]
pub struct FirmwareState {
    /// Selected device, by UDID. `None` means nothing is chosen yet.
    pub selected_device: Option<String>,
    /// Path to the IPSW the operator picked.
    pub ipsw_path: String,
    /// Where the restore may write scratch files.
    pub work_dir: String,
    pub behavior: Option<RestoreBehavior>,

    /// Where downloaded IPSWs are saved. Distinct from `work_dir` on
    /// purpose: a firmware image is a long-lived artifact, while the
    /// work dir holds the restore's disposable scratch (tens of GB).
    /// Keeping them apart means the free-space check on the work dir
    /// stays honest.
    pub firmware_dir: String,
    /// The device list from the firmware catalog.
    pub catalog: Option<Catalog>,
    /// The build list for one product type, stored with the identifier it was
    /// fetched for.
    ///
    /// Rendering only uses it when the key matches the selected device's
    /// product type, so a late response for a previous device cannot be shown
    /// (and downloaded) under the new one.
    pub device_catalog: Option<(String, DeviceCatalog)>,
    /// Board id and chip id per device, by UDID.
    ///
    /// These identify the device even when it refuses the lockdown
    /// session and reports no product type — see
    /// [`crate::ui::firmware::product_type_of`]. Read from lockdown
    /// once the device is known; the catalog's board table turns them
    /// into a product type.
    pub device_board_ids: HashMap<String, (u64, u64)>,
    /// A catalog fetch is in flight.
    pub catalog_loading: bool,
    /// UDID of the device whose build list is being fetched.
    ///
    /// Loading is only cleared by the response carrying this UDID, so an
    /// answer for a device the operator moved off cannot end the spinner for
    /// the one now selected.
    pub catalog_request: Option<String>,
    /// Sequence number of the newest catalog fetch.
    ///
    /// Both catalog messages carry the generation they were started with;
    /// only a response for this generation may change the screen, so a
    /// failure from an older in-flight fetch cannot strand a newer one.
    pub catalog_generation: u64,
    /// Whether to show builds Apple no longer signs. Design decision
    /// (2026-10-30): signed builds by default, with the unsigned ones
    /// available behind this toggle and labelled as not installable.
    pub show_unsigned: bool,
    /// Live and finished downloads.
    pub downloads: Vec<DownloadState>,
    /// The cancel handle of each download in flight, by label.
    ///
    /// Kept beside `downloads` rather than inside `DownloadState` because the
    /// row is a plain value the message handler rewrites on every progress
    /// tick, while the handle has to outlive all of them: it is the only way
    /// the UI can stop a fetch it started. Entries are removed when the task
    /// reports back (downloaded or failed), so a finished row offers no Cancel.
    pub download_sessions: HashMap<String, download::DownloadSession>,

    /// Preflight in flight.
    pub checking: bool,
    pub report: Option<PreflightReport>,
    /// The inputs `report` was computed for.
    ///
    /// "Ready to restore" is a verdict about one device + IPSW + behavior +
    /// work directory. Any input change clears this along with the report, so
    /// a present report always describes what is on screen, and the restore
    /// entry point can refuse when it does not.
    pub report_inputs: Option<CheckInputs>,

    /// Restore in flight.
    pub running: bool,
    /// The live restore's cancel handle. `Some` only while a restore is
    /// running — the UI clones nothing; it calls `cancel()` on this and
    /// the running restore sees the flag through its own clone.
    pub pending_session: Option<crate::firmware::restore::RestoreSession>,
    pub log: Vec<(LogLevel, String)>,
    /// The last few restores, newest first.
    pub history: Vec<RestoreRecord>,

    /// Confirm modal for a destructive or committed action.
    pub confirm: Option<ConfirmRequest>,
    /// UDID the pending confirm targets.
    pub pending_udid: Option<String>,
    /// Typed confirmation for Erase. The operator must reproduce the
    /// device name before an Erase will run.
    pub erase_typed: String,

    /// Which builds are already downloaded, by IPSW file name.
    ///
    /// `is_on_disk` is a `stat` per build row, and the screen renders every
    /// build every frame — 100 builds at 60 fps is 6000 stats a second on the
    /// UI thread for an answer that changes only when the directory or the
    /// files in it change. Filled lazily, cleared by
    /// [`FirmwareState::invalidate_on_disk`] (a directory change, a finished
    /// download) and whenever `firmware_dir` itself differs from
    /// `on_disk_dir`.
    ///
    /// A file deleted behind the app's back keeps reading as downloaded until
    /// the next invalidation; the alternative — stat'ing every row every
    /// frame — is what this cache exists to avoid.
    pub on_disk: HashMap<String, bool>,
    /// The directory `on_disk` was computed for.
    pub on_disk_dir: String,
}

impl FirmwareState {
    /// Whether `build` is already downloaded into `firmware_dir`.
    ///
    /// Memoised per file name — see [`FirmwareState::on_disk`] for why. The
    /// directory is part of the key: a changed `firmware_dir` clears the map,
    /// so a stale answer cannot survive the operator pointing the field
    /// somewhere else.
    pub fn is_on_disk(&mut self, build: &FirmwareEntry) -> bool {
        let dir = self.firmware_dir.trim().to_string();
        if self.on_disk_dir != dir {
            self.on_disk.clear();
            self.on_disk_dir = dir.clone();
        }
        let name = build.file_name();
        if let Some(hit) = self.on_disk.get(&name) {
            return *hit;
        }
        let found = download::destination_for(Path::new(&dir), build).exists();
        self.on_disk.insert(name, found);
        found
    }

    /// Drop the cached "already downloaded" answers.
    ///
    /// Called when something that can change them happens: the directory is
    /// re-picked, a download finishes.
    pub fn invalidate_on_disk(&mut self) {
        self.on_disk.clear();
        self.on_disk_dir.clear();
    }

    /// The stored build list, but only when it belongs to `product_type`.
    ///
    /// The checksum of the key is the whole point: a list fetched for a
    /// previously selected device must never render (or be downloaded) under
    /// the current one.
    pub fn device_catalog_for(&self, product_type: &str) -> Option<&DeviceCatalog> {
        self.device_catalog
            .as_ref()
            .and_then(|(identifier, dev)| (identifier == product_type).then_some(dev))
    }

    /// Append one line to the restore activity log, keeping it bounded.
    pub fn log_line(&mut self, level: LogLevel, line: impl Into<String>) {
        self.log.push((level, line.into()));
        if self.log.len() > 500 {
            let drop = self.log.len() - 500;
            self.log.drain(0..drop);
        }
    }

    /// Drop the preflight verdict and the inputs it was computed for.
    ///
    /// Every input change goes through this: a text edit, a picker, a device
    /// switch, a behavior switch. That is what makes "a report is present"
    /// mean "the report matches the fields on screen".
    pub fn clear_report(&mut self) {
        self.report = None;
        self.report_inputs = None;
    }
}

/// One download, live or finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadState {
    /// The file name being fetched.
    pub label: String,
    pub done: u64,
    pub total: u64,
    /// Whether this download is still running.
    pub active: bool,
    /// Set when it failed. The message says why — a digest mismatch
    /// also says the file was deleted.
    pub error: Option<String>,
}

impl DownloadState {
    /// Completion as a fraction, when the total is known.
    pub fn fraction(&self) -> Option<f32> {
        if self.total == 0 {
            None
        } else {
            Some((self.done as f32 / self.total as f32).clamp(0.0, 1.0))
        }
    }

    /// One-line rendering for the UI.
    pub fn render(&self) -> String {
        let done = humansize::format_size(self.done, humansize::DECIMAL);
        match self.total {
            0 => done,
            t => {
                let total = humansize::format_size(t, humansize::DECIMAL);
                let pct = (self.fraction().unwrap_or(0.0) * 100.0) as u32;
                format!("{done} / {total} ({pct}%)")
            }
        }
    }
}

/// Whether a download of this build is already in flight.
///
/// The Download button is disabled while one runs, and `spawn_download`
/// refuses a second one outright. Two concurrent runs of the same build are
/// exactly what the per-run `.part` name in [`crate::firmware::download`]
/// exists to survive; this is the part that stops an operator starting one by
/// accident in the first place (the button used to stay enabled for the whole
/// 8–13 GB fetch).
pub fn is_downloading(downloads: &[DownloadState], label: &str) -> bool {
    downloads.iter().any(|d| d.label == label && d.active)
}

/// What the Cancel button on a download row can do this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelAction {
    /// Nothing to cancel: the row is finished, or its task already reported.
    None,
    /// Offer it.
    Offer,
    /// A cancel has been asked for and the fetch has not reported back yet.
    AlreadyAsked,
}

/// Whether a download row gets a Cancel button, and in which state.
///
/// Two rules kept out of the drawing code. A finished row offers nothing —
/// there is no task left to stop. And a row whose cancel has been asked for
/// says so instead of offering the same button again: the loop stops at its
/// next checkpoint, which on a throttled body can be a moment later, and a
/// button that looks unpressed invites a second click that does nothing.
pub fn cancel_action(
    row: &DownloadState,
    sessions: &HashMap<String, download::DownloadSession>,
) -> CancelAction {
    if !row.active {
        return CancelAction::None;
    }
    match sessions.get(&row.label) {
        Some(session) if session.is_cancelled() => CancelAction::AlreadyAsked,
        Some(_) => CancelAction::Offer,
        None => CancelAction::None,
    }
}

/// What one restore attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRecord {
    pub udid: String,
    pub device_name: String,
    pub ipsw: String,
    pub behavior: RestoreBehavior,
    pub outcome: String,
    pub ok: bool,
}

pub fn show(ui: &mut Ui, app: &mut App) {
    // Header.
    ui.vertical(|ui| {
        ui.label(
            RichText::new("Maintain")
                .monospace()
                .size(11.0)
                .color(theme::FG_MUTED),
        );
        ui.add_space(2.0);
        ui.heading("Firmware");
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Verify an IPSW against a connected device, then erase and reinstall it. \
                     Data-preserving Restore is not validated in this build.",
                )
                .color(theme::FG_MUTED),
            )
            .wrap(),
        );
        ui.add_space(12.0);
    });

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if app.devices.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "No devices connected. Plug in an iPhone or iPad and pair it \
                             before checking firmware.",
                        )
                        .color(theme::FG_MUTED),
                    )
                    .wrap(),
                );
                ui.add_space(16.0);
            }

            // Target and Activity sit in two equal-width cards, mirroring
            // the Enrollment screen. The old `horizontal_wrapped` let the
            // Activity box shrink to its one-line placeholder (and grow
            // when a log line arrived), and the form fields had ragged
            // label/input alignment.
            let column_gap = 14.0;
            let column_width = ((ui.available_width() - column_gap) / 2.0).max(300.0);
            egui::Grid::new("firmware-grid")
                .num_columns(2)
                .spacing([column_gap, 0.0])
                .min_col_width(column_width)
                .max_col_width(column_width)
                .show(ui, |ui| {
                    render_selectors(ui, app);
                    render_live_log(ui, app);
                    ui.end_row();
                });
            ui.add_space(16.0);

            render_downloads(ui, app);
            ui.add_space(16.0);

            render_report(ui, app);
            ui.add_space(16.0);

            render_history(ui, app);
        });

    render_confirm(ui, app);
}

// ── downloads ────────────────────────────────────────────────────

/// The compatible-firmware section: which builds exist for the selected
/// device, and the button that fetches one.
fn render_downloads(ui: &mut Ui, app: &mut App) {
    let device = app.firmware_state.selected_device.clone();
    let product_type = device.as_ref().and_then(|udid| product_type_of(app, udid));
    let board_ids = device
        .as_ref()
        .and_then(|udid| app.firmware_state.device_board_ids.get(udid).copied());

    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Firmware for this device").color(theme::FG_MUTED));
        ui.add_space(4.0);
        match &product_type {
            Some(pt) => {
                ui.label(RichText::new(pt).monospace().color(theme::FG));
                // Show the board ids too. They are what the match was
                // made on, and they are the one thing a device reports
                // even while it refuses the lockdown session.
                if let Some((board, chip)) = board_ids {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("board {board:#x} · chip {chip:#x}"))
                            .monospace()
                            .size(11.0)
                            .color(theme::FG_MUTED),
                    );
                }
            }
            None => match board_ids {
                // The board ids are known but no product type came out of
                // them. Three states hide behind that: the catalog has not
                // arrived, it is being fetched, or it simply has no entry for
                // this board — a device newer than the catalog's data. Only
                // the first two are waitable; the third has to say so, or the
                // screen sits on "looking up the product type…" for ever.
                Some((board, chip)) => {
                    let unknown = board_is_unknown(
                        board,
                        chip,
                        app.firmware_state.catalog.as_ref(),
                        app.firmware_state.catalog_loading,
                    );
                    let (text, color) = if unknown {
                        (
                            format!(
                                "board {board:#x} · chip {chip:#x} — \
                                 not in the firmware catalog"
                            ),
                            theme::WARNING,
                        )
                    } else {
                        (
                            format!(
                                "board {board:#x} · chip {chip:#x} — \
                                 looking up the product type…"
                            ),
                            theme::FG_DIM,
                        )
                    };
                    ui.label(RichText::new(text).monospace().size(11.0).color(color));
                }
                None => {
                    ui.label(
                        RichText::new("select a device to see its compatible firmware")
                            .color(theme::FG_DIM),
                    );
                }
            },
        }
        ui.add_space(8.0);
        if ui
            .add(egui::Button::new(RichText::new("Refresh")).fill(theme::PANEL))
            .on_hover_text("Re-fetch the firmware catalog")
            .clicked()
        {
            spawn_catalog_fetch(app);
        }
    });

    // Where downloads land. The field grows with the window (up to a
    // sensible cap) so a full path is readable instead of scrolling
    // inside a fixed 220px box.
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Firmware dir").color(theme::FG_MUTED));
        let edit_w = (ui.available_width() - 100.0).clamp(160.0, 520.0);
        ui.add(
            egui::TextEdit::singleline(&mut app.firmware_state.firmware_dir)
                .hint_text(theme::hint("where downloaded IPSWs are saved"))
                .desired_width(edit_w)
                .text_color(theme::FG),
        );
        if ui
            .add(egui::Button::new(RichText::new("Browse…")).fill(theme::PANEL))
            .on_hover_text("Choose where downloaded firmware is saved")
            .clicked()
        {
            spawn_firmware_dir_picker(app);
        }
    });

    // The unsigned toggle. Signed builds are the ones a device will
    // accept, so they are the default; the rest are available but
    // labelled.
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        let mut show = app.firmware_state.show_unsigned;
        let resp = ui.checkbox(&mut show, "Show builds Apple no longer signs");
        if resp.changed() {
            app.firmware_state.show_unsigned = show;
        }
        resp.on_hover_text(
            "Apple stops signing a version a few weeks after release. An unsigned \
             build cannot be restored to a stock device.",
        );
    });

    // Live downloads.
    if !app.firmware_state.downloads.is_empty() {
        ui.add_space(8.0);
        ui.label(RichText::new("Downloads").color(theme::FG_MUTED));
        ui.add_space(4.0);
        // Cloned out: the rows are read-only here, and the cancel handles live
        // in a second field of the same state — borrowing both at once is what
        // the clone avoids.
        let rows = app.firmware_state.downloads.clone();
        for d in &rows {
            let (mark, color) = match &d.error {
                Some(_) => (theme::MARK_FAIL, theme::ERROR),
                None if d.active => (theme::MARK_DOWN, theme::ACCENT),
                None => (theme::MARK_OK, theme::SUCCESS),
            };
            let action = cancel_action(d, &app.firmware_state.download_sessions);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(mark).color(color));
                ui.add(egui::Label::new(RichText::new(&d.label).monospace().size(11.0)).wrap());
                ui.add(
                    egui::Label::new(
                        RichText::new(d.render())
                            .monospace()
                            .size(11.0)
                            .color(theme::FG_MUTED),
                    )
                    .wrap(),
                );
                // A 12 GB fetch with no way out but quitting the app is what
                // the audit found. The cancel is cooperative: the loop stops
                // within one chunk, or at once if the server has stalled.
                if !matches!(action, CancelAction::None) {
                    let asked = matches!(action, CancelAction::AlreadyAsked);
                    let btn = egui::Button::new(RichText::new(if asked {
                        "Cancelling…"
                    } else {
                        "Cancel"
                    }))
                    .fill(theme::PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .rounding(egui::Rounding::same(6.0));
                    let resp = ui.add_enabled(!asked, btn).on_hover_text(
                        "Stop this download. The partial file is deleted — a download does \
                             not resume.",
                    );
                    if resp.clicked() {
                        if let Some(session) = app.firmware_state.download_sessions.get(&d.label) {
                            session.cancel();
                        }
                    }
                }
            });
            if let Some(err) = &d.error {
                ui.add(egui::Label::new(RichText::new(err).size(11.0).color(theme::ERROR)).wrap());
            }
        }
    }

    // The build list.
    ui.add_space(8.0);
    if app.firmware_state.catalog_loading {
        ui.label(RichText::new("Loading firmware catalog…").color(theme::FG_MUTED));
        return;
    }

    let Some(product_type) = product_type else {
        return;
    };

    let Some(dev) = app.firmware_state.device_catalog_for(&product_type) else {
        ui.label(
            RichText::new(format!("No firmware listed for {product_type}.")).color(theme::FG_MUTED),
        );
        return;
    };

    // Clone the build list out before rendering. The rows need `&mut App`
    // (to start a download), and the catalog is borrowed from inside it —
    // so the list has to be owned before the closure can take the borrow.
    let builds: Vec<FirmwareEntry> = dev
        .compatible(!app.firmware_state.show_unsigned)
        .into_iter()
        .cloned()
        .collect();

    // Say how many there are. With 100 builds for one device, the list
    // is long enough that the operator needs to know whether the
    // filter is doing what they asked.
    let hidden = dev.firmwares.len() - builds.len();
    ui.horizontal_wrapped(|ui| {
        if builds.is_empty() {
            ui.label(
                RichText::new(if app.firmware_state.show_unsigned {
                    format!("No builds listed for {product_type}.")
                } else {
                    format!(
                        "No signed builds for {product_type} — Apple may have stopped signing it."
                    )
                })
                .color(theme::FG_MUTED),
            );
        } else {
            ui.label(
                RichText::new(crate::ui::plural(builds.len(), "build", "builds"))
                    .color(theme::FG_MUTED),
            );
            if hidden > 0 {
                ui.label(
                    RichText::new(format!("({hidden} older, unsigned — not shown)"))
                        .size(11.0)
                        .color(theme::FG_DIM),
                );
            }
        }
    });
    if builds.is_empty() {
        return;
    }

    egui::Frame::none()
        .fill(theme::PANEL)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .rounding(egui::Rounding::same(8.0))
        .inner_margin(egui::Margin::same(10.0))
        .show(ui, |ui| {
            for build in &builds {
                render_build_row(ui, app, build);
            }
        });
}

/// One row of the compatible-firmware list.
fn render_build_row(ui: &mut Ui, app: &mut App, build: &FirmwareEntry) {
    ui.horizontal_wrapped(|ui| {
        // Version.
        ui.label(RichText::new(build.version.clone()).monospace().color(
            if build.is_installable() {
                theme::FG
            } else {
                theme::FG_MUTED
            },
        ));

        // Build id.
        ui.label(
            RichText::new(build.buildid.clone())
                .monospace()
                .size(11.0)
                .color(theme::FG_MUTED),
        );

        // Size.
        ui.label(
            RichText::new(build.size_display())
                .size(11.0)
                .color(theme::FG_MUTED),
        );

        // Signing status. An unsigned build is not installable on a
        // stock device, so saying so is the whole point of showing it.
        if !build.is_installable() {
            ui.label(
                RichText::new("not signed — cannot be restored")
                    .size(11.0)
                    .color(theme::WARNING),
            );
        } else if build.is_prerelease() {
            ui.label(RichText::new("beta").size(11.0).color(theme::ACCENT));
        }

        ui.add_space(8.0);

        // The download button.
        //
        // `already` comes from the cached answer: this is a `stat` per row per
        // frame otherwise (see `FirmwareState::on_disk`).
        let already = app.firmware_state.is_on_disk(build);
        if already {
            ui.label(RichText::new("on disk").size(11.0).color(theme::SUCCESS));
            if ui
                .add(egui::Button::new(RichText::new("Use")).fill(theme::PANEL))
                .on_hover_text("Point the firmware field at this file")
                .clicked()
            {
                app.firmware_state.ipsw_path = download::destination_for(
                    Path::new(app.firmware_state.firmware_dir.trim()),
                    build,
                )
                .to_string_lossy()
                .to_string();
                app.firmware_state.clear_report();
            }
        } else {
            // One download per build at a time. The button stays enabled for
            // the whole fetch unless this says otherwise.
            let in_flight = is_downloading(&app.firmware_state.downloads, &build.file_name());
            let btn = egui::Button::new(RichText::new(if in_flight {
                "Downloading…"
            } else {
                "Download"
            }))
            .fill(theme::PANEL)
            .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
            .rounding(egui::Rounding::same(6.0));
            let resp = ui.add_enabled(
                !app.firmware_state.firmware_dir.trim().is_empty() && !in_flight,
                btn,
            );
            let clicked = resp.clicked();
            resp.on_hover_text(if in_flight {
                "This build is already downloading.".to_string()
            } else if build.is_installable() {
                format!("Download {} ({})", build.version, build.size_display())
            } else {
                "Apple does not sign this build — the device will refuse to restore it.".to_string()
            });
            if clicked {
                spawn_download(app, build.clone());
            }
        }
    });
}

/// Whether the catalog has been consulted and has no entry for this board.
///
/// The screen used to conflate "the list is still coming" with "there is no
/// list for this device": an unknown board — a device newer than the catalog's
/// data — left it on "looking up the product type…" indefinitely, with no build
/// list and no error. Only "the catalog is loaded and missed" is a dead end;
/// a fetch in flight is a wait.
fn board_is_unknown(board: u64, chip: u64, catalog: Option<&Catalog>, loading: bool) -> bool {
    !loading && catalog.is_some_and(|catalog| catalog.by_board(board, chip).is_none())
}

/// The product type of a connected device, e.g. `iPad7,11`.
///
/// Two routes to the same answer, in order of preference:
///
/// 1. **The device's own report.** `DeviceInfo::product_type` is the
///    same string the catalog calls the device's `identifier`. Simple
///    and exact — when the device will talk to us.
/// 2. **The board ids.** A device that refuses the lockdown session
///    (a locked screen, or one still on the setup wizard) reports no
///    `DeviceInfo` at all, and with it no product type. But the board
///    id and chip id are still readable — that was proven on the real
///    iPad7,11 on 2026-10-22, which refused its session yet still
///    answered `BoardId` and `HardwarePlatform`.
///
///    The catalog carries the same two numbers per product type, so
///    the board ids identify the device just as well as its name
///    does.
///
/// Returns `None` when neither route works: the device said nothing
/// about itself and its board ids are unavailable.
fn product_type_of(app: &App, udid: &str) -> Option<String> {
    // Route 1: the device told us.
    let from_device = app
        .devices
        .iter()
        .find(|d| d.udid == udid)
        .and_then(|d| d.info.as_ref())
        .and_then(|i| i.product_type.clone())
        .filter(|s| !s.is_empty());
    if from_device.is_some() {
        return from_device;
    }

    // Route 2: match the board ids against the catalog's board table.
    // The catalog must already be loaded for this to work; the
    // caller fetches it first.
    let catalog = app.firmware_state.catalog.as_ref()?;
    let (board_id, chip_id) = app.firmware_state.device_board_ids.get(udid)?;
    catalog
        .by_board(*board_id, *chip_id)
        .map(|d| d.identifier.clone())
}

// ── selectors ────────────────────────────────────────────────────

/// Minimum content height for the Target / Activity cards, matching the
/// Enrollment screen's balanced pair.
const CARD_MIN_HEIGHT: f32 = 252.0;

/// Fixed-width label column so the Device / Firmware / Behaviour / Work
/// dir controls line up vertically.
fn field_label(ui: &mut Ui, label: &str) {
    ui.add_sized(
        [72.0, 20.0],
        egui::Label::new(RichText::new(label).color(theme::FG_MUTED)),
    );
}

fn render_selectors(ui: &mut Ui, app: &mut App) {
    theme::panel_frame()
        .inner_margin(egui::Margin::same(16.0))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(CARD_MIN_HEIGHT);
                ui.label(
                    RichText::new("Target")
                        .monospace()
                        .size(11.0)
                        .color(theme::FG_MUTED),
                );
                ui.add_space(8.0);

                // Device.
                ui.horizontal(|ui| {
                    field_label(ui, "Device");
                    let mut label = app
                        .firmware_state
                        .selected_device
                        .as_ref()
                        .and_then(|udid| device_label(app, udid))
                        .unwrap_or_else(|| "(none)".into());
                    // Whether the operator picked a different device this frame.
                    // The fetch happens after the combo closes, because it needs
                    // `&mut app` and the combo's closure borrows it.
                    let mut picked_device = false;
                    egui::ComboBox::from_id_salt("firmware-device-combo")
                        .width(ui.available_width())
                        .selected_text(label.clone())
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    app.firmware_state.selected_device.is_none(),
                                    "(none)",
                                )
                                .clicked()
                            {
                                app.firmware_state.selected_device = None;
                                // No device, no build list, and nothing left to wait
                                // for. Bumping the generation retires any fetch still
                                // in flight, so its late error/result is dropped by
                                // the guards in `apply_message`.
                                app.firmware_state.clear_report();
                                app.firmware_state.device_catalog = None;
                                app.firmware_state.catalog_request = None;
                                app.firmware_state.catalog_generation += 1;
                                app.firmware_state.catalog_loading = false;
                            }
                            // Collect the UDIDs first: the loop borrows `app.devices`
                            // immutably, and the fetch below needs `&mut app`.
                            let device_udids: Vec<String> =
                                app.devices.iter().map(|d| d.udid.clone()).collect();
                            for udid in &device_udids {
                                let text = device_label(app, udid).unwrap_or_else(|| udid.clone());
                                if ui
                                    .add(egui::Label::new(RichText::new(&text)).wrap())
                                    .on_hover_text(&text)
                                    .clicked()
                                {
                                    app.firmware_state.selected_device = Some(udid.clone());
                                    app.firmware_state.clear_report();
                                    // A new device means a new firmware list.
                                    app.firmware_state.device_catalog = None;
                                    picked_device = true;
                                    label = text;
                                }
                            }
                        });
                    // Fetch the catalog for the selected device straight away —
                    // the operator's next click is almost certainly
                    // "Download", and making them press Refresh first is a
                    // pointless step.
                    if picked_device {
                        spawn_catalog_fetch(app);
                    }
                });

                // IPSW.
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    field_label(ui, "Firmware");
                    let edit_w = (ui.available_width() - 92.0).max(96.0);
                    let edited = ui.add(
                        egui::TextEdit::singleline(&mut app.firmware_state.ipsw_path)
                            .hint_text(theme::hint("path to .ipsw"))
                            .desired_width(edit_w)
                            .text_color(theme::FG),
                    );
                    if edited.changed() {
                        // A typed path is a different IPSW just as much as a picked
                        // one, so the preflight verdict no longer describes it.
                        app.firmware_state.clear_report();
                    }
                    if ui
                        .add(egui::Button::new(RichText::new("Browse…")).fill(theme::PANEL))
                        .on_hover_text("Pick an IPSW from disk")
                        .clicked()
                    {
                        spawn_ipsw_picker(app);
                    }
                });

                // Behaviour. Radio-style, because these are mutually exclusive
                // and the consequence differs sharply between them.
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    field_label(ui, "Behaviour");
                    let current = app
                        .firmware_state
                        .behavior
                        .unwrap_or(RestoreBehavior::Erase);
                    for (behavior, label) in [
                        (RestoreBehavior::Update, "Restore"),
                        (RestoreBehavior::Erase, "Erase"),
                    ] {
                        let selectable = behavior_selectable(behavior);
                        let selected = current == behavior;
                        let text = format!("{} {label}", if selected { "●" } else { "○" });
                        let color = if selected {
                            if behavior.is_destructive() {
                                theme::ERROR
                            } else {
                                theme::ACCENT
                            }
                        } else {
                            theme::FG_MUTED
                        };
                        let response = ui
                            .add_enabled(
                                selectable,
                                egui::Label::new(RichText::new(text).color(color)),
                            )
                            .on_hover_text(match behavior {
                                RestoreBehavior::Update => {
                                    crate::firmware::restore::UPDATE_NOT_VALIDATED_MESSAGE
                                }
                                RestoreBehavior::Erase => {
                                    "Erase wipes the device. Supervision is orphaned and it must be \
                                     re-enrolled."
                                }
                            });
                        if selectable && response.clicked() {
                            app.firmware_state.behavior = Some(behavior);
                            // The report was for the other behavior.
                            app.firmware_state.clear_report();
                        }
                        if behavior == RestoreBehavior::Update {
                            ui.add_space(10.0);
                        }
                    }
                });

                // Work dir.
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    field_label(ui, "Work dir");
                    let edit_w = (ui.available_width() - 92.0).max(96.0);
                    let edited = ui.add(
                        egui::TextEdit::singleline(&mut app.firmware_state.work_dir)
                            .hint_text(theme::hint("scratch space for the restore"))
                            .desired_width(edit_w)
                            .text_color(theme::FG),
                    );
                    if edited.changed() {
                        // A different work directory is a different free-space answer,
                        // and the report carries the one that was checked.
                        app.firmware_state.clear_report();
                    }
                    if ui
                        .add(egui::Button::new(RichText::new("Browse…")).fill(theme::PANEL))
                        .on_hover_text("Choose where the restore may write scratch files")
                        .clicked()
                    {
                        spawn_work_dir_picker(app);
                    }
                });
                if app.firmware_state.work_dir.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Required. A restore extracts the filesystem image here — several GB. \
                                 It is never defaulted, because the default temp dir is usually the \
                                 smallest filesystem on the machine.",
                            )
                            .size(11.0)
                            .color(theme::WARNING),
                        )
                        .wrap(),
                    );
                }

                ui.add_space(12.0);
                render_actions(ui, app);
            });
        });
}

fn render_actions(ui: &mut Ui, app: &mut App) {
    let busy = app.firmware_state.checking || app.firmware_state.running;
    // A stale selection (device unplugged after it was picked) must not
    // leave Check firmware live and send a preflight to a missing device.
    let has_device = app
        .firmware_state
        .selected_device
        .as_deref()
        .is_some_and(|udid| app.devices.iter().any(|d| d.udid == udid));
    let has_ipsw = !app.firmware_state.ipsw_path.trim().is_empty();
    let has_work_dir = !app.firmware_state.work_dir.trim().is_empty();

    // Check firmware is enabled whenever the three inputs exist. It is
    // the part we can verify works, so it leads and is never gated.
    let can_check = has_device && has_ipsw && has_work_dir && !busy;
    let check_btn = egui::Button::new(RichText::new("Check firmware"))
        .fill(theme::PANEL)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .rounding(egui::Rounding::same(6.0));
    let check_response = ui.add_enabled(can_check, check_btn).on_hover_text(
        "Reads the IPSW manifest and the device's identifiers. Does not modify the device.",
    );
    if check_response.clicked() {
        app.firmware_state.checking = true;
        app.firmware_state.clear_report();
        spawn_preflight(app);
    }

    ui.add_space(8.0);

    // Restore / Erase. Gated on the capability (enabled for the
    // hardware-validated Erase path), on the selected behavior being the one
    // this build implements, and on the verdict belonging to exactly what is on
    // screen now. A report for another device, IPSW, behavior or work
    // directory must not enable this button.
    let can_restore = app.can(Capability::FirmwareRestoreIpsw);
    let inputs_current = app.firmware_state.report_inputs.as_ref()
        == Some(&CheckInputs::from_state(&app.firmware_state));
    let selected_behavior = app
        .firmware_state
        .behavior
        .unwrap_or(RestoreBehavior::Erase);
    let ready = restore_ready(
        can_restore,
        selected_behavior,
        has_device,
        inputs_current,
        app.firmware_state
            .report
            .as_ref()
            .is_some_and(|r| r.is_restoreable()),
        busy,
    );

    ui.horizontal_wrapped(|ui| {
        let behavior = selected_behavior;
        let destructive = behavior.is_destructive();

        let restore_label = if destructive {
            "Erase device"
        } else {
            "Restore device"
        };
        let btn = egui::Button::new(RichText::new(restore_label).color(if destructive {
            theme::ERROR
        } else {
            theme::FG
        }))
        .fill(theme::PANEL)
        .stroke(egui::Stroke::new(
            1.0_f32,
            if destructive {
                theme::ERROR
            } else {
                theme::BORDER
            },
        ))
        .rounding(egui::Rounding::same(6.0));

        let response = ui.add_enabled(ready, btn);
        let tooltip = if !can_restore {
            Capability::FirmwareRestoreIpsw.tooltip()
        } else if !behavior_selectable(behavior) {
            crate::firmware::restore::UPDATE_NOT_VALIDATED_MESSAGE
        } else if app.firmware_state.report.is_none() {
            "Run Check firmware first"
        } else if !inputs_current {
            "Run Check firmware again — the device, firmware, behavior or work directory changed"
        } else {
            match (
                behavior.is_destructive(),
                has_device,
                has_ipsw,
                has_work_dir,
            ) {
                (true, _, _, _) => "Wipes the device. You will be asked to type its name.",
                (false, false, _, _) => "Select a device",
                (false, true, false, _) => "Choose an IPSW",
                (false, true, true, false) => "Choose a work directory",
                (false, true, true, true) => "Only Erase is enabled in this build",
            }
        };
        if response.clicked() {
            open_confirm(app, behavior);
        }
        response.on_hover_text(tooltip);

        // Cancel. One cooperative cancel — see the module docs on why
        // there is no second, harder abort. The log line must not claim the
        // device will be rebooted: whether it is in recovery yet is something
        // only the restore task knows, so it says so itself once it is.
        let cancel_enabled = app.firmware_state.running;
        if ui
            .add_enabled(cancel_enabled, egui::Button::new(RichText::new("Cancel")))
            .on_hover_text("Stop at the next checkpoint")
            .clicked()
        {
            if let Some(session) = app.firmware_state.pending_session.take() {
                session.cancel();
                let _ = app.tx.send(AppMessage::FirmwareLogLine(
                    LogLevel::Accent,
                    "cancelling — the restore will stop at its next checkpoint".into(),
                ));
            }
        }
    });
}

fn device_label(app: &App, udid: &str) -> Option<String> {
    app.devices.iter().find(|d| d.udid == udid).map(|d| {
        let name = d
            .info
            .as_ref()
            .and_then(|i| i.device_name.clone())
            .unwrap_or_else(|| "(no name)".into());
        let model = d
            .info
            .as_ref()
            .and_then(|i| i.product_type.clone())
            .unwrap_or_default();
        let build = d
            .info
            .as_ref()
            .and_then(|i| i.build_version.clone())
            .unwrap_or_default();
        if model.is_empty() && build.is_empty() {
            format!("{name} — {}", short_udid_prefix(udid))
        } else {
            format!("{name} — {model} {build}")
        }
    })
}

// ── preflight report ─────────────────────────────────────────────

fn render_report(ui: &mut Ui, app: &mut App) {
    if app.firmware_state.checking {
        ui.label(RichText::new("Checking…").color(theme::FG_MUTED));
        return;
    }
    let Some(report) = app.firmware_state.report.clone() else {
        return;
    };

    let color = if report.is_restoreable() {
        theme::SUCCESS
    } else {
        theme::WARNING
    };
    theme::panel_frame()
        .inner_margin(egui::Margin::same(14.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(report.verdict()).color(color).strong());
            });
            ui.add_space(8.0);
            for check in &report.checks {
                let (mark, color) = if !check.passed {
                    (theme::MARK_FAIL, theme::ERROR)
                } else if check.advisory {
                    (theme::MARK_WARN, theme::WARNING)
                } else {
                    (theme::MARK_OK, theme::SUCCESS)
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(mark).color(color));
                    ui.label(RichText::new(&check.label).color(theme::FG));
                    ui.add(
                        egui::Label::new(RichText::new(&check.detail).color(theme::FG_MUTED))
                            .wrap(),
                    );
                });
            }
        });
}

// ── live log ─────────────────────────────────────────────────────

fn render_live_log(ui: &mut Ui, app: &mut App) {
    theme::panel_frame()
        .inner_margin(egui::Margin::same(16.0))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(CARD_MIN_HEIGHT);
                ui.label(
                    RichText::new("Activity")
                        .monospace()
                        .size(11.0)
                        .color(theme::FG_MUTED),
                );
                ui.add_space(8.0);
                let box_height = (CARD_MIN_HEIGHT - 42.0).max(120.0);
                egui::Frame::none()
                    .fill(theme::BG)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .rounding(egui::Rounding::same(6.0))
                    .inner_margin(egui::Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height(box_height);
                        if app.firmware_state.log.is_empty() {
                            ui.label(
                                RichText::new("Nothing yet. Check firmware to start.")
                                    .size(11.0)
                                    .color(theme::FG_DIM),
                            );
                        } else {
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, true])
                                .max_height(box_height)
                                .show(ui, |ui| {
                                    for (level, line) in &app.firmware_state.log {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(line)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(level.color()),
                                            )
                                            .wrap(),
                                        );
                                    }
                                });
                        }
                    });
            });
        });
}

// ── history ──────────────────────────────────────────────────────

fn render_history(ui: &mut Ui, app: &App) {
    if app.firmware_state.history.is_empty() {
        return;
    }
    ui.label(RichText::new("Recent").color(theme::FG_MUTED));
    ui.add_space(4.0);
    theme::panel_frame()
        .inner_margin(egui::Margin::same(14.0))
        .show(ui, |ui| {
            for record in &app.firmware_state.history {
                ui.horizontal_wrapped(|ui| {
                    let mark = if record.ok {
                        theme::MARK_OK
                    } else {
                        theme::MARK_FAIL
                    };
                    ui.label(RichText::new(mark).color(if record.ok {
                        theme::SUCCESS
                    } else {
                        theme::ERROR
                    }));
                    ui.label(RichText::new(&record.device_name).color(theme::FG));
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "— {} {}",
                                record.behavior,
                                Path::new(&record.ipsw)
                                    .file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_else(|| record.ipsw.clone())
                            ))
                            .monospace()
                            .size(11.0)
                            .color(theme::FG_MUTED),
                        )
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&record.outcome)
                                .size(11.0)
                                .color(theme::FG_MUTED),
                        )
                        .wrap(),
                    );
                });
            }
        });
}

// ── confirm ──────────────────────────────────────────────────────

/// Open the confirmation for the selected behavior.
///
/// Erase asks twice: once here, then for the device name typed in full.
/// The first click is a speed bump; the second is the one that matters,
/// because Erase orphans supervision and there is no undo.
fn open_confirm(app: &mut App, behavior: RestoreBehavior) {
    if !behavior_selectable(behavior) {
        return;
    }
    let Some(udid) = app.firmware_state.selected_device.clone() else {
        return;
    };
    let name = device_label(app, &udid).unwrap_or_else(|| udid.clone());
    // The typed confirmation must ask for the *plain* device name shown
    // everywhere else, not the composite "Name — iPad7,11 18.3.2" label.
    let plain_name = app
        .devices
        .iter()
        .find(|d| d.udid == udid)
        .and_then(|d| d.info.as_ref().and_then(|i| i.device_name.clone()))
        .unwrap_or_else(|| udid.clone());
    let request = if behavior.is_destructive() {
        ConfirmRequest::new(
            "Erase device?",
            format!(
                "This WIPES {name} and orphans its supervision. There is no undo.\n\n\
                 To continue, type exactly: {plain_name}"
            ),
        )
        .yes_label("Erase")
        .danger()
        .requires_typing(&plain_name)
    } else {
        ConfirmRequest::new(
            "Restore device?",
            format!(
                "Restore firmware to {name}. User data and supervision are preserved, \
                 and the device must stay connected for the whole operation."
            ),
        )
        .yes_label("Restore")
    };
    app.firmware_state.pending_udid = Some(udid);
    app.firmware_state.erase_typed.clear();
    app.firmware_state.confirm = Some(request);
}

fn render_confirm(ui: &mut Ui, app: &mut App) {
    let Some(request) = app.firmware_state.confirm.clone() else {
        return;
    };

    let typed_ok = request.typing_satisfied_by(&app.firmware_state.erase_typed);

    // Same modal treatment as the shared confirm dialog: backdrop, panel
    // frame, centered, Cancel left / primary action right, danger colour
    // for Erase. Previously this was a bare window with no backdrop and a
    // grey confirm button (and its title said "Confirm restore" for an
    // erase).
    theme::modal_backdrop(ui.ctx());
    egui::Window::new(&request.title)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .min_width(380.0)
        .frame(theme::panel_frame().inner_margin(egui::Margin::same(18.0)))
        .show(ui.ctx(), |ui| {
            ui.add(egui::Label::new(RichText::new(&request.body).color(theme::FG)).wrap());

            if let Some(expected) = &request.required_text {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(format!("Type {expected} to confirm"))
                        .size(11.0)
                        .color(theme::FG_MUTED),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut app.firmware_state.erase_typed)
                        .hint_text(theme::hint(expected))
                        .desired_width(f32::INFINITY)
                        .text_color(theme::FG),
                );
            }

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new(&request.no_label))
                            .fill(theme::PANEL_HOVER),
                    )
                    .clicked()
                {
                    app.firmware_state.confirm = None;
                    app.firmware_state.pending_udid = None;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let yes_color = if request.danger {
                        theme::ERROR
                    } else {
                        theme::ACCENT
                    };
                    let confirm_btn = egui::Button::new(RichText::new(&request.yes_label).color(
                        if request.danger {
                            eframe::egui::Color32::WHITE
                        } else {
                            theme::PANEL
                        },
                    ))
                    .fill(yes_color);
                    let confirm = ui
                        .add_enabled(typed_ok, confirm_btn)
                        .on_hover_text(if typed_ok {
                            "Proceed"
                        } else {
                            "Type the exact device name shown above to enable"
                        })
                        .clicked();
                    if confirm {
                        if let Some(udid) = app.firmware_state.pending_udid.take() {
                            spawn_restore(app, udid);
                        }
                        app.firmware_state.confirm = None;
                    }
                });
            });
        });
}

// ── background work ──────────────────────────────────────────────

/// Fetch the firmware catalog, then the build list for the selected
/// device.
///
/// Three steps, in order:
///
/// 1. `GET /devices` — the product-type list, with each one's board
///    ids.
/// 2. Read the selected device's board id and chip id from lockdown.
///    These are readable even when the device refuses the session
///    (a locked screen), which is the common case for a device that
///    has not been set up yet.
/// 3. Match those two numbers against the catalog's board table to get
///    the product type, then `GET /device/{identifier}` for its builds.
///
/// Step 2 is why the product type does not come from the device's
/// `DeviceInfo`: a device that refuses the session has no
/// `DeviceInfo` at all, and a screen that says "select a device to see
/// its compatible firmware" forever is useless on exactly the devices
/// an operator is most likely to be provisioning.
fn spawn_catalog_fetch(app: &mut App) {
    let selected = app.firmware_state.selected_device.clone();
    let idevice = app.idevice.clone();
    let tx = app.tx.clone();
    // A handle that wakes the UI when the fetch finishes. Without it
    // the result sits in the channel and the screen stays on
    // "Loading firmware catalog…" — see `App::repaint`.
    let repaint = app.repaints();
    app.firmware_state.catalog_loading = true;
    // Every fetch gets a new generation. A response (the global catalog or
    // the per-device list) from a superseded fetch must not touch the
    // screen — an older fetch's failure used to clear the newer one's
    // request and strand its response.
    app.firmware_state.catalog_generation += 1;
    let generation = app.firmware_state.catalog_generation;
    // Which device this fetch answers for. `catalog_loading` is only cleared
    // by a response carrying this UDID, so a late answer for a device the
    // operator moved off cannot end the spinner for the current one.
    app.firmware_state.catalog_request = selected.clone();

    app.spawn(async move {
        tracing::info!("catalog fetch: starting");
        let catalog = match download::fetch_catalog().await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("catalog fetch: failed: {e}");
                let _ = tx.send(AppMessage::FirmwareCatalogLoaded {
                    generation,
                    result: Err(e.to_string()),
                });
                repaint.wake();
                return;
            }
        };
        tracing::info!("catalog fetch: got {} product types", catalog.len());
        let _ = tx.send(AppMessage::FirmwareCatalogLoaded {
            generation,
            result: Ok(catalog.clone()),
        });
        repaint.wake();

        // Which device are we building a list for?
        let Some(udid) = selected else {
            return;
        };

        // Read the board ids. These come from lockdown, and they are
        // the one identifier a device gives us even when it refuses
        // the session.
        let board_ids = match read_board_ids(&idevice, &udid).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!("cannot read board ids for {udid}: {e}");
                let _ = tx.send(AppMessage::FirmwareDeviceBoardIds {
                    generation,
                    udid: udid.clone(),
                    board_ids: None,
                });
                // This request is over: clear the loading state, or the
                // screen says "Loading firmware catalog…" for ever.
                let _ = tx.send(AppMessage::FirmwareDeviceCatalogLoaded {
                    generation,
                    udid,
                    identifier: "board ids".into(),
                    result: Err(e),
                });
                repaint.wake();
                return;
            }
        };
        tracing::info!("{udid}: board {:#x} chip {:#x}", board_ids.0, board_ids.1);
        let _ = tx.send(AppMessage::FirmwareDeviceBoardIds {
            generation,
            udid: udid.clone(),
            board_ids: Some(board_ids),
        });
        repaint.wake();

        // Board ids -> product type.
        let product_type = match catalog.by_board(board_ids.0, board_ids.1) {
            Some(d) => d.identifier.clone(),
            None => {
                tracing::warn!(
                    "no product type matches board {:#x} / chip {:#x}",
                    board_ids.0,
                    board_ids.1
                );
                // Say so on screen. Returning silently left the header on
                // "looking up the product type…" with no build list and no
                // explanation — which reads as a hang, and never clears.
                let _ = tx.send(AppMessage::FirmwareDeviceCatalogLoaded {
                    generation,
                    udid: udid.clone(),
                    identifier: format!("board {:#x} / chip {:#x}", board_ids.0, board_ids.1),
                    result: Err(
                        "this device's board is not in the firmware catalog, so no build list \
                         can be built for it"
                            .into(),
                    ),
                });
                repaint.wake();
                return;
            }
        };
        tracing::info!("{udid} -> {product_type}");

        match download::fetch_device_catalog(&product_type).await {
            Ok(dev) => {
                let _ = tx.send(AppMessage::FirmwareDeviceCatalogLoaded {
                    generation,
                    udid,
                    identifier: product_type,
                    result: Ok(dev),
                });
            }
            Err(e) => {
                tracing::error!("device catalog fetch: failed: {e}");
                let _ = tx.send(AppMessage::FirmwareDeviceCatalogLoaded {
                    generation,
                    udid,
                    identifier: product_type,
                    result: Err(e.to_string()),
                });
            }
        }
        repaint.wake();
    });
}

/// Read a device's board id and chip id from lockdown.
///
/// Uses the same lockdown keys the restore path uses (`BoardId` and
/// `HardwarePlatform`), because those are the numbers a BuildManifest
/// matches on — and the numbers the catalog's board table carries.
///
/// The read goes through `Idevice::lockdown_values`, which tolerates a
/// device that refuses the session. A device on the setup screen says
/// no to `start_session` but still answers these two keys, and they
/// are enough to identify it.
///
/// The read runs on a blocking thread: `ProdIdevice::lockdown_values`
/// drives its own runtime with `block_on`, and calling `block_on` from
/// inside a tokio worker **panics**:
///
/// ```text
/// Cannot start a runtime from within a runtime. This happens because a
/// function (like `block_on`) attempted to block the current thread
/// while the thread is being used to drive asynchronous tasks.
/// ```
async fn read_board_ids(
    idevice: &Arc<dyn crate::device::Idevice>,
    udid: &str,
) -> Result<(u64, u64), String> {
    let idevice = idevice.clone();
    let udid_owned = udid.to_string();
    let values = tokio::task::spawn_blocking(move || {
        idevice.lockdown_values(&udid_owned, &["BoardId", "HardwarePlatform"])
    })
    .await
    .map_err(|e| format!("the lockdown task failed: {e}"))?
    .map_err(|e| e.to_string())?;

    let board_id = values
        .get("BoardId")
        .and_then(|v| v.as_unsigned_integer())
        .ok_or_else(|| "the device reported no BoardId".to_string())?;
    let chip_id = values
        .get("HardwarePlatform")
        .and_then(|v| v.as_string())
        .and_then(crate::firmware::preflight::parse_platform_chip_id)
        .ok_or_else(|| "the device reported no usable HardwarePlatform".to_string())?;
    Ok((board_id, chip_id))
}

/// Download one build into the firmware directory.
fn spawn_download(app: &mut App, build: FirmwareEntry) {
    let label = build.file_name();
    // Refuse a second download of the same build. The per-run partial name in
    // `download.rs` stops two runs corrupting each other's file; this stops the
    // second run existing at all, which is what the operator meant anyway. The
    // session map is checked as well as the rows: a row only appears when the
    // first progress message arrives, so two clicks in that window used to
    // start two fetches under one label.
    if is_downloading(&app.firmware_state.downloads, &label)
        || app.firmware_state.download_sessions.contains_key(&label)
    {
        app.firmware_state
            .log_line(LogLevel::Accent, format!("{label} is already downloading"));
        return;
    }

    let dir = PathBuf::from(app.firmware_state.firmware_dir.trim());

    // The image is 6–13 GB, so a full filesystem should be refused before the
    // fetch starts rather than at 99% — the same verdict the work-dir check
    // gives a restore, against this directory and this build. A directory that
    // does not exist yet (or a platform without the check) is left to the
    // download, which creates it and reports its own error.
    if build.filesize > 0 {
        if let Ok(free) = preflight::free_space_now(&dir) {
            if free < build.filesize {
                let message = format!(
                    "{} needs about {} but {} has {} free — choose another firmware directory",
                    label,
                    build.size_display(),
                    dir.display(),
                    humansize::format_size(free, humansize::DECIMAL),
                );
                app.firmware_state.log_line(LogLevel::Err, message.as_str());
                app.toast(crate::ui::toast::ToastKind::Error, message);
                return;
            }
        }
    }

    // What this download was started for. The completion handler uses it to
    // leave the firmware field alone if the operator has selected another
    // device in the meantime.
    let download_udid = app.firmware_state.selected_device.clone();
    let product_type = download_udid
        .as_deref()
        .and_then(|udid| product_type_of(app, udid));

    let tx = app.tx.clone();
    let progress_tx = tx.clone();
    // The download runs for minutes and reports progress as it goes.
    // Each progress message must wake the UI, or the progress bar
    // freezes at zero until something else happens to cause a frame.
    let repaint = app.repaints();
    // The row's Cancel button reaches the fetch through this handle. It is
    // registered before the task starts, so the button is live on the first
    // frame that draws the row.
    let session = download::DownloadSession::new();
    app.firmware_state
        .download_sessions
        .insert(label.clone(), session.clone());

    app.spawn(async move {
        let outcome = download::download_ipsw(&build, &dir, session, {
            // The closure needs its own handle; the outer one is used
            // for the final wake.
            let repaint = repaint.clone();
            move |progress| {
                let _ = progress_tx.send(AppMessage::FirmwareDownloadProgress(progress));
                repaint.wake();
            }
        })
        .await;
        repaint.wake();

        match outcome {
            Ok(path) => {
                let _ = tx.send(AppMessage::FirmwareDownloaded {
                    path: path.to_string_lossy().to_string(),
                    label,
                    udid: download_udid,
                    product_type,
                });
            }
            Err(e) => {
                let _ = tx.send(AppMessage::FirmwareDownloadFailed {
                    label,
                    error: e.to_string(),
                });
            }
        }
        repaint.wake();
    });
}

/// Native directory picker for the firmware dir.
fn spawn_firmware_dir_picker(app: &mut App) {
    let tx = app.tx.clone();
    // A native picker does not wake egui when it closes, so the chosen path
    // would land in the channel unseen.
    let repaint = app.repaints();
    app.spawn(async move {
        let picked = tokio::task::spawn_blocking(|| rfd::FileDialog::new().pick_folder()).await;
        if let Ok(Some(path)) = picked {
            let _ = tx.send(AppMessage::FirmwareDirChosen(
                path.to_string_lossy().to_string(),
            ));
            repaint.wake();
        }
    });
}

/// Run preflight on the runtime and post the result back.
fn spawn_preflight(app: &mut App) {
    let Some(udid) = app.firmware_state.selected_device.clone() else {
        app.firmware_state.checking = false;
        return;
    };
    // Snapshot every input the verdict is about. The response carries them, so
    // a result that arrives after the operator changed one of them is dropped
    // instead of being rendered under the new selection.
    let inputs = CheckInputs::from_state(&app.firmware_state);
    let ipsw = PathBuf::from(&inputs.ipsw_path);
    let work_dir = PathBuf::from(&inputs.work_dir);
    let behavior = inputs.behavior;
    let idevice = app.idevice.clone();
    let tx = app.tx.clone();
    // Preflight reads the IPSW manifest — seconds, maybe longer on a cold
    // disk — so the result has to wake the UI or "Checking…" stays on screen
    // until the operator happens to move the mouse.
    let repaint = app.repaints();

    app.spawn(async move {
        let outcome: Result<PreflightReport, String> = async {
            let lockdown = idevice.lockdown(&udid).map_err(|e| e.to_string())?;
            let device = preflight::DeviceProfile::read(&lockdown)
                .await
                .map_err(|e| e.to_string())?;
            let image = crate::firmware::ipsw::FirmwareImage::open(&ipsw)
                .await
                .map_err(|e| e.to_string())?;
            Ok(preflight::run(&image, Some(&device), behavior, &work_dir).await)
        }
        .await;
        // The identity the check read, so the handler can also refuse a report
        // whose board/chip no longer matches the selected device.
        let board_ids = outcome
            .as_ref()
            .ok()
            .and_then(|report| report.device.as_ref())
            .map(|device| (device.board_id, device.chip_id));
        let _ = tx.send(AppMessage::FirmwareChecked {
            inputs,
            board_ids,
            result: outcome,
        });
        repaint.wake();
    });
}

/// Start the restore.
fn spawn_restore(app: &mut App, udid: String) {
    let inputs = CheckInputs::from_state(&app.firmware_state);

    // The single choke point for the destructive path. The button that opened
    // the confirm dialog is gated too, but a modal can sit open while the
    // selection changes behind it, and the checks belong where the task starts.
    if !app.can(Capability::FirmwareRestoreIpsw) {
        app.firmware_state.log_line(
            LogLevel::Err,
            "restore is disabled in this build — nothing was sent to the device",
        );
        return;
    }
    let behavior = inputs.behavior;
    if let Err(message) = crate::firmware::restore::behavior_allowed(behavior) {
        app.firmware_state.log_line(LogLevel::Err, message);
        return;
    }
    if inputs.udid != udid || !app.devices.iter().any(|d| d.udid == udid) {
        app.firmware_state.log_line(
            LogLevel::Err,
            "the confirmed device is no longer the selected, connected one — nothing was sent to \
             the device",
        );
        return;
    }
    let report_matches = app
        .firmware_state
        .report_inputs
        .as_ref()
        .is_some_and(|checked| *checked == inputs)
        && app
            .firmware_state
            .report
            .as_ref()
            .is_some_and(|r| r.is_restoreable());
    if !report_matches {
        app.firmware_state.log_line(
            LogLevel::Err,
            "the preflight report does not match the current device, firmware, behavior or work \
             directory — run Check firmware again before restoring",
        );
        return;
    }

    let ipsw = PathBuf::from(&inputs.ipsw_path);
    let work_dir = PathBuf::from(&inputs.work_dir);
    let device_name = device_label(app, &udid).unwrap_or_else(|| udid.clone());
    let ipsw_display = ipsw.to_string_lossy().to_string();

    let session = crate::firmware::restore::RestoreSession::new();
    app.firmware_state.pending_session = Some(session.clone());
    app.firmware_state.running = true;
    app.firmware_state.log.clear();
    app.firmware_state.clear_report();

    let tx = app.tx.clone();
    let log_tx = tx.clone();
    // A restore runs for 10–40 minutes and its only visible output is the live
    // log. Every line has to wake the UI, or the log sits still until some
    // unrelated event causes a frame.
    let repaint = app.repaints();
    app.spawn(async move {
        let _ = log_tx.send(AppMessage::FirmwareLogLine(
            LogLevel::Accent,
            format!("{behavior} starting on {device_name}"),
        ));
        repaint.wake();
        let on_progress = {
            let tx = log_tx.clone();
            let repaint = repaint.clone();
            std::sync::Arc::new(move |line: crate::firmware::restore::ProgressLine| {
                let rendered = line.render();
                if !rendered.is_empty() {
                    let _ = tx.send(AppMessage::FirmwareProgress(rendered));
                    repaint.wake();
                }
            })
        };
        // The selected UDID is passed in, not just logged: the restore refuses
        // to drive any device that is not the one the operator named.
        let outcome = crate::firmware::restore::run(
            &ipsw,
            behavior,
            &work_dir,
            udid.as_str(),
            session,
            on_progress,
        )
        .await;
        let _ = tx.send(AppMessage::RestoreFinished {
            udid,
            device_name,
            ipsw: ipsw_display,
            behavior,
            outcome,
        });
        repaint.wake();
    });
}

/// Native file picker for the IPSW.
fn spawn_ipsw_picker(app: &mut App) {
    let tx = app.tx.clone();
    let repaint = app.repaints();
    app.spawn(async move {
        // `rfd`'s picker is a blocking native dialog, so it must not
        // run on the async worker. `spawn_blocking` keeps it off the
        // runtime's async threads while still letting us await it.
        let picked = tokio::task::spawn_blocking(|| {
            rfd::FileDialog::new()
                .add_filter("IPSW firmware", &["ipsw", "zip"])
                .pick_file()
        })
        .await;
        if let Ok(Some(path)) = picked {
            let _ = tx.send(AppMessage::FirmwarePathChosen(
                path.to_string_lossy().to_string(),
            ));
            // Closing a native dialog is not an egui event; without this the
            // chosen path is never drawn.
            repaint.wake();
        }
    });
}

/// Native directory picker for the work dir.
fn spawn_work_dir_picker(app: &mut App) {
    let tx = app.tx.clone();
    let repaint = app.repaints();
    app.spawn(async move {
        let picked = tokio::task::spawn_blocking(|| rfd::FileDialog::new().pick_folder()).await;
        if let Ok(Some(path)) = picked {
            let _ = tx.send(AppMessage::WorkDirChosen(
                path.to_string_lossy().to_string(),
            ));
            repaint.wake();
        }
    });
}

fn short_udid_prefix(udid: &str) -> String {
    udid.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_udid_is_shortened_for_display() {
        assert_eq!(short_udid_prefix("00008110-001234ABCD"), "00008110");
        assert_eq!(short_udid_prefix("short"), "short");
    }

    #[test]
    fn the_firmware_screen_defaults_to_the_validated_erase_behavior() {
        // With Erase the only enabled behavior, a fresh screen must not
        // default to the data-preserving path that cannot run.
        let inputs = CheckInputs::from_state(&FirmwareState::default());
        assert_eq!(inputs.behavior, RestoreBehavior::Erase);
    }

    #[test]
    fn only_erase_is_selectable_in_this_build() {
        assert!(behavior_selectable(RestoreBehavior::Erase));
        assert!(!behavior_selectable(RestoreBehavior::Update));
        let message = crate::firmware::restore::UPDATE_NOT_VALIDATED_MESSAGE;
        assert!(message.contains("preboard"), "{message}");
        assert!(message.contains("not implemented"), "{message}");
    }

    #[test]
    fn the_restore_button_is_ready_for_erase_but_not_update() {
        assert!(restore_ready(
            true,
            RestoreBehavior::Erase,
            true,
            true,
            true,
            false
        ));
        assert!(!restore_ready(
            true,
            RestoreBehavior::Update,
            true,
            true,
            true,
            false
        ));
        // The other gates still apply to Erase.
        assert!(!restore_ready(
            false,
            RestoreBehavior::Erase,
            true,
            true,
            true,
            false
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_restore_refuses_update_before_touching_a_device() {
        // `spawn_restore` is the last line before the task starts. An Update
        // request must be logged and stopped here, even though the capability
        // is enabled for Erase.
        let tmp = tempfile::tempdir().unwrap();
        let idevice = std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idevice);
        app.firmware_state.behavior = Some(RestoreBehavior::Update);

        spawn_restore(&mut app, "some-udid".to_string());

        assert!(app.firmware_state.pending_session.is_none());
        assert!(!app.firmware_state.running);
        assert!(
            app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("preboard")),
            "the refusal must say why: {:?}",
            app.firmware_state.log
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_restore_lets_erase_past_the_behavior_gate() {
        // Erase reaches the next guard (device/report matching), proving the
        // behavior restriction did not stop it.
        let tmp = tempfile::tempdir().unwrap();
        let idevice = std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idevice);
        app.firmware_state.behavior = Some(RestoreBehavior::Erase);

        spawn_restore(&mut app, "some-udid".to_string());

        assert!(app.firmware_state.pending_session.is_none());
        assert!(
            app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("no longer the selected")),
            "Erase must reach the device guard: {:?}",
            app.firmware_state.log
        );
        assert!(
            !app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("preboard")),
            "Erase must not be refused as Update: {:?}",
            app.firmware_state.log
        );
    }

    #[test]
    fn an_ipsw_path_displays_as_its_file_name() {
        // History lines show the file name, not a multi-gigabyte path
        // that would blow out the row width.
        let p = Path::new("/tmp/restore/iPhone15,2_18.5_22F76_Restore.ipsw");
        assert_eq!(
            p.file_name().map(|s| s.to_string_lossy().to_string()),
            Some("iPhone15,2_18.5_22F76_Restore.ipsw".to_string())
        );
    }

    /// The "already downloaded" answer is cached, and the cache is dropped
    /// when the events that can change it happen.
    ///
    /// The screen renders one row per build every frame, and each row used to
    /// `stat` its destination — 6000 syscalls a second for an answer that
    /// changes twice in a session. The test proves the caching by creating a
    /// file *after* the first answer: a cached `false` must survive that,
    /// which a live `stat` could not.
    #[test]
    fn the_on_disk_answer_is_cached_until_it_is_invalidated() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = FirmwareState {
            firmware_dir: tmp.path().to_string_lossy().to_string(),
            ..Default::default()
        };
        let entry = build();

        // Nothing on disk yet.
        assert!(!state.is_on_disk(&entry), "nothing has been written yet");
        assert_eq!(state.on_disk.len(), 1, "the answer must be memoised");

        // The file appears. The cached answer is still `false` — that is the
        // cache doing its job, and the line a live `stat` cannot pass.
        std::fs::write(download::destination_for(tmp.path(), &entry), b"ipsw").unwrap();
        assert!(
            !state.is_on_disk(&entry),
            "a live stat leaked through: the answer must come from the cache"
        );

        // A finished download invalidates, and now the truth is visible.
        state.invalidate_on_disk();
        assert!(
            state.is_on_disk(&entry),
            "after invalidation the file is seen"
        );

        // Pointing the field at another directory resets the cache too, so a
        // stale `true` cannot survive a directory change.
        let other = tempfile::tempdir().expect("tempdir");
        state.firmware_dir = other.path().to_string_lossy().to_string();
        assert!(
            !state.is_on_disk(&entry),
            "a directory change must not reuse the previous directory's answers"
        );
    }

    fn build() -> FirmwareEntry {
        FirmwareEntry {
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

    fn row(label: &str, active: bool) -> DownloadState {
        DownloadState {
            label: label.to_string(),
            done: 0,
            total: 0,
            active,
            error: None,
        }
    }

    #[test]
    fn a_download_is_only_in_flight_while_it_is_active() {
        let rows = [
            row("done.ipsw", false),
            row("running.ipsw", true),
            DownloadState {
                error: Some("digest mismatch".into()),
                ..row("failed.ipsw", false)
            },
        ];
        assert!(is_downloading(&rows, "running.ipsw"));
        assert!(!is_downloading(&rows, "done.ipsw"));
        assert!(
            !is_downloading(&rows, "failed.ipsw"),
            "a failed row is not in flight — a retry must be allowed"
        );
        assert!(!is_downloading(&rows, "other.ipsw"));
        assert!(!is_downloading(&[], "running.ipsw"));
    }

    #[test]
    fn a_board_the_catalog_does_not_know_is_a_dead_end_not_a_wait() {
        // Three states hide behind "no product type": not fetched, fetching,
        // and "the catalog has no entry for this board". The third has to be
        // reportable, or the screen says "looking up…" for ever.
        let catalog = Catalog {
            devices: vec![crate::firmware::catalog::CatalogDevice {
                name: "iPad 7 (WiFi)".into(),
                identifier: "iPad7,11".into(),
                boards: vec![crate::firmware::catalog::BoardInfo {
                    boardconfig: "J171AP".into(),
                    platform: "t8010".into(),
                    cpid: 0x8010,
                    bdid: 28,
                }],
                boardconfig: String::new(),
                platform: String::new(),
                cpid: 0,
                bdid: 0,
            }],
        };

        // The real device: resolved, so nothing to explain.
        assert!(!board_is_unknown(28, 0x8010, Some(&catalog), false));
        // A device newer than the catalog's data.
        assert!(board_is_unknown(0x99, 0x8010, Some(&catalog), false));
        // Still fetching, and never fetched at all: both are waits.
        assert!(!board_is_unknown(0x99, 0x8010, Some(&catalog), true));
        assert!(!board_is_unknown(0x99, 0x8010, None, false));
    }

    #[test]
    fn a_second_download_of_the_same_build_is_refused() {
        // The button is disabled while a build is in flight, but a keyboard
        // activation or a second window can still reach `spawn_download`. Two
        // runs of one build used to be able to rename a half-written file into
        // the verified path; the per-run `.part` name stops the corruption, and
        // this stops the second run existing at all.
        let tmp = tempfile::tempdir().unwrap();
        let idevice = std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idevice);
        app.firmware_state.firmware_dir = "/tmp/fw".into();

        let build = build();
        app.firmware_state
            .downloads
            .push(row(&build.file_name(), true));

        spawn_download(&mut app, build.clone());

        assert_eq!(app.firmware_state.downloads.len(), 1, "no second row");
        assert!(
            app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("already downloading")),
            "the refusal must be visible: {:?}",
            app.firmware_state.log
        );
    }

    #[test]
    fn a_download_is_refused_while_its_session_is_registered_without_a_row() {
        // The row only appears on the first progress message, so two clicks
        // before that (or a second window) used to start two fetches of one
        // build under one label. The session map is registered before the task
        // starts, and it is what the guard must also consult.
        let tmp = tempfile::tempdir().unwrap();
        let idevice = std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idevice);
        app.firmware_state.firmware_dir = tmp.path().to_string_lossy().to_string();

        let build = build();
        app.firmware_state
            .download_sessions
            .insert(build.file_name(), download::DownloadSession::new());

        spawn_download(&mut app, build.clone());

        assert!(
            app.firmware_state.downloads.is_empty(),
            "the second task must not start"
        );
        assert!(
            app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("already downloading")),
            "the refusal must be visible: {:?}",
            app.firmware_state.log
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_download_that_cannot_fit_is_refused_before_it_starts() {
        // Filling the disk at 99% is the failure the work-dir check prevents for
        // a restore; the same verdict applies before a 6–13 GB fetch.
        let tmp = tempfile::tempdir().unwrap();
        let idevice = std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idevice);
        app.firmware_state.firmware_dir = tmp.path().to_string_lossy().to_string();

        let mut build = build();
        build.filesize = u64::MAX; // larger than any test host's free space

        spawn_download(&mut app, build.clone());

        assert!(
            app.firmware_state.downloads.is_empty(),
            "no progress row may be created"
        );
        assert!(
            app.firmware_state.download_sessions.is_empty(),
            "no cancel handle may be registered when nothing started"
        );
        assert!(
            app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("free") && line.contains("needs about")),
            "the refusal must say what is missing: {:?}",
            app.firmware_state.log
        );
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    #[test]
    fn an_unknown_free_space_does_not_block_a_download_off_linux() {
        // With no probe on this platform `free_space_now` returns
        // `Unsupported`, and the documented
        // contract is that this advisory check is skipped: the download starts
        // and reports its own error if the disk really is full. The cancel
        // handle is registered only after the precheck, so its presence is the
        // positive assertion that the spawn was not blocked.
        let tmp = tempfile::tempdir().unwrap();
        let idevice = std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idevice);
        app.firmware_state.firmware_dir = tmp.path().to_string_lossy().to_string();

        // A plain-http entry is refused before any socket is opened, so the
        // spawned task fails fast instead of doing a DNS lookup.
        let mut build = build();
        build.filesize = u64::MAX; // would be refused if the check could answer
        build.url = "http://127.0.0.1:9/x.ipsw".into();

        spawn_download(&mut app, build.clone());

        assert!(
            app.firmware_state
                .download_sessions
                .contains_key(&build.file_name()),
            "an unknown free-space answer must not block the download"
        );
        assert!(
            !app.firmware_state
                .log
                .iter()
                .any(|(_, line)| line.contains("needs about")),
            "no space refusal may be logged when the platform cannot measure space: {:?}",
            app.firmware_state.log
        );
    }

    #[test]
    fn a_cancel_button_only_exists_while_the_task_does() {
        // The row offers Cancel only while a fetch is running, says
        // "Cancelling…" once asked, and offers nothing once the task has
        // reported — its handle is removed by the message handler at that
        // point, and a finished row must not grow a Cancel button from a stale
        // entry.
        let mut sessions: HashMap<String, download::DownloadSession> = HashMap::new();
        let running = row("running.ipsw", true);

        assert_eq!(
            cancel_action(&running, &sessions),
            CancelAction::None,
            "no handle means nothing to cancel"
        );

        let session = download::DownloadSession::new();
        sessions.insert(running.label.clone(), session.clone());
        assert_eq!(cancel_action(&running, &sessions), CancelAction::Offer);

        session.cancel();
        assert_eq!(
            cancel_action(&running, &sessions),
            CancelAction::AlreadyAsked,
            "a second click does nothing, so the button has to say so"
        );

        assert_eq!(
            cancel_action(&row("running.ipsw", false), &sessions),
            CancelAction::None,
            "a finished row has no task to stop, whatever the map holds"
        );
    }

    #[test]
    fn preflight_result_wakes_the_ui() {
        // U-P1-2 (audit t_4ea8cda6 #2): "Check firmware" stayed on
        // "Checking…" until the operator happened to move the mouse.
        //
        // `App::spawn` does not wake egui — the future runs on the tokio
        // runtime and leaves its message in the channel. The
        // `repaint.wake()` after `tx.send(..)` in `spawn_preflight` is
        // the only thing that turns that message into a frame, so this
        // test asserts the wake really lands on an `egui::Context`.
        //
        // No frame harness: the context is attached the way the first
        // frame would attach it, and nothing else in this test can
        // request a repaint (the org/device/profile polls spawned by
        // `App::for_testing` captured their `RepaintHandle` before the
        // context existed, so they are no-ops). The preflight is pointed
        // at a missing IPSW so it fails fast and posts its result.
        let tmp = tempfile::tempdir().unwrap();
        let idevice = std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idevice);

        let ctx = egui::Context::default();
        app.attach_context_for_test(&ctx);
        assert!(
            !ctx.has_requested_repaint(),
            "a context with no frames and no requests must start idle"
        );

        app.firmware_state.selected_device = Some("00008110-001234ABCD".into());
        app.firmware_state.ipsw_path = tmp
            .path()
            .join("no-such-image.ipsw")
            .to_string_lossy()
            .to_string();
        app.firmware_state.work_dir = tmp.path().to_string_lossy().to_string();
        app.firmware_state.checking = true;

        spawn_preflight(&mut app);

        // 1. The task has to post its result. `for_testing` also kicks
        //    off the org/device/profile polls, so match on the variant
        //    rather than taking the first message.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut posted = false;
        while std::time::Instant::now() < deadline {
            match app.rx_for_test().try_recv() {
                Ok(AppMessage::FirmwareChecked { .. }) => {
                    posted = true;
                    break;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
        assert!(posted, "the preflight task never posted a result");

        // 2. The wake follows the send by nanoseconds; wait briefly so a
        //    slow scheduling hiccup is not read as a missing wake.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !ctx.has_requested_repaint() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            ctx.has_requested_repaint(),
            "the preflight result must wake the UI — without the wake the \
             screen sits on \"Checking…\" until an unrelated event causes a frame"
        );
    }
}
