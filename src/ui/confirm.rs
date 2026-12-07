//! Generic confirm modal — used for destructive actions
//! (delete org, restart device, erase supervision, etc.).
//!
//! The screen that wants confirmation owns a `ConfirmState` and calls
//! [`show_confirm`] each frame. If the user clicks Yes, the supplied
//! closure runs and the state resets to None.

use eframe::egui::{self, Color32, Context, RichText, Vec2};

use crate::ui::theme::{ACCENT, ERROR, PANEL};

/// What the user is being asked to confirm.
#[derive(Debug, Clone)]
pub struct ConfirmRequest {
    pub title: String,
    pub body: String,
    pub yes_label: String,
    pub no_label: String,
    pub danger: bool,
    /// When set, the operator must type this exact text before the Yes
    /// button takes effect. Used for the irreversible operations — an
    /// Erase orphans supervision and there is no undo, so one click on
    /// the wrong row is not an acceptable mistake.
    pub required_text: Option<String>,
}

impl ConfirmRequest {
    pub fn new(title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            body: body.into(),
            yes_label: "Confirm".into(),
            no_label: "Cancel".into(),
            danger: false,
            required_text: None,
        }
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        // Only default the label; a caller that already chose a verb must
        // keep it, whatever the builder order. This used to overwrite
        // `yes_label`, so `.yes_label("Run enrollment").danger()` produced a
        // red button reading "Delete" on the enrollment confirm — and the
        // same for "Erase device", "Replace chain" and "Overwrite".
        if self.yes_label == "Confirm" {
            self.yes_label = "Delete".into();
        }
        self
    }

    pub fn yes_label(mut self, label: impl Into<String>) -> Self {
        self.yes_label = label.into();
        self
    }

    /// Require the operator to type `text` before confirming.
    pub fn requires_typing(mut self, text: impl Into<String>) -> Self {
        self.required_text = Some(text.into());
        self
    }

    /// Whether `typed` satisfies this request's typing requirement.
    /// No requirement means anything (including nothing) satisfies it.
    pub fn typing_satisfied_by(&self, typed: &str) -> bool {
        match &self.required_text {
            Some(expected) => typed.trim() == expected,
            None => true,
        }
    }
}

/// Outcome of a confirm dialog after a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfirmOutcome {
    /// No modal is open.
    #[default]
    None,
    /// Modal is open; user hasn't decided yet.
    Pending,
    /// User clicked Yes.
    Yes,
    /// User clicked No (or closed the window).
    No,
}

/// State held by the owning screen. `None` means "no dialog open".
#[derive(Debug, Default)]
pub struct ConfirmState {
    pub request: Option<ConfirmRequest>,
    pub outcome: ConfirmOutcome,
    /// What the operator has typed into a dialog that requires a phrase.
    /// Cleared on open/close so a confirmation can never be satisfied by
    /// text typed into the previous one.
    pub typed: String,
}

impl ConfirmState {
    pub fn open(&mut self, req: ConfirmRequest) {
        self.outcome = ConfirmOutcome::Pending;
        self.typed.clear();
        self.request = Some(req);
    }

    pub fn close(&mut self) {
        self.request = None;
        self.outcome = ConfirmOutcome::None;
        self.typed.clear();
    }

    /// Whether the Yes button may be pressed yet.
    ///
    /// A request that requires typing stays disabled until the phrase
    /// matches. This is enforced by rendering the Yes button with this
    /// predicate, not by inspecting `typed` after the click: a disabled
    /// button cannot report a click at all.
    #[cfg(test)]
    pub fn yes_enabled(&self) -> bool {
        self.request
            .as_ref()
            .is_some_and(|req| req.typing_satisfied_by(&self.typed))
    }

    pub fn is_open(&self) -> bool {
        self.request.is_some()
    }

    /// Take the current outcome and reset the state. After this call
    /// `is_open()` returns false and `outcome` is `None`.
    pub fn take_outcome(&mut self) -> ConfirmOutcome {
        let o = self.outcome;
        if o != ConfirmOutcome::Pending {
            self.close();
        }
        o
    }
}

