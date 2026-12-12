//! Album, artist, and playlist detail views.
//!
//! Draws whichever detail page is currently open and emits [`Action`]s when
//! the user clicks an artist, album, playlist, or retry button.
//
// The section and track-list layout follows Spotifast (MIT),
// src/ui/collection.rs and src/ui/artist.rs.

use std::collections::{HashSet, VecDeque};

use eframe::egui::{self, Align, CornerRadius, CursorIcon, Label, Layout, RichText, Stroke};

use super::artwork::{self, ArtStyle, ArtworkCache};
use super::{Action, Page};
use crate::backend::{
    AlbumDetail, AlbumRef, ArtistDetail, ArtistRef, Detail, DetailKind, PlayTrack, PlaylistDetail,
    Row, TrackRow,
};
use crate::theme::Palette;

/// Maximum number of recently visited detail pages kept in memory so Back and
/// Forward feel instant without unbounded RAM growth.
const MAX_CACHE: usize = 16;

#[derive(Debug, PartialEq)]
pub enum DetailLoad {
    Loading,
    Loaded(Detail),
    Failed(String),
}

struct CachedDetail {
    kind: DetailKind,
    id: String,
    from_library: bool,
    detail: Detail,
    seen_tv_continuations: HashSet<String>,
}

#[derive(Default)]
pub struct DetailView {
    /// Counts detail requests so answers to earlier navigations are dropped.
    pub request: u64,
    /// Counts playlist pagination requests so late pages are dropped.
    pub more_request: u64,
    /// Whether another page of playlist tracks is currently loading.
    pub loading_more: bool,
    /// Error from the last "load more" request on the current playlist, if any.
    pub more_error: Option<String>,
    /// True if a Library playlist detail request failed while sign-out was in
    /// progress, so it should retry automatically if sign-out leaves the user
    /// signed in.
    pub retry_after_sign_out: bool,
    /// True if a Library playlist pagination request failed while sign-out was
    /// in progress, so it should retry automatically on `StillSignedIn`.
    pub retry_more_after_sign_out: bool,
    /// TV continuation tokens already completed for the currently open playlist,
    /// so a looping server response cannot append duplicate tracks indefinitely.
    pub seen_tv_continuations: HashSet<String>,
    /// The TV continuation token currently in flight for `more_request`, if any.
    pub pending_tv_continuation: Option<String>,
    /// State for the currently open detail page, if any.
    pub current: Option<DetailLoad>,
    /// Bounded LRU cache of recently loaded detail pages, keyed by
    /// `(kind, id, from_library)` so signed-in Library playlists and public
    /// playlists with the same ID never share cached tracks or continuations.
    /// Stores each playlist's completed TV continuation tokens so revisiting a
    /// cached playlist preserves loop protection across Back/Forward navigation.
    cache: VecDeque<CachedDetail>,
}

impl DetailView {
    /// Drop every cached copy of the page with this id, so it is fetched
    /// again on its next visit.
    pub fn forget(&mut self, id: &str) {
        self.cache.retain(|entry| entry.id != id);
    }

    /// Look up a cached detail page and its seen TV continuation tokens,
    /// promoting the entry to most-recent on hit.
    pub fn get_cached(
        &mut self,
        kind: DetailKind,
        id: &str,
        from_library: bool,
    ) -> Option<(Detail, HashSet<String>)> {
        let pos = self
            .cache
            .iter()
            .position(|e| e.kind == kind && e.id == id && e.from_library == from_library)?;
        let entry = self.cache.remove(pos)?;
        let out = (entry.detail.clone(), entry.seen_tv_continuations.clone());
        self.cache.push_back(entry);
        Some(out)
    }

    /// Insert or refresh a detail page and its seen TV continuation tokens in
    /// the bounded cache.
    pub fn insert_cache(
        &mut self,
        kind: DetailKind,
        id: String,
        from_library: bool,
        detail: Detail,
        seen_tv_continuations: HashSet<String>,
    ) {
        if let Some(pos) = self
            .cache
            .iter()
            .position(|e| e.kind == kind && e.id == id && e.from_library == from_library)
        {
            self.cache.remove(pos);
        }
        if self.cache.len() >= MAX_CACHE {
            self.cache.pop_front();
        }
        self.cache.push_back(CachedDetail {
            kind,
            id,
            from_library,
            detail,
            seen_tv_continuations,
        });
    }

