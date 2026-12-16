use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tauri::{Emitter, Manager};
use tardis::app::session_phase::{IllegalTransition, SessionInput, SessionPhase};
use tardis::transcription::LiveStop;

const SESSION_ALREADY_RUNNING_ERR: &str =
    "A live transcription session is already running. Stop it first.";
const NO_SESSION_RUNNING_ERR: &str = "No live transcription session is running.";

const MOCK_TRANSCRIPT: &str = "mock transcript: speech detected";
const MOCK_TRANSLATION: &str = "[mock es] mock transcript: speech detected";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum AppStatus {
    #[default]
    Idle,
    Listening,
    Stopped,
}

impl AppStatus {
    fn as_label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Listening => "Listening",
            Self::Stopped => "Stopped",
        }
    }
}

#[derive(Debug, Default)]
struct MockAppState {
    status: AppStatus,
}

impl MockAppState {
    fn start(&mut self) -> &'static str {
        self.status = AppStatus::Listening;
        self.status.as_label()
    }

    fn stop(&mut self) -> &'static str {
        self.status = AppStatus::Stopped;
        self.status.as_label()
    }

    fn status(&self) -> &'static str {
        self.status.as_label()
    }
}

/// Shared state for the active live transcription session.
///
/// Managed by Tauri as an [`Arc`] so the background worker thread
/// can hold its own clone and apply [`SessionInput::WorkerExited`] on
/// exit (success, error, or panic) without needing to round-trip
/// through the command handler.
///
/// **Lock order:** every path that touches both fields takes `phase` before
/// `stop_signal`. [`LiveSessionState::accept_stop`] holds `phase` while it
/// reads and clears the signal, so a worker exit and a new Start cannot
/// split the take from the transition. [`LiveSessionState::reset_session`]
/// drops `phase` before it takes the signal, and the other stop-signal
/// helpers hold `stop_signal` alone. Nothing takes `stop_signal` and then
/// waits for `phase`, so cleanup and `stop_live_transcription` cannot
/// deadlock.
///
/// Field-level rationale:
/// - `stop_signal: Mutex<Option<Arc<AtomicBool>>>` — the worker
///   polls this `AtomicBool` each tick. Holding the `Arc` (vs a
///   raw `bool`) lets the UI thread reach the same atomic from
///   `stop_live_transcription` while the worker reads it.
///   `Option` + clearing it on cleanup avoids stale-flag
///   confusion between sequential sessions.
/// - `phase: Mutex<SessionPhase>` — the session lifecycle that a
///   separate `is_running` bool used to encode.
///   [`SessionInput::StartAccepted`] takes the session slot and
///   [`SessionInput::WorkerExited`] releases it; every other pair is
///   an illegal transition. The non-terminal `Listening` status is
///   applied by [`emit_app_event`], while the terminal statuses stay
///   the worker exit's job, so a Start click on `stopped` cannot race
///   the old worker's teardown.
#[derive(Debug)]
pub struct LiveSessionState {
    stop_signal: Mutex<Option<Arc<AtomicBool>>>,
    phase: Mutex<SessionPhase>,
}

impl Default for LiveSessionState {
    fn default() -> Self {
        Self {
            stop_signal: Mutex::new(None),
            phase: Mutex::new(SessionPhase::starting_phase()),
        }
    }
}

impl LiveSessionState {
    /// Lock the phase field, recovering a poisoned mutex.
    ///
    /// Recovery keeps the behaviour the bool had: the field only ever
    /// holds a [`SessionPhase`], so a panic mid-transition cannot leave
    /// a half-updated value behind.
    fn lock_phase(&self) -> MutexGuard<'_, SessionPhase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The phase the session is in right now.
    ///
    /// Reads the same slot [`LiveSessionState::apply`] writes, so the
    /// re-entry guard and [`current_phase_label`] cannot disagree.
    fn phase(&self) -> SessionPhase {
        *self.lock_phase()
    }

    /// Returns `true` while a session owns the microphone slot.
    ///
    /// [`SessionPhase::Starting`] counts: the worker exists from the
    /// accepted start, before the runner reports listening.
    pub fn is_session_running(&self) -> bool {
        self.phase() != SessionPhase::Idle
    }

    /// Apply one lifecycle input to the stored phase.
    ///
    /// An illegal transition leaves the phase untouched and reports it,
    /// so a second Start while one owns the slot is a no-op plus
    /// [`SESSION_ALREADY_RUNNING_ERR`] at the call site. Tolerates a
    /// poisoned mutex by recovering the inner value.
    pub fn apply(&self, input: SessionInput) -> Result<(), IllegalTransition> {
        let mut phase = self.lock_phase();
        *phase = phase.apply(input)?;
        Ok(())
    }

    /// Take the active stop signal and record an accepted stop as one
    /// synchronized step.
    ///
    /// Holds the phase lock while it reads and clears `stop_signal`, so a
    /// worker exit and a new Start cannot interleave between the two and
    /// hand this Stop to the next session. Every path takes the two locks
    /// in the same `phase` -> `stop_signal` order, so this cannot deadlock.
    /// Returns `None`, and leaves the phase and signal untouched, when no
    /// live session owns a signal.
    pub fn accept_stop(&self) -> Option<Arc<AtomicBool>> {
        let mut phase = self.lock_phase();
        let signal = {
            let guard = self
                .stop_signal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(guard.as_ref()?)
        };
        let next = phase.apply(SessionInput::StopAccepted).ok()?;
        *phase = next;
        *self
            .stop_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        signal.store(true, Ordering::Relaxed);
        Some(signal)
    }

    /// Store the worker's `Arc<AtomicBool>` so the
    /// `stop_live_transcription` command can reach it.
    pub fn store_stop_signal(&self, signal: Arc<AtomicBool>) {
        *self
            .stop_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(signal);
    }

    /// Take the `Arc<AtomicBool>` (if any), leaving `None` in its
    /// place. Returned so the caller can flip it.
    pub fn take_stop_signal(&self) -> Option<Arc<AtomicBool>> {
        self.stop_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// Return the session to [`SessionPhase::Idle`] and drop the stop
    /// signal. Invoked by [`SessionCleanupGuard`] when the worker thread
    /// exits for any reason (return, error, or panic).
    ///
    /// `WorkerExited` is legal from every phase, so the transition cannot
    /// fail; it happens before the signal is cleared, and the phase lock is
    /// already released by then (see the lock order above).
    pub fn reset_session(&self) {
        let _ = self.apply(SessionInput::WorkerExited);
        let _ = self.take_stop_signal();
    }
}

fn lock_state<'a>(state: &'a tauri::State<'_, Mutex<MockAppState>>) -> MutexGuard<'a, MockAppState> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// ===== New live transcription commands ====================================

/// RAII guard that returns a [`LiveSessionState`] to “idle” when
/// the worker thread exits, **including via panic**.
///
/// The guard holds an [`Arc<LiveSessionState>`] (cloned from the
/// Tauri managed state) and runs [`LiveSessionState::reset_session`]
/// in its [`Drop`] impl: it applies [`SessionInput::WorkerExited`]
/// and clears the stop signal. Because [`Drop`] always runs on scope
/// exit (normal return, `Err`, or unwind), the session state cannot be
/// left in a stuck “running” state even if the worker panics inside
/// the capture loop or the provider closure.
///
/// `reset_session` takes the two locks one after the other, and no path
/// takes `stop_signal` before `phase`, so this path cannot deadlock with
/// a concurrent `stop_live_transcription` call.
struct SessionCleanupGuard(Arc<LiveSessionState>);

impl Drop for SessionCleanupGuard {
    fn drop(&mut self) {
        self.0.reset_session();
    }
}

/// Restrict a history file written by a release that stored it at
/// `output/history.jsonl` relative to the working directory.
///
/// The old location was never recorded, so this can only find the file when
/// the shell starts from the same directory as the old release did. The
/// content is never moved or deleted; only its mode changes. A symlink or a
/// non-regular file is left alone, because the target may not be ours.
fn restrict_legacy_history(working_dir: &Path) -> std::io::Result<Option<PathBuf>> {
    let path = working_dir.join("output").join("history.jsonl");
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(None);
    }
    tardis::private_fs::restrict_private_file(&path)?;
    Ok(Some(path))
}

