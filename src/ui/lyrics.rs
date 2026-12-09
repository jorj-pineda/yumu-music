//! The words of the playing song, in a panel on the right.
//
// The side panel follows Spotifast (MIT), src/ui/lyrics.rs. YouTube Music's
// lyrics are plain text without timings, so there is no line to follow.

use eframe::egui::{self, Align, Layout, RichText};

use super::Action;
use super::icons::{Icon, icon_button};
use crate::backend::{Lyrics, PlayTrack};
use crate::theme::Palette;

/// What the panel holds for the song it was opened on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LyricsLoad {
    #[default]
    Idle,
    Loading,
    /// `None` when YouTube Music has no lyrics for the song.
    Loaded(Option<Lyrics>),
    Failed(String),
}

#[derive(Default)]
pub struct LyricsView {
    pub open: bool,
    /// Numbers each fetch, so a late answer for an earlier song is dropped.
    pub request: u64,
    /// The song `state` belongs to.
    pub video_id: Option<String>,
    pub state: LyricsLoad,
}

impl LyricsView {
    /// The song the panel should show the words of, if it needs fetching:
    /// only while open, and only when the song changed. Marks it loading.
    pub fn wanted(&mut self, playing: Option<&str>) -> Option<(String, u64)> {
        if !self.open || self.video_id.as_deref() == playing {
            return None;
        }
        self.video_id = playing.map(str::to_string);
        self.request += 1;
        match playing {
            Some(id) => {
                self.state = LyricsLoad::Loading;
                Some((id.to_string(), self.request))
            }
            None => {
                self.state = LyricsLoad::Idle;
                None
            }
        }
    }

    /// Fetches again on the next frame.
    pub fn retry(&mut self) {
        self.video_id = None;
    }
}

pub const PANEL_WIDTH: f32 = 320.0;
/// The page between the sidebar and the panel keeps at least this much, so
/// its rows of buttons (sign-in, Search's tabs) stay whole.
pub const PAGE_MIN_WIDTH: f32 = 400.0;
pub const PANEL_MIN_WIDTH: f32 = 160.0;

pub fn panel(
    ui: &mut egui::Ui,
    view: &LyricsView,
    playing: Option<&PlayTrack>,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let frame = egui::Frame::side_top_panel(ui.style())
        .fill(palette.window)
        .inner_margin(egui::Margin::symmetric(16, 12));
    let widest = (ui.available_width() - PAGE_MIN_WIDTH).clamp(PANEL_MIN_WIDTH, 520.0);
    egui::Panel::right("lyrics")
        .resizable(true)
        .default_size(PANEL_WIDTH.min(widest))
        .min_size(PANEL_MIN_WIDTH)
        .max_size(widest)
        .frame(frame)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Lyrics").heading().strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let close = icon_button(
                        ui,
                        Icon::Close,
                        16.0,
                        palette.secondary,
                        palette.text,
                        "Close lyrics",
                    )
                    .on_hover_text("Close lyrics (L)");
                    if super::clicked(&close) {
                        actions.push(Action::ToggleLyrics);
                    }
                });
            });
            ui.add_space(8.0);
            contents(ui, view, playing, palette, actions);
        });
}

fn contents(
    ui: &mut egui::Ui,
    view: &LyricsView,
    playing: Option<&PlayTrack>,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let Some(track) = playing else {
        ui.label(RichText::new("Play a song to see its lyrics here.").weak());
        return;
    };
    // Whatever is held belongs to another song until the new fetch starts.
    let state = if view.video_id.as_deref() == Some(track.id.as_str()) {
        &view.state
    } else {
        &LyricsLoad::Loading
    };
    ui.add(egui::Label::new(RichText::new(&track.title).strong()).truncate());
    ui.add(egui::Label::new(RichText::new(&track.subtitle).color(palette.secondary)).truncate());
    ui.add_space(12.0);
    match state {
        LyricsLoad::Idle | LyricsLoad::Loading => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Loading lyrics…").weak());
            });
        }
        LyricsLoad::Loaded(None) => {
            ui.label(RichText::new("No lyrics for this song.").weak());
        }
        LyricsLoad::Failed(why) => {
            ui.colored_label(ui.visuals().error_fg_color, why);
            ui.add_space(4.0);
            if super::clicked(&ui.button("Retry")) {
                actions.push(Action::RetryLyrics);
            }
        }
        LyricsLoad::Loaded(Some(lyrics)) => {
            egui::ScrollArea::vertical()
                .id_salt(("lyrics", view.video_id.as_deref()))
                .auto_shrink(false)
                .show(ui, |ui| {
                    let body = RichText::new(&lyrics.body)
                        .size(16.0)
                        .line_height(Some(24.0))
                        .color(palette.text);
                    ui.add(egui::Label::new(body).selectable(true).wrap());
                    if !lyrics.source.is_empty() {
                        ui.add_space(16.0);
                        ui.label(RichText::new(&lyrics.source).small().weak());
                    }
                    ui.add_space(8.0);
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetches_only_while_open_and_once_per_song() {
        let mut view = LyricsView::default();
        assert_eq!(view.wanted(Some("a")), None, "closed");
        view.open = true;
        assert_eq!(view.wanted(Some("a")), Some(("a".to_string(), 1)));
        assert_eq!(view.state, LyricsLoad::Loading);
        assert_eq!(view.wanted(Some("a")), None, "already fetching");
        assert_eq!(view.wanted(Some("b")), Some(("b".to_string(), 2)));
        assert_eq!(view.wanted(None), None);
        assert_eq!(view.state, LyricsLoad::Idle);
        view.video_id = Some("b".into());
        view.retry();
        assert_eq!(view.wanted(Some("b")), Some(("b".to_string(), 4)));
    }
}