    /// Clear all cached detail pages (for example after signing out, so
    /// private library playlists never linger in memory).
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }
}

/// Which detail page is being drawn (its kind, ID, fallback title, and
/// currently playing track ID for highlighting).
#[derive(Clone, Copy)]
pub struct DetailTarget<'a> {
    pub kind: DetailKind,
    pub id: &'a str,
    pub fallback_title: &'a str,
    pub playing_id: Option<&'a str>,
}

pub fn show(
    ui: &mut egui::Ui,
    target: DetailTarget<'_>,
    view: &DetailView,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    match &view.current {
        None | Some(DetailLoad::Loading) => {
            ui.heading(target.fallback_title);
            ui.add_space(6.0);
            ui.label(RichText::new("Loading…").weak());
        }
        Some(DetailLoad::Failed(why)) => {
            ui.heading(target.fallback_title);
            ui.add_space(8.0);
            ui.colored_label(ui.visuals().error_fg_color, why);
            ui.add_space(10.0);
            if super::clicked(&ui.button("Retry")) {
                actions.push(Action::RetryDetail);
            }
        }
        Some(DetailLoad::Loaded(detail)) => {
            egui::ScrollArea::vertical()
                .id_salt((target.kind, target.id))
                .auto_shrink(false)
                .show(ui, |ui| match detail {
                    Detail::Album(album) => {
                        show_album(ui, album, target.playing_id, artwork, palette, actions)
                    }
                    Detail::Playlist(playlist) => show_playlist(
                        ui,
                        playlist,
                        target.id,
                        // A mix has no title of its own: the page names it.
                        if playlist.title.is_empty() {
                            target.fallback_title
                        } else {
                            &playlist.title
                        },
                        target.playing_id,
                        view,
                        artwork,
                        palette,
                        actions,
                    ),
                    Detail::Artist(artist) => {
                        show_artist(ui, artist, target.playing_id, artwork, palette, actions)
                    }
                });
        }
    }
}

fn emit_play_tracks(
    tracks: &[TrackRow],
    start: usize,
    fallback_artists: &[ArtistRef],
    fallback_album: Option<&AlbumRef>,
    fallback_artwork: Option<&str>,
    from: Option<&str>,
    actions: &mut Vec<Action>,
) {
    let mut queue = Vec::new();
    let mut start_index = 0;
    for (i, t) in tracks.iter().enumerate() {
        if t.id.is_empty() {
            continue;
        }
        if i == start {
            start_index = queue.len();
        }
        queue.push(PlayTrack::from_track_row(
            t,
            fallback_artists,
            fallback_album,
            fallback_artwork,
        ));
    }
    if !queue.is_empty() {
        actions.push(Action::PlayQueue {
            tracks: queue,
            start_index,
            from: from.map(str::to_owned),
        });
    }
}

