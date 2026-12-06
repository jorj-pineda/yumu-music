//! Bounded GPU texture cache and painting helpers for album, artist, and
//! playlist artwork.
//!
//! Views read textures from an immutable [`ArtworkCache`] and emit
//! [`Action::LoadArtwork`] when a visible cover is missing; network fetches and
//! image decoding always run on the backend runtime.

use std::collections::{HashMap, HashSet, VecDeque};

use eframe::egui::{self, CornerRadius, Stroke};

use super::Action;
use crate::backend::{ArtworkKey, DecodedImage};
use crate::theme::Palette;

/// Decoded pixel size for 40×40 logical-pixel list thumbnails (crisp at 2x DPI).
pub const ROW_ART_PX: u32 = 96;

/// Decoded pixel size for 112×112 logical-pixel detail headers (crisp at 2x DPI).
pub const HEADER_ART_PX: u32 = 224;

/// Maximum GPU textures kept in memory (~5 MB worst case across mixed sizes).
const MAX_TEXTURES: usize = 128;

/// Maximum failed URLs remembered so broken thumbnails are not retried every frame.
const MAX_FAILED: usize = 256;

/// Bounded cache of decoded artwork textures owned by [`crate::app::App`].
#[derive(Default)]
pub struct ArtworkCache {
    textures: HashMap<ArtworkKey, egui::TextureHandle>,
    order: VecDeque<ArtworkKey>,
    in_flight: HashSet<ArtworkKey>,
    failed: HashSet<ArtworkKey>,
    failed_order: VecDeque<ArtworkKey>,
}

impl ArtworkCache {
    pub fn get(&self, key: &ArtworkKey) -> Option<&egui::TextureHandle> {
        self.textures.get(key)
    }

    pub fn should_request(&self, key: &ArtworkKey) -> bool {
        !self.textures.contains_key(key)
            && !self.in_flight.contains(key)
            && !self.failed.contains(key)
    }

    /// Record `key` as in-flight. Returns `true` if the caller should start a
    /// fetch, or `false` if it is already cached, in-flight, or known failed.
    pub fn mark_in_flight(&mut self, key: ArtworkKey) -> bool {
        if !self.should_request(&key) {
            return false;
        }
        self.in_flight.insert(key);
        true
    }

    /// Complete an in-flight artwork request, uploading a GPU texture on
    /// success or remembering the failure so the view does not retry every frame.
    pub fn finish(&mut self, ctx: &egui::Context, key: ArtworkKey, image: Option<DecodedImage>) {
        if !self.in_flight.remove(&key) {
            return;
        }
        if let Some(decoded) = image
            && let Some(color_image) = to_color_image(&decoded)
        {
            self.insert_texture(ctx, key, color_image);
        } else {
            self.mark_failed(key);
        }
    }

    /// Forget previously failed thumbnails (e.g. when the user clicks Refresh
    /// or Retry after reconnecting).
    pub fn clear_failed(&mut self) {
        self.failed.clear();
        self.failed_order.clear();
    }

    fn insert_texture(
        &mut self,
        ctx: &egui::Context,
        key: ArtworkKey,
        color_image: egui::ColorImage,
    ) {
        if self.textures.contains_key(&key) {
            return;
        }
        if self.textures.len() >= MAX_TEXTURES
            && let Some(oldest) = self.order.pop_front()
        {
            self.textures.remove(&oldest);
        }
        let name = format!("yumu-art:{}:{}", key.target_px, key.url);
        let handle = ctx.load_texture(name, color_image, egui::TextureOptions::LINEAR);
        self.order.push_back(key.clone());
        self.textures.insert(key, handle);
    }

    fn mark_failed(&mut self, key: ArtworkKey) {
        if self.failed.contains(&key) {
            return;
        }
        if self.failed.len() >= MAX_FAILED
            && let Some(oldest) = self.failed_order.pop_front()
        {
            self.failed.remove(&oldest);
        }
        self.failed_order.push_back(key.clone());
        self.failed.insert(key);
    }
}

