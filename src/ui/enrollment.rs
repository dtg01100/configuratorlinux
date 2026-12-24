//! Enrollment screen — the 5-step supervised-enrollment stepper.
//!
//! Per `docs/ui/mockup.html` "Supervised enrollment":
//!   * 5-step stepper: Pair → Push → Wi-Fi → Verify → MDM enroll
//!   * Org + Device selectors
//!   * Run button (gated by capability + selections)
//!   * Live log pane (fed by `enrollment::RunHooks` step events)
//!   * Recent enrollments table (last 20 results)
//!
//! Wires directly to `crate::enrollment::run_with_hooks` via a background
//! task. The hooks stream each step boundary into the log and let Abort stop
//! the orchestrator at the next checkpoint — it is not a UI-only flag.

use eframe::egui::{self, RichText, Ui};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::app::{App, AppMessage, LogLevel};
use crate::capabilities::Capability;
use crate::enrollment::{EnrollmentResult, StepStatus, StepUpdate};
use crate::ui::confirm::{ConfirmRequest, ConfirmState};
use crate::ui::empty;
use crate::ui::theme;

/// Number of steps the stepper renders.
pub const STEP_COUNT: usize = 5;

/// Per-screen state.
#[derive(Debug, Default)]
pub struct EnrollmentState {
    pub selected_org: Option<Uuid>,
    pub selected_device: Option<String>, // UDID
    pub timeout_secs: u64,
    pub running: bool,
    /// Live log, stamped when the line is pushed. Rendering used to stamp
    /// every line with `Local::now()`, so the whole pane jumped each frame.
    pub log: Vec<(chrono::DateTime<chrono::Utc>, LogLevel, String)>,
    pub history: Vec<EnrollmentResult>,
    /// Supervision is irreversible without an erase: the Run button
    /// opens this confirmation before any device call is made.
    pub confirm_run: ConfirmState,
    /// Status of each step of the active run, from `EnrollmentStep` events.
    pub live_steps: [Option<StepStatus>; STEP_COUNT],
    /// Step whose work is in progress (the last `started` event).
    pub live_active: Option<usize>,
    /// Cancel flag of the active run. Abort sets it; the orchestrator polls
    /// it between steps.
    pub cancel: Option<Arc<AtomicBool>>,
    /// The operator asked to stop; the run is between checkpoints.
    pub abort_requested: bool,
    /// Identity of the run whose messages are accepted. A late result from a
    /// superseded run is ignored instead of resetting a newer run's state.
    pub active_run: Option<u64>,
    pub next_run_id: u64,
}

impl EnrollmentState {
    /// Append one line to the live log, stamped now and capped.
    pub fn log_line(&mut self, level: LogLevel, line: impl Into<String>) {
        self.log.push((chrono::Utc::now(), level, line.into()));
        if self.log.len() > 500 {
            let drop = self.log.len() - 500;
            self.log.drain(0..drop);
        }
    }

    /// The status the stepper should show for `idx` this frame.
    fn step_render(&self, idx: usize, last: Option<StepStatus>) -> StepRender {
        if self.running {
            return match self.live_steps[idx] {
                Some(status) => StepRender::from_status(status),
                None if self.live_active == Some(idx) => StepRender::Active,
                None => StepRender::Pending,
            };
        }
        last.map(StepRender::from_status)
            .unwrap_or(StepRender::Pending)
    }
}