fn show_album(
    ui: &mut egui::Ui,
    album: &AlbumDetail,
    playing_id: Option<&str>,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let album_ref = AlbumRef {
        id: (!album.id.is_empty()).then(|| album.id.clone()),
        name: album.title.clone(),
    };
    ui.horizontal(|ui| {
        if let Some(url) = &album.artwork {
            let (_, art_rect) = ui.allocate_space(egui::vec2(112.0, 112.0));
            artwork::paint(
                ui,
                art_rect,
                url,
                ArtStyle::HeaderSquare,
                palette,
                artwork,
                actions,
            );
            ui.add_space(8.0);
        }
        ui.vertical(|ui| {
            ui.heading(&album.title);
            if !album.artists.is_empty() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for (i, artist) in album.artists.iter().enumerate() {
                        if i > 0 {
                            ui.label(RichText::new(",").weak());
                        }
                        if let Some(id) = &artist.id {
                            let button = ui.button(&artist.name);
                            if button.gained_focus() {
                                button.scroll_to_me_animation(
                                    None,
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                            if super::clicked(&button) {
                                actions.push(Action::Open(Page::detail(
                                    DetailKind::Artist,
                                    id.clone(),
                                    artist.name.clone(),
                                )));
                            }
                        } else {
                            ui.label(&artist.name);
                        }
                    }
                });
            }
            if !album.subtitle.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(&album.subtitle).weak());
            }
            if album.tracks.iter().any(|t| !t.id.is_empty()) {
                ui.add_space(8.0);
                let play = egui::Button::new(RichText::new("Play").color(palette.on_accent))
                    .fill(palette.accent);
                if super::clicked(&ui.add(play)) {
                    emit_play_tracks(
                        &album.tracks,
                        0,
                        &album.artists,
                        Some(&album_ref),
                        album.artwork.as_deref(),
                        None,
                        actions,
                    );
                }
            }
        });
    });
    if let Some(desc) = &album.description {
        ui.add_space(8.0);
        draw_description(ui, ("album", &album.id), desc, palette);
    }
    ui.add_space(12.0);
    ui.separator();
    ui.add_space(4.0);
    if album.tracks.is_empty() {
        ui.label(RichText::new("No tracks listed for this album.").weak());
    } else {
        for (i, track) in album.tracks.iter().enumerate() {
            if draw_track_row(
                ui,
                track,
                playing_id == Some(track.id.as_str()),
                &|| {
                    PlayTrack::from_track_row(
                        track,
                        &album.artists,
                        Some(&album_ref),
                        album.artwork.as_deref(),
                    )
                },
                artwork,
                palette,
                actions,
            ) && !track.id.is_empty()
            {
                emit_play_tracks(
                    &album.tracks,
                    i,
                    &album.artists,
                    Some(&album_ref),
                    album.artwork.as_deref(),
                    None,
                    actions,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_playlist(
    ui: &mut egui::Ui,
    playlist: &PlaylistDetail,
    id: &str,
    title: &str,
    playing_id: Option<&str>,
    view: &DetailView,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.horizontal(|ui| {
        if let Some(url) = &playlist.artwork {
            let (_, art_rect) = ui.allocate_space(egui::vec2(112.0, 112.0));
            artwork::paint(
                ui,
                art_rect,
                url,
                ArtStyle::HeaderSquare,
                palette,
                artwork,
                actions,
            );
            ui.add_space(8.0);
        }
        ui.vertical(|ui| {
            ui.heading(title);
            if !playlist.subtitle.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(&playlist.subtitle).weak());
            }
            if playlist.tracks.iter().any(|t| !t.id.is_empty()) {
                ui.add_space(8.0);
                let play = egui::Button::new(RichText::new("Play").color(palette.on_accent))
                    .fill(palette.accent);
                if super::clicked(&ui.add(play)) {
                    emit_play_tracks(
                        &playlist.tracks,
                        0,
                        &[],
                        None,
                        playlist.artwork.as_deref(),
                        Some(id),
                        actions,
                    );
                }
            }
        });
    });
    if let Some(desc) = &playlist.description {
        ui.add_space(8.0);
        draw_description(ui, ("playlist", &playlist.id), desc, palette);
    }
    ui.add_space(12.0);
    ui.separator();
    ui.add_space(4.0);
    if playlist.tracks.is_empty() && playlist.next_page.is_none() {
        ui.label(RichText::new("No songs in this playlist.").weak());
    } else if !playlist.tracks.is_empty() {
        for (i, track) in playlist.tracks.iter().enumerate() {
            if draw_track_row(
                ui,
                track,
                playing_id == Some(track.id.as_str()),
                &|| PlayTrack::from_track_row(track, &[], None, playlist.artwork.as_deref()),
                artwork,
                palette,
                actions,
            ) && !track.id.is_empty()
            {
                emit_play_tracks(
                    &playlist.tracks,
                    i,
                    &[],
                    None,
                    playlist.artwork.as_deref(),
                    Some(id),
                    actions,
                );
            }
        }
    }
    if playlist.next_page.is_some() {
        ui.add_space(10.0);
        if view.loading_more {
            ui.label(RichText::new("Loading more songs…").weak());
        } else {
            if let Some(why) = &view.more_error {
                ui.colored_label(ui.visuals().error_fg_color, why);
                ui.add_space(6.0);
            }
            let label = if view.more_error.is_some() {
                "Retry loading more songs"
            } else {
                "Load more songs"
            };
            let button = ui.button(label);
            if button.gained_focus() {
                button.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
            }
            // Scrolling to the end of the list loads the next page by itself,
            // as in Spotifast; Liked Music comes 15 songs at a time. After an
            // error the button waits to be pressed, so a failing page is not
            // asked for again every frame.
            let reached_end = view.more_error.is_none() && ui.is_rect_visible(button.rect);
            if super::clicked(&button) || reached_end {
                actions.push(Action::LoadMorePlaylist);
            }
        }
    }
}

fn show_artist(
    ui: &mut egui::Ui,
    artist: &ArtistDetail,
    playing_id: Option<&str>,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let artist_ref = [ArtistRef {
        id: (!artist.id.is_empty()).then(|| artist.id.clone()),
        name: artist.name.clone(),
    }];
    ui.horizontal(|ui| {
        if let Some(url) = &artist.artwork {
            let (_, art_rect) = ui.allocate_space(egui::vec2(112.0, 112.0));
            artwork::paint(
                ui,
                art_rect,
                url,
                ArtStyle::HeaderCircle,
                palette,
                artwork,
                actions,
            );
            ui.add_space(8.0);
        }
        ui.vertical(|ui| {
            ui.heading(&artist.name);
            if !artist.subtitle.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(&artist.subtitle).weak());
            }
            // Play sits with the name, as on album and playlist pages, and
            // plays the top songs.
            if artist.top_songs.iter().any(|t| !t.id.is_empty()) {
                ui.add_space(8.0);
                let play = egui::Button::new(RichText::new("Play").color(palette.on_accent))
                    .fill(palette.accent);
                if super::clicked(&ui.add(play)) {
                    emit_play_tracks(&artist.top_songs, 0, &artist_ref, None, None, None, actions);
                }
            }
        });
    });

    if !artist.top_songs.is_empty() {
        ui.add_space(14.0);
        ui.label(RichText::new("Top songs").strong().size(16.0));
        ui.add_space(4.0);
        for (i, track) in artist.top_songs.iter().enumerate() {
            if draw_track_row(
                ui,
                track,
                playing_id == Some(track.id.as_str()),
                &|| PlayTrack::from_track_row(track, &artist_ref, None, None),
                artwork,
                palette,
                actions,
            ) && !track.id.is_empty()
            {
                emit_play_tracks(&artist.top_songs, i, &artist_ref, None, None, None, actions);
            }
        }
    }

    show_row_section(
        ui,
        "Albums",
        &artist.albums,
        DetailKind::Album,
        artwork,
        palette,
        actions,
    );
    show_row_section(
        ui,
        "Playlists",
        &artist.playlists,
        DetailKind::Playlist,
        artwork,
        palette,
        actions,
    );
    show_row_section(
        ui,
        "Similar artists",
        &artist.similar_artists,
        DetailKind::Artist,
        artwork,
        palette,
        actions,
    );

    if let Some(desc) = &artist.description {
        ui.add_space(16.0);
        ui.label(RichText::new("About").strong().size(16.0));
        ui.add_space(4.0);
        draw_description(ui, ("artist", &artist.id), desc, palette);
    }

    if artist.top_songs.is_empty()
        && artist.albums.is_empty()
        && artist.playlists.is_empty()
        && artist.similar_artists.is_empty()
        && artist.description.is_none()
    {
        ui.add_space(12.0);
        ui.label(RichText::new("Nothing listed for this artist yet.").weak());
    }
}

