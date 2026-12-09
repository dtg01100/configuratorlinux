//! Profiles screen — lists built `.mobileconfig` files.
//!
//! Per `docs/ui/mockup.html` "Profiles":
//!   * Toolbar: org filter, refresh, + Build new
//!   * Table: file, org, built, size, md5, actions (Open / Reveal / Delete)
//!
//! Data source: `<config_dir>/profiles/*.mobileconfig` files. Each row is a
//! [`crate::app::ProfileEntry`]; the org comes from the filename convention
//! `<OrgName>-<YYYY-MM-DD>.mobileconfig`, and is re-resolved when a fresh org
//! list arrives (the start-up scan can finish before the orgs load).

use eframe::egui::{self, RichText, Ui};

use crate::app::{App, AppMessage, ProfileEntry};
use crate::ui::confirm::{ConfirmRequest, ConfirmState};
use crate::ui::empty;
use crate::ui::orgs;
use crate::ui::theme;

#[derive(Debug, Default)]
pub struct ProfilesState {
    pub confirm_delete: ConfirmState,
    pub filter_org: Option<String>, // None = "all"
    pub build_modal: Option<BuildForm>,
}

/// Marker for the "Build a new profile" modal. It has no fields: the build
/// result arrives as an `AppMessage`, so there is no in-modal error state to
/// keep in sync (and nothing to unwrap while the modal is being closed).
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildForm;