pub fn show(ui: &mut Ui, app: &mut App) {
    // Header (stays fixed at the top).
    ui.vertical(|ui| {
        ui.label(
            RichText::new("Run")
                .monospace()
                .size(11.0)
                .color(theme::FG_MUTED),
        );
        ui.add_space(2.0);
        ui.heading("Supervised enrollment");
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Pair → push supervision cert → install Wi-Fi → push .mobileconfig → verify supervised state. Per device.",
                )
                .color(theme::FG_MUTED),
            )
            .wrap(),
        );
        ui.add_space(12.0);
    });

    // Selection requirements.
    let can_run = can_run(app);

    // Stepper (kept fixed — it's part of the persistent header band).
    render_stepper(ui, app);
    ui.add_space(14.0);

    // Scrolling content area: empty state, selectors+log grid, history.
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if app.orgs.is_empty() || app.devices.is_empty() {
                empty::card(ui, empty::EmptyKind::Enrollment, None);
                ui.add_space(16.0);
            }

            // Grid: selectors + log. Both columns get exactly half the
            // available width so a long selected org name or UDID cannot
            // stretch the enrollment card past the viewport.
            let column_gap = 14.0;
            let column_width = ((ui.available_width() - column_gap) / 2.0).max(220.0);
            egui::Grid::new("enroll-grid")
                .num_columns(2)
                .spacing([column_gap, 0.0])
                .min_col_width(column_width)
                .max_col_width(column_width)
                .show(ui, |ui| {
                    render_targets(ui, app, can_run);
                    render_live_log(ui, app);
                    ui.end_row();
                });
            ui.add_space(16.0);

            // History.
            render_history(ui, app);
        });

    if app.enrollment_state.confirm_run.is_open() {
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.enrollment_state.confirm_run);
        if app.enrollment_state.confirm_run.take_outcome()
            == crate::ui::confirm::ConfirmOutcome::Yes
        {
            start_enrollment(app);
        }
    }
}

/// The selected org and device must still exist in the current lists;
/// a deleted org or unplugged device used to leave Run enabled and the
/// confirm dialog naming "(unknown org)".
fn selected_targets_exist(app: &App) -> bool {
    let org_ok = app
        .enrollment_state
        .selected_org
        .is_some_and(|id| app.orgs.iter().any(|o| o.id == id));
    let device_ok = app
        .enrollment_state
        .selected_device
        .as_ref()
        .is_some_and(|udid| app.devices.iter().any(|d| &d.udid == udid));
    org_ok && device_ok
}

fn can_run(app: &App) -> bool {
    !app.enrollment_state.running
        && selected_targets_exist(app)
        && app.can(Capability::Supervise)
        && app.can(Capability::EnrollMdm)
}

fn render_stepper(ui: &mut Ui, app: &App) {
    let last = app.enrollment_state.history.first();
    let last_statuses = [
        last.map(|r| r.pair),
        last.map(|r| r.push),
        last.map(|r| r.wifi),
        last.map(|r| r.verify),
        last.map(|r| r.mdm_enroll),
    ];
    // While a run is in flight the stepper follows the orchestrator's own
    // step events; when idle it shows the last completed run's statuses.
    let steps: [(&str, &str, StepRender); STEP_COUNT] = [
        (
            "step 1",
            "Pair",
            app.enrollment_state.step_render(0, last_statuses[0]),
        ),
        (
            "step 2",
            "Push cert + supervision",
            app.enrollment_state.step_render(1, last_statuses[1]),
        ),
        (
            "step 3",
            "Wi-Fi",
            app.enrollment_state.step_render(2, last_statuses[2]),
        ),
        (
            "step 4",
            "Verify supervised",
            app.enrollment_state.step_render(3, last_statuses[3]),
        ),
        (
            "step 5",
            "MDM enroll",
            app.enrollment_state.step_render(4, last_statuses[4]),
        ),
    ];
    let active_idx = app.enrollment_state.live_active;

    theme::panel_frame()
        .inner_margin(egui::Margin::same(16.0))
        .show(ui, |ui| {
            // Fill the full width like the other cards; without setting a
            // min width the frame hugged the five step cards and left a
            // large empty strip to the right.
            let panel_w = ui.available_width();
            ui.set_min_width(panel_w);
            // When there is room, stretch the cards to share the row
            // evenly (the mockup's flex:1 segments) instead of bunching
            // them on the left. Below ~96px per card, fall back to the
            // wrapping natural-width layout so narrow windows stay usable.
            let arrow_gap = ui.spacing().item_spacing.x * 8.0 + 40.0;
            let flex_w = (panel_w - arrow_gap) / steps.len() as f32;
            let arrow = |ui: &mut Ui| {
                ui.label(RichText::new("→").color(theme::FG_DIM).monospace());
            };
            if flex_w >= 96.0 {
                ui.horizontal(|ui| {
                    for (i, (num, name, st)) in steps.iter().enumerate() {
                        render_step(ui, num, name, *st, active_idx == Some(i), flex_w);
                        if i + 1 < steps.len() {
                            arrow(ui);
                        }
                    }
                });
            } else {
                ui.allocate_ui_with_layout(
                    egui::Vec2::new(panel_w, ui.spacing().interact_size.y * 4.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for (i, (num, name, st)) in steps.iter().enumerate() {
                                render_step(ui, num, name, *st, active_idx == Some(i), 0.0);
                                if i + 1 < steps.len() {
                                    ui.add_space(8.0);
                                    arrow(ui);
                                    ui.add_space(8.0);
                                }
                            }
                        });
                    },
                );
            }
        });
}

