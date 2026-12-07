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
    /// Bumped on [`Self::clear`] so late completions from before a cache reset
    /// (such as sign-out) cannot consume or poison a newer request for the same
    /// key.
    generation: u64,
    textures: HashMap<ArtworkKey, egui::TextureHandle>,
    order: VecDeque<ArtworkKey>,
    in_flight: HashSet<ArtworkKey>,
    /// Decoded responses waiting for the current draw pass to confirm visibility
    /// before uploading a GPU texture (unseen responses are discarded at end of frame).
    staged: HashMap<ArtworkKey, DecodedImage>,
    failed: HashSet<ArtworkKey>,
    failed_order: VecDeque<ArtworkKey>,
}

impl ArtworkCache {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn get(&self, key: &ArtworkKey) -> Option<&egui::TextureHandle> {
        self.textures.get(key)
    }

    pub fn is_staged(&self, key: &ArtworkKey) -> bool {
        self.staged.contains_key(key)
    }

    pub fn should_request(&self, key: &ArtworkKey) -> bool {
        !self.textures.contains_key(key)
            && !self.in_flight.contains(key)
            && !self.staged.contains_key(key)
            && !self.failed.contains(key)
    }

    /// Record `key` as in-flight after the backend admitted the request.
    pub fn mark_in_flight(&mut self, key: ArtworkKey) {
        self.in_flight.insert(key);
    }

    /// Receive a completed backend artwork response. Responses from an older
    /// generation (before [`Self::clear`]) are ignored so they cannot remove a
    /// newer in-flight request for the same key. Successful images are staged
    /// until the current frame confirms the cover is still visible; failures
    /// are remembered so the view does not retry every frame.
    pub fn receive(&mut self, generation: u64, key: ArtworkKey, image: Option<DecodedImage>) {
        if generation != self.generation || !self.in_flight.remove(&key) {
            return;
        }
        if let Some(decoded) = image {
            self.staged.insert(key, decoded);
        } else {
            self.mark_failed(key);
        }
    }

    /// Upload a staged image confirmed visible during this frame. Returns
    /// `true` if a new texture was uploaded.
    pub fn upload_staged(&mut self, ctx: &egui::Context, key: &ArtworkKey) -> bool {
        let Some(decoded) = self.staged.remove(key) else {
            return false;
        };
        if let Some(color_image) = to_color_image(&decoded) {
            self.insert_texture(ctx, key.clone(), color_image);
            true
        } else {
            self.mark_failed(key.clone());
            false
        }
    }

    /// Drop any decoded responses whose covers were not visible this frame so
    /// off-screen or navigated-away artwork never uploads or evicts live covers.
    pub fn discard_staged(&mut self) {
        self.staged.clear();
    }

    /// Forget previously failed thumbnails (e.g. when the user clicks Refresh
    /// or Retry after reconnecting).
    pub fn clear_failed(&mut self) {
        self.failed.clear();
        self.failed_order.clear();
    }

    /// Drop all cached textures, staged images, in-flight entries, and failed
    /// URLs (for example on sign-out so private account artwork does not linger
    /// in memory and in-flight private responses are discarded).
    pub fn clear(&mut self) {
        self.generation += 1;
        self.textures.clear();
        self.order.clear();
        self.in_flight.clear();
        self.staged.clear();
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
    if cache.is_staged(&key) {
        actions.push(Action::UploadArtwork(key));
    } else if cache.should_request(&key) {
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
    fn evicts_oldest_texture_at_capacity_and_uploads_only_confirmed_visible_keys() {
        let ctx = egui::Context::default();
        let mut cache = ArtworkCache::default();

        let first = key(0);
        let gen0 = cache.generation();
        assert!(cache.should_request(&first));
        cache.mark_in_flight(first.clone());
        assert!(!cache.should_request(&first));
        cache.receive(gen0, first.clone(), Some(pixel_image()));
        assert!(
            cache.get(&first).is_none(),
            "staged until confirmed visible"
        );
        assert!(cache.upload_staged(&ctx, &first));
        assert!(cache.get(&first).is_some());
        assert!(!cache.should_request(&first));

        // Unseen staged response is discarded without uploading or evicting.
        let unseen = key(999);
        cache.mark_in_flight(unseen.clone());
        cache.receive(gen0, unseen.clone(), Some(pixel_image()));
        cache.discard_staged();
        assert!(cache.get(&unseen).is_none());
        assert!(cache.should_request(&unseen));

        for i in 1..=MAX_TEXTURES {
            let k = key(i);
            cache.mark_in_flight(k.clone());
            cache.receive(gen0, k.clone(), Some(pixel_image()));
            assert!(cache.upload_staged(&ctx, &k));
        }

        assert_eq!(cache.textures.len(), MAX_TEXTURES);
        assert!(cache.get(&first).is_none(), "oldest texture evicted");
        assert!(cache.get(&key(MAX_TEXTURES)).is_some());
    }

    #[test]
    fn failed_artwork_is_remembered_until_cleared() {
        let mut cache = ArtworkCache::default();
        let k = key(42);
        let gen0 = cache.generation();

        cache.mark_in_flight(k.clone());
        cache.receive(gen0, k.clone(), None);
        assert!(!cache.should_request(&k));

        cache.clear_failed();
        assert!(cache.should_request(&k));
    }

    #[test]
    fn clear_bumps_generation_so_late_failure_cannot_consume_new_request() {
        let ctx = egui::Context::default();
        let mut cache = ArtworkCache::default();
        let shared = key(7);

        let old_gen = cache.generation();
        cache.mark_in_flight(shared.clone());

        // Sign-out clears the cache, then Home re-requests the same cover URL.
        cache.clear();
        let new_gen = cache.generation();
        assert!(new_gen > old_gen);
        assert!(cache.should_request(&shared));
        cache.mark_in_flight(shared.clone());

        // Old request fails first: must be ignored and must not mark failed or
        // remove the new in-flight entry.
        cache.receive(old_gen, shared.clone(), None);
        assert!(!cache.should_request(&shared));

        // New request succeeds and uploads cleanly.
        cache.receive(new_gen, shared.clone(), Some(pixel_image()));
        assert!(cache.upload_staged(&ctx, &shared));
        assert!(cache.get(&shared).is_some());
    }
}