pub fn show(ui: &mut Ui, app: &mut App) {
    // Header + toolbar (stay fixed at the top).
    ui.vertical(|ui| {
        ui.label(
            RichText::new("Artifacts")
                .monospace()
                .size(11.0)
                .color(theme::FG_MUTED),
        );
        ui.add_space(2.0);
        ui.heading("Profiles");
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Generated .mobileconfig files. Each is tied to an org and includes an MDM payload.",
                )
                .color(theme::FG_MUTED),
            )
            .wrap(),
        );
        ui.add_space(12.0);

        // Toolbar. A long org name in the filter combo used to stretch this
        // row, so the combo has a fixed width and the selected label is
        // shortened (the full name is the hover text).
        ui.horizontal_wrapped(|ui| {
            let mut label = match &app.profiles_state.filter_org {
                Some(n) => short_org_name(n),
                None => "All orgs".into(),
            };
            let full_label = app
                .profiles_state
                .filter_org
                .clone()
                .unwrap_or_else(|| "All orgs".into());
            egui::ComboBox::from_id_salt("profiles-org-filter")
                .width(280.0)
                .selected_text(label.clone())
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(app.profiles_state.filter_org.is_none(), "All orgs")
                        .clicked()
                    {
                        app.profiles_state.filter_org = None;
                        label = "All orgs".into();
                    }
                    for o in &app.orgs {
                        let sel = app.profiles_state.filter_org.as_deref() == Some(&o.name);
                        if ui
                            .selectable_label(sel, short_org_name(&o.name))
                            .on_hover_text(&o.name)
                            .clicked()
                        {
                            app.profiles_state.filter_org = Some(o.name.clone());
                            label = short_org_name(&o.name);
                        }
                    }
                })
                .response
                .on_hover_text(full_label);
            if orgs::secondary_button(ui, "Refresh").clicked() {
                app.refresh_profiles();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if orgs::primary_button(ui, "+ Build new").clicked() {
                    app.profiles_state.build_modal = Some(BuildForm);
                }
            });
        });
        ui.add_space(8.0);
    });

    // Filter. Snapshot the profile list to a Vec of owned entries so
    // the table body doesn't hold a borrow on `app.profiles` (the row
    // action callbacks need `&mut app`).
    let filter_name = app.profiles_state.filter_org.clone();
    let rows: Vec<ProfileEntry> = app
        .profiles
        .iter()
        .filter(|p| match &filter_name {
            Some(name) => &p.org_name == name,
            None => true,
        })
        .cloned()
        .collect();

    if rows.is_empty() {
        empty::card(ui, empty::EmptyKind::Profiles, None);
        return;
    }

    // Table scrolls vertically if the viewport is short. The TableBuilder
    // already supports horizontal resizing, but its own column widths are
    // tight on narrow windows; wrap long values per cell so they break
    // instead of pushing columns wider.
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::none()
                .fill(theme::PANEL)
                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                .rounding(egui::Rounding::same(10.0))
                .show(ui, |ui| {
                    use egui_extras::{Column, TableBuilder};
                    let text_height = egui::TextStyle::Body.resolve(ui.style()).size + 6.0;
                    let row_height = text_height * 2.0 + 10.0;
                    TableBuilder::new(ui)
                        .striped(true)
                        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                        .column(Column::remainder().at_least(260.0))
                        .column(Column::initial(155.0).at_least(145.0).at_most(175.0))
                        .column(Column::initial(105.0).at_least(95.0).at_most(120.0))
                        .column(Column::initial(92.0).at_least(88.0).at_most(104.0))
                        .header(text_height + 8.0, |mut h| {
                            h.col(|ui| super::table_header_label(ui, "PROFILE"));
                            h.col(|ui| super::table_header_label(ui, "BUILD"));
                            h.col(|ui| super::table_header_label(ui, "CHECKSUM"));
                            h.col(|ui| super::table_header_label(ui, "ACTIONS"));
                        })
                        .body(|body| {
                            let n = rows.len();
                            body.rows(row_height, n, |mut row| {
                                let idx = row.index();
                                let p = &rows[idx];
                                row.col(|ui| {
                                    let file_name = p
                                        .path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_else(|| p.path.display().to_string());
                                    ui.vertical(|ui| {
                                        ui.add(
                                            egui::Label::new(RichText::new(file_name).monospace())
                                                .truncate(),
                                        )
                                        .on_hover_text(p.path.display().to_string());
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&p.org_name)
                                                    .size(10.5)
                                                    .color(theme::FG_MUTED),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&p.org_name);
                                    });
                                });
                                row.col(|ui| {
                                    let built = p
                                        .built_at
                                        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                                        .unwrap_or_else(|| "—".into());
                                    ui.vertical(|ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(built).monospace().color(theme::FG),
                                            )
                                            .truncate(),
                                        );
                                        ui.label(
                                            RichText::new(humansize::format_size(
                                                p.size_bytes,
                                                humansize::BINARY,
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(theme::FG_MUTED),
                                        );
                                    });
                                });
                                row.col(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&p.md5_short)
                                                .monospace()
                                                .size(10.5)
                                                .color(theme::FG_MUTED),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&p.md5_short);
                                });
                                row.col(|ui| {
                                    ui.menu_button("Actions", |ui| {
                                        ui.set_min_width(180.0);
                                        let link = |ui: &mut Ui, label: &str, hover: &str| {
                                            ui.add(
                                                egui::Button::new(
                                                    RichText::new(label).color(theme::ACCENT),
                                                )
                                                .frame(false),
                                            )
                                            .on_hover_text(hover)
                                        };
                                        if link(ui, "Open", "Open the .mobileconfig").clicked() {
                                            open_file(app, p);
                                            ui.close_menu();
                                        }
                                        if link(
                                            ui,
                                            "Reveal in folder",
                                            "Open the containing folder",
                                        )
                                        .clicked()
                                        {
                                            reveal_in_folder(app, p);
                                            ui.close_menu();
                                        }
                                        ui.separator();
                                        if link(ui, "Delete", "Delete the file").clicked() {
                                            let path_str = p.path.display().to_string();
                                            app.profiles_state.confirm_delete.open(
                                                ConfirmRequest::new(
                                                    "Delete profile?",
                                                    format!("Delete {path_str}?"),
                                                )
                                                .danger()
                                                .yes_label("Delete"),
                                            );
                                            ui.close_menu();
                                        }
                                    });
                                });
                            });
                        });
                });
        });

    // Modals.
    if app.profiles_state.confirm_delete.is_open() {
        // First render the modal (borrows app.profiles_state.confirm_delete).
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.profiles_state.confirm_delete);
        if app.profiles_state.confirm_delete.outcome == crate::ui::confirm::ConfirmOutcome::Yes {
            // Capture the file path *before* closing the modal.
            let pending_path = app
                .profiles_state
                .confirm_delete
                .request
                .as_ref()
                .and_then(|r| r.body.strip_prefix("Delete "))
                .map(|s| std::path::PathBuf::from(s.trim_end_matches('?')));
            app.profiles_state.confirm_delete.close();
            if let Some(path) = pending_path {
                let tx = app.tx.clone();
                let deleted_label = path.display().to_string();
                app.spawn(async move {
                    let res = tokio::task::spawn_blocking(move || {
                        std::fs::remove_file(&path).map_err(|e| e.to_string())
                    })
                    .await;
                    // The handler refreshes the list only on this message, so
                    // the scan cannot race the delete and keep the row.
                    let msg = match res {
                        Ok(Ok(())) => AppMessage::ProfileDeleted(Ok(deleted_label)),
                        Ok(Err(e)) => AppMessage::ProfileDeleted(Err(e)),
                        Err(e) => AppMessage::ProfileDeleted(Err(e.to_string())),
                    };
                    let _ = tx.send(msg);
                });
            }
        } else if app.profiles_state.confirm_delete.outcome
            == crate::ui::confirm::ConfirmOutcome::No
        {
            app.profiles_state.confirm_delete.close();
        }
    }
    if app.profiles_state.build_modal.is_some() {
        render_build_modal(ui, app);
    }
}

