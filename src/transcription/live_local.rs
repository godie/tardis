//! Live utterance-by-utterance local transcription pipeline.
//!
//! Captures audio from the default microphone in fixed windows, classifies
//! each window as silence or speech-like, and runs the windows through
//! [`crate::audio::endpoint`] so whole utterances — not clock chunks — reach
//! the provider. Silence only closes an utterance (after `hangover_ms`); it
//! never becomes a provider call. Each utterance is written to a temporary
//! WAV file because the provider interface is file-based. Each transcript is
//! then processed, synthesized by the configured [`crate::synthesis::Synthesizer`]
//! (mock offline, or the local Piper HTTP server), and handed to the
//! matching player: the mock counts instead of playing, so the whole
//! five-stage loop runs with no TTS service, no output device, and no
//! permissions. It counts rather than records because an
//! indefinite session would otherwise hold every rendered sample in memory.
//!
//! [`AppMode::Notes`] stops after the transcript. That session does not
//! build a processor or a synthesizer and does not open an output device.
//! [`run_notes_file`] runs the same stop-after-transcript path on one WAV
//! when the machine has no microphone.
//!
//! This is **not** true streaming: it is utterance-by-utterance live
//! transcription via temporary WAV files. The default provider is
//! `mock-local` so the command works without Docker; pass
//! `--provider local-whisper` to use the self-hosted faster-whisper
//! server instead.
//!
//! Two entry points share the same underlying capture loop:
//!
//! - [`run_live_local_transcription_with_config_and_events`] — the
//!   canonical driver. Accepts a fully-formed
//!   [`AppRuntimeConfig`] so both the CLI (`main.rs` builds it from
//!   the `--provider` / `--processor` / `--synthesizer` / `--device`
//!   flags) and the Tauri shell's UI-supplied provider / language
//!   pair / chunk size / threshold flow through end-to-end.
//!   Translation uses `config.source_language` /
//!   `config.target_language` (no hardcoded en/es).
//!
//! Pure helpers (`format_live_utterance_filename`,
//! `should_transcribe_chunk`, `live_utterance_status_message`) live in this
//! module so they can be unit-tested without touching CPAL, Docker, or
//! filesystem I/O.

use std::cell::Cell;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::app::config::{AppMode, AppRuntimeConfig, AudioSource};
use crate::app::events::{AppEvent, AppStatus, TranscriptSpeaker};
use crate::app::live_events::{
    build_error_event, build_output_event, build_speech_event, build_transcript_event,
};
use crate::app::notes::NotesWriter;
use crate::audio::activity;
use crate::audio::capture::{
    MicInput, SYSTEM_AUDIO_UNSUPPORTED, SystemInput, labels_name_the_same_device,
    system_audio_supported,
};
use crate::audio::chunk_recorder::write_chunk_wav;
use crate::audio::endpoint::{self, EndpointConfig, EndpointDecision, EndpointState};
use crate::audio::gate::{HalfDuplexGate, playback_backlog};
use crate::audio::player::{CountingPlayer, CpalPlayer, Player};
use crate::audio::volume::calculate_average_volume;
use crate::private_fs;
use crate::processor::build_processor;
use crate::processor::processor::{Output, ProcessMode, Processor};
use crate::synthesis::{AudioChunk, Speech, Synthesizer, build_synthesizer, chunk_duration_ms};
use crate::transcription::{self, LiveStop, LocalTranscriptionProvider};

// ===== Pure helpers (unit-tested) ========================================

/// Format a live-utterance WAV filename with a `live_` prefix and
/// zero-padded 3-digit index. Indices past 999 grow the width
/// naturally (e.g. `live_utterance_1234.wav`).
///
/// Examples:
/// - `1` → `"live_utterance_001.wav"`
/// - `12` → `"live_utterance_012.wav"`
/// - `123` → `"live_utterance_123.wav"`
pub fn format_live_utterance_filename(utterance_index: usize) -> String {
    format!("live_utterance_{utterance_index:03}.wav")
}

/// Should a chunk with the given `volume` be sent to the transcription
/// provider?
///
/// Delegates to [`crate::audio::activity::is_speech_like`]: returns
/// `true` only when `volume` is strictly above `threshold`.
/// Equal-to-threshold returns `false`.
pub fn should_transcribe_chunk(volume: f32, threshold: f32) -> bool {
    activity::is_speech_like(volume, threshold)
}

/// May this processed output reach synthesis?
///
/// Respond mode fails closed. v1 has no host-approval step, so the
/// configured mode decides, not the output's own label: a processor that
/// mislabels or fails to block a respond reply still cannot speak it.
/// Translate output follows the guard's verdict, where `blocked == None`
/// means allowed.
fn output_may_be_synthesized(mode: &ProcessMode, output: &Output) -> bool {
    !matches!(mode, ProcessMode::Respond { .. }) && output.blocked.is_none()
}

/// Can this session make a sound?
///
/// A dry run and respond mode both stay silent: respond replies are
/// screen-only until the host can approve one, so the player must not be
/// opened and a missing output device cannot stop the session before the
/// first transcript. Translate is the only mode that reaches the speakers.
fn playback_can_occur(mode: &AppMode, dry_run: bool) -> bool {
    // Translate is the only mode that reaches the speakers. Respond stays
    // on screen until a host can approve a reply. Notes never plays.
    !dry_run && matches!(mode, AppMode::Translate)
}

/// Synthesize an output only after the fail-closed gate allows it.
///
/// The runner calls this, and so do the tests: the gate and the
/// synthesizer call it guards are then one unit, so reverting the gate
/// fails a test instead of silently speaking a reply.
fn synthesize_output(
    mode: &ProcessMode,
    output: &Output,
    synthesizer: &dyn Synthesizer,
    target_language: &str,
) -> Result<Option<(Speech, AudioChunk)>> {
    if !output_may_be_synthesized(mode, output) {
        return Ok(None);
    }
    let speech = Speech {
        text: output.text.clone(),
        language: target_language.to_string(),
    };
    match synthesizer.synthesize(&speech)? {
        Some(chunk) => Ok(Some((speech, chunk))),
        None => Ok(None),
    }
}

/// Format a readable status line containing the utterance index and a
/// human-readable status string. Callers append the result to their
/// log / console output.
///
/// Example: `"[utterance 2] speech-like"`
pub fn live_utterance_status_message(utterance_index: usize, status: &str) -> String {
    format!("[utterance {utterance_index}] {status}")
}

/// What to do with the audio still buffered when capture ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopFlush {
    /// Close the open utterance and run it through the stages as a turn.
    Speak { frames: usize },
    /// Nothing worth keeping: drop the buffered samples.
    Drop,
}

/// Why capture stopped, which decides whether the pending utterance is
/// still worth processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// The CLI timer ran out: flush the last turn.
    TimerExpired,
    /// The user pressed Stop (or the shell shut the session down): drop it.
    /// Do not start another request after cancelling the in-flight one.
    StopSignal,
}

/// Decide what happens to the pending utterance when capture stops.
///
/// Capture can be interrupted mid-utterance (the stop signal, the CLI
/// timer), and the samples buffered for it are real user audio: dropping
/// them loses the last turn. That flush cannot be covered by a hardware-free
/// test while it lives inside the CPAL loop, so the decision is pure here and
/// the runner only acts on it. [`endpoint::finish`] owns the timing rule
/// (`min_speech_ms`); this adds the "is there any audio at all" guard, so an
/// open utterance holding zero samples never reaches the provider.
pub fn stop_flush(
    state: &EndpointState,
    config: &EndpointConfig,
    pending_samples: usize,
    cause: StopCause,
) -> StopFlush {
    // An explicit Stop must not start another request.
    if cause == StopCause::StopSignal {
        return StopFlush::Drop;
    }
    match endpoint::finish(state, config) {
        EndpointDecision::Utterance { frames } if pending_samples > 0 => {
            StopFlush::Speak { frames }
        }
        EndpointDecision::Utterance { .. }
        | EndpointDecision::Discard
        | EndpointDecision::Continue => StopFlush::Drop,
    }
}

/// The process call for this session, or `None` when the mode stops
/// after transcription.
///
/// Notes has no process stage, so the runner uses `None` as the signal
/// to skip building a processor, a synthesizer, and an output device.
fn process_mode_for(config: &AppRuntimeConfig) -> Option<ProcessMode> {
    match &config.mode {
        AppMode::Notes => None,
        AppMode::Translate => Some(ProcessMode::Translate {
            source_language: config.source_language.clone(),
            target_language: config.target_language.clone(),
        }),
        AppMode::Respond { policy } => Some(ProcessMode::Respond {
            source_language: config.source_language.clone(),
            target_language: config.target_language.clone(),
            policy: policy.clone(),
        }),
    }
}

/// Sample rate and channel count `--file` accepts.
///
/// Live capture keeps the device rate. This path does not: it hands the
/// file to the provider as-is. The offline speech WAVs this crate writes
/// (`write_chunk_wav` in the notes tests, the mock synthesizer) are
/// 16 kHz mono 16-bit PCM. Playback resampling
/// ([`crate::synthesis::local_http::resample_linear`],
/// `audio::player::adapt_chunk_to_device`) adapts TTS to an output
/// device, not a transcription input, so a notes file is checked
/// against that format instead of being converted.
const NOTES_FILE_RATE_HZ: u32 = 16_000;
const NOTES_FILE_CHANNELS: u16 = 1;

/// Duration of a notes WAV, after rejecting anything that is not
/// 16 kHz mono 16-bit PCM. The error names the file's rate and channel
/// count next to the expected ones.
fn notes_wav_duration_ms(path: &Path) -> Result<u64> {
    let reader = hound::WavReader::open(path)
        .with_context(|| format!("{} is not a readable WAV", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate != NOTES_FILE_RATE_HZ
        || spec.channels != NOTES_FILE_CHANNELS
        || spec.bits_per_sample != crate::config::WAV_BITS_PER_SAMPLE
        || spec.sample_format != hound::SampleFormat::Int
    {
        anyhow::bail!(
            "{} is {} Hz, {} ch, {}-bit {:?}; --file expects {} Hz, {} ch, {}-bit int",
            path.display(),
            spec.sample_rate,
            spec.channels,
            spec.bits_per_sample,
            spec.sample_format,
            NOTES_FILE_RATE_HZ,
            NOTES_FILE_CHANNELS,
            crate::config::WAV_BITS_PER_SAMPLE,
        );
    }
    Ok(u64::from(reader.duration()) * 1_000 / u64::from(spec.sample_rate))
}

/// A notes session keeps its WAVs. Each session gets its own directory
/// under `parent`, so the next run cannot overwrite `live_utterance_001.wav`
/// or leave a longer previous run mixed in with the new files.
fn notes_session_dir(parent: &Path) -> Result<PathBuf> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    for suffix in 1..10_000 {
        let name = if suffix == 1 {
            format!("session-{millis}")
        } else {
            format!("session-{millis}-{suffix}")
        };
        let path = parent.join(name);
        match fs::create_dir(&path) {
            Ok(()) => {
                private_fs::create_private_dir(&path).with_context(|| {
                    format!("prepare private notes session dir {}", path.display())
                })?;
                return Ok(path);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("create notes session dir {}", path.display()));
            }
        }
    }
    anyhow::bail!(
        "could not create a notes session directory under {}",
        parent.display()
    )
}

/// Stop flag to hand a provider.
///
/// Notes that is already stopped transcribes without the flag, so a
/// flush of a kept utterance still returns text. Translate and respond,
/// and a notes request that is still running, keep the flag so an
/// in-flight call can be cancelled.
fn transcribe_stop<'a>(
    should_stop: Option<&'a LiveStop<'a>>,
    transcript_only: bool,
) -> Option<&'a LiveStop<'a>> {
    match should_stop {
        Some(stop) if transcript_only && LiveStop::requested(stop) => None,
        other => other,
    }
}

/// Whether this capture tick should leave the loop.
///
/// A stop flag and a finite window are both real exits. The flag used
/// to disable the window, so a CLI that passed both would run until
/// Ctrl-C and ignore its own timer.
/// How a session that is ending should treat the open utterance.
///
/// Translate and respond drop it on an explicit stop so shutdown does
/// not start another model request. Notes has no model request; the
/// open audio is the note, so an interrupt flushes it the way the
/// timer does.
fn stop_cause_for(stop_requested: bool, transcript_only: bool) -> StopCause {
    if stop_requested && !transcript_only {
        StopCause::StopSignal
    } else {
        StopCause::TimerExpired
    }
}

/// Translate and respond drop a transcript that arrives after Stop, so
/// shutdown does not start another model request. Notes keeps it.
fn drop_transcript_after_stop(transcript_only: bool, stop_requested: bool) -> bool {
    !transcript_only && stop_requested
}

/// Delete a translate/respond utterance WAV. Notes keeps the file.
fn release_utterance_wav(keep: bool, path: &Path, index: usize) {
    if keep {
        return;
    }
    if let Err(err) = fs::remove_file(path) {
        eprintln!(
            "{} warning: could not delete temp WAV {}: {err}",
            live_utterance_status_message(index, "cleanup"),
            path.display(),
        );
    }
}

// ===== CPAL-driven runner ================================================

/// Platform and permission checks for a system-audio session.
///
/// Runs before any fallible playback setup, so a Linux or Windows request
/// fails with the capture error rather than "no output device", and a
/// missing TCC grant fails instead of opening a silent stream.
fn check_system_audio_preconditions(source: AudioSource) -> Result<()> {
    if matches!(source, AudioSource::System | AudioSource::Both) && !system_audio_supported() {
        return Err(anyhow::anyhow!(SYSTEM_AUDIO_UNSUPPORTED));
    }
    crate::audio::permissions::require_screen_recording(
        matches!(source, AudioSource::System | AudioSource::Both)
            && crate::audio::capture::system_capture_uses_screen_capture(),
        crate::audio::permissions::screen_capture_granted(),
    )
}