#[derive(Debug, Clone, Copy)]
enum StepRender {
    Pending,
    Active,
    DoneOk,
    DoneWarning,
    DoneFailed,
    DoneSkipped,
}

impl StepRender {
    fn from_status(status: StepStatus) -> Self {
        match status {
            StepStatus::Ok => StepRender::DoneOk,
            StepStatus::Warning => StepRender::DoneWarning,
            StepStatus::Failed => StepRender::DoneFailed,
            StepStatus::Skipped => StepRender::DoneSkipped,
        }
    }
}

fn render_step(
    ui: &mut Ui,
    num: &str,
    name: &str,
    state: StepRender,
    active: bool,
    min_width: f32,
) {
    let (label, color) = match state {
        StepRender::Pending => ("pending".to_string(), theme::FG_MUTED),
        StepRender::Active => ("ready to run".to_string(), theme::ACCENT),
        StepRender::DoneOk => (format!("{} done", theme::MARK_OK), theme::SUCCESS),
        StepRender::DoneWarning => (format!("{} warn", theme::MARK_WARN), theme::WARNING),
        StepRender::DoneFailed => (format!("{} failed", theme::MARK_FAIL), theme::ERROR),
        StepRender::DoneSkipped => ("— skipped".to_string(), theme::FG_DIM),
    };
    let frame_color = if active { theme::ACCENT } else { theme::BORDER };
    let bg = if active {
        theme::PANEL_HOVER
    } else {
        theme::BG
    };
    egui::Frame::none()
        .fill(bg)
        .stroke(egui::Stroke::new(1.0_f32, frame_color))
        .rounding(egui::Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(12.0, 8.0))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                if min_width > 0.0 {
                    // Subtract the frame's 12px side margins and border so
                    // the outer card lands on the requested width.
                    ui.set_min_width((min_width - 26.0).max(60.0));
                }
                ui.label(
                    RichText::new((*num).to_string())
                        .monospace()
                        .size(10.0)
                        .color(theme::FG_DIM),
                );
                ui.label(RichText::new((*name).to_string()).strong().color(theme::FG));
                ui.label(RichText::new(label).monospace().size(11.0).color(color));
            });
        });
}

/// Minimum content height for the Targets / Live log cards so the pair
/// stays visually balanced before any log lines exist (previously the
/// Live log card was only as wide/tall as its one-line empty message and
/// then jumped in size once a run started).
const CARD_MIN_HEIGHT: f32 = 200.0;

