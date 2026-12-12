//! Network work for the app window. Searches and sign-in run on a small tokio
//! runtime of their own, never on the UI thread; each result comes back as an
//! [`Event`] and wakes the window to draw it.

use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::settings::{SETTINGS_PATH, Settings};
use rustypipe::cache::CacheStorage;
use rustypipe::client::RustyPipe;
use rustypipe::error::AuthError;
use rustypipe::model::{
    AlbumItem, AlbumType, ArtistItem, MusicAlbum, MusicArtist, MusicPlaylist, MusicPlaylistItem,
    Thumbnail, TrackItem, paginator::ContinuationEndpoint, richtext::RichText,
};

/// Fixed HTTPS page where users enter their one-time Google sign-in code.
pub const DEVICE_LOGIN_URL: &str = "https://www.google.com/device";

const CACHE_DIR: &str = "cache";
const METADATA_CACHE_PATH: &str = "cache/metadata.json";
const AUTH_CACHE_PATH: &str = "cache/auth.json";

/// Counter for unique temporary file names during atomic writes.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The kinds of search result, one tab each, in tab order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Kind {
    #[default]
    Songs,
    Albums,
    Artists,
    Playlists,
}

impl Kind {
    pub const ALL: [Self; 4] = [Self::Songs, Self::Albums, Self::Artists, Self::Playlists];

    pub fn label(self) -> &'static str {
        match self {
            Self::Songs => "Songs",
            Self::Albums => "Albums",
            Self::Artists => "Artists",
            Self::Playlists => "Playlists",
        }
    }
}

/// One search result, already in the words the list shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: String,
    pub title: String,
    /// Artists, album, year: what tells two results with one title apart.
    pub subtitle: String,
    /// A song's length, shown at the right edge.
    pub length: Option<String>,
    /// Song duration in seconds, when known.
    pub duration_secs: Option<u32>,
    /// HTTPS thumbnail URL for list artwork, if available.
    pub artwork: Option<String>,
    /// Clickable artist credits for song rows (empty on album/artist/playlist rows).
    pub artists: Vec<ArtistRef>,
    /// Clickable album credit for song rows (`None` on album/artist/playlist rows).
    pub album: Option<AlbumRef>,
}

/// Which kind of detail page a user opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DetailKind {
    Album,
    Artist,
    Playlist,
}

impl DetailKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Album => "Album",
            Self::Artist => "Artist",
            Self::Playlist => "Playlist",
        }
    }
}

/// An artist credit that can be opened when its channel ID is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistRef {
    pub id: Option<String>,
    pub name: String,
}

/// An album credit that can be opened when its browse ID is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumRef {
    pub id: Option<String>,
    pub name: String,
}

/// A song row inside an album, artist, or playlist view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackRow {
    pub id: String,
    pub number: Option<u16>,
    pub title: String,
    pub subtitle: String,
    pub length: Option<String>,
    /// Song duration in seconds, when known.
    pub duration_secs: Option<u32>,
    /// HTTPS thumbnail URL for tracks shown outside an album tracklist.
    pub artwork: Option<String>,
    /// Clickable artist credits shown on the subtitle line.
    pub artists: Vec<ArtistRef>,
    /// Clickable album credit shown on the subtitle line.
    pub album: Option<AlbumRef>,
}

/// Metadata for a playable song in the playback queue and Now Playing bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayTrack {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub artists: Vec<ArtistRef>,
    pub album: Option<AlbumRef>,
    pub duration_secs: Option<u32>,
    pub artwork: Option<String>,
}

impl TrackRow {
    /// A playlist row for a song known from the queue.
    pub fn from_play_track(track: &PlayTrack) -> Self {
        Self {
            id: track.id.clone(),
            number: None,
            title: track.title.clone(),
            subtitle: track.subtitle.clone(),
            length: track.duration_secs.map(length),
            duration_secs: track.duration_secs,
            artwork: track.artwork.clone(),
            artists: track.artists.clone(),
            album: track.album.clone(),
        }
    }
}

impl PlayTrack {
    pub fn from_song_row(row: &Row) -> Self {
        Self {
            id: row.id.clone(),
            title: row.title.clone(),
            subtitle: row.subtitle.clone(),
            artists: row.artists.clone(),
            album: row.album.clone(),
            duration_secs: row.duration_secs,
            artwork: row.artwork.clone(),
        }
    }

    pub fn from_track_row(
        track: &TrackRow,
        fallback_artists: &[ArtistRef],
        fallback_album: Option<&AlbumRef>,
        fallback_artwork: Option<&str>,
    ) -> Self {
        let artists = if track.artists.is_empty() {
            fallback_artists.to_vec()
        } else {
            track.artists.clone()
        };
        let album = track.album.clone().or_else(|| fallback_album.cloned());
        let subtitle = if !track.subtitle.is_empty() {
            track.subtitle.clone()
        } else {
            artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let artwork = track
            .artwork
            .clone()
            .or_else(|| fallback_artwork.map(str::to_string));
        Self {
            id: track.id.clone(),
            title: track.title.clone(),
            subtitle,
            artists,
            album,
            duration_secs: track.duration_secs,
            artwork,
        }
    }
}

/// Full metadata for an album page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumDetail {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub artwork: Option<String>,
    pub artists: Vec<ArtistRef>,
    pub description: Option<String>,
    pub tracks: Vec<TrackRow>,
}

/// Opaque continuation needed to fetch the next page of a playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaylistContinuation {
    RustyPipe {
        ctoken: String,
        endpoint: ContinuationEndpoint,
        visitor_data: Option<String>,
    },
    TvBrowse {
        token: String,
    },
}

/// One section (Playlists or Albums) of the signed-in user's YouTube Music
/// library. Preserves a remaining continuation token and seen-token set when a
/// large library exceeds the per-batch page cap so the user can browse loaded
/// rows and load more on demand without looping.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LibrarySection {
    pub rows: Vec<Row>,
    pub next_token: Option<String>,
    pub seen_tokens: std::collections::HashSet<String>,
}

/// User's saved YouTube Music playlists and albums loaded via TV OAuth.
/// Each section preserves its own error so a partial failure shows an error and
/// Retry instead of looking like an empty library.
#[derive(Clone, Debug, PartialEq)]
pub struct LibraryData {
    pub playlists: Result<LibrarySection, String>,
    pub albums: Result<LibrarySection, String>,
}

impl Default for LibraryData {
    fn default() -> Self {
        Self {
            playlists: Ok(LibrarySection::default()),
            albums: Ok(LibrarySection::default()),
        }
    }
}

/// Another page of tracks fetched for an open playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistPage {
    pub tracks: Vec<TrackRow>,
    pub next_page: Option<PlaylistContinuation>,
}

/// Full metadata for a playlist page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistDetail {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub artwork: Option<String>,
    pub description: Option<String>,
    pub tracks: Vec<TrackRow>,
    pub next_page: Option<PlaylistContinuation>,
}

/// Full metadata for an artist page.
#[derive(Clone, Debug, PartialEq)]
pub struct ArtistDetail {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub artwork: Option<String>,
    pub description: Option<String>,
    pub top_songs: Vec<TrackRow>,
    pub albums: Vec<Row>,
    pub playlists: Vec<Row>,
    pub similar_artists: Vec<Row>,
}

/// Loaded content for an album, artist, or playlist page.
#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    Album(AlbumDetail),
    Artist(ArtistDetail),
    Playlist(PlaylistDetail),
}

/// Home's part for a signed-in user.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForYou {
    /// Mixes of the artists the user subscribes to: radio playlist ids
    /// ("RDEM…"), opened as playlists.
    pub mixes: Vec<Row>,
    /// Playlists, albums and artists the user went to lately.
    pub recent: Vec<Row>,
}

/// What a load of Home's signed-in part found: `None` for a shelf whose
/// call failed, so what it showed before stays.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForYouUpdate {
    pub mixes: Option<Vec<Row>>,
    pub recent: Option<Vec<Row>>,
}

impl ForYou {
    pub fn is_empty(&self) -> bool {
        self.mixes.is_empty() && self.recent.is_empty()
    }
}

/// Browseable sections shown on the Home page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HomeFeed {
    pub new_releases: Vec<Row>,
    pub top_artists: Vec<Row>,
    pub charts: Vec<Row>,
}

impl HomeFeed {
    pub fn is_empty(&self) -> bool {
        self.new_releases.is_empty() && self.top_artists.is_empty() && self.charts.is_empty()
    }
}

impl Detail {
    pub fn kind(&self) -> DetailKind {
        match self {
            Self::Album(_) => DetailKind::Album,
            Self::Artist(_) => DetailKind::Artist,
            Self::Playlist(_) => DetailKind::Playlist,
        }
    }
}

/// Identifies one cover artwork request by HTTPS URL and target square pixels.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ArtworkKey {
    pub url: String,
    pub target_px: u32,
}

/// Decoded square RGBA pixels ready to upload to an egui texture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

/// Whether the signed-in Google account has YouTube Music Premium entitlement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PremiumStatus {
    #[default]
    Checking,
    Premium,
    Free,
    Failed(String),
}

/// The public code a user enters at [`DEVICE_LOGIN_URL`] to sign in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCode {
    pub user_code: String,
}

/// Outcome of signing out, preserving whether Google actually revoked the
/// session when local disk cleanup fails.
#[derive(Debug, PartialEq, Eq)]
pub enum SignOutOutcome {
    /// Revoked with Google (or already gone) and removed locally.
    Complete,
    /// Could not reach Google to revoke, so the session is still active.
    StillSignedIn(String),
    /// Revoked with Google, but the local session file could not be removed.
    RevokedLocallyLeft(String),
}

/// What the backend has to tell the window.
/// A step in getting Yumu's own yt-dlp (see [`Backend::prepare_playback`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupUpdate {
    /// Yumu's own copy is installed and playback uses it.
    Ready,
    /// Not installed yet; `system` says whether a yt-dlp on PATH can play
    /// meanwhile.
    Missing { system: bool },
    /// Downloading; once all bytes are in, it is being unpacked and readied.
    Downloading(crate::tools::Progress),
    /// Getting it failed.
    Failed { why: String, system: bool },
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// How far getting Yumu's own yt-dlp has come.
    Setup(SetupUpdate),
    /// Search terms that complete what is typed in the search field.
    /// Failures are quiet: the field just shows no suggestions.
    Suggested { request: u64, terms: Vec<String> },
    Searched {
        /// Which search this answers: each submitted search gets a new number,
        /// so an answer to an earlier one, even for the same text, is known.
        search: u64,
        kind: Kind,
        result: Result<Vec<Row>, String>,
    },
    /// Home page sections finished loading.
    HomeLoaded {
        request: u64,
        result: Result<HomeFeed, String>,
    },
    /// An album, artist, or playlist page finished loading.
    DetailLoaded {
        request: u64,
        kind: DetailKind,
        id: String,
        result: Result<Detail, String>,
    },
    /// Another page of tracks for an open playlist finished loading.
    PlaylistMoreLoaded {
        request: u64,
        id: String,
        result: Result<PlaylistPage, String>,
    },
    /// Whether a previously saved Google sign-in is still valid on startup or
    /// retry, or why reading/checking/updating the saved session failed.
    AuthChecked {
        attempt: u64,
        result: Result<bool, String>,
    },
    /// A one-time code arrived for a sign-in attempt, or fetching it failed.
    SignInCode {
        attempt: u64,
        result: Result<DeviceCode, String>,
    },
    /// A sign-in attempt was approved by Google and is waiting for the UI to
    /// accept it before writing credentials to disk.
    SignInApproved { attempt: u64 },
    /// A sign-in attempt finished (persisted, expired, or failed).
    SignInFinished {
        attempt: u64,
        result: Result<(), String>,
    },
    /// Signing out finished.
    SignedOut {
        attempt: u64,
        outcome: SignOutOutcome,
    },
    /// YouTube Music Premium entitlement check finished for a signed-in session.
    PremiumChecked {
        attempt: u64,
        request: u64,
        result: Result<bool, String>,
    },
    /// The signed-in user's artist mixes and recent picks for Home loaded.
    ForYouLoaded {
        attempt: u64,
        request: u64,
        result: Result<ForYouUpdate, String>,
    },
    /// User's signed-in YouTube Music library (playlists and albums) loaded.
    LibraryLoaded {
        attempt: u64,
        request: u64,
        result: Result<LibraryData, String>,
    },
    /// Another batch of saved playlists or albums loaded for a large Library.
    LibraryMoreLoaded {
        attempt: u64,
        request: u64,
        playlists: bool,
        result: Result<LibrarySection, String>,
    },
    /// Songs like a seed song loaded, for "Start radio".
    RadioLoaded {
        request: u64,
        result: Result<Vec<PlayTrack>, String>,
    },
    /// Whether the signed-in user likes a song.
    LikeLoaded {
        video_id: String,
        request: u64,
        result: Result<bool, String>,
    },
    /// A like or its removal was saved, or failed.
    LikeSaved {
        video_id: String,
        request: u64,
        result: Result<(), String>,
    },
    /// The playlists a song can be saved to, and whether it is in each.
    PlaylistChoicesLoaded {
        video_id: String,
        request: u64,
        result: Result<Vec<PlaylistChoice>, String>,
    },
    /// A song was added to or removed from a playlist, or that failed.
    PlaylistEditSaved {
        video_id: String,
        playlist_id: String,
        request: u64,
        result: Result<(), String>,
    },
    /// The words of a song loaded: `None` when YouTube Music has none.
    LyricsLoaded {
        request: u64,
        result: Result<Option<Lyrics>, String>,
    },
    /// A cover artwork fetch finished (`None` on network or decode failure).
    ArtworkLoaded {
        generation: u64,
        key: ArtworkKey,
        image: Option<DecodedImage>,
    },
}

/// Fast in-memory coordination for auth operations. Never held across disk or
/// network I/O, so UI calls (`cancel_sign_in`, `persist_sign_in`, `Drop`)
/// never block on filesystem operations.
#[derive(Default)]
struct AuthGate {
    /// Monotonic ID of the latest auth operation.
    active: u64,
    /// The in-flight auth task (startup check, sign-in, or sign-out), if any.
    task: Option<tokio::task::JoinHandle<()>>,
    /// The in-flight Premium entitlement check for the active signed-in session.
    premium_task: Option<tokio::task::JoinHandle<()>>,
    /// The in-flight Library fetch for the active signed-in session.
    library_task: Option<tokio::task::JoinHandle<()>>,
    /// The in-flight "load more" continuation fetch for a large Library section.
    library_more_task: Option<tokio::task::JoinHandle<()>>,
    /// Serialized session JSON owned by this window (validated on startup or
    /// saved by sign-in). Sign-out revokes this exact session rather than
    /// whatever another window may have written later.
    session: Option<String>,
    /// Credentials approved by Google in memory, kept off disk until the UI
    /// accepts the attempt and calls [`Backend::persist_sign_in`]. Cancelling
    /// before acceptance simply drops this without touching `auth.json`.
    pending_session: Option<(u64, String)>,
    /// Pending save tasks, joined briefly on `Drop` so an accepted sign-in
    /// finishes its atomic write before exit.
    io_tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[derive(Clone)]
struct AuthContext {
    path: PathBuf,
    gate: Arc<Mutex<AuthGate>>,
    io: Arc<tokio::sync::Mutex<()>>,
    events: Sender<Event>,
    window: egui::Context,
}

/// Latest-wins background writer for `settings.json`, never held across disk I/O.
#[derive(Default)]
struct SettingsSaver {
    latest: Option<Settings>,
    task: Option<tokio::task::JoinHandle<()>>,
}

pub struct Backend {
    /// Dropped without waiting on slow network work in [`Drop`].
    runtime: Option<tokio::runtime::Runtime>,
    /// Metadata-only client made by the first search on a backend thread, so
    /// opening the window never touches disk on the UI thread.
    client: Arc<OnceLock<Result<RustyPipe, String>>>,
    /// Where the GUI stores its OAuth session, separate from metadata caches.
    auth_path: PathBuf,
    /// Fast memory-only gate; never held while doing disk or network I/O.
    auth_gate: Arc<Mutex<AuthGate>>,
    /// Serializes reads, writes and removals of `auth_path` off the UI thread.
    auth_io: Arc<tokio::sync::Mutex<()>>,
    /// Where the GUI persists user settings (`None` in offline unit tests).
    settings_path: Option<PathBuf>,
    settings_saver: Arc<Mutex<SettingsSaver>>,
    /// Dedicated HTTPS client and concurrency limit for cover artwork fetches.
    artwork_http: Arc<OnceLock<Result<reqwest::Client, ()>>>,
    artwork_permits: Arc<tokio::sync::Semaphore>,
    /// The search suggestion being waited for; a newer one aborts it.
    suggest_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    events: Sender<Event>,
    received: Receiver<Event>,
    window: egui::Context,
}

impl Backend {
    /// A backend that wakes `window` whenever it has news.
    pub fn new(window: egui::Context) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("yumu-backend")
            .enable_all()
            .build()
            .expect("could not start the backend's threads");
        Self::with(
            runtime,
            OnceLock::new(),
            PathBuf::from(AUTH_CACHE_PATH),
            Some(PathBuf::from(SETTINGS_PATH)),
            window,
        )
    }

