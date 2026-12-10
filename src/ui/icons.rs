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
    Lyrics,
    Close,
    MiniPlayer,
    Heart,
    HeartFilled,
}

/// Pixels per side of the masks build.rs makes from the SVG files.
const SIDE: usize = 64;

macro_rules! mask {
    ($name:literal) => {
        include_bytes!(concat!(env!("OUT_DIR"), "/icons/", $name, ".alpha"))
    };
}

impl Icon {
    /// The icon's coverage, one byte per pixel, rasterized at build time.
    fn mask(self) -> &'static [u8] {
        match self {
            Self::Home => mask!("house"),
            Self::Search => mask!("search"),
            Self::Library => mask!("library"),
            Self::Back => mask!("chevron-left"),
            Self::Forward => mask!("chevron-right"),
            Self::Previous => mask!("skip-back"),
            Self::Play => mask!("play"),
            Self::Pause => mask!("pause"),
            Self::Next => mask!("skip-forward"),
            Self::Volume => mask!("volume-2"),
            Self::Muted => mask!("volume-x"),
            Self::Queue => mask!("list-music"),
            Self::Settings => mask!("settings"),
            Self::Lyrics => mask!("mic-vocal"),
            Self::Close => mask!("x"),
            Self::MiniPlayer => mask!("picture-in-picture-2"),
            Self::Heart => mask!("heart"),
            Self::HeartFilled => mask!("heart-filled"),
        }
    }

    /// The icon's texture: made once per window from the built-in mask (a
    /// 16 KB copy, no parsing) and kept for the life of the window. Mipmaps
    /// keep it smooth when drawn small.
    fn texture(self, ctx: &egui::Context) -> egui::TextureHandle {
        let id = egui::Id::new(("yumu-icon", self as u8));
        if let Some(handle) = ctx.data(|data| data.get_temp::<egui::TextureHandle>(id)) {
            return handle;
        }
        let pixels = self
            .mask()
            .iter()
            .map(|&alpha| Color32::from_white_alpha(alpha))
            .collect();
        let image = egui::ColorImage::new([SIDE, SIDE], pixels);
        let options = egui::TextureOptions {
            mipmap_mode: Some(egui::TextureFilter::Linear),
            ..egui::TextureOptions::LINEAR
        };
        let handle = ctx.load_texture(format!("yumu-icon-{self:?}"), image, options);
        ctx.data_mut(|data| data.insert_temp(id, handle.clone()));
        handle
    }

    /// The icon as an image `size` points square, in `color`.
    pub fn image(self, ctx: &egui::Context, size: f32, color: Color32) -> egui::Image<'static> {
        let texture = self.texture(ctx);
        egui::Image::from_texture(egui::load::SizedTexture::new(
            texture.id(),
            Vec2::splat(size),
        ))
        .fit_to_exact_size(Vec2::splat(size))
        .tint(color)
    }
}

/// Space an [`icon_button`] keeps around its glyph.
pub const ICON_BUTTON_PAD: f32 = 12.0;

/// A frameless icon control: `color` at rest, `hover` when pointed at or
/// focused, greyed when disabled. `label` names it for screen readers; the
/// caller adds the tooltip, so one with a shortcut shows a single tooltip.
pub fn icon_button(
    ui: &mut egui::Ui,
    icon: Icon,
    size: f32,
    color: Color32,
    hover: Color32,
    label: &str,
) -> egui::Response {
    icon_button_with_id(ui, None, icon, size, color, hover, label)
}

/// An [`icon_button`] with its own id, for a button that stands for
/// something that changes under it (the playing song), so a press on one
/// cannot become a click on the next.
pub fn icon_button_with_id(
    ui: &mut egui::Ui,
    id: Option<egui::Id>,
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
    let (rect, response) = match id {
        Some(id) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(edge), Sense::hover());
            (rect, ui.interact(rect, id, sense))
        }
        None => ui.allocate_exact_size(Vec2::splat(edge), sense),
    };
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
        icon.image(ui.ctx(), size, tint).paint_at(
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
    response
}

/// The round accent button for Play and Pause, `diameter` points across.
/// Like [`icon_button`], the caller adds its tooltip.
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
        icon.image(ui.ctx(), glyph_size, glyph).paint_at(
            ui,
            egui::Rect::from_center_size(rect.center() + nudge, Vec2::splat(glyph_size)),
        );
    }
    if response.has_focus() {
        // Inside the button's own square, so no pane clips it.
        let stroke = ui.visuals().widgets.active.bg_stroke;
        ui.painter()
            .circle_stroke(rect.center(), diameter / 2.0 - stroke.width / 2.0, stroke);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_has_a_drawn_mask() {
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
            Icon::Lyrics,
            Icon::Close,
        ] {
            let mask = icon.mask();
            assert_eq!(mask.len(), SIDE * SIDE, "{icon:?}");
            // Something is drawn, and not the whole square.
            let covered = mask.iter().filter(|&&a| a > 128).count();
            assert!(
                covered > 20 && covered < SIDE * SIDE / 2,
                "{icon:?}: {covered}"
            );
        }
        // Filled shapes cover more than outlines.
        let coverage = |icon: Icon| icon.mask().iter().map(|&a| a as u32).sum::<u32>();
        assert!(coverage(Icon::Play) > coverage(Icon::Back));
    }
}
