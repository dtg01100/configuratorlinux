//! Design tokens for the configuratorlinux GUI.
//!
//! Mirrors `docs/ui/mockup.html` 1:1 so the egui paint matches the
//! visual mockup. The dark theme uses a three-tier surface stack
//! (`BG` / `PANEL` / `PANEL_HOVER`) and a semantic color set
//! (`SUCCESS` / `WARNING` / `ERROR` / `NEUTRAL`) for status pills.
//!
//! All egui calls read from these constants — never inline hex.

use eframe::egui::{Color32, FontDefinitions, FontFamily};

// ── surfaces ───────────────────────────────────────────────────────
pub const BG: Color32 = Color32::from_rgb(0x1a, 0x1a, 0x1c);
pub const PANEL: Color32 = Color32::from_rgb(0x25, 0x26, 0x2a);
pub const PANEL_HOVER: Color32 = Color32::from_rgb(0x2d, 0x2e, 0x33);
pub const BORDER: Color32 = Color32::from_rgb(0x3a, 0x3b, 0x40);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x4a, 0x4b, 0x51);

// ── text ────────────────────────────────────────────────────────────
pub const FG: Color32 = Color32::from_rgb(0xe6, 0xe6, 0xe8);
pub const FG_MUTED: Color32 = Color32::from_rgb(0x8b, 0x8c, 0x92);
pub const FG_DIM: Color32 = Color32::from_rgb(0x5e, 0x5f, 0x65);

// ── accents / status ───────────────────────────────────────────────
pub const ACCENT: Color32 = Color32::from_rgb(0x5b, 0x9b, 0xf5);
pub const SUCCESS: Color32 = Color32::from_rgb(0x7e, 0xc0, 0x7a);
pub const WARNING: Color32 = Color32::from_rgb(0xe0, 0xb0, 0x56);
pub const ERROR: Color32 = Color32::from_rgb(0xe5, 0x73, 0x73);
pub const NEUTRAL: Color32 = Color32::from_rgb(0x88, 0x8c, 0x95);

// ── shape ──────────────────────────────────────────────────────────
pub const SPACING: f32 = 8.0;
pub const PANEL_PADDING: f32 = 14.0;

// ── status marks ───────────────────────────────────────────────────
// The bundled Ubuntu-Light face has no arrows/geometric shapes, and no
// bundled face covers U+2713/U+2717 (`✓`/`✗`) — egui drew those as tofu
// boxes in the enrollment stepper, firmware report/history, and the
// "Erase" radio. `font_definitions` adds Hack as a proportional fallback
// for arrows/shapes, and these marks are all present in the fallback
// fonts (✔/✖/⚠ in NotoEmoji; ↓ in Hack).
pub const MARK_OK: &str = "✔";
pub const MARK_FAIL: &str = "✖";
pub const MARK_WARN: &str = "⚠";
pub const MARK_DOWN: &str = "↓";

/// Font definitions with Hack added to the proportional fallback chain.
///
/// egui's stock proportional family is `Ubuntu-Light, NotoEmoji,
/// emoji-icon-font`; Ubuntu-Light lacks `→` (U+2192), `●`/`○`
/// (U+25CF/U+25CB) and `↓` (U+2193), which the screen copy uses. Hack
/// covers all of those, so adding it after Ubuntu-Light stops egui
/// painting tofu boxes in proportional text without changing the
/// primary face.
pub fn font_definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
        if !family.iter().any(|name| name == "Hack") {
            // Keep Ubuntu-Light first; Hack only supplies missing glyphs.
            family.insert(1.min(family.len()), "Hack".to_owned());
        }
    }
    fonts
}

/// A top-bar navigation tab, styled after docs/ui/mockup.html:
/// selected = BG fill + border + FG text; hover = PANEL_HOVER; idle =
/// transparent with muted text.
///
/// `selectable_label` would use egui's stock blue-teal selection colours
/// (which are not in our palette) instead. Returns true when clicked.
pub fn nav_tab(ui: &mut eframe::egui::Ui, label: &str, selected: bool) -> bool {
    let font_id = eframe::egui::TextStyle::Button.resolve(ui.style());
    let text_color = if selected { FG } else { FG_MUTED };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font_id.clone(), text_color);
    let padding = eframe::egui::vec2(14.0, 6.0);
    let size = galley.size() + padding * 2.0;
    let (rect, resp) = ui.allocate_exact_size(size, eframe::egui::Sense::click());
    let hovered = resp.hovered();
    let (fill, stroke, color) = if selected {
        (BG, eframe::egui::Stroke::new(1.0_f32, BORDER), FG)
    } else if hovered {
        (PANEL_HOVER, eframe::egui::Stroke::NONE, FG)
    } else {
        (Color32::TRANSPARENT, eframe::egui::Stroke::NONE, FG_MUTED)
    };
    let painter = ui.painter();
    painter.rect(rect, eframe::egui::Rounding::same(6.0), fill, stroke);
    if color == text_color {
        painter.galley(rect.center() - galley.size() / 2.0, galley, color);
    } else {
        let g = painter.layout_no_wrap(label.to_owned(), font_id, color);
        painter.galley(rect.center() - g.size() / 2.0, g, color);
    }
    resp.on_hover_cursor(eframe::egui::CursorIcon::PointingHand)
        .clicked()
}