    fn with(
        runtime: tokio::runtime::Runtime,
        client: OnceLock<Result<RustyPipe, String>>,
        auth_path: PathBuf,
        settings_path: Option<PathBuf>,
        window: egui::Context,
    ) -> Self {
        let (events, received) = mpsc::channel();
        Self {
            runtime: Some(runtime),
            client: Arc::new(client),
            auth_path,
            auth_gate: Arc::new(Mutex::new(AuthGate::default())),
            auth_io: Arc::new(tokio::sync::Mutex::new(())),
            settings_path,
            settings_saver: Arc::new(Mutex::new(SettingsSaver::default())),
            artwork_http: Arc::new(OnceLock::new()),
            artwork_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ARTWORK)),
            suggest_task: Mutex::new(None),
            events,
            received,
            window,
        }
    }

    /// A backend backed by a real auth file path (for tests that exercise
    /// UI-to-backend sign-in persistence and cancellation races without
    /// hitting the network).
    #[cfg(test)]
    pub fn offline_with_auth_path(why: &str, auth_path: PathBuf) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let client = OnceLock::from(Err(why.to_string()));
        let backend = Self::with(runtime, client, auth_path, None, egui::Context::default());
        let _ = backend.artwork_http.set(Err(()));
        backend
    }

    /// A backend backed by a real settings file path (for tests that verify
    /// off-thread atomic settings persistence without hitting the network).
    #[cfg(test)]
    pub fn offline_with_settings_path(why: &str, settings_path: PathBuf) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let client = OnceLock::from(Err(why.to_string()));
        let backend = Self::with(
            runtime,
            client,
            PathBuf::from(AUTH_CACHE_PATH),
            Some(settings_path),
            egui::Context::default(),
        );
        let _ = backend.artwork_http.set(Err(()));
        backend
    }

    /// Stage an approved in-memory session and queue [`Event::SignInApproved`],
    /// matching what the polling task does right before the next UI frame.
    #[cfg(test)]
    pub fn stage_approved_for_test(&self, attempt: u64, session_json: String) {
        {
            let mut gate = self.auth_gate.lock().unwrap();
            gate.active = attempt;
            gate.pending_session = Some((attempt, session_json));
        }
        let _ = self.events.send(Event::SignInApproved { attempt });
    }

    /// Queue an event as if the backend had sent it.
    #[cfg(test)]
    pub fn push_event_for_test(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// A backend with no network, whose requests all fail with `why`.
    #[cfg(test)]
    pub fn offline(why: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = OnceLock::from(Err(why.to_string()));
        let backend = Self::with(
            runtime,
            client,
            PathBuf::from(AUTH_CACHE_PATH),
            None,
            egui::Context::default(),
        );
        let _ = backend.artwork_http.set(Err(()));
        backend
    }

    /// Search for one kind of result. The answer arrives later as an
    /// [`Event::Searched`] carrying the same search number and kind.
    pub fn search(&self, search: u64, query: String, kind: Kind) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            // The window may have closed; then nobody needs the answer.
            let _ = events.send(Event::Searched {
                search,
                kind,
                result,
            });
            window.request_repaint();
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(Err(why.clone()));
        }
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let client = match client.get_or_init(make_search_client) {
                Ok(client) => client.clone(),
                Err(why) => return answer(Err(why.clone())),
            };
            // In its own task, so a rustypipe panic (see
            // quiet_rustypipe_panics in main.rs) is an error here instead of
            // a crash.
            let search = tokio::spawn(async move { find(&client, &query, kind).await });
            answer(match search.await {
                Ok(Ok(rows)) => Ok(rows),
                Ok(Err(e)) => Err(search_failure(&e)),
                Err(_) => Err(NO_CONNECTION.to_string()),
            });
        });
    }

    /// Ask for search terms completing `query`, once typing pauses. Only the
    /// latest request is answered: each call cancels the one before it, so
    /// fast typing costs one network call, not one per key.
    pub fn suggest(&self, query: String, request: u64) {
        let mut task = self.suggest_task.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = task.take() {
            previous.abort();
        }
        if query.is_empty() || matches!(self.client.get(), Some(Err(_))) {
            return;
        }
        let events = self.events.clone();
        let window = self.window.clone();
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        *task = Some(runtime.spawn(async move {
            tokio::time::sleep(SUGGEST_PAUSE).await;
            let Ok(client) = client.get_or_init(make_search_client) else {
                return;
            };
            let client = client.clone();
            // In its own task, so a rustypipe panic is a quiet failure here.
            // The guard aborts that task too when a newer request aborts
            // this one, so an obsolete call does not keep running.
            let mut fetched = AbortOnDrop(tokio::spawn(async move {
                client.query().music_search_suggestion(&query).await
            }));
            // A failure clears the list, so terms for older text do not stay.
            let terms = match (&mut fetched.0).await {
                Ok(Ok(suggestion)) => {
                    let mut terms = suggestion.terms;
                    terms.truncate(MAX_SUGGESTIONS);
                    terms
                }
                _ => Vec::new(),
            };
            let _ = events.send(Event::Suggested { request, terms });
            window.request_repaint();
        }));
    }

    fn auth_context(&self) -> AuthContext {
        AuthContext {
            path: self.auth_path.clone(),
            gate: self.auth_gate.clone(),
            io: self.auth_io.clone(),
            events: self.events.clone(),
            window: self.window.clone(),
        }
    }

    /// Makes sure Yumu's own yt-dlp is installed, downloading it when it is
    /// missing, and reports each step as an [`Event::Setup`]. Then gets Deno
    /// the same way, quietly.
    pub fn prepare_playback(&self) {
        // Unit tests never download into, or update, the real tools folder.
        if cfg!(test) {
            return;
        }
        let events = self.events.clone();
        let window = self.window.clone();
        let send = move |update| {
            let _ = events.send(Event::Setup(update));
            window.request_repaint();
        };
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let Some(tools) = crate::tools::tools_dir() else {
                return send(SetupUpdate::Failed {
                    why: "Yumu could not find a folder for its files.".into(),
                    system: crate::tools::system_yt_dlp_exists(),
                });
            };
            let client = match tools_http_client() {
                Ok(client) => client,
                Err(why) => {
                    let system = crate::tools::system_yt_dlp_exists();
                    return send(SetupUpdate::Failed { why, system });
                }
            };
            if crate::tools::installed_yt_dlp(&tools).is_some() {
                crate::tools::tidy(&tools);
                send(SetupUpdate::Ready);
            } else {
                let system = crate::tools::system_yt_dlp_exists();
                send(SetupUpdate::Missing { system });
                // A repaint per quarter megabyte is plenty for a progress line.
                let last = AtomicU64::new(0);
                let progress = |p: crate::tools::Progress| {
                    let since = p.done.saturating_sub(last.load(Ordering::Relaxed));
                    if p.done == 0 || since >= 256 * 1024 || Some(p.done) == p.total {
                        last.store(p.done, Ordering::Relaxed);
                        send(SetupUpdate::Downloading(p));
                    }
                };
                let missing = crate::tools::Mode::Missing;
                match crate::tools::install(
                    &crate::tools::YT_DLP,
                    missing,
                    &client,
                    &tools,
                    progress,
                )
                .await
                {
                    Ok(_) => send(SetupUpdate::Ready),
                    Err(why) => return send(SetupUpdate::Failed { why, system }),
                }
            }
            // Then quietly: a newer yt-dlp when one is due, and Deno, which
            // yt-dlp needs only for its fallback clients. A failure is tried
            // again on the next start; the copies in place keep working.
            let update = crate::tools::Mode::Update { forced: false };
            for tool in [&crate::tools::YT_DLP, &crate::tools::DENO] {
                let _ = crate::tools::install(tool, update, &client, &tools, |_| {}).await;
            }
        });
    }

    /// Looks for a newer yt-dlp now, whenever the last look was, and installs
    /// it quietly: YouTube refusing a stream usually means yt-dlp is behind.
    pub fn update_yt_dlp_now(&self) {
        if cfg!(test) {
            return;
        }
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let (Some(tools), Ok(client)) = (crate::tools::tools_dir(), tools_http_client()) else {
                return;
            };
            if crate::tools::installed_yt_dlp(&tools).is_none() {
                return;
            }
            let forced = crate::tools::Mode::Update { forced: true };
            let _ =
                crate::tools::install(&crate::tools::YT_DLP, forced, &client, &tools, |_| {}).await;
        });
    }

    /// Fetch songs like the one with this video id, off the UI thread.
    pub fn load_radio(&self, video_id: String, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::RadioLoaded { request, result });
            window.request_repaint();
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(Err(why.clone()));
        }
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let client = match client.get_or_init(make_search_client) {
                Ok(client) => client.clone(),
                Err(why) => return answer(Err(why.clone())),
            };
            // In its own task, so an offline panic in rustypipe becomes a
            // plain error instead of crashing the window.
            let task =
                tokio::spawn(async move { client.query().music_radio_track(&video_id).await });
            answer(match task.await {
                Ok(Ok(page)) => Ok(page
                    .items
                    .into_iter()
                    .map(|t| PlayTrack::from_song_row(&song(t)))
                    .collect()),
                Ok(Err(rustypipe::error::Error::Http(_))) | Err(_) => {
                    Err("Could not start the radio. Check your internet connection.".to_string())
                }
                Ok(Err(_)) => Err("Could not start the radio right now. Try again.".to_string()),
            });
        });
    }

    /// Whether `attempt` is the signed-in session; calls for any other one
    /// answer at once instead of reaching the network.
    fn session_is(&self, attempt: u64) -> bool {
        let gate = self.auth_gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.active == attempt && gate.session.is_some()
    }

    /// Ask whether the signed-in user likes a song.
    pub fn load_like(&self, attempt: u64, video_id: String, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer_id = video_id.clone();
        let answer = move |result| {
            let _ = events.send(Event::LikeLoaded {
                video_id: answer_id,
                request,
                result,
            });
            window.request_repaint();
        };
        if !self.session_is(attempt) {
            return answer(Err(tv_like_error(TvAuthedError::StaleAttempt, false)));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let Ok(client) = http.get_or_init(build_artwork_http_client) else {
                return answer(Err(tv_like_error(TvAuthedError::Unexpected, false)));
            };
            let body = tv_video_body(&video_id);
            let result = post_tv_authed(
                &ctx,
                client,
                Some(attempt),
                TV_NEXT_URL,
                &body,
                MAX_BROWSE_BYTES,
            )
            .await
            .map_err(|e| tv_like_error(e, false))
            .and_then(|json| {
                parse_tv_like_status(&video_id, &json)
                    .ok_or_else(|| tv_like_error(TvAuthedError::Unexpected, false))
            });
            answer(result);
        });
    }

    /// Like a song, or remove the like, for the signed-in user.
    pub fn save_like(&self, attempt: u64, video_id: String, liked: bool, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer_id = video_id.clone();
        let answer = move |result| {
            let _ = events.send(Event::LikeSaved {
                video_id: answer_id,
                request,
                result,
            });
            window.request_repaint();
        };
        if !self.session_is(attempt) {
            return answer(Err(tv_like_error(TvAuthedError::StaleAttempt, true)));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let Ok(client) = http.get_or_init(build_artwork_http_client) else {
                return answer(Err(tv_like_error(TvAuthedError::Unexpected, true)));
            };
            let url = if liked {
                TV_LIKE_URL
            } else {
                TV_REMOVE_LIKE_URL
            };
            let body = tv_like_body(&video_id);
            let result = post_tv_authed(&ctx, client, Some(attempt), url, &body, MAX_WRITE_BYTES)
                .await
                .map(|_| ())
                .map_err(|e| tv_like_error(e, true));
            answer(result);
        });
    }

    /// Ask which of the signed-in user's playlists a song can be saved to,
    /// and which already have it.
    pub fn load_playlist_choices(&self, attempt: u64, video_id: String, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer_id = video_id.clone();
        let answer = move |result| {
            let _ = events.send(Event::PlaylistChoicesLoaded {
                video_id: answer_id,
                request,
                result,
            });
            window.request_repaint();
        };
        if !self.session_is(attempt) {
            return answer(Err(tv_playlist_edit_error(
                TvAuthedError::StaleAttempt,
                false,
            )));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let Ok(client) = http.get_or_init(build_artwork_http_client) else {
                return answer(Err(tv_playlist_edit_error(
                    TvAuthedError::Unexpected,
                    false,
                )));
            };
            let mut body = tv_client_context_body();
            body["videoIds"] = serde_json::json!([video_id]);
            let result = post_tv_authed(
                &ctx,
                client,
                Some(attempt),
                TV_ADD_TO_PLAYLIST_URL,
                &body,
                MAX_BROWSE_BYTES,
            )
            .await
            .map_err(|e| tv_playlist_edit_error(e, false))
            .and_then(|json| {
                parse_tv_playlist_choices(&json)
                    .ok_or_else(|| tv_playlist_edit_error(TvAuthedError::Unexpected, false))
            });
            answer(result);
        });
    }

    /// Add a song to one of the signed-in user's playlists, or remove it.
    pub fn save_to_playlist(
        &self,
        attempt: u64,
        video_id: String,
        playlist_id: String,
        add: bool,
        request: u64,
    ) {
        let events = self.events.clone();
        let window = self.window.clone();
        let (answer_video, answer_playlist) = (video_id.clone(), playlist_id.clone());
        let answer = move |result| {
            let _ = events.send(Event::PlaylistEditSaved {
                video_id: answer_video,
                playlist_id: answer_playlist,
                request,
                result,
            });
            window.request_repaint();
        };
        if !self.session_is(attempt) {
            return answer(Err(tv_playlist_edit_error(
                TvAuthedError::StaleAttempt,
                true,
            )));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let Ok(client) = http.get_or_init(build_artwork_http_client) else {
                return answer(Err(tv_playlist_edit_error(TvAuthedError::Unexpected, true)));
            };
            let body = tv_playlist_edit_body(&playlist_id, &video_id, add);
            let result = post_tv_authed(
                &ctx,
                client,
                Some(attempt),
                TV_EDIT_PLAYLIST_URL,
                &body,
                MAX_WRITE_BYTES,
            )
            .await
            .map_err(|e| tv_playlist_edit_error(e, true))
            .and_then(|json| {
                // A refused edit still answers 200, with a status saying so.
                match json.get("status").and_then(|s| s.as_str()) {
                    None | Some("STATUS_SUCCEEDED") => Ok(()),
                    Some(_) => Err(tv_playlist_edit_error(TvAuthedError::Unexpected, true)),
                }
            });
            answer(result);
        });
    }

    /// Fetch the words of the song with this video id off the UI thread.
    pub fn load_lyrics(&self, video_id: String, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::LyricsLoaded { request, result });
            window.request_repaint();
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(Err(why.clone()));
        }
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let client = match client.get_or_init(make_search_client) {
                Ok(client) => client.clone(),
                Err(why) => return answer(Err(why.clone())),
            };
            // In its own task, so an offline panic in rustypipe becomes a
            // plain error instead of crashing the window.
            let task = tokio::spawn(async move {
                let query = client.query();
                let details = query.music_details(&video_id).await?;
                let Some(id) = details.lyrics_id else {
                    return Ok(None);
                };
                let lyrics = query.music_lyrics(&id).await?;
                Ok::<_, rustypipe::error::Error>(Some(lyrics))
            });
            answer(match task.await {
                Ok(Ok(lyrics)) => Ok(lyrics.map(|l| Lyrics {
                    body: l.body.replace("\r\n", "\n"),
                    source: l.footer,
                })),
                // A song without lyrics can also come back as "not found".
                Ok(Err(rustypipe::error::Error::Extraction(
                    rustypipe::error::ExtractionError::NotFound { .. },
                ))) => Ok(None),
                Ok(Err(e)) => Err(lyrics_failure(&e)),
                Err(_) => Err(LYRICS_NO_CONNECTION.to_string()),
            });
        });
    }

    /// Fetch public Home page sections (new releases and charts) off the UI
    /// thread.
    pub fn load_home(&self, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::HomeLoaded { request, result });
            window.request_repaint();
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(Err(why.clone()));
        }
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let client = match client.get_or_init(make_search_client) {
                Ok(client) => client.clone(),
                Err(why) => return answer(Err(why.clone())),
            };
            let albums_client = client.clone();
            let charts_client = client;
            // Run each rustypipe call in its own task so an offline panic in
            // one becomes a plain error instead of crashing the window, and a
            // failure in one section never hides the other.
            let (albums_task, charts_task) = tokio::join!(
                tokio::spawn(async move { albums_client.query().music_new_albums().await }),
                tokio::spawn(async move { charts_client.query().music_charts(None).await }),
            );
            // Home draws these as cards, whose covers are header-sized.
            let albums = match albums_task {
                Ok(Ok(items)) => Ok(items
                    .into_iter()
                    .map(|a| {
                        let artwork = pick_artwork(&a.cover, ARTWORK_HEADER_TARGET_PX);
                        Row {
                            artwork,
                            ..album(a)
                        }
                    })
                    .collect()),
                Ok(Err(e)) => Err(home_failure(&e)),
                Err(_) => Err(HOME_NO_CONNECTION.to_string()),
            };
            let charts = match charts_task {
                Ok(Ok(c)) => Ok((
                    c.artists
                        .into_iter()
                        .map(|a| {
                            let artwork = pick_artwork(&a.avatar, ARTWORK_HEADER_TARGET_PX);
                            Row {
                                artwork,
                                ..artist(a)
                            }
                        })
                        .collect(),
                    c.playlists
                        .into_iter()
                        .map(|p| {
                            let artwork = pick_artwork(&p.thumbnail, ARTWORK_HEADER_TARGET_PX);
                            Row {
                                artwork,
                                ..playlist(p)
                            }
                        })
                        .collect(),
                )),
                Ok(Err(e)) => Err(home_failure(&e)),
                Err(_) => Err(HOME_NO_CONNECTION.to_string()),
            };
            answer(combine_home_results(albums, charts));
        });
    }

    /// Fetch full metadata for an album, artist, or playlist off the UI thread.
    /// Library playlists (`library_only` or `VLLM`) are bound synchronously to
    /// `auth_attempt` before spawning and never fall back to the public
    /// metadata client.
    pub fn load_detail(
        &self,
        request: u64,
        auth_attempt: Option<u64>,
        kind: DetailKind,
        id: String,
        library_only: bool,
    ) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |id, result| {
            let _ = events.send(Event::DetailLoaded {
                request,
                kind,
                id,
                result,
            });
            window.request_repaint();
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(id, Err(why.clone()));
        }
        let is_library_playlist = library_only || (kind == DetailKind::Playlist && id == "VLLM");
        let tv_attempt = if is_library_playlist {
            match auth_attempt {
                Some(attempt) => {
                    let gate = self.auth_gate.lock().unwrap();
                    if gate.active == attempt && gate.session.is_some() {
                        Some(attempt)
                    } else {
                        drop(gate);
                        return answer(id, Err(tv_detail_error(TvAuthedError::StaleAttempt)));
                    }
                }
                None => {
                    let msg = if id == "VLLM" {
                        "Sign in to view your Liked Music.".to_string()
                    } else {
                        tv_detail_error(TvAuthedError::StaleAttempt)
                    };
                    return answer(id, Err(msg));
                }
            }
        } else {
            None
        };
        let client = self.client.clone();
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            if let Some(attempt) = tv_attempt {
                let Ok(http_client) = http.get_or_init(build_artwork_http_client) else {
                    return answer(id, Err(tv_detail_error(TvAuthedError::Unexpected)));
                };
                let http_client = http_client.clone();
                let body = tv_browse_body(&id);
                let result = match post_tv_authed(
                    &ctx,
                    &http_client,
                    Some(attempt),
                    TV_BROWSE_URL,
                    &body,
                    MAX_BROWSE_BYTES,
                )
                .await
                {
                    Ok(json) => parse_tv_playlist_detail(&id, &json)
                        .map(Detail::Playlist)
                        .ok_or_else(|| tv_detail_error(TvAuthedError::Unexpected)),
                    Err(err) => Err(tv_detail_error(err)),
                };
                return answer(id, result);
            }
            let client = match client.get_or_init(make_search_client) {
                Ok(client) => client.clone(),
                Err(why) => return answer(id, Err(why.clone())),
            };
            let fetch_id = id.clone();
            // Run in its own task so a rustypipe offline panic becomes a plain
            // error rather than crashing the window.
            let fetched =
                tokio::spawn(async move { fetch_detail(&client, kind, &fetch_id).await }).await;
            let result = match fetched {
                Ok(Ok(detail)) => Ok(detail),
                Ok(Err(e)) => Err(detail_failure(kind, &e)),
                Err(_) => Err(detail_no_connection(kind)),
            };
            answer(id, result);
        });
    }

    /// Fetch the next page of tracks for an open playlist off the UI thread.
    /// TV continuations are bound synchronously to `auth_attempt` before spawning.
    pub fn load_playlist_more(
        &self,
        request: u64,
        auth_attempt: Option<u64>,
        id: String,
        next: PlaylistContinuation,
    ) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |id, result| {
            let _ = events.send(Event::PlaylistMoreLoaded {
                request,
                id,
                result,
            });
            window.request_repaint();
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(id, Err(why.clone()));
        }
        let tv_attempt = match &next {
            PlaylistContinuation::TvBrowse { .. } => {
                let bound = auth_attempt.filter(|&attempt| {
                    let gate = self.auth_gate.lock().unwrap();
                    gate.active == attempt && gate.session.is_some()
                });
                let Some(attempt) = bound else {
                    return answer(id, Err(tv_detail_error(TvAuthedError::StaleAttempt)));
                };
                Some(attempt)
            }
            PlaylistContinuation::RustyPipe { .. } => None,
        };
        let client = self.client.clone();
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            match next {
                PlaylistContinuation::TvBrowse { token } => {
                    let attempt = tv_attempt.expect("bound above for TvBrowse");
                    let Ok(http_client) = http.get_or_init(build_artwork_http_client) else {
                        return answer(
                            id,
                            Err("Could not load more songs right now. Try again.".to_string()),
                        );
                    };
                    let http_client = http_client.clone();
                    let body = tv_continuation_body(&token);
                    let result = match post_tv_authed(
                        &ctx,
                        &http_client,
                        Some(attempt),
                        TV_BROWSE_URL,
                        &body,
                        MAX_BROWSE_BYTES,
                    )
                    .await
                    {
                        Ok(json) => parse_tv_playlist_page(&json)
                            .ok_or_else(|| tv_detail_error(TvAuthedError::Unexpected)),
                        Err(err) => Err(tv_detail_error(err)),
                    };
                    answer(id, result);
                }
                PlaylistContinuation::RustyPipe {
                    ctoken,
                    endpoint,
                    visitor_data,
                } => {
                    let client = match client.get_or_init(make_search_client) {
                        Ok(client) => client.clone(),
                        Err(why) => return answer(id, Err(why.clone())),
                    };
                    let fetched = tokio::spawn(async move {
                        fetch_playlist_more(&client, ctoken, endpoint, visitor_data).await
                    })
                    .await;
                    let result = match fetched {
                        Ok(Ok(page)) => Ok(page),
                        Ok(Err(e)) => Err(detail_failure(DetailKind::Playlist, &e)),
                        Err(_) => Err(detail_no_connection(DetailKind::Playlist)),
                    };
                    answer(id, result);
                }
            }
        });
    }

    /// Check whether a saved Google sign-in is still valid, off the UI thread.
    pub fn check_auth(&self, attempt: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::AuthChecked { attempt, result });
            window.request_repaint();
        };
        let mut gate = self.auth_gate.lock().unwrap();
        gate.active = attempt;
        if let Some(prev) = gate.task.take() {
            prev.abort();
        }
        if let Some(prev) = gate.premium_task.take() {
            prev.abort();
        }
        if let Some(prev) = gate.library_task.take() {
            prev.abort();
        }
        if let Some(Err(_)) = self.client.get() {
            drop(gate);
            return answer(Ok(false));
        }
        let ctx = self.auth_context();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        let handle = runtime.spawn(async move {
            // Re-run once if another window replaces `auth.json` with a
            // different session while we are refreshing the first one.
            for _ in 0..2 {
                let saved = {
                    let _io = ctx.io.lock().await;
                    let path = ctx.path.clone();
                    tokio::task::spawn_blocking(move || with_auth_lock(&path, read_optional_file))
                        .await
                        .unwrap_or_else(|e| Err(io::Error::other(e.to_string())))
                };
                let saved = match saved {
                    Ok(Some(s)) if !s.trim().is_empty() => s,
                    Ok(_) => return answer(Ok(false)),
                    Err(e) => {
                        return answer(Err(format!(
                            "Could not read your saved sign-in from disk. ({e})"
                        )));
                    }
                };
                let (client, memory) = match auth_client_with(Some(saved.clone())) {
                    Ok(pair) => pair,
                    Err(why) => return answer(Err(why)),
                };
                let refreshed = client.user_auth_check_login().await;
                let _io = ctx.io.lock().await;
                if ctx.gate.lock().unwrap().active != attempt {
                    return;
                }
                let updated = refreshed
                    .as_ref()
                    .ok()
                    .map(|()| memory.lock().unwrap().clone().unwrap_or(saved.clone()));
                let path = ctx.path.clone();
                let expected = saved.clone();
                let next_to_write = updated.clone();
                let disk_state = tokio::task::spawn_blocking(move || {
                    with_auth_lock(&path, |p| match read_optional_file(p)? {
                        Some(cur) if same_oauth_session(&cur, &expected) => {
                            if let Some(next) = next_to_write
                                && next != cur
                            {
                                write_file_atomic(p, &next, true)?;
                            }
                            Ok(RefreshDiskState::Matched)
                        }
                        Some(_) => Ok(RefreshDiskState::Replaced),
                        None => Ok(RefreshDiskState::Removed),
                    })
                })
                .await
                .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));

                match (disk_state, refreshed) {
                    (Ok(RefreshDiskState::Replaced), _) => continue,
                    (Ok(RefreshDiskState::Removed), _) => return answer(Ok(false)),
                    (Ok(RefreshDiskState::Matched), Ok(())) => {
                        let mut gate = ctx.gate.lock().unwrap();
                        if gate.active != attempt {
                            return;
                        }
                        gate.session = updated;
                        drop(gate);
                        return answer(Ok(true));
                    }
                    (
                        Ok(RefreshDiskState::Matched),
                        Err(
                            rustypipe::error::Error::Auth(AuthError::NoLogin)
                            | rustypipe::error::Error::Auth(AuthError::Refresh(_)),
                        ),
                    ) => return answer(Ok(false)),
                    (Ok(RefreshDiskState::Matched), Err(e)) => {
                        return answer(Err(auth_check_failure(&e)));
                    }
                    (Err(e), Ok(())) => {
                        return answer(Err(format!(
                            "Signed in, but could not update your saved session on disk. ({e})"
                        )));
                    }
                    (Err(e), Err(_)) => {
                        return answer(Err(format!(
                            "Could not check your saved session on disk. ({e})"
                        )));
                    }
                }
            }
            answer(Err(
                "Your saved sign-in changed while checking it. Try again.".to_string(),
            ))
        });
        gate.task = Some(handle);
    }

    /// Start a Google device-code sign-in flow: fetches a code, sends
    /// [`Event::SignInCode`], then polls until the user approves, the code
    /// expires, or [`Self::cancel_sign_in`] stops it.
    pub fn start_sign_in(&self, attempt: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let mut gate = self.auth_gate.lock().unwrap();
        gate.active = attempt;
        if let Some(prev) = gate.task.take() {
            prev.abort();
        }
        if let Some(prev) = gate.premium_task.take() {
            prev.abort();
        }
        if let Some(Err(why)) = self.client.get() {
            drop(gate);
            let _ = events.send(Event::SignInCode {
                attempt,
                result: Err(why.clone()),
            });
            window.request_repaint();
            return;
        }
        let ctx = self.auth_context();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        let handle = runtime.spawn(async move {
            let send = |event| {
                let _ = ctx.events.send(event);
                ctx.window.request_repaint();
            };
            let (client, memory) = match auth_client_with(None) {
                Ok(pair) => pair,
                Err(why) => {
                    return send(Event::SignInCode {
                        attempt,
                        result: Err(why),
                    });
                }
            };
            let code = match client.user_auth_get_code().await {
                Ok(code) => code,
                Err(e) => {
                    return send(Event::SignInCode {
                        attempt,
                        result: Err(auth_failure(&e)),
                    });
                }
            };
            send(Event::SignInCode {
                attempt,
                result: Ok(DeviceCode {
                    user_code: code.user_code.clone(),
                }),
            });

            let interval = Duration::from_secs(u64::from(code.interval.max(1)));
            let expires_in = Duration::from_secs(u64::from(code.expires_in));
            let result = poll_sign_in(attempt, interval, expires_in, &ctx.gate, || async {
                match client.user_auth_login(&code).await {
                    Ok(true) => {
                        let saved = memory.lock().unwrap().clone().ok_or_else(|| {
                            "Could not read the saved sign-in session.".to_string()
                        })?;
                        Ok(PollOutcome::SignedIn(saved))
                    }
                    Ok(false) => Ok(PollOutcome::Pending),
                    Err(rustypipe::error::Error::Auth(AuthError::Other(msg)))
                        if msg.starts_with("slow_down") =>
                    {
                        Ok(PollOutcome::SlowDown)
                    }
                    Err(e) => Err(auth_failure(&e)),
                }
            })
            .await;

            match result {
                Some(Ok(())) => send(Event::SignInApproved { attempt }),
                Some(Err(why)) => send(Event::SignInFinished {
                    attempt,
                    result: Err(why),
                }),
                None => {}
            }
        });
        gate.task = Some(handle);
    }

    /// Persist credentials that the UI has accepted for `attempt`. Runs off
    /// the UI thread under the cross-process file lock and emits
    /// [`Event::SignInFinished`].
    pub fn persist_sign_in(&self, attempt: u64) {
        let mut gate = self.auth_gate.lock().unwrap();
        if gate.active != attempt {
            return;
        }
        let pending = match gate.pending_session.take() {
            Some((id, json)) if id == attempt => json,
            other => {
                gate.pending_session = other;
                return;
            }
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let ctx = self.auth_context();
        let save_handle = runtime.spawn(async move {
            let _io = ctx.io.lock().await;
            let path = ctx.path.clone();
            let to_write = pending.clone();
            let written = tokio::task::spawn_blocking(move || {
                with_auth_lock(&path, |p| write_file_atomic(p, &to_write, true))
            })
            .await
            .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));
            let result = match written {
                Ok(()) => {
                    let mut g = ctx.gate.lock().unwrap();
                    if g.active == attempt {
                        g.session = Some(pending);
                    }
                    Ok(())
                }
                Err(e) => Err(format!(
                    "Signed in, but could not save your session to disk. ({e})"
                )),
            };
            let _ = ctx.events.send(Event::SignInFinished { attempt, result });
            ctx.window.request_repaint();
        });
        gate.io_tasks.retain(|h| !h.is_finished());
        gate.io_tasks.push(save_handle);
    }

    /// Stop waiting on `cancelled_attempt` and advance the gate to
    /// `next_attempt`. Any unconfirmed session stays in memory only and is
    /// simply discarded without touching `auth.json`.
    pub fn cancel_sign_in(&self, cancelled_attempt: u64, next_attempt: u64) {
        let mut gate = self.auth_gate.lock().unwrap();
        gate.active = next_attempt;
        if let Some(handle) = gate.task.take() {
            handle.abort();
        }
        if let Some(handle) = gate.premium_task.take() {
            handle.abort();
        }
        if let Some(handle) = gate.library_task.take() {
            handle.abort();
        }
        if let Some(handle) = gate.library_more_task.take() {
            handle.abort();
        }
        if gate
            .pending_session
            .as_ref()
            .is_some_and(|(id, _)| *id == cancelled_attempt)
        {
            gate.pending_session = None;
        }
    }

    /// Revoke the session owned by this window and remove it from disk only if
    /// another window has not replaced it.
    pub fn sign_out(&self, attempt: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |outcome| {
            let _ = events.send(Event::SignedOut { attempt, outcome });
            window.request_repaint();
        };
        let owned_session = {
            let mut gate = self.auth_gate.lock().unwrap();
            gate.active = attempt;
            if let Some(prev) = gate.task.take() {
                prev.abort();
            }
            if let Some(prev) = gate.premium_task.take() {
                prev.abort();
            }
            if let Some(prev) = gate.library_task.take() {
                prev.abort();
            }
            if let Some(prev) = gate.library_more_task.take() {
                prev.abort();
            }
            gate.session.clone()
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(SignOutOutcome::StillSignedIn(why.clone()));
        }
        let ctx = self.auth_context();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        let handle = runtime.spawn(async move {
            let saved = match owned_session {
                Some(s) => s,
                None => {
                    let _io = ctx.io.lock().await;
                    let path = ctx.path.clone();
                    let read = tokio::task::spawn_blocking(move || {
                        with_auth_lock(&path, read_optional_file)
                    })
                    .await
                    .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));
                    match read {
                        Ok(Some(s)) if !s.trim().is_empty() => s,
                        Ok(_) => return answer(SignOutOutcome::Complete),
                        Err(e) => {
                            return answer(SignOutOutcome::StillSignedIn(format!(
                                "Could not read your saved sign-in to sign out. ({e})"
                            )));
                        }
                    }
                }
            };
            let (client, _) = match auth_client_with(Some(saved.clone())) {
                Ok(pair) => pair,
                Err(why) => return answer(SignOutOutcome::StillSignedIn(why)),
            };
            let revoked = client.user_auth_logout().await;
            match revoked {
                Ok(()) | Err(rustypipe::error::Error::Auth(AuthError::NoLogin)) => {
                    let _io = ctx.io.lock().await;
                    let path = ctx.path.clone();
                    let expected = saved.clone();
                    let removed = tokio::task::spawn_blocking(move || {
                        with_auth_lock(&path, |p| remove_file_if_same_session(p, &expected))
                    })
                    .await
                    .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));
                    let mut gate = ctx.gate.lock().unwrap();
                    if gate.active != attempt {
                        return;
                    }
                    gate.session = None;
                    gate.pending_session = None;
                    drop(gate);
                    match removed {
                        Ok(()) => answer(SignOutOutcome::Complete),
                        Err(e) => answer(SignOutOutcome::RevokedLocallyLeft(format!(
                            "Signed out with Google, but could not remove the saved session. ({e})"
                        ))),
                    }
                }
                Err(e) => answer(SignOutOutcome::StillSignedIn(sign_out_failure(&e))),
            }
        });
        self.auth_gate.lock().unwrap().task = Some(handle);
    }

    /// Check whether the signed-in Google account has YouTube Music Premium
    /// entitlement via YouTube TV's `guide` endpoint, off the UI thread.
    pub fn check_premium(&self, attempt: u64, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::PremiumChecked {
                attempt,
                request,
                result,
            });
            window.request_repaint();
        };
        let mut gate = self.auth_gate.lock().unwrap();
        if let Some(prev) = gate.premium_task.take() {
            prev.abort();
        }
        if gate.active != attempt {
            return;
        }
        if let Some(Err(why)) = self.client.get() {
            drop(gate);
            return answer(Err(why.clone()));
        }
        if gate.session.is_none() {
            drop(gate);
            return answer(Err(
                "Could not read your saved sign-in to check Premium status.".to_string(),
            ));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        let handle = runtime.spawn(async move {
            let client = match http.get_or_init(build_artwork_http_client) {
                Ok(client) => client.clone(),
                Err(()) => {
                    return answer(Err(
                        "Could not check your YouTube Music Premium status right now.".to_string(),
                    ));
                }
            };
            let body = tv_client_context_body();
            match post_tv_authed(
                &ctx,
                &client,
                Some(attempt),
                TV_GUIDE_URL,
                &body,
                MAX_GUIDE_BYTES,
            )
            .await
            {
                Ok(json) => match parse_guide_premium(&json) {
                    Some(is_premium) => answer(Ok(is_premium)),
                    None => answer(Err(
                        "Could not confirm your YouTube Music Premium status right now. Try again."
                            .to_string(),
                    )),
                },
                Err(TvAuthedError::StaleAttempt) => {}
                Err(TvAuthedError::NoSession) => answer(Err(
                    "Could not read your saved sign-in to check Premium status.".to_string(),
                )),
                Err(TvAuthedError::BadToken) => answer(Err(
                    "Could not read your sign-in token to check Premium status.".to_string(),
                )),
                Err(TvAuthedError::Refresh(e)) => answer(Err(premium_refresh_failure(&e))),
                Err(TvAuthedError::Unauthorized) => answer(Err(
                    "Your sign-in session could not be verified. Try signing in again.".to_string(),
                )),
                Err(TvAuthedError::Network) => answer(Err(
                    "Could not check your YouTube Music Premium status. Check your internet connection."
                        .to_string(),
                )),
                Err(TvAuthedError::Unexpected) => answer(Err(
                    "Could not confirm your YouTube Music Premium status right now. Try again."
                        .to_string(),
                )),
            }
        });
        gate.premium_task = Some(handle);
    }

    /// Fetch the signed-in user's YouTube Music playlists (including Liked
    /// Music) and saved albums via YouTube TV's `browse` endpoint, off the UI
    /// thread.
    /// Fetch the signed-in user's artist mixes and recent picks for Home.
    pub fn load_for_you(&self, attempt: u64, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::ForYouLoaded {
                attempt,
                request,
                result,
            });
            window.request_repaint();
        };
        if !self.session_is(attempt) {
            return answer(Err(tv_library_error(TvAuthedError::StaleAttempt)));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let Ok(client) = http.get_or_init(build_artwork_http_client) else {
                return answer(Err(tv_library_error(TvAuthedError::Unexpected)));
            };
            // One after the other, so an expired token refreshes once.
            let mut answers = Vec::new();
            for browse_id in ["FEmusic_library_corpus_artists", "FEmusic_library_landing"] {
                let body = tv_browse_body(browse_id);
                let json = post_tv_authed(
                    &ctx,
                    client,
                    Some(attempt),
                    TV_BROWSE_URL,
                    &body,
                    MAX_BROWSE_BYTES,
                )
                .await;
                if matches!(json, Err(TvAuthedError::StaleAttempt)) {
                    return;
                }
                answers.push(json);
            }
            let recent = answers.pop().expect("two answers");
            let mixes = answers.pop().expect("two answers");
            answer(match (mixes, recent) {
                (Err(err), Err(_)) => Err(tv_library_error(err)),
                (mixes, recent) => Ok(ForYouUpdate {
                    mixes: mixes
                        .ok()
                        .and_then(|j| tv_browse_rows(&j, parse_tv_mix_rows)),
                    recent: recent
                        .ok()
                        .and_then(|j| tv_browse_rows(&j, parse_tv_library_rows)),
                }),
            });
        });
    }

    pub fn load_library(&self, attempt: u64, request: u64) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::LibraryLoaded {
                attempt,
                request,
                result,
            });
            window.request_repaint();
        };
        let mut gate = self.auth_gate.lock().unwrap();
        if let Some(prev) = gate.library_task.take() {
            prev.abort();
        }
        if let Some(prev) = gate.library_more_task.take() {
            prev.abort();
        }
        if gate.active != attempt {
            return;
        }
        if let Some(Err(why)) = self.client.get() {
            drop(gate);
            return answer(Err(why.clone()));
        }
        if gate.session.is_none() {
            drop(gate);
            return answer(Err(
                "Could not read your saved sign-in to load your library.".to_string(),
            ));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        let handle = runtime.spawn(async move {
            let client = match http.get_or_init(build_artwork_http_client) {
                Ok(client) => client.clone(),
                Err(()) => {
                    return answer(Err(
                        "Could not load your library right now. Try again.".to_string()
                    ));
                }
            };
            // Fetch playlists first so an expired token refreshes once before
            // fetching albums with the updated session. Each section follows
            // TV browse continuations so libraries beyond the first page load
            // completely.
            let playlists_res =
                fetch_tv_library_section(&ctx, &client, attempt, "FEmusic_liked_playlists").await;
            if matches!(playlists_res, Err(TvAuthedError::StaleAttempt)) {
                return;
            }
            let albums_res =
                fetch_tv_library_section(&ctx, &client, attempt, "FEmusic_liked_albums").await;
            if matches!(albums_res, Err(TvAuthedError::StaleAttempt)) {
                return;
            }
            let playlists = playlists_res.map_err(tv_library_error);
            let albums = albums_res.map_err(tv_library_error);
            match (&playlists, &albums) {
                (Err(why), Err(_)) => answer(Err(why.clone())),
                _ => answer(Ok(LibraryData { playlists, albums })),
            }
        });
        gate.library_task = Some(handle);
    }

    /// Fetch the next batch of continuation pages for a large signed-in
    /// Library section (Playlists when `playlists` is true, Albums otherwise).
    pub fn load_library_more(
        &self,
        attempt: u64,
        request: u64,
        playlists: bool,
        token: String,
        seen_tokens: std::collections::HashSet<String>,
    ) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::LibraryMoreLoaded {
                attempt,
                request,
                playlists,
                result,
            });
            window.request_repaint();
        };
        let mut gate = self.auth_gate.lock().unwrap();
        if let Some(prev) = gate.library_more_task.take() {
            prev.abort();
        }
        if gate.active != attempt {
            return;
        }
        if let Some(Err(why)) = self.client.get() {
            drop(gate);
            return answer(Err(why.clone()));
        }
        if gate.session.is_none() {
            drop(gate);
            return answer(Err(
                "Could not read your saved sign-in to load your library.".to_string(),
            ));
        }
        let ctx = self.auth_context();
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        let handle = runtime.spawn(async move {
            let client = match http.get_or_init(build_artwork_http_client) {
                Ok(client) => client.clone(),
                Err(()) => {
                    return answer(Err(
                        "Could not load your library right now. Try again.".to_string()
                    ));
                }
            };
            let res = collect_tv_library_continuation_pages(token, seen_tokens, |tok| {
                let body = tv_continuation_body(&tok);
                let ctx = ctx.clone();
                let client = client.clone();
                async move {
                    post_tv_authed(
                        &ctx,
                        &client,
                        Some(attempt),
                        TV_BROWSE_URL,
                        &body,
                        MAX_BROWSE_BYTES,
                    )
                    .await
                }
            })
            .await;
            if matches!(res, Err(TvAuthedError::StaleAttempt)) {
                return;
            }
            answer(res.map_err(tv_library_error));
        });
        gate.library_more_task = Some(handle);
    }

    /// Save updated user settings atomically off the UI thread. Rapid updates
    /// coalesce so only the latest state is written and order is preserved.
    pub fn save_settings(&self, settings: Settings) {
        let Some(path) = self.settings_path.clone() else {
            return;
        };
        let mut saver = self.settings_saver.lock().unwrap();
        saver.latest = Some(settings);
        if saver.task.is_none() {
            let saver_arc = self.settings_saver.clone();
            let runtime = self.runtime.as_ref().expect("runtime lives until drop");
            saver.task = Some(runtime.spawn(async move {
                loop {
                    let next = {
                        let mut guard = saver_arc.lock().unwrap();
                        match guard.latest.take() {
                            Some(next) => next,
                            None => {
                                guard.task = None;
                                return;
                            }
                        }
                    };
                    let path = path.clone();
                    let _ = tokio::task::spawn_blocking(move || next.save_to(&path)).await;
                }
            }));
        }
    }

    /// Fetch and decode one cover artwork thumbnail off the UI thread if a
    /// concurrency slot is free. Returns `true` if admitted (an
    /// [`Event::ArtworkLoaded`] will follow), or `false` if all slots are busy
    /// so the UI can retry remaining visible covers once an active one finishes.
    pub fn load_artwork(&self, generation: u64, key: ArtworkKey) -> bool {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |key: ArtworkKey, image: Option<DecodedImage>| {
            let _ = events.send(Event::ArtworkLoaded {
                generation,
                key,
                image,
            });
            window.request_repaint();
        };
        if !key.url.starts_with("https://") || key.target_px == 0 {
            answer(key, None);
            return true;
        }
        let Ok(permit) = self.artwork_permits.clone().try_acquire_owned() else {
            return false;
        };
        if self.artwork_http.get().is_some_and(Result::is_err) {
            drop(permit);
            answer(key, None);
            return true;
        }
        let http = self.artwork_http.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let image = async {
                let client = http
                    .get_or_init(build_artwork_http_client)
                    .as_ref()
                    .ok()?
                    .clone();
                let bytes = fetch_artwork_bytes(&client, &key.url).await?;
                let target_px = key.target_px;
                tokio::task::spawn_blocking(move || decode_square_artwork(&bytes, target_px))
                    .await
                    .ok()
                    .flatten()
            }
            .await;
            // Release the slot before waking the UI so the woken frame can
            // immediately admit the next visible cover.
            drop(permit);
            answer(key, image);
        });
        true
    }

    /// The next piece of news, if there is one. Never waits.
    pub fn poll(&self) -> Option<Event> {
        self.received.try_recv().ok()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let io_tasks = {
            let mut gate = self.auth_gate.lock().unwrap();
            if let Some(handle) = gate.task.take() {
                handle.abort();
            }
            if let Some(handle) = gate.premium_task.take() {
                handle.abort();
            }
            if let Some(handle) = gate.library_task.take() {
                handle.abort();
            }
            if let Some(handle) = gate.library_more_task.take() {
                handle.abort();
            }
            std::mem::take(&mut gate.io_tasks)
        };
        let settings_task = self.settings_saver.lock().unwrap().task.take();
        if let Some(runtime) = self.runtime.take() {
            if tokio::runtime::Handle::try_current().is_err() {
                if let Some(task) = settings_task {
                    runtime.block_on(async {
                        let _ = task.await;
                    });
                }
                if !io_tasks.is_empty() {
                    // Only runs when Cancel raced a commit right before closing;
                    // local file cleanup finishes in microseconds.
                    runtime.block_on(async {
                        let _ = tokio::time::timeout(Duration::from_secs(1), async {
                            for task in io_tasks {
                                let _ = task.await;
                            }
                        })
                        .await;
                    });
                }
            }
            runtime.shutdown_background();
        }
    }
}

