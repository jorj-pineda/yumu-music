//! The Search page: a search field, a tab per kind of result (as in
//! Spotifast), and the results of the open tab.
//
// The layout follows Spotifast (MIT), src/ui/search.rs: filter tabs above
// the results, a loading row, an error row, and an empty state.

use std::collections::HashMap;

use eframe::egui::{self, Align, CornerRadius, Label, Layout, RichText, Stroke};

use super::artwork::{self, ArtStyle, ArtworkCache};
use super::detail::{draw_nav_row, draw_track_credits, row_art_style, track_context_menu};
use super::{Action, Page};
use crate::backend::{DetailKind, Kind, PlayTrack, Row};
use crate::theme::Palette;

/// Pending focus change for the search field.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusChange {
    #[default]
    Keep,
    Focus,
    Blur,
    /// Search gained focus earlier in this frame (so it must process text typed
    /// while focused) and then lost focus before the frame ended.
    FocusThenBlur,
}

/// What the Search page shows.
#[derive(Default)]
pub struct Search {
    /// The text in the search field, which the field edits as the user types.
    pub typed: String,
    /// The search the results belong to; empty before the first one.
    pub query: String,
    /// Counts submitted searches, so answers to an earlier one are dropped.
    pub id: u64,
    /// The open tab.
    pub kind: Kind,
    /// Results for `query`, per tab, fetched the first time a tab opens.
    pub results: HashMap<Kind, Results>,
    /// Pending focus change for the search field.
    pub focus: FocusChange,
    /// Search terms offered under the field while typing.
    pub suggestions: Suggestions,
}

/// Search terms that complete what is typed, shown under the search field.
#[derive(Default)]
pub struct Suggestions {
    /// Counts requests, so only the answer to the latest one is shown.
    pub request: u64,
    pub terms: Vec<String>,
    /// The term picked with the arrow keys, which Enter searches.
    pub highlight: Option<usize>,
    /// Escape hides the list until the text changes.
    pub hidden: bool,
    /// Terms that arrived since the last frame. They replace the list only
    /// after that frame's keys are handled, so Enter picks a term on screen.
    pub incoming: Option<Vec<String>>,
    /// Where the list was drawn last frame. Pressing on it moves focus out
    /// of the field, so the list stays while that press becomes a click.
    rect: Option<egui::Rect>,
    /// The list's rows on the last frame, so the list stays while a screen
    /// reader moves focus onto one of them.
    row_ids: Vec<egui::Id>,
}

impl Suggestions {
    /// Where the list was drawn on the last frame, if it was.
    #[cfg(test)]
    pub fn last_rect(&self) -> Option<egui::Rect> {
        self.rect
    }

    /// The list's rows on the last frame.
    #[cfg(test)]
    pub fn last_row_ids(&self) -> &[egui::Id] {
        &self.row_ids
    }

    /// Forget the terms, so an answer still on its way is dropped too.
    pub fn clear(&mut self) {
        self.request += 1;
        self.terms.clear();
        self.highlight = None;
        self.incoming = None;
    }

    /// Show newer terms, keeping the picked one picked if it is still there.
    fn replace(&mut self, terms: Vec<String>) {
        let picked = self.highlight.and_then(|i| self.terms.get(i));
        self.highlight = picked.and_then(|term| terms.iter().position(|t| t == term));
        self.terms = terms;
    }
}

/// Whether the pointer is pressing (or just released) on the list drawn last
/// frame, or one of its rows has keyboard focus.
fn list_in_use(ui: &egui::Ui, suggestions: &Suggestions) -> bool {
    let pressing = suggestions.rect.is_some_and(|rect| {
        ui.input(|input| {
            let pointer = &input.pointer;
            (pointer.any_down() || pointer.any_released())
                && pointer.interact_pos().is_some_and(|pos| rect.contains(pos))
        })
    });
    pressing
        || ui
            .memory(|memory| memory.focused())
            .is_some_and(|id| suggestions.row_ids.contains(&id))
}

