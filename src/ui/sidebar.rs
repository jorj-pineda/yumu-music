//! The left sidebar: where to go, playlists, and account status at the bottom.

use eframe::egui::{self, Align, Layout, RichText};

use super::auth::{Auth, AuthStatus};
use super::library::{LibraryLoad, LibraryView};
use super::{Action, Page};
use crate::backend::{DetailKind, PremiumStatus};
use crate::theme::{Palette, ThemeMode};

pub fn show(
    ui: &mut egui::Ui,
    current: &Page,
    auth: &Auth,
    library: &LibraryView,
    theme: ThemeMode,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.add_space(8.0);
    for page in [Page::Home, Page::Search, Page::Library] {
        let active = *current == page;
        let label = if active {
            RichText::new(page.title()).color(palette.on_accent)
        } else {
            RichText::new(page.title())
        };
        let button = egui::Button::selectable(active, label)
            .min_size(egui::vec2(ui.available_width(), 28.0));
        if super::clicked(&ui.add(button)) {
            actions.push(Action::Open(page));
        }
    }
    ui.add_space(16.0);
    ui.separator();
    ui.label(RichText::new("Playlists").strong());
    ui.add_space(4.0);

    // Account controls sit at the bottom of the sidebar; the playlists list
    // fills the remaining vertical space above them.
    ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
        ui.add_space(8.0);
        let width = ui.available_width();
        match &auth.status {
            AuthStatus::Checking => {
                ui.label(RichText::new("Checking sign-in…").weak());
            }
            AuthStatus::CheckFailed(why) => {
                let button = egui::Button::new("Retry sign-in").min_size(egui::vec2(width, 28.0));
                if super::clicked(&ui.add(button)) {
                    actions.push(Action::RetryAuthCheck);
                }
                ui.colored_label(ui.visuals().error_fg_color, why);
            }
            AuthStatus::SignedIn {
                premium,
                sign_out_error,
            } => {
                let button = egui::Button::new("Sign out").min_size(egui::vec2(width, 28.0));
                if super::clicked(&ui.add(button)) {
                    actions.push(Action::SignOut);
                }
                if let Some(why) = sign_out_error {
                    ui.colored_label(ui.visuals().error_fg_color, why);
                }
                match premium {
                    PremiumStatus::Checking => {
                        ui.label(RichText::new("Checking account…").weak());
                    }
                    PremiumStatus::Premium => {
                        ui.label(RichText::new("Signed in · Premium").weak());
                    }
                    PremiumStatus::Free => {
                        let recheck =
                            egui::Button::new("Recheck status").min_size(egui::vec2(width, 28.0));
                        if super::clicked(&ui.add(recheck)) {
                            actions.push(Action::RetryPremiumCheck);
                        }
                        ui.label(RichText::new("Signed in · Free").weak());
                    }
                    PremiumStatus::Failed(why) => {
                        let retry = egui::Button::new("Retry Premium check")
                            .min_size(egui::vec2(width, 28.0));
                        if super::clicked(&ui.add(retry)) {
                            actions.push(Action::RetryPremiumCheck);
                        }
                        ui.colored_label(ui.visuals().error_fg_color, why);
                    }
                }
            }
            AuthStatus::SigningOut { .. } => {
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
                    if super::clicked(&ui.add(button)) {
                        actions.push(Action::Open(Page::Library));
                    }
                }
            }
            AuthStatus::SignedOut | AuthStatus::Failed(_) => {
                let button = egui::Button::new("Sign in").min_size(egui::vec2(width, 28.0));
                if super::clicked(&ui.add(button)) {
                    actions.push(Action::StartSignIn);
                }
            }
        }
        let theme_label = match theme {
            ThemeMode::Dark => "Light theme",
            ThemeMode::Light => "Dark theme",
        };
        let toggle = egui::Button::new(theme_label).min_size(egui::vec2(width, 28.0));
        if super::clicked(&ui.add(toggle)) {
            actions.push(Action::ToggleTheme);
        }
        ui.separator();

        // Fill the remaining middle height with the signed-in playlists list.
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            if !auth.is_signed_in() {
                ui.label(RichText::new("Sign in to see your playlists here.").weak());
                return;
            }
            match &library.state {
                LibraryLoad::Idle | LibraryLoad::Loading => {
                    ui.label(RichText::new("Loading playlists…").weak());
                }
                LibraryLoad::Failed(_) => {
                    ui.label(RichText::new("Could not load playlists.").weak());
                    ui.add_space(4.0);
                    if super::clicked(&ui.button("Retry")) {
                        actions.push(Action::RefreshLibrary);
                    }
                }
                LibraryLoad::Loaded(data) => match &data.playlists {
                    Err(_) => {
                        ui.label(RichText::new("Could not load playlists.").weak());
                        ui.add_space(4.0);
                        if super::clicked(&ui.button("Retry")) {
                            actions.push(Action::RefreshLibrary);
                        }
                    }
                    Ok(section) if section.rows.is_empty() && section.next_token.is_none() => {
                        ui.label(RichText::new("No saved playlists yet.").weak());
                    }
                    Ok(section) => {
                        let loading_playlists =
                            library.loading_more == Some(super::library::LibraryTab::Playlists);
                        let any_loading_more = library.loading_more.is_some();
                        let more_error = library.more_error(super::library::LibraryTab::Playlists);
                        egui::ScrollArea::vertical()
                            .id_salt("sidebar_playlists")
                            .auto_shrink(false)
                            .show(ui, |ui| {
                                let row_w = ui.available_width();
                                for row in &section.rows {
                                    let active = current.is_library_playlist()
                                        && current.detail_key()
                                            == Some((DetailKind::Playlist, row.id.as_str()));
                                    let label = if active {
                                        RichText::new(&row.title).color(palette.on_accent)
                                    } else {
                                        RichText::new(&row.title)
                                    };
                                    let btn = egui::Button::selectable(active, label)
                                        .truncate()
                                        .min_size(egui::vec2(row_w, 26.0));
                                    let resp = ui.add(btn);
                                    if resp.gained_focus() {
                                        resp.scroll_to_me_animation(
                                            None,
                                            egui::style::ScrollAnimation::none(),
                                        );
                                    }
                                    if super::clicked(&resp) {
                                        actions.push(Action::Open(Page::library_playlist(
                                            row.id.clone(),
                                            row.title.clone(),
                                        )));
                                    }
                                }
                                if section.next_token.is_some() {
                                    ui.add_space(4.0);
                                    if let Some(why) = more_error {
                                        ui.colored_label(ui.visuals().error_fg_color, why);
                                        ui.add_space(4.0);
                                    }
                                    let label = if loading_playlists {
                                        "Loading more…"
                                    } else {
                                        "Load more…"
                                    };
                                    let resp =
                                        ui.add_enabled(!any_loading_more, egui::Button::new(label));
                                    if resp.gained_focus() {
                                        resp.scroll_to_me_animation(
                                            None,
                                            egui::style::ScrollAnimation::none(),
                                        );
                                    }
                                    if super::clicked(&resp) {
                                        actions.push(Action::LoadMoreLibrary(
                                            super::library::LibraryTab::Playlists,
                                        ));
                                    }
                                }
                            });
                    }
                },
            }
        });
    });
}