/// Where the desktop shell writes the artefacts a live session produces.
///
/// Both paths sit under the OS per-user app-data directory Tauri resolves
/// from the bundle identifier, so a packaged app never depends on its
/// working directory. The CLI keeps its relative `output/...` paths: a
/// developer checkout is writable by definition. The history writer keeps
/// the directory `0700`, and the runner creates `live_chunks` the same way,
/// so the history and the WAVs stay owner-only.
#[derive(Debug)]
pub(crate) struct SessionPaths {
    pub(crate) live_chunks_dir: PathBuf,
    pub(crate) history_path: PathBuf,
}

/// Resolve one live session's writable paths from the app-data directory.
pub(crate) fn session_paths(app_data_dir: &Path) -> SessionPaths {
    SessionPaths {
        live_chunks_dir: app_data_dir.join("live_chunks"),
        history_path: app_data_dir.join("history.jsonl"),
    }
}

/// Persist one backend event, keep the session phase in step, then emit it
/// to the frontend.
///
/// Order matters: anything the user can already see is already on disk, and
/// a non-terminal status updates the phase slot before the payload reaches
/// the UI, so [`get_session_phase`] reports the running phase. Terminal
/// statuses deliberately leave the slot alone: [`SessionCleanupGuard`] owns
/// the return to `Idle`, which keeps a Start click on the `stopped` event
/// from starting a new worker before the old one has exited. Infallible on
/// purpose: [`append_history`] reports its own failures and must not swallow
/// the event, and an emit failure on the worker thread has no recovery path.
///
/// `history_path` comes from [`session_paths`] and never points inside the
/// working directory: a packaged app can start anywhere.
fn emit_app_event(
    app: &tauri::AppHandle,
    session: &LiveSessionState,
    history_path: &Path,
    event: &tardis::app::events::AppEvent,
) {
    use tardis::app::events::AppEvent;

    append_history(event, history_path);
    if let AppEvent::StatusChanged(status) = event
        && status_updates_phase(*status)
    {
        // Listening is always legal (`apply_status` covers every phase).
        let _ = session.apply(SessionInput::Status(*status));
    }
    let _ = app.emit(
        "app-event",
        tardis::app::ui_events::app_event_to_ui_event(event),
    );
}

/// Whether a status event advances the phase slot while the worker lives.
///
/// Only the non-terminal `Listening` status does. A terminal status carries
/// its final phase on the event, but the slot stays with the worker until
/// [`SessionCleanupGuard`] runs, so a Start click on `stopped` cannot race
/// the old worker's teardown.
fn status_updates_phase(status: tardis::app::events::AppStatus) -> bool {
    matches!(status, tardis::app::events::AppStatus::Listening)
}

/// Lowercase phase label the UI renders, read from the live session slot.
///
/// This is the body of [`get_session_phase`], split out so the Tauri
/// wrapper stays a one-line adapter and the label mapping is unit-tested.
fn current_phase_label(session: &LiveSessionState) -> String {
    session.phase().as_label().to_lowercase()
}

/// The extra events the worker emits once the runner call has resolved.
///
/// `None` is the runner's success path, which emits
/// `StatusChanged(Stopped)` itself: adding nothing there is what keeps a
/// session at exactly one terminal event. `Some(message)` is a failure,
/// either before capture started (microphone or player set-up) or inside
/// the loop; that path emitted at most a per-chunk `error` and no terminal
/// status, so the worker owes the user the top-level error and then the
/// `stopped` that re-enables Start.
fn worker_exit_events(error: Option<String>) -> Vec<tardis::app::events::AppEvent> {
    use tardis::app::events::{AppErrorEvent, AppEvent, AppStatus};

    error
        .map(|message| {
            vec![
                AppEvent::Error(AppErrorEvent { message }),
                AppEvent::StatusChanged(AppStatus::Stopped),
            ]
        })
        .unwrap_or_default()
}

/// Start a live transcription session in the background.
///
/// Spawns a thread that captures audio from the default microphone,
/// routes each speech-like chunk through the selected provider, and
/// emits `app-event` Tauri events to the frontend for every
/// [`tardis::app::events::AppEvent`] produced.
///
/// **Default provider is `"mock-local"` (no Docker required).** Pass
/// `"local-whisper"` to use the self-hosted faster-whisper server.
///
/// **Re-entry safety:** if a session is already running this command
/// returns [`SESSION_ALREADY_RUNNING_ERR`]. The state is registered
/// with Tauri as `Arc<LiveSessionState>` so the worker thread holds
/// its own clone and applies [`SessionInput::WorkerExited`] on exit
/// (success, error, or panic) via [`SessionCleanupGuard`]. Once the
/// guard fires, the user can call `start_live_transcription` again
/// without first calling `stop_live_transcription`.
///
/// **Validation order:** the provider name is validated **before**
/// any state mutation, so an unknown provider does **not** take the
/// session slot and strand the app in an unrecoverable state.
///
/// **File paths:** per-utterance WAVs and the session history are written
/// under the OS per-user app-data directory, resolved before the slot is
/// taken (see [`session_paths`]). A packaged app launched from a read-only
/// or unrelated working directory therefore never fails creating them.
///
/// **History privacy:** the app-data directory is created `0700` before the
/// slot is taken, and the history writer keeps the file `0600`, so
/// transcripts never depend on the working directory or the umask.
#[tauri::command]
fn start_live_transcription(
    app: tauri::AppHandle,
    session: tauri::State<'_, Arc<LiveSessionState>>,
    config: Option<tardis::app::config::AppRuntimeConfig>,
) -> Result<String, String> {
    let session: Arc<LiveSessionState> = session.inner().clone();

    // 1. Build + normalize + validate the config BEFORE touching
    //    any state. If validation fails, return early and leave
    //    the phase untouched. The UI sends a config it built
    //    from the settings panel; on `None` we fall back to
    //    `AppRuntimeConfig::default()` so old frontends (or CLI
    //    smoke tests calling the same command) keep working.
    let config =
        tardis::app::config::normalize_runtime_config(config.unwrap_or_default());
    tardis::app::config::validate_runtime_config(&config).map_err(|e| e.to_string())?;

    // 1b. Resolve and lock down the per-user app-data directory before
    //     taking the slot. A packaged app can run from a read-only or
    //     unrelated working directory, so nothing the session writes may be
    //     relative to it, and a session that cannot keep its transcripts
    //     private must not start listening.
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Could not resolve app data dir: {e}"))?;
    tardis::private_fs::create_private_dir(&app_data_dir).map_err(|e| {
        format!(
            "Could not prepare private app data dir {}: {e}",
            app_data_dir.display()
        )
    })?;
    let paths = session_paths(&app_data_dir);
    let worker_exe = std::env::current_exe()
        .map_err(|e| format!("Could not locate the live transcription worker: {e}"))?;

    // 1c. A history file written by an older release sits at
    //     `output/history.jsonl` under the directory that run used. The old
    //     path was never recorded, so this only finds it when the shell
    //     starts from that same directory. It is tightened in place and
    //     never moved: losing old records would be worse than leaving them.
    if let Ok(working_dir) = std::env::current_dir() {
        match restrict_legacy_history(&working_dir) {
            Ok(Some(path)) => eprintln!(
                "history: restricted legacy history file {} to the owner",
                path.display()
            ),
            Ok(None) => {}
            Err(e) => eprintln!("history: could not restrict legacy history file: {e}"),
        }
    }

    // 2. Take the session slot. The transition is legal only from
    //    `Idle`, which is what makes a double Start return the
    //    documented error without a second boolean to keep in sync.
    if session.apply(SessionInput::StartAccepted).is_err() {
        return Err(SESSION_ALREADY_RUNNING_ERR.to_string());
    }

    // 3. Allocate a fresh stop signal and store it.
    let stop_signal = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_signal);
    session.store_stop_signal(Arc::clone(&stop_signal));

    // 4. Spawn the worker. The cleanup guard resets state when
    //    the closure (or anything it awaits) returns OR panics.
    let app_clone = app.clone();
    let provider_label = config.transcription_provider.clone();
    let config_clone = config.clone();
    let session_for_cleanup = Arc::clone(&session);
    let session_for_events = Arc::clone(&session);
    let session_for_exit = Arc::clone(&session);
    let live_chunks_dir = paths.live_chunks_dir;
    let history_for_events = paths.history_path.clone();
    let history_for_exit = paths.history_path;

    // We use `Builder::spawn` (rather than `std::thread::spawn`)
    // because `Builder::spawn` returns `io::Result<JoinHandle<T>>`,
    // which lets us free the session slot and `stop_signal` if the
    // OS refuses to create the thread (resource limits, etc.). Plain
    // `std::thread::spawn` would instead panic in the parent thread
    // on the same condition, leaving the phase stuck in `Starting`
    // forever and stranding every subsequent Start behind a guard
    // that never runs.
    //
    // `.name(...)` lets crash dumps and `ps -L` listings show a
    // recognisable thread identity; cheap insurance.
    std::thread::Builder::new()
        .name("tardis-live-transcription-worker".to_string())
        .spawn(move || {
            // Held for the entire worker lifetime. When this scope
            // exits (normally or via panic), `Drop` resets the shared
            // session state so the next `start_live_transcription`
            // call is not blocked.
            let _cleanup = SessionCleanupGuard(session_for_cleanup);

            let result = tardis::transcription::live_local::run_live_local_transcription_with_config_and_events(
                config_clone,
                &live_chunks_dir,
                None, // None => run until stop signal is set
                Some(LiveStop {
                    signal: &stop_clone,
                    worker_exe: &worker_exe,
                }),
                move |event| {
                    emit_app_event(
                        &app_clone,
                        &session_for_events,
                        &history_for_events,
                        &event,
                    )
                },
            );

            // The runner emits `stopped` itself on its success path, so a
            // clean exit pins nothing here and a session sees exactly one
            // terminal event. A failed one has emitted no terminal status at
            // all, and the UI unlocks Start only on `stopped`.
            let error = result
                .err()
                .map(|e| format!("Live transcription failed: {e}"));
            for event in worker_exit_events(error) {
                emit_app_event(&app, &session_for_exit, &history_for_exit, &event);
            }
        })
        // Spawn-failure rollback: if thread creation fails the
        // cleanup-guard never gets to fire (the closure never
        // started), so we must free the session slot and clear
        // `stop_signal` ourselves before returning the error to the
        // frontend.
        .map_err(|e| {
            session.reset_session();
            format!("Failed to spawn live transcription worker thread: {e}")
        })?;

    // Slightly more informative than the spec's literal "started"
    // so the UI / CLI logs can tell at a glance which provider was
    // loaded. The frontend only logs this string; no contract
    // depends on the exact wording.
    Ok(format!("started with provider {provider_label}"))
}

