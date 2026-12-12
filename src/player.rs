//! Plays a track by letting yt-dlp fetch its audio and piping the bytes into
//! rodio while they arrive.
//!
//! yt-dlp is the only reliable way to get full YouTube streams today, and its
//! stream URLs are rejected when another HTTP client reuses them, so it has to
//! download the bytes itself. We read its stdout on a thread into a growing
//! buffer; the decoder reads that buffer and waits whenever it gets ahead of
//! the download.

use eframe::egui;
use rodio::Source;
use std::{
    cell::{Cell, RefCell},
    fmt,
    io::{self, Read, Seek, SeekFrom},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, TryLockError,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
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
            cancelled: None,
        }
    }

    /// A reader that stops waiting and returns clean EOF (`Ok(0)`) once
    /// `cancelled` is set. Symphonia retries `ErrorKind::Interrupted` forever,
    /// so returning EOF lets a skipped decode worker exit promptly.
    fn cancellable_reader(&self, cancelled: Arc<AtomicBool>) -> StreamReader {
        StreamReader {
            download: self.clone(),
            pos: 0,
            cancelled: Some(cancelled),
        }
    }

    fn wake_readers(&self) {
        if let Ok(_guard) = self.shared.state.try_lock() {
            self.shared.grew.notify_all();
        }
    }

    /// Wake waiting readers from a non-audio thread so lock contention cannot
    /// drop the notification.
    fn wake_readers_blocking(&self) {
        let _guard = self.shared.state.lock().unwrap();
        self.shared.grew.notify_all();
    }

    /// Touch the mutex and condvar on a non-audio thread so platforms with
    /// lazy pthread initialization (macOS) never allocate in the audio callback
    /// or `Drop`.
    fn prime_sync(&self) {
        let _guard = self.shared.state.lock().unwrap();
        self.shared.grew.notify_all();
    }

    fn is_done(&self) -> bool {
        self.shared.state.lock().unwrap().done
    }

    /// If the download has finished, return its byte length or failure reason
    /// without blocking.
    fn done_len(&self) -> Option<Result<u64, String>> {
        let state = self.shared.state.lock().unwrap();
        if !state.done {
            return None;
        }
        Some(match &state.error {
            Some(e) => Err(e.clone()),
            None => Ok(state.data.len() as u64),
        })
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

    /// Wait for the download to finish unless `cancel` becomes `true`.
    fn wait_until_done_cancellable(&self, cancel: &AtomicBool) -> Result<Option<u64>, String> {
        let shared = &self.shared;
        let mut state = shared.state.lock().unwrap();
        while !state.done && !cancel.load(Ordering::Acquire) {
            // Bounded wait matches `StreamReader::read` so cancellation still
            // unblocks promptly even if a non-blocking wakeup misses the lock.
            let (next, _) = shared
                .grew
                .wait_timeout(state, Duration::from_millis(20))
                .unwrap();
            state = next;
        }
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        match &state.error {
            Some(e) => Err(e.clone()),
            None => Ok(Some(state.data.len() as u64)),
        }
    }
}

/// Reads a [`Download`], waiting for bytes that have not arrived yet.
pub struct StreamReader {
    download: Download,
    pos: u64,
    cancelled: Option<Arc<AtomicBool>>,
}