/// Run live chunk-by-chunk local transcription, routing each
/// [`AppEvent`] through an external callback.
///
/// This is the canonical driver of the live pipeline; the
/// per-arg [`run_live_local_transcription_with_events`] is now
/// a back-compat shim around this function for the CLI.
///
/// # Arguments
///
/// * `config` — a fully-formed [`AppRuntimeConfig`]. The
///   caller is responsible for running
///   [`crate::app::config::normalize_runtime_config`] and
///   [`crate::app::config::validate_runtime_config`] before
///   calling here; this function does NOT revalidate to avoid
///   double work, but a malformed config surfaces downstream
///   as a provider error or chunk-size error and the help
///   message is informative. The Tauri command validates ahead
///   of state mutation; the CLI's wrapper builds the config
///   from its defaulted fields.
/// * `seconds` — total capture window, in seconds. `Some(n)`
///   means "exit after `n` seconds if no stop signal arrives
///   sooner." `None` means "run until `should_stop` is set."
///   A flag does not cancel a finite window: the Tauri shell passes
///   `None` and a flag, the CLI passes `Some(10)` and a Ctrl-C
///   flag, and whichever comes first ends the session.
/// * `should_stop` — optional stop signal and Whisper worker executable.
///   The flag stops capture and cancels an in-flight Whisper request
///   by killing that worker. Without it, the loop exits via the
///   elapsed-time check.
/// * `on_event` — callback invoked for every [`AppEvent`] the
///   runner produces (`StatusChanged`, `Transcript`,
///   `Translation`, `Speech`, `Error`). Must be `Send + Sync + 'static`
///   so it can be called from the capture thread when invoked
///   from a Tauri context where the closure's captured
///   `AppHandle` is also `Send + Sync`.
/// * `output_dir` — directory the per-utterance WAVs are written to. The
///   caller owns the choice: the CLI passes its relative
///   [`crate::config::LIVE_CHUNKS_DIR`], while the Tauri shell passes a
///   directory under the per-user app-data path so a packaged app never
///   depends on the working directory. Created if missing, and removed
///   again when the session leaves it empty.
pub fn run_live_local_transcription_with_config_and_events<F>(
    config: AppRuntimeConfig,
    output_dir: &Path,
    seconds: Option<u64>,
    should_stop: Option<LiveStop<'_>>,
    on_event: F,
) -> Result<()>
where
    F: Fn(AppEvent) + Send + Sync + 'static,
{
    check_system_audio_preconditions(config.audio_source)?;

    let provider_name = config.transcription_provider.clone();

    private_fs::create_private_dir(output_dir)
        .with_context(|| format!("prepare private output dir {}", output_dir.display()))?;

    let provider = transcription::build_provider(&provider_name)?;
    println!("provider: {}", provider.name());
    // Notes stops after the transcript, so it must not build a processor,
    // a synthesizer, or an output device. The other modes still build
    // every stage that can fail before the session announces Listening:
    // a processor that cannot be constructed must not leave the shell
    // listening.
    let process_mode = process_mode_for(&config);
    let processor;
    let synthesizer;
    // The real player's resolved label, when there is one. The system-source
    // echo check below compares it with the actual capture device; the mock,
    // dry-run, and notes players open nothing, so they leave it `None`.
    let mut player_label: Option<String> = None;
    let mut player: Box<dyn Player>;
    if process_mode.is_none() {
        println!("mode:    notes (transcript only; processor and synthesizer are not used)");
        processor = None;
        synthesizer = None;
        // The capture loop still holds a player handle. Notes never calls
        // it, and this one opens no device.
        player = Box::new(CountingPlayer::new());
    } else {
        println!("processor: {}", config.processor_provider);
        processor = Some(build_processor(&config.processor_provider)?);
        // The synthesizer is selected by the same dispatch the other stages
        // use; "piper" only wires an HTTP client here, the server is
        // contacted on the first utterance, where a failure becomes an
        // error event and the session keeps running.
        synthesizer = Some(build_synthesizer(&config.synthesizer_provider)?);
        println!("synthesizer: {}", config.synthesizer_provider);
        // The real player is CPAL glue and can fail on a machine with no
        // output device, so like every stage that can fail it is built
        // before the session announces Listening. Respond and a dry run
        // stay silent, so a missing output device cannot stop them.
        player = if !playback_can_occur(&config.mode, config.dry_run) {
            if config.dry_run {
                println!("playback:  dry run (counted, silent)");
            } else {
                println!("output:    silent player (respond mode stays on screen)");
            }
            Box::new(CountingPlayer::new())
        } else {
            match config.synthesizer_provider.as_str() {
                "piper" => {
                    let cpal_player =
                        CpalPlayer::new(&cpal::default_host(), config.player_device.as_deref())?;
                    player_label = Some(cpal_player.device_label().to_string());
                    match config.player_device.as_deref() {
                        Some(device) => println!("player:    cpal output \"{device}\""),
                        None => println!("player:    cpal output (system default)"),
                    }
                    println!(
                        "playback:  {} Hz, {} ch",
                        cpal_player.device_rate(),
                        cpal_player.device_channels()
                    );
                    Box::new(cpal_player)
                }
                _ => {
                    println!("output:    mock player (counts chunks, silent)");
                    Box::new(CountingPlayer::new())
                }
            }
        };
    }

    // WAV sessions live under the caller's chunk directory. The notes
    // markdown stays in the sibling `notes` directory, computed from
    // that same parent, so `session-<millis>/` never lands on the
    // notes file. Both are created only after the capture devices open:
    // a rejected Start must not leave an empty session directory or an
    // empty notes file behind.
    let chunk_dir = output_dir;

    // `None` in the config means "whatever the OS calls default"; a name that
    // no longer exists falls back to the default inside `MicInput`. A system
    // source resolves a loopback, and `input_device` can pin one of several
    // by stable id; a non-loopback id is rejected. `Both` opens the
    // microphone (`input_device`) and the first loopback, each with its own
    // endpoint state, and transcribes on a worker thread.
    if config.audio_source == AudioSource::Both {
        let mic = MicInput::start_with_device("live-local", config.input_device.as_deref())?;
        let system = SystemInput::start("live-local", None)?.into_mic();
        if let Some(message) =
            both_sides_share_one_device(mic.input().device_label(), system.input().device_label())
        {
            return Err(anyhow::anyhow!(message));
        }
        if let Some(output) = player_label.as_deref()
            && labels_name_the_same_device(system.input().device_label(), output)
        {
            return Err(anyhow::anyhow!(
                "system-audio capture and playback both use \"{output}\"; choose a different \
                 --device so the pipeline does not transcribe its own speech"
            ));
        }
        return run_dual_capture(DualCapture {
            config: &config,
            output_dir: chunk_dir,
            seconds,
            should_stop: should_stop.as_ref(),
            on_event: &on_event,
            provider: provider.as_ref(),
            provider_name: &provider_name,
            processor: processor.as_deref(),
            process_mode: process_mode.as_ref(),
            synthesizer: synthesizer.as_deref(),
            player: player.as_mut(),
            mic,
            system,
        });
    }
    let mic: MicInput = match config.audio_source {
        AudioSource::Mic => {
            MicInput::start_with_device("live-local", config.input_device.as_deref())?
        }
        AudioSource::System => {
            SystemInput::start("live-local", config.input_device.as_deref())?.into_mic()
        }
        AudioSource::Both => unreachable!("both returns above"),
    };
    println!(
        "source:  {}",
        match config.audio_source {
            AudioSource::Mic => "microphone",
            AudioSource::System => "system audio (loopback)",
            AudioSource::Both => "microphone and system audio",
        }
    );
    println!("device:  {}", mic.input().device_label());
    // The config check can only inspect the requested substring. Here both
    // devices are resolved, so an output that landed on the captured
    // loopback (including the OS default) is caught before the first turn.
    if config.audio_source == AudioSource::System
        && let Some(output) = player_label.as_deref()
        && labels_name_the_same_device(mic.input().device_label(), output)
    {
        return Err(anyhow::anyhow!(
            "system-audio capture and playback both use \"{output}\"; choose a different \
             --device so the pipeline does not transcribe its own speech"
        ));
    }
    println!("config:  {}", mic.input().supported_label());
    let sample_rate = mic.sample_rate();
    let channels = mic.channels();
    // What the hardware reports, before the stream folds it down to mono.
    // BlackHole 16ch/64ch say 16/64 here while the buffer holds one channel.
    let device_channels = mic.device_channels();
    println!("input:   {device_channels} ch -> mono (channels carrying energy)");
    let chunk_size = mic.chunk_size(config.chunk_duration_ms)?;
    println!(
        "chunk:   {} ms ({chunk_size} samples, {sample_rate} Hz, {channels} ch)",
        config.chunk_duration_ms
    );
    // The chunk size above is the last fallible device step before the
    // stream starts. Notes files wait until `play` succeeds.
    // Endpointing is frame-counted, so report what the configured values
    // actually resolve to: a 400 ms hangover on 1 s windows closes after a
    // full window of silence, and the log should say so.
    println!(
        "utter.:  closes after {} ms of silence ({} frame(s)), needs {} ms of speech ({} frame(s)), cap {} ms ({} frame(s))",
        config.hangover_ms,
        endpoint::frames_for_ms(config.hangover_ms, config.chunk_duration_ms),
        config.min_speech_ms,
        endpoint::frames_for_ms(config.min_speech_ms, config.chunk_duration_ms),
        config.max_utterance_ms,
        endpoint::frames_for_ms(config.max_utterance_ms, config.chunk_duration_ms),
    );
    match seconds {
        Some(s) => println!("duration: {s} s\n"),
        None => println!("duration: until stopped\n"),
    }

    mic.play()?;
    let (notes_output, mut notes) = open_notes_after_devices(&config, chunk_dir)?;
    let output_dir = notes_output.as_path();
    println!("output:  {}/", output_dir.display());

    // Emit the first event: capture has started.
    on_event(AppEvent::StatusChanged(AppStatus::Listening));

    let start = Instant::now();
    let total_duration = seconds.map(Duration::from_secs);
    let tick = Duration::from_millis(config.chunk_duration_ms);
    let mut utterance_index: usize = 0;
    let threshold = config.volume_threshold;
    // Endpointing turns fixed capture windows into whole utterances, so the
    // provider sees one call per turn instead of one per clock chunk.
    let endpoint_config = EndpointConfig {
        chunk_duration_ms: config.chunk_duration_ms,
        hangover_ms: config.hangover_ms,
        min_speech_ms: config.min_speech_ms,
        max_utterance_ms: config.max_utterance_ms,
    };
    let mut endpoint_state = EndpointState::new();
    let mut pending_samples: Vec<f32> = Vec::new();
    // `process_mode` was built with the other stages, before Listening.
    // Notes leaves it `None` and the utterance path stops after the
    // transcript. The languages on a translate or respond call come from
    // the top-level pair, so there is one source of truth for both.
    let transcript_only = process_mode.is_none();
    let mut gate = HalfDuplexGate::with_default_tail();
    // Duration of one drained/captured frame batch, for the gate's tail.
    let captured_ms = chunk_size as u64 * 1_000 / (sample_rate as u64 * channels as u64);
    let target_lang = config.target_language.clone();
    let stop_requested = || should_stop.as_ref().is_some_and(LiveStop::requested);

    // Playback plumbing and the per-utterance stages are grouped so the loop
    // can flush an utterance both mid-session and at teardown without
    // repeating the stage sequence.
    let mut speaker = Speaker {
        player: player.as_mut(),
        gate: &mut gate,
        mic: &mic,
        chunk_size,
        tick,
        captured_ms,
        spoken: 0,
        spoken_ms: 0,
        also_clear: None,
    };
    let stages = UtteranceStages {
        provider: provider.as_ref(),
        should_stop: should_stop.as_ref(),
        provider_name: &provider_name,
        processor: processor.as_deref(),
        process_mode: process_mode.as_ref(),
        synthesizer: synthesizer.as_deref(),
        transcript_only,
        on_event: &on_event,
        output_dir,
        sample_rate,
        channels,
        chunk_duration_ms: config.chunk_duration_ms,
        target_language: &target_lang,
    };

    let limit = SessionLimit {
        started: start,
        total_duration,
        should_stop: should_stop.as_ref(),
    };
    // Checked before every pull, not only once the buffer runs dry.
    // A source that always has another chunk never leaves `next_chunk`,
    // so a check that sits outside that loop never runs again.
    drain_chunks_until_session_ends(
        || mic.next_chunk(chunk_size),
        tick,
        &limit,
        |samples| {
            let avg_volume = calculate_average_volume(samples);
            let is_speech = should_transcribe_chunk(avg_volume, threshold);

            // The frame that closes an utterance belongs to it, so buffer
            // before deciding. A non-speech frame outside an utterance is
            // never buffered: silence alone must not accumulate.
            if endpoint_state.is_open() || is_speech {
                pending_samples.extend_from_slice(samples);
            }

            match endpoint::advance(&mut endpoint_state, is_speech, &endpoint_config) {
                EndpointDecision::Continue => {}
                EndpointDecision::Discard => {
                    // A blip below `min_speech_ms` is noise: no event, no
                    // WAV, no provider call. Print once so neither the CLI
                    // nor the Tauri shell's stdout is silent about having
                    // thrown audio away. The shell's log is where a
                    // "nothing gets transcribed" report gets debugged.
                    pending_samples.clear();
                    println!(
                        "{} discarded (below {} ms of speech)",
                        live_utterance_status_message(utterance_index + 1, "burst"),
                        endpoint_config.min_speech_ms,
                    );
                    let _ = io::stdout().flush();
                }
                EndpointDecision::Utterance { frames } => {
                    // Stop was pressed while this utterance was queued.
                    // Translate and respond drop it: another model request
                    // after cancellation would stall shutdown. Notes keeps
                    // it and falls through, so the WAV is written before
                    // the loop notices the flag and exits.
                    if stop_requested() && !transcript_only {
                        pending_samples.clear();
                        return Ok(ChunkDrain::Stop);
                    }
                    utterance_index += 1;
                    let utterance = std::mem::take(&mut pending_samples);
                    let elapsed = start.elapsed();
                    if stages.run(
                        utterance_index,
                        frames,
                        &utterance,
                        UtteranceNote {
                            source: config.audio_source,
                            notes: notes.as_mut(),
                            elapsed,
                        },
                        Some(&mut speaker),
                    )? {
                        // Playback happened: the audio captured meanwhile was
                        // our own voice, so an open utterance cannot span it.
                        endpoint_state.reset();
                        pending_samples.clear();
                    }
                }
            }
            Ok(ChunkDrain::Continue)
        },
    )?;

    // Capture can stop mid-utterance. The timer flushes the last turn.
    // An explicit stop drops it for translate and respond, so shutdown
    // does not start another model request. Notes flushes instead: the
    // buffered audio is the note, and the WAV is left in the output
    // directory. Ctrl-C reaches this path because the CLI turns SIGINT
    // into `LiveStop`; the whisper worker is killed by that same flag.
    stop_live_session(
        &stages,
        Some(&mut speaker),
        &endpoint_state,
        &endpoint_config,
        &mut pending_samples,
        &mut utterance_index,
        SessionEnd {
            stop_requested: stop_requested(),
            note: UtteranceNote {
                source: config.audio_source,
                notes: notes.as_mut(),
                elapsed: start.elapsed(),
            },
        },
    )?;

    // Counters out of the speaker first: it borrows the mic (and the
    // gate) for the whole session, and `drop(mic)` needs that borrow
    // released.
    let spoken = speaker.spoken;
    let spoken_ms = speaker.spoken_ms;
    drop(mic);

    println!(
        "\nLive local transcription finished. {utterance_index} utterance(s) processed, {spoken} spoken ({spoken_ms} ms)."
    );

    Ok(())
}

