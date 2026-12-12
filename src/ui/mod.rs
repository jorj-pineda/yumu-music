//! The app window's views. A view draws the state it is given and pushes what
//! the user asked for as an [`Action`]; the app applies actions after drawing,
//! so no view changes state while it is being drawn.
//
// The views-emit-actions pattern follows Spotifast (MIT), src/ui and src/app.rs.

pub mod artwork;
pub mod auth;
pub mod detail;
pub mod home;
pub mod icons;
pub mod keys;
pub mod library;
pub mod likes;
pub mod lyrics;
pub mod mini;
pub mod player_bar;
pub mod queue;
pub mod save_to;
pub mod search;
pub mod sidebar;

use std::time::Duration;

use eframe::egui;

use crate::backend::{ArtworkKey, DetailKind, Kind, PlayTrack};

/// Returns `response.clicked()`, and records on the egui context when the click
/// came from keyboard activation (`Enter` or `Space` on a focused widget)
/// rather than a pointer or AccessKit click. That lets post-click shortcut
/// replay skip `Enter`/`Space` keys that a widget already handled.
fn can_save_id() -> egui::Id {
    egui::Id::new("can_save_to_playlists")
}

/// Whether song menus offer "Save to playlist…" this frame: only for a
/// signed-in user. Set by the app before drawing.
pub fn set_can_save_to_playlists(ctx: &egui::Context, can: bool) {
    ctx.data_mut(|d| d.insert_temp(can_save_id(), can));
}

fn can_save_to_playlists(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp(can_save_id())).unwrap_or(false)
}

pub fn clicked(response: &egui::Response) -> bool {
    if !response.clicked() {
        return false;
    }
    let from_pointer = response.clicked_by(egui::PointerButton::Primary);
    let from_accesskit = response
        .ctx
        .input(|i| i.has_accesskit_action_request(response.id, egui::accesskit::Action::Click));
    // In egui, `clicked()` is only true for a primary pointer click, an
    // AccessKit Click, or keyboard Space/Enter on a focused widget (whose focus
    // may be cleared later in the same pass if the pointer clicked elsewhere).
    if !from_pointer && !from_accesskit {
        keys::mark_key_activation(&response.ctx);
    }
    true
}

/// What the main view shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Home,
    Search,
    Library,
    Queue,
    Detail {
        kind: DetailKind,
        id: String,
        title: String,
        /// True for playlists opened from the signed-in user's Library or
        /// Sidebar: these must load only via authenticated YouTube TV browse
        /// and never fall back to the public metadata client.
        from_library: bool,
    },
}

impl Page {
    pub fn detail(kind: DetailKind, id: String, title: String) -> Self {
        Self::Detail {
            kind,
            id,
            title,
            from_library: false,
        }
    }

    pub fn library_playlist(id: String, title: String) -> Self {
        Self::Detail {
            kind: DetailKind::Playlist,
            id,
            title,
            from_library: true,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Home => "Home",
            Self::Search => "Search",
            Self::Library => "Library",
            Self::Queue => "Queue",
            Self::Detail { title, .. } => title,
        }
    }

    pub fn detail_key(&self) -> Option<(DetailKind, &str)> {
        match self {
            Self::Detail { kind, id, .. } => Some((*kind, id.as_str())),
            _ => None,
        }
    }

    /// Whether this page is a signed-in Library playlist (including Liked
    /// Music) that must stay authenticated and be cleared on sign-out.
    pub fn is_library_playlist(&self) -> bool {
        matches!(
            self,
            Self::Detail {
                from_library: true,
                ..
            }
        ) || matches!(
            self.detail_key(),
            Some((DetailKind::Playlist, id)) if id == "VLLM"
        )
    }

    /// Whether this page came from the signed-in account and goes with it on
    /// sign-out: a Library playlist, or a mix of an artist the user follows.
    pub fn is_signed_in_page(&self) -> bool {
        self.is_library_playlist()
            || matches!(
                self.detail_key(),
                Some((DetailKind::Playlist, id)) if id.starts_with("RDEM")
            )
    }

    /// Whether two pages represent the same destination, ignoring any
    /// difference in fallback title on a detail page.
    pub fn same_destination(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Detail {
                    kind: k1,
                    id: id1,
                    from_library: f1,
                    ..
                },
                Self::Detail {
                    kind: k2,
                    id: id2,
                    from_library: f2,
                    ..
                },
            ) => k1 == k2 && id1 == id2 && f1 == f2,
            _ => self == other,
        }
    }
}

