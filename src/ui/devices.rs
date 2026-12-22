//! Devices screen.
//!
//! Per `docs/ui/mockup.html` "Connected devices":
//!   * Toolbar: Refresh, status line, optional Filter
//!   * Table: State, Name, UDID, Model, iOS, Serial, Actions
//!   * Per-row action buttons gated by capability + pairing state
//!
//! Data flow: `App::refresh_devices` spawns a task that runs
//! [`crate::device::list::list_devices`] and posts the result as
//! `AppMessage::DeviceList`. The screen just renders `app.devices`.

use eframe::egui::{self, RichText, Ui};

use crate::app::{App, AppMessage};
use crate::capabilities::Capability;
use crate::device::list::DeviceSummary;
use crate::ui::confirm::{ConfirmRequest, ConfirmState};
use crate::ui::empty;
use crate::ui::theme;
use crate::ui::toast::ToastKind;

/// Per-screen state (modal, scratch). Held on [`App::devices_state`].
#[derive(Debug, Default)]
pub struct DevicesState {
    pub last_refresh_ago: String,
    pub info_panel: Option<InfoPanel>,
    pub afc_panel: Option<AfcPanel>,
    pub syslog_panel: Option<SyslogPanel>,
    pub confirm_restart: ConfirmState,
    pub confirm_recovery: ConfirmState,
    pub confirm_pair: ConfirmState,
    pub confirm_reset: ConfirmState,
    /// UDID stashed when Reset opened its confirm dialog.
    pub pending_reset_udid: Option<String>,
    /// UDID stashed when Restart opened its confirm dialog.
    pub pending_restart_udid: Option<String>,
    /// UDID stashed when recovery confirmed its dialog.
    pub pending_recovery_udid: Option<String>,
    /// UDID that the Pair confirm dialog was opened for. Set when the
    /// Pair action is clicked, consumed when the user confirms. None
    /// when no pair is in flight.
    pub pending_pair_udid: Option<String>,
    /// UDIDs with a Pair/Reset/Restart/Recovery task in flight; a second
    /// confirmation cannot spawn a duplicate action or enable the buttons.
    pub in_flight_udids: std::collections::HashSet<String>,
    /// New in Phase 5: device list filter text.
    pub filter: String,
    /// Why the last usbmuxd poll failed, if it did.
    ///
    /// Rendered in the empty state in place of the generic "no devices"
    /// copy: "usbmuxd is not reachable" and "no device is plugged in" ask
    /// the operator for different things, and the UI only ever showed the
    /// second one.
    pub last_poll_error: Option<String>,
}

impl DevicesState {
    /// Mark an action as started for `udid`. Returns false when one is
    /// already in flight, gating duplicate confirmations.
    pub fn begin_action(&mut self, udid: &str) -> bool {
        self.in_flight_udids.insert(udid.to_string())
    }

    pub fn action_finished(&mut self, udid: &str) {
        self.in_flight_udids.remove(udid);
    }

    pub fn is_busy(&self, udid: &str) -> bool {
        self.in_flight_udids.contains(udid)
    }
}