impl StreamReader {
    fn is_cancelled(&self) -> bool {
        self.cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

impl Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let shared = &self.download.shared;
        let mut state = shared.state.lock().unwrap();
        while !state.done && self.pos >= state.data.len() as u64 {
            if self.is_cancelled() {
                return Ok(0);
            }
            if self.cancelled.is_some() {
                // Short timeout guarantees cancellation wakes promptly even if
                // `wake_readers` hit lock contention on the audio thread.
                let (next, _) = shared
                    .grew
                    .wait_timeout(state, Duration::from_millis(20))
                    .unwrap();
                state = next;
            } else {
                state = shared.grew.wait(state).unwrap();
            }
        }
        if self.is_cancelled() {
            return Ok(0);
        }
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
/// a challenge and are told to wait 4 s before downloading (November 2026;
/// about 18 s with Yumu's own Deno on macOS in December 2026).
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
        // The default clients solve a challenge in Deno: Yumu's own copy
        // when it is installed, or one yt-dlp finds on PATH.
        let deno = crate::tools::deno_program().map(|deno| format!("deno:{}", deno.display()));
        let extra: Vec<&str> = match &deno {
            Some(runtime) => vec!["--js-runtimes", runtime],
            None => vec![],
        };
        YtDlp::start(yt_dlp_command(&url, &extra), &fallback_running)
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
    // Yumu's own copy when it is installed, the system's otherwise.
    let mut command = Command::new(crate::tools::yt_dlp_program());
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

/// What a song YouTube refused to stream says. The app looks for a newer
/// yt-dlp when it sees it.
pub const REFUSED: &str = "YouTube refused the audio stream. Updating yt-dlp usually fixes this.";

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
        REFUSED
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

/// Frames decoded per worker batch and pulled per audio-thread refill.
const PCM_CHUNK_FRAMES: usize = 256;
/// Maximum ring capacity in samples (bounds memory even for unusual rates).
const MAX_PCM_BUFFER_SAMPLES: usize = 192_000 * 8;

/// Bounded, frame-aligned PCM ring buffer shared between the decode worker and
/// the audio callback thread.
struct PcmRing {
    buf: Vec<f32>,
    head: usize,
    len: usize,
    /// Whole frames returned when a paused consumer drops so resume continues
    /// at the exact next frame without losing buffered audio.
    pushback: Vec<f32>,
    done: bool,
}

impl PcmRing {
    fn new(capacity_samples: usize) -> Self {
        Self {
            buf: vec![0.0; capacity_samples],
            head: 0,
            len: 0,
            pushback: Vec::new(),
            done: false,
        }
    }

    fn cap(&self) -> usize {
        self.buf.len()
    }

    fn free(&self) -> usize {
        self.cap() - self.len
    }

    /// Push as many whole frames from `src` as fit, returning samples written.
    fn push_frames(&mut self, src: &[f32], channels: usize) -> usize {
        let avail = self.free();
        let max_samples = src.len().min(avail);
        let n = max_samples - (max_samples % channels);
        if n == 0 {
            return 0;
        }
        let tail = (self.head + self.len) % self.cap();
        let first = n.min(self.cap() - tail);
        self.buf[tail..tail + first].copy_from_slice(&src[..first]);
        if first < n {
            self.buf[..n - first].copy_from_slice(&src[first..n]);
        }
        self.len += n;
        n
    }

    /// Pop up to `dst.len()` whole frames into `dst`, returning samples read.
    fn pop_frames(&mut self, dst: &mut [f32], channels: usize) -> usize {
        let mut written = 0;
        if !self.pushback.is_empty() {
            let max_pb = self.pushback.len().min(dst.len());
            let n = max_pb - (max_pb % channels);
            if n > 0 {
                dst[..n].copy_from_slice(&self.pushback[..n]);
                self.pushback.drain(..n);
                written = n;
            }
        }
        let remaining = dst.len() - written;
        let max_samples = self.len.min(remaining);
        let n = max_samples - (max_samples % channels);
        if n == 0 {
            return written;
        }
        let first = n.min(self.cap() - self.head);
        dst[written..written + first].copy_from_slice(&self.buf[self.head..self.head + first]);
        if first < n {
            dst[written + first..written + n].copy_from_slice(&self.buf[..n - first]);
        }
        self.head = (self.head + n) % self.cap();
        self.len -= n;
        written + n
    }
}

struct PcmShared {
    ring: Mutex<PcmRing>,
    space: Condvar,
    stop: AtomicBool,
}

/// Stop a decode worker deterministically from a non-audio thread, waking it
/// even if it is blocked waiting for ring buffer space or download bytes.
fn stop_pcm_worker(shared: &PcmShared, cancel_reader: Option<&(Arc<AtomicBool>, Download)>) {
    shared.stop.store(true, Ordering::Release);
    {
        let _guard = shared.ring.lock().unwrap();
        shared.space.notify_all();
    }
    if let Some((flag, download)) = cancel_reader {
        flag.store(true, Ordering::Release);
        download.wake_readers_blocking();
    }
}

struct FinishOnDrop(Arc<PcmShared>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        if let Ok(mut ring) = self.0.ring.lock() {
            ring.done = true;
        }
    }
}

/// Counts real decoded samples played (excluding underrun silence) so playback
/// position pauses honestly during a download stall.
#[derive(Clone)]
struct PlayedCounter {
    samples: Arc<AtomicU64>,
    sample_rate: u32,
    channels: u16,
}

impl PlayedCounter {
    fn elapsed(&self) -> Duration {
        let samples_per_sec = u64::from(self.sample_rate) * u64::from(self.channels);
        if samples_per_sec == 0 {
            return Duration::ZERO;
        }
        let played = self.samples.load(Ordering::Relaxed);
        let secs = played / samples_per_sec;
        let rem = played % samples_per_sec;
        let nanos = u128::from(rem) * 1_000_000_000 / u128::from(samples_per_sec);
        Duration::new(secs, nanos as u32)
    }
}

/// Owns a background decode worker and its bounded PCM ring buffer. Keeping
/// this alive across pause/resume lets pause drop the audio device sink (0%
/// CPU once the 1 s buffer fills) while resume continues immediately from the
/// buffered PCM without waiting for the download to finish.
struct PcmStream {
    channels: rodio::ChannelCount,
    sample_rate: rodio::SampleRate,
    total_duration: Option<Duration>,
    shared: Arc<PcmShared>,
    played: PlayedCounter,
    seeked_to: Duration,
    cancel_reader: Option<(Arc<AtomicBool>, Download)>,
}

impl PcmStream {
    fn spawn<S>(
        source: S,
        capacity_frames: usize,
        seeked_to: Duration,
        cancel_reader: Option<(Arc<AtomicBool>, Download)>,
    ) -> Result<Self, PlayError>
    where
        S: Source + Send + 'static,
    {
        let channels = source.channels();
        let sample_rate = source.sample_rate();
        let total_duration = source.total_duration();
        let ch = usize::from(channels.get());
        let cap_samples = capacity_frames
            .max(1)
            .saturating_mul(ch)
            .min(MAX_PCM_BUFFER_SAMPLES - (MAX_PCM_BUFFER_SAMPLES % ch));
        let cap_frames = (cap_samples / ch).max(1);
        let shared = Arc::new(PcmShared {
            ring: Mutex::new(PcmRing::new(cap_frames * ch)),
            space: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        // Prime mutex and condvar before returning so platforms with lazy
        // pthread allocation (macOS) never allocate in the audio callback or
        // `Drop`.
        {
            let _guard = shared.ring.lock().unwrap();
            shared.space.notify_one();
        }
        if let Some((_, download)) = &cancel_reader {
            download.prime_sync();
        }
        let worker_shared = shared.clone();
        let batch_frames = cap_frames.min(PCM_CHUNK_FRAMES);
        thread::Builder::new()
            .name("yumu-decode".into())
            .spawn(move || decode_worker(source, ch, batch_frames, worker_shared))
            .map_err(|e| PlayError::Decode(format!("could not start decoder thread: {e}")))?;

        let played = PlayedCounter {
            samples: Arc::new(AtomicU64::new(0)),
            sample_rate: sample_rate.get(),
            channels: channels.get(),
        };
        Ok(Self {
            channels,
            sample_rate,
            total_duration,
            shared,
            played,
            seeked_to,
            cancel_reader,
        })
    }

    fn position(&self) -> Duration {
        self.seeked_to + self.played.elapsed()
    }

    /// Create an audio-callback consumer reading from this stream's ring.
    fn consumer(&self) -> BufferedSource {
        let ch = usize::from(self.channels.get());
        BufferedSource {
            channels: self.channels,
            sample_rate: self.sample_rate,
            total_duration: self.total_duration,
            shared: self.shared.clone(),
            played_samples: self.played.samples.clone(),
            local: vec![0.0; PCM_CHUNK_FRAMES * ch],
            local_pos: 0,
            local_len: 0,
            silence_remaining: 0,
        }
    }
}

impl Drop for PcmStream {
    fn drop(&mut self) {
        stop_pcm_worker(&self.shared, self.cancel_reader.as_ref());
    }
}

/// Reads decoded PCM from a [`PcmStream`] on the audio output callback thread
/// without ever blocking on decoding or network reads, playing frame-aligned
/// silence during stalls instead.
struct BufferedSource {
    channels: rodio::ChannelCount,
    sample_rate: rodio::SampleRate,
    total_duration: Option<Duration>,
    shared: Arc<PcmShared>,
    played_samples: Arc<AtomicU64>,
    local: Vec<f32>,
    local_pos: usize,
    local_len: usize,
    /// Remaining zero samples of an in-progress underrun silence frame, so
    /// stereo left/right alignment never slips across a stall.
    silence_remaining: usize,
}

fn decode_worker<S>(mut source: S, channels: usize, batch_frames: usize, shared: Arc<PcmShared>)
where
    S: Source + Send + 'static,
{
    let _finish = FinishOnDrop(shared.clone());
    let batch_target = batch_frames.max(1) * channels;
    let mut staging = Vec::with_capacity(batch_target);

    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        staging.clear();
        for _ in 0..batch_target {
            match source.next() {
                Some(sample) => staging.push(sample),
                None => break,
            }
        }
        // Keep the ring strictly frame-aligned even if an interrupted stream
        // ends mid-frame.
        let complete = staging.len() - (staging.len() % channels);
        let mut offset = 0;
        while offset < complete {
            let mut ring = shared.ring.lock().unwrap();
            while !shared.stop.load(Ordering::Acquire) && ring.free() < channels {
                ring = shared.space.wait(ring).unwrap();
            }
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
            let pushed = ring.push_frames(&staging[offset..complete], channels);
            offset += pushed;
        }
        if staging.len() < batch_target {
            return;
        }
    }
}

impl Iterator for BufferedSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.local_pos < self.local_len {
            let sample = self.local[self.local_pos];
            self.local_pos += 1;
            self.played_samples.fetch_add(1, Ordering::Relaxed);
            return Some(sample);
        }
        if self.silence_remaining > 0 {
            self.silence_remaining -= 1;
            return Some(0.0);
        }
        let channels = usize::from(self.channels.get());
        match self.shared.ring.try_lock() {
            Ok(mut ring) => {
                let n = ring.pop_frames(&mut self.local, channels);
                if n > 0 {
                    let wake = ring.free() >= channels;
                    drop(ring);
                    if wake {
                        self.shared.space.notify_one();
                    }
                    self.local_pos = 1;
                    self.local_len = n;
                    self.played_samples.fetch_add(1, Ordering::Relaxed);
                    Some(self.local[0])
                } else if ring.done {
                    None
                } else {
                    // The ring is already empty, so the worker is not blocked
                    // waiting for buffer space; return a frame of silence.
                    self.silence_remaining = channels - 1;
                    Some(0.0)
                }
            }
            Err(TryLockError::WouldBlock) => {
                self.silence_remaining = channels - 1;
                Some(0.0)
            }
            Err(TryLockError::Poisoned(_)) => None,
        }
    }
}