/// Flush or drop the open utterance, emit `[status] stopped`, and drop
/// an empty output directory unless this is notes mode.
///
/// Notes keeps every WAV `run` wrote. Deleting them after the transcript
/// is what left `output/live_chunks` empty: notes finishes each utterance
/// immediately, so the file is gone before the next tick, and a killed
/// process never reaches this function to flush what was still buffered.
/// The open utterance and whether the session was asked to stop.
struct SessionEnd<'a> {
    stop_requested: bool,
    note: UtteranceNote<'a>,
}

fn stop_live_session<F>(
    stages: &UtteranceStages<'_, F>,
    speaker: Option<&mut Speaker<'_>>,
    endpoint_state: &EndpointState,
    endpoint_config: &EndpointConfig,
    pending_samples: &mut Vec<f32>,
    utterance_index: &mut usize,
    end: SessionEnd<'_>,
) -> Result<()>
where
    F: Fn(AppEvent),
{
    let cause = stop_cause_for(end.stop_requested, stages.transcript_only);
    match stop_flush(
        endpoint_state,
        endpoint_config,
        pending_samples.len(),
        cause,
    ) {
        StopFlush::Speak { frames } => {
            *utterance_index += 1;
            let utterance = std::mem::take(pending_samples);
            stages.run(*utterance_index, frames, &utterance, end.note, speaker)?;
        }
        StopFlush::Drop => pending_samples.clear(),
    }
    (stages.on_event)(AppEvent::StatusChanged(AppStatus::Stopped));
    if !stages.transcript_only {
        let _ = fs::remove_dir(stages.output_dir);
    }
    Ok(())
}

/// Playback plumbing for one session: the half-duplex gate, the player, and
/// the capture buffer they clear.
///
/// Grouped so the per-utterance stages can speak without owning the loop's
/// state (the capture loop keeps the endpointing state itself). The spokes
/// counters keep the final summary honest for the real player too, whose
/// concrete type the runner no longer knows.
struct Speaker<'a> {
    player: &'a mut dyn Player,
    gate: &'a mut HalfDuplexGate,
    mic: &'a MicInput,
    chunk_size: usize,
    tick: Duration,
    captured_ms: u64,
    /// Chunks handed to the player that reported success.
    spoken: usize,
    /// Rendered milliseconds actually played, on success.
    spoken_ms: u64,
    /// Second capture buffer to drop while this one is speaking.
    /// Set when the session captures the microphone and system audio.
    also_clear: Option<&'a MicInput>,
}

impl Speaker<'_> {
    /// Speak one synthesized chunk, then drop the audio captured meanwhile.
    ///
    /// The result is returned rather than handled here: a failed playback
    /// must not end the session, so the caller reports it and keeps
    /// transcribing.
    fn speak(&mut self, utterance_index: usize, chunk: &AudioChunk) -> Result<()> {
        // Half duplex: stop listening while we speak. Playback blocks, so
        // the ring buffer fills with our own voice; clearing it drops that
        // whole backlog at once, partial chunk included.
        self.gate.begin_speaking();
        let playback = self.player.play_chunk(chunk);
        self.gate.end_speaking();
        if playback.is_ok() {
            self.spoken += 1;
            self.spoken_ms += crate::synthesis::chunk_duration_ms(chunk);
        }
        let dropped = self.mic.clear();
        if let Some(other) = self.also_clear {
            let _ = other.clear();
        }

        let backlog = playback_backlog(dropped, self.chunk_size);
        if backlog.requires_clear() {
            println!(
                "{} dropped buffered playback audio ({} chunk(s), {} partial sample(s))",
                live_utterance_status_message(utterance_index, "half-duplex"),
                backlog.chunks,
                backlog.partial_samples,
            );
        }

        // Only the reverb tail is left to discard.
        discard_blocked_capture(
            self.mic,
            self.chunk_size,
            self.tick,
            self.captured_ms,
            self.gate,
            self.also_clear,
        );
        playback
    }
}

/// What a closed utterance needs in order to land in the notes file.
struct UtteranceNote<'a> {
    source: AudioSource,
    notes: Option<&'a mut NotesWriter>,
    elapsed: Duration,
}

/// The stages every closed utterance goes through. Notes mode stops after
/// the provider call. Translate and respond continue through process,
/// synthesis, and playback.
///
/// Owns nothing; the runner owns the handles. Extracted so the capture loop
/// can flush an utterance both mid-session and at teardown without repeating
/// the sequence.
struct UtteranceStages<'a, F> {
    provider: &'a dyn LocalTranscriptionProvider,
    should_stop: Option<&'a LiveStop<'a>>,
    provider_name: &'a str,
    processor: Option<&'a dyn Processor>,
    process_mode: Option<&'a ProcessMode>,
    synthesizer: Option<&'a dyn Synthesizer>,
    /// Set from [`process_mode_for`] returning `None`. Checked before any
    /// processor or synthesizer call, including when a caller attached
    /// those stages by mistake.
    transcript_only: bool,
    on_event: &'a F,
    output_dir: &'a Path,
    sample_rate: u32,
    channels: u16,
    chunk_duration_ms: u64,
    target_language: &'a str,
}

impl<F> UtteranceStages<'_, F>
where
    F: Fn(AppEvent),
{
    /// Run the whole utterance through the pipeline.
    ///
    /// Returns `true` when audio was played, which tells the caller to drop
    /// any utterance that opened while we were speaking.
    fn run(
        &self,
        utterance_index: usize,
        frames: usize,
        samples: &[f32],
        note: UtteranceNote<'_>,
        speaker: Option<&mut Speaker<'_>>,
    ) -> Result<bool> {
        let filename = format_live_utterance_filename(utterance_index);
        let wav_path = self.output_dir.join(&filename);

        write_chunk_wav(&wav_path, samples, self.channels, self.sample_rate)
            .with_context(|| format!("write live utterance WAV {}", wav_path.display()))?;

        let duration_ms = endpoint::frames_to_ms(frames, self.chunk_duration_ms);

        // Unconditional on purpose: the Tauri shell's stdout is the only
        // place a live session leaves a trace, and gating this on "CLI mode"
        // made a session that transcribed in the UI look dead in the log.
        println!(
            "{} ({} ms) | saved {}",
            live_utterance_status_message(utterance_index, "speech"),
            duration_ms,
            wav_path.display(),
        );
        let _ = io::stdout().flush();

        // The transcript and output events use the configured provider name
        // verbatim so the UI shows exactly what the user selected, and the
        // configured language pair (no hardcoded en/es).
        let spoke = self.transcribe_process_and_speak(
            utterance_index,
            duration_ms,
            &wav_path,
            note,
            speaker,
        );

        let _ = io::stdout().flush();

        // Translate and respond only needed the WAV for the provider
        // call, so it is deleted once the later stages have run. Notes
        // keeps it: the file is the captured chunk, and deleting it is
        // why a notes session left `output/live_chunks` empty.
        if self.transcript_only {
            return Ok(spoke);
        }
        if let Err(e) = fs::remove_file(&wav_path) {
            eprintln!(
                "{} warning: could not delete temp WAV {}: {e}",
                live_utterance_status_message(utterance_index, "cleanup"),
                wav_path.display(),
            );
        }

        Ok(spoke)
    }

    fn transcribe_process_and_speak(
        &self,
        utterance_index: usize,
        duration_ms: u64,
        wav_path: &Path,
        note: UtteranceNote<'_>,
        speaker: Option<&mut Speaker<'_>>,
    ) -> bool {
        let wav_path_str = wav_path.to_string_lossy().to_string();
        // A notes flush runs after Stop is already set. Passing that flag
        // makes the provider return Ok(None), so the WAV is saved and the
        // transcript is dropped. Transcribe that kept note without the
        // flag. An in-flight notes request still receives the flag, so
        // Ctrl-C during the HTTP call can cancel it.
        let cancel = transcribe_stop(self.should_stop, self.transcript_only);
        let result = self.provider.transcribe(&wav_path_str, cancel);
        // Stop may race with a reply already in the pipe. Translate and
        // respond drop that turn so shutdown does not start another model
        // request. Notes keeps a transcript it already has.
        if drop_transcript_after_stop(
            self.transcript_only,
            self.should_stop.is_some_and(LiveStop::requested),
        ) {
            return false;
        }
        match result {
            Ok(None) => false,
            Ok(Some(text)) => {
                self.deliver_transcript(utterance_index, duration_ms, text, note, speaker)
            }
            Err(e) => {
                (self.on_event)(build_error_event(format!(
                    "[utterance {utterance_index}] transcription error: {e}"
                )));
                false
            }
        }
    }

    fn deliver_transcript(
        &self,
        utterance_index: usize,
        duration_ms: u64,
        text: String,
        note: UtteranceNote<'_>,
        speaker: Option<&mut Speaker<'_>>,
    ) -> bool {
        if !record_notes_line(
            note.notes,
            note.elapsed,
            note.source,
            &text,
            utterance_index,
            self.on_event,
        ) {
            return false;
        }
        let event = match build_transcript_event(
            utterance_index,
            text.clone(),
            self.provider_name.to_string(),
            true,
            duration_ms,
            note.source,
        ) {
            Ok(event) => event,
            Err(message) => {
                (self.on_event)(build_error_event(format!(
                    "[utterance {utterance_index}] {message}"
                )));
                return false;
            }
        };
        (self.on_event)(event);

        if self.transcript_only {
            return false;
        }
        let (Some(processor), Some(process_mode), Some(synthesizer)) =
            (self.processor, self.process_mode, self.synthesizer)
        else {
            (self.on_event)(build_error_event(format!(
                "[utterance {utterance_index}] processor error: process stage was not built"
            )));
            return false;
        };

        match processor.process(&text, process_mode) {
            Ok(Some(output)) => {
                // The rendered text is both the UI payload and the
                // thing to speak, so keep a copy before the event
                // takes ownership. The guard's verdict travels in
                // the event either way: silent in the room,
                // visible on screen.
                (self.on_event)(build_output_event(utterance_index, &output));

                // A blocked reply, including every respond reply in v1,
                // is shown and never synthesized. `synthesize_output`
                // is that gate. Return false: no speaker time was
                // consumed, so the caller must keep listening.
                match synthesize_output(process_mode, &output, synthesizer, self.target_language) {
                    Ok(Some((speech, chunk))) => {
                        let duration_ms = chunk_duration_ms(&chunk);
                        (self.on_event)(build_speech_event(
                            utterance_index,
                            speech.text,
                            speech.language,
                            duration_ms,
                            chunk.is_final,
                        ));

                        let Some(speaker) = speaker else {
                            (self.on_event)(build_error_event(format!(
                                "[utterance {utterance_index}] playback error: no player for this utterance"
                            )));
                            return false;
                        };
                        if let Err(e) = speaker.speak(utterance_index, &chunk) {
                            (self.on_event)(build_error_event(format!(
                                "[utterance {utterance_index}] playback error: {e}"
                            )));
                        }
                        true
                    }
                    Ok(None) => false,
                    Err(e) => {
                        (self.on_event)(build_error_event(format!(
                            "[utterance {utterance_index}] speech error: {e}"
                        )));
                        false
                    }
                }
            }
            // Deliberate silence: the transcript already went out and
            // there is nothing to render.
            Ok(None) => false,
            // A failing processor is reported, not swallowed: the
            // user heard/read a transcript and deserves to know why
            // no translation followed.
            Err(e) => {
                (self.on_event)(build_error_event(format!(
                    "[utterance {utterance_index}] processor error: {e}"
                )));
                false
            }
        }
    }
}