enum RefreshDiskState {
    Matched,
    Removed,
    Replaced,
}

enum PollOutcome {
    Pending,
    SlowDown,
    SignedIn(String),
}

/// Poll until Google approves, the code expires, an error occurs, or a newer
/// attempt supersedes this one. Approved credentials are staged in memory
/// (`gate.pending_session`) and only written to disk once the UI accepts them
/// via [`Backend::persist_sign_in`].
async fn poll_sign_in<F, Fut>(
    attempt: u64,
    mut interval: Duration,
    expires_in: Duration,
    auth_gate: &Mutex<AuthGate>,
    mut poll_once: F,
) -> Option<Result<(), String>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<PollOutcome, String>>,
{
    let deadline = Instant::now() + expires_in;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Some(Err(CODE_EXPIRED.to_string()));
        };
        if remaining.is_zero() {
            return Some(Err(CODE_EXPIRED.to_string()));
        }
        tokio::time::sleep(interval.min(remaining)).await;

        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Some(Err(CODE_EXPIRED.to_string()));
        };
        if remaining.is_zero() {
            return Some(Err(CODE_EXPIRED.to_string()));
        }

        let polled = match tokio::time::timeout(remaining, poll_once()).await {
            Ok(outcome) => outcome,
            Err(_) => return Some(Err(CODE_EXPIRED.to_string())),
        };
        // Recheck deadline after polling: Tokio polls the inner future before
        // checking timeout expiry, so a ready response past the deadline must
        // still be rejected.
        if Instant::now() >= deadline {
            return Some(Err(CODE_EXPIRED.to_string()));
        }
        match polled {
            Ok(PollOutcome::Pending) => {}
            Ok(PollOutcome::SlowDown) => {
                interval = interval.saturating_add(Duration::from_secs(5));
            }
            Ok(PollOutcome::SignedIn(json)) => {
                let mut gate = auth_gate.lock().unwrap();
                if gate.active != attempt {
                    return None;
                }
                gate.pending_session = Some((attempt, json));
                return Some(Ok(()));
            }
            Err(why) => return Some(Err(why)),
        }
    }
}

/// Build a metadata-only rustypipe client whose cache is separate from the
/// GUI's auth file, so CLI and search writes never overwrite sign-in state.
/// Keeps `.storage_dir("cache")` so rustypipe reports stay inside `cache/`.
pub fn metadata_client() -> Result<RustyPipe, rustypipe::error::Error> {
    RustyPipe::builder()
        .storage_dir(CACHE_DIR)
        .storage(Box::new(AtomicFileStorage {
            path: PathBuf::from(METADATA_CACHE_PATH),
            private: false,
        }))
        .no_botguard()
        .build()
}

fn make_search_client() -> Result<RustyPipe, String> {
    metadata_client().map_err(|e| format!("Could not start searching. ({e})"))
}

type SavedCache = Arc<Mutex<Option<String>>>;

fn auth_client_with(initial: Option<String>) -> Result<(RustyPipe, SavedCache), String> {
    let data = Arc::new(Mutex::new(initial));
    let client = RustyPipe::builder()
        .storage(Box::new(MemoryStorage { data: data.clone() }))
        .no_reporter()
        .no_botguard()
        .build()
        .map_err(|e| format!("Could not start sign-in. ({e})"))?;
    Ok((client, data))
}