impl Source for BufferedSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }
}

impl Drop for BufferedSource {
    fn drop(&mut self) {
        let channels = usize::from(self.channels.get());
        let rem = self.local_len.saturating_sub(self.local_pos);
        // Keep only whole frames so stereo L/R alignment never slips across
        // pause/resume. When the source reaches EOF on the audio callback,
        // `local_pos == local_len` so this branch never runs; otherwise drop
        // runs on the player/CLI thread after CPAL teardown, where locking
        // guarantees leftover frames are never discarded under contention.
        let aligned_start = self.local_pos + (rem % channels);
        if aligned_start < self.local_len
            && let Ok(mut ring) = self.shared.ring.lock()
        {
            let leftover = &self.local[aligned_start..self.local_len];
            if ring.pushback.is_empty() {
                ring.pushback.extend_from_slice(leftover);
            } else {
                ring.pushback.splice(0..0, leftover.iter().copied());
            }
        }
    }
}

/// Active audio device output. Dropped while paused so the audio callback
/// stops completely.
struct ActiveOutput {
    // Drop the CPAL device sink before `out` so teardown stops the callback
    // directly without waiting on a potentially disconnected audio device;
    // never call `out.clear()`.
    _sink: rodio::MixerDeviceSink,
    out: rodio::Player,
}

impl ActiveOutput {
    fn open(stream: &PcmStream, volume: f32) -> Result<Self, PlayError> {
        let mut sink = rodio::DeviceSinkBuilder::open_default_sink()
            .map_err(|e| PlayError::Output(e.to_string()))?;
        // Stopping is expected; do not print rodio's warning about it.
        sink.log_on_drop(false);
        let out = rodio::Player::connect_new(sink.mixer());
        // Set volume before appending so the first sample plays at this level.
        out.set_volume(volume.clamp(0.0, 1.0));
        out.append(stream.consumer());
        Ok(Self { _sink: sink, out })
    }
}

/// A track playing on the default output device, with its controls.
pub struct Playback {
    // Declared in teardown order: stop the audio callback first, then stop
    // the decode worker, then kill yt-dlp.
    output: RefCell<Option<ActiveOutput>>,
    stream: RefCell<PcmStream>,
    audio: Audio,
    duration: Option<Duration>,
    volume: Cell<f32>,
    /// Deferred seek target set while paused so paused seeks return
    /// immediately without waiting for the download.
    pending_paused_seek: Cell<Option<Duration>>,
}

impl Playback {
    /// Start playing a track's audio, fetched with [`fetch`], at `volume`
    /// (0.0 to 1.0).
    pub fn start(audio: Audio, volume: f32) -> Result<Self, PlayError> {
        Self::start_with_cancel(audio, volume, false, Arc::new(AtomicBool::new(false)))
    }