/// Transcribe one WAV in notes mode and stop.
///
/// No capture device, no processor, and no synthesizer. The caller has
/// already validated `config`. A path that is missing or not a WAV is an
/// error. The file is left in place: this is the user's recording, not a
/// temporary utterance the live loop wrote. The notes line is appended
/// before the transcript event, so it is on disk before the session stops.
///
/// Returns the session notes file. `notes_dir` is created if missing.
pub fn run_notes_file<F>(
    config: &AppRuntimeConfig,
    wav_path: &Path,
    notes_dir: &Path,
    on_event: F,
) -> Result<PathBuf>
where
    F: Fn(AppEvent),
{
    let source = match config.audio_source {
        AudioSource::Both => {
            anyhow::bail!(
                "--source both needs --file for the microphone and --remote-file for system audio"
            )
        }
        source => source,
    };
    run_notes_files_with_stop(config, notes_dir, &[(wav_path, source)], None, on_event)
}

/// Transcribe labeled WAVs in order and append each line before the next.
///
/// `parts` are `(path, side)`. A side of [`AudioSource::Both`] is rejected:
/// each utterance names the microphone or system audio. This is the
/// no-device path for a notes session, including both sides when the
/// machine has neither a microphone nor a loopback.
pub fn run_notes_files<F>(
    config: &AppRuntimeConfig,
    notes_dir: &Path,
    parts: &[(&Path, AudioSource)],
    on_event: F,
) -> Result<PathBuf>
where
    F: Fn(AppEvent),
{
    run_notes_files_with_stop(config, notes_dir, parts, None, on_event)
}

/// [`run_notes_file`] plus the CLI stop flag.
///
/// `--file` blocks inside the provider. `should_stop` is the same
/// [`LiveStop`] the live runner passes, which is what
/// `install_ctrl_c_stop` feeds. `local-whisper` kills its worker when
/// that flag flips, so a stop during the HTTP call still ends in
/// `[status] stopped` without waiting out the request timeout.
pub fn run_notes_file_with_stop<F>(
    config: &AppRuntimeConfig,
    wav_path: &Path,
    notes_dir: &Path,
    should_stop: Option<&LiveStop<'_>>,
    on_event: F,
) -> Result<PathBuf>
where
    F: Fn(AppEvent),
{
    let source = match config.audio_source {
        AudioSource::Both => {
            anyhow::bail!(
                "--source both needs --file for the microphone and --remote-file for system audio"
            )
        }
        source => source,
    };
    run_notes_files_with_stop(
        config,
        notes_dir,
        &[(wav_path, source)],
        should_stop,
        on_event,
    )
}

/// Same as [`run_notes_files`], and the stop flag the Ctrl-C handler sets.
pub fn run_notes_files_with_stop<F>(
    config: &AppRuntimeConfig,
    notes_dir: &Path,
    parts: &[(&Path, AudioSource)],
    should_stop: Option<&LiveStop<'_>>,
    on_event: F,
) -> Result<PathBuf>
where
    F: Fn(AppEvent),
{
    let provider = transcription::build_provider(&config.transcription_provider)?;
    run_notes_file_with(
        config,
        notes_dir,
        parts,
        provider.as_ref(),
        should_stop,
        on_event,
    )
}

pub fn run_notes_file_with<F>(
    config: &AppRuntimeConfig,
    notes_dir: &Path,
    parts: &[(&Path, AudioSource)],
    provider: &dyn crate::transcription::LocalTranscriptionProvider,
    should_stop: Option<&LiveStop<'_>>,
    on_event: F,
) -> Result<PathBuf>
where
    F: Fn(AppEvent),
{
    if process_mode_for(config).is_some() {
        anyhow::bail!(
            "--file is the no-microphone path for --mode notes; drop --file or pass --mode notes"
        );
    }
    if parts.is_empty() {
        anyhow::bail!("notes file path needs at least one WAV");
    }
    let mut durations = Vec::with_capacity(parts.len());
    for (wav_path, source) in parts {
        if TranscriptSpeaker::from_audio_source(*source).is_none() {
            anyhow::bail!("a notes utterance source must be mic or system, not both");
        }
        if !wav_path.is_file() {
            anyhow::bail!("no such WAV: {}", wav_path.display());
        }
        // A bad file must fail before the notes file exists and before
        // Listening, including a bad second file in a both-source run.
        durations.push(notes_wav_duration_ms(wav_path)?);
    }
    println!("provider: {}", provider.name());
    println!("mode:    notes (transcript only; processor and synthesizer are not used)");
    let mut notes = NotesWriter::create_session(notes_dir, SystemTime::now())
        .with_context(|| format!("create notes file in {}", notes_dir.display()))?;
    println!("notes:   {}", notes.path().display());
    let started = Instant::now();
    on_event(AppEvent::StatusChanged(AppStatus::Listening));
    if should_stop.is_some_and(LiveStop::requested) {
        on_event(AppEvent::StatusChanged(AppStatus::Stopped));
        return Ok(notes.path().to_path_buf());
    }
    for (offset, ((wav_path, source), duration_ms)) in parts.iter().zip(durations).enumerate() {
        let index = offset + 1;
        println!("file:    {}", wav_path.display());
        let wav_path_str = wav_path.to_string_lossy().to_string();
        match provider.transcribe(&wav_path_str, should_stop) {
            Ok(Some(text)) => {
                let elapsed = started.elapsed();
                if !record_notes_line(Some(&mut notes), elapsed, *source, &text, index, &on_event) {
                    continue;
                }
                let event = build_transcript_event(
                    index,
                    text,
                    config.transcription_provider.clone(),
                    true,
                    duration_ms,
                    *source,
                )
                .map_err(anyhow::Error::msg)?;
                on_event(event);
            }
            Ok(None) => {}
            Err(err) if should_stop.is_some_and(LiveStop::requested) => {
                let _ = err;
            }
            Err(err) => {
                let message = format!("[utterance {index}] transcription error: {err}");
                on_event(build_error_event(message.clone()));
                return Err(err.context(message));
            }
        }
        if should_stop.is_some_and(LiveStop::requested) {
            break;
        }
    }
    on_event(AppEvent::StatusChanged(AppStatus::Stopped));
    Ok(notes.path().to_path_buf())
}

/// Discard capture until the gate allows draining again.
///
/// Runs **after** playback returned (`end_speaking`) and after the caller
/// cleared the buffer, so the only thing still blocking is the reverb tail.
/// Anything captured during this window is thrown away too: it can be room
/// reverb or the device's own output latency. The wait is the remaining
/// tail, not a whole capture tick: a 250 ms tail must not throw away the
/// rest of a 1 s chunk. Both buffers are cleared only for that wait.
/// Draining the playback backlog is deliberately not this function's job —
/// that is `MicInput::clear`, because a single chunk can outlast the whole
/// tail and the leftovers would then be transcribed as our own voice. The
/// pure decision lives in [`crate::audio::gate::HalfDuplexGate::drain_allowed`].
fn discard_blocked_capture(
    mic: &MicInput,
    chunk_size: usize,
    tick: Duration,
    captured_ms: u64,
    gate: &mut HalfDuplexGate,
    also: Option<&MicInput>,
) {
    discard_blocked_capture_with(
        gate,
        tick,
        captured_ms,
        || mic.next_chunk(chunk_size).is_some(),
        thread::sleep,
        || drop_capture_buffers(mic, also),
    );
}

/// How long to wait when the capture buffer is empty.
///
/// Never longer than the tail still left, and never longer than one tick.
/// A zero tail still waits one millisecond so the loop cannot spin.
fn tail_wait(tail_remaining_ms: u64, tick: Duration) -> Duration {
    let tick = if tick.is_zero() {
        Duration::from_millis(1)
    } else {
        tick
    };
    if tail_remaining_ms == 0 {
        return Duration::from_millis(1);
    }
    Duration::from_millis(tail_remaining_ms).min(tick)
}

/// The loop [`discard_blocked_capture`] runs. Injected so a test can see
/// the wait and the clears without a capture device.
fn discard_blocked_capture_with(
    gate: &mut HalfDuplexGate,
    tick: Duration,
    captured_ms: u64,
    mut next_chunk: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
    mut clear: impl FnMut(),
) {
    while !gate.drain_allowed() {
        if next_chunk() {
            let step = if captured_ms == 0 {
                tail_wait(gate.tail_remaining_ms(), tick).as_millis() as u64
            } else {
                captured_ms
            };
            gate.advance(step);
            clear();
        } else {
            let wait = tail_wait(gate.tail_remaining_ms(), tick);
            sleep(wait);
            gate.advance(wait.as_millis() as u64);
            clear();
        }
    }
}

fn drop_capture_buffers(mic: &MicInput, also: Option<&MicInput>) {
    let _ = mic.clear();
    if let Some(other) = also {
        let _ = other.clear();
    }
}

/// Append one notes line for a single capture side.
///
/// Returns `false` when `source` is [`AudioSource::Both`]: that value is a
/// session mode, and storing it would make the utterance's source a lie.
/// A disk error is reported and still returns `true` so the transcript
/// event is not dropped.
fn record_notes_line<F>(
    notes: Option<&mut NotesWriter>,
    elapsed: Duration,
    source: AudioSource,
    text: &str,
    utterance_index: usize,
    on_event: &F,
) -> bool
where
    F: Fn(AppEvent),
{
    let Some(who) = TranscriptSpeaker::from_audio_source(source) else {
        on_event(build_error_event(format!(
            "[utterance {utterance_index}] internal error: utterance source must be mic or system"
        )));
        return false;
    };
    if let Some(writer) = notes
        && let Err(err) = writer.append_utterance(elapsed, who, text)
    {
        on_event(build_error_event(format!(
            "[utterance {utterance_index}] notes error: {err}"
        )));
    }
    true
}

/// Notes artifacts for a session whose capture devices are already open.
///
/// Translate and respond keep the caller's chunk directory and write no
/// markdown. Notes creates `session-<millis>/` under that directory and
/// the sibling markdown file. Call this only after `play` succeeds, so a
/// rejected Start leaves neither behind. If the markdown file cannot be
/// created, the empty session directory is removed.
fn open_notes_after_devices(
    config: &AppRuntimeConfig,
    chunk_dir: &Path,
) -> Result<(PathBuf, Option<NotesWriter>)> {
    if process_mode_for(config).is_some() {
        return Ok((chunk_dir.to_path_buf(), None));
    }
    let session = notes_session_dir(chunk_dir)?;
    match open_notes_session(config, chunk_dir) {
        Ok(notes) => Ok((session, notes)),
        Err(err) => {
            let _ = fs::remove_dir(&session);
            Err(err)
        }
    }
}

fn open_notes_session(config: &AppRuntimeConfig, output_dir: &Path) -> Result<Option<NotesWriter>> {
    if process_mode_for(config).is_some() {
        return Ok(None);
    }
    let dir = notes_dir_beside(output_dir);
    let writer = NotesWriter::create_session(&dir, SystemTime::now())
        .with_context(|| format!("create notes file in {}", dir.display()))?;
    println!("notes:   {}", writer.path().display());
    Ok(Some(writer))
}

/// `output/live_chunks` -> `output/notes`, and the same sibling under the
/// desktop app-data directory.
fn notes_dir_beside(live_chunks_dir: &Path) -> PathBuf {
    match live_chunks_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("notes"),
        _ => PathBuf::from(crate::config::NOTES_DIR),
    }
}

/// One capture side's endpoint state. `Both` is rejected: a side is the
/// microphone or system audio.
struct SideCapture {
    source: AudioSource,
    state: EndpointState,
    pending: Vec<f32>,
}

impl SideCapture {
    fn new(source: AudioSource) -> Option<Self> {
        match source {
            AudioSource::Mic | AudioSource::System => Some(Self {
                source,
                state: EndpointState::new(),
                pending: Vec::new(),
            }),
            AudioSource::Both => None,
        }
    }
}

/// Drop audio captured while this side was playing our own voice.
fn abandon_open_side(side: &mut SideCapture) {
    side.state.reset();
    side.pending.clear();
}

enum FrameOutcome {
    Continue,
    Discard,
    Utterance { frames: usize, samples: Vec<f32> },
}

/// Feed one frame into one side. The closed utterance's source is
/// [`SideCapture::source`], which is never [`AudioSource::Both`].
fn accept_frame(
    side: &mut SideCapture,
    samples: &[f32],
    is_speech: bool,
    config: &EndpointConfig,
) -> FrameOutcome {
    if side.state.is_open() || is_speech {
        side.pending.extend_from_slice(samples);
    }
    match endpoint::advance(&mut side.state, is_speech, config) {
        EndpointDecision::Continue => FrameOutcome::Continue,
        EndpointDecision::Discard => {
            side.pending.clear();
            FrameOutcome::Discard
        }
        EndpointDecision::Utterance { frames } => FrameOutcome::Utterance {
            frames,
            samples: std::mem::take(&mut side.pending),
        },
    }
}

struct TranscriptJob {
    index: usize,
    source: AudioSource,
    wav_path: PathBuf,
    duration_ms: u64,
    elapsed: Duration,
}

struct TranscriptReply {
    index: usize,
    source: AudioSource,
    duration_ms: u64,
    elapsed: Duration,
    wav_path: PathBuf,
    text: std::result::Result<String, String>,
}

struct DualCapture<'a, F> {
    config: &'a AppRuntimeConfig,
    output_dir: &'a Path,
    seconds: Option<u64>,
    should_stop: Option<&'a LiveStop<'a>>,
    on_event: &'a F,
    provider: &'a dyn LocalTranscriptionProvider,
    provider_name: &'a str,
    processor: Option<&'a dyn Processor>,
    process_mode: Option<&'a ProcessMode>,
    synthesizer: Option<&'a dyn Synthesizer>,
    player: &'a mut dyn Player,
    mic: MicInput,
    system: MicInput,
}

