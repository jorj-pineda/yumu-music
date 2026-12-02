//! Yumu, a native client for YouTube Music.
//!
//! `yumu` opens the app window. `yumu artist song` is the command-line
//! prototype: it searches and plays the top results in the terminal.

mod app;
mod player;
mod theme;
mod ui;

use std::{
    error::Error,
    io::{self, BufRead},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use rustypipe::client::RustyPipe;

fn main() {
    quiet_rustypipe_panics();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let query = args.join(" ");
    let result = if args.is_empty() {
        // The window must run on the main thread (macOS requires it).
        app::run().map_err(|e| e.to_string().into())
    } else if query.trim().is_empty() {
        // Asked for the terminal player, but with nothing to search.
        eprintln!("usage: yumu [search terms]");
        std::process::exit(2);
    } else {
        tokio::runtime::Runtime::new()
            .map_err(Into::into)
            .and_then(|runtime| runtime.block_on(run_cli(query)))
    };
    // Print errors as plain sentences, not Rust's debug format.
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

async fn run_cli(query: String) -> Result<(), Box<dyn Error>> {
    // Search only, so rustypipe never needs its PO token helper.
    let rp = RustyPipe::builder()
        .storage_dir("cache")
        .no_botguard()
        .build()?;

    let t = Instant::now();
    // In its own task, so a rustypipe panic (see quiet_rustypipe_panics) is
    // an error here instead of a crash.
    let search = tokio::spawn(async move { rp.query().music_search_tracks(&query).await });
    let results = match search.await {
        Ok(Ok(results)) => results,
        Ok(Err(e)) => return Err(search_failure(&e).into()),
        Err(_) => return Err(NO_CONNECTION.into()),
    };
    println!("search: {} ms", t.elapsed().as_millis());
    for (i, track) in results.items.items.iter().take(5).enumerate() {
        let artists: Vec<_> = track.artists.iter().map(|a| a.name.as_str()).collect();
        println!("  {}. {} - {}", i + 1, artists.join(", "), track.name);
    }
    let queue: Vec<Track> = results
        .items
        .items
        .iter()
        .take(5)
        .map(|t| Track {
            name: t.name.clone(),
            id: t.id.clone(),
        })
        .collect();
    if queue.is_empty() {
        return Err("no results".into());
    }

    // Playback blocks until the queue ends; keep it off the async runtime.
    tokio::task::spawn_blocking(move || play_queue(&queue)).await??;
    Ok(())
}

const NO_CONNECTION: &str = "Could not search YouTube Music. Check your internet connection.";

/// A failed search, in a plain sentence.
fn search_failure(e: &rustypipe::error::Error) -> String {
    match e {
        // The HTTP client's own text names URLs and sockets; say what it means.
        rustypipe::error::Error::Http(_) => NO_CONNECTION.to_string(),
        e => format!("Could not search YouTube Music. ({e})"),
    }
}

/// rustypipe 0.11.4 unwraps a network error when it fetches its visitor ID
/// (src/util/visitor_data.rs:113), so it panics when offline. Search runs in
/// its own task, which turns that panic into an error with a plain message;
/// this keeps the panic's own text out of the terminal. Panics anywhere else
/// still print as usual.
fn quiet_rustypipe_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Matches the crate's folder name with either path separator, as on
        // Windows.
        let in_rustypipe = info
            .location()
            .is_some_and(|at| at.file().contains("rustypipe-"));
        if !in_rustypipe {
            default(info);
        }
    }));
}

struct Track {
    name: String,
    id: String,
}