    /// Start playing `audio`, aborting promptly if `cancel_reader` becomes
    /// `true` while waiting for the first audio bytes.
    fn start_with_cancel(
        audio: Audio,
        volume: f32,
        start_paused: bool,
        cancel_reader: Arc<AtomicBool>,
    ) -> Result<Self, PlayError> {
        let volume = volume.clamp(0.0, 1.0);
        // Not seekable: the m4a header comes first, so the decoder can start
        // on the first bytes. A seekable one reads to the end of the file
        // before it plays anything.
        let decoder = rodio::Decoder::builder()
            .with_data(audio.download.cancellable_reader(cancel_reader.clone()))
            .with_hint("m4a")
            .with_mime_type("audio/mp4")
            .with_seekable(false)
            .build()
            // A failed download is why there is nothing to decode; say so.
            .map_err(|e| match audio.failure() {
                Some(why) => PlayError::Track(why),
                None => PlayError::Decode(e.to_string()),
            })?;
        let duration = decoder.total_duration();
        // Buffer ~1 second of decoded PCM off the audio callback thread.
        let capacity_frames = decoder.sample_rate().get() as usize;
        let stream = PcmStream::spawn(
            decoder,
            capacity_frames,
            Duration::ZERO,
            Some((cancel_reader, audio.download.clone())),
        )?;
        let output = if start_paused {
            None
        } else {
            Some(ActiveOutput::open(&stream, volume)?)
        };
        Ok(Self {
            output: RefCell::new(output),
            stream: RefCell::new(stream),
            audio,
            duration,
            volume: Cell::new(volume),
            pending_paused_seek: Cell::new(None),
        })
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    /// The track's audio, to check on its download.
    pub fn audio(&self) -> &Audio {
        &self.audio
    }

    pub fn pause(&self) {
        // Drop the audio output sink so CPAL stops waking; `PcmStream` fills
        // its bounded ring and then parks in `Condvar::wait` with 0% CPU.
        self.output.borrow_mut().take();
    }

    pub fn resume(&self) -> Result<(), PlayError> {
        let cancel = Arc::new(AtomicBool::new(false));
        let _ = self.resume_cancellable(&cancel, || false)?;
        Ok(())
    }

    fn resume_cancellable<F>(
        &self,
        cancel: &Arc<AtomicBool>,
        retire_cancel: F,
    ) -> Result<bool, PlayError>
    where
        F: FnOnce() -> bool,
    {
        if self.output.borrow().is_some() {
            return Ok(true);
        }
        if let Some(target) = self.pending_paused_seek.get() {
            if target.is_zero() && !self.audio.is_done() {
                let decoder = rodio::Decoder::builder()
                    .with_data(self.audio.download.cancellable_reader(cancel.clone()))
                    .with_hint("m4a")
                    .with_mime_type("audio/mp4")
                    .with_seekable(false)
                    .build()
                    .map_err(|e| match self.audio.failure() {
                        Some(why) => PlayError::Track(why),
                        None => PlayError::Decode(e.to_string()),
                    })?;
                // Retire the cancellation slot and check the flag under the
                // same lock before installing the replacement stream so a
                // racing `pause()` cannot poison the live decoder with EOF.
                if retire_cancel() {
                    return Ok(false);
                }
                let capacity_frames = decoder.sample_rate().get() as usize;
                let new_stream = PcmStream::spawn(
                    decoder,
                    capacity_frames,
                    Duration::ZERO,
                    Some((cancel.clone(), self.audio.download.clone())),
                )?;
                let next_output = ActiveOutput::open(&new_stream, self.volume.get())?;
                *self.stream.borrow_mut() = new_stream;
                *self.output.borrow_mut() = Some(next_output);
                self.pending_paused_seek.set(None);
                return Ok(true);
            }
            let Some(len) = self
                .audio
                .download
                .wait_until_done_cancellable(cancel)
                .map_err(PlayError::Seek)?
            else {
                return Ok(false);
            };
            if retire_cancel() {
                return Ok(false);
            }
            let new_stream = self.build_seeked_stream(target, len)?;
            let next_output = ActiveOutput::open(&new_stream, self.volume.get())?;
            *self.stream.borrow_mut() = new_stream;
            *self.output.borrow_mut() = Some(next_output);
            self.pending_paused_seek.set(None);
            return Ok(true);
        }
        if retire_cancel() {
            return Ok(false);
        }
        let stream = self.stream.borrow();
        let next_output = ActiveOutput::open(&stream, self.volume.get())?;
        *self.output.borrow_mut() = Some(next_output);
        Ok(true)
    }

    pub fn is_paused(&self) -> bool {
        self.output.borrow().is_none()
    }

    /// Set the volume, from 0.0 (silent) to 1.0 (full).
    pub fn set_volume(&self, volume: f32) {
        let volume = volume.clamp(0.0, 1.0);
        self.volume.set(volume);
        if let Some(active) = self.output.borrow().as_ref() {
            active.out.set_volume(volume);
        }
    }

    pub fn volume(&self) -> f32 {
        self.volume.get()
    }

    /// How far into the track playback is.
    pub fn position(&self) -> Duration {
        self.pending_paused_seek
            .get()
            .unwrap_or_else(|| self.stream.borrow().position())
    }

    fn set_paused_seek(&self, to: Duration) {
        let clamped = self.duration.map_or(to, |total| to.min(total));
        self.pending_paused_seek.set(Some(clamped));
    }

    fn pending_paused_seek(&self) -> Option<Duration> {
        self.pending_paused_seek.get()
    }

    /// Jump to `to` from the start of the track, keeping paused or playing.
    ///
    /// While paused this records the target immediately without blocking on
    /// the download; while playing it swaps in a seekable decoder once the
    /// download finishes.
    pub fn seek(&self, to: Duration) -> Result<(), PlayError> {
        if self.is_paused() {
            self.set_paused_seek(to);
            return Ok(());
        }
        let len = self
            .audio
            .download
            .wait_until_done()
            .map_err(PlayError::Seek)?;
        self.seek_with_len(to, len)
    }

    fn build_seeked_stream(&self, to: Duration, len: u64) -> Result<PcmStream, PlayError> {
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
        if !to.is_zero() {
            decoder
                .try_seek(to)
                .map_err(|e| PlayError::Seek(e.to_string()))?;
        }
        let capacity_frames = decoder.sample_rate().get() as usize;
        PcmStream::spawn(decoder, capacity_frames, to, None)
    }

    fn seek_with_len(&self, to: Duration, len: u64) -> Result<(), PlayError> {
        let new_stream = self.build_seeked_stream(to, len)?;
        let mut output = self.output.borrow_mut();
        if output.is_some() {
            // Open the replacement output before dropping the old stream,
            // avoiding `Player::clear()` which can hang on device loss.
            let next_output = ActiveOutput::open(&new_stream, self.volume.get())?;
            *output = Some(next_output);
        }
        // Replacing `self.stream` drops the previous `PcmStream`, stopping its
        // decode worker cleanly.
        *self.stream.borrow_mut() = new_stream;
        self.pending_paused_seek.set(None);
        Ok(())
    }

    /// Whether the track has played to the end.
    pub fn is_finished(&self) -> bool {
        self.output
            .borrow()
            .as_ref()
            .is_some_and(|active| active.out.empty())
    }
}

/// News the background player thread sends to the UI.
#[derive(Debug, PartialEq)]
pub enum PlayerEvent {
    /// First audio started decoding/playing for `generation`.
    Started {
        generation: u64,
        duration: Option<Duration>,
    },
    /// A requested resume finished (or failed).
    Resumed {
        generation: u64,
        resume_id: u64,
        result: Result<(), String>,
    },
    /// Periodic playback position while playing.
    Position { generation: u64, position: Duration },
    /// A requested seek finished (or failed).
    Seeked {
        generation: u64,
        seek_id: u64,
        result: Result<Duration, String>,
        paused: bool,
    },
    /// Track could not start or resume.
    Failed { generation: u64, error: String },
    /// Track reached the end (with an optional early-stop failure reason).
    TrackEnded {
        generation: u64,
        error: Option<String>,
    },
}

enum PlayerCommand {
    Play {
        generation: u64,
        video_id: String,
        next_video_id: Option<String>,
    },
    Pause {
        generation: u64,
    },
    Resume {
        generation: u64,
        resume_id: u64,
    },
    Seek {
        generation: u64,
        seek_id: u64,
        to: Duration,
    },
    SetVolume {
        volume: f32,
    },
    SetNext {
        generation: u64,
        next_video_id: Option<String>,
    },
    Stop {
        generation: u64,
    },
    Shutdown,
}

struct StartupCancel {
    flag: Arc<AtomicBool>,
    download: Download,
    /// Only deferred resume waits abort when `pause()` is requested; track
    /// startup keeps loading into the paused state.
    cancel_on_pause: bool,
}

/// Owns the background audio worker thread for the app window. Every method
/// returns immediately without blocking the UI thread.
//
// Adapted in structure from Spotifast (MIT), src/player.rs: command channel to
// a dedicated audio thread, event channel back to the UI with `request_repaint`.
pub struct PlayerController {
    tx: Option<mpsc::Sender<PlayerCommand>>,
    #[cfg(test)]
    test_events_tx: mpsc::Sender<PlayerEvent>,
    rx: mpsc::Receiver<PlayerEvent>,
    latest_gen: Arc<AtomicU64>,
    desired_paused: Arc<AtomicBool>,
    desired_volume: Arc<AtomicU32>,
    startup_cancel: Arc<Mutex<Option<StartupCancel>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PlayerController {
    /// Spawn the background player thread, waking `window` on every update.
    pub fn new(window: egui::Context, initial_volume: f32) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let latest_gen = Arc::new(AtomicU64::new(0));
        let desired_paused = Arc::new(AtomicBool::new(false));
        let desired_volume = Arc::new(AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits()));
        let startup_cancel: Arc<Mutex<Option<StartupCancel>>> = Arc::new(Mutex::new(None));

        let worker_gen = latest_gen.clone();
        let worker_paused = desired_paused.clone();
        let worker_volume = desired_volume.clone();
        let worker_cancel = startup_cancel.clone();
        let worker_tx = ev_tx.clone();
        let thread = thread::Builder::new()
            .name("yumu-player".into())
            .spawn(move || {
                player_worker(
                    cmd_rx,
                    worker_tx,
                    window,
                    worker_gen,
                    worker_paused,
                    worker_volume,
                    worker_cancel,
                );
            })
            .expect("could not start the player thread");

        Self {
            tx: Some(cmd_tx),
            #[cfg(test)]
            test_events_tx: ev_tx,
            rx: ev_rx,
            latest_gen,
            desired_paused,
            desired_volume,
            startup_cancel,
            thread: Some(thread),
        }
    }

