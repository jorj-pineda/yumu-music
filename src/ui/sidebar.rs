//! The left sidebar: where to go, and later the user's playlists.

use eframe::egui;

use super::{Action, Page};

pub fn show(ui: &mut egui::Ui, current: Page, actions: &mut Vec<Action>) {
    ui.add_space(8.0);
    for page in [Page::Home, Page::Search, Page::Library] {
        let button = egui::Button::selectable(current == page, page.title())
            .min_size(egui::vec2(ui.available_width(), 28.0));
        if ui.add(button).clicked() && current != page {
            actions.push(Action::Open(page));
        }
    }
    ui.add_space(16.0);
    ui.separator();
    ui.label(egui::RichText::new("Playlists").strong());
    ui.label(egui::RichText::new("Sign in to see your playlists here.").weak());
}