/// Capture the microphone and system audio together.
///
/// Each side has its own [`EndpointState`]. Closed utterances are sent on
/// a channel to one transcription thread, in the order they closed. Replies
/// come back in that same order. `should_stop` drops an open utterance on
/// each side and then drops the job sender so the worker exits after the
/// utterance it has already started.
fn run_dual_capture<F>(session: DualCapture<'_, F>) -> Result<()>
where
    F: Fn(AppEvent),
{
    let DualCapture {
        config,
        output_dir,
        seconds,
        should_stop,
        on_event,
        provider,
        provider_name,
        processor,
        process_mode,
        synthesizer,
        player,
        mic,
        system,
    } = session;

    println!("source:  microphone and system audio");
    println!("mic:     {}", mic.input().device_label());
    println!("system:  {}", system.input().device_label());
    let mic_rate = mic.sample_rate();
    let system_rate = system.sample_rate();
    let mic_chunk = mic.chunk_size(config.chunk_duration_ms)?;
    let system_chunk = system.chunk_size(config.chunk_duration_ms)?;
    println!(
        "chunk:   {} ms (mic {mic_chunk} samples @ {mic_rate} Hz, system {system_chunk} samples @ {system_rate} Hz)",
        config.chunk_duration_ms
    );
    match seconds {
        Some(s) => println!("duration: {s} s\n"),
        None => println!("duration: until stopped\n"),
    }
    mic.play()?;
    system.play()?;
    let (notes_output, mut notes) = open_notes_after_devices(config, output_dir)?;
    let output_dir = notes_output.as_path();
    println!("output:  {}/", output_dir.display());
    on_event(AppEvent::StatusChanged(AppStatus::Listening));

    let started = Instant::now();
    let total_duration = seconds.map(Duration::from_secs);
    let tick = Duration::from_millis(config.chunk_duration_ms);
    let endpoint_config = EndpointConfig {
        chunk_duration_ms: config.chunk_duration_ms,
        hangover_ms: config.hangover_ms,
        min_speech_ms: config.min_speech_ms,
        max_utterance_ms: config.max_utterance_ms,
    };
    let mut mic_side = SideCapture::new(AudioSource::Mic).expect("mic is a side");
    let mut system_side = SideCapture::new(AudioSource::System).expect("system is a side");
    let utterance_index = Cell::new(0_usize);
    let threshold = config.volume_threshold;
    let (job_tx, job_rx) = mpsc::channel::<TranscriptJob>();
    let (reply_tx, reply_rx) = mpsc::channel::<TranscriptReply>();

    thread::scope(|scope| -> Result<()> {
        scope.spawn(move || {
            while let Ok(job) = job_rx.recv() {
                // A notes flush enqueues both sides after Stop is set.
                // Passing the raised flag would drop You and Remote.
                // An in-flight request still receives the flag.
                let cancel = transcribe_stop(should_stop, process_mode.is_none());
                let text = match provider.transcribe(&job.wav_path.to_string_lossy(), cancel) {
                    Ok(None) => {
                        // No reply is coming, so this is the only chance
                        // to delete a translate/respond temp WAV.
                        release_utterance_wav(process_mode.is_none(), &job.wav_path, job.index);
                        continue;
                    }
                    Ok(Some(text)) => Ok(text),
                    Err(_) if cancel.is_some_and(LiveStop::requested) => {
                        release_utterance_wav(process_mode.is_none(), &job.wav_path, job.index);
                        continue;
                    }
                    Err(err) => Err(err.to_string()),
                };
                let reply = TranscriptReply {
                    index: job.index,
                    source: job.source,
                    duration_ms: job.duration_ms,
                    elapsed: job.elapsed,
                    wav_path: job.wav_path,
                    text,
                };
                if reply_tx.send(reply).is_err() {
                    break;
                }
            }
        });

        let mut gate = HalfDuplexGate::with_default_tail();
        let captured_ms = mic_chunk as u64 * 1_000 / (mic_rate as u64 * mic.channels() as u64);
        let mut speaker = Speaker {
            player,
            gate: &mut gate,
            mic: &mic,
            chunk_size: mic_chunk,
            tick,
            captured_ms,
            spoken: 0,
            spoken_ms: 0,
            also_clear: Some(&system),
        };
        let target_lang = config.target_language.clone();
        let stages = UtteranceStages {
            provider,
            should_stop,
            provider_name,
            processor,
            process_mode,
            synthesizer,
            transcript_only: process_mode.is_none(),
            on_event,
            output_dir,
            sample_rate: mic_rate,
            channels: mic.channels(),
            chunk_duration_ms: config.chunk_duration_ms,
            target_language: &target_lang,
        };

        let enqueue = |side: &mut SideCapture,
                       samples: &[f32],
                       sample_rate: u32,
                       channels: u16,
                       tx: &mpsc::Sender<TranscriptJob>|
         -> Result<()> {
            let avg = calculate_average_volume(samples);
            let is_speech = should_transcribe_chunk(avg, threshold);
            match accept_frame(side, samples, is_speech, &endpoint_config) {
                FrameOutcome::Continue => Ok(()),
                FrameOutcome::Discard => {
                    println!(
                        "{} discarded (below {} ms of speech)",
                        live_utterance_status_message(utterance_index.get() + 1, "burst"),
                        endpoint_config.min_speech_ms,
                    );
                    Ok(())
                }
                FrameOutcome::Utterance { frames, samples } => {
                    // Notes keeps a closed utterance on stop. Translate and
                    // respond drop it so shutdown does not start another
                    // model request.
                    let stop_requested = should_stop.is_some_and(LiveStop::requested);
                    if stop_requested && process_mode.is_some() {
                        return Ok(());
                    }
                    let index = utterance_index.get() + 1;
                    utterance_index.set(index);
                    let filename = format_live_utterance_filename(index);
                    let wav_path = output_dir.join(&filename);
                    write_chunk_wav(&wav_path, &samples, channels, sample_rate).with_context(
                        || format!("write live utterance WAV {}", wav_path.display()),
                    )?;
                    let duration_ms = endpoint::frames_to_ms(frames, config.chunk_duration_ms);
                    println!(
                        "{} ({} ms) | saved {}",
                        live_utterance_status_message(index, "speech"),
                        duration_ms,
                        wav_path.display(),
                    );
                    let _ = tx.send(TranscriptJob {
                        index,
                        source: side.source,
                        wav_path,
                        duration_ms,
                        elapsed: started.elapsed(),
                    });
                    Ok(())
                }
            }
        };

        let mut handle_reply = |reply: TranscriptReply| -> bool {
            // Notes keeps the WAV. Translate and respond only needed it
            // for the provider call.
            release_utterance_wav(process_mode.is_none(), &reply.wav_path, reply.index);
            // Stop may race with a reply already in the pipe. The drain
            // after the capture loop is exactly that race: translate and
            // respond must not process, synthesize, or play it. Notes
            // keeps a transcript it already has.
            if drop_transcript_after_stop(
                stages.transcript_only,
                should_stop.is_some_and(LiveStop::requested),
            ) {
                return false;
            }
            match reply.text {
                Ok(text) => stages.deliver_transcript(
                    reply.index,
                    reply.duration_ms,
                    text,
                    UtteranceNote {
                        source: reply.source,
                        notes: notes.as_mut(),
                        elapsed: reply.elapsed,
                    },
                    Some(&mut speaker),
                ),
                Err(err) => {
                    (stages.on_event)(build_error_event(format!(
                        "[utterance {}] transcription error: {err}",
                        reply.index
                    )));
                    false
                }
            }
        };

        let limit = SessionLimit {
            started,
            total_duration,
            should_stop,
        };
        let drive = |side: &mut SideCapture,
                     input: &MicInput,
                     chunk_size: usize,
                     sample_rate: u32,
                     channels: u16,
                     tx: &mpsc::Sender<TranscriptJob>|
         -> Result<()> {
            // Checked before every pull. A source that always has another
            // chunk would otherwise never return to the outer loop, so the
            // timer and Stop would be ignored.
            drain_side_until_session_ends(
                || input.next_chunk(chunk_size),
                &limit,
                |samples| enqueue(side, samples, sample_rate, channels, tx),
            )
        };
        let loop_result = (|| -> Result<()> {
            loop {
                if limit.reached() {
                    break;
                }
                thread::sleep(tick);
                while let Ok(reply) = reply_rx.try_recv() {
                    if handle_reply(reply) {
                        // Playback happened: the audio captured meanwhile
                        // was our own voice, so an open utterance on
                        // either side cannot span it.
                        abandon_open_side(&mut mic_side);
                        abandon_open_side(&mut system_side);
                    }
                }
                drive(
                    &mut mic_side,
                    &mic,
                    mic_chunk,
                    mic_rate,
                    mic.channels(),
                    &job_tx,
                )?;
                drive(
                    &mut system_side,
                    &system,
                    system_chunk,
                    system_rate,
                    system.channels(),
                    &job_tx,
                )?;
            }
            let cause = stop_cause_for(
                should_stop.is_some_and(LiveStop::requested),
                process_mode.is_none(),
            );
            for (side, rate, channels) in [
                (&mut mic_side, mic_rate, mic.channels()),
                (&mut system_side, system_rate, system.channels()),
            ] {
                match stop_flush(&side.state, &endpoint_config, side.pending.len(), cause) {
                    StopFlush::Speak { frames } => {
                        let samples = std::mem::take(&mut side.pending);
                        let index = utterance_index.get() + 1;
                        utterance_index.set(index);
                        let filename = format_live_utterance_filename(index);
                        let wav_path = output_dir.join(&filename);
                        write_chunk_wav(&wav_path, &samples, channels, rate)?;
                        let duration_ms = endpoint::frames_to_ms(frames, config.chunk_duration_ms);
                        let _ = job_tx.send(TranscriptJob {
                            index,
                            source: side.source,
                            wav_path,
                            duration_ms,
                            elapsed: started.elapsed(),
                        });
                    }
                    StopFlush::Drop => side.pending.clear(),
                }
            }
            Ok(())
        })();

        drop(job_tx);
        while let Ok(reply) = reply_rx.recv() {
            if handle_reply(reply) {
                abandon_open_side(&mut mic_side);
                abandon_open_side(&mut system_side);
            }
        }
        let spoken = speaker.spoken;
        let spoken_ms = speaker.spoken_ms;
        loop_result?;
        println!(
            "\nLive local transcription finished. {} utterance(s) processed, {spoken} spoken ({spoken_ms} ms).",
            utterance_index.get()
        );
        Ok(())
    })?;

    drop(mic);
    drop(system);
    on_event(AppEvent::StatusChanged(AppStatus::Stopped));
    if process_mode.is_some() {
        let _ = fs::remove_dir(output_dir);
    }
    Ok(())
}
/// When the capture loop should leave.
///
/// A raised stop flag ends the session. A finite window still ends it
/// when the flag is present but not yet set, so a CLI smoke test that
/// also installs Ctrl-C does not run forever. Tauri passes no window.
struct SessionLimit<'a> {
    started: Instant,
    total_duration: Option<Duration>,
    should_stop: Option<&'a LiveStop<'a>>,
}

impl SessionLimit<'_> {
    fn reached(&self) -> bool {
        if self.should_stop.is_some_and(LiveStop::requested) {
            return true;
        }
        self.total_duration
            .is_some_and(|limit| self.started.elapsed() >= limit)
    }
}

/// What one captured chunk told the drain to do next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkDrain {
    /// Keep pulling chunks.
    Continue,
    /// Stop pulling. Stop was pressed before a model request, and the
    /// outer check then ends the session.
    Stop,
}

/// Why `--source both` cannot open one device for both sides.
///
/// `None` means the labels name two devices. The message is the error a
/// session returns when the microphone id is actually the loopback.
fn both_sides_share_one_device(mic_label: &str, system_label: &str) -> Option<String> {
    if labels_name_the_same_device(mic_label, system_label) {
        Some(format!(
            "microphone and system audio both use \"{}\"; --source both needs a microphone and a separate loopback, so point --input-device at the microphone",
            mic_label.trim()
        ))
    } else {
        None
    }
}

/// Pull one capture side until it runs dry or the session ends.
///
/// The limit is read before every pull, same as
/// [`drain_chunks_until_session_ends`]. A side whose buffer never returns
/// `None` must still notice Stop and the capture timer.
fn drain_side_until_session_ends(
    mut next_chunk: impl FnMut() -> Option<Vec<f32>>,
    limit: &SessionLimit<'_>,
    mut on_chunk: impl FnMut(&[f32]) -> Result<()>,
) -> Result<()> {
    while !limit.reached() {
        let Some(samples) = next_chunk() else {
            break;
        };
        on_chunk(&samples)?;
    }
    Ok(())
}

/// Pull chunks until the session limit or until `next_chunk` runs dry.
///
/// The limit has to be read before every pull. A source that never
/// returns `None` stays inside the pull loop, and a check that runs only
/// before that loop never gets another turn.
fn drain_chunks_until_session_ends(
    mut next_chunk: impl FnMut() -> Option<Vec<f32>>,
    tick: Duration,
    limit: &SessionLimit<'_>,
    mut on_chunk: impl FnMut(&[f32]) -> Result<ChunkDrain>,
) -> Result<()> {
    loop {
        if limit.reached() {
            break;
        }
        thread::sleep(tick);
        while !limit.reached() {
            let Some(samples) = next_chunk() else {
                break;
            };
            if on_chunk(&samples)? == ChunkDrain::Stop {
                break;
            }
        }
    }
    Ok(())
}