/// Writes rustypipe's cache atomically via a temporary file in the same
/// directory, creating missing parent directories automatically.
struct AtomicFileStorage {
    path: PathBuf,
    private: bool,
}

impl CacheStorage for AtomicFileStorage {
    fn write(&self, data: &str) {
        let _ = write_file_atomic(&self.path, data, self.private);
    }

    fn read(&self) -> Option<String> {
        fs::read_to_string(&self.path).ok()
    }
}

/// Holds rustypipe's serialized cache in memory until [`AuthGate`] decides
/// whether to persist it atomically to disk.
struct MemoryStorage {
    data: SavedCache,
}

impl CacheStorage for MemoryStorage {
    fn write(&self, data: &str) {
        *self.data.lock().unwrap() = Some(data.to_string());
    }

    fn read(&self) -> Option<String> {
        self.data.lock().unwrap().clone()
    }
}

/// Serialize reads, writes and removals of `auth_path` across processes using
/// an exclusive OS file lock on a sibling lockfile.
fn with_auth_lock<T>(auth_path: &Path, op: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    if let Some(parent) = auth_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let lock_path = auth_lock_path(auth_path);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock_file = opts.open(&lock_path)?;
    lock_file.lock()?;
    op(auth_path)
}

fn auth_lock_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "auth".to_string());
    path.with_file_name(format!(".{name}.lock"))
}

fn read_optional_file(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Extract the `"refresh_token"` string value from rustypipe's cache JSON.
/// A session's refresh token stays stable across access-token refreshes and
/// uniquely identifies that OAuth grant across processes.
fn extract_refresh_token(json: &str) -> Option<String> {
    let key = "\"refresh_token\"";
    let after_key = json.split_once(key)?.1;
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let mut chars = after_colon.trim_start().strip_prefix('"')?.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(code)?);
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

/// Whether two serialized rustypipe auth caches represent the same OAuth
/// session, independent of refreshed access tokens or expiry timestamps.
fn same_oauth_session(a: &str, b: &str) -> bool {
    match (extract_refresh_token(a), extract_refresh_token(b)) {
        (Some(ta), Some(tb)) => ta == tb,
        _ => a == b,
    }
}

/// Remove `path` only when its current contents still represent the same OAuth
/// session as `expected`, so revoking one window's session never deletes a
/// newer account saved by another window.
fn remove_file_if_same_session(path: &Path, expected: &str) -> io::Result<()> {
    match read_optional_file(path)? {
        Some(current) if same_oauth_session(&current, expected) => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
        _ => Ok(()),
    }
}

pub(crate) fn write_file_atomic(path: &Path, data: &str, private: bool) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = temp_sibling_path(path, id);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_result = (|| -> io::Result<()> {
        let mut file = opts.open(&tmp)?;
        file.write_all(data.as_bytes())?;
        if private {
            file.sync_all()?;
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn temp_sibling_path(path: &Path, id: u64) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cache".to_string());
    path.with_file_name(format!(".{name}.tmp.{}.{id}", std::process::id()))
}

const MAX_HOME_ALBUMS: usize = 20;
const MAX_HOME_ARTISTS: usize = 12;
const MAX_HOME_PLAYLISTS: usize = 12;

fn combine_home_results(
    albums: Result<Vec<Row>, String>,
    charts: Result<(Vec<Row>, Vec<Row>), String>,
) -> Result<HomeFeed, String> {
    let mut first_error = None;
    let new_releases = match albums {
        Ok(rows) => rows
            .into_iter()
            .filter(|r| !r.id.is_empty())
            .take(MAX_HOME_ALBUMS)
            .collect(),
        Err(why) => {
            first_error = Some(why);
            Vec::new()
        }
    };
    let (top_artists, charts_rows) = match charts {
        Ok((artists, playlists)) => (
            artists
                .into_iter()
                .filter(|r| !r.id.is_empty())
                .take(MAX_HOME_ARTISTS)
                .collect(),
            playlists
                .into_iter()
                .filter(|r| !r.id.is_empty())
                .take(MAX_HOME_PLAYLISTS)
                .collect(),
        ),
        Err(why) => {
            first_error.get_or_insert(why);
            (Vec::new(), Vec::new())
        }
    };
    let feed = HomeFeed {
        new_releases,
        top_artists,
        charts: charts_rows,
    };
    if feed.is_empty()
        && let Some(why) = first_error
    {
        return Err(why);
    }
    Ok(feed)
}

const LYRICS_NO_CONNECTION: &str = "Could not load lyrics. Check your internet connection.";

fn lyrics_failure(e: &rustypipe::error::Error) -> String {
    match e {
        rustypipe::error::Error::Http(_) => LYRICS_NO_CONNECTION.to_string(),
        _ => "Could not load lyrics right now. Try again.".to_string(),
    }
}

/// The words of a song as YouTube Music gives them: plain text, not timed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lyrics {
    pub body: String,
    /// Where they come from, such as "Source: Musixmatch".
    pub source: String,
}

const HOME_NO_CONNECTION: &str = "Could not load Home. Check your internet connection.";

fn home_failure(e: &rustypipe::error::Error) -> String {
    match e {
        rustypipe::error::Error::Http(_) => HOME_NO_CONNECTION.to_string(),
        rustypipe::error::Error::HttpStatus(code, _) => {
            format!("YouTube Music returned an error while loading Home (HTTP {code}).")
        }
        _ => "Could not load Home right now. Try again.".to_string(),
    }
}

async fn fetch_detail(
    client: &RustyPipe,
    kind: DetailKind,
    id: &str,
) -> Result<Detail, rustypipe::error::Error> {
    let query = client.query();
    Ok(match kind {
        DetailKind::Album => Detail::Album(album_detail(query.music_album(id).await?)),
        DetailKind::Artist => Detail::Artist(artist_detail(query.music_artist(id, false).await?)),
        // A mix is a radio, not a saved playlist: its songs come from the
        // radio call, and it has no title of its own (the page keeps the
        // one it was opened with).
        DetailKind::Playlist if id.starts_with("RD") => {
            let radio = query.music_radio(id).await?;
            Detail::Playlist(PlaylistDetail {
                id: id.to_string(),
                title: String::new(),
                subtitle: "Mix".to_string(),
                artwork: None,
                description: None,
                tracks: radio
                    .items
                    .into_iter()
                    .map(|t| track_row(t, None))
                    .collect(),
                next_page: None,
            })
        }
        DetailKind::Playlist => Detail::Playlist(playlist_detail(query.music_playlist(id).await?)),
    })
}

async fn fetch_playlist_more(
    client: &RustyPipe,
    ctoken: String,
    endpoint: ContinuationEndpoint,
    visitor_data: Option<String>,
) -> Result<PlaylistPage, rustypipe::error::Error> {
    let paginator = client
        .query()
        .continuation::<TrackItem, _>(&ctoken, endpoint, visitor_data.as_deref())
        .await?;
    let next_visitor = paginator.visitor_data.or(visitor_data);
    let next_page = paginator
        .ctoken
        .map(|ctoken| PlaylistContinuation::RustyPipe {
            ctoken,
            endpoint: paginator.endpoint,
            visitor_data: next_visitor,
        });
    Ok(PlaylistPage {
        tracks: paginator
            .items
            .into_iter()
            .map(|t| track_row(t, None))
            .collect(),
        next_page,
    })
}

fn plain_rich_text(text: Option<RichText>) -> Option<String> {
    let joined: String = text?
        .0
        .iter()
        .map(rustypipe::model::richtext::TextComponent::get_text)
        .collect();
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn album_kind_label(kind: AlbumType) -> &'static str {
    match kind {
        AlbumType::Album => "Album",
        AlbumType::Ep => "EP",
        AlbumType::Single => "Single",
        AlbumType::Audiobook => "Audiobook",
        AlbumType::Show => "Show",
        // A kind added in a later rustypipe.
        _ => "Album",
    }
}

fn song_count_label(n: u64) -> String {
    match n {
        1 => "1 song".to_string(),
        n => format!("{} songs", count(n)),
    }
}

const TV_GUIDE_URL: &str = "https://www.youtube.com/youtubei/v1/guide?prettyPrint=false";
const TV_BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
const TV_NEXT_URL: &str = "https://www.youtube.com/youtubei/v1/next?prettyPrint=false";
const TV_LIKE_URL: &str = "https://www.youtube.com/youtubei/v1/like/like?prettyPrint=false";
const TV_REMOVE_LIKE_URL: &str =
    "https://www.youtube.com/youtubei/v1/like/removelike?prettyPrint=false";
/// Writes answer with a short status; this is plenty.
const TV_ADD_TO_PLAYLIST_URL: &str =
    "https://www.youtube.com/youtubei/v1/playlist/get_add_to_playlist?prettyPrint=false";
const TV_EDIT_PLAYLIST_URL: &str =
    "https://www.youtube.com/youtubei/v1/browse/edit_playlist?prettyPrint=false";
const MAX_WRITE_BYTES: usize = 256 * 1024;
const TV_CLIENT_VERSION: &str = "7.20241211.14.00";
const TV_USER_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";
const MAX_GUIDE_BYTES: usize = 512 * 1024;
const MAX_BROWSE_BYTES: usize = 2 * 1024 * 1024;

enum TvApiError {
    Unauthorized,
    Network,
    Unexpected,
}

enum TvAuthedError {
    StaleAttempt,
    NoSession,
    BadToken,
    Refresh(rustypipe::error::Error),
    Unauthorized,
    Network,
    Unexpected,
}

fn tv_client_context_body() -> serde_json::Value {
    serde_json::json!({
        "context": {
            "client": {
                "clientName": "TVHTML5",
                "clientVersion": TV_CLIENT_VERSION,
                "hl": "en",
                "gl": "US",
            }
        }
    })
}

fn tv_browse_body(browse_id: &str) -> serde_json::Value {
    serde_json::json!({
        "context": {
            "client": {
                "clientName": "TVHTML5",
                "clientVersion": TV_CLIENT_VERSION,
                "hl": "en",
                "gl": "US",
            }
        },
        "browseId": browse_id,
    })
}

fn tv_continuation_body(continuation: &str) -> serde_json::Value {
    serde_json::json!({
        "context": {
            "client": {
                "clientName": "TVHTML5",
                "clientVersion": TV_CLIENT_VERSION,
                "hl": "en",
                "gl": "US",
            }
        },
        "continuation": continuation,
    })
}

fn extract_access_token(session_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(session_json).ok()?;
    let token = value
        .get("oauth_token")?
        .get("access_token")?
        .as_str()?
        .trim();
    (!token.is_empty()).then(|| token.to_string())
}

async fn post_tv_json(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
    body: &serde_json::Value,
    max_bytes: usize,
) -> Result<serde_json::Value, TvApiError> {
    let mut response = client
        .post(url)
        .bearer_auth(access_token)
        .header(reqwest::header::USER_AGENT, TV_USER_AGENT)
        .json(body)
        .send()
        .await
        .map_err(|_| TvApiError::Network)?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(TvApiError::Unauthorized);
    }
    if !status.is_success() {
        return Err(TvApiError::Unexpected);
    }
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(TvApiError::Unexpected);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| TvApiError::Network)? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(TvApiError::Unexpected);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| TvApiError::Unexpected)
}

async fn post_tv_authed(
    ctx: &AuthContext,
    client: &reqwest::Client,
    expected_attempt: Option<u64>,
    url: &str,
    body: &serde_json::Value,
    max_bytes: usize,
) -> Result<serde_json::Value, TvAuthedError> {
    let mut current_session = {
        let gate = ctx.gate.lock().unwrap();
        if let Some(attempt) = expected_attempt
            && gate.active != attempt
        {
            return Err(TvAuthedError::StaleAttempt);
        }
        gate.session.clone().ok_or(TvAuthedError::NoSession)?
    };
    let mut refreshed_once = false;
    loop {
        let Some(token) = extract_access_token(&current_session) else {
            return Err(TvAuthedError::BadToken);
        };
        match post_tv_json(client, url, &token, body, max_bytes).await {
            Ok(json) => return Ok(json),
            Err(TvApiError::Unauthorized) if !refreshed_once => {
                refreshed_once = true;
                let Ok((rp, memory)) = auth_client_with(Some(current_session.clone())) else {
                    return Err(TvAuthedError::Unexpected);
                };
                rp.user_auth_check_login()
                    .await
                    .map_err(TvAuthedError::Refresh)?;
                let updated = memory
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| current_session.clone());
                let _io = ctx.io.lock().await;
                if let Some(attempt) = expected_attempt
                    && ctx.gate.lock().unwrap().active != attempt
                {
                    return Err(TvAuthedError::StaleAttempt);
                }
                let path = ctx.path.clone();
                let expected = current_session.clone();
                let next_to_write = updated.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    with_auth_lock(&path, |p| match read_optional_file(p)? {
                        Some(cur) if same_oauth_session(&cur, &expected) => {
                            if next_to_write != cur {
                                write_file_atomic(p, &next_to_write, true)?;
                            }
                            Ok(())
                        }
                        _ => Ok(()),
                    })
                })
                .await;
                let mut gate = ctx.gate.lock().unwrap();
                if let Some(attempt) = expected_attempt
                    && gate.active != attempt
                {
                    return Err(TvAuthedError::StaleAttempt);
                }
                if gate
                    .session
                    .as_deref()
                    .is_some_and(|cur| same_oauth_session(cur, &current_session))
                {
                    gate.session = Some(updated.clone());
                }
                drop(gate);
                current_session = updated;
            }
            Err(TvApiError::Unauthorized) => return Err(TvAuthedError::Unauthorized),
            Err(TvApiError::Network) => return Err(TvAuthedError::Network),
            Err(TvApiError::Unexpected) => return Err(TvAuthedError::Unexpected),
        }
    }
}

fn tv_library_error(err: TvAuthedError) -> String {
    match err {
        TvAuthedError::Network => {
            "Could not load your library. Check your internet connection.".to_string()
        }
        TvAuthedError::Unauthorized | TvAuthedError::NoSession | TvAuthedError::BadToken => {
            "Your sign-in session could not be verified. Try signing in again.".to_string()
        }
        TvAuthedError::Refresh(e) => match e {
            rustypipe::error::Error::Http(_) => {
                "Could not load your library. Check your internet connection.".to_string()
            }
            rustypipe::error::Error::Auth(AuthError::NoLogin)
            | rustypipe::error::Error::Auth(AuthError::Refresh(_)) => {
                "Your sign-in session expired. Sign in again to load your library.".to_string()
            }
            _ => "Could not load your library right now. Try again.".to_string(),
        },
        TvAuthedError::Unexpected | TvAuthedError::StaleAttempt => {
            "Could not load your library right now. Try again.".to_string()
        }
    }
}

fn tv_video_body(video_id: &str) -> serde_json::Value {
    let mut body = tv_client_context_body();
    body["videoId"] = video_id.into();
    body
}

fn tv_like_body(video_id: &str) -> serde_json::Value {
    let mut body = tv_client_context_body();
    body["target"] = serde_json::json!({ "videoId": video_id });
    body
}

/// The like status of `video_id` in a TV `next` response: the like button
/// whose target is that song.
fn parse_tv_like_status(video_id: &str, json: &serde_json::Value) -> Option<bool> {
    match json {
        serde_json::Value::Object(map) => {
            if let Some(button) = map.get("likeButtonRenderer")
                && button["target"]["videoId"].as_str() == Some(video_id)
            {
                return match button["likeStatus"].as_str()? {
                    "LIKE" => Some(true),
                    "INDIFFERENT" | "DISLIKE" => Some(false),
                    _ => None,
                };
            }
            map.values().find_map(|v| parse_tv_like_status(video_id, v))
        }
        serde_json::Value::Array(items) => {
            items.iter().find_map(|v| parse_tv_like_status(video_id, v))
        }
        _ => None,
    }
}

fn tv_like_error(err: TvAuthedError, saving: bool) -> String {
    match err {
        TvAuthedError::Network => {
            "Could not reach YouTube Music. Check your internet connection.".to_string()
        }
        TvAuthedError::Unauthorized
        | TvAuthedError::NoSession
        | TvAuthedError::BadToken
        | TvAuthedError::StaleAttempt => "Sign in again to like songs.".to_string(),
        TvAuthedError::Refresh(rustypipe::error::Error::Http(_)) => {
            "Could not reach YouTube Music. Check your internet connection.".to_string()
        }
        TvAuthedError::Refresh(_) => {
            "Your sign-in expired. Sign in again to like songs.".to_string()
        }
        TvAuthedError::Unexpected if saving => "Could not save your like. Try again.".to_string(),
        TvAuthedError::Unexpected => "Could not check whether you like this song.".to_string(),
    }
}

/// One of the signed-in user's playlists a song can be saved to.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistChoice {
    pub id: String,
    pub title: String,
    /// Whether the song is already in it.
    pub contains: bool,
}

fn tv_playlist_edit_body(playlist_id: &str, video_id: &str, add: bool) -> serde_json::Value {
    let mut body = tv_client_context_body();
    body["playlistId"] = playlist_id.into();
    body["actions"] = if add {
        serde_json::json!([{ "action": "ACTION_ADD_VIDEO", "addedVideoId": video_id }])
    } else {
        serde_json::json!([{
            "action": "ACTION_REMOVE_VIDEO_BY_VIDEO_ID",
            "removedVideoId": video_id,
        }])
    };
    body
}

/// The playlists in a TV `get_add_to_playlist` response. Watch later is left
/// out: YouTube Music does not show it.
fn parse_tv_playlist_choices(json: &serde_json::Value) -> Option<Vec<PlaylistChoice>> {
    let playlists = json
        .get("contents")?
        .as_array()?
        .iter()
        .find_map(|c| c.get("addToPlaylistRenderer")?.get("playlists")?.as_array())?;
    Some(
        playlists
            .iter()
            .filter_map(|p| {
                let p = p.get("playlistAddToOptionRenderer")?;
                let id = p.get("playlistId")?.as_str()?;
                if id == "WL" {
                    return None;
                }
                let title = p.get("title")?;
                let title = title
                    .get("simpleText")
                    .and_then(|t| t.as_str())
                    .map(str::to_string)
                    .or_else(|| {
                        let runs = title.get("runs")?.as_array()?;
                        Some(
                            runs.iter()
                                .filter_map(|r| r.get("text")?.as_str())
                                .collect(),
                        )
                    })?;
                let contains = p.get("containsSelectedVideos")?.as_str()? == "ALL";
                Some(PlaylistChoice {
                    id: id.to_string(),
                    title,
                    contains,
                })
            })
            .collect(),
    )
}

fn tv_playlist_edit_error(err: TvAuthedError, saving: bool) -> String {
    match err {
        // The edit may have reached YouTube Music before the connection
        // dropped, so it may have been saved after all.
        TvAuthedError::Network if saving => {
            "Could not reach YouTube Music; this may not have saved. Check your \
             internet connection."
                .to_string()
        }
        TvAuthedError::Network | TvAuthedError::Refresh(rustypipe::error::Error::Http(_)) => {
            "Could not reach YouTube Music. Check your internet connection.".to_string()
        }
        TvAuthedError::Unauthorized
        | TvAuthedError::NoSession
        | TvAuthedError::BadToken
        | TvAuthedError::StaleAttempt => "Sign in again to save songs to playlists.".to_string(),
        TvAuthedError::Refresh(_) => {
            "Your sign-in expired. Sign in again to save songs to playlists.".to_string()
        }
        TvAuthedError::Unexpected if saving => {
            "Could not change the playlist. Try again.".to_string()
        }
        TvAuthedError::Unexpected => "Could not load your playlists.".to_string(),
    }
}

fn tv_detail_error(err: TvAuthedError) -> String {
    match err {
        TvAuthedError::Network => {
            "Could not load this playlist. Check your internet connection.".to_string()
        }
        TvAuthedError::Unauthorized | TvAuthedError::NoSession | TvAuthedError::BadToken => {
            "Your sign-in session could not be verified. Try signing in again.".to_string()
        }
        TvAuthedError::Refresh(e) => match e {
            rustypipe::error::Error::Http(_) => {
                "Could not load this playlist. Check your internet connection.".to_string()
            }
            rustypipe::error::Error::Auth(AuthError::NoLogin)
            | rustypipe::error::Error::Auth(AuthError::Refresh(_)) => {
                "Your sign-in session expired. Sign in again to open this playlist.".to_string()
            }
            _ => "Could not load this playlist right now. Try again.".to_string(),
        },
        TvAuthedError::Unexpected | TvAuthedError::StaleAttempt => {
            "Could not load this playlist right now. Try again.".to_string()
        }
    }
}

fn parse_tv_text(value: &serde_json::Value) -> Option<String> {
    if let Some(simple) = value.get("simpleText").and_then(|v| v.as_str()) {
        let t = simple.trim();
        return (!t.is_empty()).then(|| t.to_string());
    }
    let runs = value.get("runs")?.as_array()?;
    let joined: String = runs
        .iter()
        .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
        .collect();
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_tv_lines(lines: Option<&serde_json::Value>) -> String {
    let Some(lines) = lines.and_then(|v| v.as_array()) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for line in lines {
        let Some(items) = line
            .get("lineRenderer")
            .and_then(|lr| lr.get("items"))
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for item in items {
            let Some(text) = item
                .get("lineItemRenderer")
                .and_then(|lir| lir.get("text"))
                .and_then(parse_tv_text)
            else {
                continue;
            };
            if matches!(text.as_str(), "•" | "·" | "-") {
                continue;
            }
            parts.push(text);
        }
    }
    parts.join(" · ")
}

fn parse_tv_thumbnail(thumbs: Option<&serde_json::Value>, target_px: u32) -> Option<String> {
    let arr = thumbs?.as_array()?;
    let candidates: Vec<(u32, &str)> = arr
        .iter()
        .filter_map(|t| {
            let url = t.get("url")?.as_str()?;
            if !url.starts_with("https://") {
                return None;
            }
            let w = t.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let h = t.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            Some((w.min(h), url))
        })
        .collect();
    candidates
        .iter()
        .filter(|(dim, _)| *dim >= target_px)
        .min_by_key(|(dim, _)| *dim)
        .or_else(|| candidates.iter().max_by_key(|(dim, _)| *dim))
        .map(|(_, url)| (*url).to_string())
}

fn parse_tv_duration_secs(text: &str) -> Option<u32> {
    let mut parts = text.trim().split(':');
    let first: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next()?.parse().ok()?;
    match parts.next() {
        None => first.checked_mul(60)?.checked_add(second),
        Some(third) if parts.next().is_none() => {
            let third: u32 = third.parse().ok()?;
            first
                .checked_mul(3600)?
                .checked_add(second.checked_mul(60)?)?
                .checked_add(third)
        }
        Some(_) => None,
    }
}

fn collect_tv_objects<'a>(
    value: &'a serde_json::Value,
    key: &str,
    out: &mut Vec<&'a serde_json::Value>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k == key {
                    out.push(v);
                } else {
                    collect_tv_objects(v, key, out);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_tv_objects(item, key, out);
            }
        }
        _ => {}
    }
}