/// Signal the active live transcription session to stop.
///
/// Takes the `Arc<AtomicBool>` from [`LiveSessionState`], flips it
/// to `true`, and returns `"stopping"`. The worker polls the flag
/// each tick; on noticing it, the runner returns and the
/// [`SessionCleanupGuard`] then applies [`SessionInput::WorkerExited`]
/// (phase back to `Idle`) and clears `stop_signal` so a subsequent
/// `start_live_transcription` can succeed.
///
/// The take and the [`SessionInput::StopAccepted`] transition are one
/// [`LiveSessionState::accept_stop`] call, so a stop cannot be split by a
/// worker exit and a new Start and land on the next session.
///
/// **Cancellation semantics:** Stop discards pending audio and terminates
/// the child handling an in-flight `local-whisper` request. This closes
/// the client connection without waiting for the transcription deadline;
/// the server may still finish inference. Processing, synthesis and
/// playback already in progress are not cancelled by this flag.
///
/// **Keeps the session slot taken.** The worker is still tearing down
/// CPAL resources when `stop` returns, so the phase moves to
/// [`SessionPhase::Stopping`] and stays there until
/// [`SessionCleanupGuard`] applies [`SessionInput::WorkerExited`].
/// Releasing the slot here would race a fast Start->Stop->Start cycle,
/// where the new worker could grab the microphone while the old one is
/// still releasing it.
#[tauri::command]
fn stop_live_transcription(
    session: tauri::State<'_, Arc<LiveSessionState>>,
) -> Result<String, String> {
    let session: Arc<LiveSessionState> = session.inner().clone();
    match session.accept_stop() {
        Some(_) => Ok("stopping".to_string()),
        None => Err(NO_SESSION_RUNNING_ERR.to_string()),
    }
}

/// Return the live session's current phase as the lowercase label the UI
/// renders (`"idle"`, `"starting"`, `"listening"`, or `"stopping"`).
///
/// The UI can resync from this command instead of replaying command
/// outcomes, which lose the race when a terminal event lands before
/// Start's invoke resolves. It reads the same [`LiveSessionState`] slot
/// the worker and [`emit_app_event`] write.
///
/// **Terminal precedence:** the worker owns the slot until its thread
/// exits, so during teardown this reports `"starting"` or `"listening"`
/// (or `"stopping"` after a Stop) even though the trailing `stopped`
/// event already carries `"idle"`. After a terminal event the UI draws
/// the event's phase; this command reports `"idle"` once cleanup
/// finishes.
#[tauri::command]
fn get_session_phase(session: tauri::State<'_, Arc<LiveSessionState>>) -> String {
    current_phase_label(session.inner())
}

/// List the input devices the host reports, for the settings selector.
///
/// Each entry carries a stable `id` (what the frontend persists in
/// `runtime.json`, resolved back through `cpal`'s `Host::device_by_id`) and a
/// human `name` (what the dropdown shows). Touches CPAL, so it is not
/// unit-tested (DEVELOPMENT_RULES rule 2); the parsing and fallback rules it
/// stands on live in [`tardis::audio::capture`] and are covered there.
#[tauri::command]
fn list_input_devices() -> Result<Vec<tardis::audio::capture::InputDeviceInfo>, String> {
    tardis::audio::capture::list_input_devices().map_err(|e| e.to_string())
}

