//! Orgs screen — tenant management.
//!
//! Per `docs/ui/mockup.html` "Organizations":
//!   * Toolbar: + New org, count summary, Export all
//!   * Org cards: name, UUID, MDM URL, timestamps, cert status, profile
//!     build status, per-card actions (Build profile, View certs, Delete)
//!
//! Data flow: `App::refresh_orgs` polls `OrgStore::list` every 5s and
//! posts an `AppMessage::OrgList`. Create / delete / update actions
//! spawn background tasks that post `AppMessage::OrgMutated`.

use eframe::egui::{self, RichText, Ui};
use std::sync::Arc;
use url::Url;
use uuid::Uuid;

use crate::app::{App, AppMessage, LegacyStoreSummary, OrgMutation};
use crate::apple_organization_export::export_organization;
use crate::org::{Org, OrgError};
use crate::org_store::{IfExists, OrgStore};
use crate::ui::confirm::{ConfirmOutcome, ConfirmRequest, ConfirmState};
use crate::ui::empty;
use crate::ui::theme;
use crate::ui::toast::ToastKind;

/// Per-screen state.
#[derive(Debug, Default)]
pub struct OrgsState {
    pub new_org_modal: Option<NewOrgForm>,
    pub configure_org: Option<ConfigureOrgForm>,
    pub confirm_delete: ConfirmState,
    /// UUID stashed when Delete opened its confirm dialog; never parsed
    /// out of the org's display text.
    pub pending_delete_id: Option<Uuid>,
    pub view_certs: Option<Uuid>,
    /// Set when an import was refused because it would replace an
    /// existing org. The confirmation dialog describes it; a Yes
    /// re-runs the same import with [`IfExists::Replace`].
    pub pending_import: Option<PendingImport>,
    pub confirm_import: ConfirmState,
    /// Regenerating a chain orphans every device supervised under the
    /// old identity, so it gets its own danger confirmation.
    pub confirm_chain: ConfirmState,
    pub pending_chain_id: Option<Uuid>,
}

/// Which import verb the operator picked. The confirmation retry has to
/// run the *same* verb, so the choice rides along with the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgImportKind {
    /// A single org JSON or Apple `.organization` file.
    File,
    /// A backup directory (`<dir>/orgs/*.json`).
    Dir,
    /// A legacy `ios-enroll` / `apple_device_cli` store.
    IosEnroll,
}

/// An import the operator has to confirm first.
///
/// `overwrites` is filled in by the store's refusal — the GUI never
/// guesses which ids exist, it asks the store, exactly like the CLI.
#[derive(Debug, Clone)]
pub struct PendingImport {
    pub kind: OrgImportKind,
    pub path: std::path::PathBuf,
    pub overwrites: Vec<Uuid>,
}

impl PendingImport {
    fn new(kind: OrgImportKind, path: std::path::PathBuf) -> Self {
        Self {
            kind,
            path,
            overwrites: Vec::new(),
        }
    }

    /// One line naming the orgs that would be replaced.
    pub fn overwrite_summary(&self) -> String {
        let ids: Vec<String> = self
            .overwrites
            .iter()
            .map(|id| id.hyphenated().to_string())
            .collect();
        format!(
            "{} in this store already use the same identity:\n\n{}\n\nImporting replaces \
             their JSON and their supervision cert + private key. Devices supervised under the \
             old identity are orphaned.",
            crate::ui::plural(ids.len(), "org", "orgs"),
            ids.join("\n")
        )
    }
}

#[derive(Debug, Clone)]
pub struct NewOrgForm {
    pub name: String,
    pub mdm_url: String,
    pub notes: String,
    pub address: String,
    pub phone: String,
    pub email: String,
    pub error: Option<String>,
}