/// Play the queue in order, taking controls typed on stdin. While a track
/// plays, the next one is fetched once the current download is done, so it
/// starts without waiting for yt-dlp.
fn play_queue(queue: &[Track]) -> Result<(), player::PlayError> {
    println!(
        "controls: p pause/resume, s 90 | s +10 | s -10 seek, v 50 volume, n next, b back, q quit"
    );

    // Read lines on their own thread so the loop below can also notice the
    // end of a track.
    let (lines_tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut index = 0;
    let mut volume = 1.0;
    // The next track's audio, fetched ahead, with its place in the queue.
    let mut prefetched: Option<(usize, player::Audio)> = None;
    while let Some(track) = queue.get(index) {
        let started = Instant::now();
        let audio = match prefetched.take() {
            Some((i, audio)) if i == index => audio,
            _ => player::fetch(&track.id)?,
        };
        let playback = match player::Playback::start(audio, volume) {
            Ok(playback) => playback,
            // No sound device: no other track will play either.
            Err(e @ player::PlayError::Output(_)) => return Err(e),
            Err(e) => {
                eprintln!("Skipping {}: {e}", track.name);
                index += 1;
                continue;
            }
        };
        println!(
            "playing {}/{}: {} (first sound after {} ms)",
            index + 1,
            queue.len(),
            track.name,
            started.elapsed().as_millis()
        );

        // Where to go when this track stops: the next one unless a control
        // says otherwise.
        let mut go_to = index + 1;
        let mut prefetch_tried = false;
        while !playback.is_finished() {
            if !prefetch_tried && playback.audio().is_done() {
                prefetch_tried = true;
                if let Some(next) = queue.get(index + 1) {
                    // On failure, the normal fetch tries again when it is up.
                    match player::fetch(&next.id) {
                        Ok(audio) => prefetched = Some((index + 1, audio)),
                        Err(e) => eprintln!("could not fetch {} ahead: {e}", next.name),
                    }
                }
            }
            let line = match lines.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => continue,
                // No more input, for example stdin is not a terminal: just play.
                Err(RecvTimeoutError::Disconnected) => {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                }
            };
            match Control::parse(&line) {
                Some(Control::TogglePause) if playback.is_paused() => playback.resume(),
                Some(Control::TogglePause) => playback.pause(),
                Some(Control::Seek(to)) => {
                    let to = to.resolve(playback.position());
                    if let Err(e) = playback.seek(to) {
                        eprintln!("{e}");
                    }
                }
                Some(Control::Volume(percent)) => {
                    volume = percent / 100.0;
                    playback.set_volume(volume);
                }
                Some(Control::Next) => break,
                Some(Control::Back) => {
                    go_to = index.saturating_sub(1);
                    break;
                }
                Some(Control::Quit) => return Ok(()),
                None => {
                    eprintln!("unknown control: {line:?}");
                    continue;
                }
            }
            println!(
                "{} {}, volume {:.0}%",
                if playback.is_paused() {
                    "paused at"
                } else {
                    "playing at"
                },
                clock(playback.position()),
                playback.volume() * 100.0
            );
        }
        // Ended on its own but short: say why instead of moving on quietly.
        if playback.is_finished()
            && let Some(why) = playback.audio().failure()
        {
            eprintln!("{} stopped early: {why}", track.name);
        }
        index = go_to;
    }
    Ok(())
}

/// A control typed while a track plays.
#[derive(Debug, PartialEq)]
enum Control {
    TogglePause,
    Seek(SeekTo),
    /// Volume in percent, 0 to 100.
    Volume(f32),
    Next,
    Back,
    Quit,
}

#[derive(Debug, PartialEq)]
enum SeekTo {
    /// Seconds from the start of the track.
    Start(u64),
    /// Seconds forward (positive) or back (negative) from where it is.
    Offset(i64),
}

impl SeekTo {
    fn resolve(&self, now: Duration) -> Duration {
        match *self {
            Self::Start(secs) => Duration::from_secs(secs),
            Self::Offset(secs) if secs < 0 => {
                now.saturating_sub(Duration::from_secs(secs.unsigned_abs()))
            }
            Self::Offset(secs) => now + Duration::from_secs(secs.unsigned_abs()),
        }
    }
}

impl Control {
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        let control = match (words.next()?, words.next()) {
            ("p", None) => Self::TogglePause,
            ("q", None) => Self::Quit,
            ("n", None) => Self::Next,
            ("b", None) => Self::Back,
            ("s", Some(arg)) if arg.starts_with(['+', '-']) => {
                Self::Seek(SeekTo::Offset(arg.parse().ok()?))
            }
            ("s", Some(arg)) => Self::Seek(SeekTo::Start(arg.parse().ok()?)),
            ("v", Some(arg)) => {
                let percent: f32 = arg.parse().ok()?;
                if !(0.0..=100.0).contains(&percent) {
                    return None;
                }
                Self::Volume(percent)
            }
            _ => return None,
        };
        words.next().is_none().then_some(control)
    }
}

/// A position as minutes and seconds, like 3:07.
fn clock(at: Duration) -> String {
    let secs = at.as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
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
    fn parses_controls() {
        assert_eq!(Control::parse("p"), Some(Control::TogglePause));
        assert_eq!(Control::parse(" q "), Some(Control::Quit));
        assert_eq!(Control::parse("n"), Some(Control::Next));
        assert_eq!(Control::parse("b"), Some(Control::Back));
        assert_eq!(
            Control::parse("s 90"),
            Some(Control::Seek(SeekTo::Start(90)))
        );
        assert_eq!(
            Control::parse("s +10"),
            Some(Control::Seek(SeekTo::Offset(10)))
        );
        assert_eq!(
            Control::parse("s -10"),
            Some(Control::Seek(SeekTo::Offset(-10)))
        );
        assert_eq!(Control::parse("v 50"), Some(Control::Volume(50.0)));
    }

    #[test]
    fn rejects_bad_controls() {
        for line in [
            "", "x", "s", "s abc", "v", "v 150", "v -1", "p now", "s 1 2",
        ] {
            assert_eq!(Control::parse(line), None, "{line:?}");
        }
    }

    #[test]
    fn seeking_back_stops_at_the_start() {
        let now = Duration::from_secs(5);
        assert_eq!(SeekTo::Offset(-10).resolve(now), Duration::ZERO);
        assert_eq!(SeekTo::Offset(10).resolve(now), Duration::from_secs(15));
        assert_eq!(SeekTo::Start(30).resolve(now), Duration::from_secs(30));
    }

    #[test]
    fn clock_shows_minutes_and_seconds() {
        assert_eq!(clock(Duration::from_secs(187)), "3:07");
        assert_eq!(clock(Duration::ZERO), "0:00");
    }
}
