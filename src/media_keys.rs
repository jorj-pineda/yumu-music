//! The desktop's media controls: the media keys, Now Playing in macOS's
//! Control Center, MPRIS on Linux and the media overlay on Windows. They show
//! what is playing and send Play, Pause, Next, Previous and seeks back.
//!
//! The app publishes only when something the panel shows has changed (track,
//! play state, or a jump in position), so an idle or steadily playing window
//! makes no calls. The panels advance the position themselves while playing.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::backend::PlayTrack;

/// How far the reported position may drift from where the panel thinks it
/// is before it is told again (a seek, or a stall while loading).
const DRIFT: Duration = Duration::from_millis(1500);

/// How far a seek without an amount moves (some Linux panels send one).
pub const SEEK_STEP: Duration = Duration::from_secs(10);

/// How long after a new track is published a request to move to a position
/// is ignored: the panel may have meant the track before it.
const SCRUB_GRACE: Duration = Duration::from_millis(750);

/// MPRIS clients read the position from the last value given, without
/// counting on from it, so on Linux it is refreshed this often while playing.
#[cfg(all(unix, not(target_os = "macos")))]
const REFRESH: Option<Duration> = Some(Duration::from_secs(1));
#[cfg(not(all(unix, not(target_os = "macos"))))]
const REFRESH: Option<Duration> = None;

/// What the panels show for the play state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Stopped,
    Playing,
    Paused,
}

/// A command from the media keys or a panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    /// Go to this position in the track.
    SetPosition(Duration),
    /// Move by this much, forward when `true`.
    SeekBy(Duration, bool),
    /// Stop: pause and go back to the start of the track.
    Stop,
    Raise,
    Quit,
}

/// The track the panels show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Option<Duration>,
    pub artwork: Option<String>,
}