impl NewOrgForm {
    #[allow(clippy::type_complexity)]
    fn validate(
        &self,
    ) -> Result<
        (
            String,
            Url,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
        String,
    > {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err("name is required".into());
        }
        if name.len() > 200 {
            return Err("name must be <= 200 chars".into());
        }
        let url = Url::parse(self.mdm_url.trim()).map_err(|e| format!("invalid URL: {e}"))?;
        if url.scheme() != "https" {
            return Err("MDM URL must use https".into());
        }
        // Notes mirror the CLI: trimmed, empty stores nothing, and the
        // 2000-char cap matches `Org::validate_schema` so the form
        // refuses here instead of failing the create on the store.
        let notes = self.notes.trim().to_string();
        if notes.chars().count() > 2000 {
            return Err(format!(
                "notes is {} chars (max 2000)",
                notes.chars().count()
            ));
        }
        let notes = if notes.is_empty() { None } else { Some(notes) };
        // Contact mirrors `trim_optional` in the store: trimmed, empty
        // stores nothing, no length cap.
        fn contact(s: &str) -> Option<String> {
            let v = s.trim().to_string();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
        Ok((
            name,
            url,
            notes,
            contact(&self.address),
            contact(&self.phone),
            contact(&self.email),
        ))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConfigureOrgForm {
    pub org_id: Option<Uuid>,
    pub org_name: String,
    pub mdm_url: String,
    pub notes: String,
    pub address: String,
    pub phone: String,
    pub email: String,
    pub mdm_unremovable: bool,
    pub existing_wifi_ssid: Option<String>,
    pub wifi_ssid: String,
    pub wifi_password: String,
    pub wifi_encryption: String,
    pub wifi_profile: Option<Vec<u8>>,
    pub wifi_profile_name: Option<String>,
    pub clear_wifi: bool,
    pub skip_panes: Vec<String>,
    pub error: Option<String>,
}

impl ConfigureOrgForm {
    fn empty_for(org: &Org) -> Self {
        Self {
            org_id: Some(org.id),
            org_name: org.name.clone(),
            mdm_url: org.mdm_url.as_str().to_string(),
            notes: org.notes.clone().unwrap_or_default(),
            address: org.address.clone().unwrap_or_default(),
            phone: org.phone.clone().unwrap_or_default(),
            email: org.email.clone().unwrap_or_default(),
            mdm_unremovable: org.mdm_unremovable,
            existing_wifi_ssid: None,
            wifi_ssid: String::new(),
            wifi_password: String::new(),
            wifi_encryption: "WPA".into(),
            wifi_profile: None,
            wifi_profile_name: None,
            clear_wifi: false,
            skip_panes: org.skip_setup_panes.clone(),
            error: None,
        }
    }

    /// The identity to persist, under the same rules the CLI and the
    /// store apply (`Org::validate_schema`: name non-empty and at
    /// most 200 chars after trimming; MDM URL must parse and be
    /// https): `(trimmed name, parsed URL)`, or the refusal to show
    /// in the modal before anything is written. The vendor-profile
    /// URL guard lives in `OrgStore::update` — a URL change on an
    /// org with a vendor-signed profile is refused there and
    /// surfaces as a background error; this only rejects values
    /// that could never validate.
    fn validated_identity(&self) -> Result<(String, Url), String> {
        let name = self.org_name.trim().to_string();
        if name.is_empty() {
            return Err("name is required".into());
        }
        if name.chars().count() > 200 {
            return Err(format!("name is {} chars (max 200)", name.chars().count()));
        }
        let url = Url::parse(self.mdm_url.trim()).map_err(|e| format!("invalid URL: {e}"))?;
        if url.scheme() != "https" {
            return Err("MDM URL must use https".into());
        }
        Ok((name, url))
    }

    /// The notes value to persist: trimmed, empty clears (`None`),
    /// over the 2000-char cap is refused before anything is written —
    /// the same rule the CLI and the New-org form enforce, and the cap
    /// `Org::validate_schema` applies on the store side.
    fn validated_notes(&self) -> Result<Option<String>, String> {
        let notes = self.notes.trim().to_string();
        if notes.chars().count() > 2000 {
            return Err(format!(
                "notes is {} chars (max 2000)",
                notes.chars().count()
            ));
        }
        Ok(if notes.is_empty() { None } else { Some(notes) })
    }

    /// The contact values to persist, under the same rules the CLI
    /// and the store apply (`org.rs` trims and drops empties; there
    /// is no length cap for contact fields): trimmed, empty clears.
    #[allow(clippy::type_complexity)]
    fn validated_contact(
        &self,
    ) -> (
        Option<Option<String>>,
        Option<Option<String>>,
        Option<Option<String>>,
    ) {
        fn one(s: &str) -> Option<Option<String>> {
            let v = s.trim().to_string();
            Some(if v.is_empty() { None } else { Some(v) })
        }
        (one(&self.address), one(&self.phone), one(&self.email))
    }
}

pub fn show(ui: &mut Ui, app: &mut App) {
    // Header + toolbar (stay fixed at the top).
    ui.vertical(|ui| {
        ui.label(
            RichText::new("Tenants")
                .monospace()
                .size(11.0)
                .color(theme::FG_MUTED),
        );
        ui.add_space(2.0);
        ui.heading("Organizations");
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Each org owns its UUID and its supervision cert chain. \
                     Reinstalling the tool does not rotate identity.",
                )
                .color(theme::FG_MUTED),
            )
            .wrap(),
        );
        ui.add_space(12.0);

        // Toolbar.
        ui.horizontal_wrapped(|ui| {
            if primary_button(ui, "+ New org").clicked() {
                app.orgs_state.new_org_modal = Some(NewOrgForm {
                    name: String::new(),
                    mdm_url: String::new(),
                    notes: String::new(),
                    address: String::new(),
                    phone: String::new(),
                    email: String::new(),
                    error: None,
                });
            }
            ui.add_space(4.0);
            if secondary_button(ui, "Import…").clicked() {
                spawn_import_file_picker(app);
            }
            if secondary_button(ui, "Import dir…").clicked() {
                spawn_import_dir_picker(app);
            }
            // Import from the sibling `ios-enroll` / `apple_device_cli`
            // store. Offered whenever that tool's directory exists,
            // because that is the migration path: the orgs, certs and
            // MDM URLs the operator already enrolled devices with.
            if secondary_button(ui, "Import ios-enroll…").clicked() {
                spawn_import_ios_enroll(app);
            }
            let chain_summary = summarize_chains(&app.orgs);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "{} · chain: {}",
                        crate::ui::plural(app.orgs.len(), "org", "orgs"),
                        chain_summary
                    ))
                    .monospace()
                    .size(12.0)
                    .color(theme::FG_MUTED),
                )
                .wrap(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary_button(ui, "Export all")
                    .on_hover_text(
                        "Write every org as an Apple .organization file into a folder you pick",
                    )
                    .clicked()
                {
                    spawn_export_all(app);
                }
            });
        });
        ui.add_space(8.0);
    });

    // Content area scrolls if the viewport is shorter than the card stack.
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Empty state — first-run modal.
            if app.orgs.is_empty() {
                let new_org_clicked = empty::card(ui, empty::EmptyKind::Orgs, Some("+ New org"));
                if new_org_clicked {
                    app.orgs_state.new_org_modal = Some(NewOrgForm {
                        name: String::new(),
                        mdm_url: String::new(),
                        notes: String::new(),
                        address: String::new(),
                        phone: String::new(),
                        email: String::new(),
                        error: None,
                    });
                }
            } else {
                // Snapshot the orgs list (Vec<Org> is Clone) so the per-card
                // click handlers can mutate `app` without conflicting with an
                // active borrow of `app.orgs`.
                let orgs_snapshot: Vec<Org> = app.orgs.clone();
                ui.vertical(|ui| {
                    for org in &orgs_snapshot {
                        render_org_card(ui, app, org);
                        ui.add_space(10.0);
                    }
                });
            }
        });

    // Modals.
    if app.orgs_state.new_org_modal.is_some() {
        render_new_org_modal(ui, app);
    }
    if app.orgs_state.configure_org.is_some() {
        render_configure_org(ui, app);
    }
    if let Some(id) = app.orgs_state.view_certs {
        render_view_certs(ui, app, id);
    }
    if app.orgs_state.confirm_import.is_open() {
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.orgs_state.confirm_import);
        match app.orgs_state.confirm_import.take_outcome() {
            ConfirmOutcome::Yes => {
                // Re-run the *same* import with the gate opened. The
                // store re-checks; nothing was written by the refused
                // attempt, so this is the first write.
                if let Some(pending) = app.orgs_state.pending_import.take() {
                    run_import(
                        app.store.clone(),
                        app.tx.clone(),
                        pending,
                        IfExists::Replace,
                    );
                }
            }
            ConfirmOutcome::No => {
                app.orgs_state.pending_import = None;
            }
            ConfirmOutcome::None | ConfirmOutcome::Pending => {}
        }
    }
    if app.orgs_state.confirm_delete.is_open() {
        // First render the modal (borrows app.orgs_state.confirm_delete).
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.orgs_state.confirm_delete);
        // Then, with the borrow released, act on the outcome.
        if app.orgs_state.confirm_delete.outcome == crate::ui::confirm::ConfirmOutcome::Yes {
            if let Some(id) = take_confirmed_delete(&mut app.orgs_state) {
                delete_org(app, id);
            }
        } else if app.orgs_state.confirm_delete.outcome == crate::ui::confirm::ConfirmOutcome::No {
            app.orgs_state.pending_delete_id = None;
            app.orgs_state.confirm_delete.close();
        }
    }
    if app.orgs_state.confirm_chain.is_open() {
        crate::ui::confirm::show_confirm(ui.ctx(), &mut app.orgs_state.confirm_chain);
        let outcome = app.orgs_state.confirm_chain.outcome;
        if outcome == ConfirmOutcome::Yes {
            let id = app.orgs_state.pending_chain_id.take();
            app.orgs_state.confirm_chain.close();
            if let Some(id) = id {
                if let Some(org) = app.orgs.iter().find(|o| o.id == id).cloned() {
                    spawn_init_chain(app, &org);
                }
            }
        } else if outcome == ConfirmOutcome::No {
            app.orgs_state.pending_chain_id = None;
            app.orgs_state.confirm_chain.close();
        }
    }
}

fn render_org_card(ui: &mut Ui, app: &mut App, org: &Org) {
    theme::panel_frame()
        .inner_margin(egui::Margin::same(16.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::Label::new(egui::RichText::new(&org.name).heading()).wrap());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if danger_button(ui, "Delete").clicked() {
                        app.orgs_state.pending_delete_id = Some(org.id);
                        app.orgs_state.confirm_delete.open(
                            ConfirmRequest::new(
                                format!("Delete {}?", org.name),
                                format!(
                                    "Deletes org {} and its supervision chain.\n\norg_id={}",
                                    org.name,
                                    org.id.hyphenated()
                                ),
                            )
                            .danger(),
                        );
                    }
                });
            });
            ui.label(
                RichText::new(format!("org_id: {}", org.id.hyphenated()))
                    .monospace()
                    .size(11.0)
                    .color(theme::FG_DIM),
            );
            ui.add_space(8.0);
            egui::Grid::new(format!("org-kv-{}", org.id))
                .num_columns(2)
                .spacing([16.0, 4.0])
                .max_col_width((ui.available_width() - 140.0).max(180.0))
                .show(ui, |ui| {
                    kv(ui, "MDM URL", org.mdm_url.as_str());
                    kv(
                        ui,
                        "Created",
                        org.created_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                    );
                    match &org.supervision_chain {
                        Some(c) => {
                            kv(
                                ui,
                                "Cert chain",
                                format!(
                                    "root + intermediate · valid until {}",
                                    c.root_not_after.format("%Y-%m-%d")
                                ),
                            );
                        }
                        None => {
                            kv(
                                ui,
                                "Cert chain",
                                "not generated — run `enroll init`".to_string(),
                            );
                        }
                    }
                    if let Some(p) = last_profile_for_org(app, org) {
                        kv(ui, "Profile built", p);
                    } else {
                        kv(ui, "Profile built", "— never built".to_string());
                    }
                    let wifi_label = app
                        .store
                        .load_wifi(org.id)
                        .ok()
                        .flatten()
                        .map(|wifi| {
                            format!(
                                "{} ({})",
                                wifi.display_name(),
                                wifi.encryption.as_deref().unwrap_or("unknown")
                            )
                        })
                        .unwrap_or_else(|| "not configured".to_string());
                    kv(ui, "Wi-Fi", wifi_label);
                    kv(
                        ui,
                        "Skip panes",
                        if org.skip_setup_panes.is_empty() {
                            "none".to_string()
                        } else {
                            format!("{} configured", org.skip_setup_panes.len())
                        },
                    );
                    if let Some(notes) = &org.notes {
                        kv(ui, "Notes", notes.clone());
                    }
                    if let Some(v) = &org.address {
                        kv(ui, "Address", v.clone());
                    }
                    if let Some(v) = &org.phone {
                        kv(ui, "Phone", v.clone());
                    }
                    if let Some(v) = &org.email {
                        kv(ui, "Email", v.clone());
                    }
                    if org.mdm_unremovable {
                        kv(ui, "MDM removal", "disallowed");
                    }
                });
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if secondary_button(ui, "Configure…")
                    .on_hover_text("Name, MDM URL, notes, contact info, MDM-removal, Wi-Fi, and Setup Assistant skip panes")
                    .clicked()
                {
                    let mut form = ConfigureOrgForm::empty_for(org);
                    if let Ok(Some(wifi)) = app.store.load_wifi(org.id) {
                        form.existing_wifi_ssid = Some(wifi.display_name());
                        form.wifi_encryption =
                            wifi.encryption.clone().unwrap_or_else(|| "WPA".to_string());
                    }
                    app.orgs_state.configure_org = Some(form);
                }
                let build = secondary_button(ui, "Build profile").on_hover_text(
                    if org.supervision_chain.is_some() {
                        "Build a .mobileconfig for this org"
                    } else {
                        "Generate the cert chain first"
                    },
                );
                if build.clicked() && org.supervision_chain.is_some() {
                    app.spawn_profile_build(org.id);
                }
                if secondary_button(ui, "View certs").clicked() {
                    app.orgs_state.view_certs = Some(org.id);
                }
                if secondary_button(ui, "Generate cert chain").clicked() {
                    if org.supervision_chain.is_some() {
                        app.orgs_state.confirm_chain.open(
                            ConfirmRequest::new(
                                format!("Replace cert chain for {}?", org.name),
                                format!(
                                    "This wipes and replaces the supervision identity \
                                     for {}. Devices supervised under the old chain \
                                     are orphaned and must be re-enrolled.\n\n\
                                     org_id={}",
                                    org.name,
                                    org.id.hyphenated()
                                ),
                            )
                            .yes_label("Replace chain")
                            .danger(),
                        );
                        app.orgs_state.pending_chain_id = Some(org.id);
                    } else {
                        spawn_init_chain(app, org);
                    }
                }
            });
        });
}

