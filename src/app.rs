//! The app window: owns what the interface shows, draws it each frame, and
//! applies the actions the views asked for once drawing is done.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::backend::{
    Backend, Detail, DetailKind, Event, Kind, PremiumStatus, SetupUpdate, SignOutOutcome,
};
use crate::media_keys::{Command, MediaKeys, Snapshot, State as MediaState};
use crate::player::{PlayerController, PlayerEvent};
use crate::settings::{SETTINGS_PATH, Settings};
use crate::theme::{self, Palette, ThemeMode};
use crate::ui::artwork::ArtworkCache;
use crate::ui::auth::{Auth, AuthStatus};
use crate::ui::detail::{DetailLoad, DetailTarget, DetailView};
use crate::ui::home::{HomeLoad, HomeView};
use crate::ui::library::{LibraryLoad, LibraryTab, LibraryView};
use crate::ui::lyrics::{LyricsLoad, LyricsView};
use crate::ui::player_bar::{PlayStatus, PlaybackState, Radio};
use crate::ui::search::{FocusChange, Results, Search};
use crate::ui::{self, Action, Page};

/// Whether eframe will skip drawing this frame (the window is minimized or
/// covered), the same test eframe makes before calling only `logic`.
fn is_hidden(ctx: &egui::Context) -> bool {
    ctx.input(|input| input.viewport().visible() == Some(false))
}

/// Maximum number of Back/Forward history entries kept in memory.
const MAX_HISTORY: usize = 50;

/// The full window's first size and the smallest it can be made.
const FULL_SIZE: [f32; 2] = [1100.0, 700.0];
const FULL_MIN_SIZE: [f32; 2] = [760.0, 480.0];

/// The signed-in user's Liked Music playlist.
const LIKED_MUSIC: &str = "VLLM";

/// Whether playback can run yet, while Yumu gets its own yt-dlp.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Setup {
    /// Playback can run: Yumu's own copy is in, or a system copy plays
    /// meanwhile.
    Ready,
    /// Checking for or downloading Yumu's copy, with no system copy to play.
    Waiting(Option<crate::tools::Progress>),
    /// Getting it failed, and no system copy can play.
    Failed(String),
}

/// How long a saved edit overrides what a playlist's pages say. YouTube
/// Music lists the change within seconds; after this, its pages are trusted
/// again, so a change made in another app shows.
const PLAYLIST_EDIT_LIFETIME: Duration = Duration::from_secs(120);

/// A song added to or removed from a playlist this sign-in, as its pages
/// should show it.
enum PlaylistEdit {
    /// Added: listed (at the top of Liked Music, at the end of others), when
    /// its row is known.
    Added(Option<Box<crate::backend::TrackRow>>),
    /// Removed: not listed.
    Removed,
}

/// Edits saved this sign-in for one playlist, by video id.
type PlaylistEdits = HashMap<String, (Instant, PlaylistEdit)>;

/// A playlist's id without the "VL" its page id carries, so both name it.
fn playlist_key(id: &str) -> &str {
    id.strip_prefix("VL").unwrap_or(id)
}

/// Whether the song is in the playlist as far as the app knows: what
/// YouTube Music `listed`, unless an edit saved since says otherwise (its
/// lists lag a few seconds behind).
fn known_in_playlist(
    edits: &HashMap<String, PlaylistEdits>,
    video_id: &str,
    playlist_id: &str,
    listed: bool,
) -> bool {
    match edits
        .get(playlist_key(playlist_id))
        .and_then(|edits| edits.get(video_id))
    {
        Some((at, PlaylistEdit::Added(_))) if at.elapsed() < PLAYLIST_EDIT_LIFETIME => true,
        Some((at, PlaylistEdit::Removed)) if at.elapsed() < PLAYLIST_EDIT_LIFETIME => false,
        _ => listed,
    }
}

/// Brings a playlist's loaded pages in line with edits saved this sign-in.
/// A song added to a playlist other than Liked Music shows only once its
/// last page is in, since that is where it goes.
fn apply_playlist_edits(edits: &PlaylistEdits, playlist: &mut crate::backend::PlaylistDetail) {
    let tracks = &mut playlist.tracks;
    tracks.retain(|row| !matches!(edits.get(&row.id), Some((_, PlaylistEdit::Removed))));
    let at_top = playlist.id == LIKED_MUSIC;
    for (id, (_, edit)) in edits {
        if let PlaylistEdit::Added(Some(row)) = edit
            && !tracks.iter().any(|t| &t.id == id)
        {
            if at_top {
                tracks.insert(0, (**row).clone());
            } else if playlist.next_page.is_none() {
                tracks.push((**row).clone());
            }
        }
    }
}

/// Pixels per side of the app icon build.rs renders; keep in step with its
/// `APP_ICON_SIDE`.
const APP_ICON_SIDE: u32 = 256;

/// The window and Dock icon, rendered from assets/app-icon.svg at build time.
fn app_icon() -> egui::IconData {
    egui::IconData {
        rgba: include_bytes!(concat!(env!("OUT_DIR"), "/app-icon.rgba")).to_vec(),
        width: APP_ICON_SIDE,
        height: APP_ICON_SIDE,
    }
}

