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
            artwork: track.artwork.clone(),
        }
    }
}

/// Where the platform's controls are sent. A trait so tests can record what
/// would have been published.
pub trait Panel {
    fn set_metadata(&mut self, metadata: Option<&Metadata>);
    fn set_state(&mut self, state: State, position: Duration);
}

/// What the app last told the panel, to skip calls that change nothing.
struct Published {
    track: Option<u64>,
    state: State,
    position: Duration,
    at: Instant,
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

    /// Tells the panel about `track` (by its queue id) in `state` at
    /// `position`, if that differs from what it already shows.
    pub fn publish(
        &mut self,
        track: Option<(u64, &PlayTrack)>,
        state: State,
        position: Duration,
        now: Instant,
    ) {
        let Some(panel) = self.panel.as_mut() else {
            return;
        };
        let uid = track.map(|(uid, _)| uid);
        let new_track = self.last.as_ref().is_none_or(|last| last.track != uid);
        let changed = new_track
            || self.last.as_ref().is_some_and(|last| {
                last.state != state || {
                    let expected = if last.state == State::Playing {
                        last.position + now.saturating_duration_since(last.at)
                    } else {
                        last.position
                    };
                    expected.abs_diff(position) > DRIFT
                }
            });
        if !changed {
            return;
        }
        if new_track {
            panel.set_metadata(track.map(|(_, track)| Metadata::of(track)).as_ref());
        }
        panel.set_state(state, position);
        self.last = Some(Published {
            track: uid,
            state,
            position,
            at: now,
        });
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
                    album: m.album.as_deref(),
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
            MediaControlEvent::Stop => Command::Pause,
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
            assert_eq!(command(MediaControlEvent::Stop), Some(Command::Pause));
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
                .push(format!("{state:?} at {}", position.as_secs()));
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

    #[test]
    fn publishes_only_what_changed() {
        let recorder = Recorder::default();
        let mut keys = MediaKeys::with_panel(Some(Box::new(recorder.clone())), mpsc::channel().1);
        let start = Instant::now();
        let song = track("Song");
        let secs = Duration::from_secs;

        keys.publish(Some((1, &song)), State::Playing, secs(0), start);
        // Playing on as expected: nothing to say.
        keys.publish(Some((1, &song)), State::Playing, secs(5), start + secs(5));
        // Paused, then a seek while paused.
        keys.publish(Some((1, &song)), State::Paused, secs(6), start + secs(6));
        keys.publish(Some((1, &song)), State::Paused, secs(6), start + secs(60));
        keys.publish(Some((1, &song)), State::Paused, secs(90), start + secs(61));
        // The next track.
        let next = track("Next");
        keys.publish(Some((2, &next)), State::Playing, secs(0), start + secs(62));
        keys.publish(None, State::Stopped, secs(0), start + secs(63));

        assert_eq!(
            *recorder.0.borrow(),
            [
                "track Song",
                "Playing at 0",
                "Paused at 6",
                "Paused at 90",
                "track Next",
                "Playing at 0",
                "track none",
                "Stopped at 0",
            ]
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