fn kv(ui: &mut Ui, k: &str, v: impl Into<String>) {
    ui.label(RichText::new(k).color(theme::FG_MUTED).size(12.0));
    ui.add(egui::Label::new(RichText::new(v.into()).monospace().color(theme::FG)).wrap());
    ui.end_row();
}

fn summarize_chains(orgs: &[Org]) -> String {
    let ready = orgs
        .iter()
        .filter(|o| o.supervision_chain.is_some())
        .count();
    let pending = orgs.len() - ready;
    if pending == 0 {
        format!("{ready} ready")
    } else {
        format!("{ready} ready, {pending} pending")
    }
}

fn last_profile_for_org(app: &App, org: &Org) -> Option<String> {
    let matching: Vec<&crate::app::ProfileEntry> = app
        .profiles
        .iter()
        .filter(|p| p.org_name == org.name)
        .collect();
    matching.first().map(|p| {
        let when = p
            .built_at
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "?".into());
        format!(
            "{} ({})",
            when,
            p.path.file_name().unwrap_or_default().to_string_lossy()
        )
    })
}

// ── actions ────────────────────────────────────────────────────────

fn spawn_init_chain(app: &mut App, org: &Org) {
    let store = app.store.clone();
    let id = org.id;
    let toast_name = org.name.clone();
    let tx = app.tx.clone();
    app.spawn(async move {
        // Run synchronously inside spawn_blocking — `enroll init` is
        // CPU-bound cert generation.
        let res = tokio::task::spawn_blocking(move || {
            regenerate_supervision_chain(&store, id).map(|_| id)
        })
        .await;
        match res {
            Ok(Ok(_id)) => {
                let _ = tx.send(AppMessage::OrgMutated(Ok(OrgMutation {
                    verb: "init chain",
                    org_name: toast_name,
                })));
            }
            Ok(Err(e)) => {
                let _ = tx.send(AppMessage::OrgMutated(Err(e)));
            }
            Err(e) => {
                let _ = tx.send(AppMessage::OrgMutated(Err(e.to_string())));
            }
        }
    });
}

/// Generate a new supervision chain for `id` and install it atomically.
///
/// Mirrors `enroll init` (`src/cli/enroll.rs::run_init`):
///
/// 1. Load the org with [`OrgStore::get_for_chain_rotation`], so a chain
///    whose key/fingerprints already drifted can still be repaired.
/// 2. Generate into a private staging directory. Nothing canonical is
///    touched until the PEMs have been read back.
/// 3. Hand the material to [`OrgStore::save_with_new_chain`], which parks
///    the previous chain, installs the new one, and restores the previous
///    one if the org JSON write fails. A failure therefore cannot leave the
///    JSON describing fingerprints the files do not have — the state
///    `OrgStore::list` quietly skips.
/// 4. Remove the staging directory on every path.
///
/// The cert is bound to the org's real UUID (`KeychainOpts::org_id`). The
/// previous code left that at `Uuid::nil()`, so the CN carried
/// `00000000-0000-0000-0000-000000000000`; the legacy import path then
/// derived one shared constant id for every GUI-created org.
fn regenerate_supervision_chain(store: &OrgStore, id: Uuid) -> Result<Org, String> {
    use crate::keychain::{generate_chain, KeychainOpts};
    use crate::org::SupervisionChain;

    let mut org = store
        .get_for_chain_rotation(id)
        .map_err(|e| e.to_string())?;
    let opts = KeychainOpts {
        // Defaults match the CLI's defaults (20-year validity, RSA-2048);
        // only the identity fields are filled in here.
        org_name: org.name.clone(),
        org_id: org.id,
        ..Default::default()
    };

    let staging = store
        .chain_staging_dir(id)
        .map_err(|e| format!("cannot prepare the chain staging directory: {e}"))?;
    let artifacts = match generate_chain(&staging, opts) {
        Ok(a) => a,
        Err(e) => {
            remove_chain_staging(&staging);
            return Err(format!("cert generation failed: {e}"));
        }
    };
    let (key_pem, root_pem, intermediate_pem) = match crate::keychain::read_chain_pems(&artifacts) {
        Ok(pems) => pems,
        Err(e) => {
            remove_chain_staging(&staging);
            return Err(format!("cannot read back the generated chain: {e}"));
        }
    };

    // The canonical paths are what the JSON records. `save_with_new_chain`
    // rewrites them to the same place; using them here keeps this list in
    // step with the schema rather than with the staging directory.
    let sup_dir = store.supervision_dir_for(org.id);
    let chain = SupervisionChain {
        root_path: sup_dir.join("root.pem"),
        intermediate_path: sup_dir.join("intermediate.pem"),
        intermediate_key_path: sup_dir.join("intermediate.key"),
        root_fingerprint_sha256: artifacts.root_fingerprint_sha256.clone(),
        intermediate_fingerprint_sha256: artifacts.intermediate_fingerprint_sha256.clone(),
        root_not_after: artifacts.root_not_after,
        intermediate_not_after: artifacts.intermediate_not_after,
    };
    org.supervision_chain = Some(chain);

    let saved = store
        .save_with_new_chain(org, &key_pem, &root_pem, &intermediate_pem)
        .map_err(|e| format!("failed to save supervision_chain to org JSON: {e}"));
    remove_chain_staging(&staging);
    saved
}

/// Best-effort removal of a chain staging directory. A leftover is untidy
/// rather than dangerous (it holds a key nothing references), so a failure
/// is logged, not turned into an error that would mask the real outcome.
fn remove_chain_staging(dir: &std::path::Path) {
    if let Err(e) = std::fs::remove_dir_all(dir) {
        tracing::warn!(
            "could not remove the chain staging directory {}: {e}",
            dir.display()
        );
    }
}

fn delete_org(app: &mut App, id: Uuid) {
    let store = app.store.clone();
    let tx = app.tx.clone();
    let name = app
        .orgs
        .iter()
        .find(|o| o.id == id)
        .map(|o| o.name.clone())
        .unwrap_or_else(|| id.hyphenated().to_string());
    app.spawn(async move {
        let res = tokio::task::spawn_blocking(move || store.delete(id)).await;
        match res {
            Ok(Ok(())) => {
                let _ = tx.send(AppMessage::OrgMutated(Ok(OrgMutation {
                    verb: "deleted",
                    org_name: name,
                })));
            }
            Ok(Err(e)) => {
                let _ = tx.send(AppMessage::OrgMutated(Err(e.to_string())));
            }
            Err(e) => {
                let _ = tx.send(AppMessage::OrgMutated(Err(e.to_string())));
            }
        }
    });
}

// ── modals ────────────────────────────────────────────────────────

