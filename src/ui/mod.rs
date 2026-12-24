//! egui screen panels (Phase 5).
//!
//! Each screen exposes a `show(ctx, app)` function (or, for inner panels,
//! a `show(ui, app)`). The screens are thin shells — they read state from
//! the [`crate::app::App`] struct and dispatch actions through the
//! `AppMessage` channel; the heavy lifting (device enumeration, org
//! persistence, enrollment orchestration) lives in the backend modules.
//!
//! Modules:
//! - [`theme`]   — design tokens + style installer
//! - [`toast`]   — transient notifications
//! - [`confirm`] — generic Yes/No modal
//! - [`empty`]   — empty-state placeholders
//! - [`devices`] / [`orgs`] / [`enrollment`] / [`profiles`] / [`about`]
//!   — the five screens

pub mod about;
pub mod confirm;
pub mod devices;
pub mod empty;
pub mod enrollment;
pub mod firmware;
pub mod orgs;
pub mod profiles;
pub mod theme;
pub mod toast;

#[cfg(test)]
mod layout_overflow_tests;

/// Format a count with the right noun form: `1 org`, `2 orgs`.
pub(crate) fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Uppercase monospace header label on a darker strip, used by the
/// table screens. Keeps the header visually separate from striped rows.
pub(crate) fn table_header_label(ui: &mut eframe::egui::Ui, label: &str) {
    let rect = ui.max_rect();
    ui.painter().rect_filled(rect, 0.0, theme::BG);
    ui.painter().hline(
        rect.x_range(),
        rect.bottom(),
        eframe::egui::Stroke::new(1.0_f32, theme::BORDER),
    );
    ui.label(
        eframe::egui::RichText::new(label)
            .monospace()
            .size(11.0)
            .strong()
            .color(theme::FG),
    );
}

#[cfg(test)]
mod tests {
    use super::plural;

    #[test]
    fn plural_uses_the_singular_for_one() {
        assert_eq!(plural(0, "org", "orgs"), "0 orgs");
        assert_eq!(plural(1, "org", "orgs"), "1 org");
        assert_eq!(plural(2, "org", "orgs"), "2 orgs");
    }
}
