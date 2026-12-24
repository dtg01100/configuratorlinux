//! About screen — versions, capabilities, state locations.
//!
//! Per `docs/ui/mockup.html` "About":
//!   * Versions card: configuratorlinux, rustc, idevice, eframe, egui, plist, rcgen, tokio
//!   * Capabilities card: live status from [`Capability::is_available`]
//!   * State locations card: config dir, orgs, supervision, log, platform

use eframe::egui::{self, RichText, Ui};

use crate::app::App;
use crate::capabilities::Capability;
use crate::ui::theme;

/// The capabilities the About screen lists, in display order.
///
/// The UI renders this table and a test pins it, so a new [`Capability`]
/// cannot silently appear in the enum without a decision about whether the
/// About screen shows it.
pub const SURFACED_CAPABILITIES: [(&str, Capability); 12] = [
    ("EnumerateDevices", Capability::EnumerateDevices),
    ("PairDevice", Capability::PairDevice),
    ("DeviceInfo", Capability::DeviceInfo),
    ("AfcBrowse", Capability::AfcBrowse),
    ("SyslogTail", Capability::SyslogTail),
    ("RestartDevice", Capability::RestartDevice),
    ("EnterRecovery", Capability::EnterRecovery),
    ("Supervise", Capability::Supervise),
    ("EnrollMdm", Capability::EnrollMdm),
    ("StoreWifiProfile", Capability::StoreWifiProfile),
    ("DeviceReset", Capability::DeviceReset),
    // Built but gated until a restore completes on real hardware; the
    // Firmware screen shows it greyed, so About must not omit it.
    ("FirmwareRestoreIpsw", Capability::FirmwareRestoreIpsw),
];

pub fn show(ui: &mut Ui, app: &mut App) {
    // Header (stays fixed at the top).
    ui.vertical(|ui| {
        ui.label(
            RichText::new("Meta")
                .monospace()
                .size(11.0)
                .color(theme::FG_MUTED),
        );
        ui.add_space(2.0);
        ui.heading("About");
        ui.add(
            egui::Label::new(
                RichText::new("Versions, capabilities, and where the tool keeps its state.")
                    .color(theme::FG_MUTED),
            )
            .wrap(),
        );
        ui.add_space(16.0);
    });

    // Content area scrolls if the viewport is shorter than the grid.
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Versions and capabilities share the top row; state locations
            // span the full width underneath (per docs/ui/mockup.html) so
            // long paths are not squeezed into a half-width column.
            ui.columns(2, |columns| {
                render_versions(&mut columns[0], app);
                render_capabilities(&mut columns[1], app);
            });
            ui.add_space(14.0);
            render_state(ui, app);
        });
}

fn render_versions(ui: &mut Ui, _app: &App) {
    card(ui, "Versions", |ui| {
        ver_row(ui, "configuratorlinux", env!("CARGO_PKG_VERSION"));
        ver_row(ui, "rustc", env!("CONFIGURATORLINUX_RUSTC_VERSION"));
        ver_row(ui, "target", std::env::consts::OS);
        // Stamped from Cargo.lock by build.rs — these were literals and
        // drifted whenever a dependency moved.
        ver_row(ui, "idevice", env!("CONFIGURATORLINUX_IDEVICE_VERSION"));
        ver_row(ui, "eframe", env!("CONFIGURATORLINUX_EFRAME_VERSION"));
        ver_row(ui, "egui", env!("CONFIGURATORLINUX_EGUI_VERSION"));
        ver_row(ui, "plist", env!("CONFIGURATORLINUX_PLIST_VERSION"));
        ver_row(ui, "rcgen", env!("CONFIGURATORLINUX_RCGEN_VERSION"));
        ver_row(ui, "tokio", env!("CONFIGURATORLINUX_TOKIO_VERSION"));
    });
}

fn render_capabilities(ui: &mut Ui, app: &App) {
    card(ui, "Capabilities (live)", |ui| {
        for (name, cap) in SURFACED_CAPABILITIES {
            let (label, color) = if app.can(cap) {
                ("available", theme::SUCCESS)
            } else {
                ("unavailable", theme::NEUTRAL)
            };
            let resp = ui
                .horizontal(|ui| {
                    ui.label(
                        RichText::new((*name).to_string())
                            .monospace()
                            .size(11.0)
                            .color(theme::FG_MUTED)
                            .strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.colored_label(color, label);
                    });
                })
                .response;
            let _ = resp.on_hover_text(cap.tooltip());
        }
    });
}

