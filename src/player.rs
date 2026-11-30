//! Plays a track by letting yt-dlp fetch its audio and piping the bytes into
//! rodio while they arrive.
//!
//! yt-dlp is the only reliable way to get full YouTube streams today, and its
//! stream URLs are rejected when another HTTP client reuses them, so it has to
//! download the bytes itself. We read its stdout on a thread into a growing
//! buffer; the decoder reads that buffer and waits whenever it gets ahead of
//! the download.

use rodio::Source;
use std::{
    cell::Cell,
    fmt,
    io::{self, Read, Seek, SeekFrom},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

/// The AAC stream in an m4a container. symphonia decodes it; Opus in WebM
/// does not decode yet.
const AUDIO_FORMAT: &str = "140";

/// What went wrong while starting or playing a track.
#[derive(Debug)]
pub enum PlayError {
    /// yt-dlp is not installed or not on PATH.
    YtDlpMissing,
    /// yt-dlp could not be started for another reason.
    Spawn(io::Error),
    /// No audio output device could be opened.
    Output(String),
    /// The downloaded bytes could not be decoded.
    Decode(String),
    /// Playback could not jump to the asked position.
    Seek(String),
    /// The track cannot play, in a plain sentence (see [`describe_failure`]).
    Track(String),
}

impl fmt::Display for PlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::YtDlpMissing => write!(
                f,
                "yt-dlp was not found. Install it (on macOS: brew install yt-dlp) and try again."
            ),
            Self::Spawn(e) => write!(f, "could not start yt-dlp: {e}"),
            Self::Output(e) => write!(f, "could not open the audio output: {e}"),
            Self::Decode(e) => write!(f, "could not decode the track: {e}"),
            Self::Seek(e) => write!(f, "could not seek: {e}"),
            Self::Track(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for PlayError {}

/// Bytes downloaded so far, shared between the download thread and readers.
#[derive(Default)]
struct State {
    data: Vec<u8>,
    done: bool,
    error: Option<String>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    grew: Condvar,
}

/// A download that fills in on a background thread.
#[derive(Clone, Default)]
pub struct Download {
    shared: Arc<Shared>,
}

impl Download {
    /// Copy `source` into the buffer on a new thread until it ends.
    pub fn spawn<R: Read + Send + 'static>(mut source: R) -> Self {
        let download = Self::default();
        let filler = download.clone();
        thread::spawn(move || {
            let mut chunk = vec![0; 64 * 1024];
            loop {
                match source.read(&mut chunk) {
                    Ok(0) => break filler.finish(None),
                    Ok(n) => filler.push(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => break filler.finish(Some(e.to_string())),
                }
            }
        });
        download
    }

    fn push(&self, bytes: &[u8]) {
        let mut state = self.shared.state.lock().unwrap();
        state.data.extend_from_slice(bytes);
        self.shared.grew.notify_all();
    }

    fn finish(&self, error: Option<String>) {
        let mut state = self.shared.state.lock().unwrap();
        state.done = true;
        state.error = error;
        self.shared.grew.notify_all();
    }

    /// A reader over the download that starts at the first byte.
    pub fn reader(&self) -> StreamReader {
        StreamReader {
            download: self.clone(),
            pos: 0,
        }
    }

    fn is_done(&self) -> bool {
        self.shared.state.lock().unwrap().done
    }

    /// Why the download ended early, once it has.
    fn failure(&self) -> Option<String> {
        self.shared.state.lock().unwrap().error.clone()
    }

    /// Wait for the download to end and return its length in bytes.
    fn wait_until_done(&self) -> Result<u64, String> {
        let shared = &self.shared;
        let state = shared
            .grew
            .wait_while(shared.state.lock().unwrap(), |s| !s.done)
            .unwrap();
        match &state.error {
            Some(e) => Err(e.clone()),
            None => Ok(state.data.len() as u64),
        }
    }
}

/// Reads a [`Download`], waiting for bytes that have not arrived yet.
pub struct StreamReader {
    download: Download,
    pos: u64,
}

impl Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let shared = &self.download.shared;
        let state = shared
            .grew
            .wait_while(shared.state.lock().unwrap(), |s| {
                !s.done && self.pos >= s.data.len() as u64
            })
            .unwrap();
        if self.pos >= state.data.len() as u64 {
            return match &state.error {
                Some(e) => Err(io::Error::other(e.clone())),
                None => Ok(0),
            };
        }
        let start = self.pos as usize;
        let n = buf.len().min(state.data.len() - start);
        buf[..n].copy_from_slice(&state.data[start..start + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for StreamReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            // The decoder is non-seekable, so it never asks for the end.
            SeekFrom::End(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the end of a download in progress is unknown",
                ));
            }
        };
        self.pos = target
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.pos)
    }
}