fn render_targets(ui: &mut Ui, app: &mut App, can_run: bool) {
    theme::panel_frame()
        .inner_margin(egui::Margin::same(16.0))
        .show(ui, |ui| {
            // Grid cells inherit a horizontal layout. Stack the card's
            // contents explicitly, or every label and control sits in one
            // ever-widening row.
            ui.vertical(|ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(CARD_MIN_HEIGHT);
                ui.label(
                    RichText::new("Targets")
                        .monospace()
                        .size(11.0)
                        .color(theme::FG_MUTED),
                );
                ui.add_space(8.0);

                // Org selector. Label above the combo and a fixed-width combo:
                // the selected org name + UUID used to widen the whole card.
                ui.label(RichText::new("Org").color(theme::FG_MUTED));
                let (selected_org_label, selected_org_full) = app
                    .enrollment_state
                    .selected_org
                    .and_then(|id| app.orgs.iter().find(|o| o.id == id))
                    .map(|o| {
                        (
                            org_option_label(&o.name, o.id),
                            format!("{} ({})", o.name, o.id.hyphenated()),
                        )
                    })
                    .unwrap_or_else(|| ("(none)".into(), "(none)".into()));
                egui::ComboBox::from_id_salt("org-combo")
                    .width(ui.available_width())
                    .selected_text(selected_org_label)
                    .show_ui(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if ui
                            .selectable_label(app.enrollment_state.selected_org.is_none(), "(none)")
                            .clicked()
                        {
                            app.enrollment_state.selected_org = None;
                        }
                        for o in &app.orgs {
                            let sel = app.enrollment_state.selected_org == Some(o.id);
                            let text = org_option_label(&o.name, o.id);
                            let full = format!("{} ({})", o.name, o.id.hyphenated());
                            if ui.selectable_label(sel, text).on_hover_text(full).clicked() {
                                app.enrollment_state.selected_org = Some(o.id);
                            }
                        }
                    })
                    .response
                    .on_hover_text(selected_org_full);
                ui.add_space(6.0);

                // Device selector, same fixed-width shape.
                ui.label(RichText::new("Device").color(theme::FG_MUTED));
                let (selected_device_label, selected_device_full) = app
                    .enrollment_state
                    .selected_device
                    .as_ref()
                    .and_then(|udid| {
                        app.devices.iter().find(|d| &d.udid == udid).map(|d| {
                            let name = d
                                .info
                                .as_ref()
                                .and_then(|i| i.device_name.clone())
                                .unwrap_or_else(|| "(no name)".into());
                            (
                                device_option_label(&name, &d.udid),
                                format!("{name} — {}", d.udid),
                            )
                        })
                    })
                    .unwrap_or_else(|| ("(none)".into(), "(none)".into()));
                egui::ComboBox::from_id_salt("device-combo")
                    .width(ui.available_width())
                    .selected_text(selected_device_label)
                    .show_ui(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if ui
                            .selectable_label(
                                app.enrollment_state.selected_device.is_none(),
                                "(none)",
                            )
                            .clicked()
                        {
                            app.enrollment_state.selected_device = None;
                        }
                        for d in &app.devices {
                            let name = d
                                .info
                                .as_ref()
                                .and_then(|i| i.device_name.clone())
                                .unwrap_or_else(|| "(no name)".into());
                            let text = device_option_label(&name, &d.udid);
                            let full = format!("{name} — {}", d.udid);
                            if ui
                                .selectable_label(
                                    app.enrollment_state.selected_device.as_ref() == Some(&d.udid),
                                    text,
                                )
                                .on_hover_text(full)
                                .clicked()
                            {
                                app.enrollment_state.selected_device = Some(d.udid.clone());
                            }
                        }
                    })
                    .response
                    .on_hover_text(selected_device_full);
                ui.add_space(10.0);

                // Timeout.
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Verify timeout").color(theme::FG_MUTED));
                    ui.add(
                        egui::DragValue::new(&mut app.enrollment_state.timeout_secs)
                            .range(5..=300)
                            .suffix("s"),
                    );
                });
                ui.add_space(12.0);

                ui.horizontal(|ui| {
                    let run_btn = egui::Button::new(
                        RichText::new(if app.enrollment_state.running {
                            "… running"
                        } else {
                            "▶ Run enrollment"
                        })
                        .color(if can_run {
                            theme::BG
                        } else {
                            theme::FG_DIM
                        }),
                    )
                    .fill(if can_run {
                        theme::ACCENT
                    } else {
                        theme::PANEL_HOVER
                    })
                    .rounding(egui::Rounding::same(6.0));
                    let run_resp = ui.add_enabled(can_run, run_btn).on_hover_text(
                        if app.enrollment_state.running {
                            "enrollment in progress"
                        } else if app.enrollment_state.selected_org.is_none() {
                            "pick an org first"
                        } else if app.enrollment_state.selected_device.is_none() {
                            "connect and pick a device first"
                        } else if !app
                            .enrollment_state
                            .selected_org
                            .is_some_and(|id| app.orgs.iter().any(|o| o.id == id))
                        {
                            "the selected org no longer exists"
                        } else if !app
                            .enrollment_state
                            .selected_device
                            .as_ref()
                            .is_some_and(|udid| app.devices.iter().any(|d| &d.udid == udid))
                        {
                            "the selected device is no longer connected"
                        } else if !app.can(Capability::Supervise) {
                            "supervision capability disabled"
                        } else if !app.can(Capability::EnrollMdm) {
                            "MDM enroll capability disabled"
                        } else {
                            "Drive the device through the 5-step orchestrator"
                        },
                    );
                    if run_resp.clicked() {
                        let org_name = app
                            .orgs
                            .iter()
                            .find(|o| Some(o.id) == app.enrollment_state.selected_org)
                            .map(|o| o.name.clone())
                            .unwrap_or_else(|| "(unknown org)".into());
                        let device_name = app
                            .devices
                            .iter()
                            .find(|d| {
                                Some(&d.udid) == app.enrollment_state.selected_device.as_ref()
                            })
                            .and_then(|d| d.info.as_ref().and_then(|i| i.device_name.clone()))
                            .unwrap_or_else(|| "(unknown device)".into());
                        app.enrollment_state.confirm_run.open(
                            ConfirmRequest::new(
                                "Run supervised enrollment?",
                                format!(
                                    "Org: {org_name}\nDevice: {device_name}\n\n\
                                 This supervises the device and installs an MDM profile. \
                                 It cannot be undone without erasing the device."
                                ),
                            )
                            .yes_label("Run enrollment")
                            .danger(),
                        );
                    }
                    let abort_label = if app.enrollment_state.abort_requested {
                        "Stopping…"
                    } else if app.enrollment_state.running {
                        "Abort"
                    } else {
                        "Aborted"
                    };
                    let abort_btn =
                        egui::Button::new(RichText::new(abort_label).color(theme::FG_MUTED))
                            .fill(theme::PANEL)
                            .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                            .rounding(egui::Rounding::same(6.0));
                    let abort = ui
                        .add_enabled(
                            app.enrollment_state.running && !app.enrollment_state.abort_requested,
                            abort_btn,
                        )
                        .on_hover_text(
                            "Stop at the next checkpoint. The step in progress is not \
                             interrupted, and the device is not left mid-protocol.",
                        );
                    if abort.clicked() {
                        // Set the flag the orchestrator polls. Do NOT flip
                        // `running` here: the run is still going until it
                        // reports, and a UI that says "aborted" while the
                        // device is still being enrolled is a lie.
                        if let Some(cancel) = app.enrollment_state.cancel.as_ref() {
                            cancel.store(true, Ordering::Relaxed);
                        }
                        app.enrollment_state.abort_requested = true;
                        app.enrollment_state.log_line(
                            LogLevel::Accent,
                            "stop requested — halting at the next checkpoint",
                        );
                    }
                });
            });
        });
}