/// Lines of a description shown before "More".
const DESCRIPTION_LINES: usize = 2;

/// A description, two lines long until the user asks for more. `page`
/// names the page it belongs to, so expanding one page's text never expands
/// another's. The Wikipedia credit YouTube Music appends stays visible as one
/// short line naming the source and licence (the text is shown under it), and
/// in full once expanded.
fn draw_description(
    ui: &mut egui::Ui,
    page: impl std::hash::Hash + std::fmt::Debug,
    desc: &str,
    palette: &Palette,
) {
    let desc = desc.replace("\r\n", "\n");
    let (body, credit) = split_credit(&desc);
    let id = ui.make_persistent_id(("description", page));
    let expanded = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
    let mut cut = false;
    if !body.is_empty() {
        let format = egui::TextFormat {
            font_id: egui::TextStyle::Body.resolve(ui.style()),
            color: palette.secondary,
            ..Default::default()
        };
        let mut job = egui::text::LayoutJob::single_section(body.to_string(), format);
        job.wrap.max_width = ui.available_width();
        if !expanded {
            job.wrap.max_rows = DESCRIPTION_LINES;
            job.wrap.overflow_character = Some('…');
        }
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
        cut = galley.elided;
        ui.add(Label::new(galley).selectable(true));
    }
    let short = credit.and_then(short_credit);
    // More also opens the full credit, with its links, when only the short
    // one shows.
    if cut || expanded || credit.is_some() {
        // The toggle moves when the text above it grows or shrinks, so it is
        // scrolled back into view the frame after, keeping its focus visible.
        let scroll_id = id.with("scroll");
        let toggle = inline_link(ui, if expanded { "Less" } else { "More" }, palette);
        if ui.data_mut(|data| data.remove_temp::<bool>(scroll_id).is_some()) {
            toggle.scroll_to_me(None);
        }
        if super::clicked(&toggle) {
            ui.data_mut(|data| {
                data.insert_temp(id, !expanded);
                data.insert_temp(scroll_id, true);
            });
        }
    }
    if let Some(credit) = credit {
        let text = match (&short, expanded) {
            (Some(short), false) => short.as_str(),
            _ => credit,
        };
        // Wrapped rather than cut, so the licence is never clipped away.
        ui.add(Label::new(RichText::new(text).small().weak()).wrap());
    }
}