/// Ask YouTube only as the visionOS app. Its audio starts in about 1.5 s,
/// against about 7 s for yt-dlp's default clients, which need Deno to solve
/// a challenge and are told to wait 4 s before downloading (November 2026).
/// Some videos, such as livestreams, have no AAC stream for it; [`fetch`]
/// then falls back to the defaults.
const FAST_CLIENT: &str = "youtube:player_client=visionos";

/// Start yt-dlp for a YouTube Music track and return its audio as it arrives.
pub fn fetch(video_id: &str) -> Result<Audio, PlayError> {
    let url = format!("https://music.youtube.com/watch?v={video_id}");
    let running = Arc::new(Mutex::new(Running::default()));
    // If the fast try fails before any audio, the fallback's error is the
    // one reported.
    let fast = YtDlp::start(
        yt_dlp_command(&url, &["--extractor-args", FAST_CLIENT]),
        &running,
    )?;
    let fallback_running = running.clone();
    let fallback = move || {
        YtDlp::start(yt_dlp_command(&url, &[]), &fallback_running)
            .map_err(|e| io::Error::other(e.to_string()))
    };
    Ok(Audio {
        download: Download::spawn(OrElse::new(fast, fallback)),
        running,
    })
}

/// A track's audio, downloading or downloaded. Dropping it stops yt-dlp, so
/// a skipped track stops using the network.
pub struct Audio {
    download: Download,
    running: Arc<Mutex<Running>>,
}

impl Audio {
    /// Whether yt-dlp has finished, with or without an error.
    pub fn is_done(&self) -> bool {
        self.download.is_done()
    }

    /// Why the download stopped before the end of the track, in a plain
    /// sentence, once it has.
    pub fn failure(&self) -> Option<String> {
        self.download.failure()
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        let mut running = self.running.lock().unwrap();
        running.cancelled = true;
        if let Some(child) = &mut running.child {
            // The download thread sees the pipe close and reaps it.
            let _ = child.kill();
        }
    }
}

/// The yt-dlp process a track's download is reading, if any.
#[derive(Default)]
struct Running {
    child: Option<Child>,
    /// Set when the track is dropped, so no fallback starts after it.
    cancelled: bool,
}

/// yt-dlp asked for a track's audio on its stdout.
fn yt_dlp_command(url: &str, extra: &[&str]) -> Command {
    let mut command = Command::new("yt-dlp");
    // Ignore the user's yt-dlp config: options like --simulate or --print
    // would break the audio-on-stdout contract.
    command
        .args([
            "--ignore-config",
            "--quiet",
            "--no-warnings",
            "--no-playlist",
        ])
        .args(extra)
        .args(["--format", AUDIO_FORMAT, "--output", "-", url]);
    command
}

/// A running yt-dlp writing a track's audio to its stdout. Reading it to the
/// end checks how yt-dlp exited, so a failed download is an error instead of
/// a track that quietly ends early.
struct YtDlp {
    stdout: ChildStdout,
    /// Collects what yt-dlp printed to stderr, to explain a failure.
    stderr: Option<thread::JoinHandle<String>>,
    running: Arc<Mutex<Running>>,
}

impl YtDlp {
    fn start(mut command: Command, running: &Arc<Mutex<Running>>) -> Result<Self, PlayError> {
        // Hold the lock while starting, so a drop either comes before (and
        // nothing starts) or after (and finds the child to kill).
        let mut slot = running.lock().unwrap();
        if slot.cancelled {
            return Err(PlayError::Spawn(io::Error::other("the track was dropped")));
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => PlayError::YtDlpMissing,
                _ => PlayError::Spawn(e),
            })?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let stderr = thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        slot.child = Some(child);
        Ok(Self {
            stdout,
            stderr: Some(stderr),
            running: running.clone(),
        })
    }

    /// Reap yt-dlp after its stdout ended, and turn a failed exit into an
    /// error that says why.
    fn check_exit(&mut self) -> io::Result<()> {
        let child = self.running.lock().unwrap().child.take();
        let Some(mut child) = child else {
            // Already checked.
            return Ok(());
        };
        let status = child.wait()?;
        let stderr = self
            .stderr
            .take()
            .and_then(|stderr| stderr.join().ok())
            .unwrap_or_default();
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(describe_failure(&stderr)))
        }
    }
}

