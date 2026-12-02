//! Network work for the app window. Searches run on a small tokio runtime of
//! their own, never on the UI thread; each result comes back as an [`Event`]
//! and wakes the window to draw it.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};

use eframe::egui;
use rustypipe::client::RustyPipe;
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
}

pub struct Backend {
    /// Dropped without waiting in [`Drop`], so closing the window never waits
    /// on a slow request.
    runtime: Option<tokio::runtime::Runtime>,
    /// Made by the first search, on a backend thread, because making it reads
    /// rustypipe's cache from disk. Holds why not if it could not be made.
    client: Arc<OnceLock<Result<RustyPipe, String>>>,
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

    /// The next piece of news, if there is one. Never waits.
    pub fn poll(&self) -> Option<Event> {
        self.received.try_recv().ok()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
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
}
