//! The "Save to playlist" dialog: the signed-in user's playlists, each with a
//! checkmark saying whether the song is in it.
//!
//! A click shows its result at once. Edits go out one at a time per playlist,
//! so quick clicks cannot reach YouTube Music out of order: a click while one
//! is in flight is remembered and sent when it lands. A failed edit goes back
//! to the last state YouTube Music confirmed and says why.

use std::collections::HashMap;

use eframe::egui::{self, Align, Layout, RichText};

use super::Action;
use crate::backend::{PlayTrack, PlaylistChoice};
use crate::theme::Palette;

/// The song being saved, and its playlists as far as the window knows.
pub struct SaveTo {
    pub track: PlayTrack,
    /// The sign-in this dialog belongs to.
    pub attempt: u64,
    /// The request for the playlist list.
    pub request: u64,
    pub choices: Choices,
    /// The edit in flight for each playlist.
    saving: HashMap<String, Edit>,
    /// The playlist whose last edit failed, and why, until it is clicked
    /// again.
    error: Option<(String, String)>,
}

pub enum Choices {
    Loading,
    Loaded(Vec<PlaylistChoice>),
    Failed(String),
}

struct Edit {
    request: u64,
    /// Whether the song is being added (or removed).
    add: bool,
    /// A newer choice made while this edit was in flight.
    next: Option<bool>,
}

/// An edit for the app to send: (playlist id, add, request).
pub type Send = (String, bool, u64);

impl SaveTo {
    pub fn new(track: PlayTrack, attempt: u64, request: u64) -> Self {
        Self {
            track,
            attempt,
            request,
            choices: Choices::Loading,
            saving: HashMap::new(),
            error: None,
        }
    }

    pub fn loaded(&mut self, request: u64, result: Result<Vec<PlaylistChoice>, String>) {
        if request != self.request || !matches!(self.choices, Choices::Loading) {
            return;
        }
        self.choices = match result {
            Ok(choices) => Choices::Loaded(choices),
            Err(why) => Choices::Failed(why),
        };
    }

    fn choice_mut(&mut self, playlist_id: &str) -> Option<&mut PlaylistChoice> {
        match &mut self.choices {
            Choices::Loaded(choices) => choices.iter_mut().find(|c| c.id == playlist_id),
            _ => None,
        }
    }

    /// Show the song as in the playlist (`add`) or not, at once; returns the
    /// edit to send, if one is needed and none is in flight for it.
    /// `next_request` numbers it.
    pub fn set(&mut self, playlist_id: &str, add: bool, next_request: u64) -> Option<Send> {
        if self.error.as_ref().is_some_and(|(id, _)| id == playlist_id) {
            self.error = None;
        }
        let choice = self.choice_mut(playlist_id)?;
        let before = std::mem::replace(&mut choice.contains, add);
        if let Some(edit) = self.saving.get_mut(playlist_id) {
            edit.next = (add != edit.add).then_some(add);
            return None;
        }
        if before == add {
            return None;
        }
        self.saving.insert(
            playlist_id.to_string(),
            Edit {
                request: next_request,
                add,
                next: None,
            },
        );
        Some((playlist_id.to_string(), add, next_request))
    }

    /// An edit landed. Returns the next one to send, numbered `next_request`,
    /// when the user changed their mind meanwhile, and whether the playlist
    /// now changed (with what was done) so the app can refresh it.
    pub fn saved(
        &mut self,
        playlist_id: &str,
        request: u64,
        result: Result<(), String>,
        next_request: u64,
    ) -> (Option<Send>, Option<bool>) {
        let Some(edit) = self.saving.get(playlist_id) else {
            return (None, None);
        };
        if edit.request != request {
            return (None, None);
        }
        let Some(edit) = self.saving.remove(playlist_id) else {
            return (None, None);
        };
        match result {
            Ok(()) => {
                if self.error.as_ref().is_some_and(|(id, _)| id == playlist_id) {
                    self.error = None;
                }
                // What YouTube Music has now is `edit.add`.
                let send = edit.next.filter(|&next| next != edit.add).map(|next| {
                    self.saving.insert(
                        playlist_id.to_string(),
                        Edit {
                            request: next_request,
                            add: next,
                            next: None,
                        },
                    );
                    (playlist_id.to_string(), next, next_request)
                });
                (send, Some(edit.add))
            }
            Err(why) => {
                // Back to what YouTube Music still has: the opposite of the
                // edit that failed. A newer choice is dropped with it, since
                // the user sees the failure and can click again.
                if let Some(choice) = self.choice_mut(playlist_id) {
                    choice.contains = !edit.add;
                }
                self.error = Some((playlist_id.to_string(), why));
                (None, None)
            }
        }
    }

    /// Whether an edit with this request is in flight here.
    pub fn owns(&self, playlist_id: &str, request: u64) -> bool {
        self.saving
            .get(playlist_id)
            .is_some_and(|edit| edit.request == request)
    }

    /// Whether edits are still in flight.
    pub fn busy(&self) -> bool {
        !self.saving.is_empty()
    }