fn render_new_org_modal(ui: &mut Ui, app: &mut App) {
    let mut open = true;
    theme::modal_backdrop(ui.ctx());
    egui::Window::new("New organization")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .min_width(420.0)
        .open(&mut open)
        .frame(modal_frame())
        .show(ui.ctx(), |ui| {
            // Pull the fields out once so we can call `app` mutably below
            // without holding a borrow on the form. A missing form means the
            // modal was closed this frame; render nothing rather than panic.
            let Some(form) = app.orgs_state.new_org_modal.as_ref() else {
                return;
            };
            let mut name = form.name.clone();
            let mut mdm_url = form.mdm_url.clone();
            let mut notes = form.notes.clone();
            let mut address = form.address.clone();
            let mut phone = form.phone.clone();
            let mut email = form.email.clone();
            let mut err: Option<String> = form.error.clone();
            ui.vertical(|ui| {
                ui.label(RichText::new("Name").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut name)
                        .hint_text(theme::hint("Acme Corp"))
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(RichText::new("MDM URL").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut mdm_url)
                        .hint_text(theme::hint("https://mdm.example.com/mdm"))
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(RichText::new("Notes (optional)").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut notes)
                        .hint_text(theme::hint("Anything the next operator should know"))
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(RichText::new("Address (optional)").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut address)
                        .hint_text(theme::hint("123 Main St"))
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(RichText::new("Phone (optional)").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut phone)
                        .hint_text(theme::hint("555-1212"))
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);
                ui.label(RichText::new("Email (optional)").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut email)
                        .hint_text(theme::hint("it@example.com"))
                        .desired_width(f32::INFINITY),
                );
                if let Some(e) = &err {
                    ui.add_space(8.0);
                    ui.colored_label(theme::ERROR, e);
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if secondary_button(ui, "Cancel").clicked() {
                        app.orgs_state.new_org_modal = None;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, "Create").clicked() {
                            let form = NewOrgForm {
                                name: name.clone(),
                                mdm_url: mdm_url.clone(),
                                notes: notes.clone(),
                                address: address.clone(),
                                phone: phone.clone(),
                                email: email.clone(),
                                error: None,
                            };
                            match form.validate() {
                                Ok((n, url, notes, address, phone, email)) => {
                                    err = None;
                                    create_org(app, &n, url, address, phone, email, notes);
                                    app.orgs_state.new_org_modal = None;
                                }
                                Err(e) => {
                                    err = Some(e);
                                }
                            }
                        }
                    });
                });
            });
            // Write the (possibly-edited) fields + any error back.
            if let Some(f) = app.orgs_state.new_org_modal.as_mut() {
                f.name = name;
                f.mdm_url = mdm_url;
                f.notes = notes;
                f.address = address;
                f.phone = phone;
                f.email = email;
                f.error = err;
            }
        });
    if !open {
        app.orgs_state.new_org_modal = None;
    }
}

// ── configure org (identity, notes/contact, MDM removal, Wi-Fi, skip) ──────

#[derive(Debug, Clone)]
enum WifiSave {
    Keep,
    Clear,
    Set(crate::wifi::WifiConfig),
}