/// Return the list of supported transcription provider names.
///
/// Pure: no I/O, no state access. Used by the frontend to
/// populate the provider selector. Strings are sourced from
/// [`tardis::app::config::supported_transcription_providers`]
/// (kept in lockstep with `start_live_transcription`'s
/// validator) so adding a new provider requires editing exactly
/// one place.
#[tauri::command]
fn get_supported_transcription_providers() -> Vec<String> {
    tardis::app::config::supported_transcription_providers()
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Return the backend's list of supported process-stage names (`mock`,
/// `llm`). Mirrors [`get_supported_transcription_providers`] so the
/// settings panel rebuilds both dropdowns from one source of truth.
#[tauri::command]
fn get_supported_processor_providers() -> Vec<String> {
    tardis::app::config::supported_processor_providers()
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Return the default [`tardis::app::config::AppRuntimeConfig`]
/// the UI should pre-populate the settings panel with on first
/// load.
///
/// Pure: no I/O, no state access. The defaults are sourced from
/// centralised [`tardis::config`] constants so the frontend and
/// the Tauri command agree on the same starting point without
/// the UI duplicating constant values. The frontend is expected
/// to clone + mutate this for the session; the backend
/// re-validates any field the user changes before starting a
/// session.
#[tauri::command]
fn get_default_runtime_config() -> tardis::app::config::AppRuntimeConfig {
    tardis::app::config::AppRuntimeConfig::default()
}

/// Load the persisted [`tardis::app::config::AppRuntimeConfig`]
/// from `<OS config dir>/<tardis::runtime.json>`.
///
/// Resolution paths per platform (handled by Tauri's
/// [`tauri::Manager::path`]):
/// - **Linux**: `$XDG_CONFIG_HOME/tardis/runtime.json` (or
///   `~/.config/tardis/runtime.json`).
/// - **macOS**: `~/Library/Application Support/tardis/runtime.json`.
/// - **Windows**: `%APPDATA%\tardis\runtime.json`.
///
/// **First-run behavior:** if the file does not exist, returns
/// [`AppRuntimeConfig::default`] so the UI falls back to the
/// same defaults [`get_default_runtime_config`] returns. A
/// corrupt or out-of-bounds file surfaces the underlying
/// [`tardis::app::settings_store::SettingsStoreError`] as a
/// user-facing string. The command does **not** delete a corrupt
/// file; the next `save_runtime_settings` call overwrites it.
#[tauri::command]
fn load_runtime_settings(
    app: tauri::AppHandle,
) -> Result<tardis::app::config::AppRuntimeConfig, String> {
    let base_dir = app
        .path()
        .config_dir()
        .map_err(|e| format!("Could not resolve OS config dir: {e}"))?;
    let path = tardis::app::settings_store::settings_file_path(&base_dir);
    tardis::app::settings_store::load_from_path_or_default(&path)
        .map_err(|e| e.to_string())
}

/// Persist the [`tardis::app::config::AppRuntimeConfig`] to
/// `<OS config dir>/<tardis>/runtime.json`. Normalizes and
/// validates the input before writing; an invalid config is
/// returned as `Err` **without** touching the disk.
///
/// The write is **atomic** (write-then-rename via
/// [`tardis::app::settings_store::save_to_path`]) so a crash
/// mid-write either leaves the previous file untouched or
/// replaces it cleanly. The parent `<OS config dir>/<tardis>/`
/// directory is auto-created on first save.
///
/// Called by the frontend on every settings-input change so the
/// user's selections survive Tauri shell restarts.
#[tauri::command]
fn save_runtime_settings(
    app: tauri::AppHandle,
    config: tardis::app::config::AppRuntimeConfig,
) -> Result<(), String> {
    let config = tardis::app::config::normalize_runtime_config(config);
    tardis::app::config::validate_runtime_config(&config).map_err(|e| e.to_string())?;
    let base_dir = app
        .path()
        .config_dir()
        .map_err(|e| format!("Could not resolve OS config dir: {e}"))?;
    let path = tardis::app::settings_store::settings_file_path(&base_dir);
    tardis::app::settings_store::save_to_path(&path, &config)
        .map_err(|e| e.to_string())
}

// ===== Existing mock / file-transcribe commands ===========================

#[tauri::command]
fn get_app_status(state: tauri::State<'_, Mutex<MockAppState>>) -> String {
    lock_state(&state).status().to_string()
}

#[tauri::command]
fn start_mock_listening(state: tauri::State<'_, Mutex<MockAppState>>) -> String {
    lock_state(&state).start().to_string()
}

#[tauri::command]
fn stop_mock_listening(state: tauri::State<'_, Mutex<MockAppState>>) -> String {
    lock_state(&state).stop().to_string()
}

#[tauri::command]
fn get_mock_transcript() -> String {
    MOCK_TRANSCRIPT.to_string()
}

#[tauri::command]
fn get_mock_translation() -> String {
    MOCK_TRANSLATION.to_string()
}

// ===== Pure helpers =======================================================
//
// Both helpers are pure (no FS, no HTTP, no Tauri state) so they can
// be unit-tested in isolation. They sit next to the Tauri command
// they back because at this stage the file is still small and
// avoiding premature modularization keeps the integration
// discoverable. If a second Tauri file-writing or HTTP-backing
// command lands, lift these into a dedicated module.

/// Validate a user-supplied WAV file path before it reaches the
/// provider.
///
/// Returns the trimmed input on success. Rejects empty or
/// whitespace-only inputs with a user-facing error string. Does NOT
/// check whether the file actually exists on disk; the provider's
/// own `path.is_file()` check surfaces the file-not-found case with
/// a more specific message ("WAV file does not exist: <path>").
///
/// Pure: no FS or HTTP access.
pub fn validate_wav_path_input(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Please enter a WAV file path.".to_string());
    }
    Ok(trimmed.to_string())
}

/// Map a `LocalWhisperClient` anyhow error string into a more
/// user-facing message while preserving the underlying detail
/// (provider URL, HTTP status, response body).
///
/// The provider's error strings
/// ([`tardis::transcription::local_whisper::LocalWhisperClient::transcribe_wav_file`])
/// are stable and matched by keyword:
///
/// | Keyword(s)                          | Branded message prefix                     |
/// |-------------------------------------|--------------------------------------------|
/// | `"does not exist"`                  | `"WAV file not found."`                    |
/// | `"sending POST"` + `"docker"`       | `"Could not reach the local faster-whisper server."` |
/// | `"returned status"`                 | `"Server rejected the WAV."`               |
/// | `"missing"` + `"text"`              | `"Server response had no transcript text."` |
/// | `"not a string"`                    | `"Server response format was unexpected."` |
/// | anything else                       | `"Transcription failed."`                  |
///
/// Pure: operates on a string. Matching is case-insensitive.
pub fn normalize_local_transcription_error(error: &str) -> String {
    let lower = error.to_lowercase();

    if lower.contains("does not exist") {
        return format!("WAV file not found. ({})", error);
    }
    if lower.contains("sending post") && lower.contains("docker") {
        return format!(
            "Could not reach the local faster-whisper server. ({})",
            error
        );
    }
    if lower.contains("returned status") {
        return format!("Server rejected the WAV. ({})", error);
    }
    if lower.contains("missing") && lower.contains("text") {
        return format!("Server response had no transcript text. ({})", error);
    }
    if lower.contains("not a string") {
        return format!("Server response format was unexpected. ({})", error);
    }

    format!("Transcription failed. ({})", error)
}

// ===== Tauri command ======================================================

/// Transcribe a WAV file on disk through the existing local
/// faster-whisper provider, then return the plaintext transcript.
///
/// Implementation deliberately delegates to
/// [`tardis::transcription::build_provider`] so the same client
/// served by `cargo run -- local-transcribe-file` is reachable from
/// the UI without duplicating the HTTP layer. Provider, model, and
/// language all come from the centralised
/// [`tardis::config::LOCAL_WHISPER_*`] constants inside
/// [`ProviderKind::build`] for `local-whisper`.
///
/// The provider request can run for minutes on a CPU model, so the
/// command is `async` and runs the blocking client on Tauri's existing
/// blocking pool. A synchronous command would hold the window's main
/// thread for the whole request.
///
/// This is **file-based only**: no CPAL microphone capture is
/// started from the UI. The `start_mock_listening` /
/// `stop_mock_listening` commands remain a separate, mock-only
/// surface that does not touch audio hardware.
///
/// Error mapping for the UI hides provider internal wording behind
/// [`normalize_local_transcription_error`] while preserving the
/// original error string in parentheses for diagnosing Docker /
/// format / server issues.
#[tauri::command]
async fn transcribe_wav_file_local(file_path: String) -> Result<String, String> {
    let valid_path = validate_wav_path_input(&file_path)?;
    tauri::async_runtime::spawn_blocking(move || {
        let provider = tardis::transcription::build_provider("local-whisper")
            .map_err(|e| normalize_local_transcription_error(&e.to_string()))?;
        provider
            .transcribe(&valid_path, None)
            .map_err(|e| normalize_local_transcription_error(&e.to_string()))?
            .ok_or_else(|| "Transcription cancelled.".to_string())
    })
    .await
    .map_err(|e| format!("file transcription task failed: {e}"))?
}

/// Current wall-clock time as Unix epoch milliseconds.
///
/// The history stores epoch milliseconds rather than a formatted string so
/// the file stays timezone-free and sortable; the UI renders the local time
/// from the same instant.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Append one record to `path`, creating the file (and its directory) on
/// first use.
///
/// The history holds transcripts and rendered replies, so both the parent
/// directory and the file are created owner-only (see
/// [`tardis::private_fs`]). A directory or file left world-readable by an
/// older release is tightened on the next append.
///
/// Two failure modes matter here, because this is the only write that
/// happens during a live session:
///
/// - A previous crash or a full disk can leave an **unterminated** object at
///   the end of the file. It is dropped before appending, so the new record
///   starts on its own line instead of fusing with the fragment.
/// - If this write itself stops halfway, the bytes it wrote are rolled back.
///   The next append then starts where this one began instead of after a
///   half-written object.
fn append_record_to(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tardis::private_fs::create_private_dir(parent)?;
    }
    let mut file = tardis::private_fs::open_private_append(path)?;
    repair_partial_tail(&mut file)?;
    let start = file.metadata()?.len();
    if let Err(e) = file.write_all(line.as_bytes()) {
        let _ = file.set_len(start);
        return Err(e);
    }
    Ok(())
}