impl Metadata {
    pub fn of(track: &PlayTrack) -> Self {
        let artist = if track.artists.is_empty() {
            track.subtitle.clone()
        } else {
            track
                .artists
                .iter()
                .map(|artist| artist.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        Self {
            title: track.title.clone(),
            artist,
            album: track.album.as_ref().map(|album| album.name.clone()),
            duration: track
                .duration_secs
                .map(|secs| Duration::from_secs(secs.into())),
            // Every video has this thumbnail, so a panel never keeps the
            // last track's cover for want of one.
            artwork: Some(
                track.artwork.clone().unwrap_or_else(|| {
                    format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", track.id)
                }),
            ),
        }
    }
}

/// Where the platform's controls are sent. A trait so tests can record what
/// would have been published.
pub trait Panel {
    fn set_metadata(&mut self, metadata: Option<&Metadata>);
    fn set_state(&mut self, state: State, position: Duration);
}

/// What the panel should show.
pub struct Snapshot<'a> {
    /// The playing track and its queue id.
    pub track: Option<(u64, &'a PlayTrack)>,
    pub state: State,
    pub position: Duration,
    /// Counts the user's seeks, so even a short one is passed on.
    pub seek: u64,
}

/// What the app last told the panel, to skip calls that change nothing.
struct Published {
    track: Option<u64>,
    metadata: Option<Metadata>,
    state: State,
    position: Duration,
    seek: u64,
    at: Instant,
    track_at: Instant,
}

/// The app's link to the media controls: commands come in through `poll`,
/// and `publish` keeps the panel in step with playback.
pub struct MediaKeys {
    panel: Option<Box<dyn Panel>>,
    commands: mpsc::Receiver<Command>,
    last: Option<Published>,
}

impl MediaKeys {
    /// No media controls: for tests, and where the platform refused them.
    pub fn none() -> Self {
        Self::with_panel(None, mpsc::channel().1)
    }

    pub fn with_panel(panel: Option<Box<dyn Panel>>, commands: mpsc::Receiver<Command>) -> Self {
        Self {
            panel,
            commands,
            last: None,
        }
    }

    /// The commands received since the last call.
    pub fn poll(&self) -> Vec<Command> {
        self.commands.try_iter().collect()
    }

    /// Whether a request to move to a position should be ignored because a
    /// new track was published moments ago: the panel may have meant the
    /// one before it.
    pub fn track_just_changed(&self, now: Instant) -> bool {
        self.last
            .as_ref()
            .is_some_and(|last| now.saturating_duration_since(last.track_at) < SCRUB_GRACE)
    }

    /// Tells the panel what `snapshot` shows, if that differs from what it
    /// already shows.
    pub fn publish(&mut self, snapshot: Snapshot<'_>, now: Instant) {
        let Some(panel) = self.panel.as_mut() else {
            return;
        };
        let uid = snapshot.track.map(|(uid, _)| uid);
        let metadata = snapshot.track.map(|(_, track)| Metadata::of(track));
        let new_track = self.last.as_ref().is_none_or(|last| last.track != uid);
        let new_metadata = new_track
            || self
                .last
                .as_ref()
                .is_some_and(|last| last.metadata != metadata);
        let new_state = new_metadata
            || self.last.as_ref().is_some_and(|last| {
                let since = now.saturating_duration_since(last.at);
                let expected = if last.state == State::Playing {
                    last.position + since
                } else {
                    last.position
                };
                last.state != snapshot.state
                    || last.seek != snapshot.seek
                    || expected.abs_diff(snapshot.position) > DRIFT
                    || (snapshot.state == State::Playing && REFRESH.is_some_and(|r| since >= r))
            });
        if !new_state {
            return;
        }
        if new_metadata {
            panel.set_metadata(metadata.as_ref());
        }
        panel.set_state(snapshot.state, snapshot.position);
        let track_at = match &self.last {
            Some(last) if !new_track => last.track_at,
            _ => now,
        };
        self.last = Some(Published {
            track: uid,
            metadata,
            state: snapshot.state,
            position: snapshot.position,
            seek: snapshot.seek,
            at: now,
            track_at,
        });
    }

    /// Lets go of the media controls when the app closes. They are left to
    /// the process's exit rather than detached here: on Linux, detaching
    /// waits for souvlaki's D-Bus thread, which a stalled bus could hold up.
    pub fn shut_down(&mut self) {
        if let Some(panel) = self.panel.take() {
            std::mem::forget(panel);
        }
    }
}

/// Opens the platform's media controls, or `None` where they cannot start
/// (no session bus on Linux, for example); the app then runs without them.
/// `wake` is called with each command so the window redraws to handle it.
pub fn open(cc: &eframe::CreationContext<'_>, wake: impl Fn() + Send + 'static) -> MediaKeys {
    let (sender, receiver) = mpsc::channel();
    let panel = platform::open(cc, move |command| {
        if sender.send(command).is_ok() {
            wake();
        }
    });
    MediaKeys::with_panel(panel, receiver)
}

mod platform {
    use std::time::Duration;

    use souvlaki::{
        MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition,
        PlatformConfig, SeekDirection,
    };

    use super::{Command, Metadata, Panel, SEEK_STEP, State};

    struct Souvlaki(MediaControls);

    impl Panel for Souvlaki {
        fn set_metadata(&mut self, metadata: Option<&Metadata>) {
            let metadata = match metadata {
                Some(m) => MediaMetadata {
                    title: Some(&m.title),
                    artist: Some(&m.artist),
                    // Empty rather than absent, so Windows clears the last
                    // track's album.
                    album: Some(m.album.as_deref().unwrap_or("")),
                    duration: m.duration,
                    cover_url: m.artwork.as_deref(),
                },
                None => MediaMetadata::default(),
            };
            // A panel that went away is not worth interrupting playback for.
            let _ = self.0.set_metadata(metadata);
        }

        fn set_state(&mut self, state: State, position: Duration) {
            let progress = Some(MediaPosition(position));
            let playback = match state {
                State::Stopped => MediaPlayback::Stopped,
                State::Playing => MediaPlayback::Playing { progress },
                State::Paused => MediaPlayback::Paused { progress },
            };
            let _ = self.0.set_playback(playback);
        }
    }

    fn command(event: MediaControlEvent) -> Option<Command> {
        let forward = |direction| direction == SeekDirection::Forward;
        Some(match event {
            MediaControlEvent::Play => Command::Play,
            MediaControlEvent::Pause => Command::Pause,
            MediaControlEvent::Toggle => Command::Toggle,
            MediaControlEvent::Next => Command::Next,
            MediaControlEvent::Previous => Command::Previous,
            MediaControlEvent::Stop => Command::Stop,
            MediaControlEvent::Seek(direction) => Command::SeekBy(SEEK_STEP, forward(direction)),
            MediaControlEvent::SeekBy(direction, by) => Command::SeekBy(by, forward(direction)),
            MediaControlEvent::SetPosition(MediaPosition(to)) => Command::SetPosition(to),
            MediaControlEvent::Raise => Command::Raise,
            MediaControlEvent::Quit => Command::Quit,
            _ => return None,
        })
    }

    pub fn open(
        cc: &eframe::CreationContext<'_>,
        send: impl Fn(Command) + Send + 'static,
    ) -> Option<Box<dyn Panel>> {
        if !session_bus_exists() {
            return None;
        }
        let config = PlatformConfig {
            display_name: "Yumu",
            dbus_name: "yumu",
            hwnd: window_handle(cc)?,
        };
        let mut controls = MediaControls::new(config).ok()?;
        controls
            .attach(move |event| {
                if let Some(command) = command(event) {
                    send(command);
                }
            })
            .ok()?;
        Some(Box::new(Souvlaki(controls)))
    }

    /// Without a D-Bus session (a bare console, some containers) souvlaki's
    /// thread would fail on its own, so it is not started.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn session_bus_exists() -> bool {
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            || std::env::var_os("XDG_RUNTIME_DIR")
                .is_some_and(|dir| std::path::Path::new(&dir).join("bus").exists())
    }

    #[cfg(not(all(unix, not(target_os = "macos"))))]
    fn session_bus_exists() -> bool {
        true
    }

    /// Windows ties the media overlay to the window; other systems need none.
    #[cfg(target_os = "windows")]
    fn window_handle(cc: &eframe::CreationContext<'_>) -> Option<Option<*mut std::ffi::c_void>> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match cc.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(Some(handle.hwnd.get() as *mut _)),
            _ => None,
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn window_handle(_cc: &eframe::CreationContext<'_>) -> Option<Option<*mut std::ffi::c_void>> {
        Some(None)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn platform_events_become_commands() {
            assert_eq!(command(MediaControlEvent::Toggle), Some(Command::Toggle));
            assert_eq!(command(MediaControlEvent::Stop), Some(Command::Stop));
            assert_eq!(
                command(MediaControlEvent::Seek(SeekDirection::Backward)),
                Some(Command::SeekBy(SEEK_STEP, false))
            );
            assert_eq!(
                command(MediaControlEvent::SetPosition(MediaPosition(
                    Duration::from_secs(42)
                ))),
                Some(Command::SetPosition(Duration::from_secs(42)))
            );
            assert_eq!(command(MediaControlEvent::SetVolume(0.5)), None);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// A panel that records what it is told.
    #[derive(Clone, Default)]
    pub struct Recorder(pub Rc<RefCell<Vec<String>>>);

    impl Panel for Recorder {
        fn set_metadata(&mut self, metadata: Option<&Metadata>) {
            let title = metadata.map_or("none", |m| m.title.as_str());
            self.0.borrow_mut().push(format!("track {title}"));
        }

        fn set_state(&mut self, state: State, position: Duration) {
            self.0
                .borrow_mut()
                .push(format!("{state:?} at {:.1}", position.as_secs_f32()));
        }
    }

    fn track(title: &str) -> PlayTrack {
        PlayTrack {
            id: title.to_string(),
            title: title.to_string(),
            subtitle: "Artist".to_string(),
            artists: Vec::new(),
            album: None,
            duration_secs: Some(200),
            artwork: None,
        }
    }

    fn snapshot(
        track: Option<(u64, &PlayTrack)>,
        state: State,
        ms: u64,
        seek: u64,
    ) -> Snapshot<'_> {
        Snapshot {
            track,
            state,
            position: Duration::from_millis(ms),
            seek,
        }
    }

    #[test]
    fn publishes_only_what_changed() {
        let recorder = Recorder::default();
        let mut keys = MediaKeys::with_panel(Some(Box::new(recorder.clone())), mpsc::channel().1);
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut song = track("Song");

        keys.publish(snapshot(Some((1, &song)), State::Playing, 0, 0), start);
        // Playing on as expected, within Linux's refresh: nothing to say.
        keys.publish(
            snapshot(Some((1, &song)), State::Playing, 500, 0),
            start + ms(500),
        );
        // Paused; a long pause changes nothing; a short seek still counts.
        keys.publish(
            snapshot(Some((1, &song)), State::Paused, 600, 0),
            start + ms(600),
        );
        keys.publish(
            snapshot(Some((1, &song)), State::Paused, 600, 0),
            start + ms(60_000),
        );
        keys.publish(
            snapshot(Some((1, &song)), State::Paused, 1600, 1),
            start + ms(60_100),
        );
        // A stall drifts the position away from the panel's count.
        keys.publish(
            snapshot(Some((1, &song)), State::Playing, 1600, 1),
            start + ms(60_200),
        );
        keys.publish(
            snapshot(Some((1, &song)), State::Playing, 1700, 1),
            start + ms(62_200),
        );
        // The duration became known: the same track is described again.
        song.duration_secs = Some(201);
        keys.publish(
            snapshot(Some((1, &song)), State::Playing, 1800, 1),
            start + ms(62_300),
        );
        // The next track, then the end of the queue.
        let next = track("Next");
        keys.publish(
            snapshot(Some((2, &next)), State::Playing, 0, 1),
            start + ms(62_400),
        );
        keys.publish(snapshot(None, State::Stopped, 0, 1), start + ms(62_500));

        assert_eq!(
            *recorder.0.borrow(),
            [
                "track Song",
                "Playing at 0.0",
                "Paused at 0.6",
                "Paused at 1.6",
                "Playing at 1.6",
                "Playing at 1.7",
                "track Song",
                "Playing at 1.8",
                "track Next",
                "Playing at 0.0",
                "track none",
                "Stopped at 0.0",
            ]
        );
    }

    #[test]
    fn a_scrub_just_after_a_new_track_is_held_back() {
        let mut keys =
            MediaKeys::with_panel(Some(Box::new(Recorder::default())), mpsc::channel().1);
        let start = Instant::now();
        let (one, two) = (track("One"), track("Two"));
        assert!(!keys.track_just_changed(start));
        keys.publish(snapshot(Some((1, &one)), State::Playing, 0, 0), start);
        assert!(keys.track_just_changed(start + Duration::from_millis(100)));
        // A pause of the same track does not restart the grace.
        keys.publish(
            snapshot(Some((1, &one)), State::Paused, 0, 0),
            start + Duration::from_secs(5),
        );
        assert!(!keys.track_just_changed(start + Duration::from_secs(5)));
        keys.publish(
            snapshot(Some((2, &two)), State::Playing, 0, 0),
            start + Duration::from_secs(6),
        );
        assert!(keys.track_just_changed(start + Duration::from_millis(6_500)));
        assert!(!keys.track_just_changed(start + Duration::from_secs(7)));
    }

    #[test]
    fn a_track_without_a_cover_falls_back_to_its_video_thumbnail() {
        let song = track("abc");
        assert_eq!(
            Metadata::of(&song).artwork.as_deref(),
            Some("https://i.ytimg.com/vi/abc/hqdefault.jpg")
        );
    }

    #[test]
    fn artists_are_joined_and_the_subtitle_stands_in() {
        let mut song = track("Song");
        assert_eq!(Metadata::of(&song).artist, "Artist");
        song.artists = vec![
            crate::backend::ArtistRef {
                id: Some("a".into()),
                name: "One".into(),
            },
            crate::backend::ArtistRef {
                id: None,
                name: "Two".into(),
            },
        ];
        assert_eq!(Metadata::of(&song).artist, "One, Two");
        assert_eq!(Metadata::of(&song).duration, Some(Duration::from_secs(200)));
    }
}
