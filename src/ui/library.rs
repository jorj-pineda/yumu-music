//! Signed-in Library view: account/Premium status banner plus browsable
//! Playlists (including Liked Music) and Albums tabs.

use eframe::egui::{self, RichText};

use super::artwork::{ArtStyle, ArtworkCache};
use super::detail::draw_nav_row;
use super::{Action, Page};
use crate::backend::{DetailKind, LibraryData, PremiumStatus};
use crate::theme::Palette;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LibraryTab {
    #[default]
    Playlists,
    Albums,
}

impl LibraryTab {
    pub const ALL: [Self; 2] = [Self::Playlists, Self::Albums];

    pub fn label(self) -> &'static str {
        match self {
            Self::Playlists => "Playlists",
            Self::Albums => "Albums",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum LibraryLoad {
    #[default]
    Idle,
    Loading,
    Loaded(LibraryData),
    Failed(String),
}

#[derive(Default)]
pub struct LibraryView {
    /// Counts library fetches so stale answers from earlier refreshes or
    /// previous sign-ins are dropped.
    pub request: u64,
    /// Counts "load more" continuation batches for large libraries.
    pub more_request: u64,
    /// Which section is currently loading another continuation batch, if any.
    pub loading_more: Option<LibraryTab>,
    pub more_playlists_error: Option<String>,
    pub more_albums_error: Option<String>,
    pub tab: LibraryTab,
    pub state: LibraryLoad,
}

impl LibraryView {
    pub fn more_error(&self, tab: LibraryTab) -> Option<&str> {
        match tab {
            LibraryTab::Playlists => self.more_playlists_error.as_deref(),
            LibraryTab::Albums => self.more_albums_error.as_deref(),
        }
    }

    pub fn set_more_error(&mut self, tab: LibraryTab, error: Option<String>) {
        match tab {
            LibraryTab::Playlists => self.more_playlists_error = error,
            LibraryTab::Albums => self.more_albums_error = error,
        }
    }
}

pub fn show_signed_in(
    ui: &mut egui::Ui,
    premium: &PremiumStatus,
    sign_out_error: Option<&str>,
    library: &LibraryView,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.horizontal(|ui| {
        ui.heading("Library");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if super::clicked(&ui.button("Sign out")) {
                actions.push(Action::SignOut);
            }
            let refresh = ui.add_enabled(
                !matches!(library.state, LibraryLoad::Loading),
                egui::Button::new("Refresh"),
            );
            if super::clicked(&refresh) {
                actions.push(Action::RefreshLibrary);
            }
        });
    });
    ui.add_space(6.0);

    match premium {
        PremiumStatus::Checking => {
            ui.label(RichText::new("Checking YouTube Music Premium status…").weak());
        }
        PremiumStatus::Premium => {
            ui.label(RichText::new("Signed in · YouTube Music Premium").weak());
        }
        PremiumStatus::Free => {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(
                        "Signed in (free account) · Playback in Yumu requires YouTube Music Premium.",
                    )
                    .weak(),
                );
                if super::clicked(&ui.button("Recheck status")) {
                    actions.push(Action::RetryPremiumCheck);
                }
            });
        }
        PremiumStatus::Failed(why) => {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(ui.visuals().error_fg_color, why);
                let retry = egui::Button::new(RichText::new("Retry").color(palette.on_accent))
                    .fill(palette.accent);
                if super::clicked(&ui.add(retry)) {
                    actions.push(Action::RetryPremiumCheck);
                }
            });
        }
    }
    if let Some(why) = sign_out_error {
        ui.add_space(4.0);
        ui.colored_label(ui.visuals().error_fg_color, why);
    }

    ui.add_space(10.0);
    ui.horizontal(|ui| {
        for tab in LibraryTab::ALL {
            let active = library.tab == tab;
            let label = if active {
                RichText::new(tab.label()).color(palette.on_accent)
            } else {
                RichText::new(tab.label())
            };
            if super::clicked(&ui.selectable_label(active, label)) && !active {
                actions.push(Action::LibraryTab(tab));
            }
        }
    });
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);

    match &library.state {
        LibraryLoad::Idle | LibraryLoad::Loading => {
            ui.label(RichText::new("Loading your library…").weak());
        }
        LibraryLoad::Failed(why) => {
            ui.colored_label(ui.visuals().error_fg_color, why);
            ui.add_space(8.0);
            let retry = egui::Button::new(RichText::new("Retry").color(palette.on_accent))
                .fill(palette.accent);
            if super::clicked(&ui.add(retry)) {
                actions.push(Action::RefreshLibrary);
            }
        }
        LibraryLoad::Loaded(data) => {
            let section = match library.tab {
                LibraryTab::Playlists => &data.playlists,
                LibraryTab::Albums => &data.albums,
            };
            let section = match section {
                Ok(section) => section,
                Err(why) => {
                    ui.colored_label(ui.visuals().error_fg_color, why);
                    ui.add_space(8.0);
                    let retry = egui::Button::new(RichText::new("Retry").color(palette.on_accent))
                        .fill(palette.accent);
                    if super::clicked(&ui.add(retry)) {
                        actions.push(Action::RefreshLibrary);
                    }
                    return;
                }
            };
            if section.rows.is_empty() && section.next_token.is_none() {
                let empty = match library.tab {
                    LibraryTab::Playlists => "No saved playlists yet.",
                    LibraryTab::Albums => "No saved albums yet.",
                };
                ui.label(RichText::new(empty).weak());
                return;
            }
            let loading_this = library.loading_more == Some(library.tab);
            let any_loading_more = library.loading_more.is_some();
            let more_error = library.more_error(library.tab);
            egui::ScrollArea::vertical()
                .id_salt(("library_scroll", library.tab))
                .auto_shrink(false)
                .show(ui, |ui| {
                    for row in &section.rows {
                        if draw_nav_row(ui, row, ArtStyle::RowSquare, artwork, palette, actions) {
                            let page = match library.tab {
                                LibraryTab::Playlists => {
                                    Page::library_playlist(row.id.clone(), row.title.clone())
                                }
                                LibraryTab::Albums if row.id.starts_with("VL") => {
                                    Page::library_playlist(row.id.clone(), row.title.clone())
                                }
                                LibraryTab::Albums => Page::detail(
                                    DetailKind::Album,
                                    row.id.clone(),
                                    row.title.clone(),
                                ),
                            };
                            actions.push(Action::Open(page));
                        }
                    }
                    if section.next_token.is_some() {
                        ui.add_space(10.0);
                        if let Some(why) = more_error {
                            ui.colored_label(ui.visuals().error_fg_color, why);
                            ui.add_space(4.0);
                        }
                        let label = if loading_this {
                            "Loading more…"
                        } else {
                            match library.tab {
                                LibraryTab::Playlists => "Load more playlists",
                                LibraryTab::Albums => "Load more albums",
                            }
                        };
                        let resp = ui.add_enabled(!any_loading_more, egui::Button::new(label));
                        if resp.gained_focus() {
                            resp.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
                        }
                        if super::clicked(&resp) {
                            actions.push(Action::LoadMoreLibrary(library.tab));
                        }
                    }
                });
        }
    }
}
