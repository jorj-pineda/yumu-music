//! The Home page: public YouTube Music browse sections (New releases, Top
//! artists, and Charts).

// The cards and shelves follow Spotifast (MIT), src/ui/widgets.rs: a cover
// over a one-line title and a two-line subtitle, in a row that scrolls
// sideways.

use eframe::egui::{self, CornerRadius, RichText, Sense, Stroke, vec2};

use super::artwork::{self, ArtStyle, ArtworkCache};
use super::{Action, Page};
use crate::backend::{DetailKind, HomeFeed, Row};
use crate::theme::Palette;

/// What the Home page currently holds.
#[derive(Default)]
pub struct HomeView {
    /// Counts Home fetch requests so answers to older ones are dropped.
    pub request: u64,
    pub state: HomeLoad,
}

#[derive(Debug, Default, PartialEq)]
pub enum HomeLoad {
    #[default]
    Idle,
    Loading,
    Loaded(HomeFeed),
    Failed(String),
}

pub fn show(
    ui: &mut egui::Ui,
    home: &HomeView,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.horizontal(|ui| {
        ui.heading(Page::Home.title());
        if !matches!(home.state, HomeLoad::Loading) {
            ui.add_space(8.0);
            if super::clicked(&ui.button("Refresh")) {
                actions.push(Action::RefreshHome);
            }
        }
    });
    ui.add_space(8.0);

    match &home.state {
        HomeLoad::Idle | HomeLoad::Loading => {
            // Static status text instead of a spinner so loading costs 0% idle CPU.
            ui.label(RichText::new("Loading…").weak());
        }
        HomeLoad::Failed(why) => {
            ui.colored_label(ui.visuals().error_fg_color, why);
            ui.add_space(8.0);
            if super::clicked(&ui.button("Retry")) {
                actions.push(Action::RefreshHome);
            }
        }
        HomeLoad::Loaded(feed) if feed.is_empty() => {
            ui.label(RichText::new("Nothing to show right now.").weak());
        }
        HomeLoad::Loaded(feed) => {
            egui::ScrollArea::vertical()
                .id_salt("home_scroll")
                .auto_shrink(false)
                .show(ui, |ui| {
                    let mut first = true;
                    for (heading, kind, rows) in [
                        (
                            "New releases",
                            DetailKind::Album,
                            feed.new_releases.as_slice(),
                        ),
                        (
                            "Top artists",
                            DetailKind::Artist,
                            feed.top_artists.as_slice(),
                        ),
                        ("Charts", DetailKind::Playlist, feed.charts.as_slice()),
                    ] {
                        if rows.is_empty() {
                            continue;
                        }
                        if !first {
                            ui.add_space(16.0);
                        }
                        first = false;
                        draw_section(ui, heading, kind, rows, artwork, palette, actions);
                    }
                });
        }
    }
}

/// The cover's side, the size detail-page headers use, so a cover shown in
/// both places is decoded once.
const CARD_ART: f32 = 112.0;
/// Space around the cover inside a card's hover background.
const CARD_PAD: f32 = 10.0;
const CARD_WIDTH: f32 = CARD_ART + 2.0 * CARD_PAD;
const CARD_GAP: f32 = 6.0;

fn draw_section(
    ui: &mut egui::Ui,
    heading: &str,
    kind: DetailKind,
    rows: &[Row],
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.label(RichText::new(heading).strong().size(16.0));
    ui.add_space(4.0);
    let mut focused = None;
    egui::ScrollArea::horizontal()
        .id_salt(("home_shelf", heading))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = CARD_GAP;
                for row in rows {
                    let card = draw_card(ui, row, kind, artwork, palette, actions);
                    if card.gained_focus() {
                        focused = Some(card.rect);
                    }
                    if super::clicked(&card) {
                        actions.push(Action::Open(Page::detail(
                            kind,
                            row.id.clone(),
                            row.title.clone(),
                        )));
                    }
                }
            });
        });
    // The shelf scrolls a newly focused card into view sideways but swallows
    // the vertical part, so the page scrolls it into view from out here.
    if let Some(rect) = focused {
        ui.scroll_to_rect(rect, None);
    }
}

/// One card: the cover over the title and up to two lines of subtitle.
fn draw_card(
    ui: &mut egui::Ui,
    row: &Row,
    kind: DetailKind,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) -> egui::Response {
    let style = ui.style();
    let title_font = egui::TextStyle::Body.resolve(style);
    let subtitle_font = egui::TextStyle::Small.resolve(style);
    let (title_row, subtitle_row) = ui.fonts_mut(|fonts| {
        (
            fonts.row_height(&title_font),
            fonts.row_height(&subtitle_font),
        )
    });
    // Every card keeps room for two subtitle lines, so covers line up.
    let height = CARD_PAD + CARD_ART + 8.0 + title_row + 2.0 + 2.0 * subtitle_row + CARD_PAD;
    let (rect, response) = ui.allocate_exact_size(vec2(CARD_WIDTH, height), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &row.title)
    });
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if !ui.is_rect_visible(rect) {
        return response;
    }
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), palette.surface_hover);
    }
    let cover = egui::Rect::from_min_size(
        rect.min + vec2(CARD_PAD, CARD_PAD),
        vec2(CARD_ART, CARD_ART),
    );
    let style = match kind {
        DetailKind::Artist => ArtStyle::HeaderCircle,
        DetailKind::Album | DetailKind::Playlist => ArtStyle::HeaderSquare,
    };
    match &row.artwork {
        Some(url) => artwork::paint(ui, cover, url, style, palette, artwork, actions),
        None => {
            ui.painter()
                .rect_filled(cover, style.rounding(), palette.surface);
        }
    }
    let text_left = rect.left() + CARD_PAD;
    let title_top = cover.bottom() + 8.0;
    let title = elided(ui, &row.title, title_font, palette.text, 1);
    ui.painter()
        .galley(egui::pos2(text_left, title_top), title, palette.text);
    let subtitle = elided(ui, &row.subtitle, subtitle_font, palette.secondary, 2);
    ui.painter().galley(
        egui::pos2(text_left, title_top + title_row + 2.0),
        subtitle,
        palette.secondary,
    );
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.5, palette.text),
            egui::StrokeKind::Inside,
        );
    }
    if response.hovered() {
        response.on_hover_text(format!("{}\n{}", row.title, row.subtitle))
    } else {
        response
    }
}

/// `text` laid out to the card's width in at most `rows` lines, ending in
/// "…" when cut.
fn elided(
    ui: &egui::Ui,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    rows: usize,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_string(),
        egui::TextFormat::simple(font, color),
    );
    job.wrap.max_width = CARD_ART;
    job.wrap.max_rows = rows;
    job.wrap.overflow_character = Some('…');
    ui.fonts_mut(|fonts| fonts.layout_job(job))
}