fn render_configure_org(ui: &mut Ui, app: &mut App) {
    let Some(snapshot) = app.orgs_state.configure_org.clone() else {
        return;
    };
    let mut open = true;
    let mut form = snapshot;
    theme::modal_backdrop(ui.ctx());
    egui::Window::new(format!("Configure — {}", form.org_name))
        .collapsible(false)
        .resizable(true)
        .default_size(egui::vec2(560.0, 560.0))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .open(&mut open)
        .frame(modal_frame())
        .show(ui.ctx(), |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Name").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut form.org_name)
                        .hint_text(theme::hint("Acme Corp"))
                        .desired_width(f32::INFINITY),
                );
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("MDM URL").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut form.mdm_url)
                        .hint_text(theme::hint("https://mdm.example.com/mdm"))
                        .desired_width(f32::INFINITY),
                );
            });
            ui.add_space(10.0);
            ui.label(RichText::new("Notes").strong());
            ui.add(
                egui::TextEdit::multiline(&mut form.notes)
                    .hint_text(theme::hint("Anything the next operator should know"))
                    .desired_width(f32::INFINITY)
                    .desired_rows(3),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Address").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut form.address)
                        .hint_text(theme::hint("123 Main St"))
                        .desired_width(f32::INFINITY),
                );
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Phone").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut form.phone)
                        .hint_text(theme::hint("555-1212"))
                        .desired_width(f32::INFINITY),
                );
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Email").color(theme::FG_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut form.email)
                        .hint_text(theme::hint("it@example.com"))
                        .desired_width(f32::INFINITY),
                );
            });
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);
            ui.checkbox(
                &mut form.mdm_unremovable,
                "MDM enrollment cannot be removed from the device",
            );
            ui.label(
                RichText::new(
                    "Installs the MDM payload with removal disallowed \
                     (PayloadRemovalDisallowed).",
                )
                .color(theme::FG_MUTED)
                .size(12.0),
            );
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);
            ui.label(RichText::new("Managed Wi-Fi").strong());
            if let Some(ssid) = &form.existing_wifi_ssid {
                ui.label(
                    RichText::new(format!("Current profile: {ssid}"))
                        .color(theme::FG_MUTED)
                        .size(12.0),
                );
            } else {
                ui.label(
                    RichText::new("No Wi-Fi profile configured")
                        .color(theme::FG_MUTED)
                        .size(12.0),
                );
            }
            ui.add_space(6.0);
            ui.checkbox(&mut form.clear_wifi, "Remove the current Wi-Fi profile");
            ui.add_enabled_ui(!form.clear_wifi, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("SSID").color(theme::FG_MUTED));
                    ui.add(
                        egui::TextEdit::singleline(&mut form.wifi_ssid)
                            .hint_text(theme::hint("example_wlan"))
                            .desired_width(260.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Password").color(theme::FG_MUTED));
                    ui.add(
                        egui::TextEdit::singleline(&mut form.wifi_password)
                            .password(true)
                            .desired_width(260.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Encryption").color(theme::FG_MUTED));
                    egui::ComboBox::from_id_salt("wifi-encryption")
                        .selected_text(form.wifi_encryption.clone())
                        .show_ui(ui, |ui| {
                            for option in ["WPA", "WPA2", "WPA3", "WEP", "None"] {
                                ui.selectable_value(
                                    &mut form.wifi_encryption,
                                    option.to_string(),
                                    option,
                                );
                            }
                        });
                });
                if secondary_button(ui, "Load .mobileconfig…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_title("Managed Wi-Fi .mobileconfig")
                        .add_filter("mobileconfig", &["mobileconfig", "plist"])
                        .pick_file()
                    {
                        match std::fs::read(&path) {
                            Ok(bytes) if !bytes.is_empty() => {
                                if plist::from_bytes::<plist::Value>(&bytes).is_ok()
                                    && !crate::wifi::is_managed_wifi_profile(&bytes)
                                {
                                    form.error = Some(
                                        "that plist has no com.apple.wifi.managed payload".into(),
                                    );
                                } else {
                                    form.wifi_profile_name =
                                        path.file_name().map(|n| n.to_string_lossy().to_string());
                                    form.wifi_profile = Some(bytes);
                                    form.error = None;
                                }
                            }
                            Ok(_) => form.error = Some("the selected profile is empty".into()),
                            Err(error) => form.error = Some(error.to_string()),
                        }
                    }
                }
                if let Some(name) = &form.wifi_profile_name {
                    ui.label(
                        RichText::new(format!("Loaded: {name}"))
                            .color(theme::SUCCESS)
                            .size(12.0),
                    );
                }
            });
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Setup Assistant skip panes").strong());
                if secondary_button(ui, "Minimal").clicked() {
                    if let Some(preset) = crate::skip_setup::preset("minimal") {
                        form.skip_panes = preset.iter().map(|p| (*p).to_string()).collect();
                    }
                }
                if secondary_button(ui, "Standard").clicked() {
                    if let Some(preset) = crate::skip_setup::preset("standard") {
                        form.skip_panes = preset.iter().map(|p| (*p).to_string()).collect();
                    }
                }
                if secondary_button(ui, "All").clicked() {
                    if let Some(preset) = crate::skip_setup::preset("all") {
                        form.skip_panes = preset.iter().map(|p| (*p).to_string()).collect();
                    }
                }
                if secondary_button(ui, "None").clicked() {
                    form.skip_panes.clear();
                }
            });
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .max_height(210.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("skip-pane-grid")
                        .num_columns(2)
                        .spacing([18.0, 2.0])
                        .show(ui, |ui| {
                            let mut column = 0;
                            for pane in crate::skip_setup::known_names() {
                                if *pane == "all" {
                                    continue;
                                }
                                let mut checked = form.skip_panes.iter().any(|p| p == pane);
                                if ui.checkbox(&mut checked, *pane).changed() {
                                    if checked {
                                        form.skip_panes.push((*pane).to_string());
                                    } else {
                                        form.skip_panes.retain(|p| p != pane);
                                    }
                                }
                                column += 1;
                                if column % 2 == 0 {
                                    ui.end_row();
                                }
                            }
                            if column % 2 != 0 {
                                ui.end_row();
                            }
                        });
                });
            if let Some(error) = &form.error {
                ui.add_space(8.0);
                ui.colored_label(theme::ERROR, error);
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if secondary_button(ui, "Cancel").clicked() {
                    app.orgs_state.configure_org = None;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_button(ui, "Save").clicked() {
                        form.error = None;
                        let identity = match form.validated_identity() {
                            Ok(v) => Some(v),
                            Err(error) => {
                                form.error = Some(error);
                                None
                            }
                        };
                        let notes_patch = match form.validated_notes() {
                            Ok(notes) => Some(notes),
                            Err(error) => {
                                form.error = Some(error);
                                None
                            }
                        };
                        let wifi = if form.clear_wifi {
                            WifiSave::Clear
                        } else if let Some(bytes) = form.wifi_profile.clone() {
                            WifiSave::Set(crate::wifi::WifiConfig::from_profile_bytes(&bytes))
                        } else if !form.wifi_ssid.trim().is_empty() {
                            match crate::wifi::WifiConfig::from_credentials(
                                &form.org_name,
                                &form.wifi_ssid,
                                &form.wifi_password,
                                &form.wifi_encryption,
                            ) {
                                Ok(config) => WifiSave::Set(config),
                                Err(error) => {
                                    form.error = Some(error.to_string());
                                    WifiSave::Keep
                                }
                            }
                        } else {
                            WifiSave::Keep
                        };
                        if form.error.is_none() {
                            // `identity` is `Some` whenever `error` is
                            // `None` (the match above is the only writer
                            // of both); the fallback keeps the org's
                            // current values rather than unwrapping.
                            let (name, url) = identity.unwrap_or_else(|| {
                                (
                                    form.org_name.clone(),
                                    Url::parse(&form.mdm_url).unwrap_or_else(|_| {
                                        Url::parse("https://invalid.example/mdm")
                                            .expect("static URL parses")
                                    }),
                                )
                            });
                            let (address, phone, email) = form.validated_contact();
                            if let Some(id) = form.org_id {
                                spawn_save_org_config(
                                    app,
                                    id,
                                    name,
                                    url,
                                    form.skip_panes.clone(),
                                    notes_patch.flatten(),
                                    address,
                                    phone,
                                    email,
                                    form.mdm_unremovable,
                                    wifi,
                                );
                            }
                            app.orgs_state.configure_org = None;
                        }
                    }
                });
            });
        });
    if !open {
        app.orgs_state.configure_org = None;
    } else if app.orgs_state.configure_org.is_some() {
        app.orgs_state.configure_org = Some(form);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_save_org_config(
    app: &mut App,
    id: Uuid,
    name: String,
    mdm_url: Url,
    skip_panes: Vec<String>,
    notes: Option<String>,
    address: Option<Option<String>>,
    phone: Option<Option<String>>,
    email: Option<Option<String>>,
    mdm_unremovable: bool,
    wifi: WifiSave,
) {
    let store = app.store.clone();
    let tx = app.tx.clone();
    // The toast names the org after the save, so the name must survive
    // the blocking closure that moves it into the patch.
    let toast_name = name.clone();
    app.spawn(async move {
        let res = tokio::task::spawn_blocking(move || {
            save_org_config(
                &store,
                id,
                name,
                mdm_url,
                skip_panes,
                notes,
                address,
                phone,
                email,
                mdm_unremovable,
                wifi,
            )
        })
        .await;
        match res {
            Ok(Ok(())) => {
                let _ = tx.send(AppMessage::OrgMutated(Ok(OrgMutation {
                    verb: "configured",
                    org_name: toast_name,
                })));
            }
            Ok(Err(error)) => {
                let _ = tx.send(AppMessage::BackgroundError(format!(
                    "configure org: {error}"
                )));
            }
            Err(error) => {
                let _ = tx.send(AppMessage::BackgroundError(format!(
                    "configure org: {error}"
                )));
            }
        }
    });
}

/// Write the Wi-Fi companion before the org JSON so a Wi-Fi failure
/// leaves the org record untouched instead of reporting total failure
/// after the JSON already changed.
#[allow(clippy::too_many_arguments)]
fn save_org_config(
    store: &OrgStore,
    id: Uuid,
    name: String,
    mdm_url: Url,
    skip_panes: Vec<String>,
    notes: Option<String>,
    address: Option<Option<String>>,
    phone: Option<Option<String>>,
    email: Option<Option<String>>,
    mdm_unremovable: bool,
    wifi: WifiSave,
) -> Result<(), String> {
    match wifi {
        WifiSave::Keep => {}
        WifiSave::Clear => {
            store.remove_wifi(id).map_err(|e| e.to_string())?;
        }
        WifiSave::Set(config) => {
            store.store_wifi(id, &config).map_err(|e| e.to_string())?;
        }
    }
    store
        .update(
            id,
            crate::org::OrgPatch {
                name: Some(name),
                mdm_url: Some(mdm_url),
                skip_setup_panes: Some(skip_panes),
                notes: Some(notes),
                address,
                phone,
                email,
                mdm_unremovable: Some(mdm_unremovable),
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn render_view_certs(ui: &mut Ui, app: &mut App, id: Uuid) {
    let mut open = true;
    let title = format!(
        "Certs — {}",
        app.orgs
            .iter()
            .find(|o| o.id == id)
            .map(|o| o.name.as_str())
            .unwrap_or("?")
    );
    egui::Window::new(title)
        .collapsible(true)
        .resizable(true)
        .default_size(egui::vec2(560.0, 320.0))
        .open(&mut open)
        .frame(modal_frame())
        .show(ui.ctx(), |ui| {
            let Some(org) = app.orgs.iter().find(|o| o.id == id) else {
                ui.colored_label(theme::ERROR, "org not found");
                return;
            };
            let Some(chain) = &org.supervision_chain else {
                ui.colored_label(theme::WARNING, "no supervision chain yet");
                ui.label("Run `enroll init` or click 'Generate cert chain' on the card.");
                return;
            };
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("certs-grid")
                        .num_columns(2)
                        .spacing([16.0, 6.0])
                        .min_col_width(140.0)
                        .max_col_width((ui.available_width() - 150.0).max(180.0))
                        .show(ui, |ui| {
                            kv(ui, "Root cert", chain.root_path.display().to_string());
                            kv(ui, "Root FP", chain.root_fingerprint_sha256.clone());
                            kv(
                                ui,
                                "Root not after",
                                chain.root_not_after.format("%Y-%m-%d").to_string(),
                            );
                            kv(
                                ui,
                                "Intermediate cert",
                                chain.intermediate_path.display().to_string(),
                            );
                            kv(
                                ui,
                                "Intermediate FP",
                                chain.intermediate_fingerprint_sha256.clone(),
                            );
                            kv(
                                ui,
                                "Intermediate key",
                                chain.intermediate_key_path.display().to_string(),
                            );
                            kv(
                                ui,
                                "Intermediate not after",
                                chain.intermediate_not_after.format("%Y-%m-%d").to_string(),
                            );
                        });
                });
        });
    if !open {
        app.orgs_state.view_certs = None;
    }
}

fn create_org(
    app: &mut App,
    name: &str,
    url: Url,
    address: Option<String>,
    phone: Option<String>,
    email: Option<String>,
    notes: Option<String>,
) {
    let store = app.store.clone();
    let name = name.to_string();
    let tx = app.tx.clone();
    app.spawn(async move {
        let res = tokio::task::spawn_blocking(move || {
            store.create_full(&name, &url, address, phone, email, notes)
        })
        .await;
        match res {
            Ok(Ok(org)) => {
                let _ = tx.send(AppMessage::OrgMutated(Ok(OrgMutation {
                    verb: "created",
                    org_name: org.name,
                })));
            }
            Ok(Err(e)) => {
                let _ = tx.send(AppMessage::OrgMutated(Err(e.to_string())));
            }
            Err(e) => {
                let _ = tx.send(AppMessage::OrgMutated(Err(e.to_string())));
            }
        }
    });
}

// ── import (GUI: native file / directory picker via `rfd`) ──────

/// Open a native file picker, then dispatch the import on a background
/// task. The picker is synchronous; we run it on a blocking task so the
/// GUI thread stays free, and route the result through `AppMessage`.
/// Cancellation (None) is a silent no-op.
fn spawn_import_file_picker(app: &mut App) {
    let tx = app.tx.clone();
    let store = app.store.clone();
    app.spawn(async move {
        let picked = tokio::task::spawn_blocking(|| {
            rfd::FileDialog::new()
                .set_title("Import org JSON or Apple .organization")
                .add_filter("Org JSON", &["json"])
                .add_filter("Apple .organization", &["organization"])
                .pick_file()
        })
        .await;
        let path = match picked {
            Ok(Some(p)) => p,
            Ok(None) => return, // user cancelled
            Err(e) => {
                let _ = tx.send(AppMessage::BackgroundError(format!("import picker: {e}")));
                return;
            }
        };
        run_import(
            store,
            tx,
            PendingImport::new(OrgImportKind::File, path),
            IfExists::Refuse,
        );
    });
}

fn spawn_import_dir_picker(app: &mut App) {
    let tx = app.tx.clone();
    let store = app.store.clone();
    app.spawn(async move {
        let picked = tokio::task::spawn_blocking(|| {
            rfd::FileDialog::new()
                .set_title("Import org backup directory")
                .pick_folder()
        })
        .await;
        let path = match picked {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(e) => {
                let _ = tx.send(AppMessage::BackgroundError(format!(
                    "import-dir picker: {e}"
                )));
                return;
            }
        };
        run_import(
            store,
            tx,
            PendingImport::new(OrgImportKind::Dir, path),
            IfExists::Refuse,
        );
    });
}

/// Export every org to Apple `.organization` files in a folder the
/// operator picks. The picker and the PKCS#12 work both run off the UI
/// thread; the outcome comes back as one toast.
fn spawn_export_all(app: &mut App) {
    let tx = app.tx.clone();
    let store = app.store.clone();
    let orgs = app.orgs.clone();
    app.spawn(async move {
        let picked = tokio::task::spawn_blocking(|| {
            rfd::FileDialog::new()
                .set_title("Export organizations (.organization)")
                .pick_folder()
        })
        .await;
        let dir = match picked {
            Ok(Some(p)) => p,
            Ok(None) => return, // cancelled
            Err(e) => {
                let _ = tx.send(AppMessage::BackgroundError(format!("export picker: {e}")));
                return;
            }
        };
        let dest_dir = dir.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let mut exported = 0usize;
            let mut failures = Vec::new();
            for org in &orgs {
                let dest = dest_dir.join(organization_filename(&org.name, org.id));
                match export_organization(org.id, &store, &dest) {
                    Ok(_) => exported += 1,
                    Err(e) => failures.push(format!("{}: {e}", org.name)),
                }
            }
            (exported, failures)
        })
        .await;
        match outcome {
            Ok((exported, failures)) => {
                let mut text = format!(
                    "exported {} to {}",
                    crate::ui::plural(exported, "org", "orgs"),
                    dir.display()
                );
                if let Some(first) = failures.first() {
                    text.push_str(&format!("; {} failed (first: {first})", failures.len()));
                }
                let kind = if failures.is_empty() {
                    ToastKind::Success
                } else {
                    ToastKind::Warning
                };
                let _ = tx.send(AppMessage::ToastResult(kind, text));
            }
            Err(e) => {
                let _ = tx.send(AppMessage::BackgroundError(format!("export: {e}")));
            }
        }
    });
}