impl Read for YtDlp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stdout.read(buf)?;
        if n == 0 && !buf.is_empty() {
            self.check_exit()?;
        }
        Ok(n)
    }
}

impl Drop for YtDlp {
    fn drop(&mut self) {
        let child = self.running.lock().unwrap().child.take();
        if let Some(mut child) = child {
            // Stopped before its output ended: stop it, and reap it so it
            // does not linger as a zombie.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Turn yt-dlp's error output into a plain sentence for the listener.
fn describe_failure(stderr: &str) -> String {
    let lines = || stderr.lines().rev().map(str::trim);
    let error = lines()
        .find(|line| line.starts_with("ERROR:"))
        .or_else(|| lines().find(|line| !line.is_empty()))
        .unwrap_or("");
    let says = |words: &[&str]| words.iter().any(|w| error.contains(w));
    let plain = if says(&["confirm your age", "age-restricted"]) {
        "This song is age-restricted and needs a signed-in account."
    } else if says(&["not a bot"]) {
        "YouTube asked to confirm this is not a bot. Try again in a while."
    } else if says(&["Private video"]) {
        "This song is private."
    } else if says(&["Requested format is not available", "live event"]) {
        // Before "unavailable": this one also says "is not available".
        "This has no playable audio stream (it may be a livestream)."
    } else if says(&["unavailable", "has been removed", "is not available"]) {
        "This song is unavailable."
    } else if says(&["HTTP Error 403"]) {
        "YouTube refused the audio stream. Updating yt-dlp usually fixes this."
    } else if says(&[
        "Unable to connect",
        "Failed to resolve",
        "Failed to establish a new connection",
        "Network is unreachable",
        "Connection reset",
        "Connection refused",
        "timed out",
        "Read timed out",
        "IncompleteRead",
        "Temporary failure in name resolution",
    ]) {
        "Could not reach YouTube. Check your internet connection."
    } else if error.is_empty() {
        "yt-dlp stopped without saying why."
    } else {
        // Unknown: keep yt-dlp's own words, without its "[youtube] id:" tag.
        let detail = error.trim_start_matches("ERROR:").trim();
        let detail = match detail.strip_prefix('[') {
            Some(rest) => rest.split_once(": ").map_or(detail, |(_, message)| message),
            None => detail,
        };
        return format!("yt-dlp failed: {detail}");
    };
    plain.to_string()
}

/// Reads `current`; if it ends or fails without a single byte, reads what
/// `retry` opens instead.
struct OrElse<R, F> {
    /// None while `retry` opens its replacement, and after that fails.
    current: Option<R>,
    retry: Option<F>,
    got_bytes: bool,
}

impl<R, F> OrElse<R, F> {
    fn new(current: R, retry: F) -> Self {
        Self {
            current: Some(current),
            retry: Some(retry),
            got_bytes: false,
        }
    }
}

impl<R: Read, F: FnOnce() -> io::Result<R>> Read for OrElse<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let read = match &mut self.current {
                Some(current) => current.read(buf),
                None => Ok(0),
            };
            match read {
                Ok(n) if n > 0 || self.got_bytes => {
                    self.got_bytes |= n > 0;
                    return Ok(n);
                }
                Err(e)
                    if self.got_bytes
                        || self.retry.is_none()
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    return Err(e);
                }
                // Ended or failed before a single byte: try the retry.
                Ok(_) | Err(_) => {}
            }
            match self.retry.take() {
                Some(open) => {
                    // Drop the spent source first: a yt-dlp reader reaps the
                    // child in the shared slot, which must still be its own.
                    self.current = None;
                    self.current = Some(open()?);
                }
                None => return Ok(0),
            }
        }
    }
}

/// A track playing on the default output device, with its controls.
pub struct Playback {
    audio: Audio,
    out: rodio::Player,
    /// Where the current decoder started in the track.
    seeked_to: Cell<Duration>,
    // Dropping the device sink stops the sound, so it lives as long as the
    // playback.
    _sink: rodio::MixerDeviceSink,
}

