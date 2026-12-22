//! Transient toast notifications.
//!
//! Used to surface CLI subprocess outcomes and inline command results
//! without a full modal. Toasts are stored in [`App::toasts`] and
//! auto-dismiss after [`TOAST_LIFETIME_SECS`]. Render via
//! [`show_toasts`] in the top-level update loop.

use std::ops::{Deref, DerefMut};
use std::time::Instant;

use eframe::egui::{self, Color32, Context, RichText};

use crate::ui::theme::{ACCENT, ERROR, PANEL as PANEL_BG, SUCCESS, WARNING};

/// Toast body text color (a touch brighter than the muted variant so
/// the message reads cleanly on the small toast card).
const CRUMB: Color32 = Color32::from_rgb(0xe6, 0xe6, 0xe8);

/// How long a toast stays on screen before auto-dismiss.
pub const TOAST_LIFETIME_SECS: f32 = 5.0;

/// Most toasts on screen at once. A batch import of a large legacy store can
/// push one per org in a single frame (`AppMessage::LegacyStoreImported`), and
/// an uncapped stack covers the window.
pub const MAX_TOASTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

impl ToastKind {
    pub fn color(self) -> Color32 {
        match self {
            ToastKind::Info => ACCENT,
            ToastKind::Success => SUCCESS,
            ToastKind::Warning => WARNING,
            ToastKind::Error => ERROR,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ToastKind::Info => "info",
            ToastKind::Success => "ok",
            ToastKind::Warning => "warn",
            ToastKind::Error => "err",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub kind: ToastKind,
    pub text: String,
    pub spawned_at: Instant,
    /// Stable identity for the egui `Area`. Keying the area by its index in
    /// the vector made every surviving toast jump when a newer one expired
    /// ahead of it (egui remembers per-id state).
    pub seq: u64,
}

impl Toast {
    pub fn new(kind: ToastKind, text: impl Into<String>) -> Self {
        static NEXT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            kind,
            text: text.into(),
            spawned_at: Instant::now(),
            seq: NEXT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        now.duration_since(self.spawned_at)
            >= std::time::Duration::from_secs_f32(TOAST_LIFETIME_SECS)
    }
}

/// The toast list owned by [`crate::app::App`].
///
/// Every push in the app used to go straight to a bare `Vec` through
/// `self.toasts.push(Toast::new(...))`, bypassing [`push`] entirely. The
/// cap and the de-duplication therefore never ran: a device poll failing
/// every two seconds stacked 13 identical error cards over the window.
/// Owning the `push` method on the collection itself makes every caller —
/// including code added later — go through the same funnel.
#[derive(Debug, Clone, Default)]
pub struct ToastStack(Vec<Toast>);

impl ToastStack {
    /// Add a toast, keeping the newest [`MAX_TOASTS`] and collapsing
    /// exact repeats that are still on screen.
    pub fn push(&mut self, toast: Toast) {
        // Drop expired toasts first: otherwise a repeat pushed in the frame
        // where the old one expires is deduped against a toast that
        // `show_toasts` then prunes, so the message vanishes entirely.
        let now = Instant::now();
        self.0.retain(|t| !t.is_expired(now));
        if self
            .0
            .iter()
            .any(|t| t.kind == toast.kind && t.text == toast.text)
        {
            return;
        }
        self.0.push(toast);
        if self.0.len() > MAX_TOASTS {
            let excess = self.0.len() - MAX_TOASTS;
            self.0.drain(0..excess);
        }
    }
}

impl Deref for ToastStack {
    type Target = Vec<Toast>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ToastStack {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Push a toast onto the global app state. Wired from `AppMessage::Toast`
/// in `src/app.rs`.
///
/// The stack is capped at [`MAX_TOASTS`]: the oldest are dropped, so a burst
/// of results cannot push the newest (the one the operator is waiting for) off
/// the visible list.
#[cfg(test)]
pub fn push(app_toasts: &mut Vec<Toast>, kind: ToastKind, text: impl Into<String>) {
    let mut stack = ToastStack(std::mem::take(app_toasts));
    stack.push(Toast::new(kind, text));
    *app_toasts = stack.0;
}

/// Render and tick the toast list. Call once per frame from
/// `App::update`. Stale toasts (older than [`TOAST_LIFETIME_SECS`]) are
/// dropped.
pub fn show_toasts(ctx: &Context, toasts: &mut Vec<Toast>) {
    let now = Instant::now();
    // Drop expired.
    toasts.retain(|t| !t.is_expired(now));

    // Anchor the stack to the top-right of the window, under the top bar.
    let screen = ctx.screen_rect();
    let mut offset = 0.0_f32;
    for t in toasts.iter() {
        // Build a tiny window. We don't use egui::Window::show() because we
        // need fine control over position; an Area is sufficient.
        // Keyed by the toast's own sequence number, not its index: an index
        // shifts under the survivors when an older toast expires.
        let id = egui::Id::new(("toast", t.seq));
        let toast_w = 340.0_f32.min(screen.width() - 24.0);
        let area = egui::Area::new(id)
            .fixed_pos(egui::pos2(
                screen.right() - toast_w - 12.0,
                screen.top() + 60.0 + offset,
            ))
            .interactable(false)
            .order(egui::Order::Foreground);

        let color = t.kind.color();
        let bg = PANEL_BG;
        let frame = egui::Frame::none()
            .fill(bg)
            .stroke(egui::Stroke::new(1.0_f32, color))
            .rounding(egui::Rounding::same(6.0))
            .inner_margin(egui::Margin::symmetric(12.0, 8.0));
        let response = area
            .show(ctx, |ui| {
                ui.set_max_width(toast_w);
                frame.show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(color, RichText::new(t.kind.label()).monospace().strong());
                        ui.add_space(8.0);
                        ui.add(egui::Label::new(RichText::new(&t.text).color(CRUMB)).wrap());
                    });
                });
            })
            .response;

        // Each toast is ~36px tall; advance the offset for the next.
        let h = response.rect.height().max(36.0);
        offset += h + 6.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_color_is_distinct() {
        // The four kinds must produce four distinct colors so toasts
        // are visually distinguishable.
        let colors = [
            ToastKind::Info.color(),
            ToastKind::Success.color(),
            ToastKind::Warning.color(),
            ToastKind::Error.color(),
        ];
        for i in 0..colors.len() {
            for j in (i + 1)..colors.len() {
                assert_ne!(colors[i], colors[j], "kind {i} and {j} collide");
            }
        }
    }

    /// A failing device poll posts the same error every two seconds. The
    /// direct-to-Vec pushes bypassed the cap helper, so the window filled
    /// with a dozen identical cards. The collection itself must collapse
    /// them now, whatever call site pushed them.
    #[test]
    fn repeated_identical_toasts_are_collapsed() {
        let mut stack = ToastStack::default();
        for _ in 0..20 {
            stack.push(Toast::new(
                ToastKind::Error,
                "usbmuxd is not reachable: no such file",
            ));
        }
        assert_eq!(stack.len(), 1);
        // Different messages still accumulate, and the cap still applies.
        for i in 0..(MAX_TOASTS + 3) {
            stack.push(Toast::new(ToastKind::Info, format!("event {i}")));
        }
        assert_eq!(stack.len(), MAX_TOASTS);
        // One repeat + eight events = nine pushes; the four oldest are
        // dropped, so the first survivor is event 3.
        assert_eq!(stack.first().map(|t| t.text.as_str()), Some("event 3"));
    }

    #[test]
    fn a_repeat_after_the_old_toast_expired_replaces_it() {
        let mut stack = ToastStack::default();
        stack.push(Toast::new(ToastKind::Error, "same"));
        stack[0].spawned_at =
            Instant::now() - std::time::Duration::from_secs_f32(TOAST_LIFETIME_SECS + 1.0);
        stack.push(Toast::new(ToastKind::Error, "same"));
        assert_eq!(stack.len(), 1);
        assert!(
            !stack[0].is_expired(Instant::now()),
            "the fresh repeat must survive the frame"
        );
    }

    #[test]
    fn push_appends() {
        let mut v = Vec::new();
        push(&mut v, ToastKind::Info, "hello");
        push(&mut v, ToastKind::Error, "boom");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].text, "hello");
        assert_eq!(v[1].kind, ToastKind::Error);
    }

    /// A batch import can push one toast per org in a single frame. The stack
    /// used to be unbounded, so the results the operator was waiting for were
    /// pushed off the bottom of the window.
    #[test]
    fn the_stack_is_capped_and_keeps_the_newest() {
        let mut v = Vec::new();
        for i in 0..(MAX_TOASTS + 4) {
            push(&mut v, ToastKind::Info, format!("t{i}"));
        }
        assert_eq!(v.len(), MAX_TOASTS, "the stack must be capped");
        assert_eq!(
            v.first().map(|t| t.text.as_str()),
            Some("t4"),
            "the oldest toasts are the ones dropped"
        );
        assert_eq!(
            v.last().map(|t| t.text.as_str()),
            Some("t8"),
            "the newest toast must survive the cap"
        );
    }

    /// Areas are keyed by `seq`. Keying by the index made every surviving toast
    /// inherit the previous one's stored area state whenever an older toast
    /// expired ahead of it.
    #[test]
    fn toast_identity_is_unique_and_stable_across_the_cap() {
        let mut v = Vec::new();
        for i in 0..(MAX_TOASTS + 2) {
            push(&mut v, ToastKind::Info, format!("t{i}"));
        }
        let mut seqs: Vec<u64> = v.iter().map(|t| t.seq).collect();
        seqs.sort_unstable();
        let unique = seqs.len();
        seqs.dedup();
        assert_eq!(seqs.len(), unique, "two toasts share an egui Area id");

        // A capped stack still paints (and keeps exactly the newest MAX_TOASTS).
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| show_toasts(ctx, &mut v));
        assert_eq!(v.len(), MAX_TOASTS);
    }
}