/// Right-side info panel showing the parsed [`crate::device::info::DeviceInfo`]
/// for a selected device.
#[derive(Debug, Clone)]
pub struct InfoPanel {
    pub udid: String,
    pub rows: Vec<(&'static str, String)>,
}

/// AFC browser side-panel state.
#[derive(Debug, Clone)]
pub struct AfcPanel {
    pub udid: String,
    pub path: String,
    pub entries: Vec<String>,
}

/// Syslog streaming side-panel state.
#[derive(Debug, Clone)]
pub struct SyslogPanel {
    pub udid: String,
    pub lines: Vec<String>,
}

pub fn show(ui: &mut Ui, app: &mut App) {
    // Header.
    ui.vertical(|ui| {
        ui.label(
            RichText::new("Workbench")
                .monospace()
                .size(11.0)
                .color(theme::FG_MUTED),
        );
        ui.add_space(2.0);
        ui.heading("Connected devices");
        ui.label(
            RichText::new(
                "Devices seen over usbmuxd. Pair before you can supervise or push a profile.",
            )
            .color(theme::FG_MUTED),
        );
        ui.add_space(12.0);

        // Toolbar.
        let refresh_clicked = ui
            .horizontal(|ui| {
                let resp = ui
                    .add(
                        egui::Button::new(RichText::new("↻ Refresh"))
                            .fill(theme::PANEL)
                            .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                            .rounding(egui::Rounding::same(6.0)),
                    )
                    .on_hover_text("Re-poll usbmuxd for connected devices");
                resp.clicked()
            })
            .inner;
        if refresh_clicked {
            app.refresh_devices();
        }
        // Re-render status line as a sibling horizontal. We use a
        // wrapped horizontal so the status line and the filter box
        // stack vertically on narrow viewports instead of colliding.
        ui.horizontal_wrapped(|ui| {
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "{} connected · last polled {}",
                        app.devices.len(),
                        app.devices_state.last_refresh_ago
                    ))
                    .monospace()
                    .size(12.0)
                    .color(theme::FG_MUTED),
                )
                .wrap(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut app.devices_state.filter)
                        .hint_text(theme::hint("Filter…"))
                        .desired_width(180.0)
                        .text_color(theme::FG),
                );
            });
        });
        ui.add_space(8.0);
    });

    // Confirm dialogs are drawn before the empty-state return: a dialog that
    // vanished when the last device was unplugged used to leave its state
    // (including typed confirmation text) alive, to reappear later over a
    // different device list. The backdrop lives in a higher layer than the
    // panel content, so this still covers the table.
    render_confirms(ui, app);

    // Empty state. If the last poll failed, the reason is the whole story —
    // "usbmuxd is not reachable" and "nothing is plugged in" call for
    // different actions, so say which one it is.
    if app.devices.is_empty() {
        if let Some(err) = app.devices_state.last_poll_error.clone() {
            ui.add_space(8.0);
            egui::Frame::none()
                .fill(theme::PANEL)
                .stroke(egui::Stroke::new(1.0_f32, theme::WARNING))
                .rounding(egui::Rounding::same(8.0))
                .inner_margin(egui::Margin::same(12.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Could not reach usbmuxd")
                            .strong()
                            .color(theme::WARNING),
                    );
                    ui.add(
                        egui::Label::new(RichText::new(err).size(12.0).color(theme::FG_MUTED))
                            .wrap(),
                    );
                });
            ui.add_space(8.0);
        }
        let _ = empty::card(ui, empty::EmptyKind::Devices, None);
        return;
    }

    // Table card (scrolls vertically on small viewports).
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            theme::panel_frame()
                .inner_margin(egui::Margin::same(0.0))
                .show(ui, |ui| {
                    render_table(ui, app);
                });
        });

    // Side panels.
    if let Some(panel) = app.devices_state.info_panel.clone() {
        render_info_side(ui, app, panel);
    }
    if let Some(panel) = app.devices_state.afc_panel.clone() {
        render_afc_side(ui, app, panel);
    }
    if let Some(panel) = app.devices_state.syslog_panel.clone() {
        render_syslog_side(ui, app, panel);
    }
}