    /// A no-op player controller for headless unit tests: never spawns threads,
    /// `yt-dlp`, or audio output devices.
    #[cfg(test)]
    pub fn noop(initial_volume: f32) -> Self {
        let (ev_tx, ev_rx) = mpsc::channel();
        Self {
            tx: None,
            test_events_tx: ev_tx,
            rx: ev_rx,
            latest_gen: Arc::new(AtomicU64::new(0)),
            desired_paused: Arc::new(AtomicBool::new(false)),
            desired_volume: Arc::new(AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits())),
            startup_cancel: Arc::new(Mutex::new(None)),
            thread: None,
        }
    }

    #[cfg(test)]
    pub fn push_event_for_test(&self, event: PlayerEvent) {
        let _ = self.test_events_tx.send(event);
    }

    pub fn play(&self, generation: u64, video_id: String, next_video_id: Option<String>) {
        self.latest_gen.store(generation, Ordering::Release);
        self.desired_paused.store(false, Ordering::Release);
        self.cancel_wait();
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlayerCommand::Play {
                generation,
                video_id,
                next_video_id,
            });
        }
    }

    pub fn pause(&self, generation: u64) {
        self.desired_paused.store(true, Ordering::Release);
        self.cancel_pauseable_wait();
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlayerCommand::Pause { generation });
        }
    }

    pub fn resume(&self, generation: u64, resume_id: u64) {
        self.desired_paused.store(false, Ordering::Release);
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlayerCommand::Resume {
                generation,
                resume_id,
            });
        }
    }

    pub fn seek(&self, generation: u64, seek_id: u64, to: Duration) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlayerCommand::Seek {
                generation,
                seek_id,
                to,
            });
        }
    }

    pub fn set_volume(&self, volume: f32) {
        let volume = volume.clamp(0.0, 1.0);
        self.desired_volume
            .store(volume.to_bits(), Ordering::Release);
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlayerCommand::SetVolume { volume });
        }
    }

    pub fn set_next(&self, generation: u64, next_video_id: Option<String>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlayerCommand::SetNext {
                generation,
                next_video_id,
            });
        }
    }

    pub fn stop(&self, generation: u64) {
        self.latest_gen.store(generation, Ordering::Release);
        self.desired_paused.store(false, Ordering::Release);
        self.cancel_wait();
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlayerCommand::Stop { generation });
        }
    }

    pub fn poll(&self) -> Option<PlayerEvent> {
        self.rx.try_recv().ok()
    }

    fn cancel_wait(&self) {
        let guard = self.startup_cancel.lock().unwrap();
        if let Some(active) = guard.as_ref() {
            active.flag.store(true, Ordering::Release);
            // Non-blocking wake so the UI thread never contends with the
            // download worker; both cancellable waits fall back within 20 ms.
            active.download.wake_readers();
        }
    }

    fn cancel_pauseable_wait(&self) {
        let guard = self.startup_cancel.lock().unwrap();
        if let Some(active) = guard.as_ref()
            && active.cancel_on_pause
        {
            active.flag.store(true, Ordering::Release);
            active.download.wake_readers();
        }
    }
}

