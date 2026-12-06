//! The Home page: public YouTube Music browse sections (New releases, Top
//! artists, and Charts).

use eframe::egui::{self, RichText};

use super::artwork::ArtworkCache;
use super::detail::{draw_nav_row, row_art_style};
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

fn draw_section(
    ui: &mut egui::Ui,
    heading: &str,
    kind: DetailKind,
    rows: &[Row],
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let art_style = row_art_style(kind);
    ui.label(RichText::new(heading).strong().size(16.0));
    ui.add_space(6.0);
    for row in rows {
        if draw_nav_row(ui, row, art_style, artwork, palette, actions) {
            actions.push(Action::Open(Page::detail(
                kind,
                row.id.clone(),
                row.title.clone(),
            )));
        }
    }
}