fn to_color_image(decoded: &DecodedImage) -> Option<egui::ColorImage> {
    let [w, h] = decoded.size;
    let expected = w.checked_mul(h)?.checked_mul(4)?;
    if w == 0 || h == 0 || decoded.rgba.len() != expected {
        return None;
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [w, h],
        &decoded.rgba,
    ))
}

/// Visual style and decode resolution for a painted cover thumbnail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtStyle {
    RowSquare,
    RowCircle,
    HeaderSquare,
    HeaderCircle,
}

impl ArtStyle {
    pub fn target_px(self) -> u32 {
        match self {
            Self::RowSquare | Self::RowCircle => ROW_ART_PX,
            Self::HeaderSquare | Self::HeaderCircle => HEADER_ART_PX,
        }
    }

    pub fn rounding(self) -> CornerRadius {
        match self {
            Self::RowSquare => CornerRadius::same(4),
            Self::RowCircle => CornerRadius::same(20),
            Self::HeaderSquare => CornerRadius::same(8),
            Self::HeaderCircle => CornerRadius::same(56),
        }
    }
}

/// Paint artwork into `rect` when visible, or a placeholder surface box while
/// loading. Emits [`Action::LoadArtwork`] the first time an uncached visible
/// URL is drawn.
pub fn paint(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    url: &str,
    style: ArtStyle,
    palette: &Palette,
    cache: &ArtworkCache,
    actions: &mut Vec<Action>,
) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    let rounding = style.rounding();
    let key = ArtworkKey {
        url: url.to_string(),
        target_px: style.target_px(),
    };
    if let Some(handle) = cache.get(&key) {
        egui::Image::from_texture(egui::load::SizedTexture::from_handle(handle))
            .corner_radius(rounding)
            .paint_at(ui, rect);
        return;
    }
    ui.painter().rect_filled(rect, rounding, palette.surface);
    ui.painter().rect_stroke(
        rect,
        rounding,
        Stroke::new(1.0, palette.outline),
        egui::StrokeKind::Inside,
    );
    if cache.should_request(&key) {
        actions.push(Action::LoadArtwork(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: usize) -> ArtworkKey {
        ArtworkKey {
            url: format!("https://example.com/{n}.jpg"),
            target_px: ROW_ART_PX,
        }
    }

    fn pixel_image() -> DecodedImage {
        DecodedImage {
            size: [2, 2],
            rgba: vec![200; 16],
        }
    }

    #[test]
    fn evicts_oldest_texture_at_capacity_and_deduplicates_in_flight() {
        let ctx = egui::Context::default();
        let mut cache = ArtworkCache::default();

        let first = key(0);
        assert!(cache.mark_in_flight(first.clone()));
        assert!(!cache.mark_in_flight(first.clone()));
        cache.finish(&ctx, first.clone(), Some(pixel_image()));
        assert!(cache.get(&first).is_some());
        assert!(!cache.should_request(&first));

        for i in 1..=MAX_TEXTURES {
            let k = key(i);
            assert!(cache.mark_in_flight(k.clone()));
            cache.finish(&ctx, k, Some(pixel_image()));
        }

        assert_eq!(cache.textures.len(), MAX_TEXTURES);
        assert!(cache.get(&first).is_none(), "oldest texture evicted");
        assert!(cache.get(&key(MAX_TEXTURES)).is_some());
    }

    #[test]
    fn failed_artwork_is_remembered_until_cleared() {
        let ctx = egui::Context::default();
        let mut cache = ArtworkCache::default();
        let k = key(42);

        assert!(cache.mark_in_flight(k.clone()));
        cache.finish(&ctx, k.clone(), None);
        assert!(!cache.should_request(&k));

        cache.clear_failed();
        assert!(cache.should_request(&k));
    }
}
