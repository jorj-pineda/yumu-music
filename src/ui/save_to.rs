//! The "Save to playlist" dialog: the signed-in user's playlists, each with a
//! checkmark saying whether the song is in it.
//!
//! A click shows its result at once. Edits live in [`PlaylistEdits`], not in
//! a dialog, so closing and reopening one never loses or doubles them: they
//! go out one at a time per song and playlist, a click while one is in flight
//! is remembered and sent when it lands, and a failed edit goes back to the
//! last state YouTube Music confirmed and says why.

use std::collections::HashMap;

use eframe::egui::{self, Align, Layout, RichText};

use super::Action;
use crate::backend::{PlayTrack, PlaylistChoice};
use crate::theme::Palette;

/// The open dialog: the song, and its playlists as YouTube Music listed them.
pub struct SaveTo {
    pub track: PlayTrack,
    /// The sign-in it was opened for; another one closes it.
    pub attempt: u64,
    /// The request for the playlist list.
    pub request: u64,
    pub choices: Choices,
    /// Where the keyboard focus goes back to when it closes: the song row
    /// whose menu opened it from the keyboard.
    pub return_focus: Option<egui::Id>,
    /// The first checkbox takes the focus once the list is in.
    focus_first: bool,
    /// Saves that landed while the list was loading, applied to it.
    confirmed: HashMap<String, bool>,
}

pub enum Choices {
    Loading,
    Loaded(Vec<PlaylistChoice>),
    Failed(String),
}

impl SaveTo {
    pub fn new(
        track: PlayTrack,
        attempt: u64,
        request: u64,
        return_focus: Option<egui::Id>,
    ) -> Self {
        Self {
            track,
            attempt,
            request,
            choices: Choices::Loading,
            return_focus,
            focus_first: true,
            confirmed: HashMap::new(),
        }
    }

    pub fn loaded(&mut self, request: u64, result: Result<Vec<PlaylistChoice>, String>) {
        if request != self.request || !matches!(self.choices, Choices::Loading) {
            return;
        }
        self.choices = match result {
            Ok(mut choices) => {
                for choice in &mut choices {
                    if let Some(&contains) = self.confirmed.get(&choice.id) {
                        choice.contains = contains;
                    }
                }
                Choices::Loaded(choices)
            }
            Err(why) => Choices::Failed(why),
        };
    }

    /// A save to the playlist landed: the list says so from now on.
    pub fn confirm(&mut self, playlist_id: &str, contains: bool) {
        self.confirmed.insert(playlist_id.to_string(), contains);
        if let Choices::Loaded(choices) = &mut self.choices
            && let Some(choice) = choices.iter_mut().find(|c| c.id == playlist_id)
        {
            choice.contains = contains;
        }
    }

    /// What YouTube Music listed for the playlist, if the list is in.
    pub fn listed(&self, playlist_id: &str) -> Option<bool> {
        match &self.choices {
            Choices::Loaded(choices) => choices
                .iter()
                .find(|c| c.id == playlist_id)
                .map(|c| c.contains),
            _ => None,
        }
    }
}

/// Edits to playlists: the one in flight for each song and playlist, and the
/// last failure for each.
#[derive(Default)]
pub struct PlaylistEdits {
    saving: HashMap<(String, String), Edit>,
    errors: HashMap<(String, String), String>,
    request: u64,
}

struct Edit {
    /// The sign-in it was sent for; a newer choice is sent only for the same
    /// one.
    attempt: u64,
    request: u64,
    /// Whether the song is being added (or removed).
    add: bool,
    /// A newer choice made while this edit was in flight.
    next: Option<bool>,
    track: PlayTrack,
}

/// An edit for the app to send: (video id, playlist id, add, request).
pub type Send = (String, String, bool, u64);

/// What a landed edit means for the app.
#[derive(Debug, PartialEq)]
pub struct Landed {
    /// The next edit to send, when the user changed their mind meanwhile.
    pub send: Option<Send>,
    /// Whether the song is now in the playlist, when YouTube Music said so.
    pub changed_to: Option<bool>,
    /// Whether it failed, so the app can say so.
    pub failed: bool,
    /// The song it was for.
    pub track: Option<PlayTrack>,
}

fn key(video_id: &str, playlist_id: &str) -> (String, String) {
    (video_id.to_string(), playlist_id.to_string())
}

