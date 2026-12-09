//! The playback Queue page: Now playing, Up next (jump, remove, clear), and
//! Previously played.
//
// Layout follows Spotifast (MIT), src/ui/queue.rs.

use eframe::egui::{self, Align, CornerRadius, Label, Layout, RichText};

use super::Action;
use super::artwork::{self, ArtStyle, ArtworkCache};
use super::detail::draw_track_credits;
use super::player_bar::{PlayStatus, PlaybackState, Radio};
use crate::backend::{self, PlayTrack};
use crate::theme::Palette;

pub fn show(
    ui: &mut egui::Ui,
    playback: &PlaybackState,
    autoplay: bool,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let current_idx = playback.index.filter(|&i| i < playback.queue.len());
    let up_next_count = current_idx
        .map(|i| playback.queue.len().saturating_sub(i + 1))
        .unwrap_or(0);

    ui.horizontal(|ui| {
        ui.heading("Queue");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // Also stops a radio that is still finding songs to add.
            let radio_loading = matches!(playback.radio, Radio::Loading { .. });
            let clear = ui.add_enabled(
                up_next_count > 0 || radio_loading,
                egui::Button::new("Clear up next"),
            );
            if super::clicked(&clear) {
                actions.push(Action::ClearUpNext);
            }
            // A plain button, so the keyboard and screen readers reach the
            // radio without a song's context menu.
            let radio = ui.add_enabled(
                current_idx.is_some() && !radio_loading,
                egui::Button::new("Start radio"),
            );
            if super::clicked(&radio) {
                actions.push(Action::RadioFromCurrent);
            }
            let mut on = autoplay;
            let toggle = ui
                .checkbox(&mut on, "Autoplay")
                .on_hover_text("When the queue ends, keep playing songs like the last one");
            if super::clicked(&toggle) {
                actions.push(Action::ToggleAutoplay);
            }
        });
    });
    ui.add_space(8.0);
    match &playback.radio {
        Radio::Loading { .. } => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Finding songs like this one…").weak());
            });
            ui.add_space(8.0);
        }
        Radio::Failed(why) => {
            ui.colored_label(ui.visuals().error_fg_color, why);
            ui.add_space(8.0);
        }
        Radio::None => {}
    }

    let Some(cur) = current_idx else {
        ui.label(
            RichText::new(
                "Your queue is empty. Double-click any song or right-click to add songs to the queue.",
            )
            .weak(),
        );
        return;
    };

    egui::ScrollArea::vertical()
        .id_salt("queue_scroll")
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.label(RichText::new("Now playing").strong().size(15.0));
            ui.add_space(4.0);
            let current_item = &playback.queue[cur];
            let status_hint = match playback.status {
                PlayStatus::Loading { paused: true } => Some("Loading (paused)"),
                PlayStatus::Loading { paused: false } => Some("Loading…"),
                PlayStatus::Paused => Some("Paused"),
                PlayStatus::Stopped => Some("Stopped"),
                PlayStatus::Playing => None,
            };
            let current_action = draw_queue_row(
                ui,
                current_item.uid,
                &current_item.track,
                QueueRowOpts {
                    is_current: true,
                    removable: false,
                    status_hint,
                },
                artwork,
                palette,
                actions,
            );
            if current_action == RowAction::Jump {
                actions.push(Action::JumpToQueue(current_item.uid));
            }

            if up_next_count > 0 {
                ui.add_space(16.0);
                ui.label(
                    RichText::new(format!("Up next · {up_next_count}"))
                        .strong()
                        .size(15.0),
                );
                ui.add_space(4.0);
                for item in &playback.queue[cur + 1..] {
                    match draw_queue_row(
                        ui,
                        item.uid,
                        &item.track,
                        QueueRowOpts {
                            is_current: false,
                            removable: true,
                            status_hint: None,
                        },
                        artwork,
                        palette,
                        actions,
                    ) {
                        RowAction::Jump => actions.push(Action::JumpToQueue(item.uid)),
                        RowAction::Remove => actions.push(Action::RemoveFromQueue(item.uid)),
                        RowAction::None => {}
                    }
                }
            }

            if cur > 0 {
                ui.add_space(16.0);
                ui.label(
                    RichText::new(format!("Earlier in queue · {cur}"))
                        .strong()
                        .size(15.0),
                );
                ui.add_space(4.0);
                for item in &playback.queue[..cur] {
                    match draw_queue_row(
                        ui,
                        item.uid,
                        &item.track,
                        QueueRowOpts {
                            is_current: false,
                            removable: true,
                            status_hint: None,
                        },
                        artwork,
                        palette,
                        actions,
                    ) {
                        RowAction::Jump => actions.push(Action::JumpToQueue(item.uid)),
                        RowAction::Remove => actions.push(Action::RemoveFromQueue(item.uid)),
                        RowAction::None => {}
                    }
                }
            }
        });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowAction {
    None,
    Jump,
    Remove,
}

struct QueueRowOpts<'a> {
    is_current: bool,
    removable: bool,
    status_hint: Option<&'a str>,
}

fn draw_queue_row(
    ui: &mut egui::Ui,
    uid: u64,
    track: &PlayTrack,
    opts: QueueRowOpts<'_>,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) -> RowAction {
    let height = 52.0;
    let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), height));
    // Explicit UID-derived widget IDs keep press/release stable across queue
    // shifts and auto-advance without inheriting any positional auto-ID.
    let response = ui.interact(rect, egui::Id::new(("queue_row", uid)), egui::Sense::CLICK);
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), palette.surface_hover);
    }

    let mut row_action = if response.double_clicked() {
        RowAction::Jump
    } else {
        RowAction::None
    };

    let inside = egui::UiBuilder::new()
        .id(egui::Id::new(("queue_row_inner", uid)))
        .max_rect(rect.shrink2(egui::vec2(8.0, 4.0)))
        .layout(Layout::right_to_left(Align::Center));
    let ui = &mut ui.new_child(inside);
    if opts.removable {
        let remove = ui
            .scope_builder(
                egui::UiBuilder::new().id(egui::Id::new(("queue_remove", uid))),
                |ui| ui.add(egui::Button::new("Remove").small()),
            )
            .inner;
        if super::clicked(&remove) {
            row_action = RowAction::Remove;
        }
        ui.add_space(6.0);
    }
    if let Some(secs) = track.duration_secs {
        ui.add(
            Label::new(RichText::new(backend::length(secs)).weak().monospace()).selectable(false),
        );
    }
    if let Some(hint) = opts.status_hint {
        ui.add_space(8.0);
        ui.add(Label::new(RichText::new(hint).small().weak()).selectable(false));
    }
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        let (_, art_rect) = ui.allocate_space(egui::vec2(40.0, 40.0));
        if let Some(url) = &track.artwork {
            artwork::paint(
                ui,
                art_rect,
                url,
                ArtStyle::RowSquare,
                palette,
                artwork,
                actions,
            );
        } else {
            ui.painter()
                .rect_filled(art_rect, CornerRadius::same(4), palette.surface_hover);
        }
        ui.add_space(4.0);
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let title = if opts.is_current {
                RichText::new(&track.title).strong().color(palette.accent)
            } else {
                RichText::new(&track.title).strong()
            };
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

    row_action
}