fn render_live_log(ui: &mut Ui, app: &mut App) {
    theme::panel_frame()
        .inner_margin(egui::Margin::same(16.0))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(CARD_MIN_HEIGHT);
                ui.label(
                    RichText::new("Live log")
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
                        egui::ScrollArea::vertical()
                            .max_height(box_height)
                            .auto_shrink([false, true])
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if app.enrollment_state.log.is_empty() {
                                    ui.label(
                                        RichText::new("(no log yet)")
                                            .italics()
                                            .color(theme::FG_DIM),
                                    );
                                }
                                for (stamp, level, line) in &app.enrollment_state.log {
                                    ui.horizontal(|ui| {
                                        // The line's own timestamp, taken when
                                        // it was pushed. Stamping the render
                                        // clock made every line jump each frame.
                                        let ts = stamp
                                            .with_timezone(&chrono::Local)
                                            .format("%H:%M:%S%.3f");
                                        ui.label(
                                            RichText::new(ts.to_string())
                                                .monospace()
                                                .size(11.0)
                                                .color(theme::FG_DIM),
                                        );
                                        ui.label(
                                            RichText::new(line)
                                                .monospace()
                                                .size(11.5)
                                                .color(level.color()),
                                        );
                                    });
                                }
                                if app.enrollment_state.running {
                                    ui.add_space(2.0);
                                    let status = if app.enrollment_state.abort_requested {
                                        "stopping at the next checkpoint…"
                                    } else {
                                        "…"
                                    };
                                    ui.label(
                                        RichText::new(status).monospace().color(theme::FG_MUTED),
                                    );
                                }
                            });
                    });
            });
        });
}

