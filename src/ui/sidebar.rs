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
    for (page, icon) in [
        (Page::Home, super::icons::Icon::Home),
        (Page::Search, super::icons::Icon::Search),
        (Page::Library, super::icons::Icon::Library),
    ] {
        let active = *current == page;
        let color = if active {
            palette.on_accent
        } else {
            palette.text
        };
        let label = RichText::new(page.title()).color(color);
        let button = egui::Button::selectable(active, (icon.image(ui.ctx(), 18.0, color), label))
            .min_size(egui::vec2(ui.available_width(), 32.0));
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
        draw_settings_menu(ui, auth, theme, width, actions);
        // Only what needs the user's attention stays out of the menu.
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
                if let Some(why) = sign_out_error {
                    ui.colored_label(ui.visuals().error_fg_color, why);
                }
                match premium {
                    PremiumStatus::Checking => {
                        ui.label(RichText::new("Checking account…").weak());
                    }
                    PremiumStatus::Premium => {}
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

/// The id of the Settings menu's popup, fixed so tests can hold it open.
pub fn settings_menu_id() -> egui::Id {
    egui::Id::new("yumu-settings-menu")
}

/// The Settings button at the foot of the sidebar and the menu it opens
/// upward: the theme, then the account with Sign out. Opening it moves focus
/// to its first item; closing it (Escape, or choosing an item) gives focus
/// back to the button, and the button tells screen readers whether the menu
/// is expanded.
fn draw_settings_menu(
    ui: &mut egui::Ui,
    auth: &Auth,
    theme: ThemeMode,
    width: f32,
    actions: &mut Vec<Action>,
) {
    let menu_id = settings_menu_id();
    let items_id = menu_id.with("items");
    let was_open = egui::Popup::is_id_open(ui.ctx(), menu_id);
    let button = ui.add(
        egui::Button::new((
            super::icons::Icon::Settings.image(ui.ctx(), 16.0, ui.visuals().text_color()),
            "Settings",
        ))
        .min_size(egui::vec2(width, 28.0)),
    );
    let shown = egui::Popup::menu(&button)
        .id(menu_id)
        // The menu's own background is not a tab stop.
        .sense(egui::Sense::hover())
        .align(egui::RectAlign::TOP_START)
        .width(width.max(180.0))
        .show(|ui| {
            ui.set_min_width(width.max(180.0) - 16.0);
            let mut items = Vec::new();
            let theme_label = match theme {
                ThemeMode::Dark => "Light theme",
                ThemeMode::Light => "Dark theme",
            };
            let theme_button = ui.button(theme_label);
            if !was_open {
                theme_button.request_focus();
            }
            items.push(theme_button.id);
            // Choosing an item closes the menu whichever way it was chosen;
            // egui closes menus by itself only on pointer clicks.
            if super::clicked(&theme_button) {
                actions.push(Action::ToggleTheme);
                egui::Popup::close_id(ui.ctx(), menu_id);
            }
            ui.separator();
            let account = match &auth.status {
                AuthStatus::SignedIn { premium, .. } => match premium {
                    PremiumStatus::Premium => "Signed in · Premium",
                    PremiumStatus::Free => "Signed in · Free",
                    PremiumStatus::Checking | PremiumStatus::Failed(_) => "Signed in",
                },
                AuthStatus::SigningOut { .. } => "Signing out…",
                AuthStatus::Checking => "Checking sign-in…",
                _ => "Not signed in",
            };
            ui.add(egui::Label::new(RichText::new(account).weak()).extend());
            if matches!(auth.status, AuthStatus::SignedIn { .. }) {
                let sign_out = ui.button("Sign out");
                items.push(sign_out.id);
                if super::clicked(&sign_out) {
                    actions.push(Action::SignOut);
                    egui::Popup::close_id(ui.ctx(), menu_id);
                }
            }
            items
        });
    let open = egui::Popup::is_id_open(ui.ctx(), menu_id);
    ui.ctx()
        .accesskit_node_builder(button.id, |node| node.set_expanded(open));
    match shown {
        Some(items) if open => {
            ui.data_mut(|data| data.insert_temp(items_id, items.inner));
        }
        _ => {
            // Just closed: if focus was in the menu (or went nowhere), return
            // it to the button rather than dropping it on the window.
            let items: Vec<egui::Id> = ui
                .data_mut(|data| data.remove_temp(items_id))
                .unwrap_or_default();
            if was_open {
                let focused = ui.memory(|memory| memory.focused());
                if focused.is_none_or(|id| items.contains(&id)) {
                    button.request_focus();
                }
            }
        }
    }
}