/// Open the app window and run until it is closed.
pub fn run() -> eframe::Result {
    let settings = Settings::load_from(Path::new(SETTINGS_PATH));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Yumu")
            .with_app_id("yumu")
            .with_inner_size(FULL_SIZE)
            .with_min_inner_size(FULL_MIN_SIZE)
            .with_icon(app_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "Yumu",
        options,
        Box::new(move |cc| {
            let mut app = App::with_settings(
                Backend::new(cc.egui_ctx.clone()),
                PlayerController::new(cc.egui_ctx.clone(), settings.effective_volume()),
                settings,
            );
            let ctx = cc.egui_ctx.clone();
            app.media = crate::media_keys::open(cc, move || ctx.request_repaint());
            app.check_auth();
            app.load_home();
            app.prepare_playback();
            crate::fonts::install(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx, &app.palette);
            crate::fonts::install_fallback(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

pub struct App {
    page: Page,
    back: Vec<Page>,
    forward: Vec<Page>,
    theme: ThemeMode,
    palette: Palette,
    theme_dirty: bool,
    /// Whether a radio of the last song carries on when the queue ends.
    autoplay: bool,
    /// The radio request Autoplay started, cancelled if Autoplay is turned off.
    autoplay_request: Option<u64>,
    /// The queue entry whose radio the user cleared; Autoplay does not
    /// start another for it.
    radio_declined: Option<u64>,
    volume_dirty: bool,
    close_requested: bool,
    /// Whether the window is the mini player.
    mini: bool,
    /// The full window's size when it became the mini player, to go back to.
    full_size: Option<egui::Vec2>,
    /// Whether the full window was maximized or fullscreen, to go back to.
    full_maximized: bool,
    full_fullscreen: bool,
    /// Whether the window was last made the mini player, so toggling twice
    /// in a frame changes nothing.
    window_mini: bool,
    /// The mini player's size is still to be set, once the window has left
    /// maximized or fullscreen (Wayland refuses it until then), with when
    /// that was asked so it gives up waiting.
    mini_resize_pending: Option<Instant>,
    /// The window must be resized and raised or lowered to match `mini`.
    window_mode_dirty: bool,
    /// Whether playback can run yet, while Yumu gets its own yt-dlp.
    setup: Setup,
    /// A song was started while playback had to wait for yt-dlp.
    waiting_for_setup: bool,
    /// When a refused stream last made Yumu look for a newer yt-dlp.
    forced_update_at: Option<Instant>,
    /// Covers the sidebar drew this frame that are waiting to upload.
    sidebar_uploads: Vec<crate::backend::ArtworkKey>,
    primary_was_down: bool,
    pending_input: Vec<egui::Event>,
    pending_post_search_actions: Vec<Action>,
    home: HomeView,
    library: LibraryView,
    search: Search,
    detail: DetailView,
    artwork: ArtworkCache,
    auth: Auth,
    playback: PlaybackState,
    backend: Backend,
    player: PlayerController,
    /// Numbers each "Start radio", so a late answer is known.
    radio_request: u64,
    /// The lyrics panel and the words it holds.
    lyrics: LyricsView,
    /// Which songs the signed-in user likes.
    likes: ui::likes::Likes,
    /// The open Save to playlist dialog.
    save_to: Option<ui::save_to::SaveTo>,
    /// Edits to playlists from that dialog, kept apart from it so closing
    /// and reopening it never loses or doubles one.
    save_edits: ui::save_to::PlaylistEdits,
    /// The request for the dialog's playlist list.
    save_request: u64,
    /// The song row to give the keyboard focus back to after the dialog.
    focus_after_dialog: Option<egui::Id>,
    /// A song whose save failed while another song's dialog was open; its
    /// dialog opens when that one closes, to say so.
    failed_save: Vec<crate::backend::PlayTrack>,
    /// The queue entry the likes last looked at, to notice it changing.
    like_seen: Option<u64>,
    /// Likes saved this sign-in, applied to Liked Music pages that arrive
    /// later, since YouTube Music lists the change only seconds after.
    playlist_edits: HashMap<String, PlaylistEdits>,
    /// The rows of songs being liked, kept from the moment of the click in
    /// case the queue changes before the save lands.
    like_rows: HashMap<String, crate::backend::TrackRow>,
    /// The media keys and the system's Now Playing panel.
    media: MediaKeys,
    /// What the views asked for this frame, applied after drawing.
    actions: Vec<Action>,
}

impl App {
    #[cfg(test)]
    fn new(backend: Backend) -> Self {
        let settings = Settings::default();
        Self::with_settings(
            backend,
            PlayerController::noop(settings.effective_volume()),
            settings,
        )
    }

    fn current_settings(&self) -> Settings {
        Settings {
            theme: self.theme,
            volume: if self.playback.muted {
                self.playback.unmuted_volume
            } else {
                self.playback.volume
            },
            muted: self.playback.muted,
            autoplay: self.autoplay,
        }
    }

    fn with_settings(backend: Backend, player: PlayerController, settings: Settings) -> Self {
        let theme = settings.theme;
        Self {
            page: Page::default(),
            back: Vec::new(),
            forward: Vec::new(),
            theme,
            palette: theme.palette(),
            theme_dirty: false,
            autoplay: settings.autoplay,
            autoplay_request: None,
            radio_declined: None,
            volume_dirty: false,
            close_requested: false,
            mini: false,
            full_size: None,
            full_maximized: false,
            full_fullscreen: false,
            window_mini: false,
            mini_resize_pending: None,
            window_mode_dirty: false,
            setup: Setup::Ready,
            waiting_for_setup: false,
            forced_update_at: None,
            sidebar_uploads: Vec::new(),
            primary_was_down: false,
            pending_input: Vec::new(),
            pending_post_search_actions: Vec::new(),
            home: HomeView::default(),
            library: LibraryView::default(),
            search: Search::default(),
            detail: DetailView::default(),
            artwork: ArtworkCache::default(),
            auth: Auth::default(),
            playback: PlaybackState::from_settings(settings.volume, settings.muted),
            backend,
            player,
            radio_request: 0,
            lyrics: LyricsView::default(),
            likes: ui::likes::Likes::default(),
            save_to: None,
            save_edits: ui::save_to::PlaylistEdits::default(),
            save_request: 0,
            focus_after_dialog: None,
            failed_save: Vec::new(),
            like_seen: None,
            playlist_edits: HashMap::new(),
            like_rows: HashMap::new(),
            media: MediaKeys::none(),
            actions: Vec::new(),
        }
    }

    fn check_auth(&mut self) {
        self.auth.attempt += 1;
        self.auth.status = AuthStatus::Checking;
        self.backend.check_auth(self.auth.attempt);
    }

    fn check_premium(&mut self) {
        self.auth.premium_request += 1;
        self.backend
            .check_premium(self.auth.attempt, self.auth.premium_request);
    }

    fn load_library(&mut self) {
        self.library.request += 1;
        self.library.more_request += 1;
        self.library.loading_more = None;
        self.library.more_playlists_error = None;
        self.library.more_albums_error = None;
        self.library.state = LibraryLoad::Loading;
        self.backend
            .load_library(self.auth.attempt, self.library.request);
    }

    fn clear_signed_in_session_data(&mut self) {
        self.artwork.clear();
        self.playback.queue.clear();
        self.playback.index = None;
        self.playback.from = None;
        self.library.request += 1;
        self.library.more_request += 1;
        self.library.loading_more = None;
        self.library.more_playlists_error = None;
        self.library.more_albums_error = None;
        self.library.state = LibraryLoad::Idle;
        self.detail.clear_cache();
        self.detail.retry_after_sign_out = false;
        self.detail.retry_more_after_sign_out = false;
        self.detail.seen_tv_continuations.clear();
        self.detail.pending_tv_continuation = None;
        self.back.retain(|p| !p.is_signed_in_page());
        self.forward.retain(|p| !p.is_signed_in_page());
        if self.page.is_signed_in_page() {
            self.page = Page::Home;
            self.detail.request += 1;
            self.detail.more_request += 1;
            self.detail.loading_more = false;
            self.detail.more_error = None;
            self.detail.current = None;
        }
    }

    fn require_premium(&mut self) -> bool {
        if self.auth.has_premium() {
            return true;
        }
        let (msg, prompt) = match &self.auth.status {
            AuthStatus::Checking
            | AuthStatus::SignedIn {
                premium: PremiumStatus::Checking,
                ..
            } => ("Checking your YouTube Music Premium status…", false),
            AuthStatus::SignedIn {
                premium: PremiumStatus::Free,
                ..
            } => ("Playback in Yumu requires YouTube Music Premium.", true),
            AuthStatus::SignedIn {
                premium: PremiumStatus::Failed(_),
                ..
            } => (
                "Confirm your YouTube Music Premium status in Library before playing.",
                true,
            ),
            _ => (
                "Sign in with a YouTube Music Premium account to play songs.",
                true,
            ),
        };
        self.playback.error = Some(msg.to_string());
        self.playback.needs_sign_in_prompt = prompt;
        false
    }

    fn sync_player_next(&self) {
        let next_id = self
            .playback
            .index
            .and_then(|i| self.playback.queue.get(i + 1))
            .map(|item| item.track.id.clone());
        self.player.set_next(self.playback.generation, next_id);
    }

    fn start_queue_index(&mut self, index: usize) {
        let Some(item) = self.playback.queue.get(index) else {
            return;
        };
        let video_id = item.track.id.clone();
        let next_id = self
            .playback
            .queue
            .get(index + 1)
            .map(|next| next.track.id.clone());
        self.playback.generation += 1;
        self.playback.pending_seek = None;
        self.playback.pending_resume = None;
        self.playback.index = Some(index);
        self.playback.status = PlayStatus::Loading { paused: false };
        self.playback.position = Duration::ZERO;
        self.playback.error = None;
        self.playback.needs_sign_in_prompt = false;
        match &self.setup {
            Setup::Ready => self
                .player
                .play(self.playback.generation, video_id, next_id),
            // Shown as the playing song at once; it starts when yt-dlp is in.
            Setup::Waiting(_) => self.waiting_for_setup = true,
            Setup::Failed(why) => {
                self.playback.status = PlayStatus::Stopped;
                self.playback.error = Some(format!("Playback is not set up: {why}"));
                self.waiting_for_setup = true;
            }
        }
    }

    /// Looks for a newer yt-dlp when YouTube refused a stream, at most once
    /// an hour.
    fn update_yt_dlp_if_refused(&mut self, error: &str) {
        if !error.contains(crate::player::REFUSED) {
            return;
        }
        let recent = self
            .forced_update_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60 * 60));
        if !recent {
            self.forced_update_at = Some(Instant::now());
            self.backend.update_yt_dlp_now();
        }
    }

    /// Makes sure Yumu's own yt-dlp is there, getting it when it is missing.
    fn prepare_playback(&mut self) {
        self.setup = Setup::Waiting(None);
        self.sync_setup_notice();
        self.backend.prepare_playback();
    }

    fn handle_setup(&mut self, update: SetupUpdate) {
        self.setup = match update {
            SetupUpdate::Ready | SetupUpdate::Missing { system: true } => Setup::Ready,
            SetupUpdate::Missing { system: false } => Setup::Waiting(None),
            // A system yt-dlp plays meanwhile: the download stays quiet.
            SetupUpdate::Downloading(_) if self.setup == Setup::Ready => Setup::Ready,
            SetupUpdate::Downloading(progress) => Setup::Waiting(Some(progress)),
            SetupUpdate::Failed { system: true, .. } => Setup::Ready,
            SetupUpdate::Failed { why, system: false } => Setup::Failed(why),
        };
        self.sync_setup_notice();
        match &self.setup {
            Setup::Ready => {
                // A song waiting on setup, or stopped by a setup that failed
                // and was tried again, starts now.
                if std::mem::take(&mut self.waiting_for_setup)
                    && let Some(index) = self.playback.index
                    && let PlayStatus::Loading { paused: _ } | PlayStatus::Stopped =
                        self.playback.status
                {
                    let paused = self.playback.status == PlayStatus::Loading { paused: true };
                    self.start_queue_index(index);
                    if paused {
                        self.playback.status = PlayStatus::Loading { paused: true };
                        self.player.pause(self.playback.generation);
                    }
                }
            }
            Setup::Failed(why) => {
                // Still waiting: trying again and succeeding plays it.
                if self.waiting_for_setup
                    && matches!(self.playback.status, PlayStatus::Loading { .. })
                {
                    self.playback.status = PlayStatus::Stopped;
                    self.playback.error = Some(format!("Playback is not set up: {why}"));
                }
            }
            Setup::Waiting(_) => {}
        }
    }

    fn sync_setup_notice(&mut self) {
        self.playback.setup_failed = matches!(self.setup, Setup::Failed(_));
        self.playback.setup_notice = match &self.setup {
            Setup::Ready => None,
            Setup::Waiting(None) => Some("Setting up playback…".into()),
            Setup::Waiting(Some(p)) if p.total.is_some_and(|total| p.done >= total) => {
                Some("Getting playback ready…".into())
            }
            Setup::Waiting(Some(p)) => Some(match p.total {
                Some(total) => format!(
                    "Setting up playback… {} of {} MB",
                    p.done / 1_000_000,
                    total.div_ceil(1_000_000)
                ),
                None => format!("Setting up playback… {} MB", p.done / 1_000_000),
            }),
            Setup::Failed(why) => Some(format!("Could not set up playback: {why}")),
        };
    }

    fn stop_playback(&mut self) {
        // Stopped on purpose: a later setup must not start it.
        self.waiting_for_setup = false;
        self.playback.generation += 1;
        self.playback.pending_seek = None;
        self.playback.pending_resume = None;
        self.playback.status = PlayStatus::Stopped;
        self.playback.position = Duration::ZERO;
        // A radio still loading would start playing again when it lands.
        self.playback.radio = Radio::None;
        self.player.stop(self.playback.generation);
    }

    fn handle_player_event(&mut self, event: PlayerEvent) {
        match event {
            PlayerEvent::Started {
                generation,
                duration,
            } if generation == self.playback.generation => {
                if let Some(dur) = duration
                    && let Some(item) = self
                        .playback
                        .index
                        .and_then(|i| self.playback.queue.get_mut(i))
                    && item.track.duration_secs.is_none()
                {
                    item.track.duration_secs = Some(dur.as_secs().min(u64::from(u32::MAX)) as u32);
                }
                self.playback.status = match self.playback.status {
                    PlayStatus::Loading { paused: true } => PlayStatus::Paused,
                    PlayStatus::Loading { paused: false } | PlayStatus::Playing => {
                        PlayStatus::Playing
                    }
                    PlayStatus::Paused => PlayStatus::Paused,
                    PlayStatus::Stopped => PlayStatus::Stopped,
                };
            }
            PlayerEvent::Resumed {
                generation,
                resume_id,
                result,
            } if generation == self.playback.generation => {
                if self.playback.pending_resume == Some(resume_id) {
                    self.playback.pending_resume = None;
                    match result {
                        Ok(()) => {
                            self.playback.error = None;
                            self.playback.needs_sign_in_prompt = false;
                            self.playback.status = PlayStatus::Playing;
                        }
                        Err(error) => {
                            self.playback.error = Some(error);
                            self.playback.needs_sign_in_prompt = false;
                            if self.playback.status == PlayStatus::Playing {
                                self.playback.status = PlayStatus::Paused;
                            }
                        }
                    }
                }
            }
            PlayerEvent::Position {
                generation,
                position,
            } if generation == self.playback.generation => {
                if self.playback.pending_seek.is_none()
                    && matches!(
                        self.playback.status,
                        PlayStatus::Playing | PlayStatus::Paused
                    )
                {
                    self.playback.position = position;
                }
            }
            PlayerEvent::Seeked {
                generation,
                seek_id,
                result,
                paused,
            } if generation == self.playback.generation => {
                if self.playback.pending_seek == Some(seek_id) {
                    self.playback.pending_seek = None;
                    match result {
                        Ok(position) => {
                            self.playback.position = position;
                            self.playback.error = None;
                        }
                        Err(error) => {
                            self.playback.error = Some(error);
                            self.playback.needs_sign_in_prompt = false;
                        }
                    }
                    if paused
                        && self.playback.status == PlayStatus::Playing
                        && self.playback.pending_resume.is_none()
                    {
                        self.playback.status = PlayStatus::Paused;
                    }
                }
            }
            PlayerEvent::Failed { generation, error } if generation == self.playback.generation => {
                self.update_yt_dlp_if_refused(&error);
                self.playback.pending_seek = None;
                self.playback.pending_resume = None;
                self.playback.error = Some(error);
                self.playback.needs_sign_in_prompt = false;
                if matches!(self.playback.status, PlayStatus::Loading { .. }) {
                    self.playback.status = PlayStatus::Stopped;
                }
            }
            PlayerEvent::TrackEnded { generation, error }
                if generation == self.playback.generation =>
            {
                self.playback.pending_seek = None;
                self.playback.pending_resume = None;
                if let Some(why) = error {
                    self.update_yt_dlp_if_refused(&why);
                    self.playback.error = Some(format!("Stopped early: {why}"));
                    self.playback.needs_sign_in_prompt = false;
                    self.playback.status = PlayStatus::Stopped;
                } else if let Some(i) = self.playback.index
                    && i + 1 < self.playback.queue.len()
                    && self.auth.has_premium()
                {
                    self.start_queue_index(i + 1);
                } else {
                    self.playback.status = PlayStatus::Stopped;
                    self.playback.position = Duration::ZERO;
                    // The song played to its end, so an earlier error (a
                    // failed seek, say) no longer applies, and cannot keep a
                    // radio arriving later from playing on.
                    self.playback.error = None;
                    // The queue ran out: carry on with songs like the last
                    // one. The radio plays its first song when it arrives.
                    // A radio already loading for this song will do; one for
                    // an earlier song, or one that failed, is replaced.
                    if let Some(i) = self.playback.index
                        && i + 1 == self.playback.queue.len()
                        && self.autoplay
                        && self.auth.has_premium()
                        && !self.playback.queue[i].track.id.is_empty()
                        && self.radio_declined != Some(self.playback.queue[i].uid)
                        && !matches!(
                            self.playback.radio,
                            Radio::Loading { seed, .. } if seed == self.playback.queue[i].uid
                        )
                    {
                        self.radio_from(i);
                        self.autoplay_request = Some(self.radio_request);
                    }
                }
            }
            _ => {}
        }
    }

    /// Fetch songs like the queue entry at `index`, to follow it.
    fn radio_from(&mut self, index: usize) {
        let seed = &self.playback.queue[index];
        let (video_id, seed) = (seed.track.id.clone(), seed.uid);
        self.radio_request += 1;
        self.playback.radio = Radio::Loading {
            request: self.radio_request,
            seed,
        };
        self.backend.load_radio(video_id, self.radio_request);
    }

    fn load_home(&mut self) {
        self.home.request += 1;
        self.home.state = HomeLoad::Loading;
        self.backend.load_home(self.home.request);
    }

    fn search_is_focused(&self, ctx: &egui::Context) -> bool {
        self.page == Page::Search
            && match self.search.focus {
                FocusChange::Focus => true,
                FocusChange::Blur | FocusChange::FocusThenBlur => false,
                FocusChange::Keep => ctx.text_edit_focused(),
            }
    }

    fn blur_search(&mut self) {
        self.search.focus = match self.search.focus {
            FocusChange::Focus | FocusChange::FocusThenBlur => FocusChange::FocusThenBlur,
            FocusChange::Keep | FocusChange::Blur => FocusChange::Blur,
        };
    }

    fn navigate_to(&mut self, next: Page) {
        if self.page.same_destination(&next) {
            if next == Page::Search {
                self.search.focus = FocusChange::Focus;
            }
            return;
        }
        let previous = std::mem::replace(&mut self.page, next);
        if self.back.len() >= MAX_HISTORY {
            self.back.remove(0);
        }
        self.back.push(previous);
        self.forward.clear();
        if self.page == Page::Search {
            self.search.focus = FocusChange::Focus;
        } else {
            self.blur_search();
        }
        self.sync_detail(false);
    }

    /// Synchronize the detail view with `self.page`: hit the cache if present,
    /// otherwise enter `Loading` immediately and ask the backend to fetch it.
    fn sync_detail(&mut self, force_refresh: bool) {
        self.detail.request += 1;
        self.detail.more_request += 1;
        self.detail.loading_more = false;
        self.detail.more_error = None;
        self.detail.retry_after_sign_out = false;
        self.detail.retry_more_after_sign_out = false;
        self.detail.seen_tv_continuations.clear();
        self.detail.pending_tv_continuation = None;
        let Some((kind, id)) = self.page.detail_key() else {
            self.detail.current = None;
            return;
        };
        let id = id.to_string();
        let library_only = self.page.is_library_playlist();
        if !force_refresh
            && let Some((cached, seen)) = self.detail.get_cached(kind, &id, library_only)
        {
            self.detail.seen_tv_continuations = seen;
            self.detail.current = Some(DetailLoad::Loaded(cached));
            return;
        }
        self.detail.current = Some(DetailLoad::Loading);
        let auth_attempt = self.auth.is_signed_in().then_some(self.auth.attempt);
        self.backend
            .load_detail(self.detail.request, auth_attempt, kind, id, library_only);
    }

    fn apply(&mut self, action: Action) {
        // Going somewhere in the app needs the full window to show it.
        if self.mini
            && matches!(
                action,
                Action::Open(_)
                    | Action::GoBack
                    | Action::GoForward
                    | Action::ToggleQueue
                    | Action::ToggleLyrics
            )
        {
            self.mini = false;
            self.window_mode_dirty = true;
        }
        match action {
            Action::ToggleMiniPlayer => {
                self.mini = !self.mini;
                self.window_mode_dirty = true;
            }
            Action::Open(page) => self.navigate_to(page),
            Action::GoBack => {
                if let Some(prev) = self.back.pop() {
                    let current = std::mem::replace(&mut self.page, prev);
                    if self.forward.len() >= MAX_HISTORY {
                        self.forward.remove(0);
                    }
                    self.forward.push(current);
                    self.blur_search();
                    self.sync_detail(false);
                }
            }
            Action::GoForward => {
                if let Some(next) = self.forward.pop() {
                    let current = std::mem::replace(&mut self.page, next);
                    if self.back.len() >= MAX_HISTORY {
                        self.back.remove(0);
                    }
                    self.back.push(current);
                    self.blur_search();
                    self.sync_detail(false);
                }
            }
            Action::RefreshHome => {
                if !matches!(self.home.state, HomeLoad::Loading) {
                    self.artwork.clear_failed();
                    self.load_home();
                    // The signed-in part is asked for again too.
                    self.home.for_you_attempt = None;
                    self.sync_for_you();
                }
            }
            Action::RetryDetail => {
                if self.page.detail_key().is_some() {
                    self.artwork.clear_failed();
                    self.sync_detail(true);
                }
            }
            Action::LoadMorePlaylist => {
                if self.detail.loading_more {
                    return;
                }
                let Some((DetailKind::Playlist, page_id)) = self.page.detail_key() else {
                    return;
                };
                let next = match &self.detail.current {
                    Some(DetailLoad::Loaded(Detail::Playlist(p))) => p.next_page.clone(),
                    _ => None,
                };
                if let Some(next) = next {
                    if let crate::backend::PlaylistContinuation::TvBrowse { token } = &next
                        && self.detail.seen_tv_continuations.contains(token)
                    {
                        self.detail.more_error =
                            Some("Could not load more songs right now. Try again.".to_string());
                        return;
                    }
                    self.detail.more_request += 1;
                    self.detail.loading_more = true;
                    self.detail.more_error = None;
                    self.detail.retry_more_after_sign_out = false;
                    self.detail.pending_tv_continuation = match &next {
                        crate::backend::PlaylistContinuation::TvBrowse { token } => {
                            Some(token.clone())
                        }
                        crate::backend::PlaylistContinuation::RustyPipe { .. } => None,
                    };
                    let auth_attempt = self.auth.is_signed_in().then_some(self.auth.attempt);
                    self.backend.load_playlist_more(
                        self.detail.more_request,
                        auth_attempt,
                        page_id.to_string(),
                        next,
                    );
                }
            }
            Action::RefreshLibrary => {
                if self.auth.is_signed_in() && !matches!(self.library.state, LibraryLoad::Loading) {
                    self.artwork.clear_failed();
                    self.load_library();
                }
            }
            Action::LoadMoreLibrary(tab) => {
                if !self.auth.is_signed_in() || self.library.loading_more.is_some() {
                    return;
                }
                let LibraryLoad::Loaded(data) = &self.library.state else {
                    return;
                };
                let section = match tab {
                    LibraryTab::Playlists => data.playlists.as_ref().ok(),
                    LibraryTab::Albums => data.albums.as_ref().ok(),
                };
                let Some(section) = section else {
                    return;
                };
                let Some(token) = section.next_token.clone() else {
                    return;
                };
                let seen_tokens = section.seen_tokens.clone();
                self.library.more_request += 1;
                self.library.loading_more = Some(tab);
                self.library.set_more_error(tab, None);
                self.backend.load_library_more(
                    self.auth.attempt,
                    self.library.more_request,
                    tab == LibraryTab::Playlists,
                    token,
                    seen_tokens,
                );
            }
            Action::LibraryTab(tab) => {
                self.library.tab = tab;
            }
            Action::Suggest(query) => {
                // The terms shown stay until newer ones arrive, so the list
                // does not flicker on every key.
                self.search.suggestions.request += 1;
                if query.is_empty() {
                    self.search.suggestions.clear();
                }
                let request = self.search.suggestions.request;
                self.backend.suggest(query, request);
            }
            Action::Search(query) => {
                // A suggestion still on its way would cover the results.
                self.search.suggestions.clear();
                self.backend
                    .suggest(String::new(), self.search.suggestions.request);
                self.artwork.clear_failed();
                self.search.query = query;
                self.search.id += 1;
                self.search.results.clear();
                self.fetch(self.search.kind);
            }
            Action::SearchKind(kind) => {
                self.search.kind = kind;
                if !self.search.results.contains_key(&kind) {
                    self.fetch(kind);
                }
            }
            Action::RetryAuthCheck => {
                if matches!(self.auth.status, AuthStatus::CheckFailed(_)) {
                    self.check_auth();
                }
            }
            Action::RetryPremiumCheck => {
                if let AuthStatus::SignedIn { premium, .. } = &mut self.auth.status
                    && matches!(premium, PremiumStatus::Free | PremiumStatus::Failed(_))
                {
                    *premium = PremiumStatus::Checking;
                    self.check_premium();
                }
            }
            Action::StartSignIn => {
                if matches!(
                    self.auth.status,
                    AuthStatus::Checking | AuthStatus::Saving | AuthStatus::SigningOut { .. }
                ) {
                    return;
                }
                self.navigate_to(Page::Library);
                self.auth.attempt += 1;
                self.auth.status = AuthStatus::RequestingCode;
                self.backend.start_sign_in(self.auth.attempt);
            }
            Action::CancelSignIn => {
                if !self.auth.is_signing_in() {
                    return;
                }
                let cancelled = self.auth.attempt;
                self.auth.attempt += 1;
                self.auth.status = AuthStatus::SignedOut;
                self.backend.cancel_sign_in(cancelled, self.auth.attempt);
            }
            Action::CodeCopied => {
                if let AuthStatus::WaitingForCode { copied, .. } = &mut self.auth.status {
                    *copied = true;
                }
            }
            Action::RetrySetup => {
                // The song a failed setup stopped waits again, and the old
                // reason gives way to the new attempt's progress.
                if self.waiting_for_setup
                    && self.playback.index.is_some()
                    && self.playback.status == PlayStatus::Stopped
                {
                    self.playback.status = PlayStatus::Loading { paused: false };
                    self.playback.error = None;
                }
                self.prepare_playback();
            }
            Action::PlayQueue {
                tracks,
                start_index,
                from,
            } => {
                if !self.require_premium() {
                    return;
                }
                if start_index < tracks.len() {
                    self.playback.replace_queue(tracks, from);
                    self.start_queue_index(start_index);
                }
            }
            Action::TogglePause => match self.playback.status {
                PlayStatus::Playing => {
                    self.playback.pending_resume = None;
                    self.playback.status = PlayStatus::Paused;
                    self.player.pause(self.playback.generation);
                }
                PlayStatus::Paused => {
                    self.playback.resume_seq += 1;
                    let resume_id = self.playback.resume_seq;
                    self.playback.pending_resume = Some(resume_id);
                    self.playback.status = PlayStatus::Playing;
                    self.player.resume(self.playback.generation, resume_id);
                }
                PlayStatus::Loading { paused: false } => {
                    self.playback.pending_resume = None;
                    self.playback.status = PlayStatus::Loading { paused: true };
                    self.player.pause(self.playback.generation);
                }
                PlayStatus::Loading { paused: true } => {
                    self.playback.resume_seq += 1;
                    let resume_id = self.playback.resume_seq;
                    self.playback.pending_resume = Some(resume_id);
                    self.playback.status = PlayStatus::Loading { paused: false };
                    self.player.resume(self.playback.generation, resume_id);
                }
                PlayStatus::Stopped => {
                    if let Some(i) = self.playback.index
                        && self.auth.has_premium()
                    {
                        self.start_queue_index(i);
                    }
                }
            },
            Action::NextTrack => {
                if let Some(i) = self.playback.index
                    && i + 1 < self.playback.queue.len()
                    && self.auth.has_premium()
                {
                    self.start_queue_index(i + 1);
                }
            }
            Action::PrevTrack => {
                if let Some(i) = self.playback.index
                    && self.auth.has_premium()
                {
                    if self.playback.position >= Duration::from_secs(3) || i == 0 {
                        if matches!(
                            self.playback.status,
                            PlayStatus::Playing | PlayStatus::Paused
                        ) {
                            self.playback.seek_seq += 1;
                            let seek_id = self.playback.seek_seq;
                            self.playback.pending_seek = Some(seek_id);
                            self.playback.position = Duration::ZERO;
                            self.player
                                .seek(self.playback.generation, seek_id, Duration::ZERO);
                        } else {
                            self.start_queue_index(i);
                        }
                    } else {
                        self.start_queue_index(i - 1);
                    }
                }
            }
            Action::Seek(to) => {
                if self.auth.has_premium()
                    && matches!(
                        self.playback.status,
                        PlayStatus::Playing | PlayStatus::Paused
                    )
                    && let Some(track) = self.playback.current()
                {
                    let clamped = track
                        .duration_secs
                        .map_or(to, |total| to.min(Duration::from_secs(u64::from(total))));
                    self.playback.seek_seq += 1;
                    let seek_id = self.playback.seek_seq;
                    self.playback.pending_seek = Some(seek_id);
                    self.playback.position = clamped;
                    self.player.seek(self.playback.generation, seek_id, clamped);
                }
            }
            Action::SetVolume { volume, commit } => {
                let vol = volume.clamp(0.0, 1.0);
                let changed = (vol - self.playback.volume).abs() >= 1e-4;
                if changed {
                    self.playback.volume = vol;
                    if vol > 0.0 {
                        self.playback.muted = false;
                        self.playback.unmuted_volume = vol;
                    } else {
                        self.playback.muted = true;
                    }
                    self.player.set_volume(vol);
                    self.volume_dirty = true;
                }
                if commit && self.volume_dirty {
                    self.volume_dirty = false;
                    self.backend.save_settings(self.current_settings());
                }
            }
            Action::AdjustVolume(delta) => {
                let next = (((self.playback.volume + delta).clamp(0.0, 1.0)) * 20.0).round() / 20.0;
                self.apply(Action::SetVolume {
                    volume: next,
                    commit: true,
                });
            }
            Action::ToggleMute => {
                if self.playback.muted || self.playback.volume == 0.0 {
                    let restored = if self.playback.unmuted_volume > 0.0 {
                        self.playback.unmuted_volume
                    } else {
                        1.0
                    };
                    self.playback.muted = false;
                    self.playback.volume = restored;
                } else {
                    self.playback.unmuted_volume = self.playback.volume;
                    self.playback.muted = true;
                    self.playback.volume = 0.0;
                }
                self.player.set_volume(self.playback.volume);
                self.volume_dirty = false;
                self.backend.save_settings(self.current_settings());
            }
            Action::ToggleLyrics => {
                self.lyrics.open = !self.lyrics.open;
                self.sync_lyrics();
            }
            Action::OpenSaveToPlaylist {
                track,
                return_focus,
            } => {
                if !self.auth.is_signed_in() || track.id.is_empty() {
                    return;
                }
                self.open_save_to(track, return_focus);
            }
            Action::SetInPlaylist { playlist_id, add } => {
                let Some(save) = &self.save_to else {
                    return;
                };
                if save.attempt != self.auth.attempt || !self.auth.is_signed_in() {
                    self.save_to = None;
                    return;
                }
                let listed = save.listed(&playlist_id).unwrap_or(false);
                let known = self.known_in_playlist(&save.track.id, &playlist_id, listed);
                let known = self.save_edits.shown(&save.track.id, &playlist_id, known);
                if let Some((video_id, playlist_id, add, request)) =
                    self.save_edits
                        .set(&save.track, &playlist_id, add, known, self.auth.attempt)
                {
                    self.backend.save_to_playlist(
                        self.auth.attempt,
                        video_id,
                        playlist_id,
                        add,
                        request,
                    );
                }
            }
            Action::CloseSaveToPlaylist => {
                if let Some(save) = self.save_to.take() {
                    let next = (!self.failed_save.is_empty() && self.auth.is_signed_in())
                        .then(|| self.failed_save.remove(0));
                    match next {
                        Some(track) => self.open_save_to(track, save.return_focus),
                        None => self.focus_after_dialog = save.return_focus,
                    }
                }
            }
            Action::SetLike { video_id, liked } => {
                self.sync_like();
                if !self.auth.is_signed_in() {
                    return;
                }
                if liked
                    && let Some(track) = self
                        .playback
                        .queue
                        .iter()
                        .find(|item| item.track.id == video_id)
                {
                    self.like_rows.insert(
                        video_id.clone(),
                        crate::backend::TrackRow::from_play_track(&track.track),
                    );
                }
                if let Some((id, liked, request)) = self.likes.set(&video_id, liked) {
                    self.backend
                        .save_like(self.auth.attempt, id, liked, request);
                }
            }
            Action::RetryLyrics => {
                self.lyrics.retry();
                self.sync_lyrics();
            }
            Action::ToggleQueue => {
                if self.page == Page::Queue {
                    if !self.back.is_empty() {
                        self.apply(Action::GoBack);
                    } else {
                        self.navigate_to(Page::Home);
                    }
                } else {
                    self.navigate_to(Page::Queue);
                }
            }
            Action::JumpToQueue(uid) => {
                if !self.require_premium() {
                    return;
                }
                if let Some(index) = self.playback.index_of_uid(uid) {
                    self.start_queue_index(index);
                }
            }
            Action::StartRadio(track) => {
                if track.id.is_empty() || !self.require_premium() {
                    return;
                }
                // The song plays at once; the songs like it follow when they
                // arrive.
                let video_id = track.id.clone();
                self.playback.replace_queue(vec![track], None);
                self.start_queue_index(0);
                self.radio_request += 1;
                self.playback.radio = Radio::Loading {
                    request: self.radio_request,
                    seed: self.playback.queue[0].uid,
                };
                self.backend.load_radio(video_id, self.radio_request);
            }
            Action::RadioFromCurrent => {
                let Some(cur) = self
                    .playback
                    .index
                    .filter(|&i| i < self.playback.queue.len())
                else {
                    return;
                };
                if self.playback.queue[cur].track.id.is_empty() || !self.require_premium() {
                    return;
                }
                // What was up next goes at once; the radio's songs replace it.
                self.playback.queue.truncate(cur + 1);
                self.sync_player_next();
                self.radio_from(cur);
            }
            Action::ToggleAutoplay => {
                self.autoplay = !self.autoplay;
                if !self.autoplay
                    && let Radio::Loading { request, .. } = self.playback.radio
                    && self.autoplay_request == Some(request)
                {
                    self.playback.radio = Radio::None;
                }
                self.volume_dirty = false;
                self.backend.save_settings(self.current_settings());
            }
            Action::PlayNext(track) => {
                if track.id.is_empty() || !self.require_premium() {
                    return;
                }
                let item = self.playback.alloc_item(track);
                if let Some(cur) = self.playback.index
                    && cur < self.playback.queue.len()
                {
                    let insert_at = cur + 1;
                    self.playback.queue.insert(insert_at, item);
                    if self.playback.status == PlayStatus::Stopped {
                        // Queue had finished/stopped: start playing the newly
                        // queued song right away instead of stranding it.
                        self.start_queue_index(insert_at);
                    } else {
                        self.sync_player_next();
                    }
                } else {
                    self.playback.queue = vec![item];
                    self.start_queue_index(0);
                }
            }
            Action::AddToQueue(track) => {
                if track.id.is_empty() || !self.require_premium() {
                    return;
                }
                let item = self.playback.alloc_item(track);
                if let Some(cur) = self.playback.index
                    && cur < self.playback.queue.len()
                {
                    let new_idx = self.playback.queue.len();
                    self.playback.queue.push(item);
                    if self.playback.status == PlayStatus::Stopped && cur + 1 == new_idx {
                        self.start_queue_index(new_idx);
                    } else {
                        self.sync_player_next();
                    }
                } else {
                    self.playback.queue = vec![item];
                    self.start_queue_index(0);
                }
            }
            Action::RemoveFromQueue(uid) => {
                let Some(remove_idx) = self.playback.index_of_uid(uid) else {
                    return;
                };
                if self.playback.index == Some(remove_idx) {
                    return;
                }
                self.playback.queue.remove(remove_idx);
                if let Some(cur) = &mut self.playback.index
                    && remove_idx < *cur
                {
                    *cur -= 1;
                }
                self.sync_player_next();
            }
            Action::ClearUpNext => {
                // Clearing what is up next also stops a radio still filling
                // it, and Autoplay does not bring one back for that song.
                if let Radio::Loading { seed, .. } = self.playback.radio {
                    self.radio_declined = Some(seed);
                }
                self.playback.radio = Radio::None;
                if let Some(cur) = self.playback.index
                    && cur + 1 < self.playback.queue.len()
                {
                    self.playback.queue.truncate(cur + 1);
                    self.sync_player_next();
                }
            }
            Action::ToggleTheme => {
                self.theme = self.theme.toggle();
                self.palette = self.theme.palette();
                self.theme_dirty = true;
                self.volume_dirty = false;
                self.backend.save_settings(self.current_settings());
            }
            Action::CloseWindow => {
                if self.volume_dirty {
                    self.volume_dirty = false;
                    self.backend.save_settings(self.current_settings());
                }
                self.close_requested = true;
            }
            Action::LoadArtwork(key) => {
                if self.artwork.should_request(&key)
                    && self
                        .backend
                        .load_artwork(self.artwork.generation(), key.clone())
                {
                    self.artwork.mark_in_flight(key);
                }
            }
            Action::UploadArtwork(_) => {}
            Action::SignOut => {
                let AuthStatus::SignedIn { premium, .. } = &self.auth.status else {
                    return;
                };
                let previous_premium = premium.clone();
                self.stop_playback();
                // A radio still loading is dropped too, so its late answer
                // cannot start playback if the sign-out fails.
                self.playback.radio = Radio::None;
                self.auth.attempt += 1;
                self.auth.status = AuthStatus::SigningOut { previous_premium };
                self.backend.sign_out(self.auth.attempt);
            }
        }
    }

    /// Show the tab as loading at once, and ask the backend to fill it.
    fn fetch(&mut self, kind: Kind) {
        self.search.results.insert(kind, Results::Loading);
        let query = self.search.query.clone();
        self.backend.search(self.search.id, query, kind);
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Setup(update) => self.handle_setup(update),
            Event::Suggested { request, terms } => {
                let suggestions = &mut self.search.suggestions;
                if request == suggestions.request {
                    suggestions.incoming = Some(terms);
                }
            }
            Event::Searched {
                search,
                kind,
                result,
            } => {
                // An answer to an older search, or for a tab already filled,
                // is dropped rather than replacing what is shown.
                let waiting = self.search.results.get(&kind) == Some(&Results::Loading);
                if search == self.search.id && waiting {
                    let results = match result {
                        Ok(rows) => Results::Loaded(rows),
                        Err(why) => Results::Failed(why),
                    };
                    self.search.results.insert(kind, results);
                }
            }
            Event::RadioLoaded { request, result } => {
                let Radio::Loading {
                    request: waiting,
                    seed,
                } = self.playback.radio
                else {
                    return;
                };
                if request != waiting {
                    return;
                }
                // The user may have started something else meanwhile. An
                // Autoplay radio only follows its song while that song is
                // still the one at the end; a later song gets its own.
                let seed_index = self.playback.index_of_uid(seed);
                let autoplay_moved_on =
                    self.autoplay_request == Some(request) && seed_index != self.playback.index;
                if seed_index.is_none() || autoplay_moved_on {
                    self.playback.radio = Radio::None;
                    return;
                }
                match result {
                    Ok(tracks) => {
                        self.playback.radio = Radio::None;
                        // Radios start with the seed itself; nothing already
                        // queued is added twice.
                        let mut seen: std::collections::HashSet<String> = self
                            .playback
                            .queue
                            .iter()
                            .map(|item| item.track.id.clone())
                            .collect();
                        let was_last = self
                            .playback
                            .index
                            .is_some_and(|i| i + 1 == self.playback.queue.len());
                        for track in tracks {
                            if !track.id.is_empty() && seen.insert(track.id.clone()) {
                                let item = self.playback.alloc_item(track);
                                self.playback.queue.push(item);
                            }
                        }
                        match self.playback.index {
                            // The seed already finished: carry on with the radio.
                            Some(i)
                                if was_last
                                    && self.auth.has_premium()
                                    && self.playback.status == PlayStatus::Stopped
                                    && self.playback.error.is_none()
                                    && i + 1 < self.playback.queue.len() =>
                            {
                                self.start_queue_index(i + 1);
                            }
                            _ => self.sync_player_next(),
                        }
                    }
                    Err(why) => self.playback.radio = Radio::Failed(why),
                }
            }
            Event::LikeLoaded {
                video_id,
                request,
                result,
            } => self.likes.loaded(&video_id, request, result),
            Event::LikeSaved {
                video_id,
                request,
                result,
            } => {
                let saved = self.likes.saved(&video_id, request, result);
                if let Some((id, liked, request)) = saved.send {
                    self.backend
                        .save_like(self.auth.attempt, id, liked, request);
                }
                if let Some(liked) = saved.changed_to {
                    self.liked_music_changed(&video_id, liked);
                }
            }
            Event::PlaylistChoicesLoaded {
                video_id,
                request,
                result,
            } => {
                if let Some(save) = &mut self.save_to
                    && save.track.id == video_id
                {
                    save.loaded(request, result);
                }
            }
            Event::PlaylistEditSaved {
                video_id,
                playlist_id,
                request,
                result,
            } => {
                let landed = self.save_edits.saved(
                    &video_id,
                    &playlist_id,
                    request,
                    result,
                    self.auth.attempt,
                    self.auth.is_signed_in(),
                );
                if let Some((video_id, playlist_id, add, request)) = landed.send {
                    self.backend.save_to_playlist(
                        self.auth.attempt,
                        video_id,
                        playlist_id,
                        add,
                        request,
                    );
                }
                if let Some(added) = landed.changed_to {
                    let edit = if added {
                        PlaylistEdit::Added(landed.track.as_ref().map(|track| {
                            Box::new(crate::backend::TrackRow::from_play_track(track))
                        }))
                    } else {
                        PlaylistEdit::Removed
                    };
                    self.playlist_changed(&playlist_id, &video_id, edit);
                    // An open dialog keeps it after the two minutes, too.
                    if let Some(save) = &mut self.save_to
                        && save.track.id == video_id
                    {
                        save.confirm(&playlist_id, added);
                    }
                }
                if landed.failed {
                    // Whether an earlier save still holds is unknown now:
                    // what YouTube Music lists next is trusted.
                    if let Some(edits) = self.playlist_edits.get_mut(playlist_key(&playlist_id)) {
                        edits.remove(&video_id);
                    }
                    // It may have been saved before the answer was lost:
                    // the playlist is fetched again on its next visit.
                    let key = playlist_key(&playlist_id).to_string();
                    self.detail.forget(&key);
                    self.detail.forget(&format!("VL{key}"));
                }
                // A failure with the dialog closed opens it again, so the
                // user sees the song was not saved.
                if landed.failed
                    && let Some(track) = landed.track
                    && self.auth.is_signed_in()
                {
                    match &self.save_to {
                        None => self.open_save_to(track, None),
                        Some(save) if save.track.id == track.id => {}
                        // Another song's dialog: this one's opens after it.
                        Some(_) => {
                            if !self.failed_save.iter().any(|t| t.id == track.id) {
                                self.failed_save.push(track);
                            }
                        }
                    }
                }
            }
            Event::LyricsLoaded { request, result } => {
                if request == self.lyrics.request {
                    self.lyrics.state = match result {
                        Ok(lyrics) => LyricsLoad::Loaded(lyrics),
                        Err(why) => LyricsLoad::Failed(why),
                    };
                }
            }
            Event::ForYouLoaded {
                attempt,
                request,
                result,
            } => {
                if attempt == self.auth.attempt && request == self.home.for_you_request {
                    // A shelf whose call failed keeps what it showed.
                    if let Ok(update) = result {
                        let for_you = self.home.for_you.get_or_insert_default();
                        if let Some(mixes) = update.mixes {
                            for_you.mixes = mixes;
                        }
                        if let Some(recent) = update.recent {
                            for_you.recent = recent;
                        }
                    }
                }
            }
            Event::HomeLoaded { request, result } => {
                if request == self.home.request && matches!(self.home.state, HomeLoad::Loading) {
                    self.home.state = match result {
                        Ok(feed) => HomeLoad::Loaded(feed),
                        Err(why) => HomeLoad::Failed(why),
                    };
                }
            }
            Event::DetailLoaded {
                request,
                kind,
                id,
                result,
            } => {
                let matches_page = self.page.detail_key() == Some((kind, id.as_str()));
                if request == self.detail.request && matches_page {
                    self.detail.current = Some(match result {
                        Ok(mut detail) => {
                            // A page patched with saved edits is not cached:
                            // it would outlive them.
                            let mut patched = false;
                            if let Detail::Playlist(playlist) = &mut detail
                                && let Some(edits) =
                                    self.playlist_edits.get_mut(playlist_key(&playlist.id))
                            {
                                edits.retain(|_, (at, _)| at.elapsed() < PLAYLIST_EDIT_LIFETIME);
                                patched = !edits.is_empty();
                                apply_playlist_edits(edits, playlist);
                            }
                            self.detail.retry_after_sign_out = false;
                            if detail.kind() == kind && !patched {
                                // Cache under the requested ID and Library
                                // origin so redirected artists hit the cache
                                // and public/Library playlists never cross-contaminate.
                                self.detail.insert_cache(
                                    kind,
                                    id,
                                    self.page.is_library_playlist(),
                                    detail.clone(),
                                    std::collections::HashSet::new(),
                                );
                            }
                            DetailLoad::Loaded(detail)
                        }
                        Err(why) => {
                            if matches!(self.auth.status, AuthStatus::SigningOut { .. })
                                && self.page.is_library_playlist()
                            {
                                self.detail.retry_after_sign_out = true;
                            }
                            DetailLoad::Failed(why)
                        }
                    });
                }
            }
            Event::PlaylistMoreLoaded {
                request,
                id,
                result,
            } => {
                let matches_page =
                    self.page.detail_key() == Some((DetailKind::Playlist, id.as_str()));
                if request == self.detail.more_request && matches_page {
                    self.detail.loading_more = false;
                    let requested_token = self.detail.pending_tv_continuation.take();
                    match result {
                        Ok(page) => {
                            self.detail.retry_more_after_sign_out = false;
                            let repeated_token = match (&requested_token, &page.next_page) {
                                (
                                    Some(req),
                                    Some(crate::backend::PlaylistContinuation::TvBrowse { token }),
                                ) => {
                                    token == req
                                        || self.detail.seen_tv_continuations.contains(token)
                                }
                                (
                                    None,
                                    Some(crate::backend::PlaylistContinuation::TvBrowse { token }),
                                ) => self.detail.seen_tv_continuations.contains(token),
                                _ => false,
                            };
                            if repeated_token {
                                self.detail.more_error = Some(
                                    "Could not load more songs right now. Try again.".to_string(),
                                );
                            } else {
                                if let Some(req) = requested_token {
                                    self.detail.seen_tv_continuations.insert(req);
                                }
                                if let Some(DetailLoad::Loaded(Detail::Playlist(playlist))) =
                                    &mut self.detail.current
                                {
                                    let mut tracks = page.tracks;
                                    let edits =
                                        self.playlist_edits.get_mut(playlist_key(&playlist.id));
                                    let liked_music = playlist.id == LIKED_MUSIC;
                                    tracks.retain(|row| {
                                        let edit = edits
                                            .as_ref()
                                            .and_then(|edits| edits.get(&row.id))
                                            .filter(|(at, _)| at.elapsed() < PLAYLIST_EDIT_LIFETIME)
                                            .map(|(_, edit)| edit);
                                        // Not a removed song. Nor one already
                                        // listed: Liked Music lists a song
                                        // once, and other playlists may repeat
                                        // one, so there only a song added here.
                                        let listed = playlist.tracks.iter().any(|t| t.id == row.id);
                                        !matches!(edit, Some(PlaylistEdit::Removed))
                                            && !(listed
                                                && (liked_music
                                                    || matches!(
                                                        edit,
                                                        Some(PlaylistEdit::Added(_))
                                                    )))
                                    });
                                    playlist.tracks.extend(tracks);
                                    playlist.next_page = page.next_page;
                                    let mut patched = false;
                                    if let Some(edits) = edits {
                                        edits.retain(|_, (at, _)| {
                                            at.elapsed() < PLAYLIST_EDIT_LIFETIME
                                        });
                                        patched = !edits.is_empty();
                                        apply_playlist_edits(edits, playlist);
                                    }
                                    if patched {
                                        self.detail.forget(&id);
                                    } else {
                                        let updated = Detail::Playlist(playlist.clone());
                                        let seen = self.detail.seen_tv_continuations.clone();
                                        self.detail.insert_cache(
                                            DetailKind::Playlist,
                                            id,
                                            self.page.is_library_playlist(),
                                            updated,
                                            seen,
                                        );
                                    }
                                }
                            }
                        }
                        Err(why) => {
                            if matches!(self.auth.status, AuthStatus::SigningOut { .. })
                                && self.page.is_library_playlist()
                            {
                                self.detail.retry_more_after_sign_out = true;
                            }
                            self.detail.more_error = Some(why);
                        }
                    }
                }
            }
            Event::AuthChecked { attempt, result } => {
                if attempt == self.auth.attempt && self.auth.status == AuthStatus::Checking {
                    match result {
                        Ok(true) => {
                            self.auth.status = AuthStatus::SignedIn {
                                premium: PremiumStatus::Checking,
                                sign_out_error: None,
                            };
                            self.check_premium();
                            self.load_library();
                        }
                        Ok(false) => self.auth.status = AuthStatus::SignedOut,
                        Err(why) => self.auth.status = AuthStatus::CheckFailed(why),
                    }
                }
            }
            Event::SignInCode { attempt, result } => {
                if attempt == self.auth.attempt && self.auth.status == AuthStatus::RequestingCode {
                    self.auth.status = match result {
                        Ok(code) => AuthStatus::WaitingForCode {
                            code,
                            copied: false,
                        },
                        Err(why) => AuthStatus::Failed(why),
                    };
                }
            }
            Event::SignInApproved { attempt } => {
                if attempt == self.auth.attempt
                    && matches!(self.auth.status, AuthStatus::WaitingForCode { .. })
                {
                    self.auth.status = AuthStatus::Saving;
                    self.backend.persist_sign_in(attempt);
                }
            }
            Event::SignInFinished { attempt, result } => {
                if attempt == self.auth.attempt
                    && matches!(
                        self.auth.status,
                        AuthStatus::WaitingForCode { .. } | AuthStatus::Saving
                    )
                {
                    match result {
                        Ok(()) => {
                            self.auth.status = AuthStatus::SignedIn {
                                premium: PremiumStatus::Checking,
                                sign_out_error: None,
                            };
                            self.check_premium();
                            self.load_library();
                        }
                        Err(why) => self.auth.status = AuthStatus::Failed(why),
                    }
                }
            }
            Event::SignedOut { attempt, outcome } => {
                if attempt == self.auth.attempt
                    && let AuthStatus::SigningOut { previous_premium } = &self.auth.status
                {
                    let previous_premium = previous_premium.clone();
                    match outcome {
                        SignOutOutcome::Complete => {
                            self.auth.status = AuthStatus::SignedOut;
                            self.clear_signed_in_session_data();
                        }
                        SignOutOutcome::StillSignedIn(why) => {
                            let needs_check = matches!(previous_premium, PremiumStatus::Checking);
                            let needs_library = matches!(
                                self.library.state,
                                LibraryLoad::Idle | LibraryLoad::Loading
                            );
                            let retry_library_more = if needs_library {
                                None
                            } else {
                                self.library.loading_more.take()
                            };
                            let is_lib = self.page.is_library_playlist();
                            let needs_detail = is_lib
                                && (matches!(self.detail.current, Some(DetailLoad::Loading))
                                    || self.detail.retry_after_sign_out);
                            let needs_more = is_lib
                                && !needs_detail
                                && (self.detail.loading_more
                                    || self.detail.retry_more_after_sign_out);
                            self.detail.retry_after_sign_out = false;
                            self.detail.retry_more_after_sign_out = false;
                            self.auth.status = AuthStatus::SignedIn {
                                premium: previous_premium,
                                sign_out_error: Some(why),
                            };
                            if needs_check {
                                self.check_premium();
                            }
                            if needs_library {
                                self.load_library();
                            } else if let Some(tab) = retry_library_more {
                                self.apply(Action::LoadMoreLibrary(tab));
                            }
                            if needs_detail {
                                self.sync_detail(true);
                            } else if needs_more {
                                self.detail.loading_more = false;
                                self.apply(Action::LoadMorePlaylist);
                            }
                        }
                        SignOutOutcome::RevokedLocallyLeft(why) => {
                            self.auth.status = AuthStatus::Failed(why);
                            self.clear_signed_in_session_data();
                        }
                    }
                }
            }
            Event::PremiumChecked {
                attempt,
                request,
                result,
            } => {
                if attempt == self.auth.attempt
                    && request == self.auth.premium_request
                    && let AuthStatus::SignedIn { premium, .. } = &mut self.auth.status
                    && *premium == PremiumStatus::Checking
                {
                    *premium = match result {
                        Ok(true) => PremiumStatus::Premium,
                        Ok(false) => PremiumStatus::Free,
                        Err(why) => PremiumStatus::Failed(why),
                    };
                }
            }
            Event::LibraryLoaded {
                attempt,
                request,
                result,
            } => {
                if attempt == self.auth.attempt
                    && request == self.library.request
                    && self.auth.is_signed_in()
                    && matches!(self.library.state, LibraryLoad::Loading)
                {
                    self.library.state = match result {
                        Ok(data) => LibraryLoad::Loaded(data),
                        Err(why) => LibraryLoad::Failed(why),
                    };
                }
            }
            Event::LibraryMoreLoaded {
                attempt,
                request,
                playlists,
                result,
            } => {
                let tab = if playlists {
                    LibraryTab::Playlists
                } else {
                    LibraryTab::Albums
                };
                if attempt == self.auth.attempt
                    && request == self.library.more_request
                    && self.auth.is_signed_in()
                    && self.library.loading_more == Some(tab)
                {
                    self.library.loading_more = None;
                    match result {
                        Ok(batch) => {
                            self.library.set_more_error(tab, None);
                            if let LibraryLoad::Loaded(data) = &mut self.library.state {
                                let target = match tab {
                                    LibraryTab::Playlists => data.playlists.as_mut().ok(),
                                    LibraryTab::Albums => data.albums.as_mut().ok(),
                                };
                                if let Some(section) = target {
                                    let mut existing: std::collections::HashSet<String> =
                                        section.rows.iter().map(|r| r.id.clone()).collect();
                                    for row in batch.rows {
                                        if existing.insert(row.id.clone()) {
                                            section.rows.push(row);
                                        }
                                    }
                                    section.next_token = batch.next_token;
                                    section.seen_tokens.extend(batch.seen_tokens);
                                }
                            }
                        }
                        Err(why) => {
                            self.library.set_more_error(tab, Some(why));
                        }
                    }
                }
            }
            Event::ArtworkLoaded {
                generation,
                key,
                image,
            } => self.artwork.receive(generation, key, image),
        }
    }

    /// Snapshot of the currently displayed view and content generation, so
    /// staged artwork confirmed visible during draw is uploaded only when the
    /// same content stays on screen after this frame's actions run.
    #[allow(clippy::type_complexity)]
    fn visible_content_key(&self) -> (Page, u64, u64, u64, LibraryTab, u64, Kind, u64, u64, bool) {
        (
            self.page.clone(),
            self.home.request,
            // Home's signed-in shelves change with the sign-in.
            self.auth.attempt,
            self.library.request,
            self.library.tab,
            self.search.id,
            self.search.kind,
            self.detail.request,
            self.playback.generation,
            // Entering the Mini player hides the views.
            self.mini,
        )
    }

    /// What decides whether the sidebar's covers stay on screen: it shows
    /// outside the Mini player, and its playlists change with the sign-in and
    /// each Library load.
    fn sidebar_content_key(&self) -> (bool, u64, u64) {
        (self.mini, self.auth.attempt, self.library.request)
    }

    fn apply_actions(&mut self) {
        for action in std::mem::take(&mut self.actions) {
            self.apply(action);
        }
    }
    fn draw_frame(&mut self, ui: &mut egui::Ui) {
        for command in self.media.poll() {
            self.media_command(ui.ctx(), command);
        }
        // Replay any focused Search text captured after a click on the previous
        // frame. When the previous frame also carried leaving actions after
        // that text (e.g. `[click, Cmd+2, text, Cmd+1]`), flush the carried
        // Search text and carried leave before evaluating this frame's own
        // keyboard/shortcut events. Otherwise, simply prepend the carried
        // Search text so typing continues seamlessly in the same frame.
        let carried_post_search = std::mem::take(&mut self.pending_post_search_actions);
        let carried_input = std::mem::take(&mut self.pending_input);
        let (before_click_events, after_click_events, mirrored_tail_len) =
            if !carried_post_search.is_empty() {
                let frame_events = ui
                    .ctx()
                    .input_mut(|input| std::mem::take(&mut input.events));
                let (draw_events, before_click, after_click) =
                    ui::keys::split_carried_frame(frame_events, self.primary_was_down);
                ui.ctx().input_mut(|input| {
                    input.events = if self.page == Page::Search {
                        carried_input
                    } else {
                        Vec::new()
                    };
                    input.events.extend(draw_events);
                });
                (before_click, after_click, 0)
            } else {
                if !carried_input.is_empty() && self.page == Page::Search {
                    ui.ctx().input_mut(|input| {
                        input.events.splice(0..0, carried_input);
                    });
                }
                let split = ui::keys::split_after_last_click(
                    ui.ctx(),
                    self.search_is_focused(ui.ctx()),
                    self.primary_was_down,
                );
                (Vec::new(), split.events, split.mirrored_len)
            };

        // Consume and apply global shortcuts from before any click so shortcut
        // navigation renders immediately on this frame and search shortcuts
        // never drop text typed in the same frame.
        let pending_search_focus = self.page == Page::Search
            && matches!(
                self.search.focus,
                FocusChange::Focus | FocusChange::FocusThenBlur
            );
        let key_actions = ui::keys::handle(
            ui.ctx(),
            &self.page,
            &self.back,
            &self.forward,
            pending_search_focus,
            mirrored_tail_len,
        );
        // Shortcuts wait while the dialog is open: it has the keyboard.
        let dialog_open = self.save_to.is_some() && !self.mini;
        let mut key_actions = key_actions;
        if dialog_open {
            key_actions.pre.clear();
            key_actions.post.clear();
        }
        self.actions.extend(key_actions.pre);
        self.apply_actions();
        // Once the dialog's layer is gone too: egui hands focus behind a
        // modal back to it for a frame after it closes.
        if let Some(id) = self.focus_after_dialog {
            if ui.ctx().memory(|m| m.top_modal_layer()).is_none() {
                ui.ctx().memory_mut(|m| m.request_focus(id));
                self.focus_after_dialog = None;
            } else {
                ui.ctx().request_repaint();
            }
        }
        // Reset per-pass keyboard activation tracking before drawing widgets.
        let _ = ui::keys::take_key_activation(ui.ctx());
        // Defer SignInApproved until after this frame's clicks are applied so a
        // click on the visible Cancel button always beats an approval that
        // arrived before the click was processed.
        let mut pending_approval = None;
        // Radios wait too, so a click on Clear up next or Stop beats a radio
        // that would start its first song.
        // So do a song's like status and saves, so a click on the heart the
        // user saw is not read against an answer that landed in the same
        // frame.
        let mut pending_radio = Vec::new();
        while let Some(event) = self.backend.poll() {
            match event {
                Event::SignInApproved { attempt } => pending_approval = Some(attempt),
                later @ (Event::RadioLoaded { .. }
                | Event::LikeLoaded { .. }
                | Event::LikeSaved { .. }
                | Event::PlaylistChoicesLoaded { .. }
                | Event::PlaylistEditSaved { .. }) => pending_radio.push(later),
                other => self.handle(other),
            }
        }
        // Defer TrackEnded until after this frame's clicks are applied so
        // clicking "Clear up next" or "Remove" on the visible queue beats an
        // auto-advance that arrived right before the click was processed.
        let mut pending_track_ended = Vec::new();
        while let Some(event) = self.player.poll() {
            match event {
                ev @ PlayerEvent::TrackEnded { .. } => pending_track_ended.push(ev),
                other => self.handle_player_event(other),
            }
        }
        // Before drawing, so the panel never shows one song's lyrics under
        // the next song's title.
        self.sync_lyrics();
        self.sync_save_to();
        self.sync_for_you();
        ui::set_can_save_to_playlists(ui.ctx(), self.auth.is_signed_in());
        if self.mini {
            ui::mini::show(
                ui,
                &self.playback,
                self.auth.has_premium(),
                &self.artwork,
                &self.palette,
                &mut self.actions,
            );
        } else {
            let bar_frame = egui::Frame::side_top_panel(ui.style())
                .fill(self.palette.surface)
                .inner_margin(egui::Margin::symmetric(14, 10));
            egui::Panel::bottom("player_bar")
                .exact_size(76.0)
                .frame(bar_frame)
                .show(ui, |ui| {
                    ui::player_bar::show(
                        ui,
                        &self.playback,
                        self.auth.has_premium(),
                        ui::player_bar::Open {
                            queue: self.page == Page::Queue,
                            lyrics: self.lyrics.open,
                        },
                        Self::heart(&self.playback, &self.auth, &self.likes),
                        &self.artwork,
                        &self.palette,
                        &mut self.actions,
                    )
                });
            // With lyrics open the sidebar gives up width first, so the page
            // keeps its minimum even in the narrowest window.
            let sidebar_max = if self.lyrics.open {
                (ui.available_width() - ui::lyrics::PAGE_MIN_WIDTH - ui::lyrics::PANEL_MIN_WIDTH)
                    .clamp(160.0, 360.0)
            } else {
                360.0
            };
            let sidebar_start = self.actions.len();
            egui::Panel::left("sidebar")
                .resizable(true)
                .default_size(220.0)
                .min_size(160.0)
                .max_size(sidebar_max)
                .show(ui, |ui| {
                    ui::sidebar::show(
                        ui,
                        &self.page,
                        &self.auth,
                        &self.library,
                        self.playback.playing_from(),
                        &self.artwork,
                        self.theme,
                        &self.palette,
                        &mut self.actions,
                    )
                });
            // The sidebar stays when the page changes, so its covers are
            // confirmed against the sidebar alone.
            let sidebar_actions = self.actions.split_off(sidebar_start);
            for action in sidebar_actions {
                match action {
                    Action::UploadArtwork(key) => self.sidebar_uploads.push(key),
                    other => self.actions.push(other),
                }
            }
            if self.lyrics.open {
                ui::lyrics::panel(
                    ui,
                    &self.lyrics,
                    self.playback.current(),
                    &self.palette,
                    &mut self.actions,
                );
            }
            let main = egui::Frame::central_panel(ui.style()).fill(self.palette.window);
            egui::CentralPanel::default().frame(main).show(ui, |ui| {
                ui.horizontal(|ui| {
                    use ui::icons::{Icon, icon_button};
                    let (rest, hover) = (self.palette.secondary, self.palette.text);
                    let back = ui.add_enabled_ui(!self.back.is_empty(), |ui| {
                        icon_button(ui, Icon::Back, 20.0, rest, hover, "Back").on_hover_text("Back")
                    });
                    if ui::clicked(&back.inner) {
                        self.actions.push(Action::GoBack);
                    }
                    let forward = ui.add_enabled_ui(!self.forward.is_empty(), |ui| {
                        icon_button(ui, Icon::Forward, 20.0, rest, hover, "Forward")
                            .on_hover_text("Forward")
                    });
                    if ui::clicked(&forward.inner) {
                        self.actions.push(Action::GoForward);
                    }
                });
                ui.add_space(6.0);
                let playing_id = self
                    .playback
                    .is_active()
                    .then(|| self.playback.current_id())
                    .flatten();
                match &self.page {
                    Page::Search => ui::search::show(
                        ui,
                        &mut self.search,
                        &self.artwork,
                        playing_id,
                        &self.palette,
                        &mut self.actions,
                    ),
                    Page::Library => match &self.auth.status {
                        AuthStatus::SignedIn {
                            premium,
                            sign_out_error,
                        } => ui::library::show_signed_in(
                            ui,
                            premium,
                            sign_out_error.as_deref(),
                            &self.library,
                            &self.artwork,
                            &self.palette,
                            &mut self.actions,
                        ),
                        _ => ui::auth::show(ui, &self.auth, &self.palette, &mut self.actions),
                    },
                    Page::Queue => ui::queue::show(
                        ui,
                        &self.playback,
                        self.autoplay,
                        &self.artwork,
                        &self.palette,
                        &mut self.actions,
                    ),
                    Page::Detail {
                        kind, id, title, ..
                    } => ui::detail::show(
                        ui,
                        DetailTarget {
                            kind: *kind,
                            id,
                            fallback_title: title,
                            playing_id,
                        },
                        &self.detail,
                        &self.artwork,
                        &self.palette,
                        &mut self.actions,
                    ),
                    Page::Home => ui::home::show(
                        ui,
                        &self.home,
                        &self.artwork,
                        &self.palette,
                        &mut self.actions,
                    ),
                }
            });
            // Not over the mini player, which has no room for it; it shows
            // again with the full window.
            if let Some(save) = &mut self.save_to {
                let edits = &self.playlist_edits;
                let video_id = save.track.id.clone();
                ui::save_to::show(
                    ui.ctx(),
                    save,
                    &self.save_edits,
                    &|playlist_id, listed| known_in_playlist(edits, &video_id, playlist_id, listed),
                    &self.palette,
                    &mut self.actions,
                );
            }
        }
        let widget_handled_key = ui::keys::take_key_activation(ui.ctx());
        if self.page != Page::Search {
            self.search.focus = FocusChange::Keep;
        }
        let content_drawn = self.visible_content_key();
        let sidebar_drawn = self.sidebar_content_key();
        let sidebar_uploads = std::mem::take(&mut self.sidebar_uploads);
        let mut upload_keys = Vec::new();
        let mut draw_actions = Vec::new();
        for action in std::mem::take(&mut self.actions) {
            match action {
                Action::UploadArtwork(key) => upload_keys.push(key),
                other => draw_actions.push(other),
            }
        }
        // Apply any deferred leaving actions from before a click (or carried
        // from a previous frame's post-click Search text) before this frame's
        // view clicks, so later clicks always win.
        let mut had_actions = !carried_post_search.is_empty()
            || !key_actions.post.is_empty()
            || draw_actions
                .iter()
                .any(|action| !matches!(action, Action::LoadArtwork(_)));
        for action in carried_post_search {
            if !(self.save_to.is_some() && !self.mini) {
                self.apply(action);
            }
        }
        if !before_click_events.is_empty() {
            let before_click = ui::keys::handle_after_click(
                before_click_events,
                0,
                false,
                &self.page,
                &self.back,
                &self.forward,
                ui::keys::KeyFocus {
                    editing_text: self.search_is_focused(ui.ctx()),
                    widget_focused: ui.ctx().memory(|m| m.focused().is_some()),
                },
            );
            if !before_click.actions.is_empty()
                || !before_click.pending_search_input.is_empty()
                || !before_click.deferred_after_search.is_empty()
            {
                had_actions = true;
            }
            for action in before_click.actions {
                if !dialog_open {
                    self.apply(action);
                }
            }
            self.pending_input.extend(before_click.pending_search_input);
            self.pending_post_search_actions
                .extend(before_click.deferred_after_search);
        }
        for action in key_actions.post {
            self.apply(action);
        }
        for action in draw_actions {
            self.apply(action);
        }

        // Now evaluate events that arrived after a click in this frame against
        // the real post-click page, history, and focus state.
        if !after_click_events.is_empty() {
            let after_click = ui::keys::handle_after_click(
                after_click_events,
                mirrored_tail_len,
                widget_handled_key,
                &self.page,
                &self.back,
                &self.forward,
                ui::keys::KeyFocus {
                    editing_text: self.search_is_focused(ui.ctx()),
                    widget_focused: ui.ctx().memory(|m| m.focused().is_some()),
                },
            );
            if !after_click.actions.is_empty()
                || !after_click.pending_search_input.is_empty()
                || !after_click.deferred_after_search.is_empty()
            {
                had_actions = true;
            }
            for action in after_click.actions {
                // A click this frame may have opened it.
                if !(self.save_to.is_some() && !self.mini) {
                    self.apply(action);
                }
            }
            self.pending_input.extend(after_click.pending_search_input);
            self.pending_post_search_actions
                .extend(after_click.deferred_after_search);
        }
        // Only upload staged covers that were confirmed visible on the content
        // staying on screen; discard unseen or replaced-view responses.
        if self.visible_content_key() == content_drawn {
            for key in upload_keys {
                if self.artwork.upload_staged(ui.ctx(), &key) {
                    had_actions = true;
                }
            }
        }
        if self.sidebar_content_key() == sidebar_drawn {
            for key in sidebar_uploads {
                if self.artwork.upload_staged(ui.ctx(), &key) {
                    had_actions = true;
                }
            }
        }
        self.artwork.discard_staged();

        if self.page != Page::Search && ui.ctx().text_edit_focused() {
            ui.ctx().memory_mut(|memory| {
                if let Some(id) = memory.focused() {
                    memory.surrender_focus(id);
                }
            });
        }
        if std::mem::take(&mut self.close_requested) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if std::mem::take(&mut self.window_mode_dirty) {
            self.apply_window_mode(ui.ctx());
        }
        self.finish_mini_resize(ui.ctx());
        if std::mem::take(&mut self.theme_dirty) {
            theme::apply(ui.ctx(), &self.palette);
        }
        if had_actions {
            ui.ctx().request_repaint();
        }
        if let Some(attempt) = pending_approval {
            self.handle(Event::SignInApproved { attempt });
            ui.ctx().request_repaint();
        }
        for event in pending_radio {
            self.handle(event);
            ui.ctx().request_repaint();
        }
        for event in pending_track_ended {
            self.handle_player_event(event);
            ui.ctx().request_repaint();
        }
        self.primary_was_down = ui.ctx().input(|input| input.pointer.primary_down());
        self.sync_lyrics();
        self.sync_like();
        self.publish_now_playing();
    }

    /// Resizes the window for the mini player or back, and keeps the mini
    /// player above other windows.
    fn apply_window_mode(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand as Cmd;
        if self.mini == self.window_mini {
            return;
        }
        self.window_mini = self.mini;
        // A focused toggle button gives its focus to the one replacing it.
        ui::mini::pass_toggle_focus(ctx, !self.mini);
        if self.mini {
            let (size, maximized, fullscreen) = ctx.input(|i| {
                let v = i.viewport();
                (
                    // Wayland gives no inner rect; the drawing area has the
                    // same size.
                    Some(v.inner_rect.map_or(i.viewport_rect().size(), |r| r.size())),
                    v.maximized.unwrap_or(false),
                    v.fullscreen.unwrap_or(false),
                )
            });
            self.full_size = size;
            self.full_maximized = maximized;
            self.full_fullscreen = fullscreen;
            // A maximized or fullscreen window ignores a new size.
            if fullscreen {
                ctx.send_viewport_cmd(Cmd::Fullscreen(false));
            }
            if maximized {
                ctx.send_viewport_cmd(Cmd::Maximized(false));
            }
            ctx.send_viewport_cmd(Cmd::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            self.mini_resize_pending = Some(Instant::now());
        } else {
            self.mini_resize_pending = None;
            ctx.send_viewport_cmd(Cmd::WindowLevel(egui::WindowLevel::Normal));
            let size = self
                .full_size
                .take()
                .unwrap_or(egui::vec2(FULL_SIZE[0], FULL_SIZE[1]))
                .max(egui::vec2(FULL_MIN_SIZE[0], FULL_MIN_SIZE[1]));
            ctx.send_viewport_cmd(Cmd::InnerSize(size));
            ctx.send_viewport_cmd(Cmd::MinInnerSize(egui::vec2(
                FULL_MIN_SIZE[0],
                FULL_MIN_SIZE[1],
            )));
            if std::mem::take(&mut self.full_maximized) {
                ctx.send_viewport_cmd(Cmd::Maximized(true));
            }
            if std::mem::take(&mut self.full_fullscreen) {
                ctx.send_viewport_cmd(Cmd::Fullscreen(true));
            }
        }
    }

    /// Gives the window the mini player's size once it is neither maximized
    /// nor fullscreen. It is asked again every frame until then, since some
    /// window systems refuse a size while leaving those states.
    fn finish_mini_resize(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand as Cmd;
        let Some(asked) = self.mini_resize_pending else {
            return;
        };
        let settled = ctx.input(|i| {
            let v = i.viewport();
            !v.maximized.unwrap_or(false) && !v.fullscreen.unwrap_or(false)
        });
        ctx.send_viewport_cmd(Cmd::MinInnerSize(ui::mini::MIN_SIZE));
        ctx.send_viewport_cmd(Cmd::InnerSize(ui::mini::SIZE));
        if settled || asked.elapsed() > Duration::from_secs(2) {
            self.mini_resize_pending = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    /// Asks for the playing song's lyrics when the panel is open and the
    /// song changed; the panel shows it loading at once.
    /// The player bar's heart for the playing song, when signed in.
    fn heart<'a>(
        playback: &'a PlaybackState,
        auth: &Auth,
        likes: &'a ui::likes::Likes,
    ) -> Option<ui::player_bar::Heart<'a>> {
        let id = playback.current_id()?;
        (auth.is_signed_in() && likes.attempt == auth.attempt).then(|| ui::player_bar::Heart {
            video_id: id,
            liked: likes.liked(id),
            error: likes.error_for(id),
        })
    }

    /// Keeps Liked Music true to a saved like: an open page gains or loses
    /// the song at once, a cached copy is fetched again on its next visit,
    /// and pages still on their way get the change too. (YouTube Music
    /// itself lists it only seconds later.)
    fn liked_music_changed(&mut self, video_id: &str, liked: bool) {
        let edit = if liked {
            let row = self.like_rows.remove(video_id).or_else(|| {
                self.playback
                    .queue
                    .iter()
                    .find(|item| item.track.id == video_id)
                    .map(|item| crate::backend::TrackRow::from_play_track(&item.track))
            });
            PlaylistEdit::Added(row.map(Box::new))
        } else {
            PlaylistEdit::Removed
        };
        self.playlist_changed(LIKED_MUSIC, video_id, edit);
    }

    /// Keeps a playlist true to a saved edit: an open page changes at once, a
    /// cached copy is fetched again on its next visit, and pages still on
    /// their way get the change too.
    fn playlist_changed(&mut self, playlist_id: &str, video_id: &str, edit: PlaylistEdit) {
        let key = playlist_key(playlist_id).to_string();
        let edits = self.playlist_edits.entry(key.clone()).or_default();
        edits.retain(|_, (at, _)| at.elapsed() < PLAYLIST_EDIT_LIFETIME);
        edits.insert(video_id.to_string(), (Instant::now(), edit));
        self.detail.forget(&key);
        self.detail.forget(&format!("VL{key}"));
        if let Some(DetailLoad::Loaded(Detail::Playlist(playlist))) = &mut self.detail.current
            && playlist_key(&playlist.id) == key
        {
            apply_playlist_edits(&self.playlist_edits[&key], playlist);
        }
    }

    /// Opens the Save to playlist dialog for a song and asks for its list.
    fn open_save_to(&mut self, track: crate::backend::PlayTrack, return_focus: Option<egui::Id>) {
        // Shortcuts held for after Search text wait no longer: the dialog
        // has the keyboard.
        self.pending_post_search_actions.clear();
        self.save_request += 1;
        let request = self.save_request;
        self.backend
            .load_playlist_choices(self.auth.attempt, track.id.clone(), request);
        self.save_to = Some(ui::save_to::SaveTo::new(
            track,
            self.auth.attempt,
            request,
            return_focus,
        ));
    }

    /// Whether the song is in the playlist as far as the app knows: what
    /// YouTube Music `listed`, unless an edit saved since says otherwise
    /// (its lists lag a few seconds behind).
    fn known_in_playlist(&self, video_id: &str, playlist_id: &str, listed: bool) -> bool {
        known_in_playlist(&self.playlist_edits, video_id, playlist_id, listed)
    }

    /// Closes the Save to playlist dialog when the sign-in changed: it
    /// belongs to another account. Edits in flight still land.
    fn sync_save_to(&mut self) {
        let attempt = self.auth.attempt;
        let signed_in = self.auth.is_signed_in();
        if self
            .save_to
            .as_ref()
            .is_some_and(|save| save.attempt != attempt || !signed_in)
        {
            self.save_to = None;
        }
    }

    /// Asks whether the user likes the playing song, once per song and
    /// sign-in. Another sign-in starts over.
    fn sync_like(&mut self) {
        if self.likes.attempt != self.auth.attempt {
            self.likes.restart(self.auth.attempt);
            self.like_rows.clear();
        }
        // Saved edits stay through a sign-out that fails: the account is the
        // same. They go once signed out, with saves still in flight, so
        // their answers never reach another account's session.
        if matches!(
            self.auth.status,
            AuthStatus::SignedOut
                | AuthStatus::RequestingCode
                | AuthStatus::WaitingForCode { .. }
                | AuthStatus::Saving
        ) {
            self.playlist_edits.clear();
            self.save_edits = ui::save_to::PlaylistEdits::default();
            self.failed_save.clear();
        }
        if !self.auth.is_signed_in() {
            return;
        }
        let Some(item) = self.playback.index.and_then(|i| self.playback.queue.get(i)) else {
            return;
        };
        let (id, uid) = (item.track.id.clone(), item.uid);
        // A song played again gets another chance at a read that failed.
        if self.like_seen != Some(uid) {
            self.likes.visit(&id);
            self.like_seen = Some(uid);
        }
        if let Some(request) = self.likes.wants_status(&id) {
            self.backend.load_like(self.auth.attempt, id, request);
        }
    }

    /// Asks for Home's signed-in part once per sign-in, and drops it when
    /// signed out. A sign-out in flight keeps it: if revoking fails the user
    /// is still signed in and should still see their shelves.
    fn sync_for_you(&mut self) {
        if matches!(self.auth.status, AuthStatus::SigningOut { .. }) {
            return;
        }
        if !self.auth.is_signed_in() {
            self.home.for_you = None;
            self.home.for_you_attempt = None;
            return;
        }
        if self.home.for_you_attempt == Some(self.auth.attempt) {
            return;
        }
        if self
            .home
            .for_you_attempt
            .is_some_and(|a| a != self.auth.attempt)
        {
            self.home.for_you = None;
        }
        self.home.for_you_attempt = Some(self.auth.attempt);
        self.home.for_you_request += 1;
        self.backend
            .load_for_you(self.auth.attempt, self.home.for_you_request);
    }

    fn sync_lyrics(&mut self) {
        if let Some((video_id, request)) = self.lyrics.wanted(self.playback.current_id()) {
            self.backend.load_lyrics(video_id, request);
        }
    }

    /// Keeps playback going while the window is minimized or covered, when
    /// eframe runs no drawing pass: the media keys still work, the queue
    /// moves on when a song ends, and the Now Playing panel follows.
    fn tick_hidden(&mut self, ctx: &egui::Context) {
        for command in self.media.poll() {
            self.media_command(ctx, command);
        }
        while let Some(event) = self.backend.poll() {
            self.handle(event);
        }
        while let Some(event) = self.player.poll() {
            self.handle_player_event(event);
        }
        self.apply_actions();
        if std::mem::take(&mut self.close_requested) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.publish_now_playing();
    }

    /// Does what a media key or the system's Now Playing panel asked.
    fn media_command(&mut self, ctx: &egui::Context, command: Command) {
        let playing = matches!(
            self.playback.status,
            PlayStatus::Playing | PlayStatus::Loading { paused: false }
        );
        match command {
            Command::Toggle => self.apply(Action::TogglePause),
            Command::Play if !playing => self.apply(Action::TogglePause),
            Command::Pause if playing => self.apply(Action::TogglePause),
            Command::Play | Command::Pause => {}
            Command::Next => self.apply(Action::NextTrack),
            Command::Previous => self.apply(Action::PrevTrack),
            // Skipped just after a new track: the panel may have meant the
            // track before it.
            Command::SetPosition(to) if !self.media.track_just_changed(Instant::now()) => {
                self.apply(Action::Seek(to));
            }
            Command::SetPosition(_) => {}
            Command::SeekBy(by, forward) => {
                let to = if forward {
                    self.playback.position + by
                } else {
                    self.playback.position.saturating_sub(by)
                };
                self.apply(Action::Seek(to));
            }
            // A new generation, so the stopped track's last events (its end
            // arriving just now) cannot start the next one.
            Command::Stop if self.playback.current().is_some() => self.stop_playback(),
            Command::Stop => {}
        }
        ctx.request_repaint();
    }

    /// Keeps the system's Now Playing panel in step with playback.
    fn publish_now_playing(&mut self) {
        let track = self
            .playback
            .index
            .and_then(|i| self.playback.queue.get(i))
            .map(|item| (item.uid, &item.track));
        let state = match self.playback.status {
            PlayStatus::Stopped => MediaState::Stopped,
            PlayStatus::Playing | PlayStatus::Loading { paused: false } => MediaState::Playing,
            PlayStatus::Paused | PlayStatus::Loading { paused: true } => MediaState::Paused,
        };
        let snapshot = Snapshot {
            track,
            state,
            position: self.playback.position,
            seek: self.playback.seek_seq,
        };
        self.media.publish(snapshot, Instant::now());
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if is_hidden(ctx) {
            self.tick_hidden(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_frame(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.media.shut_down();
        if self.volume_dirty {
            self.volume_dirty = false;
            self.backend.save_settings(self.current_settings());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{DeviceCode, Row};

    #[test]
    fn the_lyrics_panel_follows_the_playing_song() {
        let song = |id: &str| crate::backend::PlayTrack {
            id: id.to_string(),
            title: format!("Song {id}"),
            subtitle: "Artist".to_string(),
            artists: Vec::new(),
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        let mut app = App::new(Backend::offline("offline"));
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: vec![song("1"), song("2")],
            start_index: 0,
            from: None,
        });
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let labels = |app: &mut App| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            let tree = output
                .platform_output
                .accesskit_update
                .expect("accesskit is on");
            tree.nodes
                .iter()
                .filter_map(|(_, node)| node.label().or(node.value()).map(str::to_string))
                .collect::<Vec<_>>()
        };

        // Closed: nothing is fetched.
        labels(&mut app);
        assert_eq!(app.lyrics.request, 0);

        // Opened: the panel loads at once, then shows the backend's answer.
        app.apply(Action::ToggleLyrics);
        assert_eq!(app.lyrics.state, LyricsLoad::Loading);
        assert_eq!(app.lyrics.video_id.as_deref(), Some("1"));
        let first = app.lyrics.request;
        // This offline backend answers with a failure, shown with Retry.
        let drawn = labels(&mut app);
        assert_eq!(app.lyrics.state, LyricsLoad::Failed("offline".into()));
        assert!(drawn.iter().any(|l| l == "Retry"), "{drawn:?}");
        app.handle(Event::LyricsLoaded {
            request: first,
            result: Ok(Some(crate::backend::Lyrics {
                body: "First line".into(),
                source: "Source: Test".into(),
            })),
        });
        let drawn = labels(&mut app);
        assert!(drawn.iter().any(|l| l == "First line"), "{drawn:?}");
        assert!(drawn.iter().any(|l| l == "Source: Test"), "{drawn:?}");

        // The next song: loading again, and a late answer for the first
        // song is dropped.
        app.apply(Action::NextTrack);
        let drawn = labels(&mut app);
        assert!(!drawn.iter().any(|l| l == "First line"), "{drawn:?}");
        assert!(drawn.iter().any(|l| l == "Loading lyrics…"), "{drawn:?}");
        assert_eq!(app.lyrics.state, LyricsLoad::Loading);
        assert_eq!(app.lyrics.video_id.as_deref(), Some("2"));
        assert!(app.lyrics.request > first);
        app.handle(Event::LyricsLoaded {
            request: first,
            result: Ok(None),
        });
        assert_eq!(app.lyrics.state, LyricsLoad::Loading);
        labels(&mut app); // delivers this offline backend's own answer
        app.handle(Event::LyricsLoaded {
            request: app.lyrics.request,
            result: Ok(None),
        });
        let drawn = labels(&mut app);
        assert!(
            drawn.iter().any(|l| l == "No lyrics for this song."),
            "{drawn:?}"
        );

        // Closing the panel asks for nothing more.
        app.apply(Action::ToggleLyrics);
        let request = app.lyrics.request;
        app.apply(Action::PrevTrack);
        labels(&mut app);
        assert_eq!(app.lyrics.request, request);
    }

    #[test]
    fn every_search_tab_stays_on_a_narrow_page() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut search = Search {
            query: "ado".into(),
            ..Search::default()
        };
        let palette = Palette::dark();
        let mut actions = Vec::new();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 400.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui::search::show(
                ui,
                &mut search,
                &ArtworkCache::default(),
                None,
                &palette,
                &mut actions,
            );
        });
        output.textures_delta.clear();
        let tree = output
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        for kind in Kind::ALL {
            let bounds = tree
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(kind.label()))
                .and_then(|(_, node)| node.bounds())
                .unwrap_or_else(|| panic!("{} tab is drawn", kind.label()));
            assert!(bounds.x1 <= 200.0, "{}: {bounds:?}", kind.label());
        }
    }

    #[test]
    fn the_lyrics_panel_leaves_the_page_its_minimum_in_a_narrow_window() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            app.apply_actions();
            output
                .platform_output
                .accesskit_update
                .expect("accesskit is on")
        };
        let left_of = |tree: &egui::accesskit::TreeUpdate, label: &str| {
            tree.nodes
                .iter()
                .find(|(_, node)| node.label().or(node.value()) == Some(label))
                .and_then(|(_, node)| node.bounds())
                .map(|b| b.x0)
                .unwrap_or_else(|| panic!("{label} is drawn"))
        };
        // Widen the sidebar as far as it goes by dragging its edge.
        let tree = draw(&mut app, vec![]);
        let edge = left_of(&tree, "Back") as f32 - 9.0;
        let at = |x: f32| egui::pos2(x, 300.0);
        let button = |pressed, x| egui::Event::PointerButton {
            pos: at(x),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(&mut app, vec![egui::Event::PointerMoved(at(edge))]);
        draw(&mut app, vec![button(true, edge)]);
        draw(&mut app, vec![egui::Event::PointerMoved(at(500.0))]);
        draw(&mut app, vec![button(false, 500.0)]);
        let wide = left_of(&draw(&mut app, vec![]), "Back");
        assert!(wide > 300.0, "the sidebar was widened: {wide}");

        app.apply(Action::ToggleLyrics);
        draw(&mut app, vec![]);
        let tree = draw(&mut app, vec![]);
        let page = left_of(&tree, "Back");
        let panel = left_of(&tree, "Lyrics");
        assert!(
            panel - page >= f64::from(ui::lyrics::PAGE_MIN_WIDTH) - 32.0,
            "page {page}..{panel}"
        );
    }

    #[test]
    fn media_keys_drive_playback_and_now_playing_follows_it() {
        use crate::media_keys::tests::Recorder;
        let song = |id: &str| crate::backend::PlayTrack {
            id: id.to_string(),
            title: format!("Song {id}"),
            subtitle: "Artist".to_string(),
            artists: Vec::new(),
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        let recorder = Recorder::default();
        let (send, commands) = std::sync::mpsc::channel();
        let mut app = App::new(Backend::offline("offline"));
        app.media = MediaKeys::with_panel(Some(Box::new(recorder.clone())), commands);
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: vec![song("1"), song("2"), song("3")],
            start_index: 0,
            from: None,
        });
        let ctx = egui::Context::default();
        let frame = |app: &mut App| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
        };
        frame(&mut app);

        // Play while already playing changes nothing; Pause pauses.
        send.send(Command::Play).unwrap();
        frame(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        send.send(Command::Pause).unwrap();
        frame(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: true });
        send.send(Command::Toggle).unwrap();
        frame(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        send.send(Command::Next).unwrap();
        frame(&mut app);
        assert_eq!(app.playback.current_id(), Some("2"));

        // Minimized, eframe calls only `logic`: the keys still work there.
        let mut hidden = egui::RawInput::default();
        hidden.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                minimized: Some(true),
                ..Default::default()
            },
        );
        let tick = |app: &mut App| {
            ctx.run_logic(&hidden, |ctx| {
                assert!(is_hidden(ctx));
                app.tick_hidden(ctx);
            })
        };
        send.send(Command::Next).unwrap();
        tick(&mut app);
        assert_eq!(app.playback.current_id(), Some("3"));
        // Stop: the end of the stopped track, arriving just after, does not
        // start the next one, and Play starts the track again.
        let stopped = app.playback.generation;
        send.send(Command::Stop).unwrap();
        tick(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        app.player.push_event_for_test(PlayerEvent::TrackEnded {
            generation: stopped,
            error: None,
        });
        tick(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert_eq!(app.playback.current_id(), Some("3"));
        send.send(Command::Play).unwrap();
        tick(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });

        assert_eq!(
            *recorder.0.borrow(),
            [
                "track Song 1",
                "Playing at 0.0",
                "Paused at 0.0",
                "Playing at 0.0",
                "track Song 2",
                "Playing at 0.0",
                "track Song 3",
                "Playing at 0.0",
                "Stopped at 0.0",
                "Playing at 0.0",
            ]
        );
    }

    #[test]
    fn opening_a_page_shows_it_after_drawing() {
        let mut app = App::new(Backend::offline("offline"));
        assert_eq!(app.page, Page::Home);
        app.actions.push(Action::Open(Page::Search));
        assert_eq!(app.page, Page::Home, "actions wait until drawing is done");
        app.apply_actions();
        assert_eq!(app.page, Page::Search);
        assert!(app.actions.is_empty());
    }

    fn searched(search: u64, kind: Kind, result: Result<Vec<Row>, String>) -> Event {
        Event::Searched {
            search,
            kind,
            result,
        }
    }

    fn song(title: &str) -> Row {
        Row {
            id: title.into(),
            title: title.into(),
            subtitle: "Radiohead".into(),
            length: Some("5:18".into()),
            duration_secs: Some(318),
            artwork: None,
            artists: Vec::new(),
            album: None,
        }
    }

    #[test]
    fn a_search_shows_loading_at_once_then_the_answer() {
        let mut app = App::new(Backend::offline("No connection in tests."));
        app.apply(Action::Search("radiohead".into()));
        assert_eq!(app.search.results[&Kind::Songs], Results::Loading);
        let answer = app.backend.poll().expect("the backend answers");
        app.handle(answer);
        assert_eq!(
            app.search.results[&Kind::Songs],
            Results::Failed("No connection in tests.".into())
        );
    }

    #[test]
    fn an_answer_to_an_older_search_is_dropped() {
        let mut app = App::new(Backend::offline("offline"));
        // The same words twice, as when retrying after an error.
        app.apply(Action::Search("radiohead".into()));
        app.apply(Action::Search("radiohead".into()));
        app.handle(searched(1, Kind::Songs, Err("timed out".into())));
        assert_eq!(app.search.results[&Kind::Songs], Results::Loading);
        app.handle(searched(2, Kind::Songs, Ok(vec![song("Reckoner")])));
        assert_eq!(
            app.search.results[&Kind::Songs],
            Results::Loaded(vec![song("Reckoner")])
        );
    }

    #[test]
    fn each_tab_is_fetched_once_per_search() {
        let mut app = App::new(Backend::offline("offline"));
        app.apply(Action::Search("radiohead".into()));
        app.apply(Action::SearchKind(Kind::Albums));
        assert_eq!(app.search.kind, Kind::Albums);
        while app.backend.poll().is_some() {}
        app.handle(searched(1, Kind::Songs, Ok(vec![song("Reckoner")])));
        app.apply(Action::SearchKind(Kind::Songs));
        assert!(app.backend.poll().is_none(), "Songs was asked for again");
        assert_eq!(
            app.search.results[&Kind::Songs],
            Results::Loaded(vec![song("Reckoner")])
        );
        // A new search starts every tab over.
        app.apply(Action::Search("bjork".into()));
        assert_eq!(app.search.results.len(), 1);
        assert_eq!(app.search.results[&Kind::Songs], Results::Loading);
    }

    #[test]
    fn typing_and_pressing_enter_asks_to_search() {
        let ctx = egui::Context::default();
        let mut search = Search {
            focus: FocusChange::Focus,
            ..Search::default()
        };
        let mut actions = Vec::new();
        let key = |pressed| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![],
            vec![egui::Event::Text("  radiohead ".into())],
            vec![key(true), key(false)],
        ] {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui::search::show(
                    ui,
                    &mut search,
                    &ArtworkCache::default(),
                    None,
                    &Palette::dark(),
                    &mut actions,
                )
            });
            output.textures_delta.clear();
        }
        assert_eq!(
            actions,
            [
                Action::Suggest("radiohead".into()),
                Action::Search("radiohead".into())
            ]
        );
    }

    #[test]
    fn suggestions_complete_the_search_from_keys_or_a_click() {
        let ctx = egui::Context::default();
        let mut app = App::new(Backend::offline("offline"));
        app.apply(Action::Open(Page::Search));
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            app.apply_actions();
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let answer = |app: &mut App, terms: &[&str]| {
            app.handle(Event::Suggested {
                request: app.search.suggestions.request,
                terms: terms.iter().map(|t| t.to_string()).collect(),
            });
        };
        app.search.focus = FocusChange::Focus;
        draw(&mut app, vec![]);
        draw(&mut app, vec![egui::Event::Text("ad".into())]);
        let asked = app.search.suggestions.request;
        assert!(asked > 0, "typing asks for suggestions");

        // An answer to an earlier request is dropped.
        app.handle(Event::Suggested {
            request: asked - 1,
            terms: vec!["old".into()],
        });
        assert!(app.search.suggestions.terms.is_empty());
        answer(&mut app, &["ado", "adele", "adore you"]);
        draw(&mut app, vec![]);

        // Shift+Down selects text, so the list leaves it alone.
        draw(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::ArrowDown,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::SHIFT,
            }],
        );
        assert_eq!(app.search.suggestions.highlight, None);
        // Presses in one frame all count, in order.
        draw(
            &mut app,
            vec![
                key(egui::Key::ArrowDown),
                key(egui::Key::ArrowDown),
                key(egui::Key::ArrowUp),
                key(egui::Key::ArrowDown),
            ],
        );
        assert_eq!(app.search.suggestions.highlight, Some(1));
        // Newer terms keep the picked one picked, wherever it moved.
        answer(&mut app, &["adele", "ado"]);
        draw(&mut app, vec![]);
        assert_eq!(app.search.suggestions.highlight, Some(0));
        // Keys in the frame an answer lands act on the terms on screen.
        answer(&mut app, &["ado", "adele", "adore you"]);
        // On screen, Down moves from "adele" to "ado"; the new list keeps
        // "ado" picked, now first.
        draw(&mut app, vec![key(egui::Key::ArrowDown)]);
        assert_eq!(app.search.suggestions.highlight, Some(0));
        // Arrows after Enter in one frame do not change what Enter searched.
        draw(
            &mut app,
            vec![key(egui::Key::Enter), key(egui::Key::ArrowDown)],
        );
        assert_eq!(app.search.query, "ado");
        app.search.focus = FocusChange::Focus;
        draw(&mut app, vec![]);
        draw(&mut app, vec![egui::Event::Text("x".into())]);
        answer(&mut app, &["ado", "adele", "adore you"]);
        draw(&mut app, vec![]);
        app.search.suggestions.highlight = None;

        // Down twice and Up once picks the second term; Enter searches it.
        draw(&mut app, vec![key(egui::Key::ArrowDown)]);
        draw(&mut app, vec![key(egui::Key::ArrowDown)]);
        draw(&mut app, vec![key(egui::Key::ArrowUp)]);
        assert_eq!(app.search.suggestions.highlight, Some(0));
        draw(&mut app, vec![key(egui::Key::ArrowDown)]);
        draw(&mut app, vec![key(egui::Key::Enter)]);
        assert_eq!(app.search.query, "adele");
        assert_eq!(app.search.typed, "adele");
        assert!(
            app.search.suggestions.terms.is_empty(),
            "a search closes them"
        );

        // Escape hides the list but keeps the field focused; typing shows it again.
        app.search.focus = FocusChange::Focus;
        draw(&mut app, vec![]);
        draw(&mut app, vec![egui::Event::Text("x".into())]);
        answer(&mut app, &["adelex"]);
        draw(&mut app, vec![]);
        draw(&mut app, vec![key(egui::Key::Escape)]);
        assert!(app.search.suggestions.hidden);
        assert!(
            ctx.memory(|m| m.focused()).is_some(),
            "the first Escape keeps the field focused"
        );
        draw(&mut app, vec![egui::Event::Text("y".into())]);
        assert!(!app.search.suggestions.hidden);

        // Focus moving onto a term, by Tab or a screen reader, keeps the list up.
        answer(&mut app, &["adelexy"]);
        draw(&mut app, vec![]);
        let row = app.search.suggestions.last_row_ids()[0];
        // Tab from the field moves into the list.
        draw(&mut app, vec![key(egui::Key::Tab)]);
        draw(&mut app, vec![]);
        assert_eq!(ctx.memory(|m| m.focused()), Some(row));
        assert!(app.search.suggestions.last_rect().is_some());
        app.search.focus = FocusChange::Focus;
        draw(&mut app, vec![]);

        // Clicking a term searches it, though the press takes focus off the field.
        answer(&mut app, &["adelexy", "something else"]);
        draw(&mut app, vec![]);
        let rect = app
            .search
            .suggestions
            .last_rect()
            .expect("the list is shown");
        let second = egui::pos2(rect.center().x, rect.top() + 6.0 + 24.0 + 12.0);
        draw(&mut app, vec![egui::Event::PointerMoved(second)]);
        draw(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: second,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        // Newer terms arriving mid-click wait, so the pressed row stays.
        answer(&mut app, &["completely new"]);
        draw(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: second,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.search.query, "something else");
    }

    #[test]
    fn clicking_a_sidebar_entry_asks_to_open_it() {
        let ctx = egui::Context::default();
        // Screen readers' view of the window tells us where "Search" is.
        ctx.enable_accesskit();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(240.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        // Draw one frame of the sidebar. There is no GPU here, so drop the
        // texture updates a renderer would upload.
        let draw = |events, actions: &mut Vec<Action>| {
            let auth = Auth::default();
            let palette = Palette::dark();
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::sidebar::show(
                    ui,
                    &Page::Home,
                    &auth,
                    &LibraryView::default(),
                    None,
                    &ArtworkCache::default(),
                    ThemeMode::Dark,
                    &palette,
                    actions,
                )
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Search"))
            .and_then(|(_, node)| node.bounds())
            .expect("the sidebar has a Search entry");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        assert!(actions.is_empty(), "drawing alone asks for nothing");

        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(at), button(true)],
            vec![button(false)],
        ] {
            draw(events, &mut actions);
        }
        assert_eq!(actions, [Action::Open(Page::Search)]);
    }

    #[test]
    fn sign_in_moves_through_code_and_drops_cancelled_answers() {
        let mut app = App::new(Backend::offline("offline"));
        app.apply(Action::StartSignIn);
        assert_eq!(app.page, Page::Library);
        assert_eq!(app.auth.status, AuthStatus::RequestingCode);
        // Drain the offline error so we can drive the real sequence.
        let _ = app.backend.poll();

        let code = DeviceCode {
            user_code: "ABCD-EFGH".into(),
        };
        app.handle(Event::SignInCode {
            attempt: 1,
            result: Ok(code.clone()),
        });
        assert_eq!(
            app.auth.status,
            AuthStatus::WaitingForCode {
                code: code.clone(),
                copied: false,
            }
        );

        app.apply(Action::CodeCopied);
        assert_eq!(
            app.auth.status,
            AuthStatus::WaitingForCode { code, copied: true }
        );

        // Cancel invalidates attempt 1; a late SignInApproved or SignInFinished
        // must not save or sign in.
        app.apply(Action::CancelSignIn);
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        app.handle(Event::SignInApproved { attempt: 1 });
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        app.handle(Event::SignInFinished {
            attempt: 1,
            result: Ok(()),
        });
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
    }

    #[test]
    fn startup_auth_check_blocks_sign_in_until_resolved() {
        let mut app = App::new(Backend::offline("offline"));
        app.check_auth();
        assert_eq!(app.auth.status, AuthStatus::Checking);

        // Explicit sign-in waits until startup validation finishes.
        app.apply(Action::StartSignIn);
        assert_eq!(app.auth.status, AuthStatus::Checking);
        assert_eq!(app.auth.attempt, 1);

        let checked = app.backend.poll().expect("startup check answers");
        app.handle(checked);
        assert_eq!(app.auth.status, AuthStatus::SignedOut);

        // Transient check error enters CheckFailed and can be retried without
        // forcing a fresh device-code flow.
        app.check_auth();
        let _ = app.backend.poll();
        app.handle(Event::AuthChecked {
            attempt: 2,
            result: Err("offline".into()),
        });
        assert_eq!(app.auth.status, AuthStatus::CheckFailed("offline".into()));

        app.apply(Action::RetryAuthCheck);
        assert_eq!(app.auth.status, AuthStatus::Checking);
        let _ = app.backend.poll();
        app.handle(Event::AuthChecked {
            attempt: 3,
            result: Ok(true),
        });
        assert!(app.auth.is_signed_in());
        while app.backend.poll().is_some() {}
        app.handle(Event::PremiumChecked {
            attempt: 3,
            request: app.auth.premium_request,
            result: Ok(true),
        });

        app.apply(Action::SignOut);
        assert_eq!(
            app.auth.status,
            AuthStatus::SigningOut {
                previous_premium: PremiumStatus::Premium,
            }
        );
        let event = app.backend.poll().expect("offline sign-out answers");
        app.handle(event);
        assert_eq!(
            app.auth.status,
            AuthStatus::SignedIn {
                premium: PremiumStatus::Premium,
                sign_out_error: Some("offline".into()),
            }
        );

        // If Google revoked the session but local cleanup failed, do not claim
        // SignedIn anymore; surface the failure in the signed-out view.
        app.apply(Action::SignOut);
        app.handle(Event::SignedOut {
            attempt: 5,
            outcome: SignOutOutcome::RevokedLocallyLeft("disk full".into()),
        });
        assert_eq!(app.auth.status, AuthStatus::Failed("disk full".into()));

        // A late AuthChecked after an explicit sign-out is ignored.
        app.handle(Event::AuthChecked {
            attempt: 3,
            result: Ok(true),
        });
        assert_eq!(app.auth.status, AuthStatus::Failed("disk full".into()));
    }

    #[test]
    fn clicking_sign_in_in_the_library_asks_to_start() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let auth = Auth::default();
        let palette = Palette::dark();
        let mut actions = Vec::new();
        let draw = |events, actions: &mut Vec<Action>| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::auth::show(ui, &auth, &palette, actions)
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Sign in with a code"))
            .and_then(|(_, node)| node.bounds())
            .expect("sign-in button is shown");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(at), button(true)],
            vec![button(false)],
        ] {
            draw(events, &mut actions);
        }
        assert_eq!(actions, [Action::StartSignIn]);
    }

    #[test]
    fn open_device_page_button_requests_fixed_google_device_url() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let auth = Auth {
            status: AuthStatus::WaitingForCode {
                code: DeviceCode {
                    user_code: "ABCD-EFGH".into(),
                },
                copied: false,
            },
            attempt: 1,
            premium_request: 0,
        };
        let palette = Palette::dark();
        let mut actions = Vec::new();
        let draw = |events, actions: &mut Vec<Action>| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::auth::show(ui, &auth, &palette, actions)
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Open google.com/device"))
            .and_then(|(_, node)| node.bounds())
            .expect("device URL button is shown");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            vec![egui::Event::PointerMoved(at), button(true)],
            &mut actions,
        );
        let released = draw(vec![button(false)], &mut actions);
        let opened = released.platform_output.commands.iter().any(|cmd| {
            matches!(
                cmd,
                egui::OutputCommand::OpenUrl(url)
                    if url.url == crate::backend::DEVICE_LOGIN_URL && url.new_tab
            )
        });
        assert!(opened, "clicking the button must open the fixed device URL");
    }

    #[test]
    fn same_frame_cancel_click_beats_sign_in_approved_and_keeps_prior_session() {
        let dir = std::path::PathBuf::from("target")
            .join("test-auth")
            .join(format!("same-frame-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("auth.json");
        let prior = r#"{"oauth_token":{"access_token":"a1","refresh_token":"ref-prior"}}"#;
        let replacement = r#"{"oauth_token":{"access_token":"b1","refresh_token":"ref-new"}}"#;
        std::fs::write(&auth_path, prior).unwrap();

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline_with_auth_path(
            "offline",
            auth_path.clone(),
        ));
        app.page = Page::Library;
        app.auth.attempt = 1;
        app.auth.status = AuthStatus::WaitingForCode {
            code: DeviceCode {
                user_code: "ABCD-EFGH".into(),
            },
            copied: false,
        };

        // The clock advances so animations (a shelf's scroll bar fading in)
        // finish, as they do in the running app.
        let now = std::cell::Cell::new(0.0_f64);
        let frame = |events: Vec<egui::Event>| {
            now.set(now.get() + 0.5);
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                time: Some(now.get()),
                events,
                ..Default::default()
            }
        };
        let draw = |app: &mut App, events| {
            let mut output = ctx.run_ui(frame(events), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        // Frame 1: locate the visible Cancel button and press the mouse on it.
        let drawn = draw(&mut app, vec![]);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Cancel"))
            .and_then(|(_, node)| node.bounds())
            .expect("Cancel button is shown");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(&mut app, vec![egui::Event::PointerMoved(at), button(true)]);

        // Before the mouse-release frame runs, Google approves attempt 1 and
        // queues SignInApproved on the backend channel.
        app.backend
            .stage_approved_for_test(1, replacement.to_string());

        // Frame 2: both SignInApproved and the Cancel click release arrive in
        // the same frame. Cancel must win and leave the prior session intact.
        draw(&mut app, vec![button(false)]);
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        drop(app);
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), prior);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_release_followed_by_search_shortcut_and_text_still_beats_approval() {
        let dir = std::path::PathBuf::from("target")
            .join("test-auth")
            .join(format!("cancel-then-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("auth.json");
        let prior = r#"{"oauth_token":{"access_token":"a1","refresh_token":"ref-prior"}}"#;
        let replacement = r#"{"oauth_token":{"access_token":"b1","refresh_token":"ref-new"}}"#;
        std::fs::write(&auth_path, prior).unwrap();

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline_with_auth_path(
            "offline",
            auth_path.clone(),
        ));
        app.page = Page::Library;
        app.auth.attempt = 1;
        app.auth.status = AuthStatus::WaitingForCode {
            code: DeviceCode {
                user_code: "ABCD-EFGH".into(),
            },
            copied: false,
        };

        // The clock advances so animations (a shelf's scroll bar fading in)
        // finish, as they do in the running app.
        let now = std::cell::Cell::new(0.0_f64);
        let frame = |events: Vec<egui::Event>| {
            now.set(now.get() + 0.5);
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                time: Some(now.get()),
                events,
                ..Default::default()
            }
        };
        let draw = |app: &mut App, events| {
            let mut output = ctx.run_ui(frame(events), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        let drawn = draw(&mut app, vec![]);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Cancel"))
            .and_then(|(_, node)| node.bounds())
            .expect("Cancel button is shown");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(&mut app, vec![egui::Event::PointerMoved(at), button(true)]);

        app.backend
            .stage_approved_for_test(1, replacement.to_string());

        // Release Cancel, then press Cmd+2 and type `q` in the same frame.
        draw(
            &mut app,
            vec![
                button(false),
                egui::Event::Key {
                    key: egui::Key::Num2,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
                egui::Event::Text("q".into()),
            ],
        );
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert_eq!(app.search.typed, "q");
        drop(app);
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), prior);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_detail_pages_tracks_history_drops_stale_answers_and_caches_hits() {
        use crate::backend::{AlbumDetail, Detail, TrackRow};

        let mut app = App::new(Backend::offline("offline"));
        let album_a = Page::detail(DetailKind::Album, "A".into(), "In Rainbows".into());
        let album_b = Page::detail(DetailKind::Album, "B".into(), "OK Computer".into());

        app.apply(Action::Open(album_a.clone()));
        assert_eq!(app.page, album_a);
        assert_eq!(app.detail.current, Some(DetailLoad::Loading));
        assert_eq!(app.back, [Page::Home]);
        // Drain offline answer from request 1.
        let _ = app.backend.poll();

        // Navigate to B before A arrives: A's late response (request 1) is
        // ignored and never replaces B.
        app.apply(Action::Open(album_b.clone()));
        let _ = app.backend.poll();
        let loaded_a = Detail::Album(AlbumDetail {
            id: "A".into(),
            title: "In Rainbows".into(),
            subtitle: "Album · 2007".into(),
            artwork: None,
            artists: vec![],
            description: None,
            tracks: vec![TrackRow {
                id: "t1".into(),
                number: Some(1),
                title: "15 Step".into(),
                subtitle: String::new(),
                length: Some("3:57".into()),
                duration_secs: Some(237),
                artwork: None,
                artists: Vec::new(),
                album: None,
            }],
        });
        app.handle(Event::DetailLoaded {
            request: 1,
            kind: DetailKind::Album,
            id: "A".into(),
            result: Ok(loaded_a),
        });
        assert_eq!(app.detail.current, Some(DetailLoad::Loading));

        let loaded_b = Detail::Album(AlbumDetail {
            id: "B".into(),
            title: "OK Computer".into(),
            subtitle: "Album · 1997".into(),
            artwork: None,
            artists: vec![],
            description: None,
            tracks: vec![],
        });
        app.handle(Event::DetailLoaded {
            request: 2,
            kind: DetailKind::Album,
            id: "B".into(),
            result: Ok(loaded_b.clone()),
        });
        assert_eq!(
            app.detail.current,
            Some(DetailLoad::Loaded(loaded_b.clone()))
        );

        // GoBack returns to A (not cached yet -> fetches), then GoForward
        // returns to B immediately from cache with no backend request.
        app.apply(Action::GoBack);
        assert_eq!(app.page, album_a);
        assert!(app.backend.poll().is_some());
        app.apply(Action::GoForward);
        assert_eq!(app.page, album_b);
        assert_eq!(app.detail.current, Some(DetailLoad::Loaded(loaded_b)));
        assert!(
            app.backend.poll().is_none(),
            "cached detail page should open without refetching"
        );
    }

    #[test]
    fn clicking_an_album_title_text_in_search_opens_its_detail_page() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        // Use Yumu's real theme so label selection behavior matches the app.
        theme::apply(&ctx, &palette);
        ctx.enable_accesskit();
        let mut search = Search {
            typed: "radiohead".into(),
            query: "radiohead".into(),
            id: 1,
            kind: Kind::Albums,
            results: std::collections::HashMap::from([(
                Kind::Albums,
                Results::Loaded(vec![Row {
                    id: "MPREb_1".into(),
                    title: "In Rainbows".into(),
                    subtitle: "Album · Radiohead · 2007".into(),
                    length: None,
                    duration_secs: None,
                    artwork: None,
                    artists: Vec::new(),
                    album: None,
                }]),
            )]),
            focus: FocusChange::Keep,
            suggestions: Default::default(),
        };
        let mut actions = Vec::new();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let draw = |search: &mut Search, events, actions: &mut Vec<Action>| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::search::show(
                    ui,
                    search,
                    &ArtworkCache::default(),
                    None,
                    &palette,
                    actions,
                )
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(&mut search, vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("In Rainbows"))
            .and_then(|(_, node)| node.bounds())
            .expect("album row is exposed by title");
        // Click directly on the rendered title text near the left of the row,
        // not the trailing empty space.
        let at = egui::pos2((bounds.x0 + 20.0) as f32, (bounds.y0 + 14.0) as f32);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &mut search,
            vec![egui::Event::PointerMoved(at), button(true)],
            &mut actions,
        );
        draw(&mut search, vec![button(false)], &mut actions);
        assert_eq!(
            actions,
            [Action::Open(Page::detail(
                DetailKind::Album,
                "MPREb_1".into(),
                "In Rainbows".into()
            ))]
        );
    }

    #[test]
    fn playlist_pagination_appends_second_page_and_updates_cache() {
        use crate::backend::{PlaylistContinuation, PlaylistDetail, PlaylistPage, TrackRow};
        use rustypipe::model::paginator::ContinuationEndpoint;

        let mut app = App::new(Backend::offline("offline"));
        let playlist_page = Page::detail(DetailKind::Playlist, "PL1".into(), "Mix".into());
        app.apply(Action::Open(playlist_page.clone()));
        let _ = app.backend.poll();

        let page1 = Detail::Playlist(PlaylistDetail {
            id: "PL1".into(),
            title: "Mix".into(),
            subtitle: "Playlist · 2 songs".into(),
            artwork: None,
            description: None,
            tracks: vec![TrackRow {
                id: "t1".into(),
                number: None,
                title: "First".into(),
                subtitle: "Artist".into(),
                length: Some("3:00".into()),
                duration_secs: Some(180),
                artwork: None,
                artists: Vec::new(),
                album: None,
            }],
            next_page: Some(PlaylistContinuation::RustyPipe {
                ctoken: "tok2".into(),
                endpoint: ContinuationEndpoint::MusicBrowse,
                visitor_data: None,
            }),
        });
        app.handle(Event::DetailLoaded {
            request: 1,
            kind: DetailKind::Playlist,
            id: "PL1".into(),
            result: Ok(page1),
        });

        app.apply(Action::LoadMorePlaylist);
        assert!(app.detail.loading_more);
        let _ = app.backend.poll();
        app.handle(Event::PlaylistMoreLoaded {
            request: app.detail.more_request,
            id: "PL1".into(),
            result: Ok(PlaylistPage {
                tracks: vec![TrackRow {
                    id: "t2".into(),
                    number: None,
                    title: "Second".into(),
                    subtitle: "Artist".into(),
                    length: Some("4:00".into()),
                    duration_secs: Some(240),
                    artwork: None,
                    artists: Vec::new(),
                    album: None,
                }],
                next_page: None,
            }),
        });
        assert!(!app.detail.loading_more);

        // Navigating away and back returns both pages from cache with no refetch.
        app.apply(Action::GoBack);
        app.apply(Action::GoForward);
        assert!(app.backend.poll().is_none());
        match &app.detail.current {
            Some(DetailLoad::Loaded(Detail::Playlist(p))) => {
                assert_eq!(p.tracks.len(), 2);
                assert_eq!(p.tracks[0].title, "First");
                assert_eq!(p.tracks[1].title, "Second");
                assert!(p.next_page.is_none());
            }
            other => panic!("expected 2-page cached playlist, got {other:?}"),
        }
    }

    #[test]
    fn redirected_artist_is_cached_under_its_requested_id() {
        use crate::backend::ArtistDetail;

        let mut app = App::new(Backend::offline("offline"));
        let artist_page = Page::detail(DetailKind::Artist, "old_id".into(), "Radiohead".into());
        app.apply(Action::Open(artist_page.clone()));
        let _ = app.backend.poll();

        let redirected = Detail::Artist(ArtistDetail {
            id: "canonical_id".into(),
            name: "Radiohead".into(),
            subtitle: "Artist".into(),
            artwork: None,
            description: None,
            top_songs: vec![],
            albums: vec![],
            playlists: vec![],
            similar_artists: vec![],
        });
        app.handle(Event::DetailLoaded {
            request: 1,
            kind: DetailKind::Artist,
            id: "old_id".into(),
            result: Ok(redirected.clone()),
        });

        app.apply(Action::GoBack);
        app.apply(Action::GoForward);
        assert!(
            app.backend.poll().is_none(),
            "revisiting redirected artist must hit cache"
        );
        assert_eq!(app.detail.current, Some(DetailLoad::Loaded(redirected)));
    }

    #[test]
    fn tabbing_past_the_viewport_scrolls_the_focused_row_into_view() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        theme::apply(&ctx, &palette);
        ctx.enable_accesskit();

        let rows: Vec<Row> = (1..=15)
            .map(|i| Row {
                id: format!("id-{i}"),
                title: format!("Album {i}"),
                subtitle: "Artist".into(),
                length: None,
                duration_secs: None,
                artwork: None,
                artists: Vec::new(),
                album: None,
            })
            .collect();
        let mut search = Search {
            typed: "albums".into(),
            query: "albums".into(),
            id: 1,
            kind: Kind::Albums,
            results: std::collections::HashMap::from([(Kind::Albums, Results::Loaded(rows))]),
            focus: FocusChange::Keep,
            suggestions: Default::default(),
        };
        let viewport_h = 400.0_f32;
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(480.0, viewport_h),
            )),
            events,
            ..Default::default()
        };
        let tab = || {
            vec![
                egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let mut actions = Vec::new();
        let mut draw = |events| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui::search::show(
                        ui,
                        &mut search,
                        &ArtworkCache::default(),
                        None,
                        &palette,
                        &mut actions,
                    );
                });
            });
            output.textures_delta.clear();
            output
        };

        // Initial layout frame, then tab past the search box, 4 tabs, and down
        // to the 10th album (well below the 260px viewport).
        draw(vec![]);
        draw(vec![]);
        for _ in 0..16 {
            // Frame 1: Tab moves focus at end of pass; Frame 2: newly focused
            // row calls scroll_to_me_animation; Frame 3: ScrollArea applies the
            // new offset.
            draw(tab());
            draw(vec![]);
            let settled = draw(vec![]);
            let focused_bounds = settled
                .platform_output
                .accesskit_update
                .as_ref()
                .and_then(|u| {
                    let focus = u.focus;
                    u.nodes
                        .iter()
                        .find(|(id, _)| *id == focus)
                        .map(|(_, node)| (node.label().map(str::to_string), node.bounds()))
                });
            if let Some((Some(label), Some(bounds))) = focused_bounds
                && label == "Album 10"
            {
                assert!(
                    bounds.y1 <= f64::from(viewport_h) + 1.0 && bounds.y0 >= 0.0,
                    "focused off-screen row must scroll into viewport: {bounds:?}"
                );
                return;
            }
        }
        panic!("never reached Album 10 via Tab");
    }

    #[test]
    fn tabbing_to_load_more_in_a_long_playlist_scrolls_it_into_view() {
        use crate::backend::{PlaylistContinuation, PlaylistDetail, TrackRow};
        use rustypipe::model::paginator::ContinuationEndpoint;

        let ctx = egui::Context::default();
        let palette = Palette::dark();
        theme::apply(&ctx, &palette);
        ctx.enable_accesskit();

        let tracks: Vec<TrackRow> = (1..=100)
            .map(|i| TrackRow {
                id: format!("t-{i}"),
                number: None,
                title: format!("Track {i}"),
                subtitle: "Artist".into(),
                length: Some("3:30".into()),
                duration_secs: Some(210),
                artwork: None,
                artists: Vec::new(),
                album: None,
            })
            .collect();
        let mut view = DetailView::default();
        view.current = Some(DetailLoad::Loaded(Detail::Playlist(PlaylistDetail {
            id: "PL100".into(),
            title: "Big Playlist".into(),
            subtitle: "Playlist · 200 songs".into(),
            artwork: None,
            description: None,
            tracks,
            next_page: Some(PlaylistContinuation::RustyPipe {
                ctoken: "next".into(),
                endpoint: ContinuationEndpoint::MusicBrowse,
                visitor_data: None,
            }),
        })));

        let viewport_h = 480.0_f32;
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, viewport_h),
            )),
            events,
            ..Default::default()
        };
        let tab = vec![
            egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let mut actions = Vec::new();
        let mut draw = |events| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui::detail::show(
                        ui,
                        DetailTarget {
                            kind: DetailKind::Playlist,
                            id: "PL100",
                            fallback_title: "Big Playlist",
                            playing_id: None,
                        },
                        &view,
                        &ArtworkCache::default(),
                        &palette,
                        &mut actions,
                    );
                });
            });
            output.textures_delta.clear();
            output
        };

        draw(vec![]);
        draw(vec![]);
        // First Tab focuses the header's Play button; second Tab moves past
        // all 100 tracks straight to "Load more songs".
        draw(tab.clone());
        draw(vec![]);
        draw(tab);
        draw(vec![]);
        let settled = draw(vec![]);
        let tree = settled
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let focused = tree
            .nodes
            .iter()
            .find(|(id, _)| *id == tree.focus)
            .map(|(_, node)| (node.label(), node.bounds()))
            .expect("Load more button should gain focus");
        assert_eq!(focused.0, Some("Load more songs"));
        let bounds = focused.1.expect("button has bounds");
        assert!(
            bounds.y1 <= f64::from(viewport_h) + 1.0 && bounds.y0 >= 0.0,
            "Load more button must scroll into viewport: {bounds:?}"
        );
    }

    #[test]
    fn reaching_the_end_of_a_playlist_loads_the_next_page() {
        use crate::backend::{PlaylistContinuation, PlaylistDetail, TrackRow};

        let palette = Palette::dark();
        let playlist = |songs: usize, more_error: Option<&str>| {
            let tracks = (1..=songs)
                .map(|i| TrackRow {
                    id: format!("t-{i}"),
                    number: None,
                    title: format!("Track {i}"),
                    subtitle: "Artist".into(),
                    length: Some("3:30".into()),
                    duration_secs: Some(210),
                    artwork: None,
                    artists: Vec::new(),
                    album: None,
                })
                .collect();
            let mut view = DetailView::default();
            view.more_error = more_error.map(Into::into);
            view.current = Some(DetailLoad::Loaded(Detail::Playlist(PlaylistDetail {
                id: "VLLM".into(),
                title: "Liked Music".into(),
                subtitle: "Auto playlist".into(),
                artwork: None,
                description: None,
                tracks,
                next_page: Some(PlaylistContinuation::TvBrowse {
                    token: "next".into(),
                }),
            })));
            view
        };
        // Draws one frame of the page and returns what it asked for.
        let asked = |view: &DetailView| {
            let ctx = egui::Context::default();
            theme::apply(&ctx, &palette);
            let mut actions = Vec::new();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640.0, 480.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui::detail::show(
                        ui,
                        DetailTarget {
                            kind: DetailKind::Playlist,
                            id: "VLLM",
                            fallback_title: "Liked Music",
                            playing_id: None,
                        },
                        view,
                        &ArtworkCache::default(),
                        &palette,
                        &mut actions,
                    );
                });
            });
            output.textures_delta.clear();
            actions
        };
        assert_eq!(asked(&playlist(2, None)), [Action::LoadMorePlaylist]);
        assert!(
            asked(&playlist(100, None)).is_empty(),
            "the end of a long list is not on screen yet"
        );
        assert!(
            asked(&playlist(2, Some("Could not load more songs."))).is_empty(),
            "after an error the page waits for Retry"
        );
    }

    #[test]
    fn focused_search_field_paints_a_readable_focus_border_in_both_themes() {
        for palette in [Palette::dark(), Palette::light()] {
            let ctx = egui::Context::default();
            theme::apply(&ctx, &palette);
            let mut search = Search {
                focus: FocusChange::Focus,
                ..Search::default()
            };
            let mut actions = Vec::new();
            let frame = || egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640.0, 480.0),
                )),
                ..Default::default()
            };
            // Frame 1 requests focus; frame 2 draws the focused search field.
            let artwork = ArtworkCache::default();
            let mut first = ctx.run_ui(frame(), |ui| {
                ui::search::show(ui, &mut search, &artwork, None, &palette, &mut actions);
            });
            first.textures_delta.clear();
            let mut second = ctx.run_ui(frame(), |ui| {
                ui::search::show(ui, &mut search, &artwork, None, &palette, &mut actions);
            });
            second.textures_delta.clear();

            let has_focus_border = second.shapes.iter().any(|clipped| {
                matches!(
                    &clipped.shape,
                    egui::Shape::Rect(rect)
                        if rect.stroke.color == palette.text && rect.stroke.width >= 1.5
                )
            });
            assert!(
                has_focus_border,
                "focused search field must paint a readable focus outline (dark={})",
                palette.dark
            );
        }
    }

    #[test]
    fn toggling_theme_in_the_sidebar_switches_between_dark_and_light() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);

        let frame = |events: Vec<egui::Event>, system_theme| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            system_theme: Some(system_theme),
            events,
            ..Default::default()
        };
        let draw = |app: &mut App, events, system_theme| {
            let mut output = ctx.run_ui(frame(events, system_theme), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };
        let has_fill = |output: &egui::FullOutput, fill: egui::Color32| {
            output.shapes.iter().any(
                |clipped| matches!(&clipped.shape, egui::Shape::Rect(rect) if rect.fill == fill),
            )
        };
        let click_button =
            |app: &mut App, label: &str, system_theme: egui::Theme| -> egui::FullOutput {
                let drawn = draw(app, vec![], system_theme);
                let tree = drawn
                    .platform_output
                    .accesskit_update
                    .expect("accesskit is on");
                let bounds = tree
                    .nodes
                    .iter()
                    .find(|(_, node)| node.label() == Some(label))
                    .and_then(|(_, node)| node.bounds())
                    .unwrap_or_else(|| panic!("{label:?} button is shown"));
                let at = egui::pos2(
                    ((bounds.x0 + bounds.x1) / 2.0) as f32,
                    ((bounds.y0 + bounds.y1) / 2.0) as f32,
                );
                let button = |pressed| egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                draw(
                    app,
                    vec![egui::Event::PointerMoved(at), button(true)],
                    system_theme,
                );
                draw(app, vec![button(false)], system_theme)
            };

        // Dark -> Light while OS reports Dark.
        // The toggle is in the Settings menu.
        click_button(&mut app, "Settings", egui::Theme::Dark);
        let clicked_to_light = click_button(&mut app, "Light theme", egui::Theme::Dark);
        assert_eq!(app.theme, ThemeMode::Light);
        assert_eq!(
            clicked_to_light.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            std::time::Duration::ZERO,
            "switching to light theme must request an immediate repaint"
        );
        let light_frame = draw(&mut app, vec![], egui::Theme::Dark);
        assert!(
            ctx.repaint_causes()
                .iter()
                .any(|c| c.file.ends_with("app.rs")),
            "the theme switch itself must request a repaint"
        );
        assert!(!ctx.global_style().visuals.dark_mode);
        assert!(has_fill(&light_frame, Palette::light().panel));
        assert!(has_fill(&light_frame, Palette::light().window));

        // Light -> Dark while OS reports Light.
        click_button(&mut app, "Settings", egui::Theme::Light);
        let clicked_to_dark = click_button(&mut app, "Dark theme", egui::Theme::Light);
        assert_eq!(app.theme, ThemeMode::Dark);
        assert_eq!(
            clicked_to_dark.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            std::time::Duration::ZERO,
            "switching to dark theme must request an immediate repaint"
        );
        let dark_frame = draw(&mut app, vec![], egui::Theme::Light);
        assert!(
            ctx.repaint_causes()
                .iter()
                .any(|c| c.file.ends_with("app.rs")),
            "the theme switch itself must request a repaint"
        );
        assert!(ctx.global_style().visuals.dark_mode);
        assert!(has_fill(&dark_frame, Palette::dark().panel));
        assert!(has_fill(&dark_frame, Palette::dark().window));
    }

    #[test]
    fn the_settings_menu_opens_and_closes_from_the_keyboard() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
                .platform_output
                .accesskit_update
                .expect("accesskit is on")
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let node = |tree: &egui::accesskit::TreeUpdate, label: &str| {
            tree.nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .map(|(id, node)| (*id, node.clone()))
        };
        let focused_label = |tree: &egui::accesskit::TreeUpdate| {
            tree.nodes
                .iter()
                .find(|(id, _)| *id == tree.focus)
                .and_then(|(_, node)| node.label().map(str::to_string))
        };

        let tree = draw(&mut app, vec![]);
        let (settings, closed) = node(&tree, "Settings").expect("Settings is shown");
        assert_eq!(closed.is_expanded(), Some(false));
        assert!(
            node(&tree, "Light theme").is_none(),
            "the menu starts closed"
        );

        // Focus Settings and press Enter: the menu opens with its first item
        // focused, and Settings reports it is expanded.
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: settings,
                    data: None,
                },
            )],
        );
        draw(&mut app, vec![key(egui::Key::Enter)]);
        let tree = draw(&mut app, vec![]);
        assert_eq!(focused_label(&tree).as_deref(), Some("Light theme"));
        let (_, open) = node(&tree, "Settings").expect("Settings is shown");
        assert_eq!(open.is_expanded(), Some(true));

        // Escape closes it and puts focus back on Settings.
        draw(&mut app, vec![key(egui::Key::Escape)]);
        let tree = draw(&mut app, vec![]);
        assert!(
            node(&tree, "Light theme").is_none(),
            "Escape closes the menu"
        );
        assert_eq!(focused_label(&tree).as_deref(), Some("Settings"));
        let (_, closed) = node(&tree, "Settings").expect("Settings is shown");
        assert_eq!(closed.is_expanded(), Some(false));

        // Choosing an item with Enter applies it and closes the menu, with
        // focus back on Settings.
        let theme_before = app.theme;
        draw(&mut app, vec![key(egui::Key::Enter)]);
        let tree = draw(&mut app, vec![]);
        assert_eq!(focused_label(&tree).as_deref(), Some("Light theme"));
        draw(&mut app, vec![key(egui::Key::Enter)]);
        let tree = draw(&mut app, vec![]);
        assert_ne!(
            app.theme, theme_before,
            "Enter on the item toggles the theme"
        );
        assert!(
            node(&tree, "Dark theme").is_none() && node(&tree, "Light theme").is_none(),
            "choosing an item closes the menu"
        );
        assert_eq!(focused_label(&tree).as_deref(), Some("Settings"));
        let (_, closed) = node(&tree, "Settings").expect("Settings is shown");
        assert_eq!(closed.is_expanded(), Some(false));
    }

    #[test]
    fn keyboard_shortcuts_navigate_focus_search_and_respect_text_editing() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);

        let key_press = |modifiers: egui::Modifiers, key: egui::Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        // The clock advances so animations (a shelf's scroll bar fading in)
        // finish, as they do in the running app.
        let now = std::cell::Cell::new(0.0_f64);
        let frame = |events: Vec<egui::Event>| {
            now.set(now.get() + 0.5);
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                time: Some(now.get()),
                events,
                ..Default::default()
            }
        };
        // The theme toggle below lives in the Settings menu; holding the menu
        // open keeps it on screen as the always-present control these checks
        // click alongside keyboard input.
        let draw = |app: &mut App, events| {
            egui::Popup::open_id(&ctx, crate::ui::sidebar::settings_menu_id());
            let mut output = ctx.run_ui(frame(events), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        // Initial layout frame on Home.
        draw(&mut app, vec![]);
        assert_eq!(app.page, Page::Home);

        // Shift+/ (`?`) must NOT open Search.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::SHIFT, egui::Key::Slash)],
        );
        assert_eq!(app.page, Page::Home);

        // Plain `/` opens Search, focuses the field on the same frame, drops
        // the trigger `/`, and keeps text typed right after it in the same frame.
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::NONE, egui::Key::Slash),
                egui::Event::Text("/".into()),
                egui::Event::Text("r".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert!(ctx.text_edit_focused(), "search field should be focused");
        assert_eq!(
            app.search.typed, "r",
            "trigger `/` must not leak and same-frame text must not be dropped"
        );

        // While editing text, `/` types normally and Alt+Left does NOT go back.
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::NONE, egui::Key::Slash),
                egui::Event::Text("/".into()),
                key_press(egui::Modifiers::ALT, egui::Key::ArrowLeft),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert_eq!(app.search.typed, "r/");

        // Cmd+3 opens Library even while editing text, and Cmd+[ / Cmd+] move
        // through history.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num3)],
        );
        assert_eq!(app.page, Page::Library);
        assert!(!ctx.text_edit_focused());

        // Alt+Left goes back to Search, Alt+Right goes forward to Library.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::ALT, egui::Key::ArrowLeft)],
        );
        assert_eq!(app.page, Page::Search);
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::ALT, egui::Key::ArrowRight)],
        );
        assert_eq!(app.page, Page::Library);

        // Multiple shortcuts in one frame run in event order without collapsing:
        // two rapid Back presses move from Library -> Search -> Home.
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
                key_press(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
            ],
        );
        assert_eq!(app.page, Page::Home);

        // Cmd+] moves forward, and Cmd+3 followed by Cmd+1 in one frame ends on
        // Home rather than reordering 1 before 3.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::CloseBracket)],
        );
        assert_eq!(app.page, Page::Search);
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::Num3),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
            ],
        );
        assert_eq!(app.page, Page::Home);

        // Cmd+Ctrl+F (macOS fullscreen) must NOT open Search.
        draw(
            &mut app,
            vec![key_press(
                egui::Modifiers::MAC_CMD | egui::Modifiers::COMMAND | egui::Modifiers::CTRL,
                egui::Key::F,
            )],
        );
        assert_eq!(app.page, Page::Home);

        // Cmd+K opens Search, and text arriving on the immediately following
        // frame (with no intervening empty frame) is not dropped.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::K)],
        );
        assert_eq!(app.page, Page::Search);
        assert!(ctx.text_edit_focused());
        draw(&mut app, vec![egui::Event::Text("a".into())]);
        assert_eq!(app.search.typed, "a");

        // Opening Search via a post-draw action (like clicking the sidebar)
        // also accepts text on the very first Search frame.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.actions.push(Action::Open(Page::Search));
        app.apply_actions();
        draw(&mut app, vec![egui::Event::Text("b".into())]);
        assert_eq!(app.search.typed, "ab");

        // From Home, earlier keys/text before Cmd+K in the same frame (such as
        // Enter or stray printable text) must NOT leak into Search, while text
        // after Cmd+K is kept.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
                egui::Event::Text("x".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::K),
                egui::Event::Text("z".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert!(ctx.text_edit_focused());
        assert_eq!(
            app.search.typed, "z",
            "pre-shortcut Enter and text must not leak into the newly focused search field"
        );
        assert!(
            app.search.query.is_empty(),
            "pre-shortcut Enter must not submit a search"
        );

        // From a focused Search field, Cmd+[ followed by `/` in one frame goes
        // back (clearing focus) and lets `/` reopen Search, matching separate
        // frames. Mouse Extra1 followed by `/` behaves the same way.
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
                key_press(egui::Modifiers::NONE, egui::Key::Slash),
                egui::Event::Text("/".into()),
                egui::Event::Text("m".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert!(ctx.text_edit_focused());
        assert_eq!(app.search.typed, "zm");

        // From focused Search, text typed BEFORE `Cmd+[` is preserved when `/`
        // refocuses Search in the same frame, while text typed while unfocused
        // on Home (`x`) is dropped.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                egui::Event::Text("a".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
                egui::Event::Text("x".into()),
                key_press(egui::Modifiers::NONE, egui::Key::Slash),
                egui::Event::Text("/".into()),
                egui::Event::Text("b".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert!(ctx.text_edit_focused());
        assert_eq!(app.search.typed, "ab");

        // A same-frame history round trip preserves text typed BEFORE `Cmd+[`,
        // drops text and Enter pressed on Home, leaves Search unfocused, and
        // does not submit the draft.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                egui::Event::Text("a".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
                egui::Event::Text("x".into()),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
                key_press(egui::Modifiers::COMMAND, egui::Key::CloseBracket),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert!(
            !ctx.text_edit_focused(),
            "returning to Search via history must not keep focus"
        );
        assert_eq!(
            app.search.typed, "a",
            "text typed before Back is kept and text typed on Home is dropped"
        );
        assert!(
            app.search.query.is_empty(),
            "Enter pressed on Home must not submit Search"
        );

        // Pressing Enter on the very next frame while Search is still unfocused
        // must NOT submit the draft either.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::NONE, egui::Key::Enter)],
        );
        assert!(
            app.search.query.is_empty(),
            "unfocused Enter on the next frame must not submit Search"
        );

        // From Home, Cmd+K -> type `a` -> Cmd+[ -> Cmd+] in one frame preserves
        // `a` typed while focused and ends on unfocused Search.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::K),
                egui::Event::Text("a".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::OpenBracket),
                key_press(egui::Modifiers::COMMAND, egui::Key::CloseBracket),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert!(!ctx.text_edit_focused());
        assert_eq!(
            app.search.typed, "a",
            "text entered after Search gained focus must survive a same-frame history round trip"
        );

        // From Home, Cmd+K -> type `a` -> Enter in one frame submits `a`.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        app.search.query.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::K),
                egui::Event::Text("a".into()),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert_eq!(
            app.search.query, "a",
            "same-frame Cmd+K + text + Enter must submit the query"
        );
        app.search.query.clear();

        // Typing into focused Search and pressing Cmd+1 in the same frame
        // preserves the new text, lands on Home unfocused, and drops any text
        // typed after Cmd+1.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::F),
                egui::Event::Text("old".into()),
            ],
        );
        assert!(ctx.text_edit_focused());
        assert_eq!(app.search.typed, "old");
        draw(
            &mut app,
            vec![
                egui::Event::Text("!".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                egui::Event::Text("x".into()),
            ],
        );
        assert_eq!(app.page, Page::Home);
        assert!(!ctx.text_edit_focused());
        assert_eq!(
            app.search.typed, "old!",
            "text typed into focused Search before Cmd+1 must be preserved"
        );

        // From Home, Cmd+K -> type `hi` -> Cmd+1 in one frame also preserves
        // `hi` and ends on unfocused Home.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::K),
                egui::Event::Text("hi".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
            ],
        );
        assert_eq!(app.page, Page::Home);
        assert!(!ctx.text_edit_focused());
        assert_eq!(app.search.typed, "hi");

        // Opening Search via a post-draw action (like clicking the sidebar)
        // followed on the very next frame by `Text("h")` and `Cmd+1` preserves
        // `h` before switching to Home.
        app.search.typed.clear();
        app.actions.push(Action::Open(Page::Search));
        app.apply_actions();
        draw(
            &mut app,
            vec![
                egui::Event::Text("h".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
            ],
        );
        assert_eq!(app.page, Page::Home);
        assert!(!ctx.text_edit_focused());
        assert_eq!(
            app.search.typed, "h",
            "first-frame text after opening Search from the sidebar must survive Cmd+1"
        );

        // With Search focused, typing `!`, pressing Cmd+1, and clicking Library
        // in the sidebar on the same frame keeps `!` and lets the later click
        // win over the deferred Cmd+1.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::F)],
        );
        assert!(ctx.text_edit_focused());
        let drawn = draw(&mut app, vec![]);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let node_info = |label: &str| {
            let (id, node) = tree
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .unwrap_or_else(|| panic!("{label:?} sidebar button is shown"));
            let bounds = node.bounds().expect("sidebar button has bounds");
            let center = egui::pos2(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            );
            (*id, center)
        };
        let (library_id, library_pos) = node_info("Library");
        let (_, search_pos) = node_info("Search");
        draw(
            &mut app,
            vec![
                egui::Event::Text("!".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                egui::Event::PointerMoved(library_pos),
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            app.page,
            Page::Library,
            "a sidebar click later in the frame must win over deferred Cmd+1"
        );
        assert_eq!(app.search.typed, "!");

        // Same with clicking the currently-active Search sidebar button after
        // `[Text("!"), Cmd+1]`: keeps `!` and stays on Search instead of Home.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::F)],
        );
        assert!(ctx.text_edit_focused());
        draw(
            &mut app,
            vec![
                egui::Event::Text("!".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                egui::Event::PointerMoved(search_pos),
                egui::Event::PointerButton {
                    pos: search_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: search_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            app.page,
            Page::Search,
            "clicking Search after deferred Cmd+1 must keep Search active"
        );
        assert_eq!(app.search.typed, "!");

        // AccessKit activation of Library after `[Text("!"), Cmd+1]` also wins
        // over the earlier deferred Cmd+1.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::F)],
        );
        assert!(ctx.text_edit_focused());
        draw(
            &mut app,
            vec![
                egui::Event::Text("!".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: library_id,
                    data: None,
                }),
            ],
        );
        assert_eq!(
            app.page,
            Page::Library,
            "a later AccessKit activation must win over deferred Cmd+1"
        );
        assert_eq!(app.search.typed, "!");

        // Reversed order: typing `!`, clicking Library, and then pressing Cmd+1
        // in the same frame keeps `!` and lets the later Cmd+1 win over Library.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::F)],
        );
        assert!(ctx.text_edit_focused());
        draw(
            &mut app,
            vec![
                egui::Event::Text("!".into()),
                egui::Event::PointerMoved(library_pos),
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                // An orphan primary release after Cmd+1 (e.g. a secondary touch
                // lifting with no preceding press) must not reorder the click.
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            app.page,
            Page::Home,
            "a later Cmd+1 must win over an earlier sidebar click even with an orphan release"
        );
        assert!(!ctx.text_edit_focused());
        assert_eq!(app.search.typed, "!");

        // Without focused search text, clicking Library and then pressing Cmd+2
        // in the same frame lets the later Cmd+2 win over Library.
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(library_pos),
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
            ],
        );
        assert_eq!(
            app.page,
            Page::Search,
            "a later Cmd+2 must win over an earlier sidebar click even without focused text"
        );

        // Same with text typed right after Cmd+2 in the same frame: Search wins,
        // Library is in Back history, and the typed text is delivered on the
        // immediate repaint frame.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(library_pos),
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
                egui::Event::Text("q".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert_eq!(app.back.last(), Some(&Page::Library));
        // Repaint frame processes the queued post-click Search text.
        draw(&mut app, vec![]);
        assert_eq!(app.search.typed, "q");

        // From Home, clicking Search and typing `/` in the same frame opens
        // Search and keeps `/` as typed query text (not consumed as a shortcut).
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(search_pos),
                egui::Event::PointerButton {
                    pos: search_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: search_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::NONE, egui::Key::Slash),
                egui::Event::Text("/".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert_eq!(
            app.search.typed, "/",
            "`/` typed right after clicking Search in the same frame must not be dropped"
        );

        // From Home with an existing Search draft, `[Click(Search), Cmd+A,
        // Text("x")]` in one frame preserves Select All alongside `x` so the
        // existing draft is replaced instead of appended to.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed = "draft".into();
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(search_pos),
                egui::Event::PointerButton {
                    pos: search_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: search_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::COMMAND, egui::Key::A),
                egui::Event::Text("x".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert_eq!(
            app.search.typed, "x",
            "Cmd+A after clicking Search must select and replace the existing draft"
        );

        // From Home, `[click Library, Cmd+2, Text("q"), Cmd+1]` followed on the
        // repaint frame by `Cmd+2`: the older carried `Cmd+1` runs BEFORE the
        // newer `Cmd+2`, so Search ends active with `q` preserved.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(library_pos),
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
                egui::Event::Text("q".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
            ],
        );
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num2)],
        );
        assert_eq!(
            app.page,
            Page::Search,
            "a newer Cmd+2 on the repaint frame must win over the carried Cmd+1"
        );
        assert_eq!(app.search.typed, "q");

        // Same carried leave followed on the repaint frame by `/` AND an
        // AccessKit click on the theme toggle: the carried Cmd+1 leaves Search
        // first, then `/` reopens Search with `q` preserved (not `q/`) and the
        // theme toggle still applies.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        let theme_before_carried_click = app.theme;
        let theme_id_for_carried = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Light theme"))
            .map(|(id, _)| *id)
            .expect("Light theme toggle is shown");
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(library_pos),
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: library_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
                egui::Event::Text("q".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
            ],
        );
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::NONE, egui::Key::Slash),
                egui::Event::Text("/".into()),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: theme_id_for_carried,
                    data: None,
                }),
            ],
        );
        assert_eq!(
            app.page,
            Page::Search,
            "`/` after a carried Cmd+1 must reopen Search even when the repaint frame also clicks"
        );
        assert_eq!(
            app.search.typed, "q",
            "`/` after a carried Cmd+1 must not type `/` into the Search draft"
        );
        assert_ne!(app.theme, theme_before_carried_click);
        // Restore dark theme so the next test finds "Light theme".
        app.apply(Action::ToggleTheme);
        draw(&mut app, vec![]);

        // With the Library button focused on Home, an AccessKit click on the
        // theme toggle followed by Enter in the same frame toggles the theme
        // AND replays Enter to activate the focused Library button.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        let initial_theme = app.theme;
        let home_tree = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let theme_id = home_tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Light theme"))
            .map(|(id, _)| *id)
            .expect("Light theme toggle is shown");
        // Focus the Library sidebar button via AccessKit, then send AccessKit
        // Click(Light theme) + Enter in the same frame.
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: library_id,
                    data: None,
                },
            )],
        );
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: theme_id,
                    data: None,
                }),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
                egui::Event::Text("x".into()),
            ],
        );
        assert_ne!(app.theme, initial_theme, "theme toggle must still apply");
        assert_eq!(
            app.page,
            Page::Library,
            "Enter after an AccessKit click must activate the focused button even when Text follows"
        );

        // `Shift+Enter` and `Backspace, Enter` after an AccessKit theme click
        // must also activate the focused Library button.
        for extra_events in [
            vec![key_press(egui::Modifiers::SHIFT, egui::Key::Enter)],
            vec![
                key_press(egui::Modifiers::NONE, egui::Key::Backspace),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        ] {
            draw(
                &mut app,
                vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
            );
            assert_eq!(app.page, Page::Home);
            let toggle_label = if app.theme == ThemeMode::Dark {
                "Light theme"
            } else {
                "Dark theme"
            };
            let toggle_id = draw(&mut app, vec![])
                .platform_output
                .accesskit_update
                .expect("accesskit is on")
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(toggle_label))
                .map(|(id, _)| *id)
                .expect("theme toggle is shown");
            draw(
                &mut app,
                vec![egui::Event::AccessKitActionRequest(
                    egui::accesskit::ActionRequest {
                        action: egui::accesskit::Action::Focus,
                        target_tree: egui::accesskit::TreeId::ROOT,
                        target_node: library_id,
                        data: None,
                    },
                )],
            );
            let theme_before = app.theme;
            let mut events = vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: toggle_id,
                    data: None,
                },
            )];
            events.extend(extra_events);
            draw(&mut app, events);
            assert_ne!(app.theme, theme_before);
            assert_eq!(
                app.page,
                Page::Library,
                "Shift+Enter and Backspace+Enter after an AccessKit click must activate Library"
            );
        }

        // Same `[AccessKit Click(Dark theme), Enter]` with Library focused,
        // followed on the next frame by `[Cmd+1, AccessKit Click(Light theme)]`:
        // Enter runs on frame 1, then frame 2 ends on Home with the theme toggled.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        let dark_theme_id = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Dark theme"))
            .map(|(id, _)| *id)
            .expect("Dark theme toggle is shown");
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: library_id,
                    data: None,
                },
            )],
        );
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: dark_theme_id,
                    data: None,
                }),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        );
        assert_eq!(app.page, Page::Library);
        let theme_before_f2 = app.theme;
        let light_theme_id = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Light theme"))
            .map(|(id, _)| *id)
            .expect("Light theme toggle is shown");
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: light_theme_id,
                    data: None,
                }),
            ],
        );
        assert_eq!(
            app.page,
            Page::Home,
            "Cmd+1 + theme click on the next frame must end on Home"
        );
        assert_ne!(app.theme, theme_before_f2);

        // From Home with an empty draft, `[theme click, Cmd+2, Text("q")]`
        // followed on the repaint frame by `[Text("x"), AccessKit Click(Library)]`
        // appends `x` before leaving for Library, keeping `qx` in the draft.
        app.search.typed.clear();
        let next_theme_id = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Dark theme"))
            .map(|(id, _)| *id)
            .expect("Dark theme toggle is shown");
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: next_theme_id,
                    data: None,
                }),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
                egui::Event::Text("q".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        draw(
            &mut app,
            vec![
                egui::Event::Text("x".into()),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: library_id,
                    data: None,
                }),
            ],
        );
        assert_eq!(app.page, Page::Library);
        assert_eq!(
            app.search.typed, "qx",
            "typing before a click on the repaint frame must preserve both q and x"
        );

        // On Search with the Library sidebar button focused (not the search
        // field), `[AccessKit Click(theme), Enter]` toggles the theme and
        // activates Library on the same frame.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num2)],
        );
        assert_eq!(app.page, Page::Search);
        let search_theme_label = if app.theme == ThemeMode::Dark {
            "Light theme"
        } else {
            "Dark theme"
        };
        let search_tree = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let search_theme_id = search_tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(search_theme_label))
            .map(|(id, _)| *id)
            .expect("theme toggle is shown");
        let search_btn_id = search_tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Search"))
            .map(|(id, _)| *id)
            .expect("Search sidebar button is shown");
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: library_id,
                    data: None,
                },
            )],
        );
        assert!(!ctx.text_edit_focused());
        let theme_before_search_enter = app.theme;
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_theme_id,
                    data: None,
                }),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        );
        assert_ne!(app.theme, theme_before_search_enter);
        assert_eq!(
            app.page,
            Page::Library,
            "Enter after a theme click must activate a focused sidebar button even while on Search"
        );

        // From Home with an empty draft, `[Cmd+2, AccessKit Click(Search),
        // Text("x")]` must not duplicate `x`, and `[Cmd+2, AccessKit
        // Click(Library), Text("x")]` must not leak `x` into Search.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_btn_id,
                    data: None,
                }),
                egui::Event::Text("x".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert_eq!(
            app.search.typed, "x",
            "Cmd+2 before a Search click must not duplicate post-click text"
        );

        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: library_id,
                    data: None,
                }),
                egui::Event::Text("x".into()),
            ],
        );
        assert_eq!(app.page, Page::Library);
        draw(&mut app, vec![]);
        assert!(
            app.search.typed.is_empty(),
            "text after clicking Library must not leak into Search opened earlier in the frame"
        );

        // From Home, `[Cmd+2, Text("a"), Cmd+1, AccessKit Click(Library),
        // Text("x")]` preserves `a`, keeps the Library click intact (never
        // truncated away), drops `x`, and ends on Library instead of Home.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);
        app.search.typed.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::Num2),
                egui::Event::Text("a".into()),
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: library_id,
                    data: None,
                }),
                egui::Event::Text("x".into()),
            ],
        );
        assert_eq!(
            app.page,
            Page::Library,
            "removing mirrored post-click events must never delete the AccessKit click"
        );
        assert_eq!(app.search.typed, "a");

        // On Search with a nonempty draft and the Search sidebar button focused
        // (not the text field), `[AccessKit Click(theme), Enter]` toggles the
        // theme and focuses the search field without replaying Enter to submit
        // the existing draft.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num2)],
        );
        app.search.typed = "radiohead".into();
        app.search.query.clear();
        let toggle_label = if app.theme == ThemeMode::Dark {
            "Light theme"
        } else {
            "Dark theme"
        };
        let toggle_id = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(toggle_label))
            .map(|(id, _)| *id)
            .expect("theme toggle is shown");
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_btn_id,
                    data: None,
                },
            )],
        );
        assert!(!ctx.text_edit_focused());
        let theme_before_submit_check = app.theme;
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: toggle_id,
                    data: None,
                }),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        );
        assert_ne!(app.theme, theme_before_submit_check);
        assert_eq!(app.page, Page::Search);
        // Repaint frame focuses the search field without submitting the draft.
        draw(&mut app, vec![]);
        assert!(ctx.text_edit_focused());
        assert!(
            app.search.query.is_empty(),
            "Enter that activated the Search sidebar button must not also submit the draft"
        );

        // With Library's Sign-in button focused, `[Cmd+1, AccessKit
        // Click(Search), Enter]` leaves Library before drawing (so the Sign-in
        // button does not draw or handle Enter); Enter must still be replayed
        // into Search and submit the draft.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num3)],
        );
        app.auth.status = AuthStatus::SignedOut;
        let lib_tree = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let sign_in_id = lib_tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Sign in with a code"))
            .map(|(id, _)| *id)
            .expect("Library Sign in with a code button is shown");
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: sign_in_id,
                    data: None,
                },
            )],
        );
        app.search.typed = "radiohead".into();
        app.search.query.clear();
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::Num1),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_btn_id,
                    data: None,
                }),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        );
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert_eq!(
            app.search.query, "radiohead",
            "stale focus from a previous page must not drop a valid post-click Enter"
        );

        // Starting on Home with no focus, `[AccessKit Click(theme),
        // Focus(Search), Enter]` lets the Search sidebar button gain focus and
        // handle Enter during drawing; Enter must not ALSO replay to submit.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        if let Some(focused) = ctx.memory(|memory| memory.focused()) {
            ctx.memory_mut(|memory| memory.surrender_focus(focused));
        }
        app.search.typed = "radiohead".into();
        app.search.query.clear();
        let home_toggle_label = if app.theme == ThemeMode::Dark {
            "Light theme"
        } else {
            "Dark theme"
        };
        let home_toggle_id = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(home_toggle_label))
            .map(|(id, _)| *id)
            .expect("theme toggle is shown");
        assert!(ctx.memory(|memory| memory.focused()).is_none());
        let theme_before_focus_enter = app.theme;
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: home_toggle_id,
                    data: None,
                }),
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_btn_id,
                    data: None,
                }),
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        );
        assert_ne!(app.theme, theme_before_focus_enter);
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert!(ctx.text_edit_focused());
        assert!(
            app.search.query.is_empty(),
            "Enter handled by a button focused in the same frame must not replay to submit Search"
        );

        // On Home with the Search sidebar button focused and an unsent draft,
        // releasing a pointer click on the theme toggle and pressing Enter in
        // the same frame toggles the theme and opens Search without also
        // replaying Enter to submit the draft (even though the pointer click
        // clears Search button focus after Enter activates it).
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        app.search.typed = "radiohead".into();
        app.search.query.clear();
        let ptr_toggle_label = if app.theme == ThemeMode::Dark {
            "Light theme"
        } else {
            "Dark theme"
        };
        let ptr_tree = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let ptr_toggle_bounds = ptr_tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(ptr_toggle_label))
            .and_then(|(_, node)| node.bounds())
            .expect("theme toggle is shown");
        let ptr_toggle_pos = egui::pos2(
            ((ptr_toggle_bounds.x0 + ptr_toggle_bounds.x1) / 2.0) as f32,
            ((ptr_toggle_bounds.y0 + ptr_toggle_bounds.y1) / 2.0) as f32,
        );
        let theme_before_ptr_enter = app.theme;
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_btn_id,
                    data: None,
                }),
                egui::Event::PointerMoved(ptr_toggle_pos),
                egui::Event::PointerButton {
                    pos: ptr_toggle_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: ptr_toggle_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::NONE, egui::Key::Enter),
            ],
        );
        assert_ne!(app.theme, theme_before_ptr_enter);
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert!(ctx.text_edit_focused());
        assert!(
            app.search.query.is_empty(),
            "Enter that activated Search alongside a pointer theme click must not submit the draft"
        );

        // Same with Space + `Text(" ")`: Space opens Search and its paired
        // `Text(" ")` must not be inserted into the Search draft.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        app.search.typed = "radiohead".into();
        let space_toggle_label = if app.theme == ThemeMode::Dark {
            "Light theme"
        } else {
            "Dark theme"
        };
        let space_toggle_bounds = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(space_toggle_label))
            .and_then(|(_, node)| node.bounds())
            .expect("theme toggle is shown");
        let space_toggle_pos = egui::pos2(
            ((space_toggle_bounds.x0 + space_toggle_bounds.x1) / 2.0) as f32,
            ((space_toggle_bounds.y0 + space_toggle_bounds.y1) / 2.0) as f32,
        );
        let theme_before_space = app.theme;
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_btn_id,
                    data: None,
                }),
                egui::Event::PointerMoved(space_toggle_pos),
                egui::Event::PointerButton {
                    pos: space_toggle_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: space_toggle_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::NONE, egui::Key::Space),
                egui::Event::Text(" ".into()),
            ],
        );
        assert_ne!(app.theme, theme_before_space);
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert_eq!(
            app.search.typed, "radiohead",
            "Space activation paired with Text(\" \") must not edit the Search draft"
        );

        // A Space press that emits no text (such as Ctrl+Space) followed by
        // `Text("x") -> Text(" ")` must preserve the later standalone space.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        app.search.typed.clear();
        let ctrl_space_toggle_label = if app.theme == ThemeMode::Dark {
            "Light theme"
        } else {
            "Dark theme"
        };
        let ctrl_space_toggle_bounds = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(ctrl_space_toggle_label))
            .and_then(|(_, node)| node.bounds())
            .expect("theme toggle is shown");
        let ctrl_space_toggle_pos = egui::pos2(
            ((ctrl_space_toggle_bounds.x0 + ctrl_space_toggle_bounds.x1) / 2.0) as f32,
            ((ctrl_space_toggle_bounds.y0 + ctrl_space_toggle_bounds.y1) / 2.0) as f32,
        );
        draw(
            &mut app,
            vec![
                egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: search_btn_id,
                    data: None,
                }),
                egui::Event::PointerMoved(ctrl_space_toggle_pos),
                egui::Event::PointerButton {
                    pos: ctrl_space_toggle_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: ctrl_space_toggle_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::CTRL, egui::Key::Space),
                egui::Event::Text("x".into()),
                egui::Event::Text(" ".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        draw(&mut app, vec![]);
        assert_eq!(
            app.search.typed, "x ",
            "a Space press without paired text must not discard a later standalone space"
        );

        // Return to Home so the next section starts from a known page.
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        assert_eq!(app.page, Page::Home);

        // Refocus via Cmd+F, clear draft, and check same-frame Extra1 + `/`.
        app.search.typed.clear();
        draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::F)],
        );
        assert!(ctx.text_edit_focused());
        draw(
            &mut app,
            vec![
                egui::Event::PointerButton {
                    pos: egui::pos2(100.0, 100.0),
                    button: egui::PointerButton::Extra1,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                key_press(egui::Modifiers::NONE, egui::Key::Slash),
                egui::Event::Text("/".into()),
                egui::Event::Text("n".into()),
            ],
        );
        assert_eq!(app.page, Page::Search);
        assert!(ctx.text_edit_focused());
        assert_eq!(app.search.typed, "n");

        // Surrendering focus while on Search, then pressing Cmd+F refocuses the field.
        if let Some(focused) = ctx.memory(|memory| memory.focused()) {
            ctx.memory_mut(|memory| memory.surrender_focus(focused));
        }
        draw(&mut app, vec![]);
        assert!(!ctx.text_edit_focused());
        draw(
            &mut app,
            vec![
                key_press(egui::Modifiers::COMMAND, egui::Key::F),
                egui::Event::Text("c".into()),
            ],
        );
        assert!(ctx.text_edit_focused());
        assert_eq!(app.search.typed, "nc");

        // Mouse Extra1 / Extra2 navigate back and forward.
        draw(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: egui::pos2(100.0, 100.0),
                button: egui::PointerButton::Extra1,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.page, Page::Home);
        draw(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: egui::pos2(100.0, 100.0),
                button: egui::PointerButton::Extra2,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.page, Page::Search);

        // Idle frames settle with no scheduled repaint.
        draw(&mut app, vec![]);
        let settled = draw(&mut app, vec![]);
        assert_eq!(
            settled.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            std::time::Duration::MAX,
            "settled frame should not schedule idle repaints"
        );

        // Cmd+Shift+Q must NOT close the window; Cmd+W closes it.
        let shift_q = draw(
            &mut app,
            vec![key_press(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::Q,
            )],
        );
        assert!(
            !shift_q.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .contains(&egui::ViewportCommand::Close)
        );
        let cmd_w = draw(
            &mut app,
            vec![key_press(egui::Modifiers::COMMAND, egui::Key::W)],
        );
        assert!(
            cmd_w.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .contains(&egui::ViewportCommand::Close)
        );
    }

    #[test]
    fn home_loads_drops_stale_answers_opens_details_and_settles_idle() {
        use crate::backend::HomeFeed;

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);

        // The clock advances so animations (a shelf's scroll bar fading in)
        // finish, as they do in the running app.
        let now = std::cell::Cell::new(0.0_f64);
        let frame = |events: Vec<egui::Event>| {
            now.set(now.get() + 0.5);
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    // Tall enough for all three shelves of cards.
                    egui::vec2(900.0, 1000.0),
                )),
                time: Some(now.get()),
                events,
                ..Default::default()
            }
        };
        let draw = |app: &mut App, events| {
            let mut output = ctx.run_ui(frame(events), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        // Starting a load enters Loading and settles with no idle repaints.
        app.load_home();
        assert_eq!(app.home.request, 1);
        assert_eq!(app.home.state, HomeLoad::Loading);
        let offline_err = app.backend.poll().expect("offline answer queued");
        draw(&mut app, vec![]);
        draw(&mut app, vec![]);
        let loading_settled = draw(&mut app, vec![]);
        assert_eq!(
            loading_settled.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            std::time::Duration::MAX,
            "Home loading state must cost 0% idle CPU"
        );

        // Apply the error, then click Retry (request 2).
        app.handle(offline_err);
        assert!(matches!(app.home.state, HomeLoad::Failed(_)));
        let retry_bounds = draw(&mut app, vec![])
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Retry"))
            .and_then(|(_, node)| node.bounds())
            .expect("Retry button is shown");
        let retry_pos = egui::pos2(
            ((retry_bounds.x0 + retry_bounds.x1) / 2.0) as f32,
            ((retry_bounds.y0 + retry_bounds.y1) / 2.0) as f32,
        );
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(retry_pos),
                egui::Event::PointerButton {
                    pos: retry_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: retry_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(app.home.request, 2);
        assert_eq!(app.home.state, HomeLoad::Loading);
        let _ = app.backend.poll();

        // A stale response for request 1 is ignored.
        app.handle(Event::HomeLoaded {
            request: 1,
            result: Ok(HomeFeed::default()),
        });
        assert_eq!(app.home.state, HomeLoad::Loading);

        // Request 2 loads sections for albums, artists, and playlists.
        let feed = HomeFeed {
            new_releases: vec![Row {
                id: "MPREb_1".into(),
                title: "In Rainbows".into(),
                subtitle: "Radiohead · 2007".into(),
                length: None,
                duration_secs: None,
                artwork: None,
                artists: Vec::new(),
                album: None,
            }],
            top_artists: vec![Row {
                id: "UC_1".into(),
                title: "Radiohead".into(),
                subtitle: "10M monthly audience".into(),
                length: None,
                duration_secs: None,
                artwork: None,
                artists: Vec::new(),
                album: None,
            }],
            charts: vec![Row {
                id: "PL_1".into(),
                title: "Top 100 Songs".into(),
                subtitle: "YouTube Music".into(),
                length: None,
                duration_secs: None,
                artwork: None,
                artists: Vec::new(),
                album: None,
            }],
        };
        app.handle(Event::HomeLoaded {
            request: 2,
            result: Ok(feed),
        });
        assert!(matches!(app.home.state, HomeLoad::Loaded(_)));

        // Loaded Home settles with 0 scheduled repaints.
        draw(&mut app, vec![]);
        draw(&mut app, vec![]);
        let loaded_settled = draw(&mut app, vec![]);
        assert_eq!(
            loaded_settled.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            std::time::Duration::MAX,
            "loaded Home must settle with 0% idle CPU (causes: {:?})",
            ctx.repaint_causes()
        );

        // Clicking an album row opens its Album detail page, and going Back
        // returns to Home without refetching.
        let tree = loaded_settled
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let click_label = |app: &mut App, needle: &str| {
            let bounds = tree
                .nodes
                .iter()
                .find(|(_, node)| node.label().is_some_and(|l| l.contains(needle)))
                .and_then(|(_, node)| node.bounds())
                .unwrap_or_else(|| panic!("{needle:?} row is shown"));
            let pos = egui::pos2(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            );
            draw(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        };
        click_label(&mut app, "In Rainbows");
        assert_eq!(
            app.page,
            Page::detail(DetailKind::Album, "MPREb_1".into(), "In Rainbows".into())
        );
        let _ = app.backend.poll();
        app.apply(Action::GoBack);
        assert_eq!(app.page, Page::Home);
        assert!(
            app.backend.poll().is_none(),
            "returning to Home must not refetch already-loaded sections"
        );
        draw(&mut app, vec![]);

        click_label(&mut app, "Top 100 Songs");
        assert_eq!(
            app.page,
            Page::detail(DetailKind::Playlist, "PL_1".into(), "Top 100 Songs".into())
        );
    }

    #[test]
    fn tabbing_into_a_lower_shelf_scrolls_the_focused_card_into_view() {
        use crate::backend::HomeFeed;

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        let shelf = |prefix: &str| -> Vec<Row> {
            (1..=3)
                .map(|i| Row {
                    id: format!("{prefix}{i}"),
                    title: format!("{prefix} card {i}"),
                    subtitle: "Artist".into(),
                    length: None,
                    duration_secs: None,
                    artwork: None,
                    artists: Vec::new(),
                    album: None,
                })
                .collect()
        };
        app.home.state = HomeLoad::Loaded(HomeFeed {
            new_releases: shelf("Album"),
            top_artists: shelf("Artist"),
            charts: shelf("Chart"),
        });

        // A short window: only the first shelf fits.
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 420.0));
        let mut now = 0.0_f64;
        let mut draw = |app: &mut App, events: Vec<egui::Event>| {
            now += 0.5;
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(now),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };
        let tab = egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        draw(&mut app, vec![]);

        // Tab until a Charts card has focus, then let the scroll settle.
        let mut reached = false;
        for _ in 0..40 {
            draw(&mut app, vec![tab.clone()]);
            let mut out = draw(&mut app, vec![]);
            for _ in 0..4 {
                out = draw(&mut app, vec![]);
            }
            let tree = out
                .platform_output
                .accesskit_update
                .expect("accesskit is on");
            let focused = tree
                .nodes
                .iter()
                .find(|(id, _)| *id == tree.focus)
                .map(|(_, node)| node);
            if let Some(node) = focused
                && node.label().is_some_and(|l| l.starts_with("Chart card"))
            {
                let bounds = node.bounds().expect("card has bounds");
                assert!(
                    bounds.y0 >= 0.0 && bounds.y1 as f32 <= screen.bottom(),
                    "focused card must be on screen, got {bounds:?}"
                );
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab reaches the Charts shelf");
    }

    #[test]
    fn the_transport_buttons_share_one_centre_line() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        let mut tree = None;
        for _ in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 700.0),
                    )),
                    ..Default::default()
                },
                |ui| app.draw_frame(ui),
            );
            out.textures_delta.clear();
            tree = out.platform_output.accesskit_update;
        }
        let tree = tree.expect("accesskit is on");
        let centre = |label: &str| {
            let b = tree
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .and_then(|(_, node)| node.bounds())
                .unwrap_or_else(|| panic!("{label} is shown"));
            ((b.y0 + b.y1) / 2.0, (b.x0 + b.x1) / 2.0)
        };
        let (prev, play, next) = (centre("Prev"), centre("Play"), centre("Next"));
        assert!((prev.0 - play.0).abs() < 0.5, "{prev:?} {play:?}");
        assert!((next.0 - play.0).abs() < 0.5, "{next:?} {play:?}");
        assert!(prev.1 < play.1 && play.1 < next.1);
    }

    #[test]
    fn scrolling_home_does_not_scroll_search_results() {
        use crate::backend::HomeFeed;

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);

        let albums: Vec<Row> = (1..=20)
            .map(|i| Row {
                id: format!("A{i}"),
                title: if i == 1 {
                    "First Home Album".into()
                } else {
                    format!("Home Album {i}")
                },
                subtitle: "Artist".into(),
                length: None,
                duration_secs: None,
                artwork: None,
                artists: Vec::new(),
                album: None,
            })
            .collect();
        // Three shelves of cards, so Home is taller than the window.
        app.home.state = HomeLoad::Loaded(HomeFeed {
            new_releases: albums.clone(),
            top_artists: albums.clone(),
            charts: albums,
        });
        app.search.query = "radiohead".into();
        app.search.kind = Kind::Albums;
        let search_albums: Vec<Row> = (1..=20)
            .map(|i| Row {
                id: format!("SA{i}"),
                title: if i == 1 {
                    "First Search Album".into()
                } else {
                    format!("Search Album {i}")
                },
                subtitle: "Radiohead".into(),
                length: None,
                duration_secs: None,
                artwork: None,
                artists: Vec::new(),
                album: None,
            })
            .collect();
        app.search
            .results
            .insert(Kind::Albums, Results::Loaded(search_albums));

        let mut now = 0.0_f64;
        let mut draw = |app: &mut App, events: Vec<egui::Event>| {
            now += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 480.0),
                )),
                time: Some(now),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        // Measure First Search Album's initial y position on Search.
        app.page = Page::Search;
        draw(&mut app, vec![]);
        let initial_search = draw(&mut app, vec![]);
        let search_top = |output: &egui::FullOutput| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .expect("accesskit is on")
                .nodes
                .iter()
                .find(|(_, node)| {
                    node.label()
                        .is_some_and(|l| l.contains("First Search Album"))
                })
                .and_then(|(_, node)| node.bounds())
                .expect("First Search Album is rendered")
                .y0
        };
        let initial_search_y = search_top(&initial_search);

        // Switch to Home and scroll well down the list.
        app.page = Page::Home;
        let home_initial = draw(&mut app, vec![]);
        let home_album_y0 = home_initial
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label().is_some_and(|l| l.contains("First Home Album")))
            .and_then(|(_, node)| node.bounds())
            .expect("First Home Album is shown")
            .y0;
        let over_home = egui::pos2(450.0, 240.0);
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(over_home),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -320.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        // Let Home finish applying the wheel delta before switching pages.
        let mut home_scrolled = draw(&mut app, vec![]);
        for _ in 0..8 {
            home_scrolled = draw(&mut app, vec![]);
        }
        let home_album_y1 = home_scrolled
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label().is_some_and(|l| l.contains("First Home Album")))
            .and_then(|(_, node)| node.bounds())
            .expect("First Home Album still exists")
            .y0;
        assert!(
            home_album_y1 < home_album_y0 - 100.0,
            "Home should have scrolled down"
        );

        // Reopen Search: Search Album 1 must still sit at its top position.
        app.page = Page::Search;
        draw(&mut app, vec![]);
        let reopened_search = draw(&mut app, vec![]);
        let reopened_search_y = search_top(&reopened_search);
        assert!(
            (reopened_search_y - initial_search_y).abs() < 1.0,
            "scrolling Home must not move Search's scroll position (was {initial_search_y}, now {reopened_search_y})"
        );
    }

    #[test]
    fn toggling_theme_persists_latest_choice_for_next_launch() {
        let dir =
            std::env::temp_dir().join(format!("yumu-app-settings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");

        {
            let backend = Backend::offline_with_settings_path("offline", path.clone());
            let loaded = Settings::load_from(&path);
            let mut app =
                App::with_settings(backend, PlayerController::noop(loaded.volume), loaded);
            assert_eq!(app.theme, ThemeMode::Dark);
            // Rapid toggles coalesce off the UI thread and persist the final choice.
            app.apply(Action::ToggleTheme);
            app.apply(Action::ToggleTheme);
            app.apply(Action::ToggleTheme);
            assert_eq!(app.theme, ThemeMode::Light);
            // Dropping App flushes the pending atomic write before exit.
        }

        let reloaded = Settings::load_from(&path);
        assert_eq!(reloaded.theme, ThemeMode::Light);
        let next_app = App::with_settings(
            Backend::offline("offline"),
            PlayerController::noop(reloaded.volume),
            reloaded,
        );
        assert_eq!(next_app.theme, ThemeMode::Light);
        assert_eq!(next_app.palette, Palette::light());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn visible_artwork_requests_deduplicate_upload_and_settle_idle() {
        use crate::backend::{ArtworkKey, DecodedImage, HomeFeed};
        use crate::ui::artwork::HEADER_ART_PX;

        let ctx = egui::Context::default();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);

        let shared_url = "https://cdn.example/shared.jpg".to_string();
        let mut albums = vec![
            Row {
                id: "A1".into(),
                title: "First".into(),
                subtitle: "Artist".into(),
                length: None,
                duration_secs: None,
                artwork: Some(shared_url.clone()),
                artists: Vec::new(),
                album: None,
            },
            Row {
                id: "A2".into(),
                title: "Second".into(),
                subtitle: "Artist".into(),
                length: None,
                duration_secs: None,
                artwork: Some(shared_url.clone()),
                artists: Vec::new(),
                album: None,
            },
        ];
        for i in 3..=30 {
            albums.push(Row {
                id: format!("A{i}"),
                title: format!("Album {i}"),
                subtitle: "Artist".into(),
                length: None,
                duration_secs: None,
                artwork: Some(format!("https://cdn.example/offscreen-{i}.jpg")),
                artists: Vec::new(),
                album: None,
            });
        }
        app.home.state = HomeLoad::Loaded(HomeFeed {
            new_releases: albums,
            top_artists: vec![],
            charts: vec![],
        });

        let mut now = 0.0_f64;
        let mut draw = |app: &mut App| {
            now += 0.5;
            let input = egui::RawInput {
                time: Some(now),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 320.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        // Frame 1 requests visible rows only (not row 30) and deduplicates shared_url.
        draw(&mut app);
        let mut events = Vec::new();
        while let Some(ev) = app.backend.poll() {
            events.push(ev);
        }
        let shared_key = ArtworkKey {
            url: shared_url,
            target_px: HEADER_ART_PX,
        };
        let offscreen_key = ArtworkKey {
            url: "https://cdn.example/offscreen-30.jpg".into(),
            target_px: HEADER_ART_PX,
        };
        assert_eq!(
            events
                .iter()
                .filter(|ev| matches!(ev, Event::ArtworkLoaded { key, .. } if key == &shared_key))
                .count(),
            1,
            "duplicate visible artwork URLs must trigger only one backend request"
        );
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, Event::ArtworkLoaded { key, .. } if key == &offscreen_key)),
            "off-screen rows must not request artwork before scrolling into view"
        );

        // Stage the shared cover with real decoded RGBA pixels (and mark the
        // other offline responses failed), then draw so the visible row
        // confirms and uploads the texture and settles to 0% idle CPU.
        for ev in events {
            if let Event::ArtworkLoaded {
                generation,
                key,
                image,
            } = ev
            {
                let payload = if key == shared_key {
                    Some(DecodedImage {
                        size: [4, 4],
                        rgba: vec![255; 64],
                    })
                } else {
                    image
                };
                app.handle(Event::ArtworkLoaded {
                    generation,
                    key,
                    image: payload,
                });
            }
        }
        assert!(
            app.artwork.get(&shared_key).is_none(),
            "decoded artwork stays staged until a draw confirms visibility"
        );

        // First draw confirms visibility and uploads; subsequent draws paint
        // the texture and let egui's ScrollArea finish its initial layout pass.
        draw(&mut app);
        assert!(app.artwork.get(&shared_key).is_some());
        draw(&mut app);
        draw(&mut app);
        let settled = draw(&mut app);
        assert_eq!(
            settled.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            std::time::Duration::MAX,
            "loaded artwork must settle with 0% idle CPU (causes: {:?})",
            ctx.repaint_causes()
        );
    }

    #[test]
    fn artwork_arriving_after_navigation_is_discarded_without_uploading() {
        use crate::backend::{ArtworkKey, DecodedImage, HomeFeed};
        use crate::ui::artwork::{HEADER_ART_PX, ROW_ART_PX};

        let ctx = egui::Context::default();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);

        let url = "https://cdn.example/home-only.jpg".to_string();
        let key = ArtworkKey {
            url: url.clone(),
            target_px: HEADER_ART_PX,
        };
        app.home.state = HomeLoad::Loaded(HomeFeed {
            new_releases: vec![Row {
                id: "A1".into(),
                title: "Home Album".into(),
                subtitle: "Artist".into(),
                length: None,
                duration_secs: None,
                artwork: Some(url),
                artists: Vec::new(),
                album: None,
            }],
            top_artists: vec![],
            charts: vec![],
        });

        let draw = |app: &mut App| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 480.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        // Frame 1 on Home starts the in-flight artwork request.
        draw(&mut app);
        while app.backend.poll().is_some() {}

        // User navigates away to Library before the artwork arrives.
        app.apply(Action::Open(Page::Library));
        app.handle(Event::ArtworkLoaded {
            generation: app.artwork.generation(),
            key: key.clone(),
            image: Some(DecodedImage {
                size: [4, 4],
                rgba: vec![255; 64],
            }),
        });

        // Drawing Library must discard the off-page cover without uploading it.
        draw(&mut app);
        assert!(
            app.artwork.get(&key).is_none(),
            "navigated-away cover must not upload a texture"
        );
        assert!(
            !app.artwork.is_staged(&key),
            "unseen staged cover must be discarded at the end of the frame"
        );
        assert!(
            app.artwork.should_request(&key),
            "discarded cover can be requested again if the user returns to Home"
        );

        // Same-frame content replacement without changing `self.page` (e.g.
        // clicking the Albums tab on Search while a Songs cover finishes) must
        // also discard the outgoing cover instead of uploading it.
        ctx.enable_accesskit();
        let song_url = "https://cdn.example/song-cover.jpg".to_string();
        // Search song rows use list-row covers, not Home's card size.
        let song_key = ArtworkKey {
            url: song_url.clone(),
            target_px: ROW_ART_PX,
        };
        app.page = Page::Search;
        app.search.query = "radiohead".into();
        app.search.id = 1;
        app.search.kind = Kind::Songs;
        app.search.results.insert(
            Kind::Songs,
            Results::Loaded(vec![Row {
                id: "S1".into(),
                title: "Reckoner".into(),
                subtitle: "Radiohead".into(),
                length: Some("4:50".into()),
                duration_secs: Some(290),
                artwork: Some(song_url),
                artists: Vec::new(),
                album: None,
            }]),
        );
        // Frame 1 on Search -> Songs starts the cover fetch and exposes the Albums tab bounds.
        let search_frame = draw(&mut app);
        while app.backend.poll().is_some() {}
        let albums_tab = search_frame
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accesskit is on")
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Albums"))
            .and_then(|(_, node)| node.bounds())
            .expect("Albums tab is shown");
        let tab_pos = egui::pos2(
            ((albums_tab.x0 + albums_tab.x1) / 2.0) as f32,
            ((albums_tab.y0 + albums_tab.y1) / 2.0) as f32,
        );

        // Deliver the Songs cover and click the Albums tab in the same frame.
        app.handle(Event::ArtworkLoaded {
            generation: app.artwork.generation(),
            key: song_key.clone(),
            image: Some(DecodedImage {
                size: [4, 4],
                rgba: vec![255; 64],
            }),
        });
        assert!(
            app.artwork.is_staged(&song_key),
            "the Songs cover was requested, so it is staged for the next draw"
        );
        let click_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 480.0),
            )),
            events: vec![
                egui::Event::PointerMoved(tab_pos),
                egui::Event::PointerButton {
                    pos: tab_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: tab_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut out = ctx.run_ui(click_input, |ui| app.draw_frame(ui));
        out.textures_delta.clear();

        assert_eq!(app.search.kind, Kind::Albums);
        assert!(
            app.artwork.get(&song_key).is_none(),
            "outgoing Search tab cover must not upload when switching tabs in the same frame"
        );
        assert!(!app.artwork.is_staged(&song_key));
    }

    #[test]
    fn clicking_artist_and_album_links_on_song_rows_opens_detail_pages() {
        use crate::backend::{AlbumRef, ArtistRef, PlaylistDetail, TrackRow};

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);

        app.page = Page::Search;
        app.search.query = "reckoner".into();
        app.search.id = 1;
        app.search.kind = Kind::Songs;
        app.search.results.insert(
            Kind::Songs,
            Results::Loaded(vec![Row {
                id: "S1".into(),
                title: "Reckoner".into(),
                subtitle: "Radiohead · In Rainbows".into(),
                length: Some("4:50".into()),
                duration_secs: Some(290),
                artwork: None,
                artists: vec![ArtistRef {
                    id: Some("UC_RADIOHEAD".into()),
                    name: "Radiohead".into(),
                }],
                album: Some(AlbumRef {
                    id: Some("MPREb_INRAINBOWS".into()),
                    name: "In Rainbows".into(),
                }),
            }]),
        );

        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        let find_link = |app: &mut App, label: &str| {
            let frame = draw(app, vec![]);
            let (node_id, bounds) = frame
                .platform_output
                .accesskit_update
                .as_ref()
                .expect("accesskit is on")
                .nodes
                .iter()
                .find(|(_, node)| {
                    node.role() == egui::accesskit::Role::Link && node.label() == Some(label)
                })
                .and_then(|(id, node)| Some((*id, node.bounds()?)))
                .unwrap_or_else(|| panic!("Link {label:?} is shown"));
            (node_id, bounds)
        };

        let click_link = |app: &mut App, label: &str| {
            let (_, bounds) = find_link(app, label);
            let pos = egui::pos2(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            );
            draw(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        };

        // Clicking the artist link on a Search song row opens the Artist page.
        click_link(&mut app, "Radiohead");
        assert_eq!(
            app.page,
            Page::detail(
                DetailKind::Artist,
                "UC_RADIOHEAD".into(),
                "Radiohead".into()
            )
        );

        // Going back to Search and clicking the album link opens the Album page.
        app.apply(Action::GoBack);
        assert_eq!(app.page, Page::Search);
        click_link(&mut app, "In Rainbows");
        assert_eq!(
            app.page,
            Page::detail(
                DetailKind::Album,
                "MPREb_INRAINBOWS".into(),
                "In Rainbows".into()
            )
        );

        // Inside a Playlist detail view, focusing a track's album link and
        // activating it with Enter opens the Album page via keyboard.
        app.page = Page::detail(DetailKind::Playlist, "PL1".into(), "Mix".into());
        app.detail.current = Some(DetailLoad::Loaded(Detail::Playlist(PlaylistDetail {
            id: "PL1".into(),
            title: "Mix".into(),
            subtitle: "Playlist · 1 song".into(),
            artwork: None,
            description: None,
            tracks: vec![TrackRow {
                id: "T1".into(),
                number: None,
                title: "Weird Fishes".into(),
                subtitle: "Radiohead · In Rainbows".into(),
                length: Some("5:18".into()),
                duration_secs: Some(318),
                artwork: None,
                artists: vec![ArtistRef {
                    id: Some("UC_RADIOHEAD".into()),
                    name: "Radiohead".into(),
                }],
                album: Some(AlbumRef {
                    id: Some("MPREb_INRAINBOWS".into()),
                    name: "In Rainbows".into(),
                }),
            }],
            next_page: None,
        })));
        let (album_node_id, _) = find_link(&mut app, "In Rainbows");
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: album_node_id,
                    data: None,
                },
            )],
        );
        draw(
            &mut app,
            vec![
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            app.page,
            Page::detail(
                DetailKind::Album,
                "MPREb_INRAINBOWS".into(),
                "In Rainbows".into()
            )
        );

        // Narrow credit layout:
        // 1. When a following credit does not fit (including when the preceding
        //    credit leaves less than an ellipsis width), no trailing separator
        //    is painted and an ellipsis always marks the omission.
        // 2. Short following credits such as "U2" still render when they fit.
        let render_credits = |width: f32, artists: &[ArtistRef], album: Option<&AlbumRef>| {
            let narrow_ctx = egui::Context::default();
            let palette = Palette::dark();
            theme::apply(&narrow_ctx, &palette);
            let mut actions = Vec::new();
            let mut out = narrow_ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 40.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| {
                            ui::detail::draw_track_credits(
                                ui,
                                artists,
                                album,
                                "",
                                &palette,
                                &mut actions,
                            );
                        });
                },
            );
            out.textures_delta.clear();
            out.shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(t) => Some((t.galley.text().to_string(), t.galley.elided)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        let artist_only = render_credits(
            400.0,
            &[ArtistRef {
                id: Some("UC1".into()),
                name: "Long Artist Name".into(),
            }],
            None,
        );
        assert_eq!(artist_only, [("Long Artist Name".into(), false)]);

        // Sweep narrow widths from 60 px to 140 px: whenever "Hidden Album" is
        // omitted, there must never be a trailing "·" and either an explicit
        // "…" or an elided credit must mark the omission.
        let long_artist = [ArtistRef {
            id: Some("UC1".into()),
            name: "Long Artist Name".into(),
        }];
        let hidden_album = AlbumRef {
            id: Some("MPRE1".into()),
            name: "Hidden Album".into(),
        };
        let mut saw_omitted = false;
        let mut saw_elided_credit = false;
        let mut saw_explicit_ellipsis = false;
        for w in 60..=140 {
            let painted = render_credits(w as f32, &long_artist, Some(&hidden_album));
            if !painted.iter().any(|(t, _)| t == "Hidden Album") {
                saw_omitted = true;
                assert!(
                    !painted.iter().any(|(t, _)| t.contains('·')),
                    "width {w}: must not paint trailing separator: {painted:?}"
                );
                let has_explicit = painted.iter().any(|(t, _)| t.contains('…'));
                let has_elided = painted.iter().any(|(_, elided)| *elided);
                saw_explicit_ellipsis |= has_explicit;
                saw_elided_credit |= has_elided;
                assert!(
                    has_explicit || has_elided,
                    "width {w}: must mark omitted album with ellipsis or elision: {painted:?}"
                );
            }
        }
        assert!(saw_omitted, "sweep must cover widths that omit the album");
        assert!(saw_elided_credit, "sweep must exercise elided credit path");
        assert!(
            saw_explicit_ellipsis,
            "sweep must exercise explicit ellipsis path"
        );

        // A very narrow current credit such as "I" followed by an omitted album
        // also leaves an ellipsis marker when remaining width cannot fit both.
        let tiny_artist = [ArtistRef {
            id: Some("UC_TINY".into()),
            name: "I".into(),
        }];
        for w in 10..=28 {
            let painted = render_credits(w as f32, &tiny_artist, Some(&hidden_album));
            if !painted.iter().any(|(t, _)| t == "Hidden Album") {
                assert!(
                    !painted.iter().any(|(t, _)| t.contains('·')),
                    "width {w}: tiny credit must not paint trailing separator: {painted:?}"
                );
                assert!(
                    painted.iter().any(|(t, elided)| t.contains('…') || *elided),
                    "width {w}: tiny credit must still show an ellipsis when album is omitted: {painted:?}"
                );
            }
        }

        // Short credit "U2" renders in full when separator + "U2" fits (even
        // though "U2" itself is narrower than 24 px).
        let short_album = AlbumRef {
            id: Some("MPRE2".into()),
            name: "U2".into(),
        };
        let mut saw_u2_fits = false;
        for w in (100..=145).step_by(2) {
            let painted = render_credits(w as f32, &long_artist, Some(&short_album));
            if painted.iter().any(|(t, elided)| t == "U2" && !*elided) {
                saw_u2_fits = true;
                break;
            }
        }
        assert!(
            saw_u2_fits,
            "short credit \"U2\" should render in full as soon as separator + \"U2\" fits"
        );
    }

    #[test]
    fn premium_status_transitions_retries_and_drops_stale_answers() {
        let mut app = App::new(Backend::offline("offline"));
        app.check_auth();
        let _ = app.backend.poll();
        app.handle(Event::AuthChecked {
            attempt: 1,
            result: Ok(true),
        });
        assert_eq!(
            app.auth.status,
            AuthStatus::SignedIn {
                premium: PremiumStatus::Checking,
                sign_out_error: None,
            }
        );
        let req1 = app.auth.premium_request;
        assert!(req1 >= 1);

        // Transient failure offers retry.
        let offline_answer = app.backend.poll().expect("offline check_premium answers");
        app.handle(offline_answer);
        assert_eq!(
            app.auth.status,
            AuthStatus::SignedIn {
                premium: PremiumStatus::Failed("offline".into()),
                sign_out_error: None,
            }
        );

        // Retry starts a new request; an answer to req1 is dropped.
        app.apply(Action::RetryPremiumCheck);
        let req2 = app.auth.premium_request;
        assert!(req2 > req1);
        let _ = app.backend.poll();
        app.handle(Event::PremiumChecked {
            attempt: 1,
            request: req1,
            result: Ok(true),
        });
        assert_eq!(
            app.auth.status,
            AuthStatus::SignedIn {
                premium: PremiumStatus::Checking,
                sign_out_error: None,
            }
        );

        // Free account is shown, and recheck can upgrade to Premium.
        app.handle(Event::PremiumChecked {
            attempt: 1,
            request: req2,
            result: Ok(false),
        });
        assert_eq!(
            app.auth.status,
            AuthStatus::SignedIn {
                premium: PremiumStatus::Free,
                sign_out_error: None,
            }
        );
        app.apply(Action::RetryPremiumCheck);
        let req3 = app.auth.premium_request;
        let _ = app.backend.poll();
        app.handle(Event::PremiumChecked {
            attempt: 1,
            request: req3,
            result: Ok(true),
        });
        assert_eq!(
            app.auth.status,
            AuthStatus::SignedIn {
                premium: PremiumStatus::Premium,
                sign_out_error: None,
            }
        );

        // Signing out ignores any late PremiumChecked from the old attempt.
        app.apply(Action::SignOut);
        app.handle(Event::SignedOut {
            attempt: app.auth.attempt,
            outcome: SignOutOutcome::Complete,
        });
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        app.handle(Event::PremiumChecked {
            attempt: 1,
            request: req3,
            result: Ok(true),
        });
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
    }

    #[test]
    fn playback_requires_premium_plays_optimistically_advances_and_stops_on_sign_out() {
        use crate::backend::PlayTrack;

        let track = |id: &str, title: &str| PlayTrack {
            id: id.into(),
            title: title.into(),
            subtitle: "Radiohead".into(),
            artists: vec![],
            album: None,
            duration_secs: None,
            artwork: None,
        };
        let queue = vec![track("v1", "15 Step"), track("v2", "Bodysnatchers")];

        let mut app = App::new(Backend::offline("offline"));
        // Signed out: refuses playback with a plain sign-in prompt.
        app.apply(Action::PlayQueue {
            tracks: queue.clone(),
            start_index: 0,
            from: None,
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert!(app.playback.needs_sign_in_prompt);
        assert!(
            app.playback
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Premium"))
        );

        // Free account: refuses playback without starting yt-dlp.
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Free,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: queue.clone(),
            start_index: 0,
            from: None,
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert!(
            app.playback
                .error
                .as_deref()
                .is_some_and(|e| e.contains("requires YouTube Music Premium"))
        );

        // Premium account: enters Loading optimistically at once.
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: queue,
            start_index: 0,
            from: None,
        });
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        assert_eq!(app.playback.current_id(), Some("v1"));
        assert!(app.playback.error.is_none());

        // Pausing while Loading stays paused once Started arrives (zero flicker).
        app.apply(Action::TogglePause);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: true });
        let gen1 = app.playback.generation;
        app.player.push_event_for_test(PlayerEvent::Started {
            generation: gen1,
            duration: Some(Duration::from_secs(237)),
        });
        while let Some(ev) = app.player.poll() {
            app.handle_player_event(ev);
        }
        assert_eq!(app.playback.status, PlayStatus::Paused);
        assert_eq!(app.playback.current().unwrap().duration_secs, Some(237));

        // Resume failure reverts Playing -> Paused with the error; a stale
        // earlier resume failure is ignored once a newer resume is in flight,
        // and the newer resume success clears the error and keeps Playing.
        app.apply(Action::TogglePause);
        let r1 = app.playback.pending_resume.expect("resume 1 pending");
        assert_eq!(app.playback.status, PlayStatus::Playing);
        app.handle_player_event(PlayerEvent::Resumed {
            generation: gen1,
            resume_id: r1,
            result: Err("could not open the audio output".into()),
        });
        assert_eq!(app.playback.status, PlayStatus::Paused);
        assert!(
            app.playback
                .error
                .as_deref()
                .is_some_and(|e| e.contains("audio output"))
        );
        app.apply(Action::TogglePause);
        let r2 = app.playback.pending_resume.expect("resume 2 pending");
        assert!(r2 > r1);
        assert_eq!(app.playback.status, PlayStatus::Playing);
        // A late failure from r1 must not revert status back to Paused.
        app.handle_player_event(PlayerEvent::Resumed {
            generation: gen1,
            resume_id: r1,
            result: Err("stale failure".into()),
        });
        assert_eq!(app.playback.status, PlayStatus::Playing);
        app.handle_player_event(PlayerEvent::Resumed {
            generation: gen1,
            resume_id: r2,
            result: Ok(()),
        });
        assert_eq!(app.playback.status, PlayStatus::Playing);
        assert!(app.playback.error.is_none());

        // Advance position past 3s, PrevTrack restarts at 0:00 and
        // ignores stale pre-seek Position updates until Seeked lands.
        app.handle_player_event(PlayerEvent::Position {
            generation: gen1,
            position: Duration::from_secs(12),
        });
        assert_eq!(app.playback.position, Duration::from_secs(12));
        app.apply(Action::PrevTrack);
        assert_eq!(app.playback.current_id(), Some("v1"));
        assert_eq!(app.playback.position, Duration::ZERO);
        let seek_id = app.playback.pending_seek.expect("seek should be pending");
        app.handle_player_event(PlayerEvent::Position {
            generation: gen1,
            position: Duration::from_secs(12),
        });
        assert_eq!(
            app.playback.position,
            Duration::ZERO,
            "stale pre-seek Position must not overwrite optimistic 0:00"
        );
        app.handle_player_event(PlayerEvent::Seeked {
            generation: gen1,
            seek_id,
            result: Ok(Duration::ZERO),
            paused: false,
        });
        assert!(app.playback.pending_seek.is_none());
        app.handle_player_event(PlayerEvent::Position {
            generation: gen1,
            position: Duration::from_secs(1),
        });
        assert_eq!(app.playback.position, Duration::from_secs(1));

        // Finishing track 1 auto-advances to track 2.
        app.handle_player_event(PlayerEvent::TrackEnded {
            generation: gen1,
            error: None,
        });
        assert_eq!(app.playback.current_id(), Some("v2"));
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        let gen2 = app.playback.generation;
        assert!(gen2 > gen1);

        // Stale event from gen1 is ignored.
        app.handle_player_event(PlayerEvent::Failed {
            generation: gen1,
            error: "stale".into(),
        });
        assert!(app.playback.error.is_none());

        // When track 2 fails during startup, status stops with the error, and
        // the player bar keeps Prev/Play/Next visible alongside the error so
        // the listener can retry or move through the queue.
        app.handle_player_event(PlayerEvent::Failed {
            generation: gen2,
            error: "This song is unavailable.".into(),
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert_eq!(
            app.playback.error.as_deref(),
            Some("This song is unavailable.")
        );
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 600.0),
                )),
                ..Default::default()
            },
            |ui| app.draw_frame(ui),
        );
        out.textures_delta.clear();
        let painted: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        // The transport buttons are icons, so they are found by their names.
        let controls: Vec<String> = out
            .platform_output
            .accesskit_update
            .expect("accesskit is on")
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_string))
            .collect();
        assert!(
            controls.iter().any(|t| t == "Play")
                && controls.iter().any(|t| t == "Prev")
                && controls.iter().any(|t| t == "Next")
                && painted.iter().any(|t| t.contains("unavailable")),
            "stopped failed track should keep transport controls and error: {controls:?} {painted:?}"
        );

        // PrevTrack near start of track 2 jumps back to track 1.
        app.apply(Action::PrevTrack);
        assert_eq!(app.playback.current_id(), Some("v1"));

        // Pausing then unpausing while still Loading tracks the resume ID so
        // if startup committed to starting paused and the queued resume fails,
        // the UI reverts from Playing back to Paused instead of lying.
        let gen3 = app.playback.generation;
        app.apply(Action::TogglePause);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: true });
        app.apply(Action::TogglePause);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        let loading_resume = app
            .playback
            .pending_resume
            .expect("loading unpause must track resume_id");
        app.handle_player_event(PlayerEvent::Started {
            generation: gen3,
            duration: Some(Duration::from_secs(200)),
        });
        assert_eq!(app.playback.status, PlayStatus::Playing);
        app.handle_player_event(PlayerEvent::Resumed {
            generation: gen3,
            resume_id: loading_resume,
            result: Err("audio output unavailable".into()),
        });
        assert_eq!(app.playback.status, PlayStatus::Paused);
        assert!(
            app.playback
                .error
                .as_deref()
                .is_some_and(|e| e.contains("audio output"))
        );

        // Sign out immediately stops playback.
        app.apply(Action::SignOut);
        assert_eq!(app.playback.status, PlayStatus::Stopped);
    }

    #[test]
    fn now_playing_bar_seeks_mutes_persists_volume_opens_links_and_handles_shortcuts() {
        use crate::backend::{AlbumRef, ArtistRef, PlayTrack};

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let settings_path = std::env::temp_dir().join(format!(
            "yumu-now-playing-settings-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&settings_path);
        let initial = Settings {
            theme: ThemeMode::Dark,
            volume: 0.75,
            muted: false,
            autoplay: true,
        };
        let mut app = App::with_settings(
            Backend::offline_with_settings_path("offline", settings_path.clone()),
            PlayerController::noop(initial.volume),
            initial,
        );
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        let queue = vec![
            PlayTrack {
                id: "t1".into(),
                title: "Weird Fishes".into(),
                subtitle: "Radiohead · In Rainbows".into(),
                artists: vec![ArtistRef {
                    id: Some("UC_RH".into()),
                    name: "Radiohead".into(),
                }],
                album: Some(AlbumRef {
                    id: Some("MPRE_IR".into()),
                    name: "In Rainbows".into(),
                }),
                duration_secs: Some(300),
                artwork: None,
            },
            PlayTrack {
                id: "t2".into(),
                title: "Reckoner".into(),
                subtitle: "Radiohead".into(),
                artists: vec![],
                album: None,
                duration_secs: Some(290),
                artwork: None,
            },
        ];
        app.apply(Action::PlayQueue {
            tracks: queue,
            start_index: 0,
            from: None,
        });
        let gen1 = app.playback.generation;
        app.handle_player_event(PlayerEvent::Started {
            generation: gen1,
            duration: Some(Duration::from_secs(300)),
        });
        assert_eq!(app.playback.status, PlayStatus::Playing);

        let mut time = 0.0_f64;
        let mut run = |app: &mut App, events: Vec<egui::Event>| {
            time += 0.5;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960.0, 600.0),
                    )),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| app.draw_frame(ui),
            );
            out.textures_delta.clear();
            out
        };

        // 1. Clicking artist credit in the Now Playing bar opens the Artist page.
        let out = run(&mut app, vec![]);
        let update = out.platform_output.accesskit_update.as_ref().unwrap();
        let artist_bounds = update
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Radiohead"))
            .and_then(|(_, n)| n.bounds())
            .expect("Now Playing artist link is rendered");
        let artist_pos = egui::pos2(
            ((artist_bounds.x0 + artist_bounds.x1) / 2.0) as f32,
            ((artist_bounds.y0 + artist_bounds.y1) / 2.0) as f32,
        );
        run(
            &mut app,
            vec![
                egui::Event::PointerMoved(artist_pos),
                egui::Event::PointerButton {
                    pos: artist_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: artist_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            app.page,
            Page::detail(DetailKind::Artist, "UC_RH".into(), "Radiohead".into())
        );

        // 2. Seeking clamps to track duration and sets pending_seek until Seeked.
        app.apply(Action::Seek(Duration::from_secs(999)));
        assert_eq!(app.playback.position, Duration::from_secs(300));
        let seek_id = app.playback.pending_seek.expect("seek pending");
        app.handle_player_event(PlayerEvent::Seeked {
            generation: gen1,
            seek_id,
            result: Ok(Duration::from_secs(150)),
            paused: false,
        });
        assert_eq!(app.playback.position, Duration::from_secs(150));
        assert!(app.playback.pending_seek.is_none());

        // A queued `Seeked { paused: true }` arriving after the user pressed
        // Play (so a resume is pending) must not flip the UI back to Paused.
        app.apply(Action::Seek(Duration::from_secs(120)));
        let paused_seek_id = app.playback.pending_seek.expect("seek pending");
        app.apply(Action::TogglePause); // Paused
        app.apply(Action::TogglePause); // Playing (pending_resume is Some)
        assert!(app.playback.pending_resume.is_some());
        app.handle_player_event(PlayerEvent::Seeked {
            generation: gen1,
            seek_id: paused_seek_id,
            result: Ok(Duration::from_secs(120)),
            paused: true,
        });
        assert_eq!(
            app.playback.status,
            PlayStatus::Playing,
            "stale Seeked {{ paused: true }} must not override newer Play intent"
        );
        app.playback.pending_resume = None;

        let key = |modifiers: egui::Modifiers, key: egui::Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };

        // Focusing the Mute button and holding Space must toggle mute only
        // once (auto-repeated Space must not spam-activate focused buttons).
        let bar_out = run(&mut app, vec![]);
        let mute_id = bar_out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Mute"))
            .map(|(id, _)| *id)
            .expect("Mute button is rendered");
        run(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: mute_id,
                    data: None,
                },
            )],
        );
        assert!(!app.playback.muted);
        // Frame 1: initial Space press toggles mute on.
        run(
            &mut app,
            vec![
                key(egui::Modifiers::NONE, egui::Key::Space),
                egui::Event::Text(" ".into()),
            ],
        );
        assert!(app.playback.muted);
        // Frame 2: held Space auto-repeat in a separate frame must not bounce
        // Mute back to unmuted.
        run(
            &mut app,
            vec![
                egui::Event::Key {
                    key: egui::Key::Space,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text(" ".into()),
            ],
        );
        assert!(
            app.playback.muted,
            "holding Space on focused Mute button must toggle once, not bounce back"
        );
        run(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        // Unmute and clear widget focus so the unfocused Space test below runs cleanly.
        app.apply(Action::ToggleMute);
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });

        // 3. Playback shortcuts: Space toggles pause/play, M mutes and restores
        //    previous volume, Cmd+Up/Down steps volume, Cmd+Right skips track.
        run(
            &mut app,
            vec![
                key(egui::Modifiers::NONE, egui::Key::Space),
                egui::Event::Text(" ".into()),
                // Holding Space (repeat: true) must not toggle back to Playing.
                egui::Event::Key {
                    key: egui::Key::Space,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text(" ".into()),
            ],
        );
        assert_eq!(app.playback.status, PlayStatus::Paused);

        run(
            &mut app,
            vec![
                key(egui::Modifiers::NONE, egui::Key::M),
                egui::Event::Text("m".into()),
                // Holding M (repeat: true) must not unmute.
                egui::Event::Key {
                    key: egui::Key::M,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text("m".into()),
                egui::Event::Key {
                    key: egui::Key::M,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(app.playback.muted);
        assert!((app.playback.volume - 0.0).abs() < 1e-4);
        run(
            &mut app,
            vec![
                key(egui::Modifiers::NONE, egui::Key::M),
                egui::Event::Text("m".into()),
                egui::Event::Key {
                    key: egui::Key::M,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(!app.playback.muted);
        assert!((app.playback.volume - 0.75).abs() < 1e-4);

        // L opens the lyrics panel once, however long it is held.
        run(
            &mut app,
            vec![
                key(egui::Modifiers::NONE, egui::Key::L),
                egui::Event::Text("l".into()),
                egui::Event::Key {
                    key: egui::Key::L,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text("l".into()),
                egui::Event::Key {
                    key: egui::Key::L,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(app.lyrics.open);
        run(&mut app, vec![key(egui::Modifiers::NONE, egui::Key::L)]);
        assert!(!app.lyrics.open);

        run(
            &mut app,
            vec![key(egui::Modifiers::COMMAND, egui::Key::ArrowUp)],
        );
        assert!((app.playback.volume - 0.80).abs() < 1e-4);

        run(
            &mut app,
            vec![key(egui::Modifiers::COMMAND, egui::Key::ArrowRight)],
        );
        assert_eq!(app.playback.current_id(), Some("t2"));

        // 4. Shortcuts are blocked while typing in Search (Space/M/Cmd+Arrows
        //    must not toggle pause, mute, or skip tracks).
        run(
            &mut app,
            vec![key(egui::Modifiers::COMMAND, egui::Key::Num2)],
        );
        assert_eq!(app.page, Page::Search);
        run(&mut app, vec![]);
        let vol_before = app.playback.volume;
        let id_before = app.playback.current_id().map(str::to_string);
        run(
            &mut app,
            vec![
                key(egui::Modifiers::NONE, egui::Key::M),
                egui::Event::Text("m".into()),
                key(egui::Modifiers::NONE, egui::Key::L),
                egui::Event::Text("l".into()),
                key(egui::Modifiers::NONE, egui::Key::Space),
                egui::Event::Text(" ".into()),
                key(egui::Modifiers::COMMAND, egui::Key::ArrowDown),
                key(egui::Modifiers::COMMAND, egui::Key::ArrowLeft),
            ],
        );
        assert_eq!(app.search.typed, "ml ");
        assert!(!app.lyrics.open);
        assert!(!app.playback.muted);
        assert!((app.playback.volume - vol_before).abs() < 1e-4);
        assert_eq!(app.playback.current_id(), id_before.as_deref());

        // 5. Idle settling with the full Now Playing bar rendered produces
        //    no continuous repaint loop.
        run(
            &mut app,
            vec![key(egui::Modifiers::COMMAND, egui::Key::Num1)],
        );
        app.playback.status = PlayStatus::Paused;
        let _ = run(&mut app, vec![]);
        let _ = run(&mut app, vec![]);
        let settled = run(&mut app, vec![]);
        assert_eq!(
            settled.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            Duration::MAX,
            "idle Now Playing bar must settle without repaint loops"
        );

        // 6. Muting at 20%, relaunching from settings.json, and unmuting
        //    restores 20% instead of jumping back to 100%.
        app.apply(Action::SetVolume {
            volume: 0.20,
            commit: true,
        });
        app.apply(Action::ToggleMute);
        assert!(app.playback.muted);
        drop(app);
        let saved = Settings::load_from(&settings_path);
        assert!(saved.muted);
        assert!((saved.volume - 0.20).abs() < 1e-4);
        assert_eq!(saved.effective_volume(), 0.0);

        let mut relaunched = App::with_settings(
            Backend::offline_with_settings_path("offline", settings_path.clone()),
            PlayerController::noop(saved.effective_volume()),
            saved,
        );
        assert!(relaunched.playback.muted);
        assert_eq!(relaunched.playback.volume, 0.0);
        relaunched.apply(Action::ToggleMute);
        assert!(!relaunched.playback.muted);
        assert!((relaunched.playback.volume - 0.20).abs() < 1e-4);
        drop(relaunched);
        let _ = std::fs::remove_file(&settings_path);
    }

    #[test]
    fn queue_view_supports_play_next_add_remove_clear_jump_and_toggle() {
        use crate::backend::PlayTrack;

        let track = |id: &str, title: &str| PlayTrack {
            id: id.into(),
            title: title.into(),
            subtitle: "Radiohead".into(),
            artists: vec![],
            album: None,
            duration_secs: Some(240),
            artwork: None,
        };

        let mut app = App::new(Backend::offline("offline"));
        // Non-Premium cannot queue via PlayNext/AddToQueue.
        app.apply(Action::PlayNext(track("t1", "15 Step")));
        assert!(app.playback.queue.is_empty());
        assert!(app.playback.needs_sign_in_prompt);

        // Premium: PlayNext on empty queue starts playing immediately.
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayNext(track("t1", "15 Step")));
        assert_eq!(app.playback.current_id(), Some("t1"));
        assert_eq!(app.playback.queue.len(), 1);

        // AddToQueue appends to end; PlayNext inserts right after current.
        app.apply(Action::AddToQueue(track("t3", "Nude")));
        app.apply(Action::PlayNext(track("t2", "Bodysnatchers")));
        fn ids(a: &App) -> Vec<&str> {
            a.playback
                .queue
                .iter()
                .map(|item| item.track.id.as_str())
                .collect()
        }
        assert_eq!(ids(&app), ["t1", "t2", "t3"]);
        assert_eq!(app.playback.index, Some(0));

        // Jump to t2 by stable UID makes t1 "Earlier in queue" and t3 "Up next".
        let uid_t1 = app.playback.queue[0].uid;
        let uid_t2 = app.playback.queue[1].uid;
        let uid_t3 = app.playback.queue[2].uid;
        assert_ne!(uid_t1, uid_t2);
        assert_ne!(uid_t2, uid_t3);
        app.apply(Action::JumpToQueue(uid_t2));
        assert_eq!(app.playback.current_id(), Some("t2"));
        assert_eq!(app.playback.index, Some(1));

        // Removing the currently playing track by UID is ignored; removing t1
        // shifts current index from 1 to 0.
        app.apply(Action::RemoveFromQueue(uid_t2));
        assert_eq!(ids(&app), ["t1", "t2", "t3"]);
        app.apply(Action::RemoveFromQueue(uid_t1));
        assert_eq!(ids(&app), ["t2", "t3"]);
        assert_eq!(app.playback.index, Some(0));
        assert_eq!(app.playback.current_id(), Some("t2"));

        // ClearUpNext truncates everything after current.
        app.apply(Action::AddToQueue(track("t4", "Weird Fishes")));
        assert_eq!(ids(&app), ["t2", "t3", "t4"]);
        app.apply(Action::ClearUpNext);
        assert_eq!(ids(&app), ["t2"]);

        // Once the final track finishes (Stopped), AddToQueue and PlayNext
        // start playing the newly queued song instead of stranding it.
        let gen_t2 = app.playback.generation;
        app.handle_player_event(PlayerEvent::TrackEnded {
            generation: gen_t2,
            error: None,
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        app.apply(Action::AddToQueue(track("t5", "Reckoner")));
        assert_eq!(app.playback.current_id(), Some("t5"));
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        let gen_t5 = app.playback.generation;
        app.handle_player_event(PlayerEvent::TrackEnded {
            generation: gen_t5,
            error: None,
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        app.apply(Action::PlayNext(track("t6", "Jigsaw")));
        assert_eq!(app.playback.current_id(), Some("t6"));
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });

        // Cmd+4 opens Queue; ToggleQueue returns to previous page.
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960.0, 600.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| app.draw_frame(ui),
            );
            out.textures_delta.clear();
            out
        };
        draw(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Num4,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
        );
        assert_eq!(app.page, Page::Queue);
        let out = draw(&mut app, vec![]);
        let painted: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            painted.iter().any(|t| t == "Now playing")
                && painted.iter().any(|t| t == "Jigsaw")
                && painted.iter().any(|t| t == "Earlier in queue · 2"),
            "Queue view should render Now playing and Earlier in queue sections: {painted:?}"
        );

        // Press/release on a Remove button keeps its stable UID-derived widget
        // identity even when a queue edit shifts the row's position between
        // pointer-down and pointer-up.
        app.apply(Action::PlayQueue {
            tracks: vec![
                track("a", "Track A"),
                track("b", "Track B"),
                track("c", "Track C"),
            ],
            start_index: 0,
            from: None,
        });
        let remove_buttons =
            |out: &egui::FullOutput| -> Vec<(egui::accesskit::NodeId, egui::Pos2)> {
                let mut items: Vec<_> = out
                    .platform_output
                    .accesskit_update
                    .as_ref()
                    .unwrap()
                    .nodes
                    .iter()
                    .filter(|(_, n)| n.label() == Some("Remove"))
                    .filter_map(|(id, n)| {
                        let b = n.bounds()?;
                        Some((
                            *id,
                            egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32),
                        ))
                    })
                    .collect();
                items.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
                items
            };
        let before = draw(&mut app, vec![]);
        let btns_before = remove_buttons(&before);
        assert_eq!(btns_before.len(), 2, "B and C each have a Remove button");
        let (_b_node, b_pos) = btns_before[0];
        let (c_node_before, _) = btns_before[1];

        // 1. Pointer-down on B's Remove button, then auto-advance moves B to
        //    Now playing and shifts C into B's exact screen coordinates:
        //    pointer-up at B's old spot must NOT retarget and delete C.
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(b_pos),
                egui::Event::PointerButton {
                    pos: b_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let gen_a0 = app.playback.generation;
        app.handle_player_event(PlayerEvent::TrackEnded {
            generation: gen_a0,
            error: None,
        });
        assert_eq!(app.playback.current_id(), Some("b"));
        let shifted = draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(b_pos),
                egui::Event::PointerButton {
                    pos: b_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            ids(&app),
            ["a", "b", "c"],
            "auto-advance between press and release must not retarget B's click onto C"
        );
        // 2. C's Remove button kept the exact same UID-derived node ID even
        //    though it shifted from position 2 to position 1 in Up next.
        let btns_after = remove_buttons(&shifted);
        assert_eq!(
            btns_after[0].0, c_node_before,
            "C's Remove button must keep its exact UID-derived widget ID across queue shifts"
        );
        // 3. Pressing and releasing on C's Remove button removes C even if an
        //    earlier track ("a") is removed in between (queue indices shift).
        let c_pos = btns_after[0].1;
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(c_pos),
                egui::Event::PointerButton {
                    pos: c_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let a_uid = app.playback.queue[0].uid;
        app.apply(Action::RemoveFromQueue(a_uid));
        assert_eq!(ids(&app), ["b", "c"]);
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(c_pos),
                egui::Event::PointerButton {
                    pos: c_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            ids(&app),
            ["b"],
            "C's Remove button must complete press+release cleanly after queue index shift"
        );

        // Clicking "Clear up next" on the same frame TrackEnded arrives must
        // clear the upcoming track instead of auto-advancing into it.
        app.apply(Action::AddToQueue(track("next_one", "Next One")));
        assert_eq!(ids(&app), ["b", "next_one"]);
        let gen_b = app.playback.generation;
        let pre_clear = draw(&mut app, vec![]);
        let clear_bounds = pre_clear
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Clear up next"))
            .and_then(|(_, n)| n.bounds())
            .expect("Clear up next button is rendered");
        let clear_pos = egui::pos2(
            ((clear_bounds.x0 + clear_bounds.x1) / 2.0) as f32,
            ((clear_bounds.y0 + clear_bounds.y1) / 2.0) as f32,
        );
        app.player.push_event_for_test(PlayerEvent::TrackEnded {
            generation: gen_b,
            error: None,
        });
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(clear_pos),
                egui::Event::PointerButton {
                    pos: clear_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: clear_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            ids(&app),
            ["b"],
            "Clear up next click must beat same-frame TrackEnded"
        );
        assert_eq!(app.playback.status, PlayStatus::Stopped);

        app.apply(Action::ToggleQueue);
        assert_eq!(app.page, Page::Home);
    }

    #[test]
    fn signed_in_library_loads_playlists_and_albums_drops_stale_and_clears_on_sign_out() {
        use crate::backend::{LibraryData, LibrarySection, PlaylistDetail};

        let mut app = App::new(Backend::offline("offline"));
        app.check_auth();
        let _ = app.backend.poll();
        app.handle(Event::AuthChecked {
            attempt: 1,
            result: Ok(true),
        });
        assert_eq!(app.library.state, LibraryLoad::Loading);
        let req1 = app.library.request;
        assert!(req1 >= 1);

        // Drain offline answers from check_premium and load_library.
        while let Some(ev) = app.backend.poll() {
            app.handle(ev);
        }
        assert!(matches!(app.library.state, LibraryLoad::Failed(_)));

        // Refresh starts req2; a stale answer for req1 is ignored.
        app.apply(Action::RefreshLibrary);
        let req2 = app.library.request;
        assert!(req2 > req1);
        let _ = app.backend.poll();
        app.handle(Event::LibraryLoaded {
            attempt: 1,
            request: req1,
            result: Ok(LibraryData::default()),
        });
        assert_eq!(app.library.state, LibraryLoad::Loading);

        // Partial failure (playlists failed, albums loaded) preserves the error
        // and Retry action instead of looking like an empty playlists section.
        let partial = LibraryData {
            playlists: Err("Could not load your library right now. Try again.".into()),
            albums: Ok(LibrarySection {
                rows: vec![Row {
                    id: "MPREb_IR".into(),
                    title: "In Rainbows".into(),
                    subtitle: "Radiohead".into(),
                    length: None,
                    duration_secs: None,
                    artwork: None,
                    artists: vec![],
                    album: None,
                }],
                next_token: None,
                seen_tokens: Default::default(),
            }),
        };
        app.handle(Event::LibraryLoaded {
            attempt: 1,
            request: req2,
            result: Ok(partial),
        });
        assert!(matches!(app.library.state, LibraryLoad::Loaded(_)));

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960.0, 600.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| app.draw_frame(ui),
            );
            out.textures_delta.clear();
            out
        };
        app.apply(Action::Open(Page::Library));
        let partial_out = draw(&mut app, vec![]);
        let partial_texts: Vec<String> = partial_out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            partial_texts
                .iter()
                .any(|t| t == "Could not load playlists."),
            "sidebar should show playlists error on partial failure: {partial_texts:?}"
        );
        assert!(
            !partial_texts.iter().any(|t| t == "No saved playlists yet."),
            "partial failure must not appear as an empty playlists list: {partial_texts:?}"
        );

        // Reloading succeeds with both playlists and albums.
        app.apply(Action::RefreshLibrary);
        let req3 = app.library.request;
        assert!(req3 > req2);
        let _ = app.backend.poll();
        let data = LibraryData {
            playlists: Ok(LibrarySection {
                rows: vec![
                    Row {
                        id: "VLLM".into(),
                        title: "Liked Music".into(),
                        subtitle: "42 songs".into(),
                        length: None,
                        duration_secs: None,
                        artwork: None,
                        artists: vec![],
                        album: None,
                    },
                    Row {
                        id: "VLPL123".into(),
                        title: "Late Night".into(),
                        subtitle: "Playlist".into(),
                        length: None,
                        duration_secs: None,
                        artwork: None,
                        artists: vec![],
                        album: None,
                    },
                ],
                next_token: Some("pl_more_1".into()),
                seen_tokens: Default::default(),
            }),
            albums: Ok(LibrarySection {
                rows: vec![Row {
                    id: "MPREb_IR".into(),
                    title: "In Rainbows".into(),
                    subtitle: "Radiohead".into(),
                    length: None,
                    duration_secs: None,
                    artwork: None,
                    artists: vec![],
                    album: None,
                }],
                next_token: None,
                seen_tokens: Default::default(),
            }),
        };
        app.handle(Event::LibraryLoaded {
            attempt: 1,
            request: req3,
            result: Ok(data),
        });
        assert!(matches!(app.library.state, LibraryLoad::Loaded(_)));

        // While Albums is loading another batch, the sidebar Playlists
        // "Load more…" button is disabled so clicks are never silently dropped.
        app.library.loading_more = Some(LibraryTab::Albums);
        let busy_out = draw(&mut app, vec![]);
        let sidebar_more_disabled = busy_out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Load more…"))
            .is_some_and(|(_, n)| n.is_disabled());
        assert!(
            sidebar_more_disabled,
            "sidebar Load more must be disabled while another library section is paginating"
        );
        app.library.loading_more = None;

        // A failed sidebar pagination surfaces its error in the sidebar.
        app.apply(Action::LoadMoreLibrary(LibraryTab::Playlists));
        let failed_more_req = app.library.more_request;
        while app.backend.poll().is_some() {}
        app.handle(Event::LibraryMoreLoaded {
            attempt: 1,
            request: failed_more_req,
            playlists: true,
            result: Err("Could not load your library right now. Try again.".into()),
        });
        let err_out = draw(&mut app, vec![]);
        let err_texts: Vec<String> = err_out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            err_texts
                .iter()
                .any(|t| t.contains("Could not load your library")),
            "sidebar should surface pagination errors: {err_texts:?}"
        );

        // Large Library section with a remaining continuation token exposes
        // LoadMoreLibrary and appends deduplicated rows from the next batch.
        app.apply(Action::LoadMoreLibrary(LibraryTab::Playlists));
        let more_lib_req = app.library.more_request;
        assert_eq!(app.library.loading_more, Some(LibraryTab::Playlists));
        while app.backend.poll().is_some() {}
        app.handle(Event::LibraryMoreLoaded {
            attempt: 1,
            request: more_lib_req,
            playlists: true,
            result: Ok(LibrarySection {
                rows: vec![
                    Row {
                        id: "VLLM".into(),
                        title: "Liked Music".into(),
                        subtitle: "42 songs".into(),
                        length: None,
                        duration_secs: None,
                        artwork: None,
                        artists: vec![],
                        album: None,
                    },
                    Row {
                        id: "VLPL999".into(),
                        title: "Page 21 Mix".into(),
                        subtitle: "Playlist".into(),
                        length: None,
                        duration_secs: None,
                        artwork: None,
                        artists: vec![],
                        album: None,
                    },
                ],
                next_token: None,
                seen_tokens: ["pl_more_1".to_string()].into_iter().collect(),
            }),
        });
        assert_eq!(app.library.loading_more, None);
        if let LibraryLoad::Loaded(data) = &app.library.state {
            let playlists = data.playlists.as_ref().unwrap();
            assert_eq!(playlists.rows.len(), 3);
            assert_eq!(playlists.rows[2].id, "VLPL999");
            assert_eq!(playlists.next_token, None);
        } else {
            panic!("expected loaded library");
        }

        // Sidebar renders Liked Music & Late Night; clicking Liked Music opens
        // its playlist detail page. Liked Music is listed last here, to show
        // the sidebar pins it first anyway.
        if let LibraryLoad::Loaded(data) = &mut app.library.state {
            data.playlists.as_mut().unwrap().rows.rotate_left(1);
        }
        let out = draw(&mut app, vec![]);
        let liked_bounds = out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Liked Music"))
            .and_then(|(_, n)| n.bounds())
            .expect("Liked Music playlist is rendered");
        // Liked Music is pinned above the playlist YouTube Music listed first.
        let first_title = match &app.library.state {
            LibraryLoad::Loaded(data) => data.playlists.as_ref().unwrap().rows[0].title.clone(),
            _ => unreachable!(),
        };
        assert_ne!(first_title, "Liked Music");
        // The sidebar's entries, left of any on the Library page.
        let sidebar_bounds = |label: &str| {
            out.platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .filter(|(_, n)| n.label() == Some(label))
                .filter_map(|(_, n)| n.bounds())
                .min_by(|a, b| a.x0.total_cmp(&b.x0))
                .expect("playlist is rendered")
        };
        let (liked_side, first_side) =
            (sidebar_bounds("Liked Music"), sidebar_bounds(&first_title));
        assert!(
            liked_side.y0 < first_side.y0,
            "{liked_side:?} {first_side:?}"
        );
        let liked_pos = egui::pos2(
            ((liked_bounds.x0 + liked_bounds.x1) / 2.0) as f32,
            ((liked_bounds.y0 + liked_bounds.y1) / 2.0) as f32,
        );
        draw(
            &mut app,
            vec![
                egui::Event::PointerMoved(liked_pos),
                egui::Event::PointerButton {
                    pos: liked_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: liked_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            app.page,
            Page::library_playlist("VLLM".into(), "Liked Music".into())
        );

        // Failed sign-out recovery works regardless of event order:
        // (a) StillSignedIn arrives while detail is still Loading.
        while app.backend.poll().is_some() {}
        app.detail.current = Some(DetailLoad::Loading);
        let detail_req_before = app.detail.request;
        app.apply(Action::SignOut);
        let failed_sign_out_attempt = app.auth.attempt;
        app.handle(Event::SignedOut {
            attempt: failed_sign_out_attempt,
            outcome: SignOutOutcome::StillSignedIn("network down".into()),
        });
        assert!(app.detail.request > detail_req_before);
        while app.backend.poll().is_some() {}

        // (b) Stale DetailLoaded error arrives BEFORE StillSignedIn.
        app.detail.current = Some(DetailLoad::Loading);
        let detail_req_err_first = app.detail.request;
        app.apply(Action::SignOut);
        let failed_sign_out_attempt_err_first = app.auth.attempt;
        app.handle(Event::DetailLoaded {
            request: detail_req_err_first,
            kind: DetailKind::Playlist,
            id: "VLLM".into(),
            result: Err("Could not load this playlist right now. Try again.".into()),
        });
        assert!(matches!(app.detail.current, Some(DetailLoad::Failed(_))));
        app.handle(Event::SignedOut {
            attempt: failed_sign_out_attempt_err_first,
            outcome: SignOutOutcome::StillSignedIn("network down".into()),
        });
        assert!(app.detail.request > detail_req_err_first);
        while app.backend.poll().is_some() {}

        // (c) Load More pagination: both StillSignedIn-first and Error-first recover.
        let loaded_playlist = Detail::Playlist(PlaylistDetail {
            id: "VLLM".into(),
            title: "Liked Music".into(),
            subtitle: "42 songs".into(),
            artwork: None,
            description: None,
            tracks: vec![],
            next_page: Some(crate::backend::PlaylistContinuation::TvBrowse {
                token: "next_tok".into(),
            }),
        });
        app.detail.current = Some(DetailLoad::Loaded(loaded_playlist.clone()));
        app.detail.loading_more = true;
        let more_req_before = app.detail.more_request;
        app.apply(Action::SignOut);
        let failed_sign_out_attempt2 = app.auth.attempt;
        app.handle(Event::SignedOut {
            attempt: failed_sign_out_attempt2,
            outcome: SignOutOutcome::StillSignedIn("network down".into()),
        });
        assert!(app.detail.more_request > more_req_before);
        while app.backend.poll().is_some() {}

        app.detail.current = Some(DetailLoad::Loaded(loaded_playlist));
        app.detail.loading_more = true;
        let more_req_err_first = app.detail.more_request;
        app.apply(Action::SignOut);
        let failed_sign_out_attempt3 = app.auth.attempt;
        app.handle(Event::PlaylistMoreLoaded {
            request: more_req_err_first,
            id: "VLLM".into(),
            result: Err("Could not load this playlist right now. Try again.".into()),
        });
        assert!(!app.detail.loading_more);
        app.handle(Event::SignedOut {
            attempt: failed_sign_out_attempt3,
            outcome: SignOutOutcome::StillSignedIn("network down".into()),
        });
        assert!(app.detail.more_request > more_req_err_first);
        while app.backend.poll().is_some() {}

        // Repeated TV continuation tokens are rejected before appending
        // duplicate tracks to a playlist — both immediately (A -> A) and across
        // Back/Forward cache restores (A -> B, leave, return, B -> A).
        app.detail.current = Some(DetailLoad::Loaded(Detail::Playlist(PlaylistDetail {
            id: "VLLM".into(),
            title: "Liked Music".into(),
            subtitle: "42 songs".into(),
            artwork: None,
            description: None,
            tracks: vec![],
            next_page: Some(crate::backend::PlaylistContinuation::TvBrowse {
                token: "tok_a".into(),
            }),
        })));
        app.detail.loading_more = false;
        app.apply(Action::LoadMorePlaylist);
        let loop_req = app.detail.more_request;
        while app.backend.poll().is_some() {}
        app.handle(Event::PlaylistMoreLoaded {
            request: loop_req,
            id: "VLLM".into(),
            result: Ok(crate::backend::PlaylistPage {
                tracks: vec![crate::backend::TrackRow {
                    id: "dup1".into(),
                    number: None,
                    title: "Dup".into(),
                    subtitle: "Artist".into(),
                    length: None,
                    duration_secs: None,
                    artwork: None,
                    artists: vec![],
                    album: None,
                }],
                next_page: Some(crate::backend::PlaylistContinuation::TvBrowse {
                    token: "tok_a".into(),
                }),
            }),
        });
        assert!(app.detail.more_error.is_some());
        if let Some(DetailLoad::Loaded(Detail::Playlist(p))) = &app.detail.current {
            assert!(
                p.tracks.is_empty(),
                "repeated TV continuation token must be rejected before appending tracks"
            );
        } else {
            panic!("expected loaded playlist");
        }

        // Advance cleanly from tok_a -> tok_b, navigate away and Back from
        // cache, then verify tok_b -> tok_a is still rejected.
        app.apply(Action::LoadMorePlaylist);
        let req_a = app.detail.more_request;
        while app.backend.poll().is_some() {}
        app.handle(Event::PlaylistMoreLoaded {
            request: req_a,
            id: "VLLM".into(),
            result: Ok(crate::backend::PlaylistPage {
                tracks: vec![crate::backend::TrackRow {
                    id: "trk1".into(),
                    number: None,
                    title: "Track 1".into(),
                    subtitle: "Artist".into(),
                    length: None,
                    duration_secs: None,
                    artwork: None,
                    artists: vec![],
                    album: None,
                }],
                next_page: Some(crate::backend::PlaylistContinuation::TvBrowse {
                    token: "tok_b".into(),
                }),
            }),
        });
        app.apply(Action::Open(Page::Home));
        app.apply(Action::GoBack);
        app.apply(Action::LoadMorePlaylist);
        let req_b = app.detail.more_request;
        while app.backend.poll().is_some() {}
        app.handle(Event::PlaylistMoreLoaded {
            request: req_b,
            id: "VLLM".into(),
            result: Ok(crate::backend::PlaylistPage {
                tracks: vec![crate::backend::TrackRow {
                    id: "trk1".into(),
                    number: None,
                    title: "Track 1".into(),
                    subtitle: "Artist".into(),
                    length: None,
                    duration_secs: None,
                    artwork: None,
                    artists: vec![],
                    album: None,
                }],
                next_page: Some(crate::backend::PlaylistContinuation::TvBrowse {
                    token: "tok_a".into(),
                }),
            }),
        });
        assert!(app.detail.more_error.is_some());
        if let Some(DetailLoad::Loaded(Detail::Playlist(p))) = &app.detail.current {
            assert_eq!(
                p.tracks.len(),
                1,
                "cached playlist must preserve seen TV tokens across Back/Forward"
            );
        } else {
            panic!("expected loaded playlist");
        }

        app.detail.insert_cache(
            DetailKind::Playlist,
            "VLLM".into(),
            true,
            Detail::Playlist(PlaylistDetail {
                id: "VLLM".into(),
                title: "Liked Music".into(),
                subtitle: "42 songs".into(),
                artwork: None,
                description: None,
                tracks: vec![],
                next_page: None,
            }),
            std::collections::HashSet::new(),
        );
        // Public and Library playlists with the same ID do not share cache entries.
        app.detail.insert_cache(
            DetailKind::Playlist,
            "VLPL123".into(),
            true,
            Detail::Playlist(PlaylistDetail {
                id: "VLPL123".into(),
                title: "Private Copy".into(),
                subtitle: "1 song".into(),
                artwork: None,
                description: None,
                tracks: vec![],
                next_page: None,
            }),
            std::collections::HashSet::new(),
        );
        assert!(
            app.detail
                .get_cached(DetailKind::Playlist, "VLPL123", false)
                .is_none(),
            "public playlist lookup must not reuse signed-in Library cache entry"
        );
        assert!(
            app.detail
                .get_cached(DetailKind::Playlist, "VLPL123", true)
                .is_some()
        );

        // Switching to Albums tab in Library shows saved albums.
        app.apply(Action::Open(Page::Library));
        app.apply(Action::LibraryTab(LibraryTab::Albums));
        let albums_out = draw(&mut app, vec![]);
        let painted: Vec<String> = albums_out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            painted.iter().any(|t| t == "In Rainbows"),
            "Albums tab should render saved album: {painted:?}"
        );

        // Seed both a cached artwork texture and an in-flight private cover.
        let cached_art = crate::backend::ArtworkKey {
            url: "https://img.example/private_cached.jpg".into(),
            target_px: 96,
        };
        let inflight_art = crate::backend::ArtworkKey {
            url: "https://img.example/private_inflight.jpg".into(),
            target_px: 96,
        };
        let old_art_gen = app.artwork.generation();
        app.artwork.mark_in_flight(cached_art.clone());
        app.artwork.receive(
            old_art_gen,
            cached_art.clone(),
            Some(crate::backend::DecodedImage {
                size: [1, 1],
                rgba: vec![255, 0, 0, 255],
            }),
        );
        assert!(app.artwork.upload_staged(&ctx, &cached_art));
        assert!(app.artwork.get(&cached_art).is_some());
        app.artwork.mark_in_flight(inflight_art.clone());

        // Sign out clears library state, artwork cache + in-flight entries,
        // cached private playlists, and private playlist history entries.
        app.apply(Action::Open(Page::library_playlist(
            "VLLM".into(),
            "Liked Music".into(),
        )));
        app.apply(Action::SignOut);
        let sign_out_attempt = app.auth.attempt;
        app.handle(Event::SignedOut {
            attempt: sign_out_attempt,
            outcome: SignOutOutcome::Complete,
        });
        assert_eq!(app.library.state, LibraryLoad::Idle);
        assert_eq!(app.page, Page::Home);
        assert!(app.artwork.get(&cached_art).is_none());
        // Late response from the pre-sign-out generation is discarded even if
        // the same key was re-requested after sign-out.
        let new_art_gen = app.artwork.generation();
        assert!(new_art_gen > old_art_gen);
        app.artwork.mark_in_flight(inflight_art.clone());
        app.artwork.receive(old_art_gen, inflight_art.clone(), None);
        app.artwork.receive(
            new_art_gen,
            inflight_art.clone(),
            Some(crate::backend::DecodedImage {
                size: [1, 1],
                rgba: vec![0, 255, 0, 255],
            }),
        );
        assert!(app.artwork.upload_staged(&ctx, &inflight_art));
        assert!(
            app.detail
                .get_cached(DetailKind::Playlist, "VLLM", true)
                .is_none()
        );
        assert!(
            !app.back
                .iter()
                .any(|p| p.detail_key() == Some((DetailKind::Playlist, "VLLM")))
        );
    }

    #[test]
    fn start_radio_plays_at_once_and_queues_songs_like_it() {
        let song = |id: &str| crate::backend::PlayTrack {
            id: id.to_string(),
            title: format!("Song {id}"),
            subtitle: "Artist".to_string(),
            artists: Vec::new(),
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        let ids = |app: &App| -> Vec<String> {
            app.playback
                .queue
                .iter()
                .map(|item| item.track.id.clone())
                .collect()
        };
        let mut app = App::new(Backend::offline("offline"));
        // Not Premium: nothing starts.
        app.apply(Action::StartRadio(song("seed")));
        assert!(app.playback.queue.is_empty());

        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: vec![song("old1"), song("old2")],
            start_index: 0,
            from: None,
        });
        app.apply(Action::StartRadio(song("seed")));
        // The seed plays at once, alone, while the radio loads.
        assert_eq!(ids(&app), ["seed"]);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        let Radio::Loading { request, .. } = app.playback.radio else {
            panic!("radio is loading");
        };
        // Songs like it follow, without the seed twice.
        app.handle(Event::RadioLoaded {
            request,
            result: Ok(vec![song("seed"), song("a"), song("b"), song("a")]),
        });
        assert_eq!(ids(&app), ["seed", "a", "b"]);
        assert_eq!(app.playback.radio, Radio::None);
        assert_eq!(app.playback.current_id(), Some("seed"));

        // A radio answer that comes after the user played something else is
        // dropped.
        app.apply(Action::StartRadio(song("seed2")));
        let Radio::Loading { request, .. } = app.playback.radio else {
            panic!("radio is loading");
        };
        app.apply(Action::PlayQueue {
            tracks: vec![song("x")],
            start_index: 0,
            from: None,
        });
        app.handle(Event::RadioLoaded {
            request,
            result: Ok(vec![song("c")]),
        });
        assert_eq!(ids(&app), ["x"]);

        // If the seed already ended, the radio carries on with its first song.
        app.apply(Action::StartRadio(song("seed3")));
        let Radio::Loading { request, .. } = app.playback.radio else {
            panic!("radio is loading");
        };
        let generation = app.playback.generation;
        app.player.push_event_for_test(PlayerEvent::TrackEnded {
            generation,
            error: None,
        });
        while let Some(event) = app.player.poll() {
            app.handle_player_event(event);
        }
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        app.handle(Event::RadioLoaded {
            request,
            result: Ok(vec![song("d")]),
        });
        assert_eq!(app.playback.current_id(), Some("d"));
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });

        // A failure is said in the Queue view; the seed keeps playing.
        app.apply(Action::StartRadio(song("seed4")));
        let Radio::Loading { request, .. } = app.playback.radio else {
            panic!("radio is loading");
        };
        app.handle(Event::RadioLoaded {
            request,
            result: Err("No radio".into()),
        });
        assert_eq!(app.playback.radio, Radio::Failed("No radio".into()));
        assert_eq!(app.playback.current_id(), Some("seed4"));

        // Signing out while a radio loads: its answer starts nothing.
        app.apply(Action::StartRadio(song("seed5")));
        let Radio::Loading { request, .. } = app.playback.radio else {
            panic!("radio is loading");
        };
        app.apply(Action::SignOut);
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert_eq!(app.playback.radio, Radio::None);
        // The sign-out fails, so Premium is back before the radio answers:
        // the answer still starts nothing.
        let attempt = app.auth.attempt;
        app.handle(Event::SignedOut {
            attempt,
            outcome: SignOutOutcome::StillSignedIn("network down".into()),
        });
        assert!(app.auth.has_premium());
        app.handle(Event::RadioLoaded {
            request,
            result: Ok(vec![song("e")]),
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert!(!ids(&app).contains(&"e".to_string()));

        // A radio from the playing song keeps it and replaces what is up next.
        let _ = app.backend.poll();
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: vec![song("p"), song("q"), song("r")],
            start_index: 0,
            from: None,
        });
        let playing = app.playback.queue[0].uid;
        app.apply(Action::RadioFromCurrent);
        assert_eq!(ids(&app), ["p"]);
        assert_eq!(app.playback.queue[0].uid, playing);
        let Radio::Loading { request, seed } = app.playback.radio else {
            panic!("radio is loading");
        };
        assert_eq!(seed, playing);
        while app.backend.poll().is_some() {}
        app.handle(Event::RadioLoaded {
            request,
            result: Ok(vec![song("p"), song("s"), song("t")]),
        });
        assert_eq!(ids(&app), ["p", "s", "t"]);
        assert_eq!(app.playback.index, Some(0));
    }

    #[test]
    fn a_screen_reader_opens_a_song_menu_and_starts_a_radio() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::Open(Page::Search));
        app.apply(Action::Search("airbag".into()));
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            app.apply_actions();
            output
                .platform_output
                .accesskit_update
                .expect("accesskit is on")
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let node = |tree: &egui::accesskit::TreeUpdate, label: &str| {
            tree.nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .map(|(id, node)| (*id, node.clone()))
        };
        let focused_label = |tree: &egui::accesskit::TreeUpdate| {
            tree.nodes
                .iter()
                .find(|(id, _)| *id == tree.focus)
                .and_then(|(_, node)| node.label().map(str::to_string))
        };

        // Drop this offline backend's own failed answer.
        while app.backend.poll().is_some() {}
        app.handle(searched(
            app.search.id,
            Kind::Songs,
            Ok(vec![song("Airbag")]),
        ));
        let tree = draw(&mut app, vec![]);
        let (row, row_node) = node(&tree, "Airbag").expect("the song row is shown");
        assert!(
            row_node.supports_action(egui::accesskit::Action::ShowContextMenu),
            "screen readers can open the row's menu"
        );
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::ShowContextMenu,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: row,
                    data: None,
                },
            )],
        );
        let tree = draw(&mut app, vec![]);
        assert_eq!(focused_label(&tree).as_deref(), Some("Play now"));
        let (radio, _) = node(&tree, "Start radio").expect("the menu offers a radio");
        draw(
            &mut app,
            vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Focus,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: radio,
                    data: None,
                },
            )],
        );
        draw(&mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert_eq!(app.playback.current_id(), Some("Airbag"));
        assert!(matches!(
            app.playback.radio,
            Radio::Loading { .. } | Radio::Failed(_)
        ));

        // The Queue page's button reaches a radio from the keyboard alone,
        // with no song menu, and keeps the playing song going.
        app.apply(Action::ClearUpNext);
        let playing = app.playback.queue[0].uid;
        app.apply(Action::Open(Page::Queue));
        draw(&mut app, vec![]);
        let mut found = false;
        for _ in 0..30 {
            let tree = draw(&mut app, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
            if focused_label(&tree).as_deref() == Some("Start radio") {
                found = true;
                break;
            }
        }
        assert!(found, "Tab reaches the Queue page's Start radio button");
        draw(&mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert!(matches!(app.playback.radio, Radio::Loading { .. }));
        assert_eq!(
            app.playback.queue[0].uid, playing,
            "the song is not restarted"
        );
        assert_eq!(app.playback.index, Some(0));
    }

    #[test]
    fn autoplay_carries_on_with_songs_like_the_last_one() {
        let song = |id: &str| crate::backend::PlayTrack {
            id: id.to_string(),
            title: format!("Song {id}"),
            subtitle: "Artist".to_string(),
            artists: Vec::new(),
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        let end = |app: &mut App| {
            let generation = app.playback.generation;
            app.handle_player_event(PlayerEvent::TrackEnded {
                generation,
                error: None,
            });
        };
        let mut app = App::new(Backend::offline("offline"));
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        assert!(app.autoplay, "autoplay is on by default");
        app.apply(Action::PlayQueue {
            tracks: vec![song("a"), song("b")],
            start_index: 0,
            from: None,
        });
        // Not the last song: the queue just moves on.
        end(&mut app);
        assert_eq!(app.playback.current_id(), Some("b"));
        assert_eq!(app.playback.radio, Radio::None);

        // The last song ends: a radio of it is fetched and plays on arrival.
        let b = app.playback.queue[1].uid;
        end(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        let Radio::Loading { request, seed } = app.playback.radio else {
            panic!("autoplay fetches a radio");
        };
        assert_eq!(seed, b);
        while app.backend.poll().is_some() {}
        app.handle(Event::RadioLoaded {
            request,
            result: Ok(vec![song("b"), song("c"), song("d")]),
        });
        assert_eq!(app.playback.current_id(), Some("c"));
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });

        // Stop while a radio loads: its answer starts nothing.
        app.apply(Action::PlayQueue {
            tracks: vec![song("g")],
            start_index: 0,
            from: None,
        });
        end(&mut app);
        let Radio::Loading { request, .. } = app.playback.radio else {
            panic!("autoplay fetches a radio");
        };
        app.media_command(&egui::Context::default(), Command::Stop);
        assert_eq!(app.playback.radio, Radio::None);
        app.handle(Event::RadioLoaded {
            request,
            result: Ok(vec![song("h")]),
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);

        // A radio for an earlier song, or one that failed, does not stop
        // the next song's own; a stale seek error does not either.
        app.apply(Action::PlayQueue {
            tracks: vec![song("i")],
            start_index: 0,
            from: None,
        });
        end(&mut app);
        let Radio::Loading { request: for_i, .. } = app.playback.radio else {
            panic!("autoplay fetches a radio");
        };
        app.apply(Action::AddToQueue(song("j")));
        assert_eq!(app.playback.current_id(), Some("j"));
        // i's answer arriving while j plays is not queued after j.
        app.handle(Event::RadioLoaded {
            request: for_i,
            result: Ok(vec![song("from-i")]),
        });
        assert_eq!(app.playback.radio, Radio::None);
        assert_eq!(app.playback.queue.len(), 2);
        app.playback.error = Some("Could not seek".into());
        end(&mut app);
        let Radio::Loading {
            request: for_j,
            seed,
        } = app.playback.radio
        else {
            panic!("j gets its own radio");
        };
        assert_eq!(seed, app.playback.queue[1].uid);
        assert!(app.playback.error.is_none());
        app.handle(Event::RadioLoaded {
            request: for_i,
            result: Ok(vec![song("from-i")]),
        });
        assert_eq!(
            app.playback.status,
            PlayStatus::Stopped,
            "i's radio is stale"
        );
        app.handle(Event::RadioLoaded {
            request: for_j,
            result: Err("No radio".into()),
        });
        app.apply(Action::AddToQueue(song("k")));
        end(&mut app);
        assert!(
            matches!(app.playback.radio, Radio::Loading { .. }),
            "a failed radio does not block the next"
        );

        // A manual radio for the last song plays on despite an earlier
        // seek error, once the song has played to its end.
        app.apply(Action::PlayQueue {
            tracks: vec![song("m")],
            start_index: 0,
            from: None,
        });
        app.apply(Action::RadioFromCurrent);
        let Radio::Loading {
            request: manual, ..
        } = app.playback.radio
        else {
            panic!("radio is loading");
        };
        app.playback.error = Some("Could not seek".into());
        end(&mut app);
        assert_eq!(
            app.playback.radio,
            Radio::Loading {
                request: manual,
                seed: app.playback.queue[0].uid
            }
        );
        app.handle(Event::RadioLoaded {
            request: manual,
            result: Ok(vec![song("n")]),
        });
        assert_eq!(app.playback.current_id(), Some("n"));
        app.apply(Action::PlayQueue {
            tracks: vec![song("k2")],
            start_index: 0,
            from: None,
        });
        end(&mut app);

        // Clearing a radio for the last song keeps Autoplay from starting
        // another when that song ends.
        app.apply(Action::PlayQueue {
            tracks: vec![song("p")],
            start_index: 0,
            from: None,
        });
        app.apply(Action::RadioFromCurrent);
        app.apply(Action::ClearUpNext);
        end(&mut app);
        assert_eq!(app.playback.radio, Radio::None);
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        app.apply(Action::PlayQueue {
            tracks: vec![song("k3")],
            start_index: 0,
            from: None,
        });
        end(&mut app);

        // Turning Autoplay off cancels the radio it started.
        app.apply(Action::ToggleAutoplay);
        assert_eq!(app.playback.radio, Radio::None);
        app.apply(Action::ToggleAutoplay);
        assert!(app.autoplay);

        // A song that stops with an error does not start a radio.
        app.apply(Action::PlayQueue {
            tracks: vec![song("e")],
            start_index: 0,
            from: None,
        });
        let generation = app.playback.generation;
        app.handle_player_event(PlayerEvent::TrackEnded {
            generation,
            error: Some("broken pipe".into()),
        });
        assert_eq!(app.playback.radio, Radio::None);

        // Turned off, the queue just stops at its end.
        app.apply(Action::ToggleAutoplay);
        assert!(!app.autoplay);
        assert!(!app.current_settings().autoplay, "the choice is saved");
        app.apply(Action::PlayQueue {
            tracks: vec![song("f")],
            start_index: 0,
            from: None,
        });
        end(&mut app);
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert_eq!(app.playback.radio, Radio::None);
    }

    #[test]
    fn clear_up_next_beats_a_radio_landing_on_the_same_frame() {
        let track = |id: &str, title: &str| crate::backend::PlayTrack {
            id: id.into(),
            title: title.into(),
            subtitle: "Artist".into(),
            artists: vec![],
            album: None,
            duration_secs: None,
            artwork: None,
        };
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            app.apply_actions();
            output
        };
        app.apply(Action::PlayQueue {
            tracks: vec![track("a", "A")],
            start_index: 0,
            from: None,
        });
        app.apply(Action::Open(Page::Queue));
        let generation = app.playback.generation;
        app.handle_player_event(PlayerEvent::TrackEnded {
            generation,
            error: None,
        });
        let Radio::Loading { request, .. } = app.playback.radio else {
            panic!("autoplay fetches a radio");
        };
        // Drop this offline backend's own failed answer.
        while app.backend.poll().is_some() {}
        let shown = draw(&mut app, vec![]);
        let bounds = shown
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Clear up next"))
            .and_then(|(_, n)| n.bounds())
            .expect("Clear up next is shown");
        let pos = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        app.backend.push_event_for_test(Event::RadioLoaded {
            request,
            result: Ok(vec![track("b", "B"), track("c", "C")]),
        });
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &mut app,
            vec![egui::Event::PointerMoved(pos), button(true), button(false)],
        );
        assert_eq!(app.playback.current_id(), Some("a"));
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert_eq!(app.playback.queue.len(), 1);
    }

    #[test]
    fn the_mini_player_shrinks_the_window_and_comes_back() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 650.0),
                )),
                events,
                ..Default::default()
            };
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .inner_rect = Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 650.0),
            ));
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            app.apply_actions();
            let commands = output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.commands.clone())
                .unwrap_or_default();
            let names: Vec<String> = output
                .platform_output
                .accesskit_update
                .expect("accesskit is on")
                .nodes
                .iter()
                .filter_map(|(_, n)| n.label().map(str::to_string))
                .collect();
            (commands, names)
        };
        let shortcut = egui::Event::Key {
            key: egui::Key::M,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        };
        let (_, names) = draw(&mut app, vec![]);
        assert!(
            names.iter().any(|n| n == "Mini player"),
            "the bar offers it"
        );

        let (commands, _) = draw(&mut app, vec![shortcut.clone()]);
        assert!(app.mini);
        assert!(commands.contains(&egui::ViewportCommand::InnerSize(ui::mini::SIZE)));
        assert!(commands.contains(&egui::ViewportCommand::WindowLevel(
            egui::WindowLevel::AlwaysOnTop
        )));
        let (_, names) = draw(&mut app, vec![]);
        assert!(names.iter().any(|n| n == "Full window"));
        assert!(
            !names.iter().any(|n| n == "Home"),
            "only the player is drawn"
        );

        // Going to a page brings back the full window at its old size.
        app.apply(Action::Open(Page::Search));
        assert!(!app.mini);
        let (commands, _) = draw(&mut app, vec![]);
        assert!(commands.contains(&egui::ViewportCommand::InnerSize(egui::vec2(1000.0, 650.0))));
        assert!(commands.contains(&egui::ViewportCommand::WindowLevel(
            egui::WindowLevel::Normal
        )));
        assert_eq!(app.page, Page::Search);
    }

    #[test]
    fn the_heart_likes_the_playing_song_and_goes_back_if_saving_fails() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline("offline"));
        theme::apply(&ctx, &app.palette);
        let draw = |app: &mut App| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 600.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            app.apply_actions();
            output
                .platform_output
                .accesskit_update
                .expect("accesskit is on")
        };
        let has = |tree: &egui::accesskit::TreeUpdate, label: &str| {
            tree.nodes.iter().any(|(_, n)| n.label() == Some(label))
        };
        let song = crate::backend::PlayTrack {
            id: "v1".into(),
            title: "Song".into(),
            subtitle: "Artist".into(),
            artists: vec![],
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: vec![song],
            start_index: 0,
            from: None,
        });
        let tree = draw(&mut app);
        assert!(
            has(&tree, "Like"),
            "signed in, the playing song has a heart"
        );

        // The click shows at once; this offline backend then fails the save,
        // and the heart goes back with the reason.
        app.apply(Action::SetLike {
            video_id: "v1".into(),
            liked: true,
        });
        assert!(app.likes.liked("v1"));
        for _ in 0..50 {
            if app.likes.error_for("v1").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            draw(&mut app);
        }
        assert!(!app.likes.liked("v1"));
        assert_eq!(
            app.likes.error_for("v1"),
            Some("Sign in again to like songs.")
        );
        // A screen reader hears why, not just the colour change.
        assert!(has(&draw(&mut app), "Like. Sign in again to like songs."));

        // Signed out, there is no heart.
        app.auth.status = AuthStatus::SignedOut;
        app.auth.attempt += 1;
        assert!(!has(&draw(&mut app), "Like"));
    }

    #[test]
    fn an_open_liked_music_page_follows_saved_likes() {
        let mut app = App::new(Backend::offline("offline"));
        let song = |id: &str| crate::backend::PlayTrack {
            id: id.into(),
            title: format!("Song {id}"),
            subtitle: "Artist".into(),
            artists: vec![],
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        app.playback.replace_queue(vec![song("new")], None);
        app.page = Page::Detail {
            kind: DetailKind::Playlist,
            id: "VLLM".into(),
            title: "Liked Music".into(),
            from_library: true,
        };
        app.detail.current = Some(DetailLoad::Loaded(Detail::Playlist(
            crate::backend::PlaylistDetail {
                id: "VLLM".into(),
                title: "Liked Music".into(),
                subtitle: String::new(),
                artwork: None,
                description: None,
                tracks: vec![crate::backend::TrackRow::from_play_track(&song("old"))],
                next_page: None,
            },
        )));
        let ids = |app: &App| match &app.detail.current {
            Some(DetailLoad::Loaded(Detail::Playlist(p))) => {
                p.tracks.iter().map(|t| t.id.clone()).collect::<Vec<_>>()
            }
            _ => panic!("the page is loaded"),
        };
        let (_, _, request) = app.likes.set("new", true).unwrap();
        app.handle(Event::LikeSaved {
            video_id: "new".into(),
            request,
            result: Ok(()),
        });
        assert_eq!(ids(&app), ["new", "old"], "a new like shows at the top");
        let (_, _, request) = app.likes.set("old", false).unwrap();
        app.handle(Event::LikeSaved {
            video_id: "old".into(),
            request,
            result: Ok(()),
        });
        assert_eq!(ids(&app), ["new"], "a removed like leaves at once");
    }

    #[test]
    fn liked_music_loaded_after_a_save_keeps_the_saved_likes() {
        let mut app = App::new(Backend::offline("offline"));
        let song = |id: &str| crate::backend::PlayTrack {
            id: id.into(),
            title: format!("Song {id}"),
            subtitle: "Artist".into(),
            artists: vec![],
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: vec![song("new")],
            start_index: 0,
            from: None,
        });
        app.apply(Action::SetLike {
            video_id: "new".into(),
            liked: true,
        });
        // The queue moves on before the save lands; the row was kept.
        app.apply(Action::PlayQueue {
            tracks: vec![song("other")],
            start_index: 0,
            from: None,
        });
        let (_, _, request) = app.likes.set("old", false).unwrap();
        app.handle(Event::LikeSaved {
            video_id: "old".into(),
            request,
            result: Ok(()),
        });
        // The like was the save just before.
        let like_request = request - 1;
        app.handle(Event::LikeSaved {
            video_id: "new".into(),
            request: like_request,
            result: Ok(()),
        });
        // A page fetched before YouTube Music caught up.
        app.page = Page::Detail {
            kind: DetailKind::Playlist,
            id: "VLLM".into(),
            title: "Liked Music".into(),
            from_library: true,
        };
        app.handle(Event::DetailLoaded {
            request: app.detail.request,
            kind: DetailKind::Playlist,
            id: "VLLM".into(),
            result: Ok(Detail::Playlist(crate::backend::PlaylistDetail {
                id: "VLLM".into(),
                title: "Liked Music".into(),
                subtitle: String::new(),
                artwork: None,
                description: None,
                tracks: vec![
                    crate::backend::TrackRow::from_play_track(&song("old")),
                    crate::backend::TrackRow::from_play_track(&song("kept")),
                ],
                next_page: None,
            })),
        });
        let Some(DetailLoad::Loaded(Detail::Playlist(page))) = &app.detail.current else {
            panic!("the page is loaded");
        };
        let ids: Vec<_> = page.tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["new", "kept"]);
        assert_eq!(page.tracks[0].title, "Song new");
    }

    #[test]
    fn saving_to_a_playlist_updates_its_open_page_even_after_closing() {
        let mut app = App::new(Backend::offline("offline"));
        let song = crate::backend::PlayTrack {
            id: "v1".into(),
            title: "Song".into(),
            subtitle: "Artist".into(),
            artists: vec![],
            album: None,
            duration_secs: Some(200),
            artwork: None,
        };
        app.apply(Action::OpenSaveToPlaylist {
            track: song.clone(),
            return_focus: None,
        });
        assert!(app.save_to.is_none(), "signed out: no dialog");
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::OpenSaveToPlaylist {
            track: song.clone(),
            return_focus: None,
        });
        let request = app.save_request;
        app.handle(Event::PlaylistChoicesLoaded {
            video_id: "v1".into(),
            request,
            result: Ok(vec![crate::backend::PlaylistChoice {
                id: "PL1".into(),
                title: "j".into(),
                contains: false,
            }]),
        });
        app.page = Page::Detail {
            kind: DetailKind::Playlist,
            id: "VLPL1".into(),
            title: "j".into(),
            from_library: true,
        };
        app.detail.current = Some(DetailLoad::Loaded(Detail::Playlist(
            crate::backend::PlaylistDetail {
                id: "VLPL1".into(),
                title: "j".into(),
                subtitle: String::new(),
                artwork: None,
                description: None,
                tracks: vec![],
                next_page: None,
            },
        )));
        app.apply(Action::SetInPlaylist {
            playlist_id: "PL1".into(),
            add: true,
        });
        app.apply(Action::CloseSaveToPlaylist);
        assert!(app.save_to.is_none());
        // Opened again before the add lands: the checkmark is still there.
        app.apply(Action::OpenSaveToPlaylist {
            track: song.clone(),
            return_focus: None,
        });
        let list = app.save_request;
        app.handle(Event::PlaylistChoicesLoaded {
            video_id: "v1".into(),
            request: list,
            result: Ok(vec![crate::backend::PlaylistChoice {
                id: "PL1".into(),
                title: "j".into(),
                contains: false,
            }]),
        });
        assert!(app.save_edits.shown("v1", "PL1", false));
        // Unchecked there: it waits for the add rather than racing it.
        app.apply(Action::SetInPlaylist {
            playlist_id: "PL1".into(),
            add: false,
        });
        app.apply(Action::CloseSaveToPlaylist);
        app.handle(Event::PlaylistEditSaved {
            video_id: "v1".into(),
            playlist_id: "PL1".into(),
            request: 1,
            result: Ok(()),
        });
        let Some(DetailLoad::Loaded(Detail::Playlist(page))) = &app.detail.current else {
            panic!("the page is loaded");
        };
        assert_eq!(page.tracks.len(), 1, "the add landed");
        assert_eq!(page.tracks[0].id, "v1");
        // A copy of the playlist fetched before the add still shows it.
        app.handle(Event::DetailLoaded {
            request: app.detail.request,
            kind: DetailKind::Playlist,
            id: "VLPL1".into(),
            result: Ok(Detail::Playlist(crate::backend::PlaylistDetail {
                id: "VLPL1".into(),
                title: "j".into(),
                subtitle: String::new(),
                artwork: None,
                description: None,
                tracks: vec![],
                next_page: None,
            })),
        });
        let Some(DetailLoad::Loaded(Detail::Playlist(page))) = &app.detail.current else {
            panic!("the page is loaded");
        };
        assert_eq!(page.tracks.len(), 1);
        // The removal that waited went out and fails: the dialog comes back
        // to say so, and what YouTube Music lists next is trusted, since the
        // removal may have gone through.
        app.handle(Event::PlaylistEditSaved {
            video_id: "v1".into(),
            playlist_id: "PL1".into(),
            request: 2,
            result: Err("offline".into()),
        });
        let save = app.save_to.as_ref().expect("the dialog says so");
        assert_eq!(app.save_edits.error_for("v1", "PL1"), Some("offline"));
        assert!(!known_in_playlist(
            &app.playlist_edits,
            &save.track.id,
            "PL1",
            false
        ));
    }

    #[test]
    fn a_home_shelf_whose_call_failed_keeps_its_rows() {
        let mut app = App::new(Backend::offline("offline"));
        let row = |id: &str| crate::backend::Row {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            length: None,
            duration_secs: None,
            artwork: None,
            artists: Vec::new(),
            album: None,
        };
        let attempt = app.auth.attempt;
        app.home.for_you_request = 1;
        app.handle(Event::ForYouLoaded {
            attempt,
            request: 1,
            result: Ok(crate::backend::ForYouUpdate {
                mixes: Some(vec![row("RDEM1")]),
                recent: Some(vec![row("UC1")]),
            }),
        });
        app.home.for_you_request = 2;
        app.handle(Event::ForYouLoaded {
            attempt,
            request: 2,
            result: Ok(crate::backend::ForYouUpdate {
                mixes: Some(vec![]),
                recent: None,
            }),
        });
        let for_you = app.home.for_you.as_ref().expect("shelves");
        assert!(for_you.mixes.is_empty(), "an empty answer empties it");
        assert_eq!(for_you.recent[0].id, "UC1", "a failed one keeps its rows");
        // An answer for an older request changes nothing.
        app.handle(Event::ForYouLoaded {
            attempt,
            request: 1,
            result: Ok(crate::backend::ForYouUpdate {
                mixes: Some(vec![row("RDEM9")]),
                recent: None,
            }),
        });
        assert!(app.home.for_you.as_ref().unwrap().mixes.is_empty());
        // A sign-out in flight keeps the shelves; a finished one drops them.
        app.auth.status = AuthStatus::SigningOut {
            previous_premium: PremiumStatus::Premium,
        };
        app.sync_for_you();
        assert_eq!(app.home.for_you.as_ref().unwrap().recent[0].id, "UC1");
        app.auth.status = AuthStatus::SignedOut;
        app.sync_for_you();
        assert!(app.home.for_you.is_none());
    }

    #[test]
    fn the_app_icon_is_a_full_opaque_tile_with_clear_corners() {
        let icon = app_icon();
        let side = APP_ICON_SIDE as usize;
        assert_eq!(icon.rgba.len(), side * side * 4);
        let pixel = |x: usize, y: usize| &icon.rgba[(y * side + x) * 4..][..4];
        assert_eq!(pixel(0, 0)[3], 0, "the padding is transparent");
        // Just inside the tile's left edge, halfway down: the red background.
        let edge = pixel(side * 3 / 20, side / 2);
        assert_eq!(edge[3], 255);
        assert!(edge[0] > 150 && edge[1] < 80 && edge[2] < 80, "{edge:?}");
    }

    #[test]
    fn the_sidebar_knows_which_playlist_is_playing() {
        use crate::backend::PlayTrack;
        let track = |id: &str| PlayTrack {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            artists: vec![],
            album: None,
            duration_secs: None,
            artwork: None,
        };
        let mut app = App::new(Backend::offline("offline"));
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.apply(Action::PlayQueue {
            tracks: vec![track("v1"), track("v2")],
            start_index: 0,
            from: Some("VLPL1".into()),
        });
        assert_eq!(app.playback.playing_from(), Some("VLPL1"));
        // Adding to the queue keeps where it came from.
        app.apply(Action::AddToQueue(track("v3")));
        assert_eq!(app.playback.playing_from(), Some("VLPL1"));
        // Starting a radio keeps the mark while the playlist's song plays.
        app.apply(Action::RadioFromCurrent);
        assert_eq!(app.playback.playing_from(), Some("VLPL1"));
        // A song queued later is not the playlist's, even when it plays.
        app.apply(Action::AddToQueue(track("v5")));
        let added = app.playback.queue.len() - 1;
        app.playback.index = Some(added);
        assert_eq!(app.playback.queue[added].track.id, "v5");
        assert_eq!(app.playback.playing_from(), None);
        // Stopped music marks nothing.
        app.playback.index = Some(0);
        assert_eq!(app.playback.playing_from(), Some("VLPL1"));
        app.playback.status = PlayStatus::Stopped;
        assert_eq!(app.playback.playing_from(), None);
        // Songs started from search come from no playlist.
        app.apply(Action::PlayQueue {
            tracks: vec![track("v4")],
            start_index: 0,
            from: None,
        });
        assert_eq!(app.playback.playing_from(), None);
    }

    #[test]
    fn a_song_started_during_setup_waits_and_then_plays() {
        use crate::backend::PlayTrack;
        use crate::tools::Progress;
        let track = |id: &str| PlayTrack {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            artists: vec![],
            album: None,
            duration_secs: None,
            artwork: None,
        };
        let mut app = App::new(Backend::offline("offline"));
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.handle_setup(SetupUpdate::Missing { system: false });
        app.handle_setup(SetupUpdate::Downloading(Progress {
            done: 12_000_000,
            total: Some(54_200_000),
        }));
        assert_eq!(
            app.playback.setup_notice.as_deref(),
            Some("Setting up playback… 12 of 55 MB")
        );
        app.apply(Action::PlayQueue {
            tracks: vec![track("v1")],
            start_index: 0,
            from: None,
        });
        // Shown as the playing song at once, waiting on yt-dlp.
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        assert!(app.waiting_for_setup);
        let generation = app.playback.generation;
        app.handle_setup(SetupUpdate::Ready);
        assert!(!app.waiting_for_setup);
        assert_eq!(app.playback.setup_notice, None);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        assert!(app.playback.generation > generation, "started for real");
    }

    #[test]
    fn a_failed_setup_says_why_and_offers_another_try() {
        use crate::backend::PlayTrack;
        let mut app = App::new(Backend::offline("offline"));
        app.auth.status = AuthStatus::SignedIn {
            premium: PremiumStatus::Premium,
            sign_out_error: None,
        };
        app.handle_setup(SetupUpdate::Missing { system: false });
        app.apply(Action::PlayQueue {
            tracks: vec![PlayTrack {
                id: "v1".into(),
                title: "v1".into(),
                subtitle: String::new(),
                artists: vec![],
                album: None,
                duration_secs: None,
                artwork: None,
            }],
            start_index: 0,
            from: None,
        });
        app.handle_setup(SetupUpdate::Failed {
            why: "Could not reach GitHub.".into(),
            system: false,
        });
        assert_eq!(app.playback.status, PlayStatus::Stopped);
        assert!(
            app.playback
                .error
                .as_deref()
                .unwrap()
                .contains("Could not reach GitHub.")
        );
        assert!(app.playback.setup_failed);
        // Trying again shows the new attempt, and a new failure its reason.
        app.apply(Action::RetrySetup);
        assert_eq!(app.playback.error, None);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        app.handle_setup(SetupUpdate::Failed {
            why: "GitHub answered 503.".into(),
            system: false,
        });
        assert!(app.playback.error.as_deref().unwrap().contains("503"));
        // Trying again and succeeding plays the song and clears the error.
        app.apply(Action::RetrySetup);
        app.handle_setup(SetupUpdate::Ready);
        assert_eq!(app.playback.error, None);
        assert_eq!(app.playback.status, PlayStatus::Loading { paused: false });
        // With a system yt-dlp, a failed download changes nothing.
        let mut app = App::new(Backend::offline("offline"));
        app.handle_setup(SetupUpdate::Missing { system: true });
        app.handle_setup(SetupUpdate::Failed {
            why: "Could not reach GitHub.".into(),
            system: true,
        });
        assert_eq!(app.setup, Setup::Ready);
        assert_eq!(app.playback.setup_notice, None);
    }

    #[test]
    fn a_refused_stream_looks_for_a_newer_yt_dlp_once_an_hour() {
        let mut app = App::new(Backend::offline("offline"));
        app.update_yt_dlp_if_refused("This song is unavailable.");
        assert_eq!(app.forced_update_at, None);
        app.update_yt_dlp_if_refused(crate::player::REFUSED);
        let first = app.forced_update_at.expect("looked");
        app.update_yt_dlp_if_refused(&format!("Stopped early: {}", crate::player::REFUSED));
        assert_eq!(
            app.forced_update_at,
            Some(first),
            "not again within the hour"
        );
    }
}
