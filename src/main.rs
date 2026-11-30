//! Prototype: search YouTube Music and play the top result.
//!
//! Usage: cargo run --release -- "artist song"

mod player;

use std::{
    error::Error,
    io::{self, BufRead},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use rustypipe::client::RustyPipe;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let query = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    if query.is_empty() {
        eprintln!("usage: yumu <search terms>");
        std::process::exit(2);
    }

    // Search only, so rustypipe never needs its PO token helper.
    let rp = RustyPipe::builder()
        .storage_dir("cache")
        .no_botguard()
        .build()?;

    let t = Instant::now();
    let results = rp.query().music_search_tracks(&query).await?;
    println!("search: {} ms", t.elapsed().as_millis());
    for (i, track) in results.items.items.iter().take(5).enumerate() {
        let artists: Vec<_> = track.artists.iter().map(|a| a.name.as_str()).collect();
        println!("  {}. {} - {}", i + 1, artists.join(", "), track.name);
    }
    let track = results.items.items.first().ok_or("no results")?;

    println!("playing: {}", track.name);
    let id = track.id.clone();
    // Playback blocks until the track ends; keep it off the async runtime.
    tokio::task::spawn_blocking(move || play(&id)).await??;
    Ok(())
}

/// Play a track to the end, taking controls typed on stdin.
fn play(video_id: &str) -> Result<(), player::PlayError> {
    let started = Instant::now();
    let playback = player::Playback::start(video_id)?;
    println!(
        "first sound after {} ms ({} KB downloaded)",
        started.elapsed().as_millis(),
        playback.downloaded() / 1024
    );
    println!("controls: p pause/resume, s 90 | s +10 | s -10 seek, v 50 volume, q quit");

    // Read lines on their own thread so the loop below can also notice the
    // end of the track.
    let (lines_tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });

    while !playback.is_finished() {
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
            Some(Control::Volume(percent)) => playback.set_volume(percent / 100.0),
            Some(Control::Quit) => break,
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
    Ok(())
}

/// A control typed while a track plays.
#[derive(Debug, PartialEq)]
enum Control {
    TogglePause,
    Seek(SeekTo),
    /// Volume in percent, 0 to 100.
    Volume(f32),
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
    fn parses_controls() {
        assert_eq!(Control::parse("p"), Some(Control::TogglePause));
        assert_eq!(Control::parse(" q "), Some(Control::Quit));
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