/// Outcome of the dialogs' buttons, applied after `show_confirm` has run.
///
/// Kept in one place and called before the empty-state early return so a
/// dialog can always be answered or closed. Every dialog must consume
/// `No` as well as `Yes`: `show_confirm` sets the outcome but deliberately
/// leaves the request open for the owner to decide, so a caller that only
/// matches `Yes` leaves the modal up for ever.
fn render_confirms(ui: &mut Ui, app: &mut App) {
    // A dialog whose target is no longer connected has nothing to act on.
    // Close it (and drop the pending target) instead of letting it return
    // over a later device list.
    if app.devices_state.confirm_reset.is_open()
        && app
            .devices_state
            .pending_reset_udid
            .as_deref()
            .is_some_and(|udid| !device_present(app, udid))
    {
        app.devices_state.pending_reset_udid = None;
        app.devices_state.confirm_reset.close();
    }
    if app.devices_state.confirm_pair.is_open()
        && app
            .devices_state
            .pending_pair_udid
            .as_deref()
            .is_some_and(|udid| !device_present(app, udid))
    {
        app.devices_state.pending_pair_udid = None;
        app.devices_state.confirm_pair.close();
    }

    if app.devices_state.confirm_recovery.is_open()
        && app
            .devices_state
            .pending_recovery_udid
            .as_deref()
            .is_some_and(|udid| !device_present(app, udid))
    {
        app.devices_state.pending_recovery_udid = None;
        app.devices_state.confirm_recovery.close();
    }

    if app.devices_state.confirm_recovery.is_open() {
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.devices_state.confirm_recovery);
        match app.devices_state.confirm_recovery.outcome {
            crate::ui::confirm::ConfirmOutcome::Yes => {
                app.devices_state.confirm_recovery.close();
                if let Some(udid) = app.devices_state.pending_recovery_udid.take() {
                    spawn_recovery(app, udid);
                }
            }
            crate::ui::confirm::ConfirmOutcome::No => {
                app.devices_state.pending_recovery_udid = None;
                app.devices_state.confirm_recovery.close();
            }
            _ => {}
        }
    }
    if app.devices_state.confirm_restart.is_open() {
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.devices_state.confirm_restart);
        match app.devices_state.confirm_restart.outcome {
            crate::ui::confirm::ConfirmOutcome::Yes => {
                app.devices_state.confirm_restart.close();
                if let Some(udid) = app.devices_state.pending_restart_udid.take() {
                    spawn_restart(app, udid);
                }
            }
            crate::ui::confirm::ConfirmOutcome::No => {
                app.devices_state.pending_restart_udid = None;
                app.devices_state.confirm_restart.close();
            }
            _ => {}
        }
    }
    if app.devices_state.confirm_reset.is_open() {
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.devices_state.confirm_reset);
        match app.devices_state.confirm_reset.outcome {
            crate::ui::confirm::ConfirmOutcome::Yes => {
                app.devices_state.confirm_reset.close();
                if let Some(udid) = app.devices_state.pending_reset_udid.take() {
                    spawn_reset(app, udid);
                }
            }
            crate::ui::confirm::ConfirmOutcome::No => {
                app.devices_state.pending_reset_udid = None;
                app.devices_state.confirm_reset.close();
            }
            _ => {}
        }
    }
    if app.devices_state.confirm_pair.is_open() {
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.devices_state.confirm_pair);
        match app.devices_state.confirm_pair.outcome {
            crate::ui::confirm::ConfirmOutcome::Yes => {
                app.devices_state.confirm_pair.close();
                // Take the UDID that the Pair action stashed when it opened
                // the dialog. If None (defensive), drop the result — don't
                // pair against an unknown target.
                if let Some(udid) = app.devices_state.pending_pair_udid.take() {
                    if !app.devices_state.begin_action(&udid) {
                        return;
                    }
                    app.toast(ToastKind::Info, format!("pairing {} …", short_udid(&udid)));
                    let tx = app.tx.clone();
                    app.spawn(async move {
                        // Native lockdown handshake: the device shows
                        // "Trust This Computer?" and we wait for the
                        // answer. No helper process involved.
                        let result = match crate::device::pairing::pair_device(&udid).await {
                            Ok(()) => Ok(()),
                            Err(e) => Err(e.to_string()),
                        };
                        let _ = tx.send(AppMessage::PairResult { udid, result });
                    });
                } else {
                    app.toast(ToastKind::Warning, "pair: no UDID selected");
                }
            }
            // Cancel must dismiss the dialog. Without this arm the request
            // stayed open (and the backdrop stayed up) after No, leaving
            // "Cancel" as a button that did nothing and pairing the only way
            // out.
            crate::ui::confirm::ConfirmOutcome::No => {
                app.devices_state.pending_pair_udid = None;
                app.devices_state.confirm_pair.close();
            }
            _ => {}
        }
    }
}

fn device_present(app: &App, udid: &str) -> bool {
    app.devices.iter().any(|d| d.udid == udid)
}

/// Owned snapshot of one row — pre-computed so the table's row
/// closures don't have to borrow `app.devices` (the action callbacks
/// inside need `&mut app`).
#[derive(Debug, Clone)]
struct DeviceRow {
    udid: String,
    state: String,
    device_name: String,
    product_type: String,
    product_version: String,
    serial_number: String,
    #[cfg(test)]
    paired: bool,
    recovery: bool,
    // Cached capability checks so the closures don't touch `app`.
    can_pair: bool,
    can_info: bool,
    can_afc: bool,
    can_syslog: bool,
    can_restart: bool,
    can_enter_recovery: bool,
    can_reset: bool,
}

impl DeviceRow {
    fn from(app: &App, d: &DeviceSummary) -> Self {
        let info = d.info.clone();
        let paired = d.state == "paired";
        let recovery = d.state == "recovery";
        let busy = app.devices_state.is_busy(&d.udid);
        Self {
            udid: d.udid.clone(),
            state: d.state.clone(),
            device_name: info
                .as_ref()
                .and_then(|i| i.device_name.clone())
                .unwrap_or_else(|| "—".into()),
            product_type: info
                .as_ref()
                .and_then(|i| i.product_type.clone())
                .unwrap_or_else(|| "—".into()),
            product_version: info
                .as_ref()
                .and_then(|i| i.product_version.clone())
                .unwrap_or_else(|| "—".into()),
            serial_number: info
                .as_ref()
                .and_then(|i| i.serial_number.clone())
                .unwrap_or_else(|| "—".into()),
            #[cfg(test)]
            paired,
            recovery,
            can_pair: !paired && !recovery && !busy && app.can(Capability::PairDevice),
            can_info: app.can(Capability::DeviceInfo),
            can_afc: paired && app.can(Capability::AfcBrowse),
            can_syslog: paired && app.can(Capability::SyslogTail),
            can_restart: paired && !busy && app.can(Capability::RestartDevice),
            can_enter_recovery: paired && !recovery && !busy && app.can(Capability::EnterRecovery),
            can_reset: paired && !recovery && !busy && app.can(Capability::DeviceReset),
        }
    }
}

