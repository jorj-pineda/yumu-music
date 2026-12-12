//! The left sidebar: where to go, playlists, and account status at the bottom.

use eframe::egui::{self, Align, Layout, RichText};

use super::artwork::{self, ArtStyle, ArtworkCache};
use super::auth::{Auth, AuthStatus};
use super::icons::Icon;
use super::library::{LibraryLoad, LibraryView};
use super::{Action, Page};
use crate::backend::{DetailKind, PremiumStatus, Row};
use crate::theme::{Palette, ThemeMode};

/// The signed-in user's Liked Music playlist, pinned first in the list.
const LIKED_MUSIC: &str = "VLLM";

/// Logical size of a playlist's cover in the list.
const ROW_ART: f32 = 28.0;

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    current: &Page,
    auth: &Auth,
    library: &LibraryView,
    playing_from: Option<&str>,
    artwork: &ArtworkCache,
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
                                // Liked Music first, set apart, then the rest
                                // in the order YouTube Music lists them.
                                let liked = section.rows.iter().find(|r| r.id == LIKED_MUSIC);
                                let rest = section.rows.iter().filter(|r| r.id != LIKED_MUSIC);
                                if let Some(row) = liked {
                                    playlist_row(
                                        ui,
                                        row,
                                        current,
                                        playing_from,
                                        row_w,
                                        artwork,
                                        palette,
                                        actions,
                                    );
                                    ui.add_space(2.0);
                                    ui.separator();
                                    ui.add_space(2.0);
                                }
                                for row in rest {
                                    playlist_row(
                                        ui,
                                        row,
                                        current,
                                        playing_from,
                                        row_w,
                                        artwork,
                                        palette,
                                        actions,
                                    );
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

/// One playlist in the list: its cover (a heart for Liked Music), its name,
/// and a speaker while the music playing came from it.
#[allow(clippy::too_many_arguments)]
fn playlist_row(
    ui: &mut egui::Ui,
    row: &Row,
    current: &Page,
    playing_from: Option<&str>,
    width: f32,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let active = current.is_library_playlist()
        && current.detail_key() == Some((DetailKind::Playlist, row.id.as_str()));
    let playing = playing_from.is_some_and(|id| same_playlist(id, &row.id));
    let color = if active {
        palette.on_accent
    } else if playing {
        palette.accent_text
    } else {
        palette.text
    };
    let art_id = egui::Id::new(("sidebar_art", &row.id));
    let mut button = egui::Button::selectable(
        active,
        (
            egui::Atom::custom(art_id, egui::vec2(ROW_ART, ROW_ART)),
            RichText::new(&row.title).color(color),
        ),
    )
    .truncate()
    .min_size(egui::vec2(width, ROW_ART + 8.0));
    if playing {
        button = button.right_text(Icon::Volume.image(ui.ctx(), 14.0, color));
    }
    let resp = button.atom_ui(ui);
    if let Some(rect) = resp.rect(art_id) {
        if row.id == LIKED_MUSIC {
            let tile = if active {
                palette.on_accent
            } else {
                palette.accent
            };
            let heart = if active {
                palette.accent
            } else {
                palette.on_accent
            };
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(4), tile);
            Icon::HeartFilled.image(ui.ctx(), 16.0, heart).paint_at(
                ui,
                egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0)),
            );
        } else if let Some(url) = &row.artwork {
            artwork::paint(
                ui,
                rect,
                url,
                ArtStyle::RowSquare,
                palette,
                artwork,
                actions,
            );
        } else {
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(4), palette.surface);
            Icon::Queue
                .image(ui.ctx(), 14.0, palette.secondary)
                .paint_at(
                    ui,
                    egui::Rect::from_center_size(rect.center(), egui::vec2(14.0, 14.0)),
                );
        }
    }
    if playing {
        // Screen readers hear the speaker too.
        resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                true,
                active,
                format!("{}, playing", row.title),
            )
        });
    }
    if resp.gained_focus() {
        resp.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
    }
    if super::clicked(&resp) {
        actions.push(Action::Open(Page::library_playlist(
            row.id.clone(),
            row.title.clone(),
        )));
    }
}

/// Whether two playlist ids name the same playlist. The Library lists a
/// playlist as `VLPL…` where search and links name it `PL…`.
fn same_playlist(a: &str, b: &str) -> bool {
    fn bare(id: &str) -> &str {
        id.strip_prefix("VL").unwrap_or(id)
    }
    bare(a) == bare(b)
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

#[cfg(test)]
mod tests {
    use super::same_playlist;

    #[test]
    fn a_playlist_is_the_same_with_or_without_its_library_prefix() {
        assert!(same_playlist("VLPL123", "PL123"));
        assert!(same_playlist("PL123", "VLPL123"));
        assert!(same_playlist("VLLM", "VLLM"));
        assert!(!same_playlist("VLPL123", "PL124"));
    }
}
