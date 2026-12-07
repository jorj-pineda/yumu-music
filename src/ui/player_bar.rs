//! The now-playing bar along the bottom of the window.
//!
//! Draws playback state owned by [`crate::app::App`] and emits [`Action`]s
//! for controls; never talks to the audio engine directly.

use std::time::Duration;

use eframe::egui::{self, Align, Label, Layout, RichText};

use super::{Action, Page};
use crate::backend::{self, PlayTrack};
use crate::theme::Palette;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayStatus {
    #[default]
    Stopped,
    Loading {
        paused: bool,
    },
    Playing,
    Paused,
}

/// Playback queue and active-track state drawn by the bottom bar and views.
pub struct PlaybackState {
    pub queue: Vec<PlayTrack>,
    pub index: Option<usize>,
    pub status: PlayStatus,
    pub position: Duration,
    pub volume: f32,
    pub generation: u64,
    pub seek_seq: u64,
    pub pending_seek: Option<u64>,
    pub resume_seq: u64,
    pub pending_resume: Option<u64>,
    pub error: Option<String>,
    pub needs_sign_in_prompt: bool,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            index: None,
            status: PlayStatus::Stopped,
            position: Duration::ZERO,
            volume: 1.0,
            generation: 0,
            seek_seq: 0,
            pending_seek: None,
            resume_seq: 0,
            pending_resume: None,
            error: None,
            needs_sign_in_prompt: false,
        }
    }
}

impl PlaybackState {
    pub fn current(&self) -> Option<&PlayTrack> {
        self.index.and_then(|i| self.queue.get(i))
    }

    pub fn current_id(&self) -> Option<&str> {
        self.current().map(|t| t.id.as_str())
    }

    pub fn has_next(&self) -> bool {
        self.index.is_some_and(|i| i + 1 < self.queue.len())
    }

    pub fn has_prev(&self) -> bool {
        self.index.is_some()
    }

    pub fn is_playing(&self) -> bool {
        matches!(
            self.status,
            PlayStatus::Playing | PlayStatus::Loading { paused: false }
        )
    }

    pub fn is_active(&self) -> bool {
        self.status != PlayStatus::Stopped && self.current().is_some()
    }
}

pub fn show(
    ui: &mut egui::Ui,
    playback: &PlaybackState,
    can_play: bool,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.horizontal_centered(|ui| {
        if let Some(track) = playback.current()
            && (playback.status != PlayStatus::Stopped || can_play)
        {
            let prev_btn = ui.add_enabled(playback.has_prev(), egui::Button::new("Prev"));
            if super::clicked(&prev_btn) {
                actions.push(Action::PrevTrack);
            }
            let toggle_label = if playback.is_playing() {
                "Pause"
            } else {
                "Play"
            };
            let toggle_btn =
                egui::Button::new(RichText::new(toggle_label).color(palette.on_accent))
                    .fill(palette.accent);
            if super::clicked(&ui.add(toggle_btn)) {
                actions.push(Action::TogglePause);
            }
            let next_btn = ui.add_enabled(playback.has_next(), egui::Button::new("Next"));
            if super::clicked(&next_btn) {
                actions.push(Action::NextTrack);
            }
            ui.add_space(10.0);

            let right = egui::UiBuilder::new().layout(Layout::right_to_left(Align::Center));
            ui.scope_builder(right, |ui| {
                let clock = format_progress(playback.position, track.duration_secs);
                let status_text = match playback.status {
                    PlayStatus::Loading { paused: true } => format!("Loading (paused) · {clock}"),
                    PlayStatus::Loading { paused: false } => format!("Loading… · {clock}"),
                    PlayStatus::Playing | PlayStatus::Paused | PlayStatus::Stopped => clock,
                };
                ui.label(RichText::new(status_text).weak().monospace());
                ui.add_space(8.0);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add(Label::new(RichText::new(&track.title).strong()).truncate());
                    if let Some(err) = &playback.error {
                        ui.add(
                            Label::new(RichText::new(err).color(ui.visuals().error_fg_color))
                                .truncate(),
                        );
                    } else if !track.subtitle.is_empty() {
                        ui.add(Label::new(RichText::new(&track.subtitle).weak()).truncate());
                    }
                });
            });
        } else if let Some(err) = &playback.error {
            ui.colored_label(ui.visuals().error_fg_color, err);
            if playback.needs_sign_in_prompt {
                ui.add_space(8.0);
                let open_lib =
                    egui::Button::new(RichText::new("Open Library").color(palette.on_accent))
                        .fill(palette.accent);
                if super::clicked(&ui.add(open_lib)) {
                    actions.push(Action::Open(Page::Library));
                }
            }
        } else {
            ui.label(RichText::new("Nothing playing").weak());
        }
    });
}

fn format_progress(position: Duration, duration_secs: Option<u32>) -> String {
    let pos = backend::length(position.as_secs().min(u64::from(u32::MAX)) as u32);
    match duration_secs {
        Some(total) => format!("{pos} / {}", backend::length(total)),
        None => pos,
    }
}