fn render_table(ui: &mut Ui, app: &mut App) {
    use egui_extras::{Column, TableBuilder};

    let filter = app.devices_state.filter.to_lowercase();
    let rows: Vec<DeviceRow> = app
        .devices
        .iter()
        .filter(|d| {
            filter.is_empty()
                || d.udid.to_lowercase().contains(&filter)
                || d.info
                    .as_ref()
                    .and_then(|i| i.device_name.as_ref())
                    .map(|n| n.to_lowercase().contains(&filter))
                    .unwrap_or(false)
        })
        .map(|d| DeviceRow::from(app, d))
        .collect();

    let text_height = egui::TextStyle::Body.resolve(ui.style()).size + 6.0;
    let row_height = text_height * 2.0 + 10.0;
    TableBuilder::new(ui)
        .striped(true)
        .resizable(false)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::initial(86.0).at_least(80.0).at_most(96.0)) // state
        .column(Column::remainder().at_least(240.0)) // device
        .column(Column::initial(120.0).at_least(110.0).at_most(150.0)) // model + iOS
        .column(Column::initial(92.0).at_least(88.0).at_most(104.0)) // actions
        .header(text_height + 8.0, |mut header| {
            header.col(|ui| super::table_header_label(ui, "STATE"));
            header.col(|ui| super::table_header_label(ui, "DEVICE"));
            header.col(|ui| super::table_header_label(ui, "MODEL / IOS"));
            header.col(|ui| super::table_header_label(ui, "ACTIONS"));
        })
        .body(|body| {
            let n = rows.len();
            body.rows(row_height, n, |mut row| {
                let idx = row.index();
                let d = &rows[idx];
                let d_state = d.state.clone();
                let d_udid = d.udid.clone();
                let d_device_name = d.device_name.clone();
                let d_product_type = d.product_type.clone();
                let d_product_version = d.product_version.clone();
                let d_serial_number = d.serial_number.clone();
                let _recovery_state = d.recovery;
                let can_pair = d.can_pair;
                let can_info = d.can_info;
                let can_afc = d.can_afc;
                let can_syslog = d.can_syslog;
                let can_restart = d.can_restart;
                let can_enter_recovery = d.can_enter_recovery;
                let can_reset = d.can_reset;

                row.col(|ui| {
                    let color = theme::device_state_color(&d_state);
                    theme::status_pill(ui, &d_state, color);
                });
                row.col(|ui| {
                    ui.vertical(|ui| {
                        ui.label(&d_device_name);
                        ui.label(
                            RichText::new(format!(
                                "{} · {}",
                                short_udid(&d_udid),
                                d_serial_number
                            ))
                            .monospace()
                            .size(10.5)
                            .color(theme::FG_MUTED),
                        );
                    });
                });
                row.col(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(d_product_type).monospace());
                        ui.label(
                            RichText::new(format!("iOS {d_product_version}"))
                                .monospace()
                                .size(10.5)
                                .color(theme::FG_MUTED),
                        );
                    });
                });
                row.col(|ui| {
                    ui.menu_button("Actions", |ui| {
                        ui.set_min_width(190.0);
                        // The row index tells us which snapshot row this
                        // is, but we need the original `DeviceSummary`
                        // for info_rows(). Pre-snapshot a tiny closure
                        // that calls into `app` using the device's UDID.
                        let udid_for_info = d_udid.clone();
                        let udid_for_pair = d_udid.clone();
                        let udid_for_reset = d_udid.clone();

                        // Reset (erase all content and settings; no IPSW).
                        if can_reset {
                            render_danger_action(
                                ui,
                                "Reset",
                                true,
                                Some(
                                    "Erase all content and settings. Keeps the installed iOS \
                                     version — this is not a reflash.",
                                ),
                                || {
                                    let udid = udid_for_reset.clone();
                                    app.devices_state.pending_reset_udid = Some(udid.clone());
                                    app.devices_state.confirm_reset.open(
                                        ConfirmRequest::new(
                                            "Reset device?",
                                            format!(
                                                "Erase all content and settings on {} ({})?\n\n\
                                                 The installed iOS version is kept; no firmware is \
                                                 flashed. The device returns to Setup Assistant.",
                                                d_device_name,
                                                short_udid(&udid)
                                            ),
                                        )
                                        .yes_label("Erase device")
                                        .requires_typing("ERASE")
                                        .danger(),
                                    );
                                },
                            );
                        }

                        // Restart
                        if can_restart {
                            let udid_for_restart = d_udid.clone();
                            render_action(
                                ui,
                                "Restart",
                                true,
                                Some("Reboots the device into the home screen"),
                                || {
                                    let udid = udid_for_restart.clone();
                                    app.devices_state.pending_restart_udid = Some(udid.clone());
                                    app.devices_state.confirm_restart.open(
                                        ConfirmRequest::new(
                                            "Restart device?",
                                            format!(
                                                "Send restart to {} ({udid})?",
                                                short_udid(&udid)
                                            ),
                                        )
                                        .yes_label("Restart"),
                                    );
                                },
                            );
                        }
                        // Syslog
                        if can_syslog {
                            let udid_for_syslog = d_udid.clone();
                            render_action(
                                ui,
                                "Syslog",
                                true,
                                Some("Stream device syslog"),
                                || {
                                    let udid = udid_for_syslog.clone();
                                    app.devices_state.syslog_panel = Some(SyslogPanel {
                                        udid: udid.clone(),
                                        lines: Vec::new(),
                                    });
                                    spawn_syslog(app, udid);
                                },
                            );
                        }
                        // AFC
                        if can_afc {
                            let udid_for_afc = d_udid.clone();
                            render_action(
                                ui,
                                "AFC",
                                true,
                                Some("Browse the AFC filesystem"),
                                || {
                                    let udid = udid_for_afc.clone();
                                    app.devices_state.afc_panel = Some(AfcPanel {
                                        udid: udid.clone(),
                                        path: "/".into(),
                                        entries: Vec::new(),
                                    });
                                    spawn_afc(app, udid, "/".into());
                                },
                            );
                        }
                        // Info
                        render_action(
                            ui,
                            "Info",
                            can_info,
                            Some("Reads every lockdown key into the side panel"),
                            || {
                                let udid = udid_for_info.clone();
                                // Look up the matching DeviceSummary to
                                // pull the parsed info. We have to use
                                // a clone here because we can't hold a
                                // borrow on app.devices.
                                let info = app
                                    .devices
                                    .iter()
                                    .find(|x| x.udid == udid)
                                    .and_then(|x| x.info.clone());
                                let rows = match info {
                                    Some(i) => info_rows(&i),
                                    None => vec![("udid", udid.clone())],
                                };
                                app.devices_state.info_panel = Some(InfoPanel { udid, rows });
                            },
                        );
                        // Pair
                        if can_pair {
                            render_action(
                                ui,
                                "Pair",
                                true,
                                Some("Pair this device with the host"),
                                || {
                                    let udid = udid_for_pair.clone();
                                    // Stash the UDID so the Yes-handler knows
                                    // which device to run the trust handshake
                                    // against.
                                    app.devices_state.pending_pair_udid = Some(udid.clone());
                                    app.devices_state.confirm_pair.open(
                                        ConfirmRequest::new(
                                            "Pair device?",
                                            format!(
                                                "Pair device {} now? Tap Trust on the device when prompted.",
                                                short_udid(&udid)
                                            ),
                                        )
                                        .yes_label("Pair"),
                                    );
                                },
                            );
                        }
                        // Enter recovery (a reboot; confirm-gated like Restart)
                        if can_enter_recovery {
                            let udid_for_recovery = d_udid.clone();
                            render_action(
                                ui,
                                "Recovery",
                                true,
                                Some("Reboots the device into recovery mode"),
                                || {
                                    let udid = udid_for_recovery.clone();
                                    app.devices_state.pending_recovery_udid = Some(udid.clone());
                                    app.devices_state.confirm_recovery.open(
                                        ConfirmRequest::new(
                                            "Enter recovery?",
                                            format!(
                                                "Send {} into recovery mode ({udid})? The device \
                                                 will reboot; nothing is flashed.",
                                                short_udid(&udid)
                                            ),
                                        )
                                        .yes_label("Enter recovery"),
                                    );
                                },
                            );
                        }
                    });
                });
            });
        });
}