/// Safe destination name: no path separators from an org name, and the
/// UUID makes two orgs with the same name impossible to collide.
fn organization_filename(name: &str, id: Uuid) -> String {
    let safe: String = sanitize_filename(name).chars().take(60).collect();
    format!("{safe}-{}.organization", id.hyphenated())
}

/// Adopt whatever the operator picked into `store`.
///
/// Runs the I/O on a blocking thread and posts the result through `tx`.
/// `if_exists` is the gate: the first attempt is always
/// [`IfExists::Refuse`], so the store answers with the ids that would be
/// replaced and nothing is written; the GUI then asks, and a Yes re-runs
/// this same function with [`IfExists::Replace`]. That makes the
/// confirmation structural rather than a dialog that merely looks like
/// one — the pre-fix GUI called the store directly and overwrote an org
/// with no prompt at all.
fn run_import(
    store: Arc<OrgStore>,
    tx: crate::app::AppTx,
    pending: PendingImport,
    if_exists: IfExists,
) {
    tokio::task::spawn_blocking(move || match pending.kind {
        OrgImportKind::File => match store.import_from_file(&pending.path, if_exists) {
            Ok(org) => {
                let _ = tx.send(AppMessage::OrgMutated(Ok(OrgMutation {
                    verb: "imported",
                    org_name: org.name,
                })));
            }
            Err(OrgError::OverwriteRefused(overwrites)) => {
                let _ = tx.send(AppMessage::OrgImportNeedsConfirm(PendingImport {
                    overwrites,
                    ..pending
                }));
            }
            Err(e) => {
                let _ = tx.send(AppMessage::BackgroundError(format!("import: {e}")));
            }
        },
        OrgImportKind::Dir => match store.import_from_dir(&pending.path, if_exists) {
            Ok(orgs) => {
                if !orgs.is_empty() {
                    let names: Vec<String> = orgs.iter().map(|o| o.name.clone()).collect();
                    let _ = tx.send(AppMessage::OrgMutated(Ok(OrgMutation {
                        verb: "imported",
                        org_name: names.join(", "),
                    })));
                }
            }
            Err(OrgError::OverwriteRefused(overwrites)) => {
                let _ = tx.send(AppMessage::OrgImportNeedsConfirm(PendingImport {
                    overwrites,
                    ..pending
                }));
            }
            Err(e) => {
                let _ = tx.send(AppMessage::BackgroundError(format!("import-dir: {e}")));
            }
        },
        OrgImportKind::IosEnroll => {
            // Blocking filesystem + RSA work; already on a blocking
            // thread. The result comes back through `tx` like every
            // other mutation.
            match store.import_from_legacy_ios_enroll_any(&pending.path, if_exists) {
                Ok(report) => {
                    let summary = LegacyStoreSummary {
                        names: report.imported.iter().map(|o| o.name.clone()).collect(),
                        overwritten: report.overwritten.len(),
                        skipped: report.skipped.len(),
                        failures: report
                            .failures
                            .iter()
                            .map(|f| format!("{}: {}", f.dir.display(), f.message))
                            .collect(),
                        derived: report.derived.len(),
                    };
                    if summary.names.is_empty() {
                        let detail = summary.failures.first().cloned().unwrap_or_else(|| {
                            format!("no adoptable orgs in {}", pending.path.display())
                        });
                        let _ = tx.send(AppMessage::LegacyStoreImported(Err(detail)));
                    } else {
                        let _ = tx.send(AppMessage::LegacyStoreImported(Ok(summary)));
                    }
                }
                Err(OrgError::OverwriteRefused(overwrites)) => {
                    let _ = tx.send(AppMessage::OrgImportNeedsConfirm(PendingImport {
                        overwrites,
                        ..pending
                    }));
                }
                Err(e) => {
                    let _ = tx.send(AppMessage::LegacyStoreImported(Err(e.to_string())));
                }
            }
        }
    });
}

// ── import from ios-enroll / apple_device_cli ────────────────────

/// Adopt the orgs from the sibling `ios-enroll` (`apple_device_cli`)
/// store — the migration path off that tool.
///
/// The standard location is used without asking when it exists, since
/// that is where the Python tool always wrote; a folder picker is
/// only opened when it is missing (an install with a relocated
/// `~/.config`, or a copy of the store on another disk).
fn spawn_import_ios_enroll(app: &mut App) {
    let tx = app.tx.clone();
    let store = app.store.clone();
    app.spawn(async move {
        let default_root = crate::apple_legacy_import::default_store_root().filter(|p| p.is_dir());
        let picked = match default_root {
            Some(root) => Some(root),
            None => tokio::task::spawn_blocking(|| {
                rfd::FileDialog::new()
                    .set_title("Select the ios-enroll `orgs` directory")
                    .pick_folder()
            })
            .await
            .ok()
            .flatten(),
        };
        let Some(path) = picked else { return };
        run_import(
            store,
            tx,
            PendingImport::new(OrgImportKind::IosEnroll, path),
            IfExists::Refuse,
        );
    });
}

fn take_confirmed_delete(state: &mut OrgsState) -> Option<Uuid> {
    state.confirm_delete.close();
    state.pending_delete_id.take()
}