/// Splits YouTube Music's Wikipedia credit off the end of a description:
/// a last paragraph like "From Wikipedia (link) under Creative Commons
/// Attribution CC-BY-SA 3.0 (link)". Ordinary prose that merely starts with
/// "From Wikipedia" stays in the body.
fn split_credit(desc: &str) -> (&str, Option<&str>) {
    let desc = desc.trim_end();
    let (body, last) = match desc.rfind("\n\n") {
        Some(at) => (&desc[..at], &desc[at..]),
        None => ("", desc),
    };
    let last = last.trim();
    let is_credit = last.starts_with("From Wikipedia")
        && last.contains(" under ")
        && last.contains("Creative Commons");
    if is_credit {
        (body.trim_end(), Some(last))
    } else {
        (desc, None)
    }
}

/// "From Wikipedia under CC-BY-SA 3.0": the source and licence without the
/// links, short enough for one line.
fn short_credit(credit: &str) -> Option<String> {
    let licence = credit.rsplit_once(" under ")?.1;
    let licence = licence.split(" (").next()?.trim();
    let licence = licence
        .strip_prefix("Creative Commons Attribution ")
        .unwrap_or(licence);
    (!licence.is_empty()).then(|| format!("From Wikipedia under {licence}"))
}

fn show_row_section(
    ui: &mut egui::Ui,
    heading: &str,
    items: &[Row],
    kind: DetailKind,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    if items.is_empty() {
        return;
    }
    let art_style = row_art_style(kind);
    ui.add_space(14.0);
    ui.label(RichText::new(heading).strong().size(16.0));
    ui.add_space(4.0);
    for row in items {
        if draw_nav_row(ui, row, art_style, artwork, palette, actions) {
            actions.push(Action::Open(Page::detail(
                kind,
                row.id.clone(),
                row.title.clone(),
            )));
        }
    }
}

pub fn row_art_style(kind: DetailKind) -> ArtStyle {
    match kind {
        DetailKind::Artist => ArtStyle::RowCircle,
        DetailKind::Album | DetailKind::Playlist => ArtStyle::RowSquare,
    }
}

/// Draw a clickable list row (album, artist, or playlist) with hover highlight,
/// optional cover thumbnail, and keyboard focus outline. Returns `true` when
/// activated.
pub fn draw_nav_row(
    ui: &mut egui::Ui,
    row: &Row,
    art_style: ArtStyle,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) -> bool {
    let height = if row.artwork.is_some() { 52.0 } else { 48.0 };
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &row.title)
    });
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), palette.surface_hover);
    }
    if response.gained_focus() {
        response.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.5, palette.text),
            egui::StrokeKind::Inside,
        );
    }
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let inside = egui::UiBuilder::new()
        .max_rect(rect.shrink2(egui::vec2(8.0, 4.0)))
        .layout(Layout::right_to_left(Align::Center));
    let ui = &mut ui.new_child(inside);
    if let Some(length) = &row.length {
        ui.add(Label::new(RichText::new(length).weak()).selectable(false));
    }
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        if let Some(url) = &row.artwork {
            let (_, art_rect) = ui.allocate_space(egui::vec2(40.0, 40.0));
            artwork::paint(ui, art_rect, url, art_style, palette, artwork, actions);
            ui.add_space(2.0);
        }
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(
                Label::new(RichText::new(&row.title).strong())
                    .truncate()
                    .selectable(false),
            );
            if !row.subtitle.is_empty() {
                ui.add(
                    Label::new(RichText::new(&row.subtitle).weak())
                        .truncate()
                        .selectable(false),
                );
            }
        });
    });
    super::clicked(&response)
}

