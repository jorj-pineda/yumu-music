//! Colours and spacing for the app window: Spotifast's dark and light looks
//! with a red accent where Spotifast uses green.
//
// Adapted from Spotifast (MIT), src/theme.rs: the dark and light palette
// fields and how they map onto egui's visuals.

use eframe::egui::{self, Color32, CornerRadius, Stroke, Vec2};
use serde::{Deserialize, Serialize};

/// Which appearance the user picked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub fn palette(self) -> Palette {
        match self {
            Self::Dark => Palette::dark(),
            Self::Light => Palette::light(),
        }
    }
}

/// Every colour the interface uses, so views never pick their own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub dark: bool,
    /// Behind the main view.
    pub window: Color32,
    /// Behind the sidebar and the player bar, a step distinct from the window.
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
    /// The red as text or an icon on any background (the playing playlist),
    /// lighter or darker than the accent so it stays readable.
    pub accent_text: Color32,
    /// Errors. Amber rather than red so they never read as the accent.
    pub danger: Color32,
    pub shadow: Color32,
}

impl Palette {
    pub fn dark() -> Self {
        Self {
            dark: true,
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
            accent_text: Color32::from_rgb(0xff, 0x7a, 0x8a),
            danger: Color32::from_rgb(0xf2, 0xb8, 0x5c),
            shadow: Color32::from_black_alpha(140),
        }
    }

    pub fn light() -> Self {
        Self {
            dark: false,
            window: Color32::from_rgb(0xf8, 0xf9, 0xfb),
            panel: Color32::from_rgb(0xff, 0xff, 0xff),
            surface: Color32::from_rgb(0xee, 0xf0, 0xf3),
            surface_hover: Color32::from_rgb(0xe3, 0xe6, 0xeb),
            surface_active: Color32::from_rgb(0xd7, 0xdb, 0xe1),
            outline: Color32::from_rgb(0xd5, 0xda, 0xe1),
            text: Color32::from_rgb(0x14, 0x17, 0x1a),
            secondary: Color32::from_rgb(0x4a, 0x51, 0x5c),
            accent: Color32::from_rgb(0xc8, 0x1e, 0x37),
            on_accent: Color32::WHITE,
            accent_text: Color32::from_rgb(0xb0, 0x12, 0x2c),
            danger: Color32::from_rgb(0x8a, 0x50, 0x00),
            shadow: Color32::from_black_alpha(50),
        }
    }
}

impl Default for Palette {
    fn default() -> Self {
        Self::dark()
    }
}

/// Paints egui's own widgets (buttons, fields, scroll bars) in the palette so
/// they match the custom views, and pins egui to the chosen light or dark
/// theme regardless of the OS appearance setting.
pub fn apply(ctx: &egui::Context, palette: &Palette) {
    let mut style = egui::Style::default();
    apply_to_style(&mut style, palette, crate::fonts::heading_family(ctx));
    let (theme, preference) = if palette.dark {
        (egui::Theme::Dark, egui::ThemePreference::Dark)
    } else {
        (egui::Theme::Light, egui::ThemePreference::Light)
    };
    ctx.set_style_of(theme, style);
    ctx.set_theme(preference);
}

fn apply_to_style(style: &mut egui::Style, palette: &Palette, heading: egui::FontFamily) {
    let visuals = &mut style.visuals;
    *visuals = if palette.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = palette.panel;
    visuals.window_fill = palette.surface;
    visuals.extreme_bg_color = palette.surface;
    visuals.faint_bg_color = palette.surface;
    // Leave override_text_color unset so selected widgets (and text selection)
    // can use `selection.stroke.color` (white on red) while normal widgets use
    // `widgets.*.fg_stroke` (`palette.text`).
    visuals.override_text_color = None;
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

    if let Some(font) = style.text_styles.get_mut(&egui::TextStyle::Heading) {
        font.family = heading;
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
    fn text_is_readable_on_every_background_in_dark_and_light() {
        for p in [Palette::dark(), Palette::light()] {
            for background in [
                p.window,
                p.panel,
                p.surface,
                p.surface_hover,
                p.surface_active,
            ] {
                assert!(
                    contrast(p.text, background) >= 7.0,
                    "dark={} bg={background:?}",
                    p.dark
                );
                assert!(
                    contrast(p.secondary, background) >= 4.5,
                    "dark={} bg={background:?}",
                    p.dark
                );
                assert!(
                    contrast(p.accent_text, background) >= 4.5,
                    "dark={} bg={background:?}",
                    p.dark
                );
                assert!(
                    contrast(p.danger, background) >= 4.5,
                    "dark={} bg={background:?}",
                    p.dark
                );
            }
            // Text on a red button, and the red itself against the window.
            assert!(contrast(p.on_accent, p.accent) >= 4.5);
            assert!(contrast(p.accent, p.window) >= 3.0);
        }
    }

    #[test]
    fn the_chosen_theme_wins_over_the_opposite_system_theme() {
        let ctx = egui::Context::default();
        for (palette, system_theme) in [
            (Palette::dark(), egui::Theme::Light),
            (Palette::light(), egui::Theme::Dark),
        ] {
            apply(&ctx, &palette);
            let input = egui::RawInput {
                system_theme: Some(system_theme),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |_| {});
            output.textures_delta.clear();
            let visuals = ctx.global_style().visuals.clone();
            assert_eq!(visuals.dark_mode, palette.dark);
            assert_eq!(visuals.selection.bg_fill, palette.accent);
            assert_eq!(visuals.selection.stroke.color, palette.on_accent);
            assert_eq!(visuals.panel_fill, palette.panel);
            assert!(
                visuals.widgets.active.bg_stroke.width > 0.0,
                "keyboard focus needs a visible outline"
            );
        }
    }
}