impl Playback {
    /// Start playing a track's audio, fetched with [`fetch`], at `volume`
    /// (0.0 to 1.0).
    pub fn start(audio: Audio, volume: f32) -> Result<Self, PlayError> {
        let mut sink = rodio::DeviceSinkBuilder::open_default_sink()
            .map_err(|e| PlayError::Output(e.to_string()))?;
        // Stopping is expected; do not print rodio's warning about it.
        sink.log_on_drop(false);
        let out = rodio::Player::connect_new(sink.mixer());
        // Not seekable: the m4a header comes first, so the decoder can start
        // on the first bytes. A seekable one reads to the end of the file
        // before it plays anything.
        let decoder = rodio::Decoder::builder()
            .with_data(audio.download.reader())
            .with_hint("m4a")
            .with_mime_type("audio/mp4")
            .with_seekable(false)
            .build()
            // A failed download is why there is nothing to decode; say so.
            .map_err(|e| match audio.failure() {
                Some(why) => PlayError::Track(why),
                None => PlayError::Decode(e.to_string()),
            })?;
        // Before the decoder, so the first sound is already at this volume.
        out.set_volume(volume.clamp(0.0, 1.0));
        out.append(decoder);
        Ok(Self {
            audio,
            out,
            seeked_to: Cell::new(Duration::ZERO),
            _sink: sink,
        })
    }

    /// The track's audio, to check on its download.
    pub fn audio(&self) -> &Audio {
        &self.audio
    }

    pub fn pause(&self) {
        self.out.pause();
    }

    pub fn resume(&self) {
        self.out.play();
    }

    pub fn is_paused(&self) -> bool {
        self.out.is_paused()
    }

    /// Set the volume, from 0.0 (silent) to 1.0 (full).
    pub fn set_volume(&self, volume: f32) {
        self.out.set_volume(volume.clamp(0.0, 1.0));
    }

    pub fn volume(&self) -> f32 {
        self.out.volume()
    }

    /// How far into the track playback is.
    pub fn position(&self) -> Duration {
        // rodio counts from where the current decoder started.
        self.seeked_to.get() + self.out.get_pos()
    }

    /// Jump to `to` from the start of the track, keeping paused or playing.
    ///
    /// The decoder that starts playback cannot seek backwards, so this swaps
    /// in a seekable one over the same bytes. That one reads the whole file
    /// when it opens, so this waits for the download to finish: about 2 s
    /// after the track starts, at most.
    pub fn seek(&self, to: Duration) -> Result<(), PlayError> {
        let len = self
            .audio
            .download
            .wait_until_done()
            .map_err(PlayError::Seek)?;
        let mut decoder = rodio::Decoder::builder()
            .with_data(self.audio.download.reader())
            .with_hint("m4a")
            .with_mime_type("audio/mp4")
            .with_byte_len(len)
            .build()
            .map_err(|e| PlayError::Decode(e.to_string()))?;
        // Past the end means the end, not a position that never arrives.
        let to = decoder.total_duration().map_or(to, |total| to.min(total));
        // Seek the new decoder before touching the playing one, so a failed
        // seek leaves the track playing where it was.
        decoder
            .try_seek(to)
            .map_err(|e| PlayError::Seek(e.to_string()))?;
        let paused = self.out.is_paused();
        // clear() also pauses, and resets rodio's position to zero. Seek only
        // once: a second seek can skip a sample and swap left and right.
        self.out.clear();
        self.out.append(decoder);
        self.seeked_to.set(to);
        if !paused {
            self.out.play();
        }
        Ok(())
    }