impl Drop for PlayerController {
    fn drop(&mut self) {
        self.latest_gen.fetch_add(1, Ordering::AcqRel);
        self.cancel_wait();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(PlayerCommand::Shutdown);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn player_worker(
    cmd_rx: mpsc::Receiver<PlayerCommand>,
    ev_tx: mpsc::Sender<PlayerEvent>,
    window: egui::Context,
    latest_gen: Arc<AtomicU64>,
    desired_paused: Arc<AtomicBool>,
    desired_volume: Arc<AtomicU32>,
    startup_cancel: Arc<Mutex<Option<StartupCancel>>>,
) {
    let send = |event: PlayerEvent| {
        let _ = ev_tx.send(event);
        window.request_repaint();
    };

    struct PendingSeek {
        generation: u64,
        seek_id: Option<u64>,
        resume_id: Option<u64>,
        to: Duration,
    }

    let finish_seek = |pb: &Playback,
                       ps: PendingSeek,
                       done: Result<u64, String>,
                       desired_paused: &AtomicBool,
                       desired_volume: &AtomicU32,
                       send: &dyn Fn(PlayerEvent)| {
        let seek_res = match done {
            Ok(len) => pb.seek_with_len(ps.to, len).map(|()| pb.position()),
            Err(why) => Err(PlayError::Seek(why)),
        };
        let should_play = !desired_paused.load(Ordering::Acquire);
        // If a standalone seek failed, try to keep playing from the existing
        // stream; if a paused-seek resume failed (no separate seek_id), leave
        // playback paused rather than playing from the wrong position.
        let resume_res =
            if should_play && pb.is_paused() && (seek_res.is_ok() || ps.seek_id.is_some()) {
                pb.set_volume(f32::from_bits(desired_volume.load(Ordering::Acquire)));
                pb.resume()
            } else {
                Ok(())
            };
        let paused_now = pb.is_paused();
        // Send Resumed before Seeked so a successful fallback resume does not
        // clear a Seeked error.
        if let Some(resume_id) = ps.resume_id {
            let result = if ps.seek_id.is_none() {
                seek_res
                    .as_ref()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                    .and_then(|()| resume_res.as_ref().copied().map_err(|e| e.to_string()))
            } else {
                resume_res.as_ref().copied().map_err(|e| e.to_string())
            };
            send(PlayerEvent::Resumed {
                generation: ps.generation,
                resume_id,
                result,
            });
        }
        if let Some(seek_id) = ps.seek_id {
            let result = seek_res
                .map_err(|e| e.to_string())
                .and_then(|pos| resume_res.map(|()| pos).map_err(|e| e.to_string()));
            send(PlayerEvent::Seeked {
                generation: ps.generation,
                seek_id,
                result,
                paused: paused_now,
            });
        }
    };

    let mut current: Option<(u64, Playback)> = None;
    let mut pending_seek: Option<PendingSeek> = None;
    let mut next_id: Option<String> = None;
    let mut prefetched: Option<(String, Audio)> = None;
    let mut prefetch_tried = false;

    loop {
        let cmd = if pending_seek.is_some() {
            // While waiting for a download to finish a seek or deferred resume,
            // stay responsive to Pause, SetVolume/Mute, newer Seeks, Stop, and Play.
            match cmd_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if current.as_ref().is_some_and(|(_, pb)| !pb.is_paused()) {
            match cmd_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            // Idle (stopped or paused): block with 0% CPU until a command arrives.
            match cmd_rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvError) => break,
            }
        };

        if let Some(cmd) = cmd {
            match cmd {
                PlayerCommand::Shutdown => break,
                PlayerCommand::Stop { generation } => {
                    if generation >= latest_gen.load(Ordering::Acquire) {
                        current = None;
                        pending_seek = None;
                        next_id = None;
                        prefetched = None;
                        prefetch_tried = false;
                    }
                }
                PlayerCommand::Pause { generation } => {
                    if let Some((cur_gen, pb)) = &current
                        && *cur_gen == generation
                    {
                        pb.pause();
                        if let Some(ps) = pending_seek.take()
                            && ps.generation == generation
                        {
                            pb.set_paused_seek(ps.to);
                            if let Some(seek_id) = ps.seek_id {
                                send(PlayerEvent::Seeked {
                                    generation,
                                    seek_id,
                                    result: Ok(pb.position()),
                                    paused: true,
                                });
                            }
                        }
                    }
                }
                PlayerCommand::Resume {
                    generation,
                    resume_id,
                } => {
                    if let Some((cur_gen, pb)) = &current
                        && *cur_gen == generation
                        && !desired_paused.load(Ordering::Acquire)
                    {
                        if let Some(ps) = pending_seek.as_mut()
                            && ps.generation == generation
                        {
                            ps.resume_id = Some(resume_id);
                            continue;
                        }
                        if !pb.is_paused() {
                            send(PlayerEvent::Resumed {
                                generation,
                                resume_id,
                                result: Ok(()),
                            });
                            continue;
                        }
                        // A nonzero paused seek whose download is still in
                        // progress waits non-blockingly in the main loop so
                        // Pause, Mute/Volume, and newer Seeks are never blocked.
                        if let Some(target) = pb.pending_paused_seek()
                            && !target.is_zero()
                            && !pb.audio.is_done()
                        {
                            pending_seek = Some(PendingSeek {
                                generation,
                                seek_id: None,
                                resume_id: Some(resume_id),
                                to: target,
                            });
                            continue;
                        }
                        let cancel_flag = Arc::new(AtomicBool::new(false));
                        {
                            let mut slot = startup_cancel.lock().unwrap();
                            *slot = Some(StartupCancel {
                                flag: cancel_flag.clone(),
                                download: pb.audio.download.clone(),
                                cancel_on_pause: true,
                            });
                        }
                        let res = if generation != latest_gen.load(Ordering::Acquire)
                            || desired_paused.load(Ordering::Acquire)
                        {
                            Ok(false)
                        } else {
                            pb.resume_cancellable(&cancel_flag, || {
                                let mut slot = startup_cancel.lock().unwrap();
                                slot.take();
                                cancel_flag.load(Ordering::Acquire)
                                    || generation != latest_gen.load(Ordering::Acquire)
                                    || desired_paused.load(Ordering::Acquire)
                            })
                        };
                        startup_cancel.lock().unwrap().take();
                        if generation == latest_gen.load(Ordering::Acquire) {
                            match res {
                                Ok(true) => {
                                    if desired_paused.load(Ordering::Acquire) {
                                        pb.pause();
                                    } else {
                                        pb.set_volume(f32::from_bits(
                                            desired_volume.load(Ordering::Acquire),
                                        ));
                                        send(PlayerEvent::Resumed {
                                            generation,
                                            resume_id,
                                            result: Ok(()),
                                        });
                                    }
                                }
                                Ok(false) => {}
                                Err(e) => send(PlayerEvent::Resumed {
                                    generation,
                                    resume_id,
                                    result: Err(e.to_string()),
                                }),
                            }
                        }
                    }
                }
                PlayerCommand::Seek {
                    generation,
                    seek_id,
                    to,
                } => {
                    if let Some((cur_gen, pb)) = &current
                        && *cur_gen == generation
                        && generation == latest_gen.load(Ordering::Acquire)
                    {
                        if pb.is_paused() && pending_seek.is_none() {
                            pb.set_paused_seek(to);
                            send(PlayerEvent::Seeked {
                                generation,
                                seek_id,
                                result: Ok(pb.position()),
                                paused: true,
                            });
                        } else if let Some(done) = pb.audio.download.done_len() {
                            let carried_resume = pending_seek
                                .take()
                                .filter(|ps| ps.generation == generation)
                                .and_then(|ps| ps.resume_id);
                            finish_seek(
                                pb,
                                PendingSeek {
                                    generation,
                                    seek_id: Some(seek_id),
                                    resume_id: carried_resume,
                                    to,
                                },
                                done,
                                &desired_paused,
                                &desired_volume,
                                &send,
                            );
                        } else {
                            let carried_resume = pending_seek
                                .as_ref()
                                .filter(|ps| ps.generation == generation)
                                .and_then(|ps| ps.resume_id);
                            // Suspend the old audio immediately so it does not
                            // keep playing behind the new timestamp, and wait
                            // non-blockingly in the main loop so Pause, Mute,
                            // Volume, and newer Seeks are never stalled.
                            pb.pause();
                            pending_seek = Some(PendingSeek {
                                generation,
                                seek_id: Some(seek_id),
                                resume_id: carried_resume,
                                to,
                            });
                        }
                    }
                }
                PlayerCommand::SetVolume { volume } => {
                    if let Some((_, pb)) = &current {
                        pb.set_volume(volume);
                    }
                }
                PlayerCommand::SetNext {
                    generation,
                    next_video_id,
                } => {
                    // Apply even if `current` was just cleared for TrackEnded so
                    // clearing Up Next at track end still drops any stale prefetch.
                    if generation == latest_gen.load(Ordering::Acquire) && next_id != next_video_id
                    {
                        next_id = next_video_id;
                        if prefetched.as_ref().map(|(id, _)| id) != next_id.as_ref() {
                            prefetched = None;
                        }
                        prefetch_tried = false;
                    }
                }
                PlayerCommand::Play {
                    generation,
                    video_id,
                    next_video_id,
                } => {
                    if generation != latest_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    // Stop any previous track before opening the new one.
                    current = None;
                    pending_seek = None;
                    next_id = next_video_id;
                    prefetch_tried = false;

                    let audio = match prefetched.take() {
                        Some((id, audio)) if id == video_id => Ok(audio),
                        _ => fetch(&video_id),
                    };
                    let audio = match audio {
                        Ok(audio) => audio,
                        Err(e) => {
                            if generation == latest_gen.load(Ordering::Acquire) {
                                send(PlayerEvent::Failed {
                                    generation,
                                    error: e.to_string(),
                                });
                            }
                            continue;
                        }
                    };
                    if generation != latest_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    let cancel_flag = Arc::new(AtomicBool::new(false));
                    {
                        let mut slot = startup_cancel.lock().unwrap();
                        *slot = Some(StartupCancel {
                            flag: cancel_flag.clone(),
                            download: audio.download.clone(),
                            cancel_on_pause: false,
                        });
                    }
                    // Re-check after registering the cancel hook in case a newer
                    // play/stop raced just before we locked `startup_cancel`.
                    if generation != latest_gen.load(Ordering::Acquire) {
                        startup_cancel.lock().unwrap().take();
                        continue;
                    }
                    let start_paused = desired_paused.load(Ordering::Acquire);
                    let start_volume = f32::from_bits(desired_volume.load(Ordering::Acquire));
                    let started =
                        Playback::start_with_cancel(audio, start_volume, start_paused, cancel_flag);
                    startup_cancel.lock().unwrap().take();

                    if generation != latest_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    match started {
                        Ok(pb) => {
                            // Apply any volume or pause/resume update that arrived during startup.
                            pb.set_volume(f32::from_bits(desired_volume.load(Ordering::Acquire)));
                            if desired_paused.load(Ordering::Acquire) {
                                pb.pause();
                            } else if pb.is_paused()
                                && let Err(e) = pb.resume()
                            {
                                send(PlayerEvent::Failed {
                                    generation,
                                    error: e.to_string(),
                                });
                                continue;
                            }
                            let duration = pb.duration();
                            current = Some((generation, pb));
                            send(PlayerEvent::Started {
                                generation,
                                duration,
                            });
                        }
                        Err(e) => {
                            send(PlayerEvent::Failed {
                                generation,
                                error: e.to_string(),
                            });
                        }
                    }
                }
            }
        }

        if let Some(ps) = &pending_seek {
            if let Some((cur_gen, pb)) = &current
                && *cur_gen == ps.generation
                && ps.generation == latest_gen.load(Ordering::Acquire)
            {
                if let Some(done) = pb.audio.download.done_len() {
                    let ps = pending_seek.take().unwrap();
                    finish_seek(pb, ps, done, &desired_paused, &desired_volume, &send);
                }
            } else {
                pending_seek = None;
            }
        }

        if pending_seek.is_none()
            && let Some((generation, pb)) = &current
        {
            let generation = *generation;
            if pb.is_finished() {
                let error = pb.audio().failure();
                current = None;
                send(PlayerEvent::TrackEnded { generation, error });
            } else {
                if !prefetch_tried && pb.audio().is_done() {
                    prefetch_tried = true;
                    if let Some(id) = &next_id
                        && let Ok(audio) = fetch(id)
                    {
                        prefetched = Some((id.clone(), audio));
                    }
                }
                if !pb.is_paused() {
                    send(PlayerEvent::Position {
                        generation,
                        position: pb.position(),
                    });
                }
            }
        }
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

    struct ChannelPcm {
        rx: mpsc::Receiver<Vec<f32>>,
        pending: Vec<f32>,
        pos: usize,
        channels: rodio::ChannelCount,
        sample_rate: rodio::SampleRate,
    }

    impl ChannelPcm {
        fn new(channels: u16, sample_rate: u32) -> (mpsc::Sender<Vec<f32>>, Self) {
            let (tx, rx) = mpsc::channel();
            (
                tx,
                Self {
                    rx,
                    pending: Vec::new(),
                    pos: 0,
                    channels: std::num::NonZero::new(channels).unwrap(),
                    sample_rate: std::num::NonZero::new(sample_rate).unwrap(),
                },
            )
        }
    }

    impl Iterator for ChannelPcm {
        type Item = f32;
        fn next(&mut self) -> Option<f32> {
            while self.pos >= self.pending.len() {
                self.pending = self.rx.recv().ok()?;
                self.pos = 0;
            }
            let s = self.pending[self.pos];
            self.pos += 1;
            Some(s)
        }
    }

    impl Source for ChannelPcm {
        fn current_span_len(&self) -> Option<usize> {
            None
        }
        fn channels(&self) -> rodio::ChannelCount {
            self.channels
        }
        fn sample_rate(&self) -> rodio::SampleRate {
            self.sample_rate
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn buffered_source_plays_frame_aligned_silence_during_stalls_without_blocking() {
        let (tx, pcm) = ChannelPcm::new(2, 48_000);
        // 2-frame capacity matches the 2 stereo frames sent below so the
        // worker flushes them into the ring while `tx` is still open.
        let stream = PcmStream::spawn(pcm, 2, Duration::ZERO, None).unwrap();
        let mut buffered = stream.consumer();
        let counter = stream.played.clone();

        // Pull only the first channel (L) while stalled: must return silence
        // immediately without blocking and leave R pending as silence.
        let started = std::time::Instant::now();
        assert_eq!(buffered.next(), Some(0.0));
        assert!(started.elapsed() < Duration::from_millis(50));
        assert_eq!(counter.elapsed(), Duration::ZERO);

        // Publish two distinct stereo frames while the silence frame's second
        // channel is still pending, and wait deterministically for the worker
        // to push them into the ring before closing the channel.
        tx.send(vec![1.0, -1.0, 0.5, -0.5]).unwrap();
        let wait_start = std::time::Instant::now();
        while buffered.shared.ring.lock().unwrap().len < 4 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(2),
                "worker did not buffer published samples in time"
            );
            thread::sleep(Duration::from_millis(1));
        }

        // The second sample must STILL be silence (R of the underrun frame),
        // proving stereo L/R alignment never slips even when PCM is ready.
        assert_eq!(buffered.next(), Some(0.0));
        assert_eq!(counter.samples.load(Ordering::Relaxed), 0);

        // Now all 4 decoded samples arrive in exact L/R order.
        let got: Vec<f32> = (0..4).map(|_| buffered.next().unwrap()).collect();
        assert_eq!(got, [1.0, -1.0, 0.5, -0.5]);
        assert_eq!(counter.samples.load(Ordering::Relaxed), 4);

        // Close the upstream source and wait for EOF; next() then returns None.
        drop(tx);
        let eof_start = std::time::Instant::now();
        while !buffered.shared.ring.lock().unwrap().done {
            assert!(
                eof_start.elapsed() < Duration::from_secs(2),
                "worker did not reach EOF in time"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(buffered.next(), None);
    }

    #[test]
    fn buffered_source_bounds_decoded_ahead_samples_and_stops_on_drop() {
        struct CountingSource {
            produced: Arc<AtomicU64>,
            dropped: Arc<AtomicBool>,
        }
        impl Iterator for CountingSource {
            type Item = f32;
            fn next(&mut self) -> Option<f32> {
                self.produced.fetch_add(1, Ordering::Relaxed);
                Some(0.25)
            }
        }
        impl Source for CountingSource {
            fn current_span_len(&self) -> Option<usize> {
                None
            }
            fn channels(&self) -> rodio::ChannelCount {
                std::num::NonZero::new(2).unwrap()
            }
            fn sample_rate(&self) -> rodio::SampleRate {
                std::num::NonZero::new(48_000).unwrap()
            }
            fn total_duration(&self) -> Option<Duration> {
                None
            }
        }
        impl Drop for CountingSource {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        let produced = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let stream = PcmStream::spawn(
            CountingSource {
                produced: produced.clone(),
                dropped: dropped.clone(),
            },
            128,
            Duration::ZERO,
            None,
        )
        .unwrap();
        let wait_full = std::time::Instant::now();
        while stream.shared.ring.lock().unwrap().free() >= 2 {
            assert!(
                wait_full.elapsed() < Duration::from_secs(2),
                "worker did not fill the PCM buffer"
            );
            thread::sleep(Duration::from_millis(1));
        }
        // Bounded: ring (128 frames) + 1 worker staging batch (128 frames) =
        // at most ~512 samples decoded ahead while consumer is idle.
        let ahead = produced.load(Ordering::Relaxed);
        assert!(
            ahead <= ((128 + PCM_CHUNK_FRAMES) * 2 + 64) as u64,
            "worker decoded unbounded samples ahead: {ahead}"
        );

        drop(stream);
        for _ in 0..50 {
            if dropped.load(Ordering::Acquire) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("decode worker did not exit after PcmStream was dropped");
    }

    #[test]
    fn pcm_stream_pause_and_resume_preserves_buffered_frames_while_stalled() {
        let (tx, pcm) = ChannelPcm::new(2, 48_000);
        let stream = PcmStream::spawn(pcm, 4, Duration::ZERO, None).unwrap();
        // Send 4 stereo frames and leave `tx` open (stalled / partial download).
        tx.send(vec![1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 4.0, -4.0])
            .unwrap();
        let wait = std::time::Instant::now();
        while stream.shared.ring.lock().unwrap().len < 8 {
            assert!(wait.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(1));
        }

        // First consumer reads 1 stereo frame, then drops while the ring mutex
        // is temporarily contended (simulating pause during a worker push).
        let mut first = stream.consumer();
        assert_eq!(first.next(), Some(1.0));
        assert_eq!(first.next(), Some(-1.0));
        let ring_shared = stream.shared.clone();
        let (locked_tx, locked_rx) = mpsc::channel();
        let holder = thread::spawn(move || {
            let _guard = ring_shared.ring.lock().unwrap();
            let _ = locked_tx.send(());
            thread::sleep(Duration::from_millis(20));
        });
        locked_rx.recv().unwrap();
        drop(first);
        holder.join().unwrap();

        // Second consumer (simulating resume while download is still stalled)
        // immediately receives the remaining 3 frames in exact L/R order.
        let mut resumed = stream.consumer();
        let got: Vec<f32> = (0..6).map(|_| resumed.next().unwrap()).collect();
        assert_eq!(got, [2.0, -2.0, 3.0, -3.0, 4.0, -4.0]);
        assert_eq!(stream.played.samples.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn wait_until_done_cancellable_unblocks_promptly_on_stalled_download() {
        // 1. Cancellation with blocking wakeup unblocks immediately even when
        //    no bytes ever arrive on the download.
        let (_tx1, download1) = channel_download();
        let cancel1 = Arc::new(AtomicBool::new(false));
        let w_dl = download1.clone();
        let w_cancel = cancel1.clone();
        let waiter = thread::spawn(move || w_dl.wait_until_done_cancellable(&w_cancel));
        thread::sleep(Duration::from_millis(25));
        assert!(!waiter.is_finished(), "wait returned before cancellation");

        let started = std::time::Instant::now();
        cancel1.store(true, Ordering::Release);
        download1.wake_readers_blocking();
        assert_eq!(waiter.join().unwrap(), Ok(None));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "cancellable wait took too long to unblock with blocking wake"
        );

        // 2. Even if a wakeup notification is missed (e.g. lock contention),
        //    the bounded wait still notices cancellation promptly.
        let (_tx2, download2) = channel_download();
        let cancel2 = Arc::new(AtomicBool::new(false));
        let w_dl2 = download2.clone();
        let w_cancel2 = cancel2.clone();
        let waiter2 = thread::spawn(move || w_dl2.wait_until_done_cancellable(&w_cancel2));
        thread::sleep(Duration::from_millis(25));
        assert!(!waiter2.is_finished(), "wait returned before cancellation");

        let started2 = std::time::Instant::now();
        cancel2.store(true, Ordering::Release);
        // Deliberately do NOT call wake_readers* to test the bounded wait.
        assert_eq!(waiter2.join().unwrap(), Ok(None));
        assert!(
            started2.elapsed() < Duration::from_millis(200),
            "cancellable wait did not unblock promptly without wakeup"
        );
    }

    #[test]
    fn cancelling_during_a_stalled_aac_packet_read_exits_the_real_decoder_worker() {
        // Minimal valid 894-byte silent 4-packet AAC m4a (ftyp + moov + mdat).
        #[rustfmt::skip]
        const MINI_M4A: &[u8] = &[
            0x00, 0x00, 0x00, 0x1c, 0x66, 0x74, 0x79, 0x70, 0x4d, 0x34, 0x41, 0x20, 0x00, 0x00, 0x00, 0x00,
            0x4d, 0x34, 0x41, 0x20, 0x6d, 0x70, 0x34, 0x32, 0x69, 0x73, 0x6f, 0x6d, 0x00, 0x00, 0x03, 0x42,
            0x6d, 0x6f, 0x6f, 0x76, 0x00, 0x00, 0x00, 0x6c, 0x6d, 0x76, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00,
            0xe7, 0x36, 0xc4, 0xbf, 0xe7, 0x36, 0xc4, 0xbf, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x10, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
            0x00, 0x00, 0x01, 0xd4, 0x74, 0x72, 0x61, 0x6b, 0x00, 0x00, 0x00, 0x5c, 0x74, 0x6b, 0x68, 0x64,
            0x00, 0x00, 0x00, 0x07, 0xe7, 0x36, 0xc4, 0xbf, 0xe7, 0x36, 0xc4, 0xbf, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x70, 0x6d, 0x64, 0x69, 0x61, 0x00, 0x00, 0x00, 0x20,
            0x6d, 0x64, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00, 0xe7, 0x36, 0xc4, 0xbf, 0xe7, 0x36, 0xc4, 0xbf,
            0x00, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22,
            0x68, 0x64, 0x6c, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x73, 0x6f, 0x75, 0x6e,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x01, 0x26, 0x6d, 0x69, 0x6e, 0x66, 0x00, 0x00, 0x00, 0x10, 0x73, 0x6d, 0x68, 0x64, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x64, 0x69, 0x6e, 0x66, 0x00, 0x00,
            0x00, 0x1c, 0x64, 0x72, 0x65, 0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x00, 0x0c, 0x75, 0x72, 0x6c, 0x20, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xea, 0x73, 0x74,
            0x62, 0x6c, 0x00, 0x00, 0x00, 0x76, 0x73, 0x74, 0x73, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x66, 0x6d, 0x70, 0x34, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x10, 0x00, 0x00,
            0x00, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x33, 0x65, 0x73, 0x64, 0x73, 0x00, 0x00,
            0x00, 0x00, 0x03, 0x80, 0x80, 0x80, 0x22, 0x00, 0x00, 0x00, 0x04, 0x80, 0x80, 0x80, 0x14, 0x40,
            0x14, 0x00, 0x18, 0x00, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0xfa, 0x00, 0x05, 0x80, 0x80, 0x80,
            0x02, 0x12, 0x90, 0x06, 0x80, 0x80, 0x80, 0x01, 0x02, 0x00, 0x00, 0x00, 0x0f, 0x73, 0x62, 0x74,
            0x64, 0x00, 0x00, 0x00, 0x00, 0x49, 0x31, 0x36, 0x00, 0x00, 0x00, 0x18, 0x73, 0x74, 0x74, 0x73,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x04, 0x00,
            0x00, 0x00, 0x00, 0x1c, 0x73, 0x74, 0x73, 0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x24,
            0x73, 0x74, 0x73, 0x7a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04,
            0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x06,
            0x00, 0x00, 0x00, 0x14, 0x73, 0x74, 0x63, 0x6f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x00, 0x03, 0x66, 0x00, 0x00, 0x00, 0xfa, 0x75, 0x64, 0x74, 0x61, 0x00, 0x00, 0x00, 0xf2,
            0x6d, 0x65, 0x74, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x68, 0x64, 0x6c, 0x72,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6d, 0x64, 0x69, 0x72, 0x61, 0x70, 0x70, 0x6c,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc4, 0x69, 0x6c,
            0x73, 0x74, 0x00, 0x00, 0x00, 0xbc, 0x2d, 0x2d, 0x2d, 0x2d, 0x00, 0x00, 0x00, 0x1c, 0x6d, 0x65,
            0x61, 0x6e, 0x00, 0x00, 0x00, 0x00, 0x63, 0x6f, 0x6d, 0x2e, 0x61, 0x70, 0x70, 0x6c, 0x65, 0x2e,
            0x69, 0x54, 0x75, 0x6e, 0x65, 0x73, 0x00, 0x00, 0x00, 0x14, 0x6e, 0x61, 0x6d, 0x65, 0x00, 0x00,
            0x00, 0x00, 0x69, 0x54, 0x75, 0x6e, 0x53, 0x4d, 0x50, 0x42, 0x00, 0x00, 0x00, 0x84, 0x64, 0x61,
            0x74, 0x61, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30, 0x38, 0x34, 0x30, 0x20, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x31, 0x46, 0x32, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x35, 0x43, 0x45, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x20,
            0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x20, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x30, 0x30, 0x20, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x00, 0x00,
            0x00, 0x20, 0x6d, 0x64, 0x61, 0x74, 0x21, 0x00, 0x03, 0x40, 0x68, 0x1c, 0x21, 0x00, 0x03, 0x40,
            0x68, 0x1c, 0x21, 0x00, 0x03, 0x40, 0x68, 0x1c, 0x21, 0x00, 0x03, 0x40, 0x68, 0x1c,
        ];

        let (_tx, download) = channel_download();
        // Deliver ftyp + moov + mdat header + first 6-byte AAC packet, then
        // stall mid-mdat while keeping the download open.
        _tx.send(Ok(MINI_M4A[..876].to_vec())).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let decoder = rodio::Decoder::builder()
            .with_data(download.cancellable_reader(cancel.clone()))
            .with_hint("m4a")
            .with_mime_type("audio/mp4")
            .with_seekable(false)
            .build()
            .expect("header + first AAC packet opens the decoder");

        let stream = PcmStream::spawn(
            decoder,
            4096,
            Duration::ZERO,
            Some((cancel, download.clone())),
        )
        .unwrap();
        let shared = stream.shared.clone();

        // Give the worker time to decode packet 1 and block on packet 2.
        thread::sleep(Duration::from_millis(50));
        assert!(
            !shared.ring.lock().unwrap().done,
            "worker should still be blocked waiting on packet 2"
        );

        // Dropping PcmStream must wake StreamReader with EOF so Symphonia
        // exits cleanly instead of retrying Interrupted forever.
        drop(stream);
        let started = std::time::Instant::now();
        while !shared.ring.lock().unwrap().done {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "real AAC decode worker failed to exit after cancellation"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}