/// One rendered "Recent enrollments" row. Snapshot so the table does not
/// borrow `app.orgs`/`history` while the row closures run.
struct HistoryRow {
    finished_at: chrono::DateTime<chrono::Utc>,
    org_name: String,
    device_name: String,
    ok: bool,
    cancelled: bool,
    udid: String,
}

fn render_history(ui: &mut Ui, app: &App) {
    ui.label(
        RichText::new("Recent enrollments")
            .monospace()
            .size(11.0)
            .color(theme::FG_MUTED),
    );
    ui.add_space(6.0);
    theme::panel_frame().show(ui, |ui| {
        use egui_extras::{Column, TableBuilder};
        let text_height = egui::TextStyle::Body.resolve(ui.style()).size + 6.0;
        if app.enrollment_state.history.is_empty() {
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new("No enrollments yet.")
                        .italics()
                        .color(theme::FG_DIM),
                );
                ui.add_space(20.0);
            });
            return;
        }
        TableBuilder::new(ui)
            .striped(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::auto().at_least(150.0).at_most(170.0).clip(true))
            .column(Column::auto().at_least(140.0).at_most(200.0).clip(true))
            .column(Column::auto().at_least(160.0).at_most(220.0).clip(true))
            .column(Column::auto().at_least(110.0).at_most(130.0).clip(true))
            .column(Column::remainder().at_least(160.0).clip(true))
            .header(text_height, |mut h| {
                h.col(|ui| {
                    ui.strong("When");
                });
                h.col(|ui| {
                    ui.strong("Org");
                });
                h.col(|ui| {
                    ui.strong("Device");
                });
                h.col(|ui| {
                    ui.strong("Result");
                });
                h.col(|ui| {
                    ui.strong("UDID");
                });
            })
            .body(|body| {
                let n = app.enrollment_state.history.len();
                // Pre-resolve org names so we don't hold a borrow
                // on `app.orgs` while the row closure runs.
                let orgs = app.orgs.clone();
                let rows: Vec<HistoryRow> = app
                    .enrollment_state
                    .history
                    .iter()
                    .map(|r| {
                        let org_name = orgs
                            .iter()
                            .find(|o| o.id.hyphenated().to_string() == r.org_id)
                            .map(|o| o.name.clone())
                            .unwrap_or_else(|| r.org_id.clone());
                        HistoryRow {
                            // The run's real completion time. Every row
                            // used to be stamped with `Utc::now()` at
                            // render time, so the whole column told the
                            // same, constantly-moving lie.
                            finished_at: r.finished_at,
                            org_name,
                            device_name: r.device_name.clone(),
                            ok: r.is_success(),
                            cancelled: r.cancelled,
                            udid: r.udid.clone(),
                        }
                    })
                    .collect();
                body.rows(text_height, n, |mut row| {
                    let idx = row.index();
                    let r = &rows[idx];
                    row.col(|ui| {
                        let ts = r.finished_at.format("%Y-%m-%d %H:%M:%S");
                        ui.label(RichText::new(ts.to_string()).monospace());
                    });
                    row.col(|ui| {
                        ui.label(&r.org_name);
                    });
                    row.col(|ui| {
                        ui.label(&r.device_name);
                    });
                    row.col(|ui| {
                        let (label, color) = if r.cancelled {
                            ("stopped", theme::WARNING)
                        } else if r.ok {
                            ("supervised", theme::SUCCESS)
                        } else {
                            ("failed", theme::ERROR)
                        };
                        theme::status_pill(ui, label, color);
                    });
                    row.col(|ui| {
                        ui.label(
                            RichText::new(super::devices::short_udid(&r.udid))
                                .monospace()
                                .color(theme::FG_MUTED),
                        );
                    });
                });
            });
    });
}