/// Draw clickable inline artist and album links for a song row's subtitle line,
/// falling back to plain `fallback_subtitle` when no structured credits exist.
pub fn draw_track_credits(
    ui: &mut egui::Ui,
    artists: &[ArtistRef],
    album: Option<&AlbumRef>,
    fallback_subtitle: &str,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    if artists.is_empty() && album.is_none() {
        if !fallback_subtitle.is_empty() {
            ui.add(Label::new(RichText::new(fallback_subtitle).weak()).truncate());
        }
        return;
    }
    struct Credit<'a> {
        sep: &'static str,
        kind: DetailKind,
        id: Option<&'a str>,
        name: &'a str,
    }
    let mut credits = Vec::new();
    for artist in artists {
        if !artist.name.is_empty() {
            let sep = if credits.is_empty() { "" } else { ", " };
            credits.push(Credit {
                sep,
                kind: DetailKind::Artist,
                id: artist.id.as_deref(),
                name: &artist.name,
            });
        }
    }
    if let Some(album) = album
        && !album.name.is_empty()
    {
        let sep = if credits.is_empty() { "" } else { " · " };
        credits.push(Credit {
            sep,
            kind: DetailKind::Album,
            id: album.id.as_deref(),
            name: &album.name,
        });
    }
    if credits.is_empty() {
        return;
    }

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let font_id = egui::TextStyle::Body.resolve(ui.style());
        let measure = |ui: &egui::Ui, text: &str| {
            ui.fonts_mut(|f| {
                f.layout_no_wrap(text.to_string(), font_id.clone(), palette.secondary)
                    .size()
                    .x
            })
        };
        let ellipsis_w = measure(ui, "…");
        let min_trunc_w = measure(ui, "M…");
        let draw_credit = |ui: &mut egui::Ui, c: &Credit<'_>, actions: &mut Vec<Action>| {
            if let Some(id) = c.id {
                if draw_inline_link(ui, c.name, palette) {
                    actions.push(Action::Open(Page::detail(
                        c.kind,
                        id.to_string(),
                        c.name.to_string(),
                    )));
                }
            } else {
                ui.add(
                    Label::new(RichText::new(c.name).weak())
                        .truncate()
                        .selectable(false),
                );
            }
        };

        for (i, credit) in credits.iter().enumerate() {
            if !credit.sep.is_empty() {
                ui.add(Label::new(RichText::new(credit.sep).weak()).selectable(false));
            }
            let Some(next) = credits.get(i + 1) else {
                draw_credit(ui, credit, actions);
                return;
            };
            let avail = ui.available_width();
            let credit_w = measure(ui, credit.name);
            let next_need = measure(ui, next.sep) + measure(ui, next.name).min(min_trunc_w);
            if credit_w + next_need <= avail {
                draw_credit(ui, credit, actions);
            } else if credit_w + ellipsis_w <= avail {
                draw_credit(ui, credit, actions);
                ui.add(Label::new(RichText::new("…").weak()).selectable(false));
                return;
            } else if credit_w <= min_trunc_w {
                ui.add(Label::new(RichText::new("…").weak()).selectable(false));
                return;
            } else {
                // Force this credit to truncate with "…" so the omitted
                // following credit always leaves a visible truncation marker.
                let cap = avail.min(credit_w - ellipsis_w).max(ellipsis_w);
                ui.allocate_ui(egui::vec2(cap, ui.available_height()), |ui| {
                    draw_credit(ui, credit, actions);
                });
                return;
            }
        }
    });
}

fn draw_inline_link(ui: &mut egui::Ui, text: &str, palette: &Palette) -> bool {
    super::clicked(&inline_link(ui, text, palette))
}