/// Something the user asked for while a view was drawn.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Show a page in the main view.
    Open(Page),
    /// Return to the previous page in navigation history.
    GoBack,
    /// Move forward in navigation history.
    GoForward,
    /// Reload the Home page sections.
    RefreshHome,
    /// Retry loading the currently open album, artist, or playlist page.
    RetryDetail,
    /// Fetch the next page of tracks for the currently open playlist.
    LoadMorePlaylist,
    /// Reload the signed-in user's YouTube Music library (playlists and albums).
    RefreshLibrary,
    /// Load another batch of saved playlists or albums when a Library section
    /// has remaining continuation pages.
    LoadMoreLibrary(library::LibraryTab),
    /// Switch between Playlists and Albums tabs in the signed-in Library view.
    LibraryTab(library::LibraryTab),
    /// Search for this text, starting with the open tab.
    Search(String),
    /// The search field's text changed: offer search terms completing it.
    Suggest(String),
    /// Open a tab of search results.
    SearchKind(Kind),
    /// Retry validating a saved Google sign-in after a transient failure.
    RetryAuthCheck,
    /// Re-check YouTube Music Premium entitlement for the signed-in account.
    RetryPremiumCheck,
    /// Begin Google device-code sign-in.
    StartSignIn,
    /// Stop waiting on an in-progress sign-in attempt.
    CancelSignIn,
    /// Mark the current device code as copied so the button confirms it.
    CodeCopied,
    /// Try again to get Yumu's own yt-dlp after it failed.
    RetrySetup,
    /// Start playing `tracks[start_index]` and queue the remaining tracks after it.
    PlayQueue {
        tracks: Vec<PlayTrack>,
        start_index: usize,
        /// The playlist the songs came from, so the sidebar can mark it while
        /// it plays.
        from: Option<String>,
    },
    /// Pause or resume the active track.
    TogglePause,
    /// Skip to the next track in the queue.
    NextTrack,
    /// Restart the current track (after 3 s) or go back to the previous track.
    PrevTrack,
    /// Seek the active track to `Duration`.
    Seek(Duration),
    /// Set output volume (`0.0..=1.0`); persist to disk when `commit` is true.
    SetVolume { volume: f32, commit: bool },
    /// Nudge output volume by a signed delta (e.g. `+0.05` / `-0.05`) and persist.
    AdjustVolume(f32),
    /// Toggle mute while remembering the previous non-zero volume.
    ToggleMute,
    /// Open the Queue page, or return to the previous page if already on it.
    ToggleQueue,
    /// Show or hide the lyrics panel.
    ToggleLyrics,
    /// Fetch the playing song's lyrics again after a failure.
    RetryLyrics,
    /// Shrink the window to the mini player, or back to the full window.
    ToggleMiniPlayer,
    /// Like the song (`liked`), or remove the like. Carries what the user
    /// asked for, not a flip, so it means the same whatever lands meanwhile.
    SetLike { video_id: String, liked: bool },
    /// Open the dialog for saving this song to the user's playlists.
    /// `return_focus` is the song row to focus again when it closes, when
    /// its menu was opened from the keyboard.
    OpenSaveToPlaylist {
        track: PlayTrack,
        return_focus: Option<egui::Id>,
    },
    /// Add the song in the Save to playlist dialog to a playlist, or remove
    /// it. Carries what the user asked for, not a flip.
    SetInPlaylist { playlist_id: String, add: bool },
    /// Close the Save to playlist dialog.
    CloseSaveToPlaylist,
    /// Jump directly to the queue entry with stable ID `u64`.
    JumpToQueue(u64),
    /// Play this song now, followed by songs like it.
    StartRadio(PlayTrack),
    /// Keep the playing song going and replace what is up next with songs
    /// like it.
    RadioFromCurrent,
    /// Turn on or off carrying on with a radio when the queue ends.
    ToggleAutoplay,
    /// Insert a track right after the currently playing song.
    PlayNext(PlayTrack),
    /// Append a track to the end of the playback queue.
    AddToQueue(PlayTrack),
    /// Remove the non-current queue entry with stable ID `u64`.
    RemoveFromQueue(u64),
    /// Clear all tracks scheduled after the currently playing song.
    ClearUpNext,
    /// Switch between dark and light themes.
    ToggleTheme,
    /// Close the app window (Cmd/Ctrl+W or Cmd/Ctrl+Q).
    CloseWindow,
    /// Fetch and decode a visible cover thumbnail off the UI thread.
    LoadArtwork(ArtworkKey),
    /// Upload a staged decoded cover confirmed visible during this frame.
    UploadArtwork(ArtworkKey),
    /// Revoke the saved Google sign-in.
    SignOut,
}