// ── orchestrator wiring ───────────────────────────────────────────

fn start_enrollment(app: &mut App) {
    let org_id = match app.enrollment_state.selected_org {
        Some(id) if app.orgs.iter().any(|o| o.id == id) => id,
        _ => return,
    };
    let udid = match app.enrollment_state.selected_device.clone() {
        Some(u) if app.devices.iter().any(|d| d.udid == u) => u,
        _ => return,
    };
    let timeout = Duration::from_secs(app.enrollment_state.timeout_secs.max(5));

    // A fresh run owns a new id and a fresh cancel flag. Messages carrying an
    // older id are ignored, so an aborted run's late result cannot clear this
    // one's state.
    let run_id = app.enrollment_state.next_run_id;
    app.enrollment_state.next_run_id += 1;
    app.enrollment_state.active_run = Some(run_id);
    let cancel = Arc::new(AtomicBool::new(false));
    app.enrollment_state.cancel = Some(cancel.clone());
    app.enrollment_state.abort_requested = false;
    app.enrollment_state.running = true;
    app.enrollment_state.live_steps = [None; STEP_COUNT];
    app.enrollment_state.live_active = None;
    app.enrollment_state.log.clear();
    app.enrollment_state
        .log_line(LogLevel::Info, format!("starting enrollment for {udid}"));
    // Keep outcomes: "Recent enrollments (last 20)" is a history, and
    // clearing it on every Run hid the previous result before it could
    // be reviewed. The handler prepends and truncates to 20.

    let store = app.store.clone();
    let idev = app.idevice.clone();
    let tx = app.tx.clone();
    let step_tx = tx.clone();
    let wake = app.repaints();
    let step_wake = wake.clone();
    app.spawn(async move {
        let res = tokio::task::spawn_blocking(move || -> Result<EnrollmentResult, String> {
            use crate::enrollment;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let on_step = move |update: StepUpdate| {
                let (level, text) = step_log_line(update);
                let _ = step_tx.send(AppMessage::EnrollmentStep {
                    run_id,
                    step: update.step,
                    status: update.status,
                });
                let _ = step_tx.send(AppMessage::EnrollmentLog {
                    run_id,
                    level,
                    line: text,
                });
                step_wake.wake();
            };
            let hooks = enrollment::RunHooks {
                cancel: Some(cancel.as_ref()),
                on_step: Some(&on_step),
            };
            rt.block_on(enrollment::run_with_hooks(
                &*idev, &store, &udid, org_id, timeout, &hooks,
            ))
            .map_err(|e| e.to_string())
        })
        .await;
        let result = match res {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        };
        let _ = tx.send(AppMessage::EnrollmentFinished { run_id, result });
        wake.wake();
    });
}

/// The log line for one step event: started, or finished with its status.
fn step_log_line(update: StepUpdate) -> (LogLevel, String) {
    let name = step_name(update.step);
    let position = update.step + 1;
    match update.status {
        None => (
            LogLevel::Info,
            format!("step {position}/{STEP_COUNT}: {name} — started"),
        ),
        Some(StepStatus::Ok) => (
            LogLevel::Ok,
            format!("step {position}/{STEP_COUNT}: {name} — done"),
        ),
        Some(StepStatus::Warning) => (
            LogLevel::Accent,
            format!("step {position}/{STEP_COUNT}: {name} — warning"),
        ),
        Some(StepStatus::Failed) => (
            LogLevel::Err,
            format!("step {position}/{STEP_COUNT}: {name} — failed"),
        ),
        Some(StepStatus::Skipped) => (
            LogLevel::Info,
            format!("step {position}/{STEP_COUNT}: {name} — skipped"),
        ),
    }
}

fn step_name(step: usize) -> &'static str {
    match step {
        0 => "pair",
        1 => "push cert + supervision",
        2 => "Wi-Fi",
        3 => "verify supervised",
        4 => "MDM enroll",
        _ => "step",
    }
}

