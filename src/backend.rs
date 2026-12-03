//! Network work for the app window. Searches and sign-in run on a small tokio
//! runtime of their own, never on the UI thread; each result comes back as an
//! [`Event`] and wakes the window to draw it.

use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;
use rustypipe::cache::CacheStorage;
use rustypipe::client::RustyPipe;
use rustypipe::error::AuthError;
use rustypipe::model::{AlbumItem, AlbumType, ArtistItem, MusicPlaylistItem, TrackItem};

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
#[derive(Debug, PartialEq)]
pub enum Event {
    Searched {
        /// Which search this answers: each submitted search gets a new number,
        /// so an answer to an earlier one, even for the same text, is known.
        search: u64,
        kind: Kind,
        result: Result<Vec<Row>, String>,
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
    /// A sign-in attempt completed, expired, or failed while waiting.
    SignInFinished {
        attempt: u64,
        result: Result<(), String>,
    },
    /// Cancelling after a concurrent commit failed to remove the saved file.
    CancelCleanupFailed { attempt: u64, why: String },
    /// Signing out finished.
    SignedOut {
        attempt: u64,
        outcome: SignOutOutcome,
    },
}

/// Fast in-memory coordination for auth operations. Never held across disk or
/// network I/O, so UI calls (`cancel_sign_in`, `confirm_sign_in`, `Drop`)
/// never block on filesystem operations.
#[derive(Default)]
struct AuthGate {
    /// Monotonic ID of the latest auth operation (`0` = startup check).
    active: u64,
    /// The in-flight auth task (startup check, sign-in, or sign-out), if any.
    task: Option<tokio::task::JoinHandle<()>>,
    /// Serialized session JSON owned by this window (validated on startup or
    /// obtained by sign-in). Sign-out revokes this exact session rather than
    /// whatever another window may have written later.
    session: Option<String>,
    /// Attempt whose credentials were written to disk before the UI confirmed
    /// transitioning to `SignedIn`, along with any previous saved session that
    /// was replaced. If the user cancels before confirming, cleanup restores
    /// the previous session (or removes the file if there was none).
    unconfirmed: Option<UnconfirmedCommit>,
    /// Pending commit/cleanup I/O tasks, joined briefly on `Drop` so closing
    /// the window right after Cancel does not leave cancelled credentials on
    /// disk.
    io_tasks: Vec<tokio::task::JoinHandle<()>>,
}

struct UnconfirmedCommit {
    attempt: u64,
    session: String,
    previous: Option<String>,
}

#[derive(Clone)]
struct AuthContext {
    path: PathBuf,
    gate: Arc<Mutex<AuthGate>>,
    io: Arc<tokio::sync::Mutex<()>>,
    events: Sender<Event>,
    window: egui::Context,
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
            window,
        )
    }

    fn with(
        runtime: tokio::runtime::Runtime,
        client: OnceLock<Result<RustyPipe, String>>,
        auth_path: PathBuf,
        window: egui::Context,
    ) -> Self {
        let (events, received) = mpsc::channel();
        Self {
            runtime: Some(runtime),
            client: Arc::new(client),
            auth_path,
            auth_gate: Arc::new(Mutex::new(AuthGate::default())),
            auth_io: Arc::new(tokio::sync::Mutex::new(())),
            events,
            received,
            window,
        }
    }

    /// A backend with no network, whose requests all fail with `why`.
    #[cfg(test)]
    pub fn offline(why: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = OnceLock::from(Err(why.to_string()));
        Self::with(
            runtime,
            client,
            PathBuf::from(AUTH_CACHE_PATH),
            egui::Context::default(),
        )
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

    fn auth_context(&self) -> AuthContext {
        AuthContext {
            path: self.auth_path.clone(),
            gate: self.auth_gate.clone(),
            io: self.auth_io.clone(),
            events: self.events.clone(),
            window: self.window.clone(),
        }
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
                match refreshed {
                    Ok(()) => {
                        let updated = memory.lock().unwrap().clone().unwrap_or(saved.clone());
                        let path = ctx.path.clone();
                        let expected = saved.clone();
                        let next = updated.clone();
                        let disk_state = tokio::task::spawn_blocking(move || {
                            with_auth_lock(&path, |p| match read_optional_file(p)? {
                                Some(cur) if same_oauth_session(&cur, &expected) => {
                                    if next != cur {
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
                        match disk_state {
                            Ok(RefreshDiskState::Matched) => {
                                let mut gate = ctx.gate.lock().unwrap();
                                if gate.active != attempt {
                                    return;
                                }
                                gate.session = Some(updated);
                                drop(gate);
                                return answer(Ok(true));
                            }
                            Ok(RefreshDiskState::Removed) => return answer(Ok(false)),
                            Ok(RefreshDiskState::Replaced) => continue,
                            Err(e) => {
                                return answer(Err(format!(
                                    "Signed in, but could not update your saved session on disk. ({e})"
                                )));
                            }
                        }
                    }
                    Err(
                        rustypipe::error::Error::Auth(AuthError::NoLogin)
                        | rustypipe::error::Error::Auth(AuthError::Refresh(_)),
                    ) => return answer(Ok(false)),
                    Err(e) => return answer(Err(auth_check_failure(&e))),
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
            let result = poll_and_commit_sign_in(attempt, interval, expires_in, &ctx, || async {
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

            if let Some(result) = result {
                send(Event::SignInFinished { attempt, result });
            }
        });
        gate.task = Some(handle);
    }

    /// Called by the UI once it transitions to `SignedIn` for `attempt`,
    /// releasing cancel-cleanup ownership of that commit.
    pub fn confirm_sign_in(&self, attempt: u64) {
        let mut gate = self.auth_gate.lock().unwrap();
        if gate
            .unconfirmed
            .as_ref()
            .is_some_and(|c| c.attempt == attempt)
        {
            gate.unconfirmed = None;
        }
    }

    /// Stop waiting on `cancelled_attempt` and advance the gate to
    /// `next_attempt`. If `cancelled_attempt` had already committed to disk
    /// just before the UI processed cancellation, restore any previous saved
    /// session (or remove the file if there was none) off the UI thread.
    pub fn cancel_sign_in(&self, cancelled_attempt: u64, next_attempt: u64) {
        let mut gate = self.auth_gate.lock().unwrap();
        gate.active = next_attempt;
        if let Some(handle) = gate.task.take() {
            handle.abort();
        }
        let stale = match gate.unconfirmed.take() {
            Some(commit) if commit.attempt == cancelled_attempt => {
                gate.session = None;
                Some(commit)
            }
            other => {
                gate.unconfirmed = other;
                None
            }
        };
        if let Some(commit) = stale
            && let Some(runtime) = self.runtime.as_ref()
        {
            let ctx = self.auth_context();
            let cleanup = runtime.spawn(async move {
                let _io = ctx.io.lock().await;
                let path = ctx.path.clone();
                let removed = tokio::task::spawn_blocking(move || {
                    with_auth_lock(&path, |p| {
                        restore_or_remove_if_same_session(
                            p,
                            &commit.session,
                            commit.previous.as_deref(),
                        )
                    })
                })
                .await
                .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));
                if let Err(e) = removed {
                    let _ = ctx.events.send(Event::CancelCleanupFailed {
                        attempt: next_attempt,
                        why: format!(
                            "Cancelled sign-in, but could not remove the saved session. ({e})"
                        ),
                    });
                    ctx.window.request_repaint();
                }
            });
            gate.io_tasks.retain(|h| !h.is_finished());
            gate.io_tasks.push(cleanup);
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
                    gate.unconfirmed = None;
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
            std::mem::take(&mut gate.io_tasks)
        };
        if let Some(runtime) = self.runtime.take() {
            if !io_tasks.is_empty() && tokio::runtime::Handle::try_current().is_err() {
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

/// Poll until signed in, expired, failed, or superseded by a newer attempt.
/// Returns `None` when the attempt was cancelled or replaced before finishing.
async fn poll_and_commit_sign_in<F, Fut>(
    attempt: u64,
    mut interval: Duration,
    expires_in: Duration,
    ctx: &AuthContext,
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
                return commit_sign_in(attempt, json, ctx).await;
            }
            Err(why) => return Some(Err(why)),
        }
    }
}

/// Persist a completed sign-in under the cross-process file lock without
/// holding `auth_gate` across disk I/O. Registers the blocking task in
/// `auth_gate.io_tasks` before it can begin writing, so `Drop` always tracks
/// any in-flight commit or post-cancel cleanup, and restores any previous
/// saved session if cancelled during the write.
async fn commit_sign_in(
    attempt: u64,
    json: String,
    ctx: &AuthContext,
) -> Option<Result<(), String>> {
    let _io = ctx.io.lock().await;
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    {
        let mut gate_guard = ctx.gate.lock().unwrap();
        if gate_guard.active != attempt {
            return None;
        }
        let path = ctx.path.clone();
        let gate = ctx.gate.clone();
        let events = ctx.events.clone();
        let window = ctx.window.clone();
        // Spawn while holding `gate_guard`; the blocking closure checks `gate`
        // first, so it cannot touch disk before its handle is pushed into
        // `gate_guard.io_tasks`.
        let io_handle = tokio::task::spawn_blocking(move || {
            if gate.lock().unwrap().active != attempt {
                let _ = done_tx.send(None);
                return;
            }
            let outcome = with_auth_lock(&path, |p| {
                if gate.lock().unwrap().active != attempt {
                    return Ok(None);
                }
                let previous = read_optional_file(p)?;
                if let Err(e) = write_file_atomic(p, &json, true) {
                    return Ok(Some(Err(format!(
                        "Signed in, but could not save your session to disk. ({e})"
                    ))));
                }
                let cancelled_to = {
                    let mut g = gate.lock().unwrap();
                    if g.active != attempt {
                        Some(g.active)
                    } else {
                        g.session = Some(json.clone());
                        g.unconfirmed = Some(UnconfirmedCommit {
                            attempt,
                            session: json.clone(),
                            previous: previous.clone(),
                        });
                        None
                    }
                };
                if let Some(next_attempt) = cancelled_to {
                    if let Err(e) = restore_or_remove_if_same_session(p, &json, previous.as_deref())
                    {
                        let _ = events.send(Event::CancelCleanupFailed {
                            attempt: next_attempt,
                            why: format!(
                                "Cancelled sign-in, but could not remove the saved session. ({e})"
                            ),
                        });
                        window.request_repaint();
                    }
                    return Ok(None);
                }
                Ok(Some(Ok(())))
            });
            let result = match outcome {
                Ok(res) => res,
                Err(e) => Some(Err(format!(
                    "Signed in, but could not save your session to disk. ({e})"
                ))),
            };
            let _ = done_tx.send(result);
        });
        gate_guard.io_tasks.retain(|h| !h.is_finished());
        gate_guard.io_tasks.push(io_handle);
    }
    done_rx.await.ok().flatten()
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

/// Remove `path` (or restore `previous` if one existed) only when its current
/// contents still represent the same OAuth session as `expected`.
fn restore_or_remove_if_same_session(
    path: &Path,
    expected: &str,
    previous: Option<&str>,
) -> io::Result<()> {
    match read_optional_file(path)? {
        Some(current) if same_oauth_session(&current, expected) => match previous {
            Some(prev) => write_file_atomic(path, prev, true),
            None => match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
        },
        _ => Ok(()),
    }
}

/// Remove `path` only when its current contents still represent the same OAuth
/// session as `expected`, so revoking or cancelling one window's session never
/// deletes a newer account saved by another attempt or process.
fn remove_file_if_same_session(path: &Path, expected: &str) -> io::Result<()> {
    restore_or_remove_if_same_session(path, expected, None)
}

fn write_file_atomic(path: &Path, data: &str, private: bool) -> io::Result<()> {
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

            let poll_ctx = ctx.clone();
            let handle = tokio::spawn(async move {
                poll_and_commit_sign_in(
                    1,
                    Duration::from_millis(1),
                    Duration::from_secs(5),
                    &poll_ctx,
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
            assert!(
                !auth_path.exists(),
                "reopening must see no saved session after cancel"
            );
        });
    }

    #[test]
    fn cancelling_right_after_commit_still_removes_credentials_even_on_retry_or_drop() {
        let dir = TestDir::new("cancel-post-commit");
        let auth_path = dir.0.join("cache").join("auth.json");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let backend = Backend::with(
            rt,
            OnceLock::from(Err("offline".into())),
            auth_path.clone(),
            egui::Context::default(),
        );
        // Simulate attempt 1 having just written to disk before the UI saw
        // SignInFinished, then the user cancels and immediately retries and
        // closes the window.
        backend.auth_gate.lock().unwrap().active = 1;
        let ctx = backend.auth_context();
        let runtime = backend.runtime.as_ref().unwrap();
        let commit = runtime.block_on(commit_sign_in(
            1,
            r#"{"refresh_token":"cancelled"}"#.into(),
            &ctx,
        ));
        assert_eq!(commit, Some(Ok(())));
        assert!(auth_path.exists());

        backend.cancel_sign_in(1, 2);
        // An immediate retry changes gate.active to 3; cleanup must STILL
        // delete the cancelled session file before Drop returns.
        backend.start_sign_in(3);
        drop(backend);
        assert!(
            !auth_path.exists(),
            "cancelled commit must be removed even after immediate retry and drop"
        );
    }

    #[test]
    fn cancelling_a_replacement_sign_in_restores_the_previous_session() {
        let dir = TestDir::new("cancel-restore");
        let auth_path = dir.0.join("cache").join("auth.json");
        let prior = r#"{"oauth_token":{"access_token":"a1","refresh_token":"ref-prior"}}"#;
        let replacement = r#"{"oauth_token":{"access_token":"b1","refresh_token":"ref-new"}}"#;
        write_file_atomic(&auth_path, prior, true).unwrap();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let backend = Backend::with(
            rt,
            OnceLock::from(Err("offline".into())),
            auth_path.clone(),
            egui::Context::default(),
        );
        backend.auth_gate.lock().unwrap().active = 2;
        let ctx = backend.auth_context();
        let runtime = backend.runtime.as_ref().unwrap();
        let commit = runtime.block_on(commit_sign_in(2, replacement.into(), &ctx));
        assert_eq!(commit, Some(Ok(())));
        assert_eq!(fs::read_to_string(&auth_path).unwrap(), replacement);

        // Cancel before the UI accepts the replacement: prior session returns.
        backend.cancel_sign_in(2, 3);
        drop(backend);
        assert_eq!(fs::read_to_string(&auth_path).unwrap(), prior);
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
            let result = poll_and_commit_sign_in(
                1,
                Duration::from_millis(5),
                Duration::from_millis(40),
                &ctx,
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
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ctx, _rx) = test_auth_ctx(auth_path.clone(), 1);
            let result = poll_and_commit_sign_in(
                1,
                Duration::from_millis(1),
                Duration::from_secs(5),
                &ctx,
                || async { Ok(PollOutcome::SignedIn(r#"{"refresh_token":"ok"}"#.into())) },
            )
            .await;
            let err = result
                .expect("should report result")
                .expect_err("failed save must not succeed");
            assert!(err.contains("could not save your session"), "{err}");
            assert!(ctx.gate.lock().unwrap().unconfirmed.is_none());
        });
    }
}