    /// Whether the track has played to the end.
    pub fn is_finished(&self) -> bool {
        self.out.empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A source that yields whatever chunks the test sends, then ends.
    struct ChannelSource {
        chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
        pending: Vec<u8>,
    }

    impl Read for ChannelSource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pending.is_empty() {
                match self.chunks.recv() {
                    Ok(chunk) => self.pending = chunk?,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.pending.len());
            buf[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            Ok(n)
        }
    }

    fn channel_download() -> (mpsc::Sender<io::Result<Vec<u8>>>, Download) {
        let (tx, rx) = mpsc::channel();
        let source = ChannelSource {
            chunks: rx,
            pending: Vec::new(),
        };
        (tx, Download::spawn(source))
    }

    #[test]
    fn reads_everything_in_order() {
        let download = Download::spawn(io::Cursor::new(b"hello world".to_vec()));
        let mut out = String::new();
        download.reader().read_to_string(&mut out).unwrap();
        assert_eq!(out, "hello world");
    }

    #[test]
    fn read_waits_for_bytes_that_have_not_arrived() {
        let (tx, download) = channel_download();
        let mut reader = download.reader();
        let waiting = thread::spawn(move || {
            let mut buf = [0; 3];
            reader.read_exact(&mut buf).unwrap();
            buf
        });
        thread::sleep(Duration::from_millis(50));
        assert!(!waiting.is_finished(), "read returned before data arrived");
        tx.send(Ok(b"abc".to_vec())).unwrap();
        assert_eq!(&waiting.join().unwrap(), b"abc");
    }

    #[test]
    fn seek_from_start_and_current() {
        let download = Download::spawn(io::Cursor::new(b"0123456789".to_vec()));
        let mut reader = download.reader();
        reader.seek(SeekFrom::Start(4)).unwrap();
        let mut buf = [0; 2];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"45");
        reader.seek(SeekFrom::Current(-4)).unwrap();
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"23");
        assert!(reader.seek(SeekFrom::Current(-10)).is_err());
    }

    #[test]
    fn download_error_surfaces_after_the_bytes_before_it() {
        let (tx, download) = channel_download();
        tx.send(Ok(b"ok".to_vec())).unwrap();
        tx.send(Err(io::Error::other("connection reset"))).unwrap();
        let mut reader = download.reader();
        let mut buf = [0; 2];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ok");
        let err = reader.read(&mut buf).unwrap_err();
        assert!(err.to_string().contains("connection reset"));
    }

    #[test]
    fn or_else_falls_back_when_the_first_source_is_empty() {
        let source = OrElse::new(io::Cursor::new(Vec::new()), || {
            Ok(io::Cursor::new(b"fallback".to_vec()))
        });
        let mut out = String::new();
        Download::spawn(source)
            .reader()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "fallback");
    }

    #[test]
    fn or_else_keeps_the_first_source_when_it_has_bytes() {
        let source = OrElse::new(io::Cursor::new(b"fast".to_vec()), || -> io::Result<_> {
            panic!("fell back although the first source had bytes")
        });
        let mut out = String::new();
        Download::spawn(source)
            .reader()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "fast");
    }

    // This and the tests below that start `sh` stand in for yt-dlp with Unix
    // tools; the process handling they cover is the same on Windows.
    #[cfg(unix)]
    #[test]
    fn dropping_audio_kills_its_yt_dlp() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let running = Arc::new(Mutex::new(Running {
            child: Some(child),
            cancelled: false,
        }));
        drop(Audio {
            download: Download::default(),
            running: running.clone(),
        });
        let mut running = running.lock().unwrap();
        assert!(running.cancelled);
        let status = running.child.as_mut().unwrap().wait().unwrap();
        assert!(
            !status.success(),
            "sleep ran to the end instead of being killed"
        );
    }

    #[test]
    fn no_fallback_starts_after_the_audio_is_dropped() {
        let running = Arc::new(Mutex::new(Running::default()));
        drop(Audio {
            download: Download::default(),
            running: running.clone(),
        });
        let spawned = YtDlp::start(yt_dlp_command("unused", &[]), &running);
        assert!(spawned.is_err());
        assert!(running.lock().unwrap().child.is_none());
    }

    #[test]
    fn or_else_drops_the_spent_source_before_opening_the_retry() {
        use std::{cell::RefCell, rc::Rc};

        struct Logged(&'static str, Rc<RefCell<Vec<String>>>, io::Cursor<Vec<u8>>);
        impl Read for Logged {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.2.read(buf)
            }
        }
        impl Drop for Logged {
            fn drop(&mut self) {
                self.1.borrow_mut().push(format!("drop {}", self.0));
            }
        }

        let log = Rc::new(RefCell::new(Vec::new()));
        let retry_log = log.clone();
        let mut source = OrElse::new(
            Logged("fast", log.clone(), io::Cursor::new(Vec::new())),
            || {
                retry_log.borrow_mut().push("open fallback".into());
                Ok(Logged(
                    "fallback",
                    retry_log.clone(),
                    io::Cursor::new(b"ok".to_vec()),
                ))
            },
        );
        let mut out = String::new();
        source.read_to_string(&mut out).unwrap();
        assert_eq!(out, "ok");
        assert_eq!(*log.borrow(), ["drop fast", "open fallback"]);
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(unix)]
    #[test]
    fn yt_dlp_failing_after_some_audio_is_an_error_that_says_why() {
        let running = Arc::new(Mutex::new(Running::default()));
        let script = "printf abc; echo 'ERROR: [youtube] x: This video is unavailable' >&2; exit 1";
        let mut yt_dlp = YtDlp::start(sh(script), &running).unwrap();
        let mut out = Vec::new();
        let err = yt_dlp.read_to_end(&mut out).unwrap_err();
        assert_eq!(out, b"abc");
        assert_eq!(err.to_string(), "This song is unavailable.");
        assert!(
            running.lock().unwrap().child.is_none(),
            "yt-dlp was not reaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn yt_dlp_exiting_cleanly_just_ends() {
        let running = Arc::new(Mutex::new(Running::default()));
        let mut yt_dlp = YtDlp::start(sh("printf abc"), &running).unwrap();
        let mut out = Vec::new();
        yt_dlp.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"abc");
    }

    fn source(chunks: Vec<io::Result<Vec<u8>>>) -> ChannelSource {
        let (tx, rx) = mpsc::channel();
        for chunk in chunks {
            tx.send(chunk).unwrap();
        }
        ChannelSource {
            chunks: rx,
            pending: Vec::new(),
        }
    }

    #[test]
    fn or_else_falls_back_when_the_first_source_fails_before_any_bytes() {
        let failing = source(vec![Err(io::Error::other("fast try failed"))]);
        let or_else = OrElse::new(failing, || Ok(source(vec![Ok(b"fallback".to_vec())])));
        let mut out = String::new();
        Download::spawn(or_else)
            .reader()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "fallback");
    }

    #[test]
    fn or_else_reports_a_failure_after_some_bytes_without_falling_back() {
        let first = source(vec![
            Ok(b"part".to_vec()),
            Err(io::Error::other("connection reset")),
        ]);
        let or_else = OrElse::new(first, || -> io::Result<ChannelSource> {
            panic!("fell back after audio had arrived")
        });
        let download = Download::spawn(or_else);
        let mut out = Vec::new();
        let err = download.reader().read_to_end(&mut out).unwrap_err();
        assert_eq!(out, b"part");
        assert!(err.to_string().contains("connection reset"));
        assert_eq!(download.failure().as_deref(), Some("connection reset"));
    }

    #[test]
    fn describes_yt_dlp_failures_plainly() {
        let cases = [
            (
                "ERROR: [youtube] aaaaaaaaaaa: This video is unavailable",
                "This song is unavailable.",
            ),
            (
                "ERROR: [youtube] x: Private video. Sign in if you've been granted access",
                "This song is private.",
            ),
            (
                "ERROR: [youtube] x: Sign in to confirm your age. This video may be inappropriate",
                "This song is age-restricted and needs a signed-in account.",
            ),
            (
                "ERROR: [youtube] x: Sign in to confirm you\u{2019}re not a bot.",
                "YouTube asked to confirm this is not a bot. Try again in a while.",
            ),
            (
                "ERROR: [youtube] x: Requested format is not available. Use --list-formats",
                "This has no playable audio stream (it may be a livestream).",
            ),
            (
                "ERROR: unable to download video data: HTTP Error 403: Forbidden",
                "YouTube refused the audio stream. Updating yt-dlp usually fixes this.",
            ),
            (
                "ERROR: [youtube] x: Unable to download API page: ('Unable to connect to proxy', \
                 NewConnectionError(\"Failed to establish a new connection: [Errno 61] \
                 Connection refused\"))",
                "Could not reach YouTube. Check your internet connection.",
            ),
            ("", "yt-dlp stopped without saying why."),
            (
                "ERROR: [youtube] x: Something new went wrong",
                "yt-dlp failed: Something new went wrong",
            ),
        ];
        for (stderr, plain) in cases {
            assert_eq!(describe_failure(stderr), plain, "{stderr:?}");
        }
        // The last ERROR line wins over earlier noise.
        assert_eq!(
            describe_failure("WARNING: something\nERROR: [youtube] x: This video is unavailable\n"),
            "This song is unavailable."
        );
    }
}