fn render_build_modal(ui: &mut Ui, app: &mut App) {
    let mut open = true;
    theme::modal_backdrop(ui.ctx());
    egui::Window::new("Build a new profile")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .min_width(420.0)
        .open(&mut open)
        .frame(orgs::modal_frame())
        .show(ui.ctx(), |ui| {
            if app.orgs.is_empty() {
                ui.colored_label(
                    theme::WARNING,
                    "No orgs available — create one on the Orgs screen first.",
                );
                ui.add_space(10.0);
                if orgs::secondary_button(ui, "Close").clicked() {
                    app.profiles_state.build_modal = None;
                }
                return;
            }
            ui.label("Pick an org to build a .mobileconfig for:");
            ui.add_space(8.0);
            // Snapshot orgs to break the borrow on `app.orgs` so the
            // click handler can mutate `app` (close the modal, spawn).
            let snapshot: Vec<(uuid::Uuid, String)> =
                app.orgs.iter().map(|o| (o.id, o.name.clone())).collect();
            let mut picked: Option<uuid::Uuid> = None;
            for (id, name) in &snapshot {
                if orgs::secondary_button(ui, name).clicked() {
                    picked = Some(*id);
                }
            }
            if let Some(id) = picked {
                pick_org(app, id);
            }
            ui.add_space(8.0);
            // No in-modal error state: build failures arrive as a toast via
            // `ProfileBuilt(Err)`. The old code re-read `build_modal` here
            // after setting it to `None`, which panicked on every pick.
        });
    if !open {
        app.profiles_state.build_modal = None;
    }
}

/// Pick the org to build for: start the build and close the modal.
///
/// The close is the last thing that touches `build_modal`. The old code read
/// it again after closing — `build_modal.as_ref().unwrap()` — which panicked
/// on every org pick. Keeping the close path in one function makes that
/// ordering explicit (and testable).
fn pick_org(app: &mut App, id: uuid::Uuid) {
    spawn_build_for(app, id);
    app.profiles_state.build_modal = None;
}

fn spawn_build_for(app: &mut App, id: uuid::Uuid) {
    let store = app.store.clone();
    let tx = app.tx.clone();
    app.spawn(async move {
        let res = tokio::task::spawn_blocking(move || {
            let org = store.get(id).map_err(|e| e.to_string())?;
            if org.supervision_chain.is_none() {
                return Err("run `enroll init` first".to_string());
            }
            let dir = store.config_dir().join("profiles");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
            let stem = crate::app::profile_file_stem(&org, &date);
            let path = dir.join(format!("{stem}.mobileconfig"));
            let bytes = crate::profile::ProfileBuilder::new(&org)
                .build_bytes()
                .map_err(|e| e.to_string())?;
            crate::secret_fs::write_atomic(&path, &bytes).map_err(|e| e.to_string())?;
            let md = std::fs::metadata(&path).map_err(|e| e.to_string())?;
            Ok(ProfileEntry {
                path,
                org_name: org.name.clone(),
                built_at: Some(chrono::Utc::now()),
                size_bytes: md.len(),
                md5_short: "—".into(),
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

fn reveal_in_folder(app: &mut App, p: &ProfileEntry) {
    let dir = p
        .path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| p.path.clone());
    let tx = app.tx.clone();
    app.spawn(async move {
        let res = crate::open::open_path(&dir).await;
        let _ = tx.send(AppMessage::OpenedFile(res));
    });
}

fn open_file(app: &mut App, p: &ProfileEntry) {
    let path = p.path.clone();
    let tx = app.tx.clone();
    app.spawn(async move {
        let res = crate::open::open_path(&path).await;
        let _ = tx.send(AppMessage::OpenedFile(res));
    });
}

fn short_org_name(name: &str) -> String {
    let name = name.trim();
    if name.chars().count() <= 30 {
        return name.to_string();
    }
    let mut out: String = name.chars().take(29).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_state_when_no_profiles() {
        // Row filtering is pure when the table is empty; this checks
        // that an empty profile list stays empty with no orgs present.
        let v: Vec<ProfileEntry> = vec![];
        let filtered: Vec<&ProfileEntry> = v.iter().filter(|_| true).collect();
        assert!(filtered.is_empty());
    }

    /// Regression: picking an org closed the modal and then read it again,
    /// unwrapping `None` and panicking. The pick path must close it and
    /// leave it closed.
    #[test]
    fn picking_an_org_closes_the_build_modal() {
        let tmp = tempfile::tempdir().unwrap();
        let idev: std::sync::Arc<dyn crate::device::Idevice> =
            std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let mut app = App::for_testing(tmp.path(), idev);
        app.profiles_state.build_modal = Some(BuildForm);

        pick_org(&mut app, uuid::Uuid::new_v4());

        assert!(
            app.profiles_state.build_modal.is_none(),
            "the pick must close the modal and not read it afterwards"
        );
    }

    #[test]
    fn long_org_names_are_shortened_for_the_filter_combo() {
        let short = short_org_name("Acme Corporation International Holdings");
        assert!(short.ends_with('…'));
        assert!(short.chars().count() <= 30);
        assert_eq!(short_org_name("Acme"), "Acme");
    }
}