/// Maximum continuation pages fetched per batch for a single Library section
/// (~500-1000 items). Larger libraries keep their loaded rows and preserve the
/// remaining continuation token so the user can load more on demand.
const MAX_LIBRARY_PAGES: usize = 20;

async fn fetch_tv_library_section(
    ctx: &AuthContext,
    client: &reqwest::Client,
    attempt: u64,
    browse_id: &str,
) -> Result<LibrarySection, TvAuthedError> {
    let first_json = post_tv_authed(
        ctx,
        client,
        Some(attempt),
        TV_BROWSE_URL,
        &tv_browse_body(browse_id),
        MAX_BROWSE_BYTES,
    )
    .await?;
    collect_tv_library_pages(first_json, |token| async move {
        let body = tv_continuation_body(&token);
        post_tv_authed(
            ctx,
            client,
            Some(attempt),
            TV_BROWSE_URL,
            &body,
            MAX_BROWSE_BYTES,
        )
        .await
    })
    .await
}

async fn collect_tv_library_pages<F, Fut>(
    first_json: serde_json::Value,
    mut fetch_next: F,
) -> Result<LibrarySection, TvAuthedError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, TvAuthedError>>,
{
    let (first_rows, mut next_token) =
        parse_tv_library_initial(&first_json).ok_or(TvAuthedError::Unexpected)?;
    let mut rows = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for row in first_rows {
        if seen_ids.insert(row.id.clone()) {
            rows.push(row);
        }
    }
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 1usize;
    while let Some(token) = next_token.take() {
        if seen_tokens.contains(&token) {
            return Err(TvAuthedError::Unexpected);
        }
        if pages >= MAX_LIBRARY_PAGES {
            return Ok(LibrarySection {
                rows,
                next_token: Some(token),
                seen_tokens,
            });
        }
        seen_tokens.insert(token.clone());
        let cont_json = fetch_next(token).await?;
        let (more_rows, more_next) =
            parse_tv_library_continuation(&cont_json).ok_or(TvAuthedError::Unexpected)?;
        for row in more_rows {
            if seen_ids.insert(row.id.clone()) {
                rows.push(row);
            }
        }
        next_token = more_next;
        pages += 1;
    }
    Ok(LibrarySection {
        rows,
        next_token: None,
        seen_tokens,
    })
}

async fn collect_tv_library_continuation_pages<F, Fut>(
    first_token: String,
    mut seen_tokens: std::collections::HashSet<String>,
    mut fetch_next: F,
) -> Result<LibrarySection, TvAuthedError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, TvAuthedError>>,
{
    let mut rows = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    let mut next_token = Some(first_token);
    let mut pages = 0usize;
    while let Some(token) = next_token.take() {
        if seen_tokens.contains(&token) {
            return Err(TvAuthedError::Unexpected);
        }
        if pages >= MAX_LIBRARY_PAGES {
            return Ok(LibrarySection {
                rows,
                next_token: Some(token),
                seen_tokens,
            });
        }
        seen_tokens.insert(token.clone());
        let cont_json = fetch_next(token).await?;
        let (more_rows, more_next) =
            parse_tv_library_continuation(&cont_json).ok_or(TvAuthedError::Unexpected)?;
        for row in more_rows {
            if seen_ids.insert(row.id.clone()) {
                rows.push(row);
            }
        }
        next_token = more_next;
        pages += 1;
    }
    Ok(LibrarySection {
        rows,
        next_token: None,
        seen_tokens,
    })
}

/// Returns `true` if any leaf list renderer holds a non-empty item array (meaning
/// 0 parsed entries indicates an unrecognized item schema rather than an empty list).
fn continuation_item_token(renderer: &serde_json::Value) -> Option<String> {
    let token = renderer
        .get("continuationEndpoint")?
        .get("continuationCommand")?
        .get("token")?
        .as_str()?
        .trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn is_valid_continuation_item(item: &serde_json::Value) -> bool {
    item.get("continuationItemRenderer")
        .filter(|v| v.is_object())
        .is_some_and(|r| continuation_item_token(r).is_some())
}

fn has_non_empty_tv_leaf_list(
    root: &serde_json::Value,
    leaf_renderers: &[&str],
    array_keys: &[&str],
) -> bool {
    let mut leaves = Vec::new();
    for key in leaf_renderers {
        collect_tv_objects(root, key, &mut leaves);
    }
    leaves.into_iter().any(|obj| {
        obj.is_object()
            && array_keys.iter().any(|k| {
                obj.get(*k)
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|item| !is_valid_continuation_item(item)))
            })
    })
}

/// Returns `true` when `root` contains an explicitly empty list array (or one
/// holding only valid `continuationItemRenderer` entries) under a recognized TV
/// list renderer and no leaf list renderer holds unparsed items.
fn has_empty_tv_list(
    root: &serde_json::Value,
    renderers: &[&str],
    leaf_renderers: &[&str],
    array_keys: &[&str],
) -> bool {
    if has_non_empty_tv_leaf_list(root, leaf_renderers, array_keys) {
        return false;
    }
    let mut found = Vec::new();
    for key in renderers {
        collect_tv_objects(root, key, &mut found);
    }
    found.into_iter().any(|obj| {
        obj.is_object()
            && array_keys.iter().any(|k| {
                obj.get(*k)
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arr| arr.iter().all(is_valid_continuation_item))
            })
    })
}

/// Returns `true` when `root` contains a real `messageRenderer` object with
/// non-empty `text` or `subtext` (rejecting `messageRenderer: null` or `{}`).
fn has_tv_message_renderer(root: &serde_json::Value) -> bool {
    let mut found = Vec::new();
    collect_tv_objects(root, "messageRenderer", &mut found);
    found.into_iter().any(|obj| {
        obj.is_object()
            && (obj.get("text").and_then(parse_tv_text).is_some()
                || obj.get("subtext").and_then(parse_tv_text).is_some())
    })
}

fn parse_tv_library_rows(root: &serde_json::Value) -> Vec<Row> {
    parse_tv_tiles(root, |tile| {
        tile.get("onSelectCommand")?
            .get("browseEndpoint")?
            .get("browseId")?
            .as_str()
    })
}

/// The artist mixes in a TV `FEmusic_library_corpus_artists` response: each
/// subscribed artist's tile plays a radio playlist ("RDEM…").
fn parse_tv_mix_rows(root: &serde_json::Value) -> Vec<Row> {
    parse_tv_tiles(root, |tile| {
        tile.get("onSelectCommand")?
            .get("watchPlaylistEndpoint")?
            .get("playlistId")?
            .as_str()
            .filter(|id| id.starts_with("RD"))
    })
}

/// The rows `parse` finds in a TV browse answer, or `None` when the answer is
/// not a browse page at all (an error body, say), so a shelf keeps what it
/// showed instead of emptying.
fn tv_browse_rows(
    json: &serde_json::Value,
    parse: fn(&serde_json::Value) -> Vec<Row>,
) -> Option<Vec<Row>> {
    if json.get("error").is_some() {
        return None;
    }
    let contents = json.get("contents").filter(|v| v.is_object())?;
    let rows = parse(contents);
    if rows.is_empty() && !is_empty_tv_list_page(contents) {
        return None;
    }
    Some(rows)
}

/// Whether a TV browse `contents` with no tiles says so on purpose (an empty
/// grid or shelf, or a message such as "No playlists"), rather than being a
/// shape this parser does not know.
fn is_empty_tv_list_page(contents: &serde_json::Value) -> bool {
    let leaf_renderers = ["gridRenderer", "shelfRenderer"];
    has_empty_tv_list(
        contents,
        &TV_LIST_KEYS,
        &leaf_renderers,
        &["items", "contents"],
    ) || (!has_non_empty_tv_leaf_list(contents, &leaf_renderers, &["items", "contents"])
        && has_tv_message_renderer(contents))
}

const TV_LIST_KEYS: [&str; 5] = [
    "gridRenderer",
    "shelfRenderer",
    "sectionListRenderer",
    "itemSectionRenderer",
    "tvSurfaceContentRenderer",
];

/// The `tileRenderer` items under `root` that `id_of` names, once each.
fn parse_tv_tiles(
    root: &serde_json::Value,
    id_of: impl Fn(&serde_json::Value) -> Option<&str>,
) -> Vec<Row> {
    let mut tiles = Vec::new();
    collect_tv_objects(root, "tileRenderer", &mut tiles);
    let mut seen = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for tile in tiles {
        let Some(id) = id_of(tile).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let meta = tile
            .get("metadata")
            .and_then(|m| m.get("tileMetadataRenderer"));
        let Some(title) = meta.and_then(|m| m.get("title")).and_then(parse_tv_text) else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let subtitle = parse_tv_lines(meta.and_then(|m| m.get("lines")));
        let artwork = parse_tv_thumbnail(
            tile.get("header")
                .and_then(|h| h.get("tileHeaderRenderer"))
                .and_then(|th| th.get("thumbnail"))
                .and_then(|t| t.get("thumbnails")),
            ARTWORK_ROW_TARGET_PX,
        );
        rows.push(Row {
            id: id.to_string(),
            title,
            subtitle,
            length: None,
            duration_secs: None,
            artwork,
            artists: Vec::new(),
            album: None,
        });
    }
    rows
}

/// Extract a continuation token directly owned by a list or continuation
/// container (`continuations[*].nextContinuationData.continuation` or direct
/// `items`/`contents`/`continuationItems` entries with
/// `continuationItemRenderer.continuationEndpoint.continuationCommand.token`),
/// without descending into unrelated sibling lists or actions.
fn find_tv_continuation_token_in_container(container: &serde_json::Value) -> Option<String> {
    if let Some(conts) = container.get("continuations").and_then(|v| v.as_array())
        && let Some(token) = conts.iter().find_map(|c| {
            let tok = c
                .get("nextContinuationData")?
                .get("continuation")?
                .as_str()?
                .trim();
            (!tok.is_empty()).then(|| tok.to_string())
        })
    {
        return Some(token);
    }
    for array_key in ["items", "contents", "continuationItems"] {
        if let Some(arr) = container.get(array_key).and_then(|v| v.as_array())
            && let Some(token) = arr.iter().find_map(|item| {
                item.get("continuationItemRenderer")
                    .filter(|v| v.is_object())
                    .and_then(continuation_item_token)
            })
        {
            return Some(token);
        }
    }
    None
}

/// Find the continuation token owned by the list container(s) under `root`
/// matching `list_keys` that supply items (or, when `has_items` is false, by
/// an explicitly empty list container).
fn find_tv_list_continuation_token(
    root: &serde_json::Value,
    list_keys: &[&str],
    has_items: bool,
    container_has_items: impl Fn(&serde_json::Value) -> bool,
) -> Option<String> {
    let mut containers = Vec::new();
    for key in list_keys {
        collect_tv_objects(root, key, &mut containers);
    }
    containers.retain(|v| v.is_object());
    if has_items {
        containers
            .into_iter()
            .filter(|c| container_has_items(c))
            .find_map(find_tv_continuation_token_in_container)
    } else {
        containers
            .into_iter()
            .find_map(find_tv_continuation_token_in_container)
    }
}

/// Collect direct continuation containers from `continuationContents` (object
/// keyed by recognized continuation renderer names) and
/// `onResponseReceivedActions` (array entries containing
/// `appendContinuationItemsAction`), ignoring unrelated actions such as
/// `reloadContinuationItemsCommand`.
fn collect_tv_continuation_containers<'a>(
    cont_root: Option<&'a serde_json::Value>,
    actions_root: Option<&'a serde_json::Value>,
    cont_keys: &[&str],
) -> Vec<&'a serde_json::Value> {
    let mut containers = Vec::new();
    if let Some(cont_obj) = cont_root.and_then(|v| v.as_object()) {
        for key in cont_keys {
            if let Some(c) = cont_obj.get(*key).filter(|v| v.is_object()) {
                containers.push(c);
            }
        }
    }
    if let Some(actions) = actions_root.and_then(|v| v.as_array()) {
        for action in actions {
            if let Some(append) = action
                .get("appendContinuationItemsAction")
                .filter(|v| v.is_object())
            {
                containers.push(append);
            }
        }
    }
    containers
}

/// Parse playlist or album `tileRenderer` items and optional continuation token
/// from an initial YouTube TV `browse` response. Returns `None` if the JSON
/// carries an error or lacks a valid TV list structure when empty.
fn parse_tv_library_initial(json: &serde_json::Value) -> Option<(Vec<Row>, Option<String>)> {
    if json.get("error").is_some() {
        return None;
    }
    let contents = json.get("contents").filter(|v| v.is_object())?;
    let rows = parse_tv_library_rows(contents);
    let next_token =
        find_tv_list_continuation_token(contents, &TV_LIST_KEYS, !rows.is_empty(), |c| {
            !parse_tv_library_rows(c).is_empty()
        });
    if rows.is_empty() && !is_empty_tv_list_page(contents) {
        return None;
    }
    Some((rows, next_token))
}

/// Parse playlist or album `tileRenderer` items and optional continuation token
/// from a YouTube TV continuation response.
fn parse_tv_library_continuation(json: &serde_json::Value) -> Option<(Vec<Row>, Option<String>)> {
    if json.get("error").is_some() {
        return None;
    }
    let cont_root = json.get("continuationContents").filter(|v| v.is_object());
    let actions_root = json
        .get("onResponseReceivedActions")
        .filter(|v| v.is_array());
    if cont_root.is_none() && actions_root.is_none() {
        return None;
    }
    let cont_keys = [
        "gridContinuation",
        "sectionListContinuation",
        "itemSectionContinuation",
    ];
    let nested_list_keys = [
        "gridRenderer",
        "shelfRenderer",
        "itemSectionRenderer",
        "sectionListRenderer",
    ];
    let containers = collect_tv_continuation_containers(cont_root, actions_root, &cont_keys);
    let mut rows = Vec::new();
    let mut next_token = None;
    let mut empty_token = None;
    for container in &containers {
        let part = parse_tv_library_rows(container);
        let tok = find_tv_continuation_token_in_container(container).or_else(|| {
            find_tv_list_continuation_token(container, &nested_list_keys, !part.is_empty(), |c| {
                !parse_tv_library_rows(c).is_empty()
            })
        });
        if !part.is_empty() {
            rows.extend(part);
            if next_token.is_none() {
                next_token = tok;
            }
        } else if empty_token.is_none() {
            empty_token = tok;
        }
    }
    if rows.is_empty() {
        next_token = empty_token;
        let has_unparsed = cont_root.is_some_and(|c| {
            has_non_empty_tv_leaf_list(c, &["gridContinuation"], &["items", "contents"])
        }) || actions_root.is_some_and(|a| {
            has_non_empty_tv_leaf_list(
                a,
                &["appendContinuationItemsAction"],
                &["continuationItems"],
            )
        });
        if has_unparsed {
            return None;
        }
        let has_valid_empty = cont_root.is_some_and(|c| {
            has_empty_tv_list(c, &cont_keys, &["gridContinuation"], &["items", "contents"])
        }) || actions_root.is_some_and(|a| {
            has_empty_tv_list(
                a,
                &["appendContinuationItemsAction"],
                &["appendContinuationItemsAction"],
                &["continuationItems"],
            )
        });
        if !has_valid_empty {
            return None;
        }
    }
    Some((rows, next_token))
}

fn parse_tv_track_tiles(root: &serde_json::Value) -> Vec<TrackRow> {
    let mut tiles = Vec::new();
    collect_tv_objects(root, "tileRenderer", &mut tiles);
    let mut tracks = Vec::new();
    for tile in tiles {
        let Some(video_id) = tile
            .get("onSelectCommand")
            .and_then(|c| c.get("watchEndpoint"))
            .and_then(|w| w.get("videoId"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let meta = tile
            .get("metadata")
            .and_then(|m| m.get("tileMetadataRenderer"));
        let Some(title) = meta.and_then(|m| m.get("title")).and_then(parse_tv_text) else {
            continue;
        };
        let subtitle = parse_tv_lines(meta.and_then(|m| m.get("lines")));
        let header = tile.get("header").and_then(|h| h.get("tileHeaderRenderer"));
        let artwork = parse_tv_thumbnail(
            header
                .and_then(|th| th.get("thumbnail"))
                .and_then(|t| t.get("thumbnails")),
            ARTWORK_ROW_TARGET_PX,
        );
        let length = header
            .and_then(|th| th.get("thumbnailOverlays"))
            .and_then(|v| v.as_array())
            .and_then(|overlays| {
                overlays.iter().find_map(|o| {
                    o.get("thumbnailOverlayTimeStatusRenderer")
                        .and_then(|r| r.get("text"))
                        .and_then(parse_tv_text)
                })
            });
        let duration_secs = length.as_deref().and_then(parse_tv_duration_secs);
        tracks.push(TrackRow {
            id: video_id.to_string(),
            number: None,
            title,
            subtitle,
            length,
            duration_secs,
            artwork,
            artists: Vec::new(),
            album: None,
        });
    }
    tracks
}

fn parse_tv_playlist_detail(id: &str, json: &serde_json::Value) -> Option<PlaylistDetail> {
    if json.get("error").is_some() {
        return None;
    }
    let contents = json.get("contents").filter(|v| v.is_object())?;
    let mut entities = Vec::new();
    collect_tv_objects(contents, "entityMetadataRenderer", &mut entities);
    let header = entities.first().copied();
    let header_title = header.and_then(|h| h.get("title")).and_then(parse_tv_text);
    let mut right_cols = Vec::new();
    collect_tv_objects(contents, "rightColumn", &mut right_cols);
    let track_scope = right_cols
        .into_iter()
        .find(|v| v.is_object())
        .unwrap_or(contents);
    let tracks = parse_tv_track_tiles(track_scope);
    let list_keys = [
        "rightColumn",
        "gridRenderer",
        "shelfRenderer",
        "sectionListRenderer",
        "itemSectionRenderer",
        "playlistVideoListRenderer",
        "musicPlaylistShelfRenderer",
    ];
    if tracks.is_empty() {
        let leaf_renderers = [
            "rightColumn",
            "gridRenderer",
            "shelfRenderer",
            "playlistVideoListRenderer",
            "musicPlaylistShelfRenderer",
        ];
        let has_list =
            has_empty_tv_list(
                contents,
                &list_keys,
                &leaf_renderers,
                &["items", "contents"],
            ) || (!has_non_empty_tv_leaf_list(contents, &leaf_renderers, &["items", "contents"])
                && has_tv_message_renderer(contents));
        if header_title.is_none() || !has_list {
            return None;
        }
    }
    let title = header_title.unwrap_or_else(|| {
        if id == "VLLM" {
            "Liked Music".to_string()
        } else {
            "Playlist".to_string()
        }
    });
    let subtitle = parse_tv_lines(header.and_then(|h| h.get("bylines")));
    let artwork = parse_tv_thumbnail(
        header
            .and_then(|h| h.get("thumbnail"))
            .and_then(|t| t.get("thumbnails")),
        ARTWORK_HEADER_TARGET_PX,
    );
    let next_token = find_tv_continuation_token_in_container(track_scope).or_else(|| {
        find_tv_list_continuation_token(track_scope, &list_keys, !tracks.is_empty(), |c| {
            !parse_tv_track_tiles(c).is_empty()
        })
    });
    let next_page = next_token.map(|token| PlaylistContinuation::TvBrowse { token });
    Some(PlaylistDetail {
        id: id.to_string(),
        title,
        subtitle: if subtitle.is_empty() && !tracks.is_empty() && next_page.is_none() {
            dotted([
                Some("Playlist"),
                Some(&song_count_label(tracks.len() as u64)),
            ])
        } else if subtitle.is_empty() {
            "Playlist".to_string()
        } else {
            subtitle
        },
        artwork,
        description: None,
        tracks,
        next_page,
    })
}

fn parse_tv_playlist_page(json: &serde_json::Value) -> Option<PlaylistPage> {
    if json.get("error").is_some() {
        return None;
    }
    let cont_root = json.get("continuationContents").filter(|v| v.is_object());
    let actions_root = json
        .get("onResponseReceivedActions")
        .filter(|v| v.is_array());
    if cont_root.is_none() && actions_root.is_none() {
        return None;
    }
    let cont_keys = [
        "gridContinuation",
        "sectionListContinuation",
        "itemSectionContinuation",
        "musicPlaylistShelfContinuation",
        "playlistVideoListContinuation",
    ];
    let nested_list_keys = [
        "gridRenderer",
        "shelfRenderer",
        "itemSectionRenderer",
        "sectionListRenderer",
        "playlistVideoListRenderer",
        "musicPlaylistShelfRenderer",
    ];
    let containers = collect_tv_continuation_containers(cont_root, actions_root, &cont_keys);
    let mut tracks = Vec::new();
    let mut next_token = None;
    let mut empty_token = None;
    for container in &containers {
        let part = parse_tv_track_tiles(container);
        let tok = find_tv_continuation_token_in_container(container).or_else(|| {
            find_tv_list_continuation_token(container, &nested_list_keys, !part.is_empty(), |c| {
                !parse_tv_track_tiles(c).is_empty()
            })
        });
        if !part.is_empty() {
            tracks.extend(part);
            if next_token.is_none() {
                next_token = tok;
            }
        } else if empty_token.is_none() {
            empty_token = tok;
        }
    }
    if tracks.is_empty() {
        next_token = empty_token;
        let cont_leaves = [
            "gridContinuation",
            "musicPlaylistShelfContinuation",
            "playlistVideoListContinuation",
        ];
        let has_unparsed = cont_root
            .is_some_and(|c| has_non_empty_tv_leaf_list(c, &cont_leaves, &["items", "contents"]))
            || actions_root.is_some_and(|a| {
                has_non_empty_tv_leaf_list(
                    a,
                    &["appendContinuationItemsAction"],
                    &["continuationItems"],
                )
            });
        if has_unparsed {
            return None;
        }
        let has_empty_list = cont_root.is_some_and(|c| {
            has_empty_tv_list(c, &cont_keys, &cont_leaves, &["items", "contents"])
        }) || actions_root.is_some_and(|a| {
            has_empty_tv_list(
                a,
                &["appendContinuationItemsAction"],
                &["appendContinuationItemsAction"],
                &["continuationItems"],
            )
        });
        if !has_empty_list {
            return None;
        }
    }
    Some(PlaylistPage {
        tracks,
        next_page: next_token.map(|token| PlaylistContinuation::TvBrowse { token }),
    })
}

/// Extract the boolean `hasUnlimitedEntitlement` flag from a YouTube TV
/// `guide` response's `topbar` account entry.
fn parse_guide_premium(json: &serde_json::Value) -> Option<bool> {
    let items = json
        .get("topbar")?
        .get("guideSectionRenderer")?
        .get("items")?
        .as_array()?;
    items.iter().find_map(|item| {
        item.get("guideAccountEntryRenderer")?
            .get("hasUnlimitedEntitlement")?
            .as_bool()
    })
}

fn premium_refresh_failure(e: &rustypipe::error::Error) -> String {
    match e {
        rustypipe::error::Error::Http(_) => {
            "Could not check your YouTube Music Premium status. Check your internet connection."
                .to_string()
        }
        rustypipe::error::Error::Auth(AuthError::NoLogin)
        | rustypipe::error::Error::Auth(AuthError::Refresh(_)) => {
            "Your sign-in session expired. Sign in again to check Premium status.".to_string()
        }
        _ => {
            "Could not confirm your YouTube Music Premium status right now. Try again.".to_string()
        }
    }
}

const MAX_CONCURRENT_ARTWORK: usize = 6;
const MAX_ARTWORK_BYTES: usize = 2 * 1024 * 1024;
const ARTWORK_ROW_TARGET_PX: u32 = 96;
const ARTWORK_HEADER_TARGET_PX: u32 = 224;

/// The client that downloads yt-dlp and Deno from GitHub, whose API wants a
/// user agent. No overall timeout: the downloads are large.
fn tools_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("yumu/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| "Could not start a secure connection.".to_string())
}

fn build_artwork_http_client() -> Result<reqwest::Client, ()> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 || attempt.url().scheme() != "https" {
            attempt.stop()
        } else {
            attempt.follow()
        }
    });
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(policy)
        .build()
        .map_err(|_| ())
}