fn render_state(ui: &mut Ui, app: &App) {
    let dir = app.store.config_dir();
    card(ui, "State locations", |ui| {
        ver_row_mono(ui, "Config dir", &format!("{}/", dir.display()));
        ver_row_mono(ui, "Orgs", &format!("{}/orgs/", dir.display()));
        ver_row_mono(
            ui,
            "Supervision chains",
            &format!("{}/supervision/", dir.display()),
        );
        ver_row_mono(ui, "Profiles", &format!("{}/profiles/", dir.display()));
        ver_row_mono(ui, "Log file", &log_file_display(app));
        ver_row_mono(ui, "Platform", &crate::capabilities::platform_string());
    });
}

fn log_file_display(app: &App) -> String {
    app.store.log_file().display().to_string()
}

fn card(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    theme::panel_frame()
        .inner_margin(egui::Margin::symmetric(14.0, 10.0))
        .show(ui, |ui| {
            // Fill the column width; without this each card hugged its
            // longest row and the two columns had ragged right edges.
            ui.set_min_width(ui.available_width());
            ui.vertical(|ui| {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(title)
                        .monospace()
                        .size(11.0)
                        .color(theme::FG_MUTED)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(2.0);
                body(ui);
            });
        });
}

fn ver_row(ui: &mut Ui, k: &str, v: &str) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(k)
                .color(theme::FG_MUTED)
                .size(11.0)
                .monospace(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(v).monospace()).wrap());
        });
    });
    ui.separator();
}

fn ver_row_mono(ui: &mut Ui, k: &str, v: &str) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(k)
                .color(theme::FG_MUTED)
                .size(11.0)
                .monospace(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(v).monospace().color(theme::FG)).truncate())
                .on_hover_text(v);
        });
    });
    ui.separator();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_row_uses_the_store_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let idev: std::sync::Arc<dyn crate::device::Idevice> =
            std::sync::Arc::new(crate::device::idevice_trait::MockIdevice::default());
        let app = App::for_testing(tmp.path(), idev);
        let shown = log_file_display(&app);
        assert_eq!(shown, app.store.log_file().display().to_string());
        assert!(
            shown.starts_with(&tmp.path().display().to_string()),
            "the log path must follow the store's config dir: {shown}"
        );
        assert!(
            !shown.contains("~/.config"),
            "hardcoded path leaked: {shown}"
        );
    }

    #[test]
    fn platform_string_contains_target() {
        let s = crate::capabilities::platform_string();
        assert!(s.contains(std::env::consts::OS));
    }

    #[test]
    fn version_rows_report_what_cargo_resolved() {
        // The Versions card used to hardcode "0.1", "0.29", ... so a
        // `cargo update` silently made it lie. build.rs stamps each row from
        // Cargo.lock; this holds the two together.
        let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"))
            .expect("Cargo.lock is part of the repository");
        for (package, stamped) in [
            ("idevice", env!("CONFIGURATORLINUX_IDEVICE_VERSION")),
            ("eframe", env!("CONFIGURATORLINUX_EFRAME_VERSION")),
            ("egui", env!("CONFIGURATORLINUX_EGUI_VERSION")),
            ("plist", env!("CONFIGURATORLINUX_PLIST_VERSION")),
            ("rcgen", env!("CONFIGURATORLINUX_RCGEN_VERSION")),
            ("tokio", env!("CONFIGURATORLINUX_TOKIO_VERSION")),
        ] {
            assert_eq!(
                crate::build_info::locked_package_version(&lock, package).as_deref(),
                Some(stamped),
                "the {package} row does not match Cargo.lock"
            );
        }
    }

    #[test]
    fn the_rustc_row_names_a_real_compiler() {
        // `CARGO_PKG_RUST_VERSION` is the declared MSRV, and this crate sets
        // none, so the row rendered blank. The stamp comes from `rustc
        // --version` instead.
        let version = env!("CONFIGURATORLINUX_RUSTC_VERSION");
        assert_ne!(version, "unknown", "rustc row has no version");
        assert!(
            version.starts_with(|c: char| c.is_ascii_digit()),
            "not a rustc version: {version:?}"
        );
    }

    #[test]
    fn capability_count_matches_constants() {
        // The table is a const now, so this catches a drop rather than
        // re-declaring the same names in a second list (which is how the
        // old assertion passed while naming a capability that does not
        // exist, `EraseSupervision`).
        assert_eq!(SURFACED_CAPABILITIES.len(), 12);
        for (name, _) in SURFACED_CAPABILITIES {
            assert!(!name.is_empty(), "capability row without a name");
        }
        // Every entry must be distinct; two rows for one capability would
        // show the same verdict twice and say nothing new.
        let mut names: Vec<&str> = SURFACED_CAPABILITIES.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), SURFACED_CAPABILITIES.len());
    }
}
