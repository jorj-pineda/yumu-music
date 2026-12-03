//! The left sidebar: where to go, playlists, and account status at the bottom.

use eframe::egui::{self, Align, Layout, RichText};

use super::auth::{Auth, AuthStatus};
use super::{Action, Page};

pub fn show(ui: &mut egui::Ui, current: &Page, auth: &Auth, actions: &mut Vec<Action>) {
    ui.add_space(8.0);
    for page in [Page::Home, Page::Search, Page::Library] {
        let active = *current == page;
        let button = egui::Button::selectable(active, page.title())
            .min_size(egui::vec2(ui.available_width(), 28.0));
        if ui.add(button).clicked() && !active {
            actions.push(Action::Open(page));
        }
    }
    ui.add_space(16.0);
    ui.separator();
    ui.label(RichText::new("Playlists").strong());
    let playlists_hint = if auth.is_signed_in() {
        "Your playlists will appear here."
    } else {
        "Sign in to see your playlists here."
    };
    ui.label(RichText::new(playlists_hint).weak());

    // Account controls sit at the bottom of the sidebar, out of the way.
    ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
        ui.add_space(8.0);
        let width = ui.available_width();
        match &auth.status {
            AuthStatus::Checking => {
                ui.label(RichText::new("Checking sign-in…").weak());
            }
            AuthStatus::CheckFailed(why) => {
                let button = egui::Button::new("Retry sign-in").min_size(egui::vec2(width, 28.0));
                if ui.add(button).clicked() {
                    actions.push(Action::RetryAuthCheck);
                }
                ui.colored_label(ui.visuals().error_fg_color, why);
            }
            AuthStatus::SignedIn { sign_out_error } => {
                let button = egui::Button::new("Sign out").min_size(egui::vec2(width, 28.0));
                if ui.add(button).clicked() {
                    actions.push(Action::SignOut);
                }
                if let Some(why) = sign_out_error {
                    ui.colored_label(ui.visuals().error_fg_color, why);
                }
                ui.label(RichText::new("Signed in").weak());
            }
            AuthStatus::SigningOut => {
                ui.label(RichText::new("Signing out…").weak());
            }
            AuthStatus::Saving => {
                ui.label(RichText::new("Saving sign-in…").weak());
            }
            AuthStatus::RequestingCode | AuthStatus::WaitingForCode { .. } => {
                if *current == Page::Library {
                    ui.label(RichText::new("Signing in…").weak());
                } else {
                    let button = egui::Button::new("Signing in…").min_size(egui::vec2(width, 28.0));
                    if ui.add(button).clicked() {
                        actions.push(Action::Open(Page::Library));
                    }
                }
            }
            AuthStatus::SignedOut | AuthStatus::Failed(_) => {
                let button = egui::Button::new("Sign in").min_size(egui::vec2(width, 28.0));
                if ui.add(button).clicked() {
                    actions.push(Action::StartSignIn);
                }
            }
        }
        ui.separator();
    });
}