// ===== Unit tests ========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processor::OutputKind;
    use crate::synthesis::MockSynthesizer;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // ---- format_live_utterance_filename --------------------------------

    #[test]
    fn format_live_utterance_filename_001() {
        assert_eq!(format_live_utterance_filename(1), "live_utterance_001.wav");
    }

    #[test]
    fn format_live_utterance_filename_012() {
        assert_eq!(format_live_utterance_filename(12), "live_utterance_012.wav");
    }

    #[test]
    fn format_live_utterance_filename_123() {
        assert_eq!(
            format_live_utterance_filename(123),
            "live_utterance_123.wav"
        );
    }

    // ---- should_transcribe_chunk ---------------------------------------

    #[test]
    fn should_transcribe_below_threshold_returns_false() {
        assert!(!should_transcribe_chunk(0.005_f32, 0.01_f32));
    }

    #[test]
    fn should_transcribe_equal_to_threshold_returns_false() {
        assert!(!should_transcribe_chunk(0.01_f32, 0.01_f32));
    }

    #[test]
    fn should_transcribe_above_threshold_returns_true() {
        assert!(should_transcribe_chunk(0.02_f32, 0.01_f32));
    }

    // ---- output_may_be_synthesized -------------------------------------

    fn translate_mode() -> ProcessMode {
        ProcessMode::Translate {
            source_language: "es".to_string(),
            target_language: "es".to_string(),
        }
    }

    fn respond_mode() -> ProcessMode {
        ProcessMode::Respond {
            source_language: "es".to_string(),
            target_language: "es".to_string(),
            policy: crate::processor::RespondPolicy::default(),
        }
    }

    fn output(kind: OutputKind, blocked: Option<crate::processor::BlockReason>) -> Output {
        Output {
            kind,
            source_text: "hola".to_string(),
            text: "hola".to_string(),
            source_language: "es".to_string(),
            target_language: "es".to_string(),
            is_final: true,
            blocked,
        }
    }

    #[test]
    fn unblocked_translate_output_may_be_synthesized() {
        assert!(output_may_be_synthesized(
            &translate_mode(),
            &output(OutputKind::Translate, None)
        ));
    }

    #[test]
    fn blocked_translate_output_may_not_be_synthesized() {
        assert!(!output_may_be_synthesized(
            &translate_mode(),
            &output(
                OutputKind::Translate,
                Some(crate::processor::BlockReason::Money)
            )
        ));
    }

    /// A processor that forgets its own block, or labels a respond reply as
    /// a translation, must not get it onto the speakers either.
    #[test]
    fn respond_mode_may_never_reach_synthesis() {
        assert!(!output_may_be_synthesized(
            &respond_mode(),
            &output(OutputKind::Respond, None)
        ));
        assert!(!output_may_be_synthesized(
            &respond_mode(),
            &output(
                OutputKind::Respond,
                Some(crate::processor::BlockReason::ApprovalRequired)
            )
        ));
        assert!(!output_may_be_synthesized(
            &respond_mode(),
            &output(OutputKind::Translate, None)
        ));
    }

    // ---- synthesize_output ---------------------------------------------

    #[test]
    fn an_allowed_translate_output_is_synthesized() {
        let rendered = synthesize_output(
            &translate_mode(),
            &output(OutputKind::Translate, None),
            &MockSynthesizer::new(),
            "es",
        )
        .expect("the mock synthesizer never fails");
        assert!(rendered.is_some());
    }

    #[test]
    fn a_blocked_translate_output_is_not_synthesized() {
        let rendered = synthesize_output(
            &translate_mode(),
            &output(
                OutputKind::Translate,
                Some(crate::processor::BlockReason::Money),
            ),
            &MockSynthesizer::new(),
            "es",
        )
        .expect("the mock synthesizer never fails");
        assert!(rendered.is_none());
    }

    /// The regression Qodo named: this drives the runner's own synthesis
    /// call with an unblocked respond output, so reverting the gate to
    /// `output.blocked.is_some()` makes this fail.
    #[test]
    fn an_unblocked_respond_output_is_not_synthesized() {
        let rendered = synthesize_output(
            &respond_mode(),
            &output(OutputKind::Respond, None),
            &MockSynthesizer::new(),
            "es",
        )
        .expect("the mock synthesizer never fails");
        assert!(rendered.is_none());
    }

    // ---- playback_can_occur --------------------------------------------

    fn respond_app_mode() -> AppMode {
        AppMode::Respond {
            policy: crate::processor::RespondPolicy::default(),
        }
    }

    #[test]
    fn translate_mode_opens_the_player_unless_dry_run() {
        assert!(playback_can_occur(&AppMode::Translate, false));
        assert!(!playback_can_occur(&AppMode::Translate, true));
    }

    /// Screen-only replies must not need an output device, even when the
    /// user picked Piper.
    #[test]
    fn respond_mode_never_opens_the_player() {
        assert!(!playback_can_occur(&respond_app_mode(), false));
        assert!(!playback_can_occur(&respond_app_mode(), true));
    }

    #[test]
    fn notes_mode_never_opens_the_player() {
        assert!(!playback_can_occur(&AppMode::Notes, false));
        assert!(!playback_can_occur(&AppMode::Notes, true));
    }

    // ---- live_utterance_status_message ----------------------------------

    #[test]
    fn status_message_contains_utterance_index() {
        let msg = live_utterance_status_message(5, "speech");
        assert!(
            msg.contains("5"),
            "message should contain utterance index 5, got: {msg}"
        );
    }

    #[test]
    fn status_message_contains_status() {
        let msg = live_utterance_status_message(3, "discarded");
        assert!(
            msg.contains("discarded"),
            "message should contain status 'discarded', got: {msg}"
        );
    }

    #[test]
    fn status_message_is_readable() {
        let msg = live_utterance_status_message(2, "speech");
        assert!(
            msg.starts_with("[utterance "),
            "message should start with '[utterance ', got: {msg}"
        );
    }

    // ---- stop_flush -----------------------------------------------------
    //
    // The bug these pin down: stopping a session while an utterance was open
    // used to drop `pending_samples`, so the last turn never reached the
    // provider. `advance` is driven directly here instead of the capture loop
    // so the decision runs without CPAL.

    fn endpoint_config(
        chunk_duration_ms: u64,
        hangover_ms: u64,
        min_speech_ms: u64,
    ) -> EndpointConfig {
        EndpointConfig {
            chunk_duration_ms,
            hangover_ms,
            min_speech_ms,
            max_utterance_ms: 15_000,
        }
    }

    #[test]
    fn stop_flush_speaks_the_open_utterance() {
        let cfg = endpoint_config(1_000, 400, 200);
        let mut state = EndpointState::new();
        assert_eq!(
            endpoint::advance(&mut state, true, &cfg),
            EndpointDecision::Continue
        );
        assert!(state.is_open());

        // One 1 s window of speech is a kept utterance; the samples buffered
        // for it must reach the stages rather than be thrown away.
        assert_eq!(
            stop_flush(&state, &cfg, 16_000, StopCause::TimerExpired),
            StopFlush::Speak { frames: 1 }
        );
    }

    #[test]
    fn stop_flush_counts_trailing_silence_in_the_frame_total() {
        let cfg = endpoint_config(1_000, 3_000, 200);
        let mut state = EndpointState::new();
        endpoint::advance(&mut state, true, &cfg);
        endpoint::advance(&mut state, true, &cfg);
        // One silent frame is inside the 3 s hangover, so the utterance stays
        // open and the stop-time flush must still include it.
        assert_eq!(
            endpoint::advance(&mut state, false, &cfg),
            EndpointDecision::Continue
        );

        assert_eq!(
            stop_flush(&state, &cfg, 48_000, StopCause::TimerExpired),
            StopFlush::Speak { frames: 3 }
        );
    }

    #[test]
    fn stop_flush_drops_a_burst_below_min_speech() {
        // 250 ms of speech needs 3 frames of 100 ms, so a single speech frame
        // is noise: no event, no WAV, no provider call.
        let cfg = endpoint_config(100, 400, 250);
        let mut state = EndpointState::new();
        assert_eq!(
            endpoint::advance(&mut state, true, &cfg),
            EndpointDecision::Continue
        );
        assert!(state.is_open());

        assert_eq!(
            stop_flush(&state, &cfg, 1_600, StopCause::TimerExpired),
            StopFlush::Drop
        );
    }

    #[test]
    fn stop_flush_drops_when_no_utterance_is_open() {
        let cfg = endpoint_config(1_000, 400, 200);
        let state = EndpointState::new();

        assert_eq!(
            stop_flush(&state, &cfg, 0, StopCause::TimerExpired),
            StopFlush::Drop
        );
    }

    #[test]
    fn stop_flush_drops_an_open_utterance_holding_no_samples() {
        // Defensive: an open utterance with an empty buffer would otherwise
        // write a zero-length WAV and call the provider on it.
        let cfg = endpoint_config(1_000, 400, 200);
        let mut state = EndpointState::new();
        endpoint::advance(&mut state, true, &cfg);

        assert_eq!(
            stop_flush(&state, &cfg, 0, StopCause::TimerExpired),
            StopFlush::Drop
        );
    }

    #[test]
    fn stop_flush_drops_the_open_utterance_on_an_explicit_stop() {
        // Same state that speaks on a timer expiry: pressing Stop means "end
        // now", so a queued utterance must not start another model request.
        let cfg = endpoint_config(1_000, 400, 200);
        let mut state = EndpointState::new();
        endpoint::advance(&mut state, true, &cfg);

        assert_eq!(
            stop_flush(&state, &cfg, 16_000, StopCause::StopSignal),
            StopFlush::Drop
        );
        assert_eq!(
            stop_flush(&state, &cfg, 16_000, StopCause::TimerExpired),
            StopFlush::Speak { frames: 1 }
        );
    }

    // ---- notes mode ----------------------------------------------------
    //
    // The capture loop is CPAL and stays untested. These call the same
    // utterance function the loop calls, with mock-local, so a notes
    // session's "transcribe and stop" rule is pinned without a microphone.

    use crate::audio::chunk_recorder::write_chunk_wav;
    use crate::processor::processor::Output;
    use crate::transcription::mock_local::MockLocalProvider;

    /// Panics if notes mode reaches the process or synthesis stage.
    struct BombStage {
        calls: AtomicUsize,
    }

    impl Processor for BombStage {
        fn process(&self, _text: &str, _mode: &ProcessMode) -> anyhow::Result<Option<Output>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            panic!("notes mode must not call the processor");
        }
    }

    impl Synthesizer for BombStage {
        fn synthesize(&self, _speech: &Speech) -> anyhow::Result<Option<AudioChunk>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            panic!("notes mode must not call the synthesizer");
        }
    }

    struct CountingProcessor {
        calls: AtomicUsize,
    }

    impl Processor for CountingProcessor {
        fn process(&self, text: &str, mode: &ProcessMode) -> anyhow::Result<Option<Output>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let ProcessMode::Translate {
                source_language,
                target_language,
            } = mode
            else {
                panic!("the fixture is a translate call");
            };
            Ok(Some(Output {
                kind: OutputKind::Translate,
                source_text: text.to_string(),
                text: format!("rendered {text}"),
                source_language: source_language.clone(),
                target_language: target_language.clone(),
                is_final: true,
                blocked: None,
            }))
        }
    }

    struct SilentSynthesizer;

    impl Synthesizer for SilentSynthesizer {
        fn synthesize(&self, _speech: &Speech) -> anyhow::Result<Option<AudioChunk>> {
            Ok(None)
        }
    }

    fn notes_config() -> AppRuntimeConfig {
        AppRuntimeConfig {
            mode: AppMode::Notes,
            transcription_provider: "mock-local".to_string(),
            ..AppRuntimeConfig::default()
        }
    }

    fn write_one_second_wav(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("sample.wav");
        write_chunk_wav(&path, &[0.2_f32; 16_000], 1, 16_000).expect("wav");
        path
    }

    fn fresh_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tardis-notes-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn process_mode_for_notes_is_none_and_the_others_carry_languages() {
        let notes = notes_config();
        assert!(process_mode_for(&notes).is_none());

        let translate = AppRuntimeConfig::default();
        match process_mode_for(&translate) {
            Some(ProcessMode::Translate {
                source_language,
                target_language,
            }) => {
                assert_eq!(source_language, translate.source_language);
                assert_eq!(target_language, translate.target_language);
            }
            other => panic!("translate must build a process mode, got {other:?}"),
        }

        let respond = AppRuntimeConfig {
            mode: AppMode::Respond {
                policy: crate::processor::processor::RespondPolicy {
                    host_names: vec!["Ana".to_string()],
                    answer_questions_only: true,
                    require_name: true,
                    allow_commitments: false,
                },
            },
            ..AppRuntimeConfig::default()
        };
        assert!(matches!(
            process_mode_for(&respond),
            Some(ProcessMode::Respond { .. })
        ));
    }

    #[test]
    fn notes_mode_transcribes_with_mock_local_and_skips_later_stages() {
        let dir = fresh_dir("skip");
        let wav = write_one_second_wav(&dir);
        let provider = MockLocalProvider::new();
        let bomb = BombStage {
            calls: AtomicUsize::new(0),
        };
        let mode = ProcessMode::Translate {
            source_language: "en".to_string(),
            target_language: "es".to_string(),
        };
        let events = std::sync::Mutex::new(Vec::new());
        let stages = UtteranceStages {
            provider: &provider,
            should_stop: None,
            provider_name: "mock-local",
            processor: Some(&bomb),
            process_mode: Some(&mode),
            synthesizer: Some(&bomb),
            transcript_only: true,
            on_event: &|event| events.lock().expect("events").push(event),
            output_dir: &dir,
            sample_rate: 16_000,
            channels: 1,
            chunk_duration_ms: 1_000,
            target_language: "es",
        };

        let spoke = stages.transcribe_process_and_speak(
            1,
            1_000,
            &wav,
            UtteranceNote {
                source: AudioSource::Mic,
                notes: None,
                elapsed: Duration::from_secs(0),
            },
            None,
        );

        assert!(!spoke);
        assert_eq!(bomb.calls.load(Ordering::SeqCst), 0);
        let events = events.lock().expect("events");
        assert_eq!(events.len(), 1);
        match &events[0] {
            AppEvent::Transcript(transcript) => {
                assert_eq!(transcript.text, "mock transcript for sample.wav");
                assert_eq!(transcript.provider, "mock-local");
                assert_eq!(transcript.chunk_index, 1);
                assert!(transcript.is_final);
                assert_eq!(transcript.duration_ms, 1_000);
                assert_eq!(transcript.source, AudioSource::Mic);
                assert_eq!(
                    transcript.speaker,
                    crate::app::events::TranscriptSpeaker::You
                );
            }
            other => panic!("expected one transcript, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_audio_transcript_is_attributed_to_remote() {
        let dir = fresh_dir("remote");
        let wav = write_one_second_wav(&dir);
        let provider = MockLocalProvider::new();
        let events = std::sync::Mutex::new(Vec::new());
        let stages = UtteranceStages {
            provider: &provider,
            should_stop: None,
            provider_name: "mock-local",
            processor: None,
            process_mode: None,
            synthesizer: None,
            transcript_only: true,
            on_event: &|event| events.lock().expect("events").push(event),
            output_dir: &dir,
            sample_rate: 16_000,
            channels: 1,
            chunk_duration_ms: 1_000,
            target_language: "es",
        };

        let spoke = stages.transcribe_process_and_speak(
            1,
            1_000,
            &wav,
            UtteranceNote {
                source: AudioSource::System,
                notes: None,
                elapsed: Duration::from_secs(0),
            },
            None,
        );

        assert!(!spoke);
        let events = events.lock().expect("events");
        match &events[0] {
            AppEvent::Transcript(transcript) => {
                assert_eq!(transcript.source, AudioSource::System);
                assert_eq!(
                    transcript.speaker,
                    crate::app::events::TranscriptSpeaker::Remote
                );
            }
            other => panic!("expected one transcript, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn translate_mode_still_processes_a_mock_local_transcript() {
        // The notes early-return must not become the only path. The
        // synthesizer returns nothing, so this never needs a player.
        let provider = MockLocalProvider::new();
        let processor = CountingProcessor {
            calls: AtomicUsize::new(0),
        };
        let synthesizer = SilentSynthesizer;
        let mode = ProcessMode::Translate {
            source_language: "en".to_string(),
            target_language: "es".to_string(),
        };
        let events = std::sync::Mutex::new(Vec::new());
        let stages = UtteranceStages {
            provider: &provider,
            should_stop: None,
            provider_name: "mock-local",
            processor: Some(&processor),
            process_mode: Some(&mode),
            synthesizer: Some(&synthesizer),
            transcript_only: false,
            on_event: &|event| events.lock().expect("events").push(event),
            output_dir: std::path::Path::new("."),
            sample_rate: 16_000,
            channels: 1,
            chunk_duration_ms: 1_000,
            target_language: "es",
        };

        let spoke = stages.transcribe_process_and_speak(
            2,
            500,
            std::path::Path::new("clip.wav"),
            UtteranceNote {
                source: AudioSource::Mic,
                notes: None,
                elapsed: Duration::from_secs(0),
            },
            None,
        );

        assert!(!spoke);
        assert_eq!(processor.calls.load(Ordering::SeqCst), 1);
        let events = events.lock().expect("events");
        assert!(events.iter().any(|event| matches!(
            event,
            AppEvent::Transcript(transcript) if transcript.text == "mock transcript for clip.wav"
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AppEvent::Output(_)))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AppEvent::Speech(_)))
        );
    }

    #[test]
    fn run_notes_file_emits_the_mock_local_transcript_and_no_render() {
        let dir = fresh_dir("file");
        let wav = write_one_second_wav(&dir);
        let events = std::sync::Mutex::new(Vec::new());
        let notes_path = run_notes_file(&notes_config(), &wav, &dir, |event| {
            events.lock().expect("events").push(event);
        })
        .expect("notes file");
        assert!(
            std::fs::read_to_string(&notes_path)
                .expect("notes")
                .contains("[You]: mock transcript for sample.wav"),
            "the notes line is on disk when the session returns"
        );

        let events = events.lock().expect("events");
        assert!(matches!(
            events.first(),
            Some(AppEvent::StatusChanged(AppStatus::Listening))
        ));
        assert!(matches!(
            events.last(),
            Some(AppEvent::StatusChanged(AppStatus::Stopped))
        ));
        let transcript = events.iter().find_map(|event| match event {
            AppEvent::Transcript(transcript) => Some(transcript),
            _ => None,
        });
        let transcript = transcript.expect("a transcript event");
        assert_eq!(transcript.text, "mock transcript for sample.wav");
        assert_eq!(transcript.provider, "mock-local");
        assert_eq!(transcript.duration_ms, 1_000);
        assert_eq!(transcript.source, AudioSource::Mic);
        assert_eq!(
            transcript.speaker,
            crate::app::events::TranscriptSpeaker::You
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            AppEvent::Output(_) | AppEvent::Speech(_) | AppEvent::Error(_)
        )));
        assert!(wav.is_file(), "the caller's WAV must stay on disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_notes_file_rejects_translate_mode() {
        let dir = fresh_dir("translate");
        let wav = write_one_second_wav(&dir);
        let err = run_notes_file(&AppRuntimeConfig::default(), &wav, &dir, |_| {})
            .expect_err("translate must not take the notes file path");
        assert!(
            err.to_string().contains("--mode notes"),
            "the error must name notes mode, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_notes_file_rejects_a_missing_wav() {
        let err = run_notes_file(
            &notes_config(),
            std::path::Path::new("/tmp/tardis-notes-missing.wav"),
            std::path::Path::new("/tmp"),
            |_| {},
        )
        .expect_err("missing file");
        assert!(err.to_string().contains("no such WAV"), "got: {err}");
    }

    #[test]
    fn run_notes_files_rejects_a_bad_second_wav_before_listening() {
        let dir = fresh_dir("bad-second");
        let good = write_one_second_wav(&dir);
        let bad = dir.join("stereo.wav");
        write_chunk_wav(&bad, &[0.2_f32; 32_000], 2, 16_000).expect("stereo wav");
        let notes_dir = dir.join("notes");
        let events = std::sync::Mutex::new(Vec::new());
        let err = run_notes_files(
            &notes_config(),
            &notes_dir,
            &[(&good, AudioSource::Mic), (&bad, AudioSource::System)],
            |event| events.lock().expect("events").push(event),
        )
        .expect_err("a stereo file is not a notes WAV");
        assert!(
            err.to_string().contains("2 ch"),
            "the error must name the file's channel count, got: {err}"
        );
        assert!(
            events.lock().expect("events").is_empty(),
            "a rejected file must not announce Listening"
        );
        assert!(
            !notes_dir.exists(),
            "a rejected file must not create the notes directory"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_utterance_wav_keeps_notes_and_deletes_translate() {
        let dir = fresh_dir("wav-release");
        let kept = dir.join("notes.wav");
        let dropped = dir.join("translate.wav");
        std::fs::write(&kept, b"wav").expect("notes wav");
        std::fs::write(&dropped, b"wav").expect("translate wav");
        release_utterance_wav(true, &kept, 1);
        release_utterance_wav(false, &dropped, 2);
        assert!(kept.is_file(), "notes keeps the utterance WAV");
        assert!(!dropped.exists(), "translate deletes the temp WAV");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_transcript_after_stop_spares_notes() {
        assert!(drop_transcript_after_stop(false, true));
        assert!(!drop_transcript_after_stop(true, true));
        assert!(!drop_transcript_after_stop(false, false));
    }

    #[test]
    fn abandon_open_side_drops_pending_audio() {
        let cfg = EndpointConfig {
            chunk_duration_ms: 1_000,
            hangover_ms: 1_000,
            min_speech_ms: 200,
            max_utterance_ms: 15_000,
        };
        let mut side = SideCapture::new(AudioSource::Mic).expect("mic");
        assert!(matches!(
            accept_frame(&mut side, &[0.2_f32; 8], true, &cfg),
            FrameOutcome::Continue
        ));
        assert!(side.state.is_open());
        assert!(!side.pending.is_empty());
        abandon_open_side(&mut side);
        assert!(!side.state.is_open());
        assert!(side.pending.is_empty());
    }

    #[test]
    fn notes_dir_sits_beside_live_chunks() {
        assert_eq!(
            notes_dir_beside(Path::new("output/live_chunks")),
            Path::new("output/notes")
        );
        assert_eq!(
            notes_dir_beside(Path::new("/tmp/app/live_chunks")),
            Path::new("/tmp/app/notes")
        );
    }

    #[test]
    fn both_sides_close_as_mic_then_system_and_never_as_both() {
        let cfg = EndpointConfig {
            chunk_duration_ms: 1_000,
            hangover_ms: 1_000,
            min_speech_ms: 200,
            max_utterance_ms: 15_000,
        };
        assert!(SideCapture::new(AudioSource::Both).is_none());
        let mut mic = SideCapture::new(AudioSource::Mic).expect("mic");
        let mut system = SideCapture::new(AudioSource::System).expect("system");
        let speech = [0.2_f32; 8];
        let silence = [0.0_f32; 8];
        assert!(matches!(
            accept_frame(&mut mic, &speech, true, &cfg),
            FrameOutcome::Continue
        ));
        assert!(matches!(
            accept_frame(&mut mic, &silence, false, &cfg),
            FrameOutcome::Utterance { .. }
        ));
        assert_eq!(mic.source, AudioSource::Mic);
        assert!(matches!(
            accept_frame(&mut system, &speech, true, &cfg),
            FrameOutcome::Continue
        ));
        assert!(matches!(
            accept_frame(&mut system, &silence, false, &cfg),
            FrameOutcome::Utterance { .. }
        ));
        assert_eq!(system.source, AudioSource::System);
    }

    #[test]
    fn both_stop_signal_drops_each_open_side() {
        let cfg = EndpointConfig {
            chunk_duration_ms: 1_000,
            hangover_ms: 1_000,
            min_speech_ms: 200,
            max_utterance_ms: 15_000,
        };
        let mut mic = EndpointState::new();
        let mut system = EndpointState::new();
        endpoint::advance(&mut mic, true, &cfg);
        endpoint::advance(&mut system, true, &cfg);
        assert_eq!(
            stop_flush(&mic, &cfg, 16_000, StopCause::StopSignal),
            StopFlush::Drop
        );
        assert_eq!(
            stop_flush(&system, &cfg, 16_000, StopCause::StopSignal),
            StopFlush::Drop
        );
        assert!(matches!(
            stop_flush(&mic, &cfg, 16_000, StopCause::TimerExpired),
            StopFlush::Speak { .. }
        ));
    }

    #[test]
    fn both_notes_write_you_then_remote_before_the_session_ends() {
        let dir = fresh_dir("both-notes");
        let mic = dir.join("mic.wav");
        let remote = dir.join("remote.wav");
        write_chunk_wav(&mic, &[0.2_f32; 16_000], 1, 16_000).expect("mic wav");
        write_chunk_wav(&remote, &[0.2_f32; 16_000], 1, 16_000).expect("remote wav");
        let notes_dir = dir.join("notes");
        let phase = AtomicUsize::new(0);
        let notes_for_callback = notes_dir.clone();
        let config = AppRuntimeConfig {
            mode: AppMode::Notes,
            audio_source: AudioSource::Both,
            transcription_provider: "mock-local".to_string(),
            ..AppRuntimeConfig::default()
        };
        let path = run_notes_files(
            &config,
            &notes_dir,
            &[(&mic, AudioSource::Mic), (&remote, AudioSource::System)],
            |event| {
                if let AppEvent::Transcript(transcript) = &event {
                    assert_ne!(transcript.source, AudioSource::Both);
                    let file = std::fs::read_dir(&notes_for_callback)
                        .expect("notes dir")
                        .filter_map(|entry| entry.ok())
                        .map(|entry| entry.path())
                        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
                        .expect("a notes file exists before the session ends");
                    let text = std::fs::read_to_string(&file).expect("notes text");
                    match transcript.source {
                        AudioSource::Mic => {
                            assert!(text.contains("[You]:"), "{text}");
                            assert!(!text.contains("[Remote]:"), "{text}");
                            assert_eq!(phase.load(Ordering::SeqCst), 0);
                            phase.store(1, Ordering::SeqCst);
                        }
                        AudioSource::System => {
                            let you = text.find("[You]:").expect("you line still there");
                            let remote_at = text.find("[Remote]:").expect("remote line");
                            assert!(you < remote_at, "{text}");
                            phase.store(2, Ordering::SeqCst);
                        }
                        AudioSource::Both => panic!("an utterance stored Both"),
                    }
                }
                if matches!(event, AppEvent::StatusChanged(AppStatus::Stopped)) {
                    assert_eq!(
                        phase.load(Ordering::SeqCst),
                        2,
                        "both lines are on disk before the session ends"
                    );
                }
            },
        )
        .expect("both notes");

        let body = std::fs::read_to_string(&path).expect("final notes");
        assert!(body.contains("mock transcript for mic.wav"), "{body}");
        assert!(body.contains("mock transcript for remote.wav"), "{body}");
        assert!(!body.contains("Both"), "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_window_honors_a_stop_flag_and_the_timer() {
        let stop = AtomicBool::new(false);
        let within = SessionLimit {
            started: Instant::now(),
            total_duration: Some(Duration::from_secs(10)),
            should_stop: Some(&LiveStop {
                signal: &stop,
                worker_exe: std::path::Path::new("unused"),
            }),
        };
        assert!(!within.reached());
        let expired = SessionLimit {
            started: Instant::now() - Duration::from_secs(10),
            total_duration: Some(Duration::from_secs(10)),
            should_stop: Some(&LiveStop {
                signal: &stop,
                worker_exe: std::path::Path::new("unused"),
            }),
        };
        assert!(
            expired.reached(),
            "a window still ends when Ctrl-C is armed"
        );
        stop.store(true, Ordering::Relaxed);
        assert!(within.reached());
        let open = SessionLimit {
            started: Instant::now(),
            total_duration: None,
            should_stop: None,
        };
        assert!(!open.reached());
    }

    #[test]
    fn notes_interrupt_flushes_and_translate_interrupt_drops() {
        assert_eq!(
            stop_cause_for(true, true),
            StopCause::TimerExpired,
            "notes has no model call to cancel, so Ctrl-C flushes"
        );
        assert_eq!(stop_cause_for(false, true), StopCause::TimerExpired);
        assert_eq!(
            stop_cause_for(true, false),
            StopCause::StopSignal,
            "translate and respond still drop an explicit stop"
        );
        assert_eq!(stop_cause_for(false, false), StopCause::TimerExpired);
    }

    #[test]
    fn notes_ctrl_c_keeps_the_captured_chunk_and_emits_stopped() {
        // Fake input: one second of speech, the endpoint left open the
        // way a Ctrl-C mid-utterance finds it. No microphone and no
        // SIGINT. This is the shutdown the Ctrl-C flag reaches.
        let dir = fresh_dir("ctrlc");
        let provider = MockLocalProvider::new();
        let events = std::sync::Mutex::new(Vec::new());
        // The flag is already raised, the way Ctrl-C leaves it before the
        // flush. Passing it through would cancel the transcription of the
        // note this shutdown just decided to keep.
        let stop = AtomicBool::new(true);
        let live_stop = LiveStop {
            signal: &stop,
            worker_exe: Path::new("unused"),
        };
        let stages = UtteranceStages {
            provider: &provider,
            should_stop: Some(&live_stop),
            provider_name: "mock-local",
            processor: None,
            process_mode: None,
            synthesizer: None,
            transcript_only: true,
            on_event: &|event| events.lock().expect("events").push(event),
            output_dir: &dir,
            sample_rate: 16_000,
            channels: 1,
            chunk_duration_ms: 1_000,
            target_language: "es",
        };
        let cfg = EndpointConfig {
            chunk_duration_ms: 1_000,
            hangover_ms: 400,
            min_speech_ms: 200,
            max_utterance_ms: 15_000,
        };
        let mut state = EndpointState::new();
        assert_eq!(
            endpoint::advance(&mut state, true, &cfg),
            EndpointDecision::Continue
        );
        let mut pending = vec![0.2_f32; 16_000];
        let mut index = 0;
        stop_live_session(
            &stages,
            None,
            &state,
            &cfg,
            &mut pending,
            &mut index,
            SessionEnd {
                stop_requested: true,
                note: UtteranceNote {
                    source: AudioSource::Mic,
                    notes: None,
                    elapsed: Duration::from_secs(0),
                },
            },
        )
        .expect("notes shutdown");

        let events = events.lock().expect("events");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AppEvent::StatusChanged(AppStatus::Stopped))),
            "Ctrl-C must emit [status] stopped, got: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AppEvent::Transcript(transcript) if transcript.text == "mock transcript for live_utterance_001.wav"
        )));
        let wav = dir.join("live_utterance_001.wav");
        assert!(wav.is_file(), "the flushed chunk must stay on disk");
        assert!(
            std::fs::metadata(&wav).expect("wav metadata").len() > 0,
            "the kept chunk must not be empty"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notes_sessions_do_not_share_a_wav_directory() {
        let parent = fresh_dir("sessions");
        let first = notes_session_dir(&parent).expect("first session");
        let marker = first.join("live_utterance_001.wav");
        std::fs::write(&marker, b"kept").expect("marker");
        let second = notes_session_dir(&parent).expect("second session");
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&marker).expect("marker still there"), b"kept");
        assert!(!second.join("live_utterance_001.wav").exists());
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn stop_flush_transcribes_you_and_remote() {
        let stop = AtomicBool::new(true);
        let live_stop = LiveStop {
            signal: &stop,
            worker_exe: Path::new("unused"),
        };
        let provider = MockLocalProvider::new();
        assert!(transcribe_stop(Some(&live_stop), true).is_none());
        for (source, who) in [
            (AudioSource::Mic, TranscriptSpeaker::You),
            (AudioSource::System, TranscriptSpeaker::Remote),
        ] {
            let text = provider
                .transcribe("side.wav", transcribe_stop(Some(&live_stop), true))
                .expect("a notes flush transcribes")
                .expect("the kept side has a transcript");
            let event = build_transcript_event(1, text, "mock-local".into(), true, 1_000, source)
                .expect("mic and system are sides");
            let AppEvent::Transcript(transcript) = event else {
                panic!("expected a transcript");
            };
            assert_eq!(transcript.speaker, who);
        }
    }

    #[test]
    fn wav_session_dir_is_not_the_notes_file_dir() {
        let parent = fresh_dir("layout");
        let chunks = parent.join("live_chunks");
        std::fs::create_dir(&chunks).expect("chunks");
        let session = notes_session_dir(&chunks).expect("session dir");
        let notes = notes_dir_beside(&chunks);
        assert!(session.starts_with(&chunks));
        assert_ne!(session, notes);
        assert!(!session.starts_with(&notes));
        assert!(
            session
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("session-"))
        );
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn notes_file_provider_failure_returns_an_error() {
        struct FailingProvider;
        impl crate::transcription::LocalTranscriptionProvider for FailingProvider {
            fn name(&self) -> &'static str {
                "local-whisper"
            }
            fn transcribe(
                &self,
                _file_path: &str,
                _stop: Option<&LiveStop<'_>>,
            ) -> Result<Option<String>> {
                anyhow::bail!("connection refused")
            }
        }

        let dir = fresh_dir("file-fail");
        let wav = write_one_second_wav(&dir);
        let events = std::sync::Mutex::new(Vec::new());
        let err = run_notes_file_with(
            &notes_config(),
            &dir,
            &[(&wav, AudioSource::Mic)],
            &FailingProvider,
            None,
            |event| {
                events.lock().expect("events").push(event);
            },
        )
        .expect_err("a provider failure must fail the one-shot command");
        assert!(
            err.to_string().contains("connection refused"),
            "the command error must name the provider failure, got: {err}"
        );
        let events = events.lock().expect("events");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AppEvent::Error(_)))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AppEvent::StatusChanged(AppStatus::Stopped))),
            "a failed file run must not look like a clean stop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notes_file_accepts_16k_mono_and_rejects_other_rates_and_stereo() {
        let dir = fresh_dir("wav-format");
        let cases = [
            ("ok-16k.wav", 16_000, 1u16, true),
            ("rate-8k.wav", 8_000, 1, false),
            ("rate-48k.wav", 48_000, 1, false),
            ("stereo.wav", 16_000, 2, false),
        ];
        for (name, rate, channels, ok) in cases {
            let path = dir.join(name);
            let frames = rate as usize / 10;
            let samples = vec![0.2_f32; frames * channels as usize];
            write_chunk_wav(&path, &samples, channels, rate).expect("wav");
            let result = run_notes_file(&notes_config(), &path, &dir, |_| {});
            if ok {
                assert!(result.is_ok(), "{name} must be accepted, got: {result:?}");
            } else {
                let err = result
                    .expect_err("a non-16k-mono file must be rejected")
                    .to_string();
                assert!(
                    err.contains(&rate.to_string()) && err.contains("16000"),
                    "{name} must name the actual and expected rate, got: {err}"
                );
                assert!(
                    err.contains(&format!("{channels} ch")) && err.contains("1 ch"),
                    "{name} must name the actual and expected channels, got: {err}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stand-in for local-whisper: blocks in `transcribe` until the stop
    /// flag flips, the way a Ctrl-C arrives during the HTTP call.
    struct StoppingWhisper {
        stop: Arc<AtomicBool>,
        started: Arc<AtomicBool>,
    }

    impl crate::transcription::LocalTranscriptionProvider for StoppingWhisper {
        fn name(&self) -> &'static str {
            "local-whisper"
        }

        fn transcribe(
            &self,
            _file_path: &str,
            stop: Option<&LiveStop<'_>>,
        ) -> Result<Option<String>> {
            self.started.store(true, Ordering::SeqCst);
            while !stop.is_some_and(LiveStop::requested) && !self.stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(None)
        }
    }

    #[test]
    fn stop_during_local_whisper_file_prints_stopped() {
        let dir = fresh_dir("whisper-stop");
        let wav = write_one_second_wav(&dir);
        let stop = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));
        let provider = StoppingWhisper {
            stop: Arc::clone(&stop),
            started: Arc::clone(&started),
        };
        let stop_for_ctrlc = Arc::clone(&stop);
        let started_for_ctrlc = Arc::clone(&started);
        thread::spawn(move || {
            while !started_for_ctrlc.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            stop_for_ctrlc.store(true, Ordering::SeqCst);
        });
        let config = AppRuntimeConfig {
            transcription_provider: "local-whisper".to_string(),
            mode: AppMode::Notes,
            ..notes_config()
        };
        let events = std::sync::Mutex::new(Vec::new());
        let live_stop = LiveStop {
            signal: &stop,
            worker_exe: Path::new("unused"),
        };
        run_notes_file_with(
            &config,
            &dir,
            &[(&wav, AudioSource::Mic)],
            &provider,
            Some(&live_stop),
            |event| events.lock().expect("events").push(event),
        )
        .expect("file run returns after stop");

        assert!(
            started.load(Ordering::SeqCst),
            "stop must arrive during the whisper call"
        );
        let events = events.lock().expect("events");
        let stopped = events
            .iter()
            .find(|event| matches!(event, AppEvent::StatusChanged(AppStatus::Stopped)))
            .expect("a stopped status");
        assert_eq!(
            crate::app::events::format_app_event_for_console(stopped),
            "[status] stopped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A source that always has another chunk must still end when the
    /// window elapses. The pull loop used to check the limit only after
    /// `next_chunk` returned `None`, so this case never returned.
    ///
    /// `release` is the test's own bound. `cargo test` waits for every
    /// spawned thread, so a drain that ignores the limit has to be told
    /// to return `None` or the process sits there after the assertion
    /// has already failed.
    #[test]
    fn live_capture_stops_at_its_limit_when_the_source_never_drains() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let release = Arc::new(AtomicBool::new(false));
        let pulls = Arc::new(AtomicUsize::new(0));
        let release_worker = Arc::clone(&release);
        let pulls_worker = Arc::clone(&pulls);

        let worker = thread::spawn(move || {
            let limit = SessionLimit {
                started: Instant::now(),
                total_duration: Some(Duration::from_millis(50)),
                should_stop: None,
            };
            drain_chunks_until_session_ends(
                || {
                    if release_worker.load(Ordering::Relaxed) {
                        return None;
                    }
                    pulls_worker.fetch_add(1, Ordering::Relaxed);
                    Some(vec![0.0; 4])
                },
                Duration::from_millis(1),
                &limit,
                |_| Ok(ChunkDrain::Continue),
            )
        });

        let bound = Duration::from_secs(1);
        let wait_started = Instant::now();
        while !worker.is_finished() && wait_started.elapsed() < bound {
            thread::sleep(Duration::from_millis(5));
        }
        if !worker.is_finished() {
            release.store(true, Ordering::Relaxed);
        }
        worker
            .join()
            .expect("drain thread panicked")
            .expect("drain returned an error");
        assert!(
            !release.load(Ordering::Relaxed),
            "capture was still pulling chunks after its limit; the test had to stop the source"
        );
        assert!(
            pulls.load(Ordering::Relaxed) >= 2,
            "the never-draining source should have been pulled more than once"
        );
    }

    #[test]
    fn side_drain_stops_before_the_next_pull() {
        let stop = AtomicBool::new(false);
        let live_stop = LiveStop {
            signal: &stop,
            worker_exe: Path::new("unused"),
        };
        let limit = SessionLimit {
            started: Instant::now(),
            total_duration: None,
            should_stop: Some(&live_stop),
        };
        let mut pulls = 0_usize;
        drain_side_until_session_ends(
            || {
                pulls += 1;
                Some(vec![0.0; 4])
            },
            &limit,
            |_| {
                stop.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("drain");
        assert_eq!(pulls, 1, "Stop must be noticed before the next pull");
    }

    #[test]
    fn both_sides_must_name_two_devices() {
        assert!(both_sides_share_one_device("BlackHole 2ch", "blackhole 2ch").is_some());
        assert!(both_sides_share_one_device("MacBook Microphone", "BlackHole 2ch").is_none());
    }

    #[test]
    fn discard_blocked_capture_waits_only_for_the_remaining_tail() {
        let mut gate = HalfDuplexGate::with_default_tail();
        gate.begin_speaking();
        gate.end_speaking();
        let mut waits = Vec::new();
        let mut clears = 0_usize;
        discard_blocked_capture_with(
            &mut gate,
            Duration::from_millis(1_000),
            1_000,
            || false,
            |wait| waits.push(wait),
            || clears += 1,
        );
        assert_eq!(waits, vec![Duration::from_millis(250)]);
        assert_eq!(clears, 1, "the clear covers the tail wait, not a later one");
        assert!(gate.drain_allowed());
    }

    #[test]
    fn discard_blocked_capture_steps_a_long_tail_by_the_tick() {
        let mut gate = HalfDuplexGate::new(250);
        gate.begin_speaking();
        gate.end_speaking();
        let mut waits = Vec::new();
        discard_blocked_capture_with(
            &mut gate,
            Duration::from_millis(100),
            1_000,
            || false,
            |wait| waits.push(wait),
            || {},
        );
        assert_eq!(
            waits,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(100),
                Duration::from_millis(50),
            ]
        );
        assert!(gate.drain_allowed());
    }
}