/// Truncate an unterminated trailing record, if there is one.
///
/// Every record `format_record` writes ends in `\n`, so "no trailing
/// newline" is exactly "the last write did not finish". Walks backwards in
/// blocks rather than reading the whole file: history files get long, and
/// this runs on every append.
fn repair_partial_tail(file: &mut std::fs::File) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let mut end = file.metadata()?.len();
    if end == 0 {
        return Ok(());
    }
    let mut block = [0u8; 512];
    while end > 0 {
        let size = end.min(block.len() as u64);
        let start = end - size;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut block[..size as usize])?;
        if let Some(pos) = block[..size as usize].iter().rposition(|b| *b == b'\n') {
            let keep = start + pos as u64 + 1;
            if keep != file.metadata()?.len() {
                file.set_len(keep)?;
            }
            return Ok(());
        }
        end = start;
    }
    // No newline anywhere: the file is one broken record.
    file.set_len(0)
}

/// Record one stage output in the append-only history file.
///
/// Transcripts and rendered outputs go to the same file, in the order they
/// happened, tagged with `kind` so either can be filtered out.
///
/// Deliberately infallible from the caller's point of view: a read-only
/// working directory, a full disk, or a serialization failure must not take
/// a running session down, so the problem is reported on stderr and the
/// session continues. Empty text is skipped rather than padded into the
/// file, and every other event kind is ignored.
///
/// `path` is the private per-user history file resolved by [`session_paths`],
/// never a working-directory relative path.
fn append_history(event: &tardis::app::events::AppEvent, path: &std::path::Path) {
    use tardis::app::events::AppEvent;
    use tardis::app::history::{format_record, is_recordable, HistoryRecord};

    let at_ms = now_ms();
    let record = match event {
        AppEvent::Transcript(t) if is_recordable(&t.text) => HistoryRecord::Transcript {
            at_ms,
            text: &t.text,
            duration_ms: t.duration_ms,
            provider: &t.provider,
        },
        AppEvent::Output(o) if is_recordable(&o.text) => HistoryRecord::Output {
            at_ms,
            text: &o.text,
            source_language: &o.source_language,
            target_language: &o.target_language,
            output_kind: o.kind.as_label(),
        },
        _ => return,
    };

    let line = match format_record(&record) {
        Ok(line) => line,
        Err(e) => {
            eprintln!("history: could not format record: {e}");
            return;
        }
    };

    if let Err(e) = append_record_to(path, &line) {
        eprintln!("history: could not append to {}: {e}", path.display());
    }
}

// ===== Crash diagnostics ===================================================

/// `<OS config dir>/tardis/panic.log`, next to `runtime.json`.
pub(crate) fn panic_log_path(base_dir: &Path) -> PathBuf {
    tardis::app::settings_store::settings_file_path(base_dir).with_file_name("panic.log")
}

/// One panic record: when, where, what, and the backtrace.
pub(crate) fn format_panic_record(
    timestamp_secs: u64,
    location: &str,
    payload: &str,
    backtrace: &str,
) -> String {
    format!("=== panic at {timestamp_secs} ({location}) ===\n{payload}\n{backtrace}\n")
}

fn append_record(path: &Path, record: &str) {
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        eprintln!("crash log: could not create {}: {e}", parent.display());
        return;
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        Ok(mut file) => {
            if let Err(e) = writeln!(file, "{record}") {
                eprintln!("crash log: could not write {}: {e}", path.display());
            }
            let _ = file.flush();
        }
        Err(e) => eprintln!("crash log: could not open {}: {e}", path.display()),
    }
}

/// Log every panic (location, message and backtrace) to stderr and to
/// `<config dir>/tardis/panic.log`.
///
/// The shell has no other crash trail: launched from Finder its stderr goes
/// nowhere, so a "the window disappeared" report leaves nothing behind. The
/// backtrace is captured with `Backtrace::force_capture`, which ignores
/// `RUST_BACKTRACE=0`, and the process still exits as it would have. This
/// only observes the panic, it does not swallow it.
fn install_panic_logger(path: PathBuf) {
    let started = timestamp_secs();
    append_record(
        &path,
        &format!(
            "=== shell started at {started} (pid {}) ===",
            std::process::id()
        ),
    );

    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let backtrace = format!("{:?}", std::backtrace::Backtrace::force_capture());
        let record = format_panic_record(timestamp_secs(), &location, &payload, &backtrace);
        // Keep the default behaviour on stderr so a terminal launch still
        // shows the panic immediately.
        eprintln!("{record}");
        append_record(&path, &record);
    }));
}