    pub fn error_for(&self, playlist_id: &str) -> Option<&str> {
        self.error
            .as_ref()
            .filter(|(id, _)| id == playlist_id)
            .map(|(_, why)| why.as_str())
    }
}

/// Draw the dialog. Escape, a click outside or "Done" closes it.
pub fn show(ctx: &egui::Context, save: &SaveTo, palette: &Palette, actions: &mut Vec<Action>) {
    let modal = egui::Modal::new(egui::Id::new("save_to_playlist")).show(ctx, |ui| {
        ui.set_width(320.0);
        ui.heading("Save to playlist");
        ui.add(
            egui::Label::new(RichText::new(&save.track.title).color(palette.secondary)).truncate(),
        );
        ui.add_space(8.0);
        match &save.choices {
            Choices::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading your playlists…");
                });
            }
            Choices::Failed(why) => {
                ui.label(RichText::new(why).color(palette.danger));
            }
            Choices::Loaded(choices) if choices.is_empty() => {
                ui.label("You have no playlists to save to yet.");
            }
            Choices::Loaded(choices) => {
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for choice in choices {
                            draw_choice(ui, save, choice, palette, actions);
                        }
                    });
            }
        }
        ui.add_space(8.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if super::clicked(&ui.button("Done")) {
                ui.close();
            }
        });
    });
    if modal.should_close() {
        actions.push(Action::CloseSaveToPlaylist);
    }
}

fn draw_choice(
    ui: &mut egui::Ui,
    save: &SaveTo,
    choice: &PlaylistChoice,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let mut contains = choice.contains;
    let response = ui
        .push_id(("save_to", &choice.id), |ui| {
            // An empty box must show against the dialog, not blend into it.
            let widgets = &mut ui.visuals_mut().widgets;
            widgets.inactive.bg_fill = palette.surface_active;
            widgets.inactive.bg_stroke = egui::Stroke::new(1.0, palette.secondary);
            widgets.hovered.bg_stroke = egui::Stroke::new(1.0, palette.text);
            // Square, since more than one can be checked.
            for state in [
                &mut widgets.inactive,
                &mut widgets.hovered,
                &mut widgets.active,
            ] {
                state.corner_radius = egui::CornerRadius::same(3);
            }
            ui.checkbox(&mut contains, &choice.title)
        })
        .inner;
    if response.changed() {
        actions.push(Action::SetInPlaylist {
            playlist_id: choice.id.clone(),
            add: contains,
        });
    }
    if let Some(why) = save.error_for(&choice.id) {
        ui.label(RichText::new(why).small().color(palette.danger));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog() -> SaveTo {
        let track = PlayTrack {
            id: "v1".into(),
            title: "Song".into(),
            subtitle: String::new(),
            artists: vec![],
            album: None,
            duration_secs: None,
            artwork: None,
        };
        let mut save = SaveTo::new(track, 1, 1);
        save.loaded(
            1,
            Ok(vec![PlaylistChoice {
                id: "PL1".into(),
                title: "j".into(),
                contains: false,
            }]),
        );
        save
    }

    fn contains(save: &SaveTo) -> bool {
        match &save.choices {
            Choices::Loaded(c) => c[0].contains,
            _ => panic!("loaded"),
        }
    }

    #[test]
    fn a_click_shows_at_once_and_a_failure_goes_back() {
        let mut save = dialog();
        assert_eq!(save.set("PL1", true, 2), Some(("PL1".into(), true, 2)));
        assert!(contains(&save));
        assert_eq!(save.saved("PL1", 2, Err("offline".into()), 3), (None, None));
        assert!(!contains(&save));
        assert_eq!(save.error_for("PL1"), Some("offline"));
        assert_eq!(save.set("PL1", true, 3), Some(("PL1".into(), true, 3)));
        assert_eq!(save.error_for("PL1"), None);
    }

    #[test]
    fn quick_clicks_are_sent_in_order() {
        let mut save = dialog();
        assert!(save.set("PL1", true, 2).is_some());
        assert_eq!(save.set("PL1", false, 3), None, "waits for the add");
        assert!(!contains(&save));
        let (send, changed) = save.saved("PL1", 2, Ok(()), 3);
        assert_eq!(send, Some(("PL1".into(), false, 3)));
        assert_eq!(changed, Some(true));
        assert_eq!(save.saved("PL1", 3, Ok(()), 4), (None, Some(false)));
        assert!(!contains(&save));
    }

    #[test]
    fn clicking_back_and_forth_while_saving_sends_nothing_more() {
        let mut save = dialog();
        assert!(save.set("PL1", true, 2).is_some());
        assert_eq!(save.set("PL1", false, 3), None);
        assert_eq!(save.set("PL1", true, 3), None);
        assert_eq!(save.saved("PL1", 2, Ok(()), 3), (None, Some(true)));
        assert!(contains(&save));
    }

    #[test]
    fn an_old_list_answer_is_ignored() {
        let track = dialog().track;
        let mut save = SaveTo::new(track, 1, 5);
        save.loaded(4, Err("old".into()));
        assert!(matches!(save.choices, Choices::Loading));
    }
}