fn render_danger_action(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    hover: Option<&str>,
    on_click: impl FnMut(),
) -> bool {
    render_action_colored(ui, label, enabled, theme::ERROR, hover, on_click)
}

fn spawn_reset(app: &mut App, udid: String) {
    if !app.devices_state.begin_action(&udid) {
        return;
    }
    let idev = app.idevice.clone();
    let tx = app.tx.clone();
    app.toast(
        ToastKind::Warning,
        format!("resetting {} — erase in progress", short_udid(&udid)),
    );
    app.spawn(async move {
        let task_udid = udid.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                let lk = idev.lockdown(&task_udid).map_err(|e| e.to_string())?;
                let svc = lk
                    .start_service(crate::device::mobile_config::SERVICE_NAME)
                    .await
                    .map_err(|e| e.to_string())?;
                svc.erase_device(true, true)
                    .await
                    .map_err(|e| e.to_string())
            })
        })
        .await;
        let (kind, text) = match res {
            Ok(Ok(())) => (
                ToastKind::Info,
                "reset requested — the device will reboot to Setup Assistant; iOS was not reflashed"
                    .into(),
            ),
            Ok(Err(e)) => (ToastKind::Error, format!("reset failed: {e}")),
            Err(e) => (ToastKind::Error, format!("reset task failed: {e}")),
        };
        let _ = tx.send(AppMessage::DeviceActionResult { udid, kind, text });
    });
    app.refresh_devices();
}