// ── styled button helpers ─────────────────────────────────────────

pub fn primary_button(ui: &mut Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).color(theme::BG))
        .fill(theme::ACCENT)
        .rounding(egui::Rounding::same(6.0));
    ui.add(btn)
}

pub fn secondary_button(ui: &mut Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).color(theme::FG))
        .fill(theme::PANEL)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .rounding(egui::Rounding::same(6.0));
    ui.add(btn)
}

pub fn danger_button(ui: &mut Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).color(theme::FG))
        .fill(theme::PANEL)
        .stroke(egui::Stroke::new(1.0_f32, theme::ERROR))
        .rounding(egui::Rounding::same(6.0));
    ui.add(btn)
}

pub fn modal_frame() -> egui::Frame {
    theme::panel_frame().inner_margin(egui::Margin::same(18.0))
}

// ── helpers ───────────────────────────────────────────────────────

fn sanitize_filename(s: &str) -> String {
    // One definition, shared with the profile builders and scanner. The
    // export filenames use the same rules.
    crate::app::sanitize_profile_component(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overwrite_prompt_names_every_org_it_would_replace() {
        // The GUI used to import with no prompt at all. When the store
        // refuses, this text is the entire decision surface the operator
        // gets, so it has to say which orgs and what is at risk.
        let a = Uuid::parse_str("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f").unwrap();
        let b = Uuid::parse_str("a2b8d4f1-1e3c-4a90-b6d8-7e2f9c0a3b41").unwrap();
        let pending = PendingImport {
            kind: OrgImportKind::File,
            path: std::path::PathBuf::from("/tmp/backup.json"),
            overwrites: vec![a, b],
        };
        let text = pending.overwrite_summary();
        assert!(text.contains("2 orgs"), "got: {text}");
        assert!(text.contains(&a.hyphenated().to_string()));
        assert!(text.contains(&b.hyphenated().to_string()));
        assert!(text.contains("supervision"), "name what is at risk: {text}");
    }

    #[test]
    fn organization_filename_cannot_escape_the_export_directory() {
        let id = Uuid::parse_str("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f").unwrap();
        let name = organization_filename("../../etc/passwd", id);
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));
        assert!(name.ends_with(&format!("-{}.organization", id.hyphenated())));
    }

    #[test]
    fn validate_rejects_empty() {
        let f = NewOrgForm {
            name: "".into(),
            mdm_url: "https://x.example/mdm".into(),
            notes: String::new(),
            address: String::new(),
            phone: String::new(),
            email: String::new(),
            error: None,
        };
        assert!(f.validate().is_err());
    }

    #[test]
    fn validate_rejects_http() {
        let f = NewOrgForm {
            name: "Acme".into(),
            mdm_url: "http://x.example/mdm".into(),
            notes: String::new(),
            address: String::new(),
            phone: String::new(),
            email: String::new(),
            error: None,
        };
        assert!(f.validate().is_err());
    }

    #[test]
    fn validate_accepts_https() {
        let f = NewOrgForm {
            name: "Acme".into(),
            mdm_url: "https://mdm.acme.example/mdm".into(),
            notes: String::new(),
            address: String::new(),
            phone: String::new(),
            email: String::new(),
            error: None,
        };
        let (n, u, notes, a, ph, e) = f.validate().unwrap();
        assert_eq!(n, "Acme");
        assert_eq!(u.scheme(), "https");
        assert_eq!(notes, None, "empty notes must store nothing");
        assert_eq!(a, None, "empty address must store nothing");
        assert_eq!(ph, None, "empty phone must store nothing");
        assert_eq!(e, None, "empty email must store nothing");
    }

    #[test]
    fn validate_trims_notes_and_drops_empty() {
        let f = NewOrgForm {
            name: "Acme".into(),
            mdm_url: "https://mdm.acme.example/mdm".into(),
            notes: "  call before Monday  ".into(),
            address: String::new(),
            phone: String::new(),
            email: String::new(),
            error: None,
        };
        let (_, _, notes, ..) = f.validate().unwrap();
        assert_eq!(notes.as_deref(), Some("call before Monday"));

        let f = NewOrgForm {
            name: "Acme".into(),
            mdm_url: "https://mdm.acme.example/mdm".into(),
            notes: "   ".into(),
            address: String::new(),
            phone: String::new(),
            email: String::new(),
            error: None,
        };
        let (_, _, notes, ..) = f.validate().unwrap();
        assert_eq!(notes, None, "whitespace-only notes must store nothing");
    }

    #[test]
    fn validate_rejects_notes_over_the_2000_char_cap() {
        let f = NewOrgForm {
            name: "Acme".into(),
            mdm_url: "https://mdm.acme.example/mdm".into(),
            notes: "x".repeat(2001),
            address: String::new(),
            phone: String::new(),
            email: String::new(),
            error: None,
        };
        let err = f.validate().unwrap_err();
        assert!(err.contains("2000"), "the refusal must name the cap: {err}");

        // Exactly at the cap is fine.
        let f = NewOrgForm {
            name: "Acme".into(),
            mdm_url: "https://mdm.acme.example/mdm".into(),
            notes: "x".repeat(2000),
            address: String::new(),
            phone: String::new(),
            email: String::new(),
            error: None,
        };
        assert!(f.validate().is_ok());
    }

    /// Contact fields validate under the store's rules at creation
    /// too: trimmed, empty stores nothing, no cap (unlike notes).
    #[test]
    fn validate_trims_contact_and_drops_empty() {
        let f = NewOrgForm {
            name: "Acme".into(),
            mdm_url: "https://mdm.acme.example/mdm".into(),
            notes: String::new(),
            address: "  123 Main St  ".into(),
            phone: "   ".into(),
            email: "  it@example.com ".into(),
            error: None,
        };
        let (_, _, _, a, ph, e) = f.validate().unwrap();
        assert_eq!(a.as_deref(), Some("123 Main St"));
        assert_eq!(ph, None, "whitespace-only phone must store nothing");
        assert_eq!(e.as_deref(), Some("it@example.com"));
    }

    #[test]
    fn sanitize_filename_replaces() {
        assert_eq!(sanitize_filename("Acme Corp!"), "Acme-Corp-");
        assert_eq!(sanitize_filename("good_name-1"), "good_name-1");
    }

    /// The Configure form must seed its notes field from the org (the
    /// modal is how an operator reads back what the New-org form or the
    /// CLI stored), and `validated_notes` must apply the CLI's rules:
    /// trimmed, empty clears, over-cap refused before any write.
    #[test]
    fn configure_notes_seed_from_org_and_validate_like_the_cli() {
        let org = crate::org::Org {
            id: Uuid::new_v4(),
            name: "Acme".into(),
            mdm_url: url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: Some("call before Monday".into()),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let form = ConfigureOrgForm::empty_for(&org);
        assert_eq!(form.notes, "call before Monday", "seeded from the org");

        // Unchanged notes round-trip.
        assert_eq!(
            form.validated_notes().unwrap().as_deref(),
            Some("call before Monday")
        );

        // Clearing the field clears the stored notes (empty -> None).
        let form = ConfigureOrgForm {
            notes: "   ".into(),
            ..form
        };
        assert_eq!(form.validated_notes().unwrap(), None);

        // Over the 2000-char cap is refused, naming the cap.
        let form = ConfigureOrgForm {
            notes: "x".repeat(2001),
            ..form
        };
        let err = form.validated_notes().unwrap_err();
        assert!(err.contains("2000"), "the refusal must name the cap: {err}");
    }

    /// `mdm_unremovable` must seed from the org and stay editable:
    /// it is the one security-relevant org flag the CLI could set
    /// (`org update --mdm-unremovable`) with no GUI control, so a
    /// GUI-only operator could not make MDM non-removable at all.
    #[test]
    fn configure_mdm_unremovable_seeds_from_the_org() {
        let mut org = crate::org::Org {
            id: Uuid::new_v4(),
            name: "Acme".into(),
            mdm_url: url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: true,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let form = ConfigureOrgForm::empty_for(&org);
        assert!(form.mdm_unremovable, "seeded from the org");

        org.mdm_unremovable = false;
        let form = ConfigureOrgForm::empty_for(&org);
        assert!(
            !form.mdm_unremovable,
            "an org without the flag seeds unchecked"
        );
    }

    /// Contact fields seed from the org and validate under the
    /// store's rules (trim, empty clears, no cap) — the CLI-only
    /// fields since the org model shipped them, now editable in
    /// Configure like notes and mdm_unremovable before them.
    #[test]
    fn configure_contact_seeds_from_the_org_and_trims_to_clear() {
        let org = crate::org::Org {
            id: Uuid::new_v4(),
            name: "Acme".into(),
            mdm_url: url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: Some("123 Main St".into()),
            phone: Some("555-1212".into()),
            email: Some("it@example.com".into()),
            mdm_profile_base64: None,
            notes: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let form = ConfigureOrgForm::empty_for(&org);
        assert_eq!(form.address, "123 Main St", "seeded from the org");
        assert_eq!(form.phone, "555-1212");
        assert_eq!(form.email, "it@example.com");

        let (a, ph, e) = form.validated_contact();
        assert_eq!(a.flatten().as_deref(), Some("123 Main St"));
        assert_eq!(ph.flatten().as_deref(), Some("555-1212"));
        assert_eq!(e.flatten().as_deref(), Some("it@example.com"));

        // Whitespace-only clears; padded values trim.
        let form = ConfigureOrgForm {
            address: "   ".into(),
            phone: "  555-9999  ".into(),
            email: String::new(),
            ..form
        };
        let (a, ph, e) = form.validated_contact();
        assert_eq!(a, Some(None), "empty clears the stored address");
        assert_eq!(ph.flatten().as_deref(), Some("555-9999"));
        assert_eq!(e, Some(None), "empty clears the stored email");
    }

    /// Identity fields seed from the org and validate under the
    /// store's rules (name non-empty, ≤200 chars trimmed; https URL)
    /// before Save writes anything — the vendor-profile URL guard
    /// itself stays in `OrgStore::update` and surfaces as a
    /// background error.
    #[test]
    fn configure_identity_seeds_from_the_org_and_validates_like_the_store() {
        let org = crate::org::Org {
            id: Uuid::new_v4(),
            name: "Acme Corp".into(),
            mdm_url: url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let form = ConfigureOrgForm::empty_for(&org);
        assert_eq!(form.org_name, "Acme Corp", "seeded from the org");
        assert_eq!(form.mdm_url, "https://mdm.example.com/mdm");

        // Unchanged identity round-trips.
        let (name, url) = form.validated_identity().unwrap();
        assert_eq!(name, "Acme Corp");
        assert_eq!(url.as_str(), "https://mdm.example.com/mdm");

        // Trimmed rename is accepted.
        let form = ConfigureOrgForm {
            org_name: "  New Name  ".into(),
            ..form
        };
        let (name, _) = form.validated_identity().unwrap();
        assert_eq!(name, "New Name");

        // Empty name refused.
        let form = ConfigureOrgForm {
            org_name: "   ".into(),
            ..form
        };
        assert!(form.validated_identity().is_err());

        // Over-cap name refused, naming the cap.
        let form = ConfigureOrgForm {
            org_name: "x".repeat(201),
            ..form
        };
        let err = form.validated_identity().unwrap_err();
        assert!(err.contains("200"), "the refusal must name the cap: {err}");

        // Non-https URL refused (the same rule NewOrgForm enforces).
        let form = ConfigureOrgForm {
            org_name: "Acme".into(),
            mdm_url: "http://mdm.example.com/mdm".into(),
            ..form
        };
        let err = form.validated_identity().unwrap_err();
        assert!(err.contains("https"), "the refusal must name https: {err}");
    }

    #[test]
    fn delete_confirm_deletes_the_stashed_org_not_a_uuid_in_the_body() {
        let a = Uuid::parse_str("7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f").unwrap();
        let b = Uuid::parse_str("a2b8d4f1-1e3c-4a90-b6d8-7e2f9c0a3b41").unwrap();
        let mut state = OrgsState {
            pending_delete_id: Some(a),
            ..Default::default()
        };
        state.confirm_delete.open(
            ConfirmRequest::new(
                "Delete Acme?",
                format!("Deletes org Evil\norg_id={}", b.hyphenated()),
            )
            .danger(),
        );
        state.confirm_delete.outcome = ConfirmOutcome::Yes;
        assert_eq!(take_confirmed_delete(&mut state), Some(a));
        assert!(!state.confirm_delete.is_open());
        assert_eq!(state.pending_delete_id, None);
    }

    #[test]
    fn a_wifi_failure_leaves_the_org_json_untouched() {
        let (_tmp, store, org) = sealed_store();
        // A directory where the Wi-Fi companion belongs makes remove_wifi fail.
        std::fs::create_dir_all(store.wifi_path_for(org.id)).unwrap();
        let res = save_org_config(
            &store,
            org.id,
            "Renamed".into(),
            Url::parse("https://mdm.acme.example/mdm").unwrap(),
            vec![],
            None,
            None,
            None,
            None,
            false,
            WifiSave::Clear,
        );
        assert!(res.is_err(), "the wifi failure must be reported");
        assert_eq!(
            store.get(org.id).unwrap().name,
            "Acme Corp",
            "the org JSON must not change when the Wi-Fi write fails first"
        );
    }

    fn sealed_store() -> (tempfile::TempDir, OrgStore, Org) {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme Corp",
                &Url::parse("https://mdm.acme.example/mdm").unwrap(),
            )
            .unwrap();
        (tmp, store, org)
    }

    /// The GUI's "Generate cert chain" must bind the cert to the org it is
    /// generated for.
    ///
    /// The old call left `KeychainOpts::org_id` at its `Uuid::nil()` default,
    /// so the CN said `… (00000000-0000-0000-0000-000000000000)` and the
    /// legacy import path derived one shared constant id for every
    /// GUI-created org.
    #[test]
    fn a_generated_chain_is_bound_to_the_org() {
        use der::DecodePem;

        let (_tmp, store, org) = sealed_store();
        let installed = regenerate_supervision_chain(&store, org.id).expect("chain installed");
        let chain = installed.supervision_chain.expect("supervision chain");

        let pem = std::fs::read(&chain.root_path).expect("root.pem");
        let cert = x509_cert::Certificate::from_pem(&pem).expect("parse root.pem");
        let common_name = cert
            .tbs_certificate()
            .subject()
            .common_name()
            .expect("subject readable")
            .expect("a subject CN");
        let cn = common_name.value();
        assert!(cn.contains("Acme Corp"), "CN lost the org name: {cn}");
        assert!(
            cn.contains(&org.id.hyphenated().to_string()),
            "CN is not bound to the org id: {cn}"
        );
        assert!(
            !cn.contains(&Uuid::nil().hyphenated().to_string()),
            "CN still carries the nil UUID: {cn}"
        );
    }

    /// A failure while installing the new chain (here: the org JSON cannot
    /// be written) must leave the previous chain byte-identical and the JSON
    /// consistent — the state `OrgStore::list` silently skips otherwise.
    #[cfg(unix)]
    #[test]
    fn a_failed_chain_install_restores_the_previous_chain() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, store, org) = sealed_store();
        let installed = regenerate_supervision_chain(&store, org.id).expect("first chain");
        let chain = installed.supervision_chain.clone().expect("chain");
        let before = std::fs::read(&chain.root_path).expect("root.pem");
        let before_fp = chain.root_fingerprint_sha256.clone();

        // Make only the org-JSON directory unwritable. Generation and the
        // chain install itself still succeed; the JSON write then fails and
        // `save_with_new_chain` must roll the chain back.
        let orgs_dir = store.config_dir().join("orgs");
        let original = std::fs::metadata(&orgs_dir).unwrap().permissions();
        std::fs::set_permissions(&orgs_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = regenerate_supervision_chain(&store, org.id);
        std::fs::set_permissions(&orgs_dir, original).unwrap();

        assert!(
            failed.is_err(),
            "the JSON write must fail while orgs/ is read-only"
        );
        assert_eq!(
            std::fs::read(&chain.root_path).expect("root.pem after rollback"),
            before,
            "the previous chain must be restored byte-for-byte"
        );
        let reloaded = store.get(org.id).expect("the org must still be loadable");
        assert_eq!(
            reloaded
                .supervision_chain
                .expect("chain after rollback")
                .root_fingerprint_sha256,
            before_fp,
            "the JSON and files must still agree"
        );

        // No staging or backup directories left behind.
        let leftovers: Vec<String> = std::fs::read_dir(store.supervision_dir())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "leftover staging dirs: {leftovers:?}");
    }

    #[test]
    fn summarize_chains_counts() {
        use chrono::Utc;
        let o1 = Org {
            id: Uuid::new_v4(),
            name: "A".into(),
            mdm_url: Url::parse("https://a.example/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            notes: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let o2 = o1.clone();
        assert_eq!(summarize_chains(&[o1, o2]), "0 ready, 2 pending");
    }
}