/// Dim the screen behind a modal and swallow clicks meant for it.
///
/// egui windows float; they do not make the screen behind them inert. Without
/// this, a click outside the Configure dialog landed on the org card's
/// "Build profile" button underneath — visible in the pre-fix screenshots as a
/// build toast fired while the dialog stayed open. Destructive buttons are
/// card actions too, so a dialog is not a safe place to lean on.
///
/// Call immediately before showing the modal `Window`: both live in
/// `Order::Middle`, and the later area wins hit-testing, so the window stays
/// clickable above the backdrop.
pub fn modal_backdrop(ctx: &eframe::egui::Context) {
    let screen = ctx.screen_rect();
    eframe::egui::Area::new(eframe::egui::Id::new("modal-backdrop"))
        .order(eframe::egui::Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            ui.allocate_rect(screen, eframe::egui::Sense::click_and_drag());
            ui.painter()
                .rect_filled(screen, 0.0, eframe::egui::Color32::from_black_alpha(96));
        });
}

/// The standard card frame: PANEL fill, 1px BORDER stroke, 10pt rounding.
///
/// The 3-line `Frame::none().fill(PANEL).stroke(...)` block repeated
/// across every screen; callers chain `.inner_margin(...)` / `.show(...)`
/// as before. Variants with a non-standard fill/stroke/rounding (the
/// warning banner, the BG insets) stay hand-built at their sites.
pub fn panel_frame() -> eframe::egui::Frame {
    eframe::egui::Frame::none()
        .fill(PANEL)
        .stroke(eframe::egui::Stroke::new(1.0_f32, BORDER))
        .rounding(eframe::egui::Rounding::same(10.0))
}

/// Placeholder text for `egui::TextEdit::hint_text`.
///
/// egui draws a hint with the style's text colour, and this theme overrides
/// that to [`FG`] — so a placeholder rendered exactly like typed input. The
/// New organization dialog looked pre-filled with "Acme Corp" and a real MDM
/// URL, and the Devices filter looked like it already contained "Filter…".
/// An explicit dim colour on the hint restores the distinction.
pub fn hint(text: &str) -> eframe::egui::RichText {
    eframe::egui::RichText::new(text).color(FG_MUTED)
}

// ── egui style installer ───────────────────────────────────────────

/// Apply the dark theme + font fallbacks. Call once at app startup
/// (the `App::default` constructor invokes this when `cc` is present).
pub fn install(ctx: &eframe::egui::Context) {
    ctx.set_fonts(font_definitions());
    let mut style = (*ctx.style()).clone();

    // Window + panel visuals.
    let panel_visuals = eframe::egui::Visuals {
        dark_mode: true,
        override_text_color: Some(FG),
        window_fill: PANEL,
        panel_fill: PANEL,
        faint_bg_color: BG,
        extreme_bg_color: BG,
        hyperlink_color: ACCENT,
        ..Default::default()
    };
    style.visuals = panel_visuals;

    // Reset every widget to a known color so legacy defaults don't
    // bleed through (egui's stock dark theme uses a lighter panel).
    let widgets = &mut style.visuals.widgets;
    widgets.noninteractive.bg_fill = BG;
    widgets.noninteractive.bg_stroke = eframe::egui::Stroke::new(1.0_f32, BORDER);
    widgets.noninteractive.fg_stroke = eframe::egui::Stroke::new(1.0_f32, FG);

    widgets.inactive.bg_fill = PANEL;
    widgets.inactive.bg_stroke = eframe::egui::Stroke::new(1.0_f32, BORDER);
    widgets.inactive.fg_stroke = eframe::egui::Stroke::new(1.0_f32, FG);

    widgets.hovered.bg_fill = PANEL_HOVER;
    widgets.hovered.bg_stroke = eframe::egui::Stroke::new(1.0_f32, BORDER_STRONG);
    widgets.hovered.fg_stroke = eframe::egui::Stroke::new(1.0_f32, FG);

    widgets.active.bg_fill = ACCENT;
    widgets.active.bg_stroke = eframe::egui::Stroke::new(1.0_f32, ACCENT);
    // egui resolves `RichText::strong()` and `ui.strong()` to
    // `visuals.strong_text_color()`, which is *this* colour. It used to be BG,
    // on the reasoning that active buttons sit on ACCENT — so every strong
    // label rendered dark-on-dark (the Recent enrollments header and the
    // Configure dialog's section titles were nearly invisible). Buttons that
    // need dark text on accent set it explicitly (`primary_button`). Keep the
    // strong-text colour readable.
    widgets.active.fg_stroke = eframe::egui::Stroke::new(1.0_f32, FG);

    widgets.open.bg_fill = PANEL_HOVER;
    widgets.open.bg_stroke = eframe::egui::Stroke::new(1.0_f32, BORDER_STRONG);
    widgets.open.fg_stroke = eframe::egui::Stroke::new(1.0_f32, FG);

    style.spacing.item_spacing = eframe::egui::vec2(SPACING, SPACING);
    style.spacing.button_padding = eframe::egui::vec2(12.0, 6.0);
    style.spacing.window_margin = eframe::egui::Margin::same(PANEL_PADDING);

    ctx.set_style(style);
}