/// Tail the device's syslog relay into the open side panel. Each line
/// arrives as [`AppMessage::SyslogLine`]; EOF (the device dropping the
/// relay) ends the task silently, and a send failure means the panel
/// was closed, so the tail stops instead of spinning.
fn spawn_syslog(app: &mut App, udid: String) {
    let idev = app.idevice.clone();
    let tx = app.tx.clone();
    let line_tx = tx.clone();
    app.spawn(async move {
        let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                let lk = idev.lockdown(&udid).map_err(|e| e.to_string())?;
                loop {
                    match lk.syslog_next_line().await {
                        Ok(Some(line)) => {
                            if line_tx
                                .send(AppMessage::SyslogLine {
                                    udid: udid.clone(),
                                    line,
                                })
                                .is_err()
                            {
                                return Ok(());
                            }
                        }
                        Ok(None) => return Ok(()),
                        Err(e) => return Err(e.to_string()),
                    }
                }
            })
        })
        .await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = tx.send(AppMessage::ToastResult(
                    ToastKind::Error,
                    format!("syslog tail failed: {e}"),
                ));
            }
            Err(e) => {
                let _ = tx.send(AppMessage::ToastResult(
                    ToastKind::Error,
                    format!("syslog task failed: {e}"),
                ));
            }
        }
    });
}

/// List one AFC directory level into the open side panel. The task
/// formats each entry for display (`"name  size"`); the panel itself
/// is read-only.
fn spawn_afc(app: &mut App, udid: String, path: String) {
    let idev = app.idevice.clone();
    let tx = app.tx.clone();
    let task_udid = udid.clone();
    let task_path = path.clone();
    app.spawn(async move {
        let res = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                let lk = idev.lockdown(&task_udid).map_err(|e| e.to_string())?;
                let entries = lk.afc_list(&task_path).await.map_err(|e| e.to_string())?;
                Ok(entries
                    .iter()
                    .filter(|e| e.name != "." && e.name != "..")
                    .map(|e| match e.size {
                        Some(size) => format!("{}  ({size} bytes)", e.name),
                        None => e.name.clone(),
                    })
                    .collect())
            })
        })
        .await;
        let _ = tx.send(AppMessage::AfcListed {
            udid,
            path,
            result: match res {
                Ok(r) => r,
                Err(e) => Err(format!("AFC task failed: {e}")),
            },
        });
    });
}

/// Send the lockdown `EnterRecovery` request — the GUI twin of
/// `device recovery --yes`. The device acks, then reboots into
/// recovery and drops the session; only a device-side rejection
/// reports an error toast.
fn spawn_recovery(app: &mut App, udid: String) {
    if !app.devices_state.begin_action(&udid) {
        return;
    }
    let idev = app.idevice.clone();
    let tx = app.tx.clone();
    app.toast(
        ToastKind::Warning,
        format!("sending {} into recovery …", short_udid(&udid)),
    );
    app.spawn(async move {
        let task_udid = udid.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                let lk = idev.lockdown(&task_udid).map_err(|e| e.to_string())?;
                lk.enter_recovery().await.map_err(|e| e.to_string())
            })
        })
        .await;
        let (kind, text) = match res {
            Ok(Ok(())) => (
                ToastKind::Info,
                "entering recovery — the device will reboot to the recovery screen".into(),
            ),
            Ok(Err(e)) => (ToastKind::Error, format!("recovery failed: {e}")),
            Err(e) => (ToastKind::Error, format!("recovery task failed: {e}")),
        };
        let _ = tx.send(AppMessage::DeviceActionResult { udid, kind, text });
    });
    app.refresh_devices();
}

