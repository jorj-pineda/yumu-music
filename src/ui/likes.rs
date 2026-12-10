//! Which songs the signed-in user likes, as far as the window knows.
//!
//! A click shows its result at once. Saves go out one at a time per song, so
//! quick clicks cannot reach YouTube Music out of order: a click while one is
//! in flight is remembered and sent when it lands. A failed save goes back to
//! the last value YouTube Music confirmed.

use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct Likes {
    /// The sign-in these answers belong to; another one starts over.
    pub attempt: u64,
    /// What each song shows: the last known or chosen value.
    shown: HashMap<String, bool>,
    /// Status reads in flight, by song.
    loading: HashMap<String, u64>,
    /// Songs whose status could not be read; asked again on their next visit.
    failed: HashSet<String>,
    /// Songs visited again while a read was in flight: if it fails, the new
    /// visit still gets its own try.
    revisited: HashSet<String>,
    /// The save in flight for each song.
    saving: HashMap<String, Save>,
    request: u64,
    /// The song whose last save failed, and why, until it is clicked again.
    error: Option<(String, String)>,
}

struct Save {
    request: u64,
    /// The value being saved.
    value: bool,
    /// What YouTube Music had before it, restored if it fails; `None` when
    /// that was never read.
    before: Option<bool>,
    /// A newer choice made while this save was in flight.
    next: Option<bool>,
}

/// A save for the app to send: (video id, liked, request).
pub type Send = (String, bool, u64);

/// What a landed save means for the app.
#[derive(Debug, PartialEq)]
pub struct Saved {
    /// The next save to send, when the user changed their mind meanwhile.
    pub send: Option<Send>,
    /// Whether the song is now in Liked Music, when the save changed it.
    pub changed_to: Option<bool>,
}

impl Likes {
    /// Forget everything for another sign-in. Request numbers keep counting,
    /// so an answer meant for the old one is never taken for a new request.
    pub fn restart(&mut self, attempt: u64) {
        *self = Self {
            attempt,
            request: self.request,
            ..Self::default()
        };
    }

    /// Whether the song shows as liked; unknown songs show as not liked.
    pub fn liked(&self, video_id: &str) -> bool {
        self.shown.get(video_id).copied().unwrap_or(false)
    }

    /// Why the song's last save failed, until it is clicked again.
    pub fn error_for(&self, video_id: &str) -> Option<&str> {
        self.error
            .as_ref()
            .filter(|(id, _)| id == video_id)
            .map(|(_, why)| why.as_str())
    }

    /// The song is playing again: a read that failed before may work now.
    pub fn visit(&mut self, video_id: &str) {
        self.failed.remove(video_id);
        if self.loading.contains_key(video_id) {
            self.revisited.insert(video_id.to_string());
        }
    }

    /// A request number for reading the song's status, if it is not known,
    /// being read, being saved, or failed on this visit.
    pub fn wants_status(&mut self, video_id: &str) -> Option<u64> {
        if self.shown.contains_key(video_id)
            || self.loading.contains_key(video_id)
            || self.saving.contains_key(video_id)
            || self.failed.contains(video_id)
        {
            return None;
        }
        self.request += 1;
        self.loading.insert(video_id.to_string(), self.request);
        Some(self.request)
    }

    pub fn loaded(&mut self, video_id: &str, request: u64, result: Result<bool, String>) {
        if self.loading.get(video_id) != Some(&request) {
            return;
        }
        self.loading.remove(video_id);
        let revisited = self.revisited.remove(video_id);
        match result {
            // A click made while reading wins over what was read.
            Ok(liked) => {
                self.shown.entry(video_id.to_string()).or_insert(liked);
            }
            Err(_) if !revisited => {
                self.failed.insert(video_id.to_string());
            }
            Err(_) => {}
        }
    }

    /// Show the song as `liked` at once; returns the save to send, if one is
    /// needed and not already in flight for it. The value is what the user
    /// asked for, so an answer landing on the same frame cannot turn a like
    /// into its opposite.
    pub fn set(&mut self, video_id: &str, liked: bool) -> Option<Send> {
        if self.error_for(video_id).is_some() {
            self.error = None;
        }
        let known = self.shown.insert(video_id.to_string(), liked);
        // Whatever a read in flight says, the click decides now.
        self.loading.remove(video_id);
        self.revisited.remove(video_id);
        self.failed.remove(video_id);
        if let Some(save) = self.saving.get_mut(video_id) {
            save.next = (liked != save.value).then_some(liked);
            return None;
        }
        if known == Some(liked) {
            return None;
        }
        Some(self.start(video_id, liked, known))
    }

