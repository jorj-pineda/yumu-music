//! Lucide icons (ISC licence, assets/icons/LICENSE.txt), drawn from their SVG
//! files and tinted to the palette.
//
// The icon button follows Spotifast (MIT), src/theme.rs: a frameless glyph
// whose colour lifts on hover, with a focus ring and a name for screen
// readers.

use eframe::egui::{self, Color32, CornerRadius, Sense, Stroke, Vec2};

/// Every icon the interface draws. The files are white so a tint gives them
/// any colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Home,
    Search,
    Library,
    Back,
    Forward,
    Previous,
    Play,
    Pause,
    Next,
    Volume,
    Muted,
    Queue,
    Settings,
}

impl Icon {
    fn source(self) -> egui::ImageSource<'static> {
        match self {
            Self::Home => egui::include_image!("../../assets/icons/house.svg"),
            Self::Search => egui::include_image!("../../assets/icons/search.svg"),
            Self::Library => egui::include_image!("../../assets/icons/library.svg"),
            Self::Back => egui::include_image!("../../assets/icons/chevron-left.svg"),
            Self::Forward => egui::include_image!("../../assets/icons/chevron-right.svg"),
            Self::Previous => egui::include_image!("../../assets/icons/skip-back.svg"),
            Self::Play => egui::include_image!("../../assets/icons/play.svg"),
            Self::Pause => egui::include_image!("../../assets/icons/pause.svg"),
            Self::Next => egui::include_image!("../../assets/icons/skip-forward.svg"),
            Self::Volume => egui::include_image!("../../assets/icons/volume-2.svg"),
            Self::Muted => egui::include_image!("../../assets/icons/volume-x.svg"),
            Self::Queue => egui::include_image!("../../assets/icons/list-music.svg"),
            Self::Settings => egui::include_image!("../../assets/icons/settings.svg"),
        }
    }

    /// The icon as an image `size` points square, in `color`.
    pub fn image(self, size: f32, color: Color32) -> egui::Image<'static> {
        egui::Image::new(self.source())
            .fit_to_exact_size(Vec2::splat(size))
            .tint(color)
    }
}

/// Space an [`icon_button`] keeps around its glyph.
pub const ICON_BUTTON_PAD: f32 = 12.0;

/// A frameless icon control: `color` at rest, `hover` when pointed at or
/// focused, greyed when disabled. `label` names it for screen readers and is
/// its tooltip.
pub fn icon_button(
    ui: &mut egui::Ui,
    icon: Icon,
    size: f32,
    color: Color32,
    hover: Color32,
    label: &str,
) -> egui::Response {
    let edge = size + ICON_BUTTON_PAD;
    let sense = if ui.is_enabled() {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(edge), sense);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    if ui.is_rect_visible(rect) {
        let tint = if !ui.is_enabled() {
            color.gamma_multiply(0.4)
        } else if response.hovered() || response.has_focus() {
            hover
        } else {
            color
        };
        icon.image(size, tint).paint_at(
            ui,
            egui::Rect::from_center_size(rect.center(), Vec2::splat(size)),
        );
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.5, hover),
            egui::StrokeKind::Inside,
        );
    }
    response.on_hover_text(label)
}

/// The round accent button for Play and Pause, `diameter` points across.
pub fn circle_button(
    ui: &mut egui::Ui,
    icon: Icon,
    diameter: f32,
    fill: Color32,
    glyph: Color32,
    label: &str,
) -> egui::Response {
    let sense = if ui.is_enabled() {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(diameter), sense);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    if ui.is_rect_visible(rect) {
        let fill = if !ui.is_enabled() {
            fill.gamma_multiply(0.4)
        } else if response.hovered() {
            fill.gamma_multiply(1.15)
        } else {
            fill
        };
        let scale = if response.is_pointer_button_down_on() {
            0.94
        } else {
            1.0
        };
        ui.painter()
            .circle_filled(rect.center(), diameter / 2.0 * scale, fill);
        let glyph_size = diameter * 0.42;
        // Lucide's play triangle sits a little left of centre; nudge it.
        let nudge = if icon == Icon::Play {
            Vec2::new(glyph_size * 0.08, 0.0)
        } else {
            Vec2::ZERO
        };
        icon.image(glyph_size, glyph).paint_at(
            ui,
            egui::Rect::from_center_size(rect.center() + nudge, Vec2::splat(glyph_size)),
        );
    }
    if response.has_focus() {
        ui.painter().circle_stroke(
            rect.center(),
            diameter / 2.0 + 2.0,
            ui.visuals().widgets.active.bg_stroke,
        );
    }
    response.on_hover_text(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_file_is_a_white_svg() {
        for icon in [
            Icon::Home,
            Icon::Search,
            Icon::Library,
            Icon::Back,
            Icon::Forward,
            Icon::Previous,
            Icon::Play,
            Icon::Pause,
            Icon::Next,
            Icon::Volume,
            Icon::Muted,
            Icon::Queue,
            Icon::Settings,
        ] {
            let egui::ImageSource::Bytes { bytes, uri } = icon.source() else {
                panic!("{icon:?} is built in");
            };
            assert!(uri.ends_with(".svg"), "{uri}");
            let text = std::str::from_utf8(&bytes).expect("svg is text");
            // Tinting multiplies, so the drawing must be white to take any colour.
            assert!(!text.contains("currentColor"), "{uri} must be white");
            assert!(text.contains("#ffffff"), "{uri}");
        }
    }
}