/// Send the MCInstall `RestartDevice` request — the GUI twin of
/// `device restart --yes`. A disconnect after the request lands is
/// the device going down (success); only a device-side rejection
/// reports an error toast.
fn spawn_restart(app: &mut App, udid: String) {
    if !app.devices_state.begin_action(&udid) {
        return;
    }
    let idev = app.idevice.clone();
    let tx = app.tx.clone();
    app.toast(
        ToastKind::Warning,
        format!("restarting {} …", short_udid(&udid)),
    );
    app.spawn(async move {
        let task_udid = udid.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                let lk = idev.lockdown(&task_udid).map_err(|e| e.to_string())?;
                let svc = lk
                    .start_service(crate::device::mobile_config::SERVICE_NAME)
                    .await
                    .map_err(|e| e.to_string())?;
                svc.restart_device().await.map_err(|e| e.to_string())
            })
        })
        .await;
        let (kind, text) = match res {
            Ok(Ok(())) => (
                ToastKind::Info,
                "restart requested — the device is rebooting".into(),
            ),
            Ok(Err(e)) => (ToastKind::Error, format!("restart failed: {e}")),
            Err(e) => (ToastKind::Error, format!("restart task failed: {e}")),
        };
        let _ = tx.send(AppMessage::DeviceActionResult { udid, kind, text });
    });
    app.refresh_devices();
}

/// Render a small "link" button. If `enabled` is false, the button is
/// rendered greyed and clicking does nothing.
fn render_action(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    hover: Option<&str>,
    on_click: impl FnMut(),
) -> bool {
    render_action_colored(ui, label, enabled, theme::ACCENT, hover, on_click)
}

/// The shared body of [`render_action`] and [`render_danger_action`]: the
/// only difference between them is the colour an enabled button takes.
fn render_action_colored(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    accent: egui::Color32,
    hover: Option<&str>,
    mut on_click: impl FnMut(),
) -> bool {
    let btn = egui::Button::new(RichText::new(label).color(if enabled {
        accent
    } else {
        theme::NEUTRAL
    }))
    .frame(false);
    let mut resp = ui.add_enabled(enabled, btn);
    if let Some(tip) = hover {
        resp = resp.on_hover_text(tip);
    }
    if enabled && resp.clicked() {
        on_click();
        ui.close_menu();
        true
    } else {
        false
    }
}

fn info_rows(i: &crate::device::info::DeviceInfo) -> Vec<(&'static str, String)> {
    vec![
        (
            "DeviceName",
            i.device_name.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "ProductType",
            i.product_type.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "ProductVersion",
            i.product_version.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "BuildVersion",
            i.build_version.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "SerialNumber",
            i.serial_number.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "ModelNumber",
            i.model_number.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "HardwareModel",
            i.hardware_model.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "DeviceClass",
            i.device_class.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "ActivationState",
            i.activation_state.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "IsSupervised",
            i.is_supervised
                .map(|b| b.to_string())
                .unwrap_or_else(|| "—".into()),
        ),
        (
            "OrganizationName",
            i.organization_name.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "OrganizationMagic",
            i.organization_magic.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "WiFiMACAddress",
            i.wifi_mac_address.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "BrickState",
            i.brick_state
                .map(|b| b.to_string())
                .unwrap_or_else(|| "—".into()),
        ),
        ("UniqueDeviceID", i.udid.clone()),
    ]
}

fn render_info_side(ui: &mut Ui, app: &mut App, panel: InfoPanel) {
    egui::Window::new(format!("Info — {}", short_udid(&panel.udid)))
        .collapsible(true)
        .resizable(true)
        .default_size(egui::vec2(420.0, 380.0))
        .show(ui.ctx(), |ui| {
            egui::Grid::new("info-grid")
                .num_columns(2)
                .spacing([16.0, 6.0])
                .min_col_width(140.0)
                .max_col_width((ui.available_width() - 150.0).max(160.0))
                .show(ui, |ui| {
                    for (k, v) in &panel.rows {
                        ui.label(
                            RichText::new(*k)
                                .monospace()
                                .size(11.0)
                                .color(theme::FG_MUTED),
                        );
                        ui.add(egui::Label::new(RichText::new(v).monospace()).wrap());
                        ui.end_row();
                    }
                });
            ui.add_space(8.0);
            if ui.button("Close").clicked() {
                app.devices_state.info_panel = None;
            }
        });
}

fn render_afc_side(ui: &mut Ui, app: &mut App, panel: AfcPanel) {
    egui::Window::new(format!("AFC — {}", short_udid(&panel.udid)))
        .collapsible(true)
        .resizable(true)
        .default_size(egui::vec2(420.0, 320.0))
        .show(ui.ctx(), |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("path").monospace().color(theme::FG_MUTED));
                ui.add(egui::Label::new(RichText::new(&panel.path).monospace()).wrap());
            });
            ui.add_space(6.0);
            egui::Frame::none()
                .fill(theme::BG)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .rounding(egui::Rounding::same(6.0))
                .inner_margin(egui::Margin::same(8.0))
                .show(ui, |ui| {
                    for line in &panel.entries {
                        ui.add(
                            egui::Label::new(RichText::new(line).monospace().color(theme::FG))
                                .wrap(),
                        );
                    }
                });
            ui.add_space(8.0);
            if ui.button("Close").clicked() {
                app.devices_state.afc_panel = None;
            }
        });
}