async fn fetch_artwork_bytes(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let mut response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_ARTWORK_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().saturating_add(chunk.len()) > MAX_ARTWORK_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    (!bytes.is_empty()).then_some(bytes)
}

fn decode_square_artwork(bytes: &[u8], target_px: u32) -> Option<DecodedImage> {
    if target_px == 0 {
        return None;
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let mut decoded = reader.decode().ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 {
        return None;
    }
    let side = w.min(h);
    if w != h {
        decoded = decoded.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    }
    if side > target_px {
        decoded = decoded.resize_exact(target_px, target_px, image::imageops::FilterType::Triangle);
    }
    let rgba = decoded.into_rgba8();
    Some(DecodedImage {
        size: [rgba.width() as usize, rgba.height() as usize],
        rgba: rgba.into_raw(),
    })
}

/// Pick the smallest HTTPS thumbnail whose shorter edge is at least
/// `target_px`, falling back to the largest available HTTPS thumbnail.
fn pick_artwork(thumbs: &[Thumbnail], target_px: u32) -> Option<String> {
    let mut candidates = thumbs.iter().filter(|t| t.url.starts_with("https://"));
    let first = candidates.next()?;
    let mut best_large: Option<&Thumbnail> = None;
    let mut best_small = first;
    for thumb in std::iter::once(first).chain(candidates) {
        let edge = thumb.width.min(thumb.height);
        if edge >= target_px {
            if best_large.is_none_or(|b| edge < b.width.min(b.height)) {
                best_large = Some(thumb);
            }
        } else if edge > best_small.width.min(best_small.height) {
            best_small = thumb;
        }
    }
    Some(best_large.unwrap_or(best_small).url.clone())
}

fn artist_refs(
    artists: Vec<rustypipe::model::ArtistId>,
    fallback_id: Option<String>,
) -> Vec<ArtistRef> {
    let fallback_id = fallback_id.filter(|id| !id.is_empty());
    let fallback_taken = fallback_id.as_deref().is_some_and(|fb| {
        artists
            .iter()
            .any(|ar| ar.id.as_deref().is_some_and(|id| id == fb))
    });
    artists
        .into_iter()
        .enumerate()
        .filter(|(_, ar)| !ar.name.is_empty())
        .map(|(i, ar)| {
            let id = ar.id.filter(|id| !id.is_empty()).or_else(|| {
                if i == 0 && !fallback_taken {
                    fallback_id.clone()
                } else {
                    None
                }
            });
            ArtistRef { id, name: ar.name }
        })
        .collect()
}

fn album_ref(album: Option<rustypipe::model::AlbumId>) -> Option<AlbumRef> {
    let album = album?;
    if album.name.is_empty() {
        return None;
    }
    Some(AlbumRef {
        id: (!album.id.is_empty()).then_some(album.id),
        name: album.name,
    })
}

fn track_row(t: TrackItem, album_artists: Option<&str>) -> TrackRow {
    let artists_text = names(&t.artists);
    let hide_artists = matches!(album_artists, Some(main) if artists_text == main);
    let show_artists = if hide_artists {
        ""
    } else {
        artists_text.as_str()
    };
    let artists = if hide_artists {
        Vec::new()
    } else {
        artist_refs(t.artists, t.artist_id)
    };
    let album = if album_artists.is_some() {
        None
    } else {
        album_ref(t.album)
    };
    let artwork = if album_artists.is_some() {
        None
    } else {
        pick_artwork(&t.cover, ARTWORK_ROW_TARGET_PX)
    };
    TrackRow {
        id: t.id,
        number: t.track_nr,
        title: t.name,
        subtitle: dotted([Some(show_artists), album.as_ref().map(|a| a.name.as_str())]),
        length: t.duration.map(length),
        duration_secs: t.duration,
        artwork,
        artists,
        album,
    }
}

fn album_detail(a: MusicAlbum) -> AlbumDetail {
    let kind = album_kind_label(a.album_type);
    let artists_text = names(&a.artists);
    let year = a.year.map(|y| y.to_string());
    let track_total = u64::from(a.track_count).max(a.tracks.len() as u64);
    let songs = (track_total > 0).then(|| song_count_label(track_total));
    let artwork = pick_artwork(&a.cover, ARTWORK_HEADER_TARGET_PX);
    let artists = a
        .artists
        .into_iter()
        .map(|ar| ArtistRef {
            id: ar.id,
            name: ar.name,
        })
        .collect();
    let tracks = a
        .tracks
        .into_iter()
        .map(|t| track_row(t, Some(&artists_text)))
        .collect();
    AlbumDetail {
        id: a.id,
        title: a.name,
        subtitle: dotted([Some(kind), year.as_deref(), songs.as_deref()]),
        artwork,
        artists,
        description: plain_rich_text(a.description),
        tracks,
    }
}

fn playlist_detail(p: MusicPlaylist) -> PlaylistDetail {
    let channel = p.channel.map(|c| c.name);
    let total = p.track_count.unwrap_or(p.tracks.items.len() as u64);
    let songs = (total > 0).then(|| song_count_label(total));
    let artwork = pick_artwork(&p.thumbnail, ARTWORK_HEADER_TARGET_PX);
    let next_page = p
        .tracks
        .ctoken
        .map(|ctoken| PlaylistContinuation::RustyPipe {
            ctoken,
            endpoint: p.tracks.endpoint,
            visitor_data: p.tracks.visitor_data,
        });
    let tracks = p
        .tracks
        .items
        .into_iter()
        .map(|t| track_row(t, None))
        .collect();
    PlaylistDetail {
        id: p.id,
        title: p.name,
        subtitle: dotted([Some("Playlist"), channel.as_deref(), songs.as_deref()]),
        artwork,
        description: plain_rich_text(p.description),
        tracks,
        next_page,
    }
}

fn artist_detail(a: MusicArtist) -> ArtistDetail {
    let subscribers = a
        .subscriber_count
        .map(|n| format!("{} subscribers", count(n)));
    let description = a.description.and_then(|d| {
        let trimmed = d.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    });
    let artwork = pick_artwork(&a.header_image, ARTWORK_HEADER_TARGET_PX);
    ArtistDetail {
        id: a.id,
        name: a.name,
        subtitle: dotted([Some("Artist"), subscribers.as_deref()]),
        artwork,
        description,
        top_songs: a.tracks.into_iter().map(|t| track_row(t, None)).collect(),
        albums: rows(a.albums, album),
        playlists: rows(a.playlists, playlist),
        similar_artists: rows(a.similar_artists, artist),
    }
}

async fn find(
    client: &RustyPipe,
    query: &str,
    kind: Kind,
) -> Result<Vec<Row>, rustypipe::error::Error> {
    let query_ = client.query();
    Ok(match kind {
        Kind::Songs => rows(query_.music_search_tracks(query).await?.items.items, song),
        Kind::Albums => rows(query_.music_search_albums(query).await?.items.items, album),
        Kind::Artists => rows(
            query_.music_search_artists(query).await?.items.items,
            artist,
        ),
        Kind::Playlists => {
            // YouTube Music's own playlists first, then ones people made.
            // Either list is shown if the other fails.
            let (official, community) = tokio::join!(
                query_.music_search_playlists(query, false),
                query_.music_search_playlists(query, true),
            );
            let items = match (official, community) {
                (Err(e), Err(_)) => return Err(e),
                (official, community) => official.into_iter().chain(community),
            };
            rows(items.flat_map(|r| r.items.items).collect(), playlist)
        }
    })
}

fn rows<T>(items: Vec<T>, row: fn(T) -> Row) -> Vec<Row> {
    items.into_iter().map(row).collect()
}

fn names(artists: &[rustypipe::model::ArtistId]) -> String {
    let names: Vec<_> = artists.iter().map(|a| a.name.as_str()).collect();
    names.join(", ")
}

/// Joins the parts that are there with a middle dot.
fn dotted<'a>(parts: impl IntoIterator<Item = Option<&'a str>>) -> String {
    let parts: Vec<_> = parts
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect();
    parts.join(" · ")
}

/// A length in seconds as the clock shows it: 3:07, or 1:02:03.
pub fn length(seconds: u32) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn song(t: TrackItem) -> Row {
    let artists_text = names(&t.artists);
    let artists = artist_refs(t.artists, t.artist_id);
    let album = album_ref(t.album);
    let artwork = pick_artwork(&t.cover, ARTWORK_ROW_TARGET_PX);
    Row {
        subtitle: dotted([
            Some(artists_text.as_str()),
            album.as_ref().map(|a| a.name.as_str()),
        ]),
        length: t.duration.map(length),
        duration_secs: t.duration,
        artwork,
        artists,
        album,
        id: t.id,
        title: t.name,
    }
}

fn album(a: AlbumItem) -> Row {
    let kind = album_kind_label(a.album_type);
    let artists = names(&a.artists);
    let year = a.year.map(|y| y.to_string());
    let artwork = pick_artwork(&a.cover, ARTWORK_ROW_TARGET_PX);
    Row {
        subtitle: dotted([Some(kind), Some(artists.as_str()), year.as_deref()]),
        length: None,
        duration_secs: None,
        artwork,
        artists: Vec::new(),
        album: None,
        id: a.id,
        title: a.name,
    }
}

fn artist(a: ArtistItem) -> Row {
    let subscribers = a
        .subscriber_count
        .map(|n| format!("{} subscribers", count(n)));
    let artwork = pick_artwork(&a.avatar, ARTWORK_ROW_TARGET_PX);
    Row {
        subtitle: dotted([Some("Artist"), subscribers.as_deref()]),
        length: None,
        duration_secs: None,
        artwork,
        artists: Vec::new(),
        album: None,
        id: a.id,
        title: a.name,
    }
}

fn playlist(p: MusicPlaylistItem) -> Row {
    let channel = p.channel.map(|c| c.name);
    let songs = p.track_count.map(song_count_label);
    let artwork = pick_artwork(&p.thumbnail, ARTWORK_ROW_TARGET_PX);
    Row {
        subtitle: dotted([Some("Playlist"), channel.as_deref(), songs.as_deref()]),
        length: None,
        duration_secs: None,
        artwork,
        artists: Vec::new(),
        album: None,
        id: p.id,
        title: p.name,
    }
}

/// A count as people say it: 950, 12K, 3.4M.
fn count(n: u64) -> String {
    let short = |n: u64, unit: u64, suffix: &str| {
        let tenths = n * 10 / unit;
        if tenths >= 100 || tenths.is_multiple_of(10) {
            format!("{}{suffix}", tenths / 10)
        } else {
            format!("{}.{}{suffix}", tenths / 10, tenths % 10)
        }
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => short(n, 1_000, "K"),
        1_000_000..1_000_000_000 => short(n, 1_000_000, "M"),
        _ => short(n, 1_000_000_000, "B"),
    }
}

pub const NO_CONNECTION: &str = "Could not search YouTube Music. Check your internet connection.";
const AUTH_NO_CONNECTION: &str =
    "Could not reach Google to sign in. Check your internet connection.";
const SIGN_OUT_NO_CONNECTION: &str =
    "Could not reach Google to sign out. Check your internet connection.";
const AUTH_CHECK_NO_CONNECTION: &str =
    "Could not verify your saved sign-in. Check your internet connection.";
const CODE_EXPIRED: &str = "That sign-in code expired. Try signing in again.";

/// A failed startup session check, in a plain sentence.
fn auth_check_failure(e: &rustypipe::error::Error) -> String {
    match e {
        rustypipe::error::Error::Http(_) => AUTH_CHECK_NO_CONNECTION.to_string(),
        e => format!("Could not verify your saved sign-in. ({e})"),
    }
}

/// A failed sign-in, in a plain sentence.
pub fn auth_failure(e: &rustypipe::error::Error) -> String {
    match e {
        rustypipe::error::Error::Http(_) => AUTH_NO_CONNECTION.to_string(),
        rustypipe::error::Error::Auth(AuthError::DeviceCodeExpired) => CODE_EXPIRED.to_string(),
        rustypipe::error::Error::Auth(AuthError::Other(msg))
            if msg.starts_with("access_denied") =>
        {
            "Sign-in was declined.".to_string()
        }
        e => format!("Could not sign in. ({e})"),
    }
}

/// A failed sign-out, in a plain sentence.
fn sign_out_failure(e: &rustypipe::error::Error) -> String {
    match e {
        rustypipe::error::Error::Http(_) => SIGN_OUT_NO_CONNECTION.to_string(),
        e => format!("Could not sign out. ({e})"),
    }
}

fn detail_no_connection(kind: DetailKind) -> String {
    format!(
        "Could not load {}. Check your internet connection.",
        kind.label().to_lowercase()
    )
}

/// A failed album, artist, or playlist fetch, in a plain sentence.
fn detail_failure(kind: DetailKind, e: &rustypipe::error::Error) -> String {
    match e {
        rustypipe::error::Error::Http(_) => detail_no_connection(kind),
        e => format!("Could not load {}. ({e})", kind.label().to_lowercase()),
    }
}

/// A failed search, in a plain sentence.
/// Aborts its task when dropped, as when the task awaiting it is aborted.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How long typing must pause before suggestions are fetched.
const SUGGEST_PAUSE: Duration = Duration::from_millis(200);
/// The most suggestions shown under the search field.
const MAX_SUGGESTIONS: usize = 7;