/// The suggestion list under the search field, while the field has focus
/// (or had it as this frame began, so Tab moves into the list), one of its
/// rows has focus, or a press on the list is becoming a click.
fn show_suggestions(
    ui: &egui::Ui,
    search: &mut Search,
    field: &egui::Response,
    had_focus: bool,
    actions: &mut Vec<Action>,
) {
    let in_use = list_in_use(ui, &search.suggestions);
    let suggestions = &mut search.suggestions;
    if suggestions.hidden
        || suggestions.terms.is_empty()
        || !(had_focus || field.has_focus() || in_use)
    {
        suggestions.rect = None;
        suggestions.row_ids.clear();
        return;
    }
    let mut row_ids = Vec::with_capacity(suggestions.terms.len());
    let mut chosen = None;
    let list_id = field.id.with("suggestions");
    let area = egui::Area::new(list_id)
        .order(egui::Order::Foreground)
        .fixed_pos(field.rect.left_bottom() + egui::vec2(0.0, 4.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_width(field.rect.width() - 12.0);
                for (i, term) in suggestions.terms.iter().enumerate() {
                    // Keyed by the term alone, so a press or a screen
                    // reader's focus follows the term when newer terms move it.
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 24.0),
                        egui::Sense::hover(),
                    );
                    let row = ui.interact(rect, list_id.with(term), egui::Sense::click());
                    let selected = suggestions.highlight == Some(i);
                    row.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            true,
                            selected,
                            term.as_str(),
                        )
                    });
                    let visuals = ui.style().interact_selectable(&row, selected);
                    if selected || row.hovered() || row.has_focus() {
                        ui.painter()
                            .rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
                    }
                    if row.has_focus() {
                        ui.painter().rect_stroke(
                            rect,
                            visuals.corner_radius,
                            ui.visuals().selection.stroke,
                            egui::StrokeKind::Inside,
                        );
                    }
                    ui.painter().text(
                        rect.left_center() + egui::vec2(8.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        term,
                        egui::TextStyle::Button.resolve(ui.style()),
                        visuals.text_color(),
                    );
                    row_ids.push(row.id);
                    if super::clicked(&row) {
                        chosen = Some(term.clone());
                    }
                }
            });
        });
    suggestions.rect = Some(area.response.rect);
    suggestions.row_ids = row_ids;
    if let Some(term) = chosen {
        suggestions.hidden = true;
        suggestions.highlight = None;
        suggestions.rect = None;
        suggestions.row_ids.clear();
        search.typed = term.clone();
        actions.push(Action::Search(term));
    }
}

#[derive(Debug, PartialEq)]
pub enum Results {
    Loading,
    Loaded(Vec<Row>),
    Failed(String),
}

