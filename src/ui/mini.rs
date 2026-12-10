//! The mini player: the window shrunk to the playing song and its controls,
//! kept above other windows. It is the same window in a compact layout, so it
//! costs no second window or renderer.

use eframe::egui::{self, Align, CornerRadius, Label, Layout, RichText, vec2};

use super::Action;
use super::artwork::{self, ArtStyle, ArtworkCache};
use super::icons::{ICON_BUTTON_PAD, Icon, icon_button};
use super::player_bar::{self, PlaybackState};
use crate::theme::Palette;

/// The window's inner size in the mini player.
pub const SIZE: egui::Vec2 = egui::Vec2::new(420.0, 132.0);
/// The smallest it can be made there: room for the art, the transport and a
/// short seek bar.
pub const MIN_SIZE: egui::Vec2 = egui::Vec2::new(360.0, 132.0);

const ART: f32 = 108.0;
const ICON: f32 = 16.0;

fn toggle_focus_id() -> egui::Id {
    egui::Id::new("mini_player_toggle_focus")
}

/// Where the window mode button of the mini player, or of the full window,
/// records its widget id.
fn toggle_button_id(mini: bool) -> egui::Id {
    egui::Id::new(("mini_player_toggle_button", mini))
}

/// When the button that switches window mode has the keyboard focus, asks
/// the one drawn in its place next frame to take it, so a keyboard user can
/// switch straight back. Focus anywhere else stays where it is.
pub fn pass_toggle_focus(ctx: &egui::Context, from_mini: bool) {
    let button = ctx.data(|d| d.get_temp::<egui::Id>(toggle_button_id(from_mini)));
    if button.is_some() && ctx.memory(|m| m.focused()) == button {
        ctx.data_mut(|d| d.insert_temp(toggle_focus_id(), true));
    }
}

/// Remembers the window mode button drawn this frame, and focuses it when
/// the last switch asked for that.
pub(super) fn take_toggle_focus(button: &egui::Response, mini: bool) {
    button
        .ctx
        .data_mut(|d| d.insert_temp(toggle_button_id(mini), button.id));
    if button
        .ctx
        .data_mut(|d| d.remove_temp::<bool>(toggle_focus_id()))
        .unwrap_or(false)
    {
        button.request_focus();
    }
}

pub fn show(
    ui: &mut egui::Ui,
    playback: &PlaybackState,
    can_play: bool,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let frame = egui::Frame::central_panel(ui.style())
        .fill(palette.surface)
        .inner_margin(egui::Margin::same(12));
    egui::CentralPanel::default().frame(frame).show(ui, |ui| {
        let track = playback
            .current()
            .filter(|_| playback.status != player_bar::PlayStatus::Stopped || can_play);
        ui.horizontal(|ui| {
            let (_, art) = ui.allocate_space(vec2(ART, ART));
            match track.and_then(|t| t.artwork.as_ref()) {
                Some(url) => {
                    artwork::paint(ui, art, url, ArtStyle::RowSquare, palette, artwork, actions)
                }
                None => {
                    ui.painter()
                        .rect_filled(art, CornerRadius::same(4), palette.surface_hover);
                }
            }
            ui.add_space(4.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                // The title row ends with the button back to the full window.
                let row = vec2(ui.available_width(), ICON + ICON_BUTTON_PAD);
                ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
                    let (rest, hover) = (palette.secondary, palette.text);
                    let back = icon_button(ui, Icon::MiniPlayer, ICON, rest, hover, "Full window")
                        .on_hover_text("Back to the full window (Cmd/Ctrl+Shift+M)");
                    take_toggle_focus(&back, true);
                    if super::clicked(&back) {
                        actions.push(Action::ToggleMiniPlayer);
                    }
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        let title = track.map_or("Nothing playing", |t| t.title.as_str());
                        ui.add(Label::new(RichText::new(title).strong()).truncate())
                            .on_hover_text(title);
                    });
                });
                match (&playback.error, track) {
                    (Some(err), _) => {
                        ui.add(
                            Label::new(RichText::new(err).color(ui.visuals().error_fg_color))
                                .truncate(),
                        )
                        .on_hover_text(err);
                    }
                    (None, Some(track)) => {
                        ui.add(Label::new(RichText::new(&track.subtitle).weak()).truncate());
                    }
                    (None, None) => {
                        ui.label("");
                    }
                }
                ui.with_layout(Layout::top_down(Align::Center), |ui| {
                    player_bar::draw_center_controls(
                        ui, track, playback, can_play, palette, actions,
                    );
                });
            });
        });
    });
}