    fn start(&mut self, video_id: &str, value: bool, before: Option<bool>) -> Send {
        self.request += 1;
        self.saving.insert(
            video_id.to_string(),
            Save {
                request: self.request,
                value,
                before,
                next: None,
            },
        );
        (video_id.to_string(), value, self.request)
    }

    /// A save landed.
    pub fn saved(&mut self, video_id: &str, request: u64, result: Result<(), String>) -> Saved {
        let none = Saved {
            send: None,
            changed_to: None,
        };
        if self.saving.get(video_id).map(|save| save.request) != Some(request) {
            return none;
        }
        let save = self.saving.remove(video_id).expect("checked above");
        let (confirmed, changed_to) = match result {
            Ok(()) => {
                // An older failure no longer describes the song.
                if self.error_for(video_id).is_some() {
                    self.error = None;
                }
                (Some(save.value), Some(save.value))
            }
            Err(why) => {
                self.error = Some((video_id.to_string(), why));
                (save.before, None)
            }
        };
        let send = match save.next {
            Some(next) if Some(next) != confirmed => Some(self.start(video_id, next, confirmed)),
            _ => {
                match confirmed {
                    Some(value) => self.shown.insert(video_id.to_string(), value),
                    // Never read and not saved: unknown again, so read it.
                    None => self.shown.remove(video_id),
                };
                None
            }
        };
        Saved { send, changed_to }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_shows_at_once_and_a_failure_goes_back() {
        let mut likes = Likes::default();
        let read = likes.wants_status("a").expect("unknown songs are read");
        assert_eq!(likes.wants_status("a"), None, "one read at a time");
        likes.loaded("a", read, Ok(false));
        assert!(!likes.liked("a"));

        let (_, value, request) = likes.set("a", true).expect("a save goes out");
        assert!(value);
        assert!(likes.liked("a"), "shown at once");
        let saved = likes.saved("a", request, Err("offline".into()));
        assert_eq!(saved.changed_to, None);
        assert!(!likes.liked("a"), "back to what was saved");
        assert_eq!(likes.error_for("a"), Some("offline"));
        assert_eq!(likes.error_for("b"), None, "the error stays with its song");
        likes.set("a", true);
        assert_eq!(likes.error_for("a"), None, "a new click clears it");
    }

    #[test]
    fn a_click_sets_what_was_shown_even_if_a_read_lands_first() {
        let mut likes = Likes::default();
        let read = likes.wants_status("a").unwrap();
        // The read lands on the same frame as a click on the empty heart:
        // the song is already liked, so nothing is sent, and it stays liked.
        likes.loaded("a", read, Ok(true));
        assert_eq!(likes.set("a", true), None);
        assert!(likes.liked("a"));
    }

    #[test]
    fn quick_clicks_are_saved_in_order() {
        let mut likes = Likes::default();
        let (_, first, request) = likes.set("a", true).unwrap();
        assert!(first);
        // A click while the first is in flight waits for it.
        assert_eq!(likes.set("a", false), None);
        assert!(!likes.liked("a"));
        let saved = likes.saved("a", request, Ok(()));
        assert_eq!(saved.changed_to, Some(true));
        let (_, value, request) = saved.send.expect("the newer choice is sent next");
        assert!(!value);
        // That one fails: back to what the first one saved.
        likes.saved("a", request, Err("offline".into()));
        assert!(likes.liked("a"));

        // Two clicks within one save that fails: YouTube Music never changed,
        // and the second click already matches it.
        let (_, _, request) = likes.set("a", false).unwrap();
        likes.set("a", true);
        let saved = likes.saved("a", request, Err("offline".into()));
        assert_eq!(saved.send, None);
        assert!(likes.liked("a"));
    }

    #[test]
    fn a_status_never_read_is_not_made_up() {
        let mut likes = Likes::default();
        // The read failed; the song is read again on its next visit.
        let read = likes.wants_status("a").unwrap();
        likes.loaded("a", read, Err("offline".into()));
        assert_eq!(likes.wants_status("a"), None, "not every frame");
        likes.visit("a");
        assert!(likes.wants_status("a").is_some());

        // A save made before the status was known fails: the status is
        // unknown again rather than "not liked", and it is read again.
        let mut likes = Likes::default();
        let (_, _, request) = likes.set("b", true).unwrap();
        likes.saved("b", request, Err("offline".into()));
        assert!(!likes.liked("b"));
        assert!(likes.wants_status("b").is_some());
    }

    #[test]
    fn a_second_visit_during_a_read_gets_its_own_try() {
        let mut likes = Likes::default();
        let first = likes.wants_status("v").unwrap();
        likes.visit("v");
        assert_eq!(likes.wants_status("v"), None, "one read at a time");
        likes.loaded("v", first, Err("offline".into()));
        assert!(likes.wants_status("v").is_some());
    }
}