/// A text link: underlined on hover, outlined when focused.
fn inline_link(ui: &mut egui::Ui, text: &str, palette: &Palette) -> egui::Response {
    let response = ui.add(
        Label::new(RichText::new(text).color(palette.secondary))
            .truncate()
            .selectable(false)
            .sense(egui::Sense::click()),
    );
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Link, ui.is_enabled(), text));
    if response.gained_focus() {
        response.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        let y = response.rect.bottom() - 1.0;
        ui.painter().line_segment(
            [
                egui::pos2(response.rect.left(), y),
                egui::pos2(response.rect.right(), y),
            ],
            Stroke::new(1.0, palette.secondary),
        );
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            CornerRadius::same(2),
            Stroke::new(1.5, palette.text),
            egui::StrokeKind::Outside,
        );
    }
    response
}

/// Attach a right-click context menu (`Play now`, `Play next`, `Add to queue`,
/// `Start radio`, and `Save to playlist…` when signed in)
/// to a playable song row. Returns `true` if `Play now` was selected.
pub fn track_context_menu(
    response: &egui::Response,
    make_track: &dyn Fn() -> PlayTrack,
    actions: &mut Vec<Action>,
) -> bool {
    let mut play_now = false;
    // Screen readers open it with their "show menu" command, and keyboards
    // with Shift+F10 on a row that has focus. Opened that way it hangs under
    // the row, not at the pointer, and focus starts on its first item.
    let ctx = &response.ctx;
    let menu_id = egui::Popup::default_response_id(response);
    let from_keys = menu_id.with("from-keys");
    let focus_first = menu_id.with("focus-first");
    ctx.accesskit_node_builder(response.id, |node| {
        node.add_action(egui::accesskit::Action::ShowContextMenu);
    });
    // Nothing behind an open dialog opens its menu.
    let behind_modal = ctx.memory(|m| m.top_modal_layer()).is_some();
    let asked = !behind_modal
        && ((response.has_focus()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)))
            || ctx.input(|i| {
                i.has_accesskit_action_request(
                    response.id,
                    egui::accesskit::Action::ShowContextMenu,
                )
            }));
    if asked {
        egui::Popup::open_id(ctx, menu_id);
        ctx.data_mut(|data| {
            data.insert_temp(from_keys, true);
            data.insert_temp(focus_first, true);
        });
    }
    let mut popup = egui::Popup::context_menu(response);
    if response.secondary_clicked() || !egui::Popup::is_id_open(ctx, menu_id) {
        ctx.data_mut(|data| data.remove_temp::<bool>(from_keys));
    } else if ctx.data(|data| data.get_temp::<bool>(from_keys).is_some()) {
        popup = popup
            .open_memory(None)
            .at_position(response.rect.left_bottom());
    }
    popup.show(|ui| {
        let first = ui.button("Play now");
        if ui.data_mut(|data| data.remove_temp::<bool>(focus_first).is_some()) {
            first.request_focus();
        }
        if super::clicked(&first) {
            play_now = true;
            ui.close();
        }
        if super::clicked(&ui.button("Play next")) {
            actions.push(Action::PlayNext(make_track()));
            ui.close();
        }
        if super::clicked(&ui.button("Add to queue")) {
            actions.push(Action::AddToQueue(make_track()));
            ui.close();
        }
        ui.separator();
        if super::clicked(&ui.button("Start radio")) {
            actions.push(Action::StartRadio(make_track()));
            ui.close();
        }
        if super::can_save_to_playlists(ui.ctx()) && super::clicked(&ui.button("Save to playlist…"))
        {
            let keyed = ctx.data(|data| data.get_temp::<bool>(from_keys).is_some());
            actions.push(Action::OpenSaveToPlaylist {
                track: make_track(),
                return_focus: keyed.then_some(response.id),
            });
            ui.close();
        }
    });
    play_now
}

