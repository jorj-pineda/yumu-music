//! The Search page: a search field, a tab per kind of result (as in
//! Spotifast), and the results of the open tab.
//
// The layout follows Spotifast (MIT), src/ui/search.rs: filter tabs above
// the results, a loading row, an error row, and an empty state.

use std::collections::HashMap;

use eframe::egui::{self, Align, Label, Layout, RichText};

use super::Action;
use crate::backend::{Kind, Row};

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
    /// Put the cursor in the search field on the next frame.
    pub focus: bool,
}

#[derive(Debug, PartialEq)]
pub enum Results {
    Loading,
    Loaded(Vec<Row>),
    Failed(String),
}

pub fn show(ui: &mut egui::Ui, search: &mut Search, actions: &mut Vec<Action>) {
    ui.add_space(4.0);
    let field = egui::TextEdit::singleline(&mut search.typed)
        .hint_text("Songs, albums, artists, playlists")
        .desired_width(ui.available_width().min(480.0));
    let field = ui.add(field);
    if std::mem::take(&mut search.focus) {
        field.request_focus();
    }
    if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        let query = search.typed.trim();
        if !query.is_empty() {
            actions.push(Action::Search(query.to_string()));
        }
    }
    ui.add_space(12.0);

    if search.query.is_empty() {
        ui.label(RichText::new("Search for songs, albums, artists and playlists.").weak());
        return;
    }
    ui.horizontal(|ui| {
        for kind in Kind::ALL {
            let open = search.kind == kind;
            if ui.selectable_label(open, kind.label()).clicked() && !open {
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
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    for row in rows {
                        draw_row(ui, row);
                    }
                });
        }
    }
}

/// A result: title over subtitle on the left, a song's length on the right.
fn draw_row(ui: &mut egui::Ui, row: &Row) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 48.0), egui::Sense::hover());
    let inside = egui::UiBuilder::new()
        .max_rect(rect.shrink2(egui::vec2(8.0, 4.0)))
        .layout(Layout::right_to_left(Align::Center));
    // Drawn into the space already taken above, so it takes none of its own.
    let ui = &mut ui.new_child(inside);
    if let Some(length) = &row.length {
        ui.label(RichText::new(length).weak());
    }
    ui.with_layout(Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add(Label::new(RichText::new(&row.title).strong()).truncate());
        ui.add(Label::new(RichText::new(&row.subtitle).weak()).truncate());
    });
}