impl PlaylistEdits {
    /// What the dialog shows for the playlist: the choice being saved, if
    /// any, or else what is `known`.
    pub fn shown(&self, video_id: &str, playlist_id: &str, known: bool) -> bool {
        self.saving
            .get(&key(video_id, playlist_id))
            .map_or(known, |edit| edit.next.unwrap_or(edit.add))
    }

    pub fn error_for(&self, video_id: &str, playlist_id: &str) -> Option<&str> {
        self.errors
            .get(&key(video_id, playlist_id))
            .map(String::as_str)
    }

    /// The user chose `add` for the song in the playlist, which showed
    /// `known` until now. Returns the edit to send, if one is needed and none
    /// is in flight for it.
    pub fn set(
        &mut self,
        track: &PlayTrack,
        playlist_id: &str,
        add: bool,
        known: bool,
        attempt: u64,
    ) -> Option<Send> {
        let k = key(&track.id, playlist_id);
        self.errors.remove(&k);
        if let Some(edit) = self.saving.get_mut(&k) {
            edit.next = (add != edit.add).then_some(add);
            return None;
        }
        if add == known {
            return None;
        }
        Some(self.start(k, track.clone(), add, attempt))
    }

    fn start(&mut self, k: (String, String), track: PlayTrack, add: bool, attempt: u64) -> Send {
        self.request += 1;
        let send = (k.0.clone(), k.1.clone(), add, self.request);
        self.saving.insert(
            k,
            Edit {
                attempt,
                request: self.request,
                add,
                next: None,
                track,
            },
        );
        send
    }

    /// An edit landed. `attempt` and `signed_in` say whether a newer choice
    /// can still be sent for it.
    pub fn saved(
        &mut self,
        video_id: &str,
        playlist_id: &str,
        request: u64,
        result: Result<(), String>,
        attempt: u64,
        signed_in: bool,
    ) -> Landed {
        let k = key(video_id, playlist_id);
        let none = Landed {
            send: None,
            changed_to: None,
            failed: false,
            track: None,
        };
        if self
            .saving
            .get(&k)
            .is_none_or(|edit| edit.request != request)
        {
            return none;
        }
        let Some(edit) = self.saving.remove(&k) else {
            return none;
        };
        match result {
            Ok(()) => {
                let send = edit
                    .next
                    .filter(|&next| next != edit.add && signed_in && edit.attempt == attempt)
                    .map(|next| self.start(k, edit.track.clone(), next, attempt));
                Landed {
                    send,
                    changed_to: Some(edit.add),
                    failed: false,
                    track: Some(edit.track),
                }
            }
            Err(why) => {
                // A newer choice goes with it: the user sees the failure and
                // can click again.
                self.errors.insert(k, why);
                Landed {
                    failed: true,
                    track: Some(edit.track),
                    ..none
                }
            }
        }
    }
}

