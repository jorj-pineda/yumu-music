//! Network work for the app window. Searches run on a small tokio runtime of
//! their own, never on the UI thread; each result comes back as an [`Event`]
//! and wakes the window to draw it.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;
use rustypipe::client::RustyPipe;
use rustypipe::error::AuthError;
use rustypipe::model::{AlbumItem, AlbumType, ArtistItem, MusicPlaylistItem, TrackItem};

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
}

/// The public code and URL a user enters in their browser to sign in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_url: String,
}

/// What the backend has to tell the window.
#[derive(Debug, PartialEq)]
pub enum Event {
    Searched {
        /// Which search this answers: each submitted search gets a new number,
        /// so an answer to an earlier one, even for the same text, is known.
        search: u64,
        kind: Kind,
        result: Result<Vec<Row>, String>,
    },
    /// Whether a previously saved Google sign-in is still valid on startup.
    AuthChecked { signed_in: bool },
    /// A one-time code arrived for a sign-in attempt, or fetching it failed.
    SignInCode {
        attempt: u64,
        result: Result<DeviceCode, String>,
    },
    /// A sign-in attempt completed, expired, or failed while waiting.
    SignInFinished {
        attempt: u64,
        result: Result<(), String>,
    },
    /// Signing out finished.
    SignedOut {
        attempt: u64,
        result: Result<(), String>,
    },
}

