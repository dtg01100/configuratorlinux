//! Empty-state placeholders for every screen.
//!
//! Each screen has a "no data yet" variant. Per `docs/flows/README.md` §0.1
//! and `docs/ui/empty-states.html`:
//!
//! - Devices:    "No devices connected. Plug in an iOS device."
//! - Orgs:       "No orgs yet. Click + New org to get started."
//! - Enrollment: "Pick an org and connect a device to begin."
//! - Profiles:   "Build a profile from the Orgs screen first."
//!
//! [`card`] renders any of these inside the given `Ui` so each screen
//! can switch on `is_empty()` at the top of its render function.

use eframe::egui::{self, RichText, Ui};

use crate::ui::theme::FG_DIM;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyKind {
    Devices,
    Orgs,
    Enrollment,
    Profiles,
}

impl EmptyKind {
    #[cfg(test)]
    pub fn eyebrow(self) -> &'static str {
        match self {
            EmptyKind::Devices => "Workbench",
            EmptyKind::Orgs => "Tenants",
            EmptyKind::Enrollment => "Run",
            EmptyKind::Profiles => "Artifacts",
        }
    }

    #[cfg(test)]
    pub fn title(self) -> &'static str {
        match self {
            EmptyKind::Devices => "Connected devices",
            EmptyKind::Orgs => "Organizations",
            EmptyKind::Enrollment => "Supervised enrollment",
            EmptyKind::Profiles => "Profiles",
        }
    }

    #[cfg(test)]
    pub fn subtitle(self) -> &'static str {
        match self {
            EmptyKind::Devices => "Devices seen over usbmuxd. Pair before you can supervise or push a profile.",
            EmptyKind::Orgs => "Each org owns its UUID and its supervision cert chain. Reinstalling the tool does not rotate identity.",
            EmptyKind::Enrollment => "Pair → push supervision cert → push .mobileconfig → verify supervised state. Per device.",
            EmptyKind::Profiles => "Generated .mobileconfig files. Each is tied to an org and includes an MDM payload.",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            EmptyKind::Devices => "No devices connected. Plug in an iOS device.",
            EmptyKind::Orgs => "No orgs yet. Click + New org to get started.",
            EmptyKind::Enrollment => "Pick an org and connect a device to begin.",
            EmptyKind::Profiles => "Build a profile from the Orgs screen first.",
        }
    }
}

/// Render just the empty-state card, without repeating the screen header.
/// Returns `true` if the optional call-to-action button was clicked.
pub fn card(ui: &mut Ui, kind: EmptyKind, cta_label: Option<&str>) -> bool {
    let desired = egui::vec2(ui.available_width().min(640.0), 140.0);
    let (rect, _resp) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, egui::Rounding::same(10.0), crate::ui::theme::PANEL);
    painter.rect_stroke(
        rect,
        egui::Rounding::same(10.0),
        egui::Stroke::new(1.0_f32, crate::ui::theme::BORDER),
    );
    // Center the message + (optional) button.
    let mut clicked = false;
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::vec2(16.0, 16.0)))
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    child.vertical_centered(|ui| {
        ui.add_space(20.0);
        ui.label(RichText::new(kind.message()).color(FG_DIM).size(15.0));
        if let Some(label) = cta_label {
            ui.add_space(14.0);
            let btn = egui::Button::new(RichText::new(label).color(crate::ui::theme::BG))
                .fill(crate::ui::theme::ACCENT)
                .rounding(egui::Rounding::same(6.0));
            if ui.add(btn).clicked() {
                clicked = true;
            }
        }
    });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_kinds_have_copy() {
        for k in [
            EmptyKind::Devices,
            EmptyKind::Orgs,
            EmptyKind::Enrollment,
            EmptyKind::Profiles,
        ] {
            assert!(!k.title().is_empty());
            assert!(!k.subtitle().is_empty());
            assert!(!k.message().is_empty());
            assert!(!k.eyebrow().is_empty());
        }
    }
}