pub fn show(
    ui: &mut egui::Ui,
    search: &mut Search,
    artwork: &ArtworkCache,
    playing_id: Option<&str>,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.add_space(4.0);
    // Request focus before adding the field so text arriving on the first
    // Search frame is kept. Defer any pending blur until after `ui.add` so
    // text typed earlier in the same frame while Search had focus is processed
    // before focus is surrendered.
    let field_id = ui.make_persistent_id("search_field");
    let focus_change = std::mem::take(&mut search.focus);
    if matches!(
        focus_change,
        FocusChange::Focus | FocusChange::FocusThenBlur
    ) {
        ui.memory_mut(|memory| memory.request_focus(field_id));
    }
    let had_focus_before_edit = ui.memory(|memory| memory.has_focus(field_id));
    // The arrow keys move through the suggestions and Escape hides them,
    // taken before the field sees them.
    let listed = !search.suggestions.hidden && !search.suggestions.terms.is_empty();
    if had_focus_before_edit && listed {
        let suggestions = &mut search.suggestions;
        let last = suggestions.terms.len() - 1;
        // Presses are taken in order, so Down, Down, Up in one frame
        // lands where it would across three frames. Those after an Enter
        // are left for the next search, so they cannot change this one.
        let (moves, escape) = ui.input_mut(|input| {
            let mut moves = Vec::new();
            let mut escape = false;
            let mut entered = false;
            input.events.retain(|event| {
                if entered {
                    return true;
                }
                let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                else {
                    return true;
                };
                // Enter searches whatever its modifiers.
                if *key == egui::Key::Enter {
                    entered = true;
                    return true;
                }
                // Shift or Alt with an arrow selects text, so only bare
                // keys are taken.
                if !modifiers.is_none() {
                    return true;
                }
                match key {
                    egui::Key::ArrowDown => moves.push(true),
                    egui::Key::ArrowUp => moves.push(false),
                    egui::Key::Escape => escape = true,
                    _ => return true,
                }
                false
            });
            (moves, escape)
        });
        for down in moves {
            suggestions.highlight = if down {
                Some(suggestions.highlight.map_or(0, |i| (i + 1).min(last)))
            } else {
                suggestions.highlight.and_then(|i| i.checked_sub(1))
            };
        }
        if escape {
            suggestions.hidden = true;
            suggestions.highlight = None;
            // Nothing will show what a pending request brings.
            actions.push(Action::Suggest(String::new()));
        }
    }
    // egui drops focus on Escape before widgets run, unless the focused
    // field claimed it on the frame before; it does while there is a list,
    // so Escape closes the list first and a second Escape leaves the field.
    let filter = egui::EventFilter {
        horizontal_arrows: true,
        vertical_arrows: true,
        escape: listed
            || (!search.suggestions.hidden
                && search
                    .suggestions
                    .incoming
                    .as_ref()
                    .is_some_and(|terms| !terms.is_empty())),
        ..Default::default()
    };
    let field = egui::TextEdit::singleline(&mut search.typed)
        .id(field_id)
        .event_filter(filter)
        .hint_text("Songs, albums, artists, playlists")
        .desired_width(ui.available_width().min(480.0));
    let field = ui.add(field);
    if field.changed() {
        search.suggestions.hidden = false;
        search.suggestions.highlight = None;
        actions.push(Action::Suggest(search.typed.trim().to_string()));
    }
    // Check whether the field itself handled Enter while focused on this frame,
    // rather than `field.lost_focus()` (which misses same-frame Focus+Enter and
    // can fire one frame late after an explicit blur).
    if had_focus_before_edit && !field.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
    {
        // Enter searches the highlighted suggestion, if there is one.
        let suggestions = &search.suggestions;
        if let Some(term) = suggestions
            .highlight
            .filter(|_| listed)
            .and_then(|i| suggestions.terms.get(i))
        {
            search.typed = term.clone();
        }
        let query = search.typed.trim();
        if !query.is_empty() {
            actions.push(Action::Search(query.to_string()));
        }
    }
    // Newer terms also wait while a row is pressed or focused, so the row
    // being clicked or activated is still there to take it.
    if !list_in_use(ui, &search.suggestions)
        && let Some(terms) = search.suggestions.incoming.take()
    {
        search.suggestions.replace(terms);
    }
    show_suggestions(ui, search, &field, had_focus_before_edit, actions);
    if matches!(focus_change, FocusChange::Blur | FocusChange::FocusThenBlur) && field.has_focus() {
        field.surrender_focus();
        ui.ctx().request_repaint();
    }
    // egui draws a focused TextEdit border with `selection.stroke` (white on
    // red), which is nearly invisible on the light surface. Paint the same
    // high-contrast focus outline used on other controls.
    if field.has_focus() {
        ui.painter().rect_stroke(
            field.rect,
            CornerRadius::same(6),
            Stroke::new(1.5, palette.text),
            egui::StrokeKind::Inside,
        );
    }
    ui.add_space(12.0);

    if search.query.is_empty() {
        ui.label(RichText::new("Search for songs, albums, artists and playlists.").weak());
        return;
    }
    // Wrapped, so every tab stays reachable when the page is narrow (a wide
    // sidebar and the lyrics panel beside it).
    ui.horizontal_wrapped(|ui| {
        for kind in Kind::ALL {
            let open = search.kind == kind;
            let label = if open {
                RichText::new(kind.label()).color(palette.on_accent)
            } else {
                RichText::new(kind.label())
            };
            if super::clicked(&ui.selectable_label(open, label)) && !open {
                actions.push(Action::SearchKind(kind));
            }
        }
    });
    ui.add_space(8.0);

    match search.results.get(&search.kind) {
        None | Some(Results::Loading) => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Searching…").weak());
            });
        }
        Some(Results::Failed(why)) => {
            ui.colored_label(ui.visuals().error_fg_color, why);
        }
        Some(Results::Loaded(rows)) if rows.is_empty() => {
            let none = format!(
                "No {} for “{}”.",
                search.kind.label().to_lowercase(),
                search.query
            );
            ui.label(RichText::new(none).weak());
        }
        Some(Results::Loaded(rows)) => {
            let detail_kind = match search.kind {
                Kind::Songs => None,
                Kind::Albums => Some(DetailKind::Album),
                Kind::Artists => Some(DetailKind::Artist),
                Kind::Playlists => Some(DetailKind::Playlist),
            };
            egui::ScrollArea::vertical()
                .id_salt("search_scroll")
                .auto_shrink(false)
                .show(ui, |ui| {
                    for (index, row) in rows.iter().enumerate() {
                        if let Some(kind) = detail_kind {
                            if draw_nav_row(ui, row, row_art_style(kind), artwork, palette, actions)
                            {
                                actions.push(Action::Open(Page::detail(
                                    kind,
                                    row.id.clone(),
                                    row.title.clone(),
                                )));
                            }
                        } else if draw_song_row(
                            ui,
                            row,
                            playing_id == Some(row.id.as_str()),
                            artwork,
                            palette,
                            actions,
                        ) && !row.id.is_empty()
                        {
                            let mut tracks = Vec::new();
                            let mut start_index = 0;
                            for (i, candidate) in rows.iter().enumerate() {
                                if candidate.id.is_empty() {
                                    continue;
                                }
                                if i == index {
                                    start_index = tracks.len();
                                }
                                tracks.push(PlayTrack::from_song_row(candidate));
                            }
                            if !tracks.is_empty() {
                                actions.push(Action::PlayQueue {
                                    tracks,
                                    start_index,
                                    from: None,
                                });
                            }
                        }
                    }
                });
        }
    }
}

