//! The now-playing bar along the bottom of the window.

use eframe::egui;

use super::Action;

pub fn show(ui: &mut egui::Ui, _actions: &mut Vec<Action>) {
    ui.horizontal_centered(|ui| {
        ui.label(egui::RichText::new("Nothing playing").weak());
    });
}