pub struct Backend {
    /// Dropped without waiting in [`Drop`], so closing the window never waits
    /// on a slow request.
    runtime: Option<tokio::runtime::Runtime>,
    /// Made by the first request, on a backend thread, because making it reads
    /// rustypipe's cache from disk. Holds why not if it could not be made.
    client: Arc<OnceLock<Result<RustyPipe, String>>>,
    /// Active sign-in polling task, aborted when cancelled or replaced.
    auth_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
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
        Self::with(runtime, OnceLock::new(), window)
    }

    fn with(
        runtime: tokio::runtime::Runtime,
        client: OnceLock<Result<RustyPipe, String>>,
        window: egui::Context,
    ) -> Self {
        let (events, received) = mpsc::channel();
        Self {
            runtime: Some(runtime),
            client: Arc::new(client),
            auth_task: Mutex::new(None),
            events,
            received,
            window,
        }
    }

    /// A backend with no network, whose searches all fail with `why`.
    #[cfg(test)]
    pub fn offline(why: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let client = OnceLock::from(Err(why.to_string()));
        Self::with(runtime, client, egui::Context::default())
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
            let client = match client.get_or_init(make_client) {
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

    /// Check whether a saved Google sign-in is still valid, off the UI thread.
    pub fn check_auth(&self) {
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |signed_in| {
            let _ = events.send(Event::AuthChecked { signed_in });
            window.request_repaint();
        };
        if let Some(Err(_)) = self.client.get() {
            return answer(false);
        }
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let client = match client.get_or_init(make_client) {
                Ok(client) => client.clone(),
                Err(_) => return answer(false),
            };
            let check = tokio::spawn(async move { client.user_auth_check_login().await });
            answer(matches!(check.await, Ok(Ok(()))));
        });
    }

    /// Start a Google device-code sign-in flow: fetches a code, sends
    /// [`Event::SignInCode`], then polls until the user approves, the code
    /// expires, or [`Self::cancel_sign_in`] stops it.
    pub fn start_sign_in(&self, attempt: u64) {
        self.cancel_sign_in();
        let events = self.events.clone();
        let window = self.window.clone();
        if let Some(Err(why)) = self.client.get() {
            let _ = events.send(Event::SignInCode {
                attempt,
                result: Err(why.clone()),
            });
            window.request_repaint();
            return;
        }
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        let handle = runtime.spawn(async move {
            let send = |event| {
                let _ = events.send(event);
                window.request_repaint();
            };
            let client = match client.get_or_init(make_client) {
                Ok(client) => client.clone(),
                Err(why) => {
                    return send(Event::SignInCode {
                        attempt,
                        result: Err(why.clone()),
                    });
                }
            };
            let code_client = client.clone();
            let code =
                match tokio::spawn(async move { code_client.user_auth_get_code().await }).await {
                    Ok(Ok(code)) => code,
                    Ok(Err(e)) => {
                        return send(Event::SignInCode {
                            attempt,
                            result: Err(auth_failure(&e)),
                        });
                    }
                    Err(_) => {
                        return send(Event::SignInCode {
                            attempt,
                            result: Err(AUTH_NO_CONNECTION.to_string()),
                        });
                    }
                };

            let verification_url = safe_verification_url(&code.verification_url).to_string();
            send(Event::SignInCode {
                attempt,
                result: Ok(DeviceCode {
                    user_code: code.user_code.clone(),
                    verification_url,
                }),
            });

            let code = Arc::new(code);
            let mut interval = u64::from(code.interval.max(1));
            let deadline = Instant::now() + Duration::from_secs(u64::from(code.expires_in));
            loop {
                let now = Instant::now();
                if now >= deadline {
                    return send(Event::SignInFinished {
                        attempt,
                        result: Err(CODE_EXPIRED.to_string()),
                    });
                }
                let wait = Duration::from_secs(interval).min(deadline - now);
                tokio::time::sleep(wait).await;
                if Instant::now() >= deadline {
                    return send(Event::SignInFinished {
                        attempt,
                        result: Err(CODE_EXPIRED.to_string()),
                    });
                }
                let poll_client = client.clone();
                let poll_code = Arc::clone(&code);
                let polled =
                    tokio::spawn(async move { poll_client.user_auth_login(&poll_code).await })
                        .await;
                match polled {
                    Ok(Ok(true)) => {
                        return send(Event::SignInFinished {
                            attempt,
                            result: Ok(()),
                        });
                    }
                    Ok(Ok(false)) => {}
                    Ok(Err(rustypipe::error::Error::Auth(AuthError::Other(msg))))
                        if msg.starts_with("slow_down") =>
                    {
                        interval = interval.saturating_add(5);
                    }
                    Ok(Err(e)) => {
                        return send(Event::SignInFinished {
                            attempt,
                            result: Err(auth_failure(&e)),
                        });
                    }
                    Err(_) => {
                        return send(Event::SignInFinished {
                            attempt,
                            result: Err(AUTH_NO_CONNECTION.to_string()),
                        });
                    }
                }
            }
        });
        *self.auth_task.lock().unwrap() = Some(handle);
    }

    /// Stop waiting on any in-progress sign-in attempt.
    pub fn cancel_sign_in(&self) {
        if let Some(handle) = self.auth_task.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// Revoke the saved Google sign-in and remove it from the local cache.
    pub fn sign_out(&self, attempt: u64) {
        self.cancel_sign_in();
        let events = self.events.clone();
        let window = self.window.clone();
        let answer = move |result| {
            let _ = events.send(Event::SignedOut { attempt, result });
            window.request_repaint();
        };
        if let Some(Err(why)) = self.client.get() {
            return answer(Err(why.clone()));
        }
        let client = self.client.clone();
        let runtime = self.runtime.as_ref().expect("runtime lives until drop");
        runtime.spawn(async move {
            let client = match client.get_or_init(make_client) {
                Ok(client) => client.clone(),
                Err(why) => return answer(Err(why.clone())),
            };
            let logout = tokio::spawn(async move { client.user_auth_logout().await }).await;
            answer(match logout {
                Ok(Ok(())) | Ok(Err(rustypipe::error::Error::Auth(AuthError::NoLogin))) => Ok(()),
                Ok(Err(e)) => Err(sign_out_failure(&e)),
                Err(_) => Err(SIGN_OUT_NO_CONNECTION.to_string()),
            });
        });
    }

    /// The next piece of news, if there is one. Never waits.
    pub fn poll(&self) -> Option<Event> {
        self.received.try_recv().ok()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.cancel_sign_in();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn make_client() -> Result<RustyPipe, String> {
    // Search only, so rustypipe never needs its PO token helper.
    RustyPipe::builder()
        .storage_dir("cache")
        .no_botguard()
        .build()
        .map_err(|e| format!("Could not start searching. ({e})"))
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
    let artists = names(&t.artists);
    let album = t.album.map(|a| a.name);
    Row {
        subtitle: dotted([Some(artists.as_str()), album.as_deref()]),
        length: t.duration.map(length),
        id: t.id,
        title: t.name,
    }
}

fn album(a: AlbumItem) -> Row {
    let kind = match a.album_type {
        AlbumType::Album => "Album",
        AlbumType::Ep => "EP",
        AlbumType::Single => "Single",
        AlbumType::Audiobook => "Audiobook",
        AlbumType::Show => "Show",
        // A kind added in a later rustypipe.
        _ => "Album",
    };
    let artists = names(&a.artists);
    let year = a.year.map(|y| y.to_string());
    Row {
        subtitle: dotted([Some(kind), Some(artists.as_str()), year.as_deref()]),
        length: None,
        id: a.id,
        title: a.name,
    }
}

fn artist(a: ArtistItem) -> Row {
    let subscribers = a
        .subscriber_count
        .map(|n| format!("{} subscribers", count(n)));
    Row {
        subtitle: dotted([Some("Artist"), subscribers.as_deref()]),
        length: None,
        id: a.id,
        title: a.name,
    }
}

fn playlist(p: MusicPlaylistItem) -> Row {
    let channel = p.channel.map(|c| c.name);
    let songs = p.track_count.map(|n| match n {
        1 => "1 song".to_string(),
        n => format!("{} songs", count(n)),
    });
    Row {
        subtitle: dotted([Some("Playlist"), channel.as_deref(), songs.as_deref()]),
        length: None,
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
const DEFAULT_VERIFICATION_URL: &str = "https://www.google.com/device";
const AUTH_NO_CONNECTION: &str =
    "Could not reach Google to sign in. Check your internet connection.";
const SIGN_OUT_NO_CONNECTION: &str =
    "Could not reach Google to sign out. Check your internet connection.";
const CODE_EXPIRED: &str = "That sign-in code expired. Try signing in again.";

/// Allow only Google's HTTPS device verification page to be opened from a
/// server response.
fn safe_verification_url(url: &str) -> &str {
    let allowed = |prefix: &str| {
        url.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
    };
    if allowed("https://www.google.com/device") || allowed("https://google.com/device") {
        url
    } else {
        DEFAULT_VERIFICATION_URL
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

/// A failed search, in a plain sentence.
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
    fn verification_url_only_allows_google_device_page() {
        assert_eq!(
            safe_verification_url("https://www.google.com/device"),
            "https://www.google.com/device"
        );
        assert_eq!(
            safe_verification_url("https://google.com/device?user_code=ABC"),
            "https://google.com/device?user_code=ABC"
        );
        assert_eq!(
            safe_verification_url("http://www.google.com/device"),
            DEFAULT_VERIFICATION_URL
        );
        assert_eq!(
            safe_verification_url("https://evil.example/device"),
            DEFAULT_VERIFICATION_URL
        );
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
        backend.check_auth();
        assert_eq!(
            backend.poll(),
            Some(Event::AuthChecked { signed_in: false })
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
                result: Err("no network in tests".into()),
            })
        );
    }
}