fn timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            // Installed before any worker thread starts, so a panic during a
            // live session (the usual suspect) is captured, not lost.
            if let Ok(base_dir) = app.path().config_dir() {
                install_panic_logger(panic_log_path(&base_dir));
            }
            Ok(())
        })
        .manage(Mutex::new(MockAppState::default()))
        // LiveSessionState is registered as `Arc<...>` (not
        // `Mutex<...>`) so the worker thread spawned by
        // `start_live_transcription` can hold its own clone of the
        // `Arc` and reset the inner mutex fields on exit (success,
        // error, or panic) via the `SessionCleanupGuard`
        // RAII guard. Each field already has its own `Mutex`, so
        // an outer lock is not needed.
        //
        // Intentionally nested Arc: Tauri wraps managed state in
        // an internal `Arc<T>` already; explicitly wrapping in
        // another `Arc` here lets the worker thread hold a clone
        // that outlives the command's `tauri::State` borrow. The
        // clone count is also cheaper than threading `&self`
        // through a long-lived worker closure.
        .manage(Arc::new(LiveSessionState::default()))
        .invoke_handler(tauri::generate_handler![
            get_app_status,
            start_mock_listening,
            stop_mock_listening,
            get_mock_transcript,
            get_mock_translation,
            transcribe_wav_file_local,
            start_live_transcription,
            stop_live_transcription,
            get_session_phase,
            get_supported_transcription_providers,
            list_input_devices,
            get_supported_processor_providers,
            get_default_runtime_config,
            load_runtime_settings,
            save_runtime_settings,
        ])
        .run(tauri::generate_context!())
        .expect("error while running TARDIS UI shell");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_paths_live_under_the_app_data_dir() {
        let base = Path::new("/tmp/tardis-app-data");
        let paths = session_paths(base);
        assert_eq!(paths.live_chunks_dir, base.join("live_chunks"));
        assert_eq!(paths.history_path, base.join("history.jsonl"));
    }

    #[test]
    fn panic_log_sits_next_to_runtime_json() {
        let path = panic_log_path(Path::new("/tmp/fake-config"));
        assert_eq!(
            path,
            PathBuf::from("/tmp/fake-config/tardis/panic.log")
        );
    }

    #[test]
    fn panic_record_carries_time_location_payload_and_backtrace() {
        let record = format_panic_record(
            1_700_000_000,
            "src/lib.rs:42:9",
            "called `Option::unwrap()` on a `None` value",
            "   0: tardis_ui_shell::start_live_transcription",
        );
        assert!(record.starts_with("=== panic at 1700000000 (src/lib.rs:42:9) ==="));
        assert!(record.contains("Option::unwrap"));
        assert!(record.contains("start_live_transcription"));
        assert!(record.ends_with("\n"));
    }

    #[test]
    fn panic_hook_writes_the_backtrace_to_the_log() {
        // Note: the panic hook is process-global, so this test leaves it
        // installed. It only observes panics (the default stderr print is
        // preserved), so other tests are unaffected.
        let dir = std::env::temp_dir().join(format!("tardis-hook-{}", std::process::id()));
        let path = panic_log_path(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        install_panic_logger(path.clone());
        let _ = std::panic::catch_unwind(|| panic!("boom from the test"));

        let contents = std::fs::read_to_string(&path).expect("panic log written");
        assert!(contents.contains("shell started"), "{contents}");
        assert!(contents.contains("boom from the test"), "{contents}");
        assert!(contents.contains("=== panic at"), "{contents}");
        assert!(contents.contains("lib.rs"), "backtrace frames: {contents}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_record_creates_the_log_and_appends() {
        let dir = std::env::temp_dir().join(format!("tardis-panic-{}", std::process::id()));
        let path = panic_log_path(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        append_record(&path, "first");
        append_record(&path, "second");

        let contents = std::fs::read_to_string(&path).expect("log written");
        assert_eq!(contents, "first\nsecond\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_status_is_idle() {
        assert_eq!(MockAppState::default().status(), "Idle");
    }

    #[test]
    fn start_transitions_to_listening() {
        let mut state = MockAppState::default();
        assert_eq!(state.start(), "Listening");
        assert_eq!(state.status(), "Listening");
    }

    #[test]
    fn stop_transitions_to_stopped() {
        let mut state = MockAppState::default();
        state.start();
        assert_eq!(state.stop(), "Stopped");
        assert_eq!(state.status(), "Stopped");
    }

    #[test]
    fn mock_outputs_match_contract() {
        assert_eq!(MOCK_TRANSCRIPT, "mock transcript: speech detected");
        assert_eq!(
            MOCK_TRANSLATION,
            "[mock es] mock transcript: speech detected"
        );
    }

    // ---- transcript history --------------------------------------------

    #[test]
    fn append_record_to_creates_the_directory_and_never_truncates() {
        // A session appends one line per utterance; a truncating writer would
        // silently leave only the last transcript of the day in the file.
        let dir = std::env::temp_dir().join(format!("tardis-history-test-{}", std::process::id()));
        let path = dir.join("nested").join("transcripts.jsonl");
        let _ = std::fs::remove_dir_all(&dir);

        append_record_to(&path, "{\"text\":\"one\"}\n").expect("first append");
        append_record_to(&path, "{\"text\":\"two\"}\n").expect("second append");

        let body = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(
            body.lines().count(),
            2,
            "both appends must survive: {body:?}"
        );
        assert!(body.starts_with("{\"text\":\"one\"}"), "got: {body:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_text_is_skipped_by_the_history() {
        // `append_history` filters on this; an empty provider reply must not
        // add a blank row per silent utterance.
        assert!(!tardis::app::history::is_recordable("  "));
    }

    #[test]
    fn append_record_to_drops_a_partial_tail_left_by_a_crash() {
        // A write that stopped halfway leaves an unterminated object. The
        // next append must not fuse with it: readers that skip malformed
        // lines would otherwise lose that record too.
        let dir = std::env::temp_dir().join(format!(
            "tardis-history-partial-{}",
            std::process::id()
        ));
        let path = dir.join("history.jsonl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        std::fs::write(&path, "{\"text\":\"one\"}\n{\"text\":\"half").expect("seed file");
        append_record_to(&path, "{\"text\":\"two\"}\n").expect("append after a partial write");

        let body = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(body, "{\"text\":\"one\"}\n{\"text\":\"two\"}\n", "got: {body:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_record_to_handles_a_file_with_no_newline_at_all() {
        let dir = std::env::temp_dir().join(format!(
            "tardis-history-nonl-{}",
            std::process::id()
        ));
        let path = dir.join("history.jsonl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        std::fs::write(&path, "{\"text\":\"trunc").expect("seed file");
        append_record_to(&path, "{\"text\":\"two\"}\n").expect("append after a broken file");

        let body = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(body, "{\"text\":\"two\"}\n", "got: {body:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_record_to_keeps_a_complete_file_untouched() {
        // The repair path must not cost bytes when the file is healthy.
        let dir = std::env::temp_dir().join(format!(
            "tardis-history-intact-{}",
            std::process::id()
        ));
        let path = dir.join("history.jsonl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        std::fs::write(&path, "{\"text\":\"one\"}\n").expect("seed file");
        append_record_to(&path, "{\"text\":\"two\"}\n").expect("append");

        let body = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(body, "{\"text\":\"one\"}\n{\"text\":\"two\"}\n", "got: {body:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn append_record_to_creates_owner_only_history() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "tardis-history-mode-{}",
            std::process::id()
        ));
        let path = session_paths(&dir).history_path;
        let _ = std::fs::remove_dir_all(&dir);

        append_record_to(&path, "{\"text\":\"one\"}\n").expect("append");

        let dir_mode = std::fs::metadata(&dir)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&path)
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "history directory must be owner-only");
        assert_eq!(file_mode, 0o600, "history file must be owner-only");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_history_is_tightened_in_place() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "tardis-legacy-history-{}",
            std::process::id()
        ));
        let path = dir.join("output").join("history.jsonl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create output");
        std::fs::write(&path, "{\"text\":\"old\"}\n").expect("seed file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("loosen");

        let restricted = restrict_legacy_history(&dir).expect("restrict");

        assert_eq!(restricted.as_deref(), Some(path.as_path()));
        let mode = std::fs::metadata(&path)
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "legacy history must be owner-only");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            "{\"text\":\"old\"}\n",
            "the file is tightened, not moved or truncated"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absent_legacy_history_is_not_an_error() {
        let dir = std::env::temp_dir().join(format!(
            "tardis-legacy-history-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        assert_eq!(
            restrict_legacy_history(&dir).expect("a missing file is fine"),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_history_symlink_is_left_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "tardis-legacy-history-link-{}",
            std::process::id()
        ));
        let output = dir.join("output");
        let target = dir.join("elsewhere.jsonl");
        let link = output.join("history.jsonl");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&output).expect("create output");
        std::fs::write(&target, "not ours\n").expect("seed target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).expect("loosen");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        assert_eq!(
            restrict_legacy_history(&dir).expect("a symlink is skipped"),
            None
        );
        let mode = std::fs::metadata(&target)
            .expect("target metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644, "the link target is not ours to change");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_records_transcripts_and_outputs_in_order_and_ignores_the_rest() {
        use tardis::app::events::{AppEvent, AppStatus, AppTranscriptEvent};
        use tardis::app::live_events::{build_output_event, build_speech_event, build_transcript_event};
        use tardis::processor::processor::{Output, OutputKind};

        let dir = std::env::temp_dir().join(format!("tardis-history-order-{}", std::process::id()));
        let path = dir.join("history.jsonl");
        let _ = std::fs::remove_dir_all(&dir);

        let events = [
            AppEvent::StatusChanged(AppStatus::Listening),
            build_transcript_event(
                1,
                "hello".into(),
                "mock-local".into(),
                true,
                4_320,
                tardis::app::config::AudioSource::Mic,
            )
            .expect("the microphone is a capture side"),
            build_output_event(
                1,
                &Output {
                    kind: OutputKind::Translate,
                    source_text: "hello".into(),
                    text: "hola".into(),
                    source_language: "en".into(),
                    target_language: "es".into(),
                    is_final: true,
                    blocked: None,
                },
            ),
            // Status and speech carry no text to record.
            build_speech_event(1, "hola".into(), "es".into(), 900, true),
            AppEvent::StatusChanged(AppStatus::Stopped),
        ];
        for event in &events {
            append_history(event, &path);
        }

        let body = std::fs::read_to_string(&path).expect("read back");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "only transcript + output: {body:?}");
        assert!(
            lines[0].starts_with("{\"kind\":\"transcript\""),
            "got: {}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("{\"kind\":\"output\""),
            "rendered output must be its own record: {}",
            lines[1]
        );

        // An empty provider reply adds nothing: no blank rows per silence.
        let silent = AppEvent::Transcript(AppTranscriptEvent {
            chunk_index: 2,
            text: "   ".into(),
            provider: "local-whisper".into(),
            is_final: true,
            duration_ms: 1_000,
            source: tardis::app::config::AudioSource::Mic,
            speaker: tardis::app::events::TranscriptSpeaker::You,
        });
        append_history(&silent, &path);
        let body = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(body.lines().count(), 2, "blank transcript was written: {body:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- validate_wav_path_input --------------------------------------

    #[test]
    fn validate_rejects_empty_string() {
        let err = validate_wav_path_input("").expect_err("empty path must be rejected");
        assert!(
            err.contains("WAV file path"),
            "expected 'WAV file path' hint in error, got: {err}"
        );
    }

    #[test]
    fn validate_rejects_whitespace_only() {
        // Any all-whitespace string (spaces, tabs, newlines) must be
        // rejected the same way as the empty string.
        for input in ["   ", "\t", "\n", " \t\n "] {
            let err = validate_wav_path_input(input)
                .expect_err(&format!("whitespace-only {:?} must be rejected", input));
            assert!(
                err.contains("WAV file path"),
                "expected 'WAV file path' hint in error for input {:?}, got: {err}",
                input
            );
        }
    }

    #[test]
    fn validate_accepts_normal_path() {
        let out =
            validate_wav_path_input("output/chunks/chunk_001.wav").expect("normal path must pass");
        assert_eq!(out, "output/chunks/chunk_001.wav");
    }

    #[test]
    fn validate_trims_surrounding_whitespace() {
        let out = validate_wav_path_input("  output/chunks/chunk_001.wav  ")
            .expect("path with surrounding whitespace must be accepted");
        assert_eq!(out, "output/chunks/chunk_001.wav");
    }

    // ---- normalize_local_transcription_error --------------------------

    #[test]
    fn normalize_file_missing_message_is_user_facing() {
        let raw = "WAV file does not exist: foo.wav";
        let out = normalize_local_transcription_error(raw);
        assert!(
            out.contains("WAV file not found"),
            "expected 'WAV file not found' prefix, got: {out}"
        );
        // Preserves the original detail (path basenamed) so the user
        // can see which file the error refers to.
        assert!(out.contains("foo.wav"), "expected path preservation, got: {out}");
    }

    #[test]
    fn normalize_server_unreachable_message_is_user_facing() {
        let raw = "sending POST request to local faster-whisper server at \
                   http://localhost:8000/v1/audio/transcriptions \
                   — is the Docker container running? \
                   (try: docker compose -f docker/faster-whisper/docker-compose.yml up)";
        let out = normalize_local_transcription_error(raw);
        assert!(
            out.contains("Could not reach"),
            "expected 'Could not reach' prefix, got: {out}"
        );
        // Preserves the original detail (URL + docker hint) so the
        // user can diagnose without opening the Rust logs.
        assert!(
            out.contains("http://localhost:8000"),
            "expected URL preservation, got: {out}"
        );
        assert!(out.contains("docker compose"), "expected docker hint, got: {out}");
    }

    #[test]
    fn normalize_server_uppercase_post_keyword_still_matches() {
        // The provider's actual wording uses upper-case "POST"; the
        // helper must still match because it lowercases internally
        // before keyword-matching. Pass mixed-case input directly so
        // we exercise the case-insensitive path, not a round-trip
        // through `String::to_lowercase`.
        let raw = "Sending POST request to local faster-whisper server at \
                   http://localhost:8000/v1/audio/transcriptions \
                   \u{2014} is the Docker container running?";
        let out = normalize_local_transcription_error(raw);
        assert!(
            out.contains("Could not reach"),
            "expected keyword match despite mixed case, got: {out}"
        );
        // And the original casing must be preserved in the output so
        // the user can still see the URL verbatim.
        assert!(
            out.contains("http://localhost:8000"),
            "expected URL preserved verbatim, got: {out}"
        );
    }

    #[test]
    fn normalize_server_status_message_is_user_facing() {
        let raw = "local faster-whisper server at \
                   http://localhost:8000/v1/audio/transcriptions \
                   returned status 400: bad wav";
        let out = normalize_local_transcription_error(raw);
        assert!(
            out.contains("Server rejected"),
            "expected 'Server rejected' prefix, got: {out}"
        );
        assert!(out.contains("400"), "expected status preservation, got: {out}");
    }

    #[test]
    fn normalize_missing_text_message_is_user_facing() {
        let raw = "response JSON is missing the required 'text' field";
        let out = normalize_local_transcription_error(raw);
        assert!(
            out.contains("transcript text"),
            "expected 'transcript text' phrase, got: {out}"
        );
        assert!(
            out.contains("'text' field"),
            "expected original field name preserved, got: {out}"
        );
    }

    #[test]
    fn normalize_not_a_string_message_is_user_facing() {
        let raw = "response JSON has a 'text' field but it is not a string";
        let out = normalize_local_transcription_error(raw);
        assert!(
            out.contains("Server response format"),
            "expected 'Server response format' prefix, got: {out}"
        );
    }

    #[test]
    fn normalize_unrecognized_error_uses_fallback() {
        let raw = "something completely unexpected";
        let out = normalize_local_transcription_error(raw);
        assert!(
            out.contains("Transcription failed"),
            "expected fallback prefix, got: {out}"
        );
        assert!(
            out.contains("something completely unexpected"),
            "expected original message preserved in fallback, got: {out}"
        );
    }

    #[test]
    fn normalize_preserves_arbitrary_unicode_in_error() {
        // Sanity: the pass-through behavior must not mangle the
        // original detail even when the keyword check matches the
        // fallback branch.
        let raw = "upstream said: \u{1F4E9}";
        let out = normalize_local_transcription_error(raw);
        assert!(out.contains('\u{1F4E9}'), "expected unicode preserved, got: {out}");
    }

    // ---- LiveSessionState: defaults / status flags --------------------

    #[test]
    fn live_session_state_default_is_not_running() {
        let s = LiveSessionState::default();
        assert!(!s.is_session_running(), "default state must not be running");
    }

    #[test]
    fn live_session_state_default_has_no_stop_signal() {
        let s = LiveSessionState::default();
        assert!(
            s.take_stop_signal().is_none(),
            "default state must have no stop signal"
        );
    }

    // ---- LiveSessionState: the Start transition ------------------------

    #[test]
    fn start_accepted_returns_ok_on_fresh_state() {
        let s = LiveSessionState::default();
        assert!(s.apply(SessionInput::StartAccepted).is_ok());
        assert!(s.is_session_running());
    }

    #[test]
    fn start_accepted_returns_err_when_already_running() {
        let s = LiveSessionState::default();
        s.apply(SessionInput::StartAccepted)
            .expect("first mark must succeed");
        let result = s.apply(SessionInput::StartAccepted);
        assert!(
            result.is_err(),
            "second mark_running must fail with Err"
        );
    }

    #[test]
    fn start_accepted_works_again_after_worker_exit() {
        // Mirrors the Start → worker-exit → Start lifecycle:
        // after `reset_session`, the next start must succeed.
        let s = LiveSessionState::default();
        s.apply(SessionInput::StartAccepted).unwrap();
        s.reset_session();
        assert!(s.apply(SessionInput::StartAccepted).is_ok());
    }

    /// A rejected Start leaves the session slot exactly as it was.
    #[test]
    fn a_rejected_start_leaves_the_session_slot_taken() {
        let s = LiveSessionState::default();
        assert!(!s.is_session_running());

        s.apply(SessionInput::StartAccepted).unwrap();
        assert!(s.is_session_running());

        assert!(s.apply(SessionInput::StartAccepted).is_err());
        assert!(s.is_session_running());
    }

    /// The command body reads the same slot `apply` writes: the label
    /// tracks the phase through start, listening, an accepted stop, and
    /// the worker-exit cleanup.
    #[test]
    fn current_phase_label_matches_the_stored_phase() {
        use tardis::app::events::AppStatus as LiveStatus;

        let s = LiveSessionState::default();
        assert_eq!(current_phase_label(&s), "idle");

        s.apply(SessionInput::StartAccepted).unwrap();
        assert_eq!(current_phase_label(&s), "starting");

        s.apply(SessionInput::Status(LiveStatus::Listening))
            .unwrap();
        assert_eq!(current_phase_label(&s), "listening");

        s.apply(SessionInput::StopAccepted).unwrap();
        assert_eq!(current_phase_label(&s), "stopping");

        // The terminal status is the worker exit's job, not the event's.
        s.reset_session();
        assert_eq!(current_phase_label(&s), "idle");
    }

    #[test]
    fn a_stop_before_listening_enters_stopping_and_a_late_listening_keeps_it() {
        use tardis::app::events::AppStatus as LiveStatus;

        let s = LiveSessionState::default();
        s.apply(SessionInput::StartAccepted).unwrap();

        // The user can reach Stop before the runner emits `listening`.
        s.apply(SessionInput::StopAccepted).unwrap();
        assert_eq!(current_phase_label(&s), "stopping");

        s.apply(SessionInput::Status(LiveStatus::Listening))
            .unwrap();
        assert_eq!(current_phase_label(&s), "stopping");

        s.reset_session();
        assert_eq!(current_phase_label(&s), "idle");
    }

    /// The slot stays owned until the worker exits, so a query right after
    /// the terminal event still sees the running phase. The event carries
    /// the `idle` the UI draws.
    #[test]
    fn a_terminal_event_leaves_the_slot_to_the_cleanup_guard() {
        use tardis::app::events::AppStatus as LiveStatus;

        assert!(!status_updates_phase(LiveStatus::Stopped));
        assert!(!status_updates_phase(LiveStatus::Error));
        assert!(!status_updates_phase(LiveStatus::Idle));
        assert!(status_updates_phase(LiveStatus::Listening));

        let s = LiveSessionState::default();
        s.apply(SessionInput::StartAccepted).unwrap();
        s.apply(SessionInput::Status(LiveStatus::Listening))
            .unwrap();
        assert_eq!(current_phase_label(&s), "listening");

        // What the shell does with the terminal `stopped` event: nothing.
        assert!(!status_updates_phase(LiveStatus::Stopped));
        assert_eq!(current_phase_label(&s), "listening");

        s.reset_session();
        assert_eq!(current_phase_label(&s), "idle");
    }

    #[test]
    fn a_stop_keeps_the_session_slot_until_the_worker_exits() {
        // The documented quick Start -> Stop -> Start rule: Stop moves the
        // phase to `Stopping` but keeps the slot. A second Start while the
        // old worker drains must still be rejected, or the new worker could
        // grab the microphone before the old one releases it.
        let s = LiveSessionState::default();
        s.apply(SessionInput::StartAccepted).unwrap();
        let signal = Arc::new(AtomicBool::new(false));
        s.store_stop_signal(Arc::clone(&signal));

        // What `stop_live_transcription` does: accept the stop, which takes
        // and flips the signal and moves the phase to `Stopping`.
        let taken = s.accept_stop().expect("a signal was stored");
        assert!(Arc::ptr_eq(&taken, &signal));
        assert!(signal.load(Ordering::Relaxed));
        assert_eq!(current_phase_label(&s), "stopping");

        assert!(s.is_session_running());
        assert!(s.apply(SessionInput::StartAccepted).is_err());

        s.reset_session(); // the worker finally exits
        assert!(!s.is_session_running());
        assert!(s.apply(SessionInput::StartAccepted).is_ok());
    }

    /// The stop transition and the signal take are one step. A stop that
    /// arrives after the old worker exited and a new session started has no
    /// live signal, so it cannot relabel the new session as stopping.
    #[test]
    fn a_stop_without_a_live_signal_cannot_relabel_a_new_session() {
        let s = LiveSessionState::default();
        s.apply(SessionInput::StartAccepted).unwrap();
        let old_signal = Arc::new(AtomicBool::new(false));
        s.store_stop_signal(Arc::clone(&old_signal));

        // Old session: Stop accepted, then the worker exits.
        assert!(s.accept_stop().is_some());
        s.reset_session();

        // New session: Start accepted, before its signal is stored.
        s.apply(SessionInput::StartAccepted).unwrap();
        assert!(s.accept_stop().is_none());
        assert_eq!(current_phase_label(&s), "starting");
    }

    /// Same invariant under a real race: whichever side wins, the stop from
    /// the old session never leaves the restarted session in `Stopping`.
    #[test]
    fn a_concurrent_stop_and_restart_never_leave_the_new_session_stopping() {
        for _ in 0..50 {
            let state = Arc::new(LiveSessionState::default());
            state.apply(SessionInput::StartAccepted).unwrap();
            state.store_stop_signal(Arc::new(AtomicBool::new(false)));

            let stopper = {
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    let _ = state.accept_stop();
                })
            };
            state.reset_session();
            state.apply(SessionInput::StartAccepted).unwrap();
            stopper.join().expect("stop thread must not panic");

            assert_ne!(
                state.phase(),
                SessionPhase::Stopping,
                "a stop from the old session relabelled the new one"
            );
        }
    }

    #[test]
    fn a_poisoned_phase_mutex_recovers_the_phase() {
        // The worker can panic inside the loop; the next Start must not
        // be locked out by a poisoned mutex.
        let state = Arc::new(LiveSessionState::default());
        let poisoner = Arc::clone(&state);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.phase.lock().expect("fresh lock");
            panic!("poison the phase lock");
        })
        .join();

        assert!(!state.is_session_running());
        assert!(state.apply(SessionInput::StartAccepted).is_ok());
        assert!(state.is_session_running());
    }

    // ---- LiveSessionState: store / take stop_signal --------------------

    #[test]
    fn store_then_take_stop_signal_round_trip() {
        let s = LiveSessionState::default();
        let signal = Arc::new(AtomicBool::new(false));
        s.store_stop_signal(Arc::clone(&signal));

        let taken = s
            .take_stop_signal()
            .expect("signal must be present after store");
        assert!(Arc::ptr_eq(&taken, &signal));
    }

    #[test]
    fn take_stop_signal_clears_the_field() {
        // After take, the field must be None; otherwise a fast
        // Stop→Start could read a stale signal.
        let s = LiveSessionState::default();
        s.store_stop_signal(Arc::new(AtomicBool::new(false)));
        let _ = s.take_stop_signal();
        assert!(
            s.take_stop_signal().is_none(),
            "take must clear the field"
        );
    }

    #[test]
    fn take_stop_signal_returns_none_when_empty() {
        let s = LiveSessionState::default();
        assert!(s.take_stop_signal().is_none());
    }

    // ---- LiveSessionState: reset_session ------------------------------

    #[test]
    fn reset_session_clears_is_running() {
        let s = LiveSessionState::default();
        s.apply(SessionInput::StartAccepted).unwrap();
        s.reset_session();
        assert!(!s.is_session_running(), "reset must clear is_running");
    }

    #[test]
    fn reset_session_clears_stop_signal() {
        let s = LiveSessionState::default();
        s.store_stop_signal(Arc::new(AtomicBool::new(false)));
        s.reset_session();
        assert!(s.take_stop_signal().is_none(), "reset must clear stop_signal");
    }

    // ---- SessionCleanupGuard: Drop semantics --------------------------

    #[test]
    fn cleanup_guard_resets_state_on_drop() {
        // Mirrors the live worker-thread path: allocate state,
        // mark running, store a stop signal, drop the guard,
        // state must be back to defaults.
        let state = Arc::new(LiveSessionState::default());
        state.apply(SessionInput::StartAccepted).unwrap();
        state.store_stop_signal(Arc::new(AtomicBool::new(true)));
        assert!(state.is_session_running());
        assert!(state.take_stop_signal().is_some());

        {
            let _guard = SessionCleanupGuard(Arc::clone(&state));
            // While the guard is alive, state is still running.
            assert!(state.is_session_running());
        }

        // After drop, both fields are back to defaults.
        assert!(!state.is_session_running());
        assert!(state.take_stop_signal().is_none());
    }

    #[test]
    fn cleanup_guard_runs_even_on_panic() {
        // Panic-safety guarantee: unwinding through the guard
        // must also reset the state. `std::panic::catch_unwind`
        // runs the closure, captures the panic payload, and lets
        // us inspect post-unwind state.
        let state = Arc::new(LiveSessionState::default());
        state.apply(SessionInput::StartAccepted).unwrap();
        state.store_stop_signal(Arc::new(AtomicBool::new(false)));

        let state_for_panic = Arc::clone(&state);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = SessionCleanupGuard(state_for_panic);
            panic!("simulated worker panic");
        }));

        assert!(result.is_err(), "panic must propagate as Err payload");
        assert!(
            !state.is_session_running(),
            "guard's Drop must have reset is_running"
        );
        assert!(
            state.take_stop_signal().is_none(),
            "guard's Drop must have reset stop_signal"
        );
    }

    // ---- worker terminal events ---------------------------------------

    fn ui_payloads(
        events: &[tardis::app::events::AppEvent],
    ) -> Vec<(String, Option<String>, Option<String>)> {
        events
            .iter()
            .map(|event| {
                let ui = tardis::app::ui_events::app_event_to_ui_event(event);
                (ui.kind, ui.status, ui.message)
            })
            .collect()
    }

    #[test]
    fn a_clean_exit_pins_nothing_because_the_runner_already_emits_stopped() {
        // The happy path's single `stopped` comes from the runner; a second
        // one here would duplicate the terminal event the UI unlocks on.
        assert!(worker_exit_events(None).is_empty());
    }

    #[test]
    fn a_failure_pins_error_then_stopped_so_start_unlocks() {
        // Both failure sites funnel through here: a microphone or player
        // that refuses to start, and a stage error mid-session.
        let events = worker_exit_events(Some(
            "Live transcription failed: no input device available".to_string(),
        ));

        // Exactly two events, in this order, in the payload shape the UI
        // already switches on: no new kind, no relabelled status.
        assert_eq!(
            ui_payloads(&events),
            vec![
                (
                    "error".to_string(),
                    None,
                    Some("Live transcription failed: no input device available".to_string()),
                ),
                ("status".to_string(), Some("stopped".to_string()), None),
            ]
        );
    }
}

