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
    /// Songs whose status could not be read; not asked again this sign-in.
    failed: HashSet<String>,
    /// The save in flight for each song.
    saving: HashMap<String, Save>,
    request: u64,
    /// The last save that failed, shown on the heart until the next click.
    pub error: Option<String>,
}

struct Save {
    request: u64,
    /// The value being saved.
    value: bool,
    /// The value YouTube Music had before it, restored if it fails.
    before: bool,
    /// A newer choice made while this save was in flight.
    next: Option<bool>,
}

/// A save for the app to send: (video id, liked, request).
pub type Send = (String, bool, u64);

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

    /// A request number for reading the song's status, if it is not known,
    /// being read, being saved, or already failed.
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
        match result {
            // A click made while reading wins over what was read.
            Ok(liked) => {
                self.shown.entry(video_id.to_string()).or_insert(liked);
            }
            Err(_) => {
                self.failed.insert(video_id.to_string());
            }
        }
    }

    /// Flip the song's like at once; returns the save to send, if one is not
    /// already in flight for it.
    pub fn toggle(&mut self, video_id: &str) -> Option<Send> {
        self.error = None;
        let value = !self.liked(video_id);
        self.shown.insert(video_id.to_string(), value);
        // Whatever the read says, the click decides now.
        self.loading.remove(video_id);
        if let Some(save) = self.saving.get_mut(video_id) {
            save.next = (value != save.value).then_some(value);
            return None;
        }
        // Unknown counts as not liked, as shown.
        let before = !value;
        Some(self.start(video_id, value, before))
    }

    fn start(&mut self, video_id: &str, value: bool, before: bool) -> Send {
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

    /// A save landed. Returns the next save to send, if the user changed
    /// their mind meanwhile, and whether YouTube Music's likes changed.
    pub fn saved(
        &mut self,
        video_id: &str,
        request: u64,
        result: Result<(), String>,
    ) -> (Option<Send>, bool) {
        let Some(save) = self.saving.get(video_id) else {
            return (None, false);
        };
        if save.request != request {
            return (None, false);
        }
        let save = self.saving.remove(video_id).expect("checked above");
        let confirmed = match result {
            Ok(()) => save.value,
            Err(why) => {
                self.error = Some(why);
                save.before
            }
        };
        match save.next {
            Some(next) if next != confirmed => (
                Some(self.start(video_id, next, confirmed)),
                confirmed == save.value,
            ),
            _ => {
                self.shown.insert(video_id.to_string(), confirmed);
                (None, confirmed == save.value && confirmed != save.before)
            }
        }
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

        let (_, value, request) = likes.toggle("a").expect("a save goes out");
        assert!(value);
        assert!(likes.liked("a"), "shown at once");
        assert_eq!(
            likes.saved("a", request, Err("offline".into())),
            (None, false)
        );
        assert!(!likes.liked("a"), "back to what was saved");
        assert_eq!(likes.error.as_deref(), Some("offline"));
        likes.toggle("a");
        assert_eq!(likes.error, None, "a new click clears the error");
    }

    #[test]
    fn quick_clicks_are_saved_in_order() {
        let mut likes = Likes::default();
        let (_, first, request) = likes.toggle("a").unwrap();
        assert!(first);
        // Two more clicks while the first is in flight: nothing new is sent
        // until it lands, and then only if the user ended somewhere else.
        assert_eq!(likes.toggle("a"), None);
        assert!(!likes.liked("a"));
        let (send, changed) = likes.saved("a", request, Ok(()));
        let (_, value, request) = send.expect("the newer choice is sent next");
        assert!(!value);
        assert!(changed);
        // The second save fails: back to what the first one saved.
        likes.saved("a", request, Err("offline".into()));
        assert!(likes.liked("a"));

        // Click twice within one save: the first save already went out, so
        // one more puts it back.
        let (_, value, request) = likes.toggle("a").unwrap();
        assert!(!value);
        assert_eq!(likes.toggle("a"), None);
        let (send, _) = likes.saved("a", request, Ok(()));
        let (_, value, request) = send.expect("the like is put back");
        assert!(value);
        assert_eq!(likes.saved("a", request, Ok(())), (None, true));
        assert!(likes.liked("a"));

        // Click twice within one save that fails: YouTube Music never
        // changed, and the second click already matches it.
        let (_, _, request) = likes.toggle("a").unwrap();
        likes.toggle("a");
        assert_eq!(
            likes.saved("a", request, Err("offline".into())),
            (None, false)
        );
        assert!(likes.liked("a"));
    }

    #[test]
    fn a_click_wins_over_a_read_still_on_its_way() {
        let mut likes = Likes::default();
        let read = likes.wants_status("a").unwrap();
        let (_, _, save) = likes.toggle("a").unwrap();
        likes.loaded("a", read, Ok(false));
        assert!(likes.liked("a"));
        likes.saved("a", save, Ok(()));
        assert!(likes.liked("a"));
        // A failed read is not retried every frame.
        let read = likes.wants_status("b").unwrap();
        likes.loaded("b", read, Err("offline".into()));
        assert_eq!(likes.wants_status("b"), None);
    }
}