/// A selected-value label that stays inside a fixed-width combo.
fn truncate_label(value: &str, max_chars: usize) -> String {
    let value = value.trim();
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn org_option_label(name: &str, id: Uuid) -> String {
    let id = id.hyphenated().to_string();
    format!("{} · {}", truncate_label(name, 26), &id[..8])
}

fn device_option_label(name: &str, udid: &str) -> String {
    format!("{} · {}", truncate_label(name, 18), short(udid))
}

fn short(udid: &str) -> String {
    super::devices::short_udid(udid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_render_mapping() {
        assert!(matches!(
            StepRender::from_status(StepStatus::Ok),
            StepRender::DoneOk
        ));
        assert!(matches!(
            StepRender::from_status(StepStatus::Failed),
            StepRender::DoneFailed
        ));
        assert!(matches!(
            StepRender::from_status(StepStatus::Warning),
            StepRender::DoneWarning
        ));
        assert!(matches!(
            StepRender::from_status(StepStatus::Skipped),
            StepRender::DoneSkipped
        ));

        // Idle: the last run's statuses, no invented "active" step.
        let idle = EnrollmentState::default();
        assert!(matches!(idle.step_render(0, None), StepRender::Pending));
        assert!(matches!(
            idle.step_render(0, Some(StepStatus::Ok)),
            StepRender::DoneOk
        ));

        // A new run must not display the previous run's completed states.
        let mut running = EnrollmentState {
            running: true,
            ..Default::default()
        };
        assert!(matches!(
            running.step_render(0, Some(StepStatus::Ok)),
            StepRender::Pending
        ));
        // Only the step the orchestrator says started is active; the old
        // code pinned step 1 ("ready to run") for the whole run.
        running.live_active = Some(3);
        assert!(matches!(running.step_render(3, None), StepRender::Active));
        assert!(matches!(running.step_render(0, None), StepRender::Pending));
        // A reported status wins over "active" and moves to done.
        running.live_steps[3] = Some(StepStatus::Ok);
        assert!(matches!(running.step_render(3, None), StepRender::DoneOk));
    }

    #[test]
    fn a_log_line_keeps_its_push_timestamp() {
        let mut state = EnrollmentState::default();
        state.log_line(LogLevel::Info, "first");
        let stamp = state.log[0].0;
        // Rendering must not restamp: the stored value is the only source.
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(state.log[0].0, stamp);
        assert_eq!(state.log[0].1, LogLevel::Info);
        assert_eq!(state.log[0].2, "first");
    }

    #[test]
    fn run_requires_the_selected_org_and_device_to_still_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let idev = Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idev);
        let mdm = url::Url::parse("https://mdm.example/mdm").unwrap();
        let org = app.store.create("Acme", &mdm).unwrap();
        let udid = "00008110-001234ABCD".to_string();
        app.orgs = vec![org.clone()];
        app.devices = vec![crate::device::list::DeviceSummary {
            udid: udid.clone(),
            info: None,
            state: "paired".into(),
        }];
        app.enrollment_state.selected_org = Some(org.id);
        app.enrollment_state.selected_device = Some(udid);
        assert!(selected_targets_exist(&app));

        app.orgs.clear();
        assert!(
            !selected_targets_exist(&app),
            "a deleted org must not leave Run enabled"
        );
        assert!(!can_run(&app));
        start_enrollment(&mut app);
        assert!(
            !app.enrollment_state.running,
            "a stale org must not start a run"
        );

        app.orgs = vec![org];
        app.devices.clear();
        assert!(
            !selected_targets_exist(&app),
            "an unplugged device must not leave Run enabled"
        );
    }

    #[test]
    fn selected_option_labels_stay_short() {
        let id = Uuid::parse_str("a1b2c3d4-e5f6-4789-8abc-def012345678").unwrap();
        let org = org_option_label("Acme Corporation of Exampleville Illinois", id);
        assert!(org.ends_with("a1b2c3d4"));
        assert!(org.chars().count() <= 38, "org label too wide: {org:?}");

        let device = device_option_label(
            "Warehouse iPad With A Very Long Name",
            "00008110-00112233445566AB",
        );
        assert!(
            device.chars().count() <= 40,
            "device label too wide: {device:?}"
        );
        assert!(device.contains("00008110-0011"));
        assert!(device.ends_with("66AB"));
    }
}