/// Render the modal if one is open. Updates `state.outcome` based on
/// which button the user clicked this frame.
pub fn show_confirm(ctx: &Context, state: &mut ConfirmState) {
    let Some(req) = state.request.clone() else {
        state.outcome = ConfirmOutcome::None;
        return;
    };
    let mut yes_clicked = false;
    let mut no_clicked = false;

    crate::ui::theme::modal_backdrop(ctx);
    egui::Window::new(&req.title)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .min_width(360.0)
        .frame(
            egui::Frame::none()
                .fill(PANEL)
                .stroke(egui::Stroke::new(1.0_f32, crate::ui::theme::BORDER))
                .rounding(egui::Rounding::same(10.0))
                .inner_margin(egui::Margin::same(18.0)),
        )
        .show(ctx, |ui| {
            ui.add(egui::Label::new(RichText::new(&req.body).color(crate::ui::theme::FG)).wrap());
            if let Some(expected) = &req.required_text {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(format!("Type {expected} to confirm"))
                        .color(crate::ui::theme::FG_MUTED),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.typed)
                        .hint_text(crate::ui::theme::hint(expected))
                        .desired_width(f32::INFINITY),
                );
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new(&req.no_label))
                            .fill(crate::ui::theme::PANEL_HOVER),
                    )
                    .clicked()
                {
                    no_clicked = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let yes_color: Color32 = if req.danger { ERROR } else { ACCENT };
                    let yes_btn =
                        egui::Button::new(RichText::new(&req.yes_label).color(if req.danger {
                            Color32::WHITE
                        } else {
                            PANEL
                        }))
                        .fill(yes_color);
                    // The gate: `requires_typing` used to be accepted and
                    // never enforced, so one click on "Erase device"
                    // confirmed the reset.
                    let can_confirm = req.typing_satisfied_by(&state.typed);
                    if ui.add_enabled(can_confirm, yes_btn).clicked() {
                        yes_clicked = true;
                    }
                });
            });
        });

    if yes_clicked {
        state.outcome = ConfirmOutcome::Yes;
    } else if no_clicked {
        state.outcome = ConfirmOutcome::No;
    } else if state.outcome == ConfirmOutcome::None {
        state.outcome = ConfirmOutcome::Pending;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_defaults() {
        let r = ConfirmRequest::new("title", "body");
        assert_eq!(r.yes_label, "Confirm");
        assert_eq!(r.no_label, "Cancel");
        assert!(!r.danger);
    }

    #[test]
    fn a_custom_yes_label_survives_danger_in_either_order() {
        // `.yes_label(...).danger()` used to end up as "Delete", so the
        // enrollment confirm said "Delete" while asking to supervise.
        let before = ConfirmRequest::new("t", "b")
            .yes_label("Run enrollment")
            .danger();
        assert_eq!(before.yes_label, "Run enrollment");
        assert!(before.danger);
        let after = ConfirmRequest::new("t", "b")
            .danger()
            .yes_label("Erase device");
        assert_eq!(after.yes_label, "Erase device");
    }

    #[test]
    fn danger_renames_yes() {
        let r = ConfirmRequest::new("t", "b").danger();
        assert!(r.danger);
        assert_eq!(r.yes_label, "Delete");
    }

    #[test]
    fn state_open_close() {
        let mut s = ConfirmState::default();
        assert!(!s.is_open());
        s.open(ConfirmRequest::new("x", "y"));
        assert!(s.is_open());
        s.close();
        assert!(!s.is_open());
    }

    #[test]
    fn take_outcome_after_yes() {
        let mut s = ConfirmState::default();
        s.open(ConfirmRequest::new("x", "y"));
        s.outcome = ConfirmOutcome::Yes;
        let o = s.take_outcome();
        assert_eq!(o, ConfirmOutcome::Yes);
        assert!(!s.is_open());
    }

    // ── typed confirmation ────────────────────────────────────────
    //
    // An Erase orphans supervision and cannot be undone. One click on
    // the wrong device row is not an acceptable mistake, so the
    // irreversible requests demand the operator type the device name.

    #[test]
    fn a_typed_confirmation_is_disabled_until_the_phrase_matches() {
        // `show_confirm` used to ignore `required_text` entirely, so the
        // Erase confirmations fired on one click. The button's enabled state
        // now comes from this predicate.
        let mut state = ConfirmState::default();
        state.open(ConfirmRequest::new("Erase device?", "wipes it").requires_typing("ERASE"));
        assert!(!state.yes_enabled(), "empty input must not confirm");
        state.typed = "erase".into();
        assert!(!state.yes_enabled(), "the phrase is case-sensitive");
        state.typed = "ERASE".into();
        assert!(state.yes_enabled());
        // Opening another request clears the phrase.
        state.open(ConfirmRequest::new("t", "b"));
        assert_eq!(state.typed, "");
        assert!(state.yes_enabled(), "a plain request needs no typing");
    }

    #[test]
    fn a_plain_request_needs_no_typing() {
        let r = ConfirmRequest::new("t", "b");
        assert!(r.required_text.is_none());
        assert!(r.typing_satisfied_by(""));
        assert!(r.typing_satisfied_by("anything at all"));
    }

    #[test]
    fn a_typed_request_rejects_the_wrong_text() {
        let r = ConfirmRequest::new("Erase device?", "wipes it").requires_typing("Acme-iPhone-07");
        assert!(!r.typing_satisfied_by(""));
        assert!(!r.typing_satisfied_by("acme-iphone-07"));
        assert!(!r.typing_satisfied_by("Acme-iPhone-0"));
    }

    #[test]
    fn a_typed_request_accepts_the_exact_text() {
        let r = ConfirmRequest::new("Erase device?", "wipes it").requires_typing("Acme-iPhone-07");
        assert!(r.typing_satisfied_by("Acme-iPhone-07"));
        // Surrounding whitespace from a paste or a stray space is not a
        // reason to block the operator.
        assert!(r.typing_satisfied_by("  Acme-iPhone-07  "));
    }

    #[test]
    fn an_erase_request_is_marked_dangerous() {
        // The typed requirement and the red button are separate
        // affordances; an Erase wants both.
        let r = ConfirmRequest::new("Erase device?", "wipes it")
            .danger()
            .requires_typing("Acme-iPhone-07");
        assert!(r.danger);
        assert!(r.required_text.is_some());
    }
}
