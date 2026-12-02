//! Colours and spacing for the app window: Spotifast's dark look with a red
//! accent where Spotifast uses green.
//
// Adapted from Spotifast (MIT), src/theme.rs: the palette fields and how they
// map onto egui's visuals.

use eframe::egui::{self, Color32, CornerRadius, Stroke, Vec2};

/// Every colour the interface uses, so views never pick their own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Behind the main view.
    pub window: Color32,
    /// Behind the sidebar and the player bar, a step lighter than the window.
    pub panel: Color32,
    /// Buttons and fields at rest, then hovered, then pressed or selected.
    pub surface: Color32,
    pub surface_hover: Color32,
    pub surface_active: Color32,
    pub outline: Color32,
    pub text: Color32,
    /// Less important text: artists under a title, hints.
    pub secondary: Color32,
    /// The red: the play button, the current page, progress.
    pub accent: Color32,
    /// Text and icons drawn on top of the accent.
    pub on_accent: Color32,
    /// Errors. Amber rather than red so they never read as the accent.
    pub danger: Color32,
    pub shadow: Color32,
}

impl Palette {
    pub fn dark() -> Self {
        Self {
            window: Color32::from_rgb(0x0f, 0x10, 0x12),
            panel: Color32::from_rgb(0x16, 0x17, 0x1a),
            surface: Color32::from_rgb(0x1f, 0x20, 0x24),
            surface_hover: Color32::from_rgb(0x29, 0x2a, 0x2f),
            surface_active: Color32::from_rgb(0x33, 0x34, 0x3a),
            outline: Color32::from_rgb(0x2b, 0x2c, 0x31),
            text: Color32::from_rgb(0xf4, 0xf4, 0xf5),
            secondary: Color32::from_rgb(0xa8, 0xaa, 0xb1),
            accent: Color32::from_rgb(0xd4, 0x2a, 0x40),
            on_accent: Color32::WHITE,
            danger: Color32::from_rgb(0xf2, 0xb8, 0x5c),
            shadow: Color32::from_black_alpha(140),
        }
    }
}

impl Default for Palette {
    fn default() -> Self {
        Self::dark()
    }
}

/// Paints egui's own widgets (buttons, fields, scroll bars) in the palette so
/// they match the custom views.
///
/// Yumu is dark only for now, so this also stops egui from switching to its
/// light style when the system is in light mode.
pub fn apply(ctx: &egui::Context, palette: &Palette) {
    let mut style = egui::Style::default();
    apply_to_style(&mut style, palette);
    ctx.set_style_of(egui::Theme::Dark, style);
    ctx.set_theme(egui::ThemePreference::Dark);
}

fn apply_to_style(style: &mut egui::Style, palette: &Palette) {
    let visuals = &mut style.visuals;
    *visuals = egui::Visuals::dark();
    visuals.panel_fill = palette.panel;
    visuals.window_fill = palette.surface;
    visuals.extreme_bg_color = palette.surface;
    visuals.faint_bg_color = palette.surface;
    visuals.override_text_color = Some(palette.text);
    visuals.weak_text_color = Some(palette.secondary);
    visuals.hyperlink_color = palette.text;
    visuals.error_fg_color = palette.danger;
    visuals.selection.bg_fill = palette.accent;
    visuals.selection.stroke = Stroke::new(1.0, palette.on_accent);
    visuals.window_stroke = Stroke::new(1.0, palette.outline);
    visuals.window_shadow.color = palette.shadow;
    visuals.popup_shadow.color = palette.shadow;
    visuals.text_cursor.stroke = Stroke::new(2.0, palette.accent);
    // A blinking cursor redraws the window twice a second for as long as the
    // search field has focus; a steady one keeps idle CPU at zero.
    visuals.text_cursor.blink = false;
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;

    let corner = CornerRadius::same(6);
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = corner;
        widget.bg_stroke = Stroke::NONE;
        widget.fg_stroke = Stroke::new(1.0, palette.text);
        widget.expansion = 0.0;
    }
    // egui draws a focused control (Tab key) in the active style; this outline
    // is what shows focus, even on the red selected entry.
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, palette.text);
    visuals.widgets.noninteractive.bg_fill = palette.panel;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, palette.outline);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, palette.text);
    for (widget, fill) in [
        (&mut visuals.widgets.inactive, palette.surface),
        (&mut visuals.widgets.hovered, palette.surface_hover),
        (&mut visuals.widgets.active, palette.surface_active),
        (&mut visuals.widgets.open, palette.surface_hover),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
    }

    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.interact_size = Vec2::new(40.0, 28.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG contrast ratio between two colours, from 1 (same) to 21.
    fn contrast(a: Color32, b: Color32) -> f32 {
        fn luminance(c: Color32) -> f32 {
            let channel = |v: u8| {
                let v = f32::from(v) / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
        }
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_is_readable_on_every_background() {
        let p = Palette::dark();
        for background in [
            p.window,
            p.panel,
            p.surface,
            p.surface_hover,
            p.surface_active,
        ] {
            assert!(contrast(p.text, background) >= 7.0, "{background:?}");
            assert!(contrast(p.secondary, background) >= 4.5, "{background:?}");
            assert!(contrast(p.danger, background) >= 4.5, "{background:?}");
        }
        // Text on a red button, and the red itself against the window.
        assert!(contrast(p.on_accent, p.accent) >= 4.5);
        assert!(contrast(p.accent, p.window) >= 3.0);
    }

    #[test]
    fn the_red_dark_theme_wins_over_a_light_system() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        apply(&ctx, &palette);
        // A frame drawn while the system says it is in light mode.
        let input = egui::RawInput {
            system_theme: Some(egui::Theme::Light),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |_| {});
        output.textures_delta.clear();
        let visuals = ctx.global_style().visuals.clone();
        assert!(visuals.dark_mode);
        assert_eq!(visuals.selection.bg_fill, palette.accent);
        assert_eq!(visuals.panel_fill, palette.panel);
        assert!(
            visuals.widgets.active.bg_stroke.width > 0.0,
            "keyboard focus needs a visible outline"
        );
    }
}