/// A song result: optional cover thumbnail, title over clickable credits on
/// the left, and the song's length on the right. Returns `true` on double-click.
fn draw_song_row(
    ui: &mut egui::Ui,
    row: &Row,
    is_playing: bool,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) -> bool {
    let height = if row.artwork.is_some() { 52.0 } else { 48.0 };
    // Named, so screen readers can say the song and open its menu. Rows are
    // not Tab stops: Tab moves past a long list to its controls.
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::CLICK);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &row.title)
    });
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), palette.surface_hover);
    }
    let inside = egui::UiBuilder::new()
        .max_rect(rect.shrink2(egui::vec2(8.0, 4.0)))
        .layout(Layout::right_to_left(Align::Center));
    // Drawn into the space already taken above, so it takes none of its own.
    let ui = &mut ui.new_child(inside);
    if let Some(length) = &row.length {
        ui.add(Label::new(RichText::new(length).weak()).selectable(false));
    }
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        if let Some(url) = &row.artwork {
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
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let title = if is_playing {
                RichText::new(&row.title).strong().color(palette.accent)
            } else {
                RichText::new(&row.title).strong()
            };
            ui.add(Label::new(title).truncate().selectable(false));
            draw_track_credits(
                ui,
                &row.artists,
                row.album.as_ref(),
                &row.subtitle,
                palette,
                actions,
            );
        });
    });
    let play_now = !row.id.is_empty()
        && track_context_menu(&response, &|| PlayTrack::from_song_row(row), actions);
    response.double_clicked() || play_now
}