fn render_syslog_side(ui: &mut Ui, app: &mut App, panel: SyslogPanel) {
    egui::Window::new(format!("Syslog — {}", short_udid(&panel.udid)))
        .collapsible(true)
        .resizable(true)
        .default_size(egui::vec2(560.0, 320.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::none()
                .fill(theme::BG)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .rounding(egui::Rounding::same(6.0))
                .inner_margin(egui::Margin::same(8.0))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for line in &panel.lines {
                                ui.label(
                                    RichText::new(line).monospace().size(11.5).color(theme::FG),
                                );
                            }
                        });
                });
            ui.add_space(8.0);
            if ui.button("Close").clicked() {
                app.devices_state.syslog_panel = None;
            }
        });
}

/// Truncate a UDID to the mockup's `00008110-001234…ABCD` form.
pub fn short_udid(udid: &str) -> String {
    let chars: Vec<char> = udid.chars().collect();
    if chars.len() <= 20 {
        return udid.to_string();
    }
    let head: String = chars[..14].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_udid_truncates_long() {
        let s = "00008110-001234AABBCCDDEEFF998877665544ABCD";
        let r = short_udid(s);
        assert!(r.contains("…"));
        assert!(r.len() < s.len());
    }

    #[test]
    fn short_udid_passthrough_short() {
        assert_eq!(short_udid("abc"), "abc");
    }

    #[test]
    fn device_state_color_mapping() {
        use crate::ui::theme::{ERROR, NEUTRAL, SUCCESS, WARNING};
        assert_eq!(theme::device_state_color("paired"), SUCCESS);
        assert_eq!(theme::device_state_color("unpaired"), WARNING);
        assert_eq!(theme::device_state_color("recovery"), ERROR);
        assert_eq!(theme::device_state_color("???"), NEUTRAL);
    }

    /// The audit's P1, asserted on the real row state the table renders from:
    /// a paired, healthy device used to be offered Syslog / AFC /
    /// Exit-recovery because the capability table said `available`, while the
    /// handlers behind them only fabricated output. Info, Pair, and Restart
    /// stay available — the gate must be on the stubs, not on the screen.
    /// Restart is offered now that `restart_device` sends a real
    /// MCInstall `RestartDevice` request (protocol-tested).
    #[test]
    fn a_paired_device_is_not_offered_the_stub_actions() {
        let tmp = tempfile::tempdir().unwrap();
        let idev: std::sync::Arc<dyn crate::device::Idevice> =
            std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idev);
        let udid = "00008110-001234AABBCCDDEEFF998877665544ABCD";
        let summary = DeviceSummary {
            udid: udid.into(),
            info: Some(crate::device::info::DeviceInfo::partial(udid)),
            state: "paired".into(),
        };

        let row = DeviceRow::from(&app, &summary);
        assert!(row.paired, "precondition: the device is paired");
        assert!(row.can_info, "Info is implemented and must stay offered");
        assert!(
            row.can_afc,
            "AFC lists read-only over com.apple.afc (codec-tested, bench-served)"
        );
        assert!(
            row.can_syslog,
            "the syslog relay is wired (syslog_next_line) and tails live"
        );
        assert!(
            row.can_restart,
            "Restart sends a real MCInstall RestartDevice request now (protocol-tested)"
        );
        assert!(
            row.can_enter_recovery,
            "EnterRecovery sends a real lockdown request now (bench wire-tested)"
        );
        assert!(
            row.can_reset,
            "Reset must be offered for a paired normal device; the lockdown IsSupervised key \
             is absent on modern iOS, so it cannot gate the action"
        );

        // While an action for this UDID is in flight, its actions are disabled.
        assert!(app.devices_state.begin_action(udid));
        let row = DeviceRow::from(&app, &summary);
        assert!(!row.can_restart);
        assert!(!row.can_enter_recovery);
        assert!(!row.can_reset);
        let unpaired = DeviceSummary {
            udid: udid.into(),
            info: None,
            state: "unpaired".into(),
        };
        assert!(!DeviceRow::from(&app, &unpaired).can_pair);
        app.devices_state.action_finished(udid);
        assert!(DeviceRow::from(&app, &summary).can_restart);

        // Same device in recovery: entering recovery again (and a
        // reset) are not offered — you cannot send a recovery-mode
        // device "into" recovery.
        let recovery = DeviceSummary {
            udid: udid.into(),
            info: None,
            state: "recovery".into(),
        };
        let row = DeviceRow::from(&app, &recovery);
        assert!(row.recovery, "precondition: recovery row");
        assert!(!row.can_enter_recovery);
        assert!(!row.can_reset, "Reset is not a recovery-mode action");
    }
}