/// Draw the dialog. Escape, a click outside or "Done" closes it. `known`
/// says whether the song is in a playlist as far as the app knows: what the
/// list said, unless an edit saved since says otherwise.
pub fn show(
    ctx: &egui::Context,
    save: &mut SaveTo,
    edits: &PlaylistEdits,
    known: &dyn Fn(&str, bool) -> bool,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let modal = egui::Modal::new(egui::Id::new("save_to_playlist")).show(ctx, |ui| {
        ui.set_width(320.0);
        ui.heading("Save to playlist");
        ui.add(
            egui::Label::new(RichText::new(&save.track.title).color(palette.secondary)).truncate(),
        );
        ui.add_space(8.0);
        let mut focus_done = false;
        match &save.choices {
            Choices::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading your playlists…");
                });
                focus_done = save.focus_first;
            }
            Choices::Failed(why) => {
                ui.label(RichText::new(why).color(palette.danger));
                focus_done = std::mem::take(&mut save.focus_first);
            }
            Choices::Loaded(choices) if choices.is_empty() => {
                ui.label("You have no playlists to save to yet.");
                focus_done = std::mem::take(&mut save.focus_first);
            }
            Choices::Loaded(choices) => {
                let focus_first = std::mem::take(&mut save.focus_first);
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (i, choice) in choices.iter().enumerate() {
                            let contains = edits.shown(
                                &save.track.id,
                                &choice.id,
                                known(&choice.id, choice.contains),
                            );
                            let response = draw_choice(ui, choice, contains, palette, actions);
                            if focus_first && i == 0 {
                                response.request_focus();
                            }
                            if let Some(why) = edits.error_for(&save.track.id, &choice.id) {
                                ui.label(RichText::new(why).small().color(palette.danger));
                            }
                        }
                    });
            }
        }
        ui.add_space(8.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let done = ui.button("Done");
            if focus_done && !done.has_focus() {
                done.request_focus();
            }
            if super::clicked(&done) {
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
    choice: &PlaylistChoice,
    contains: bool,
    palette: &Palette,
    actions: &mut Vec<Action>,
) -> egui::Response {
    let mut checked = contains;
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
            ui.checkbox(&mut checked, &choice.title)
        })
        .inner;
    if response.changed() {
        actions.push(Action::SetInPlaylist {
            playlist_id: choice.id.clone(),
            add: checked,
        });
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> PlayTrack {
        PlayTrack {
            id: "v1".into(),
            title: "Song".into(),
            subtitle: String::new(),
            artists: vec![],
            album: None,
            duration_secs: None,
            artwork: None,
        }
    }

    #[test]
    fn a_click_shows_at_once_and_a_failure_goes_back() {
        let mut edits = PlaylistEdits::default();
        let send = edits.set(&track(), "PL1", true, false, 1).unwrap();
        assert_eq!(send, ("v1".into(), "PL1".into(), true, 1));
        assert!(edits.shown("v1", "PL1", false));
        let landed = edits.saved("v1", "PL1", 1, Err("offline".into()), 1, true);
        assert!(landed.failed);
        assert_eq!(landed.track, Some(track()));
        assert!(!edits.shown("v1", "PL1", false));
        assert_eq!(edits.error_for("v1", "PL1"), Some("offline"));
        assert!(edits.set(&track(), "PL1", true, false, 1).is_some());
        assert_eq!(edits.error_for("v1", "PL1"), None);
    }

    #[test]
    fn quick_clicks_are_sent_in_order() {
        let mut edits = PlaylistEdits::default();
        assert!(edits.set(&track(), "PL1", true, false, 1).is_some());
        assert_eq!(edits.set(&track(), "PL1", false, true, 1), None, "waits");
        assert!(!edits.shown("v1", "PL1", false));
        let landed = edits.saved("v1", "PL1", 1, Ok(()), 1, true);
        assert_eq!(landed.send, Some(("v1".into(), "PL1".into(), false, 2)));
        assert_eq!(landed.changed_to, Some(true));
        let landed = edits.saved("v1", "PL1", 2, Ok(()), 1, true);
        assert_eq!(landed.changed_to, Some(false));
        assert_eq!(landed.send, None);
    }

    #[test]
    fn a_newer_choice_waits_for_the_same_sign_in() {
        let mut edits = PlaylistEdits::default();
        assert!(edits.set(&track(), "PL1", true, false, 1).is_some());
        assert_eq!(edits.set(&track(), "PL1", false, true, 1), None);
        let landed = edits.saved("v1", "PL1", 1, Ok(()), 2, true);
        assert_eq!(landed.send, None, "another sign-in");
        assert_eq!(landed.changed_to, Some(true), "still counts");
    }

    #[test]
    fn clicking_back_and_forth_while_saving_sends_nothing_more() {
        let mut edits = PlaylistEdits::default();
        assert!(edits.set(&track(), "PL1", true, false, 1).is_some());
        assert_eq!(edits.set(&track(), "PL1", false, true, 1), None);
        assert_eq!(edits.set(&track(), "PL1", true, false, 1), None);
        let landed = edits.saved("v1", "PL1", 1, Ok(()), 1, true);
        assert_eq!(landed.send, None);
        assert!(edits.shown("v1", "PL1", true));
    }

    #[test]
    fn a_save_landing_while_the_list_loads_is_kept() {
        let mut save = SaveTo::new(track(), 1, 5, None);
        save.confirm("PL1", true);
        let listed = PlaylistChoice {
            id: "PL1".into(),
            title: "j".into(),
            contains: false,
        };
        save.loaded(5, Ok(vec![listed]));
        assert_eq!(save.listed("PL1"), Some(true));
    }

    #[test]
    fn an_old_list_answer_is_ignored() {
        let mut save = SaveTo::new(track(), 1, 5, None);
        save.loaded(4, Err("old".into()));
        assert!(matches!(save.choices, Choices::Loading));
    }
}