pub fn search_failure(e: &rustypipe::error::Error) -> String {
    match e {
        // The HTTP client's own text names URLs and sockets; say what it means.
        rustypipe::error::Error::Http(_) => NO_CONNECTION.to_string(),
        e => format!("Could not search YouTube Music. ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artist_mixes_are_read_from_subscription_tiles() {
        let tile = |title: &str, select: serde_json::Value| {
            serde_json::json!({ "tileRenderer": {
                "metadata": { "tileMetadataRenderer": { "title": { "simpleText": title } } },
                "onSelectCommand": select,
            }})
        };
        let json = serde_json::json!({ "contents": { "gridRenderer": { "items": [
            tile("Yorushika", serde_json::json!({
                "watchPlaylistEndpoint": { "playlistId": "RDEMabc", "params": "wAEB" }
            })),
            // A song or a page is not a mix.
            tile("Song", serde_json::json!({ "watchEndpoint": { "videoId": "v1" } })),
            tile("Page", serde_json::json!({ "browseEndpoint": { "browseId": "UC1" } })),
        ]}}});
        let mixes = parse_tv_mix_rows(&json);
        assert_eq!(mixes.len(), 1);
        assert_eq!(
            (mixes[0].id.as_str(), mixes[0].title.as_str()),
            ("RDEMabc", "Yorushika")
        );
        let recent = parse_tv_library_rows(&json);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, "UC1");
        // An answer that is not a page leaves a shelf as it was.
        let error = serde_json::json!({ "error": { "code": 400 } });
        assert_eq!(tv_browse_rows(&error, parse_tv_mix_rows), None);
        let unknown = serde_json::json!({ "contents": {} });
        assert_eq!(tv_browse_rows(&unknown, parse_tv_mix_rows), None);
        let none_yet = serde_json::json!({ "contents": { "gridRenderer": { "items": [] } } });
        assert_eq!(tv_browse_rows(&none_yet, parse_tv_mix_rows), Some(vec![]));
        assert_eq!(
            tv_browse_rows(&json, parse_tv_mix_rows).map(|r| r.len()),
            Some(1)
        );
    }

    #[test]
    fn playlist_choices_say_which_already_have_the_song() {
        let option = |id: &str, title: serde_json::Value, contains: &str| {
            serde_json::json!({ "playlistAddToOptionRenderer": {
                "playlistId": id,
                "title": title,
                "containsSelectedVideos": contains,
            }})
        };
        let json = serde_json::json!({ "contents": [{ "addToPlaylistRenderer": { "playlists": [
            option("WL", serde_json::json!({ "simpleText": "Watch later" }), "NONE"),
            option("PL1", serde_json::json!({ "simpleText": "vibe" }), "ALL"),
            option("PL2", serde_json::json!({ "runs": [{ "text": "blue " }, { "text": "lock" }] }), "NONE"),
        ]}}]});
        let choice = |id: &str, title: &str, contains| PlaylistChoice {
            id: id.into(),
            title: title.into(),
            contains,
        };
        assert_eq!(
            parse_tv_playlist_choices(&json),
            Some(vec![
                choice("PL1", "vibe", true),
                choice("PL2", "blue lock", false)
            ])
        );
        assert_eq!(parse_tv_playlist_choices(&serde_json::json!({})), None);
        let body = tv_playlist_edit_body("PL1", "v1", false);
        assert_eq!(body["actions"][0]["removedVideoId"], "v1");
        assert_eq!(body["playlistId"], "PL1");
    }

    #[test]
    fn the_like_status_is_read_from_the_playing_songs_button() {
        // The shape of a live TVHTML5 `next` answer, trimmed: other songs'
        // buttons must not be mistaken for the playing one's.
        let json = serde_json::json!({
            "contents": {"pivot": [{"likeButtonRenderer": {
                "target": {"videoId": "other"}, "likeStatus": "LIKE"
            }}]},
            "transportControls": {"transportControlsRenderer": {"buttons": [
                {"button": {"likeButtonRenderer": {
                    "target": {"videoId": "v1"},
                    "likeStatus": "INDIFFERENT",
                    "likesAllowed": true
                }}}
            ]}}
        });
        assert_eq!(parse_tv_like_status("v1", &json), Some(false));
        assert_eq!(parse_tv_like_status("other", &json), Some(true));
        assert_eq!(parse_tv_like_status("missing", &json), None);
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from("target")
                .join("test-auth")
                .join(format!("{label}-{}-{id}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_network_error_during_search_reads_plainly() {
        let e = rustypipe::error::Error::Http("error sending request for url (https://x/)".into());
        assert_eq!(search_failure(&e), NO_CONNECTION);
        let e = rustypipe::error::Error::Other("something else".into());
        assert_eq!(
            search_failure(&e),
            "Could not search YouTube Music. (error: something else)"
        );
    }

    #[test]
    fn lengths_read_like_a_clock() {
        assert_eq!(length(0), "0:00");
        assert_eq!(length(187), "3:07");
        assert_eq!(length(3723), "1:02:03");
    }

    #[test]
    fn counts_read_like_people_say_them() {
        assert_eq!(count(950), "950");
        assert_eq!(count(1_000), "1K");
        assert_eq!(count(12_345), "12K");
        assert_eq!(count(3_450_000), "3.4M");
        assert_eq!(count(2_000_000_000), "2B");
    }

    #[test]
    fn subtitles_skip_what_is_missing() {
        assert_eq!(dotted([Some("Radiohead"), None]), "Radiohead");
        assert_eq!(
            dotted([Some("Album"), Some(""), Some("2007")]),
            "Album · 2007"
        );
    }

    #[test]
    fn offline_detail_load_answers_with_why() {
        let backend = Backend::offline("no network in tests");
        backend.load_detail(5, None, DetailKind::Album, "MPREb_123".into(), false);
        assert_eq!(
            backend.poll(),
            Some(Event::DetailLoaded {
                request: 5,
                kind: DetailKind::Album,
                id: "MPREb_123".into(),
                result: Err("no network in tests".into()),
            })
        );
        let net = rustypipe::error::Error::Http("dns".into());
        assert_eq!(
            detail_failure(DetailKind::Artist, &net),
            "Could not load artist. Check your internet connection."
        );
    }

    #[test]
    fn offline_home_load_answers_with_why() {
        let backend = Backend::offline("No internet");
        backend.load_home(4);
        assert_eq!(
            backend.poll(),
            Some(Event::HomeLoaded {
                request: 4,
                result: Err("No internet".into()),
            })
        );
    }

    #[test]
    fn home_feed_combiner_keeps_partial_success_caps_sections_and_skips_empty_ids() {
        let row = |id: &str, title: &str| Row {
            id: id.into(),
            title: title.into(),
            subtitle: String::new(),
            length: None,
            duration_secs: None,
            artwork: None,
            artists: Vec::new(),
            album: None,
        };
        let many_albums: Vec<Row> = (0..25)
            .map(|i| {
                if i == 0 {
                    row("", "Skip me")
                } else {
                    row(&format!("A{i}"), &format!("Album {i}"))
                }
            })
            .collect();
        let feed = combine_home_results(Ok(many_albums), Err("charts failed".into())).unwrap();
        assert_eq!(feed.new_releases.len(), MAX_HOME_ALBUMS);
        assert_eq!(feed.new_releases[0].id, "A1");
        assert!(feed.top_artists.is_empty());
        assert!(feed.charts.is_empty());

        let charts_only = combine_home_results(
            Err("albums failed".into()),
            Ok((vec![row("AR1", "Radiohead")], vec![row("PL1", "Top 100")])),
        )
        .unwrap();
        assert!(charts_only.new_releases.is_empty());
        assert_eq!(charts_only.top_artists.len(), 1);
        assert_eq!(charts_only.charts.len(), 1);

        assert_eq!(
            combine_home_results(Ok(vec![]), Err("charts failed".into())),
            Err("charts failed".into())
        );
        assert_eq!(
            combine_home_results(Err("albums failed".into()), Err("charts failed".into())),
            Err("albums failed".into())
        );
    }

    #[test]
    fn home_network_error_reads_plainly() {
        let http_err = rustypipe::error::Error::Http("connection refused".into());
        assert_eq!(home_failure(&http_err), HOME_NO_CONNECTION);
        let status_err = rustypipe::error::Error::HttpStatus(503, "unavailable".into());
        assert_eq!(
            home_failure(&status_err),
            "YouTube Music returned an error while loading Home (HTTP 503)."
        );
    }

    #[test]
    fn an_offline_search_answers_with_why() {
        let backend = Backend::offline("no network in tests");
        backend.search(7, "radiohead".into(), Kind::Albums);
        assert_eq!(
            backend.poll(),
            Some(Event::Searched {
                search: 7,
                kind: Kind::Albums,
                result: Err("no network in tests".into()),
            })
        );
        assert_eq!(backend.poll(), None);
    }

    #[test]
    fn auth_errors_read_plainly() {
        let net = rustypipe::error::Error::Http("dns failed".into());
        assert_eq!(auth_failure(&net), AUTH_NO_CONNECTION);
        let expired = rustypipe::error::Error::Auth(AuthError::DeviceCodeExpired);
        assert_eq!(auth_failure(&expired), CODE_EXPIRED);
        let denied = rustypipe::error::Error::Auth(AuthError::Other("access_denied: nope".into()));
        assert_eq!(auth_failure(&denied), "Sign-in was declined.");
    }

    #[test]
    fn offline_auth_calls_answer_without_network() {
        let backend = Backend::offline("no network in tests");
        backend.check_auth(0);
        assert_eq!(
            backend.poll(),
            Some(Event::AuthChecked {
                attempt: 0,
                result: Ok(false),
            })
        );
        backend.start_sign_in(3);
        assert_eq!(
            backend.poll(),
            Some(Event::SignInCode {
                attempt: 3,
                result: Err("no network in tests".into()),
            })
        );
        backend.sign_out(4);
        assert_eq!(
            backend.poll(),
            Some(Event::SignedOut {
                attempt: 4,
                outcome: SignOutOutcome::StillSignedIn("no network in tests".into()),
            })
        );
    }

    fn test_auth_ctx(path: PathBuf, active: u64) -> (AuthContext, Receiver<Event>) {
        let (events, received) = mpsc::channel();
        let ctx = AuthContext {
            path,
            gate: Arc::new(Mutex::new(AuthGate {
                active,
                ..AuthGate::default()
            })),
            io: Arc::new(tokio::sync::Mutex::new(())),
            events,
            window: egui::Context::default(),
        };
        (ctx, received)
    }

    #[test]
    fn atomic_write_creates_missing_parent_and_replaces_cleanly() {
        let dir = TestDir::new("atomic");
        let path = dir.0.join("nested").join("auth.json");
        write_file_atomic(&path, r#"{"v":1}"#, true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"v":1}"#);
        write_file_atomic(&path, r#"{"v":2}"#, true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"v":2}"#);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn cancelling_during_an_in_flight_poll_never_persists_credentials() {
        let dir = TestDir::new("cancel-mid-poll");
        let auth_path = dir.0.join("cache").join("auth.json");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ctx, _rx) = test_auth_ctx(auth_path.clone(), 1);
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

            let poll_gate = ctx.gate.clone();
            let handle = tokio::spawn(async move {
                poll_sign_in(
                    1,
                    Duration::from_millis(1),
                    Duration::from_secs(5),
                    &poll_gate,
                    move || {
                        let entered_tx = entered_tx.clone();
                        let release_rx = release_rx.clone();
                        async move {
                            if let Some(tx) = entered_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = release_rx.lock().await.take() {
                                let _ = rx.await;
                            }
                            Ok(PollOutcome::SignedIn(
                                r#"{"refresh_token":"secret"}"#.into(),
                            ))
                        }
                    },
                )
                .await
            });

            // Wait until the poll is actively in flight, then cancel it.
            entered_rx.await.unwrap();
            ctx.gate.lock().unwrap().active = 2;
            let _ = release_tx.send(());
            let result = handle.await.unwrap();
            assert_eq!(result, None, "cancelled poll must drop its result");
            assert!(ctx.gate.lock().unwrap().pending_session.is_none());
            assert!(
                !auth_path.exists(),
                "reopening must see no saved session after cancel"
            );
        });
    }

    #[test]
    fn overlapping_cancelled_sign_ins_across_two_windows_never_touch_saved_session() {
        let dir = TestDir::new("two-window-cancel");
        let auth_path = dir.0.join("cache").join("auth.json");
        let session_a = r#"{"oauth_token":{"access_token":"a1","refresh_token":"ref-A"}}"#;
        let session_b = r#"{"oauth_token":{"access_token":"b1","refresh_token":"ref-B"}}"#;
        let session_c = r#"{"oauth_token":{"access_token":"c1","refresh_token":"ref-C"}}"#;
        write_file_atomic(&auth_path, session_a, true).unwrap();

        let make_backend = || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            Backend::with(
                rt,
                OnceLock::from(Err("offline".into())),
                auth_path.clone(),
                None,
                egui::Context::default(),
            )
        };
        let win_b = make_backend();
        let win_c = make_backend();

        // Both windows finish polling (B and C) before either UI accepts.
        // Neither has written to disk yet, so A stays untouched on disk.
        {
            let mut g = win_b.auth_gate.lock().unwrap();
            g.active = 1;
            g.pending_session = Some((1, session_b.into()));
        }
        {
            let mut g = win_c.auth_gate.lock().unwrap();
            g.active = 1;
            g.pending_session = Some((1, session_c.into()));
        }
        assert_eq!(fs::read_to_string(&auth_path).unwrap(), session_a);

        // Window B cancels, then Window C cancels; A is still intact and
        // neither cancelled session (B or C) was ever written to disk.
        win_b.cancel_sign_in(1, 2);
        win_c.cancel_sign_in(1, 2);
        drop(win_b);
        drop(win_c);
        assert_eq!(fs::read_to_string(&auth_path).unwrap(), session_a);
    }

    #[test]
    fn session_matching_follows_refresh_token_across_access_token_refreshes() {
        let dir = TestDir::new("multi-window");
        let auth_path = dir.0.join("auth.json");
        let account_a_v1 = r#"{"oauth_token":{"access_token":"tok1","refresh_token":"ref-A","expires_at":"2026"}}"#;
        let account_a_v2 = r#"{"oauth_token":{"access_token":"tok2","refresh_token":"ref-A","expires_at":"2027"}}"#;
        let account_b = r#"{"oauth_token":{"access_token":"tok3","refresh_token":"ref-B","expires_at":"2027"}}"#;

        // Window B replaced auth.json with a different account -> removing A
        // must leave B intact.
        write_file_atomic(&auth_path, account_b, true).unwrap();
        with_auth_lock(&auth_path, |p| remove_file_if_same_session(p, account_a_v1)).unwrap();
        assert_eq!(fs::read_to_string(&auth_path).unwrap(), account_b);

        // Window B refreshed account A's access token -> removing A still
        // matches by refresh_token and deletes the revoked session.
        write_file_atomic(&auth_path, account_a_v2, true).unwrap();
        with_auth_lock(&auth_path, |p| remove_file_if_same_session(p, account_a_v1)).unwrap();
        assert!(!auth_path.exists());
    }

    #[test]
    fn expiry_bounds_an_in_flight_poll_and_writes_nothing() {
        let dir = TestDir::new("expiry-in-flight");
        let auth_path = dir.0.join("auth.json");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ctx, _rx) = test_auth_ctx(auth_path.clone(), 1);
            let result = poll_sign_in(
                1,
                Duration::from_millis(5),
                Duration::from_millis(40),
                &ctx.gate,
                || async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok(PollOutcome::SignedIn(r#"{"refresh_token":"late"}"#.into()))
                },
            )
            .await;
            assert_eq!(result, Some(Err(CODE_EXPIRED.to_string())));
            assert!(!auth_path.exists());
        });
    }

    #[test]
    fn persistence_failure_is_reported_instead_of_claiming_signed_in() {
        let dir = TestDir::new("persist-fail");
        // Point auth_path at an existing directory so rename fails cleanly on
        // every platform.
        let auth_path = dir.0.join("unwritable-dir");
        fs::create_dir_all(&auth_path).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let backend = Backend::with(
            rt,
            OnceLock::from(Err("offline".into())),
            auth_path,
            None,
            egui::Context::default(),
        );
        {
            let mut g = backend.auth_gate.lock().unwrap();
            g.active = 1;
            g.pending_session = Some((1, r#"{"refresh_token":"ok"}"#.into()));
        }
        backend.persist_sign_in(1);
        let event = backend
            .received
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        match event {
            Event::SignInFinished {
                attempt: 1,
                result: Err(why),
            } => assert!(why.contains("could not save your session"), "{why}"),
            other => panic!("expected persistence error, got {other:?}"),
        }
        assert!(backend.auth_gate.lock().unwrap().session.is_none());
    }

    #[test]
    fn pick_artwork_prefers_smallest_https_meeting_target() {
        let thumb = |url: &str, w: u32, h: u32| -> Thumbnail {
            serde_json::from_str(&format!(r#"{{"url":"{url}","width":{w},"height":{h}}}"#)).unwrap()
        };
        let thumbs = vec![
            thumb("http://insecure.example/120.jpg", 120, 120),
            thumb("https://cdn.example/60.jpg", 60, 60),
            thumb("https://cdn.example/544.jpg", 544, 544),
            thumb("https://cdn.example/120.jpg", 120, 120),
        ];
        assert_eq!(
            pick_artwork(&thumbs, 96).as_deref(),
            Some("https://cdn.example/120.jpg")
        );
        assert_eq!(
            pick_artwork(&thumbs, 224).as_deref(),
            Some("https://cdn.example/544.jpg")
        );
        // Falls back to the largest available HTTPS thumbnail when all are smaller.
        assert_eq!(
            pick_artwork(&thumbs[..2], 224).as_deref(),
            Some("https://cdn.example/60.jpg")
        );
        // Ignores non-HTTPS URLs.
        assert_eq!(pick_artwork(&thumbs[..1], 96), None);
    }

    #[test]
    fn decode_square_artwork_center_crops_scales_and_rejects_garbage() {
        // 200x100 wide image with a red center square and blue left/right margins.
        let mut img = image::RgbaImage::new(200, 100);
        for (x, _y, px) in img.enumerate_pixels_mut() {
            *px = if (50..150).contains(&x) {
                image::Rgba([220, 30, 40, 255])
            } else {
                image::Rgba([20, 40, 220, 255])
            };
        }
        let mut encoded = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Png)
            .unwrap();

        let decoded = decode_square_artwork(&encoded, 64).expect("valid png decodes");
        assert_eq!(decoded.size, [64, 64]);
        assert_eq!(decoded.rgba.len(), 64 * 64 * 4);
        // After center-cropping to the middle 100x100, every pixel is red.
        assert!(decoded.rgba[0] > 200 && decoded.rgba[2] < 60);

        assert!(decode_square_artwork(b"not an image", 64).is_none());
        assert!(decode_square_artwork(&encoded, 0).is_none());
    }

    #[test]
    fn artwork_load_rejects_non_https_and_caps_admitted_concurrency() {
        let backend = Backend::offline("offline");
        let insecure = ArtworkKey {
            url: "http://cdn.example/cover.jpg".into(),
            target_px: 96,
        };
        assert!(backend.load_artwork(0, insecure.clone()));
        assert_eq!(
            backend.poll(),
            Some(Event::ArtworkLoaded {
                generation: 0,
                key: insecure,
                image: None,
            })
        );

        // Hold all concurrency slots so no new fetch can start immediately.
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_ARTWORK {
            held.push(backend.artwork_permits.clone().try_acquire_owned().unwrap());
        }
        let key = ArtworkKey {
            url: "https://cdn.example/cover.jpg".into(),
            target_px: 96,
        };
        assert!(
            !backend.load_artwork(1, key.clone()),
            "must not queue behind full concurrency slots"
        );
        assert!(backend.poll().is_none());

        // Releasing one slot admits the next request right away.
        held.pop();
        assert!(backend.load_artwork(1, key.clone()));
        assert_eq!(
            backend.poll(),
            Some(Event::ArtworkLoaded {
                generation: 1,
                key,
                image: None,
            })
        );
    }

    #[test]
    fn artist_and_album_refs_filter_empty_ids_and_use_single_artist_fallback() {
        let mk_artist = |id: Option<&str>, name: &str| -> rustypipe::model::ArtistId {
            serde_json::from_value(serde_json::json!({ "id": id, "name": name })).unwrap()
        };
        let mk_album = |id: &str, name: &str| -> rustypipe::model::AlbumId {
            serde_json::from_value(serde_json::json!({ "id": id, "name": name })).unwrap()
        };

        // Primary artist with missing/empty id falls back to track's artist_id
        // even on multi-artist tracks, while collaborators without IDs stay plain.
        assert_eq!(
            artist_refs(
                vec![mk_artist(Some(""), "Radiohead"), mk_artist(None, "Guest"),],
                Some("UC1".into()),
            ),
            vec![
                ArtistRef {
                    id: Some("UC1".into()),
                    name: "Radiohead".into(),
                },
                ArtistRef {
                    id: None,
                    name: "Guest".into(),
                },
            ]
        );
        // Do not copy fallback_id onto an unlinked first credit if another credit already holds it.
        assert_eq!(
            artist_refs(
                vec![
                    mk_artist(None, "Intro"),
                    mk_artist(Some("UC1"), "Radiohead")
                ],
                Some("UC1".into()),
            ),
            vec![
                ArtistRef {
                    id: None,
                    name: "Intro".into(),
                },
                ArtistRef {
                    id: Some("UC1".into()),
                    name: "Radiohead".into(),
                },
            ]
        );
        // Empty-named primary credit must not pass its fallback_id to a later collaborator.
        assert_eq!(
            artist_refs(
                vec![mk_artist(None, ""), mk_artist(None, "Guest")],
                Some("UC1".into()),
            ),
            vec![ArtistRef {
                id: None,
                name: "Guest".into(),
            }]
        );
        // Album with empty ID stays readable text without a broken link; empty name is skipped.
        assert_eq!(
            album_ref(Some(mk_album("", "In Rainbows"))),
            Some(AlbumRef {
                id: None,
                name: "In Rainbows".into(),
            })
        );
        assert_eq!(album_ref(Some(mk_album("MPRE1", ""))), None);
    }

    #[test]
    fn extract_access_token_and_parse_guide_premium_handle_valid_and_malformed_json() {
        assert_eq!(
            extract_access_token(
                r#"{"oauth_token":{"access_token":"tok123","refresh_token":"r"}}"#
            )
            .as_deref(),
            Some("tok123")
        );
        assert_eq!(
            extract_access_token(r#"{"oauth_token":{"access_token":"  "}}"#),
            None
        );
        assert_eq!(extract_access_token("{bad json"), None);

        let premium_guide = serde_json::json!({
            "topbar": {
                "guideSectionRenderer": {
                    "items": [{
                        "guideAccountEntryRenderer": {
                            "hasUnlimitedEntitlement": true
                        }
                    }]
                }
            }
        });
        assert_eq!(parse_guide_premium(&premium_guide), Some(true));

        let free_guide = serde_json::json!({
            "topbar": {
                "guideSectionRenderer": {
                    "items": [{
                        "guideAccountEntryRenderer": {
                            "hasUnlimitedEntitlement": false
                        }
                    }]
                }
            }
        });
        assert_eq!(parse_guide_premium(&free_guide), Some(false));

        let missing = serde_json::json!({ "topbar": { "items": [] } });
        assert_eq!(parse_guide_premium(&missing), None);

        let wrong_type = serde_json::json!({
            "topbar": { "hasUnlimitedEntitlement": "yes" }
        });
        assert_eq!(parse_guide_premium(&wrong_type), None);
    }

    #[test]
    fn tv_library_and_playlist_parsers_extract_rows_tracks_durations_and_continuations() {
        let library_json = serde_json::json!({
            "contents": {
                "items": [
                    {
                        "tileRenderer": {
                            "onSelectCommand": { "browseEndpoint": { "browseId": "VLLM" } },
                            "metadata": {
                                "tileMetadataRenderer": {
                                    "title": { "runs": [{ "text": "Liked Music" }] },
                                    "lines": [{
                                        "lineRenderer": {
                                            "items": [
                                                { "lineItemRenderer": { "text": { "simpleText": "Auto playlist" } } },
                                                { "lineItemRenderer": { "text": { "simpleText": "•" } } },
                                                { "lineItemRenderer": { "text": { "simpleText": "42 songs" } } }
                                            ]
                                        }
                                    }]
                                }
                            },
                            "header": {
                                "tileHeaderRenderer": {
                                    "thumbnail": {
                                        "thumbnails": [
                                            { "url": "http://insecure.example/a.jpg", "width": 120, "height": 120 },
                                            { "url": "https://img.example/small.jpg", "width": 60, "height": 60 },
                                            { "url": "https://img.example/mid.jpg", "width": 120, "height": 120 },
                                            { "url": "https://img.example/big.jpg", "width": 544, "height": 544 }
                                        ]
                                    }
                                }
                            }
                        }
                    },
                    // Duplicate browseId is ignored.
                    {
                        "tileRenderer": {
                            "onSelectCommand": { "browseEndpoint": { "browseId": "VLLM" } },
                            "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Duplicate" } } }
                        }
                    },
                    // Missing browseId is ignored.
                    {
                        "tileRenderer": {
                            "onSelectCommand": {},
                            "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "No ID" } } }
                        }
                    }
                ]
            }
        });
        let (rows, next) = parse_tv_library_initial(&library_json).expect("valid library payload");
        assert_eq!(rows.len(), 1);
        assert_eq!(next, None);
        assert_eq!(rows[0].id, "VLLM");
        assert_eq!(rows[0].title, "Liked Music");
        assert_eq!(rows[0].subtitle, "Auto playlist · 42 songs");
        assert_eq!(
            rows[0].artwork.as_deref(),
            Some("https://img.example/mid.jpg")
        );
        assert_eq!(parse_tv_library_initial(&serde_json::json!({})), None);
        assert_eq!(
            parse_tv_library_initial(&serde_json::json!({"contents": null})),
            None
        );
        assert_eq!(
            parse_tv_library_initial(&serde_json::json!({"contents": {}})),
            None
        );
        assert_eq!(
            parse_tv_library_initial(
                &serde_json::json!({"contents": {"gridRenderer": {"items": [{}]}}})
            ),
            None
        );
        assert_eq!(
            parse_tv_library_initial(&serde_json::json!({
                "contents": {
                    "gridRenderer": { "contents": [{}] },
                    "messageRenderer": { "text": { "simpleText": "No playlists" } },
                    "continuations": [{
                        "nextContinuationData": { "continuation": "tok_next" }
                    }]
                }
            })),
            None
        );
        assert_eq!(
            parse_tv_library_initial(&serde_json::json!({"contents": {"messageRenderer": null}})),
            None
        );
        assert_eq!(
            parse_tv_library_initial(&serde_json::json!({"contents": {"messageRenderer": {}}})),
            None
        );
        assert_eq!(
            parse_tv_library_initial(&serde_json::json!({"error": {"code": 400}, "contents": {}})),
            None
        );
        assert_eq!(
            parse_tv_library_initial(
                &serde_json::json!({"contents": {"gridRenderer": {"items": []}}})
            ),
            Some((vec![], None))
        );
        assert_eq!(
            parse_tv_library_initial(
                &serde_json::json!({"contents": {"messageRenderer": {"text": {"simpleText": "No saved albums"}}}})
            ),
            Some((vec![], None))
        );

        let playlist_json = serde_json::json!({
            "contents": {
                "twoColumnRenderer": {
                    "leftColumn": {
                        "entityMetadataRenderer": {
                            "title": { "simpleText": "Liked Music" },
                            "bylines": [{
                                "lineRenderer": {
                                    "items": [{ "lineItemRenderer": { "text": { "simpleText": "42 songs" } } }]
                                }
                            }],
                            "thumbnail": {
                                "thumbnails": [{ "url": "https://img.example/header.jpg", "width": 300, "height": 300 }]
                            }
                        }
                    },
                    "rightColumn": {
                        "items": [{
                            "tileRenderer": {
                                "onSelectCommand": { "watchEndpoint": { "videoId": "vid1" } },
                                "metadata": {
                                    "tileMetadataRenderer": {
                                        "title": { "runs": [{ "text": "Weird Fishes" }] },
                                        "lines": [{
                                            "lineRenderer": {
                                                "items": [{ "lineItemRenderer": { "text": { "simpleText": "Radiohead" } } }]
                                            }
                                        }]
                                    }
                                },
                                "header": {
                                    "tileHeaderRenderer": {
                                        "thumbnail": {
                                            "thumbnails": [{ "url": "https://img.example/t1.jpg", "width": 120, "height": 120 }]
                                        },
                                        "thumbnailOverlays": [{
                                            "thumbnailOverlayTimeStatusRenderer": {
                                                "text": { "simpleText": "5:18" }
                                            }
                                        }]
                                    }
                                }
                            }
                        }],
                        "continuations": [{
                            "nextContinuationData": { "continuation": "ctok_next" }
                        }]
                    }
                }
            }
        });
        let detail = parse_tv_playlist_detail("VLLM", &playlist_json).expect("valid TV playlist");
        assert_eq!(detail.id, "VLLM");
        assert_eq!(detail.title, "Liked Music");
        assert_eq!(detail.subtitle, "42 songs");
        assert_eq!(
            detail.artwork.as_deref(),
            Some("https://img.example/header.jpg")
        );
        assert_eq!(detail.tracks.len(), 1);
        assert_eq!(detail.tracks[0].id, "vid1");
        assert_eq!(detail.tracks[0].title, "Weird Fishes");
        assert_eq!(detail.tracks[0].subtitle, "Radiohead");
        assert_eq!(detail.tracks[0].length.as_deref(), Some("5:18"));
        assert_eq!(detail.tracks[0].duration_secs, Some(318));
        assert_eq!(
            detail.next_page,
            Some(PlaylistContinuation::TvBrowse {
                token: "ctok_next".into(),
            })
        );
        assert_eq!(
            parse_tv_playlist_detail("VLLM", &serde_json::json!({})),
            None
        );
        assert_eq!(
            parse_tv_playlist_detail("VLLM", &serde_json::json!({"contents": null})),
            None
        );
        assert_eq!(
            parse_tv_playlist_detail("VLLM", &serde_json::json!({"contents": {}})),
            None
        );
        assert_eq!(
            parse_tv_playlist_detail(
                "VLLM",
                &serde_json::json!({"contents": {"entityMetadataRenderer": {}}})
            ),
            None
        );
        assert_eq!(
            parse_tv_playlist_detail(
                "VLLM",
                &serde_json::json!({
                    "contents": {
                        "twoColumnRenderer": {
                            "leftColumn": {
                                "entityMetadataRenderer": { "title": { "simpleText": "Bad" } }
                            },
                            "rightColumn": { "items": [{}] }
                        }
                    }
                })
            ),
            None
        );
        assert_eq!(
            parse_tv_playlist_detail(
                "VLLM",
                &serde_json::json!({
                    "contents": {
                        "entityMetadataRenderer": { "title": { "simpleText": "Bad" } },
                        "messageRenderer": null
                    }
                })
            ),
            None
        );
        assert_eq!(
            parse_tv_playlist_detail(
                "VLLM",
                &serde_json::json!({"error": {"code": 500}, "contents": {}})
            ),
            None
        );
        let empty_valid = parse_tv_playlist_detail(
            "VLPL_empty",
            &serde_json::json!({
                "contents": {
                    "twoColumnRenderer": {
                        "leftColumn": {
                            "entityMetadataRenderer": {
                                "title": { "simpleText": "Empty Mix" }
                            }
                        },
                        "rightColumn": { "items": [] }
                    }
                }
            }),
        )
        .expect("empty playlist with header and list container is valid");
        assert_eq!(empty_valid.title, "Empty Mix");
        assert!(empty_valid.tracks.is_empty());

        let cont_json = serde_json::json!({
            "continuationContents": {
                "gridContinuation": {
                    "items": [{
                        "tileRenderer": {
                            "onSelectCommand": { "watchEndpoint": { "videoId": "vid2" } },
                            "metadata": {
                                "tileMetadataRenderer": {
                                    "title": { "simpleText": "Reckoner" }
                                }
                            }
                        }
                    }]
                }
            }
        });
        let page2 = parse_tv_playlist_page(&cont_json).expect("valid continuation page");
        assert_eq!(page2.tracks.len(), 1);
        assert_eq!(page2.tracks[0].id, "vid2");
        assert_eq!(parse_tv_playlist_page(&serde_json::json!({})), None);
        assert_eq!(
            parse_tv_playlist_page(&serde_json::json!({"continuationContents": {}})),
            None
        );
        assert_eq!(
            parse_tv_playlist_page(&serde_json::json!({"continuationContents": null})),
            None
        );
        assert_eq!(
            parse_tv_playlist_page(&serde_json::json!({"onResponseReceivedActions": []})),
            None
        );
        assert_eq!(
            parse_tv_playlist_page(
                &serde_json::json!({"continuationContents": {"gridContinuation": {"items": [{}]}}})
            ),
            None
        );
        assert_eq!(
            parse_tv_playlist_page(
                &serde_json::json!({"error": {"code": 500}, "continuationContents": {}})
            ),
            None
        );
        assert_eq!(
            parse_tv_playlist_page(
                &serde_json::json!({"continuationContents": {"gridContinuation": {"items": []}}})
            ),
            Some(PlaylistPage {
                tracks: vec![],
                next_page: None,
            })
        );
        assert_eq!(parse_tv_duration_secs("3:05"), Some(185));
        assert_eq!(parse_tv_duration_secs("1:02:03"), Some(3723));
        assert_eq!(parse_tv_duration_secs("bad"), None);
    }

    #[test]
    fn tv_library_section_follows_continuations_deduplicates_and_rejects_bad_pages() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let page1 = serde_json::json!({
            "contents": {
                "gridRenderer": {
                    "items": [{
                        "tileRenderer": {
                            "onSelectCommand": { "browseEndpoint": { "browseId": "VLLM" } },
                            "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Liked Music" } } }
                        }
                    }],
                    "continuations": [{
                        "nextContinuationData": { "continuation": "tok_2" }
                    }]
                }
            }
        });
        let page2 = serde_json::json!({
            "continuationContents": {
                "gridContinuation": {
                    "items": [
                        {
                            "tileRenderer": {
                                "onSelectCommand": { "browseEndpoint": { "browseId": "VLLM" } },
                                "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Liked Music" } } }
                            }
                        },
                        {
                            "tileRenderer": {
                                "onSelectCommand": { "browseEndpoint": { "browseId": "VLPL_2" } },
                                "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Page Two Mix" } } }
                            }
                        }
                    ],
                    "continuations": [{
                        "nextContinuationData": { "continuation": "tok_3" }
                    }]
                }
            }
        });
        let page3 = serde_json::json!({
            "continuationContents": {
                "gridContinuation": {
                    "items": []
                }
            }
        });
        let section = rt
            .block_on(collect_tv_library_pages(page1.clone(), |tok| {
                let p2 = page2.clone();
                let p3 = page3.clone();
                async move {
                    match tok.as_str() {
                        "tok_2" => Ok(p2),
                        "tok_3" => Ok(p3),
                        other => panic!("unexpected continuation token: {other}"),
                    }
                }
            }))
            .ok()
            .expect("multi-page library succeeds");
        let ids: Vec<&str> = section.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["VLLM", "VLPL_2"]);
        assert_eq!(section.next_token, None);

        // A malformed tile lacking a title must not suppress a later valid tile
        // with the same browseId.
        let malformed_then_valid = serde_json::json!({
            "contents": {
                "gridRenderer": {
                    "items": [
                        {
                            "tileRenderer": {
                                "onSelectCommand": { "browseEndpoint": { "browseId": "VLLM" } },
                                "metadata": { "tileMetadataRenderer": {} }
                            }
                        },
                        {
                            "tileRenderer": {
                                "onSelectCommand": { "browseEndpoint": { "browseId": "VLLM" } },
                                "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Liked Music" } } }
                            }
                        }
                    ]
                }
            }
        });
        let (parsed_dup, _) = parse_tv_library_initial(&malformed_then_valid)
            .expect("valid tile after malformed duplicate is kept");
        assert_eq!(parsed_dup.len(), 1);
        assert_eq!(parsed_dup[0].title, "Liked Music");

        // `appendContinuationItemsAction` with `continuationItemRenderer` ->
        // `continuationCommand.token` preserves the next token for both Library
        // and Playlist pagination.
        // Unrelated actions (such as a `reloadContinuationItemsCommand` for
        // another list with a `continuationItemRenderer`, or a trailing action
        // with `nextContinuationData`) must never hijack the page's token.
        let append_lib = serde_json::json!({
            "onResponseReceivedActions": [
                {
                    "reloadContinuationItemsCommand": {
                        "continuationItems": [{
                            "continuationItemRenderer": {
                                "continuationEndpoint": {
                                    "continuationCommand": { "token": "wrong_reload" }
                                }
                            }
                        }]
                    }
                },
                {
                    "appendContinuationItemsAction": {
                        "continuationItems": [
                            {
                                "tileRenderer": {
                                    "onSelectCommand": { "browseEndpoint": { "browseId": "VLPL_append" } },
                                    "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Appended Mix" } } }
                                }
                            },
                            {
                                "continuationItemRenderer": {
                                    "continuationEndpoint": {
                                        "continuationCommand": { "token": "tok_cmd_next" }
                                    }
                                }
                            }
                        ]
                    }
                },
                {
                    "otherListAction": {
                        "continuations": [{
                            "nextContinuationData": { "continuation": "wrong_trailing" }
                        }]
                    }
                }
            ]
        });
        let (app_rows, app_next) = parse_tv_library_continuation(&append_lib)
            .expect("appendContinuationItemsAction parses library rows and token");
        assert_eq!(app_rows.len(), 1);
        assert_eq!(app_rows[0].id, "VLPL_append");
        assert_eq!(app_next.as_deref(), Some("tok_cmd_next"));

        let append_pl = serde_json::json!({
            "onResponseReceivedActions": [
                {
                    "reloadContinuationItemsCommand": {
                        "continuationItems": [{
                            "continuationItemRenderer": {
                                "continuationEndpoint": {
                                    "continuationCommand": { "token": "wrong_pl_reload" }
                                }
                            }
                        }]
                    }
                },
                {
                    "appendContinuationItemsAction": {
                        "continuationItems": [
                            {
                                "tileRenderer": {
                                    "onSelectCommand": { "watchEndpoint": { "videoId": "vid_app" } },
                                    "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Appended Song" } } }
                                }
                            },
                            {
                                "continuationItemRenderer": {
                                    "continuationEndpoint": {
                                        "continuationCommand": { "token": "tok_pl_next" }
                                    }
                                }
                            }
                        ]
                    }
                },
                {
                    "otherListAction": {
                        "continuations": [{
                            "nextContinuationData": { "continuation": "wrong_pl_trailing" }
                        }]
                    }
                }
            ]
        });
        let pl_page = parse_tv_playlist_page(&append_pl)
            .expect("appendContinuationItemsAction parses playlist tracks and token");
        assert_eq!(pl_page.tracks.len(), 1);
        assert_eq!(pl_page.tracks[0].id, "vid_app");
        assert_eq!(
            pl_page.next_page,
            Some(PlaylistContinuation::TvBrowse {
                token: "tok_pl_next".into(),
            })
        );

        // A `sectionListContinuation` wrapping a nested `gridRenderer` that
        // holds both the rows/tracks and their continuation token preserves
        // that token for both Library and Playlist pagination.
        let nested_lib = serde_json::json!({
            "continuationContents": {
                "sectionListContinuation": {
                    "contents": [{
                        "itemSectionRenderer": {
                            "contents": [{
                                "gridRenderer": {
                                    "items": [{
                                        "tileRenderer": {
                                            "onSelectCommand": { "browseEndpoint": { "browseId": "VLPL_nested" } },
                                            "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Nested Mix" } } }
                                        }
                                    }],
                                    "continuations": [{
                                        "nextContinuationData": { "continuation": "page-three-lib" }
                                    }]
                                }
                            }]
                        }
                    }]
                }
            }
        });
        let (nested_rows, nested_next) = parse_tv_library_continuation(&nested_lib)
            .expect("nested gridRenderer inside sectionListContinuation parses");
        assert_eq!(nested_rows.len(), 1);
        assert_eq!(nested_rows[0].id, "VLPL_nested");
        assert_eq!(nested_next.as_deref(), Some("page-three-lib"));

        let nested_pl = serde_json::json!({
            "continuationContents": {
                "sectionListContinuation": {
                    "contents": [{
                        "itemSectionRenderer": {
                            "contents": [{
                                "gridRenderer": {
                                    "items": [{
                                        "tileRenderer": {
                                            "onSelectCommand": { "watchEndpoint": { "videoId": "vid_nested" } },
                                            "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Nested Song" } } }
                                        }
                                    }],
                                    "continuations": [{
                                        "nextContinuationData": { "continuation": "page-three-pl" }
                                    }]
                                }
                            }]
                        }
                    }]
                }
            }
        });
        let nested_pl_page = parse_tv_playlist_page(&nested_pl)
            .expect("nested gridRenderer inside playlist sectionListContinuation parses");
        assert_eq!(nested_pl_page.tracks.len(), 1);
        assert_eq!(nested_pl_page.tracks[0].id, "vid_nested");
        assert_eq!(
            nested_pl_page.next_page,
            Some(PlaylistContinuation::TvBrowse {
                token: "page-three-pl".into(),
            })
        );

        // Paginated TV playlist without bylines avoids showing page-1 count as
        // the total playlist length; non-paginated shows the exact count.
        let no_byline_paginated = serde_json::json!({
            "contents": {
                "twoColumnRenderer": {
                    "leftColumn": {
                        "entityMetadataRenderer": {
                            "title": { "simpleText": "Long Mix" }
                        }
                    },
                    "rightColumn": {
                        "items": [{
                            "tileRenderer": {
                                "onSelectCommand": { "watchEndpoint": { "videoId": "v1" } },
                                "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Song 1" } } }
                            }
                        }],
                        "continuations": [{
                            "nextContinuationData": { "continuation": "tok_more" }
                        }]
                    }
                }
            }
        });
        let paginated_detail = parse_tv_playlist_detail("VLPL_long", &no_byline_paginated)
            .expect("paginated playlist without byline parses");
        assert_eq!(paginated_detail.subtitle, "Playlist");

        let no_byline_complete = serde_json::json!({
            "contents": {
                "twoColumnRenderer": {
                    "leftColumn": {
                        "entityMetadataRenderer": {
                            "title": { "simpleText": "Short Mix" }
                        }
                    },
                    "rightColumn": {
                        "items": [{
                            "tileRenderer": {
                                "onSelectCommand": { "watchEndpoint": { "videoId": "v1" } },
                                "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Song 1" } } }
                            }
                        }]
                    }
                }
            }
        });
        let complete_detail = parse_tv_playlist_detail("VLPL_short", &no_byline_complete)
            .expect("complete playlist without byline parses");
        assert_eq!(complete_detail.subtitle, "Playlist · 1 song");

        // An unrecognized continuation payload fails the section instead of
        // silently truncating it, including when another continuation root is empty.
        let bad = rt.block_on(collect_tv_library_pages(page1.clone(), |_| async {
            Ok(serde_json::json!({
                "continuationContents": { "gridContinuation": { "items": [{}] } },
                "onResponseReceivedActions": [
                    { "appendContinuationItemsAction": { "continuationItems": [] } }
                ]
            }))
        }));
        assert!(matches!(bad, Err(TvAuthedError::Unexpected)));
        assert_eq!(
            parse_tv_playlist_page(&serde_json::json!({
                "continuationContents": { "gridContinuation": { "items": [{}] } },
                "onResponseReceivedActions": [
                    { "appendContinuationItemsAction": { "continuationItems": [] } }
                ]
            })),
            None
        );
        // Unparsed items are rejected even when a fresh nextContinuationData token
        // is present, so malformed pages cannot be silently skipped.
        assert_eq!(
            parse_tv_library_continuation(&serde_json::json!({
                "continuationContents": {
                    "gridContinuation": {
                        "items": [{}],
                        "continuations": [{
                            "nextContinuationData": { "continuation": "tok_fresh" }
                        }]
                    }
                }
            })),
            None
        );
        assert_eq!(
            parse_tv_playlist_page(&serde_json::json!({
                "continuationContents": {
                    "gridContinuation": {
                        "items": [{}],
                        "continuations": [{
                            "nextContinuationData": { "continuation": "tok_fresh" }
                        }]
                    }
                }
            })),
            None
        );

        // A repeated continuation token fails instead of silently reporting partial rows.
        let looped = rt.block_on(collect_tv_library_pages(page1.clone(), |_| async {
            Ok(serde_json::json!({
                "continuationContents": {
                    "gridContinuation": {
                        "items": [],
                        "continuations": [{
                            "nextContinuationData": { "continuation": "tok_2" }
                        }]
                    }
                }
            }))
        }));
        assert!(matches!(looped, Err(TvAuthedError::Unexpected)));

        // Hitting MAX_LIBRARY_PAGES preserves all loaded rows AND returns the
        // remaining continuation token so the user can load more on demand,
        // while cross-batch loop detection still rejects repeated tokens.
        let mut seq = 0usize;
        let first_batch = rt
            .block_on(collect_tv_library_pages(page1, |_| {
                seq += 1;
                let next = format!("tok_next_{seq}");
                async move {
                    Ok(serde_json::json!({
                        "continuationContents": {
                            "gridContinuation": {
                                "items": [],
                                "continuations": [{
                                    "nextContinuationData": { "continuation": next }
                                }]
                            }
                        }
                    }))
                }
            }))
            .ok()
            .expect("batch capped at MAX_LIBRARY_PAGES keeps rows and next token");
        assert_eq!(seq, MAX_LIBRARY_PAGES - 1);
        assert_eq!(first_batch.rows.len(), 1);
        let resume_token = first_batch
            .next_token
            .clone()
            .expect("remaining continuation token is preserved");

        // Continuing from the preserved token loads the rest cleanly.
        let second_batch = rt
            .block_on(collect_tv_library_continuation_pages(
                resume_token.clone(),
                first_batch.seen_tokens.clone(),
                |tok| {
                    assert_eq!(tok, resume_token);
                    async move {
                        Ok(serde_json::json!({
                            "continuationContents": {
                                "gridContinuation": {
                                    "items": [{
                                        "tileRenderer": {
                                            "onSelectCommand": { "browseEndpoint": { "browseId": "VLPL_21" } },
                                            "metadata": { "tileMetadataRenderer": { "title": { "simpleText": "Page 21" } } }
                                        }
                                    }]
                                }
                            }
                        }))
                    }
                },
            ))
            .ok()
            .expect("second batch loads remaining rows");
        assert_eq!(second_batch.rows.len(), 1);
        assert_eq!(second_batch.rows[0].id, "VLPL_21");
        assert_eq!(second_batch.next_token, None);

        // Looping back to a token from the first batch is rejected.
        let cross_batch_loop = rt.block_on(collect_tv_library_continuation_pages(
            resume_token,
            first_batch.seen_tokens,
            |_| async {
                Ok(serde_json::json!({
                    "continuationContents": {
                        "gridContinuation": {
                            "items": [],
                            "continuations": [{
                                "nextContinuationData": { "continuation": "tok_2" }
                            }]
                        }
                    }
                }))
            },
        ));
        assert!(matches!(cross_batch_loop, Err(TvAuthedError::Unexpected)));
    }

    #[test]
    fn tv_playlist_requests_bind_to_auth_attempt_and_never_hit_public_client() {
        let dir = TestDir::new("tv-playlist-attempt-binding");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let backend = Backend::with(
            runtime,
            OnceLock::new(),
            dir.0.join("auth.json"),
            Some(dir.0.join("settings.json")),
            egui::Context::default(),
        );
        let _ = backend.artwork_http.set(Err(()));
        {
            let mut gate = backend.auth_gate.lock().unwrap();
            gate.active = 2;
            gate.session = Some(r#"{"oauth_token":{"access_token":"tok"}}"#.into());
        }

        // Stale auth_attempt (1 != active 2) fails immediately instead of
        // silently dropping or adopting the sign-out attempt.
        backend.load_detail(10, Some(1), DetailKind::Playlist, "VLPL_priv".into(), true);
        assert!(matches!(
            backend.poll(),
            Some(Event::DetailLoaded {
                request: 10,
                kind: DetailKind::Playlist,
                ref id,
                result: Err(_),
            }) if id == "VLPL_priv"
        ));

        // Reopening an uncached Library playlist while sign-out is pending
        // (`auth_attempt == None`) fails immediately without touching RustyPipe.
        backend.load_detail(11, None, DetailKind::Playlist, "VLPL_priv".into(), true);
        assert!(matches!(
            backend.poll(),
            Some(Event::DetailLoaded {
                request: 11,
                kind: DetailKind::Playlist,
                ref id,
                result: Err(_),
            }) if id == "VLPL_priv"
        ));

        // Active Library playlist whose TV HTTP client fails returns an error
        // directly without falling back to the public RustyPipe client.
        backend.load_detail(12, Some(2), DetailKind::Playlist, "VLPL_priv".into(), true);
        let deadline = Instant::now() + Duration::from_secs(2);
        let ev12 = loop {
            if let Some(ev) = backend.poll() {
                break ev;
            }
            assert!(Instant::now() < deadline, "timed out waiting for req 12");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(matches!(
            ev12,
            Event::DetailLoaded {
                request: 12,
                kind: DetailKind::Playlist,
                ref id,
                result: Err(_),
            } if id == "VLPL_priv"
        ));
        assert!(
            backend.client.get().is_none(),
            "library playlist errors must never initialize or call public RustyPipe"
        );

        // Stale TV continuation resolves with an error instead of hanging.
        backend.load_playlist_more(
            13,
            Some(1),
            "VLLM".into(),
            PlaylistContinuation::TvBrowse {
                token: "tok_next".into(),
            },
        );
        assert!(matches!(
            backend.poll(),
            Some(Event::PlaylistMoreLoaded {
                request: 13,
                ref id,
                result: Err(_),
            }) if id == "VLLM"
        ));
    }
}