// ── pill rendering ─────────────────────────────────────────────────

/// Render a small status pill (rounded label) with a semantic color.
/// Used for paired/unpaired/recovery, supervised/pending/failed, etc.
///
/// Painted explicitly rather than with a `Frame`: inside a table cell the
/// cell's `Ui` offers the whole row height, and a `Frame` takes it, so a
/// "pill" with `Rounding::same(999.0)` renders as a 46x36 circle with the
/// label crammed inside (the Devices STATE column did exactly that). Sizing
/// to the galley keeps the pill's height intrinsic wherever it is mounted.
pub fn status_pill(ui: &mut eframe::egui::Ui, label: &str, color: Color32) {
    let bg = color.gamma_multiply(0.25);
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        eframe::egui::FontId::proportional(11.0),
        color,
    );
    let padding = eframe::egui::vec2(8.0, 2.0);
    let size = galley.size() + padding * 2.0;
    let (rect, _) = ui.allocate_exact_size(size, eframe::egui::Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        eframe::egui::Rounding::same(size.y / 2.0),
        bg,
        eframe::egui::Stroke::new(1.0_f32, color),
    );
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
}

/// Pill color for a device's pairing state string
/// (`"paired"` / `"unpaired"` / `"locked"` / `"recovery"`).
///
/// `locked` is a passcode-locked screen refusing lockdown — the device IS
/// paired, so it reads as a warning rather than the error we give recovery.
pub fn device_state_color(state: &str) -> Color32 {
    match state {
        "paired" => SUCCESS,
        "unpaired" => WARNING,
        "locked" => WARNING,
        "recovery" => ERROR,
        _ => NEUTRAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proportional_family_falls_back_to_hack_for_symbols() {
        // Ubuntu-Light lacks arrows and geometric shapes; Hack supplies
        // them. Without it, `→`, `●`, and `○` rendered as tofu boxes.
        let fonts = font_definitions();
        let proportional = &fonts.families[&FontFamily::Proportional];
        assert_eq!(
            proportional.first().map(String::as_str),
            Some("Ubuntu-Light")
        );
        assert!(
            proportional.iter().any(|name| name == "Hack"),
            "Hack must be a proportional fallback: {proportional:?}"
        );
        assert!(fonts.font_data.contains_key("Hack"));
    }

    #[test]
    fn status_marks_are_supported_symbols_not_the_uncovered_ones() {
        // U+2713/U+2717 are absent from every bundled font (they drew as
        // tofu); use the heavy forms covered by NotoEmoji instead.
        for mark in [MARK_OK, MARK_FAIL, MARK_WARN, MARK_DOWN] {
            assert!(!mark.is_empty());
        }
        assert_ne!(MARK_OK, "✓");
        assert_ne!(MARK_FAIL, "✗");
    }

    #[test]
    fn strong_text_is_readable_not_dark_on_dark() {
        // `strong()` resolves to `visuals.strong_text_color()`, which is the
        // active widget's fg colour. Setting that to BG made every strong
        // label (table headers, dialog section titles) nearly invisible.
        let ctx = eframe::egui::Context::default();
        install(&ctx);
        let strong = ctx.style().visuals.strong_text_color();
        let sum = u32::from(strong.r()) + u32::from(strong.g()) + u32::from(strong.b());
        assert!(sum > 300, "strong text {strong:?} is too dark to read");
        assert_ne!(strong, BG);
    }

    #[test]
    fn a_modal_backdrop_swallows_a_click_on_the_screen_behind() {
        use eframe::egui::{self, Event, PointerButton, Pos2, Rect, Vec2};

        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        let button_rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(100.0, 30.0));
        let click = |pos: Pos2, pressed: bool| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let events = vec![
            Event::PointerMoved(Pos2::new(40.0, 35.0)),
            click(Pos2::new(40.0, 35.0), true),
            click(Pos2::new(40.0, 35.0), false),
        ];

        let run = |backdrop: bool| -> bool {
            let render = |ctx: &egui::Context, clicked: &mut bool| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    if ui.put(button_rect, egui::Button::new("behind")).clicked() {
                        *clicked = true;
                    }
                    if backdrop {
                        modal_backdrop(ctx);
                        egui::Window::new("modal")
                            .anchor(egui::Align2::RIGHT_BOTTOM, egui::Vec2::ZERO)
                            .show(ctx, |ui| {
                                ui.label("modal");
                            });
                    }
                });
            };
            let mut clicked = false;
            // First frame registers the areas; the second delivers the click.
            let warmup = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let _ = ctx.run(warmup, |ctx| render(ctx, &mut clicked));
            let click_frame = egui::RawInput {
                screen_rect: Some(screen),
                events: events.clone(),
                ..Default::default()
            };
            let _ = ctx.run(click_frame, |ctx| render(ctx, &mut clicked));
            clicked
        };

        // Control: the harness really can click the button when nothing
        // covers it. Then the same click with the backdrop in place.
        assert!(run(false), "control: the button must be clickable");
        assert!(!run(true), "a modal backdrop must swallow the click");
    }

    #[test]
    fn a_status_pill_is_wider_than_it_is_tall_in_a_table_cell() {
        // Regression: the pill was a `Frame`, and a table cell offers the
        // whole row height, so it rendered as a 46x36 circle with "paired"
        // inside instead of the mockup's oval. Paint-and-size instead.
        fn collect(shape: &eframe::egui::Shape, out: &mut Vec<(f32, f32, eframe::egui::Color32)>) {
            match shape {
                eframe::egui::Shape::Rect(r) => out.push((r.rect.width(), r.rect.height(), r.fill)),
                eframe::egui::Shape::Vec(v) => {
                    for s in v {
                        collect(s, out);
                    }
                }
                _ => {}
            }
        }
        let ctx = eframe::egui::Context::default();
        let fill = SUCCESS.gamma_multiply(0.25);
        let out = ctx.run(Default::default(), |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| {
                egui_extras::TableBuilder::new(ui)
                    .cell_layout(eframe::egui::Layout::left_to_right(
                        eframe::egui::Align::Center,
                    ))
                    .column(egui_extras::Column::initial(86.0))
                    .body(|body| {
                        body.rows(36.0, 1, |mut row| {
                            row.col(|ui| {
                                status_pill(ui, "paired", SUCCESS);
                            });
                        });
                    });
            });
        });
        let mut rects = Vec::new();
        for cs in &out.shapes {
            collect(&cs.shape, &mut rects);
        }
        let pill = rects
            .iter()
            .find(|(_, _, f)| *f == fill)
            .expect("the pill background was painted");
        let (width, height, _) = *pill;
        assert!(
            width > height * 1.5,
            "a pill must be wider than tall, got {width}x{height}"
        );
        assert!(height < 24.0, "pill height {height} is still row-sized");
    }

    #[test]
    fn state_color_matches_mockup() {
        // Per docs/ui/mockup.html, paired = success (green), unpaired = warn,
        // recovery = error. NEUTRAL is the unknown fallback.
        assert_eq!(device_state_color("paired"), SUCCESS);
        assert_eq!(device_state_color("unpaired"), WARNING);
        assert_eq!(device_state_color("recovery"), ERROR);
        assert_eq!(device_state_color("??"), NEUTRAL);
    }

    #[test]
    fn locked_device_warns_rather_than_errors() {
        // A passcode-locked device is still paired — it needs the
        // operator to unlock, not to intervene. Recovery is the only
        // state that warrants the error colour.
        assert_eq!(device_state_color("locked"), WARNING);
        assert_ne!(device_state_color("locked"), device_state_color("recovery"));
    }

    #[test]
    fn surfaces_are_dark() {
        // Sanity: background must be darker than panels (the mockup
        // stacks BG -> PANEL on top of each other).
        assert!(BG.r() < PANEL.r());
        assert!(BG.g() < PANEL.g());
        assert!(BG.b() < PANEL.b());
    }
}