fn draw_track_row(
    ui: &mut egui::Ui,
    track: &TrackRow,
    is_playing: bool,
    make_track: &dyn Fn() -> PlayTrack,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) -> bool {
    let has_subtitle =
        !track.artists.is_empty() || track.album.is_some() || !track.subtitle.is_empty();
    let height = if track.artwork.is_some() {
        52.0
    } else if !has_subtitle {
        36.0
    } else {
        48.0
    };
    // Named, so screen readers can say the song and open its menu. Rows are
    // not Tab stops: Tab moves past a long list to its controls.
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::CLICK);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &track.title)
    });
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), palette.surface_hover);
    }
    let inside = egui::UiBuilder::new()
        .max_rect(rect.shrink2(egui::vec2(8.0, 4.0)))
        .layout(Layout::right_to_left(Align::Center));
    let ui = &mut ui.new_child(inside);
    if let Some(length) = &track.length {
        ui.add(Label::new(RichText::new(length).weak()).selectable(false));
    }
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        if let Some(url) = &track.artwork {
            let (_, art_rect) = ui.allocate_space(egui::vec2(40.0, 40.0));
            artwork::paint(
                ui,
                art_rect,
                url,
                ArtStyle::RowSquare,
                palette,
                artwork,
                actions,
            );
            ui.add_space(2.0);
        }
        let title = if is_playing {
            RichText::new(&track.title).strong().color(palette.accent)
        } else {
            RichText::new(&track.title).strong()
        };
        let number = track.number.map(|num| {
            let text = if is_playing {
                RichText::new(num.to_string()).color(palette.accent)
            } else {
                RichText::new(num.to_string()).weak()
            };
            Label::new(text).selectable(false).extend()
        });
        if !has_subtitle {
            // One line: the number and the title both sit in the middle.
            if let Some(number) = number {
                ui.add_sized(egui::vec2(26.0, 18.0), number);
            }
            ui.add(Label::new(title).truncate().selectable(false));
            return;
        }
        // Two lines start at the top, so the number does too, level with
        // the title rather than halfway between the title and the credits.
        if let Some(number) = number {
            ui.allocate_ui_with_layout(
                egui::vec2(26.0, ui.available_height()),
                Layout::top_down(Align::Center),
                |ui| ui.add(number),
            );
        }
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(Label::new(title).truncate().selectable(false));
            draw_track_credits(
                ui,
                &track.artists,
                track.album.as_ref(),
                &track.subtitle,
                palette,
                actions,
            );
        });
    });
    let play_now = !track.id.is_empty() && track_context_menu(&response, make_track, actions);
    response.double_clicked() || play_now
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wikipedia_credit_is_split_from_the_description() {
        let desc = "Ado's Best Adobum is the first greatest hits album.\r\n\r\nFrom Wikipedia (https://en.wikipedia.org/wiki/Ado's_B...) under Creative Commons Attribution CC-BY-SA 3.0 (https://creativecommons.org/licenses/...)".replace("\r\n", "\n");
        let (body, credit) = split_credit(&desc);
        assert_eq!(body, "Ado's Best Adobum is the first greatest hits album.");
        let credit = credit.expect("credit found");
        assert!(credit.starts_with("From Wikipedia (https://en.wikipedia.org"));
        assert_eq!(
            short_credit(credit).as_deref(),
            Some("From Wikipedia under CC-BY-SA 3.0")
        );

        assert_eq!(
            split_credit("Just a playlist.\n"),
            ("Just a playlist.", None)
        );
        // A credit on its own is still a credit.
        let only = "From Wikipedia (https://x...) under Creative Commons Attribution CC-BY-SA 3.0 (https://y...)";
        assert_eq!(split_credit(only), ("", Some(only)));
        // Blank lines after the credit do not hide it in the body.
        let trailing = format!("Songs.\n\n{only}\n\n");
        assert_eq!(split_credit(&trailing), ("Songs.", Some(only)));
        // Prose that only starts like a credit stays in the body.
        let prose = "Songs.\n\nFrom Wikipedia to TikTok, her music spread.";
        assert_eq!(split_credit(prose), (prose, None));
    }

    #[test]
    fn a_long_description_shows_two_lines_until_more_is_pressed() {
        let ctx = egui::Context::default();
        let desc = "word ".repeat(400);
        let mut heights = Vec::new();
        for expand in [false, true] {
            let id = egui::Id::new("description-test");
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 3000.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.push_id(id, |ui| {
                    let top = ui.cursor().top();
                    if expand {
                        let key = ui.make_persistent_id(("description", "page"));
                        ui.data_mut(|data| data.insert_temp(key, true));
                    }
                    draw_description(ui, "page", &desc, &Palette::dark());
                    heights.push(ui.cursor().top() - top);
                });
            });
            output.textures_delta.clear();
        }
        let row = ctx.global_style().text_styles[&egui::TextStyle::Body].size;
        // Two lines and the More link, against the whole text.
        assert!(heights[0] < row * 5.0, "{heights:?}");
        assert!(heights[1] > heights[0] * 3.0, "{heights:?}");
    }
}
