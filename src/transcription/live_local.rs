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

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::app::config::{AppMode, AppRuntimeConfig, AudioSource};
use crate::app::events::{AppEvent, AppStatus};
use crate::app::live_events::{
    build_error_event, build_output_event, build_speech_event, build_transcript_event,
};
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
use crate::transcription;
use crate::transcription::LocalTranscriptionProvider;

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
    /// One more transcription + model request after cancellation would make
    /// shutdown take another full timeout for audio the user just stopped.
    ///
    /// The flag is polled between utterances and cannot cancel an HTTP
    /// request already in flight. A Stop during transcription therefore
    /// waits for that request to finish, bounded by the provider timeout
    /// for that utterance's audio length; no new utterance starts
    /// afterwards.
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

/// Whether this capture tick should leave the loop.
///
/// A stop flag and a finite window are both real exits. The flag used
/// to disable the window, so a CLI that passed both would run until
/// Ctrl-C and ignore its own timer.
fn capture_window_ended(elapsed: Duration, window: Option<Duration>, stop_requested: bool) -> bool {
    if stop_requested {
        return true;
    }
    window.is_some_and(|limit| elapsed >= limit)
}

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

// ===== CPAL-driven runner ================================================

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
///   A flag does not cancel the timer: the Tauri shell passes
///   `None` and a flag, the CLI passes `Some(10)` and a Ctrl-C
///   flag, and whichever comes first ends the session.
/// * `should_stop` — optional shared stop flag. When `Some`,
///   the loop checks this flag each tick and exits cleanly
///   when it becomes `true`. When `None`, the loop exits via
///   the elapsed-time check (which is itself gated by
///   `seconds`).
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
    should_stop: Option<Arc<AtomicBool>>,
    on_event: F,
) -> Result<()>
where
    F: Fn(AppEvent) + Send + Sync + 'static,
{
    // Check the platform before any fallible playback setup. A Linux or
    // Windows system-source request with Piper must fail with the capture
    // error, not with "no output device", and it must not build stages it
    // can never use.
    if config.audio_source == AudioSource::System && !system_audio_supported() {
        return Err(anyhow::anyhow!(SYSTEM_AUDIO_UNSUPPORTED));
    }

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

    // `None` in the config means "whatever the OS calls default"; a name that
    // no longer exists falls back to the default inside `MicInput`. A system
    // source resolves a loopback, and `input_device` can pin one of several
    // by stable id; a non-loopback id is rejected.
    let mic: MicInput = match config.audio_source {
        AudioSource::Mic => {
            MicInput::start_with_device("live-local", config.input_device.as_deref())?
        }
        AudioSource::System => {
            SystemInput::start("live-local", config.input_device.as_deref())?.into_mic()
        }
    };
    println!(
        "source:  {}",
        match config.audio_source {
            AudioSource::Mic => "microphone",
            AudioSource::System => "system audio (loopback)",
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
    println!("output:  {}/", output_dir.display());
    match seconds {
        Some(s) => println!("duration: {s} s\n"),
        None => println!("duration: until stopped\n"),
    }

    mic.play()?;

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
    };
    let stages = UtteranceStages {
        provider: provider.as_ref(),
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

    loop {
        // The timer and the stop flag are both exits. `None` for the
        // window (the Tauri shell) means only the flag can end the
        // session. A CLI window still ends on time when a Ctrl-C flag
        // is also installed.
        let stop_requested = should_stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed));
        if capture_window_ended(start.elapsed(), total_duration, stop_requested) {
            break;
        }

        thread::sleep(tick);

        while let Some(samples) = mic.next_chunk(chunk_size) {
            let avg_volume = calculate_average_volume(&samples);
            let is_speech = should_transcribe_chunk(avg_volume, threshold);

            // The frame that closes an utterance belongs to it, so buffer
            // before deciding. A non-speech frame outside an utterance is
            // never buffered: silence alone must not accumulate.
            if endpoint_state.is_open() || is_speech {
                pending_samples.extend_from_slice(&samples);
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
                    let stop_requested = should_stop
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed));
                    if stop_requested && !transcript_only {
                        pending_samples.clear();
                        break;
                    }
                    utterance_index += 1;
                    let utterance = std::mem::take(&mut pending_samples);
                    if stages.run(utterance_index, frames, &utterance, Some(&mut speaker))? {
                        // Playback happened: the audio captured meanwhile was
                        // our own voice, so an open utterance cannot span it.
                        endpoint_state.reset();
                        pending_samples.clear();
                    }
                }
            }
        }
    }

    // Capture can stop mid-utterance. The timer flushes the last turn.
    // An explicit stop drops it for translate and respond, so shutdown
    // does not start another model request. Notes flushes instead: the
    // buffered audio is the note, and the WAV is left in the output
    // directory. Ctrl-C reaches this path only because the CLI turns
    // SIGINT into `should_stop`; a raw interrupt kills the process
    // before any of it runs.
    let stop_requested = should_stop
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    stop_live_session(
        &stages,
        Some(&mut speaker),
        &endpoint_state,
        &endpoint_config,
        &mut pending_samples,
        &mut utterance_index,
        stop_requested,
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
fn stop_live_session<F>(
    stages: &UtteranceStages<'_, F>,
    speaker: Option<&mut Speaker<'_>>,
    endpoint_state: &EndpointState,
    endpoint_config: &EndpointConfig,
    pending_samples: &mut Vec<f32>,
    utterance_index: &mut usize,
    stop_requested: bool,
) -> Result<()>
where
    F: Fn(AppEvent),
{
    let cause = stop_cause_for(stop_requested, stages.transcript_only);
    match stop_flush(
        endpoint_state,
        endpoint_config,
        pending_samples.len(),
        cause,
    ) {
        StopFlush::Speak { frames } => {
            *utterance_index += 1;
            let utterance = std::mem::take(pending_samples);
            stages.run(*utterance_index, frames, &utterance, speaker)?;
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
        );
        playback
    }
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
        let spoke =
            self.transcribe_process_and_speak(utterance_index, duration_ms, &wav_path, speaker);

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
        speaker: Option<&mut Speaker<'_>>,
    ) -> bool {
        let wav_path_str = wav_path.to_string_lossy().to_string();
        match self.provider.transcribe(&wav_path_str) {
            Ok(text) => {
                (self.on_event)(build_transcript_event(
                    utterance_index,
                    text.clone(),
                    self.provider_name.to_string(),
                    true,
                    duration_ms,
                ));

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

                        // A blocked reply (layer a suggestion, layer b
                        // refusal, or an unapproved respond answer) is
                        // shown and never synthesized. Return false: no
                        // speaker time was consumed, so the caller must
                        // keep listening. The three-way contract, same
                        // split the processor has: `Ok(None)` is deliberate
                        // silence (nothing to speak), `Err` is a real
                        // failure the user must see, never silence.
                        match synthesize_output(
                            process_mode,
                            &output,
                            synthesizer,
                            self.target_language,
                        ) {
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
            Err(e) => {
                (self.on_event)(build_error_event(format!(
                    "[utterance {utterance_index}] transcription error: {e}"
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
/// temporary utterance the live loop wrote.
pub fn run_notes_file<F>(config: &AppRuntimeConfig, wav_path: &Path, on_event: F) -> Result<()>
where
    F: Fn(AppEvent),
{
    run_notes_file_with_stop(config, wav_path, None, on_event)
}

/// [`run_notes_file`] plus the CLI stop flag.
///
/// `--file` blocks inside the provider. The flag is the same one
/// [`crate::transcription::LocalTranscriptionProvider::transcribe_until`]
/// watches, which is the flag `install_ctrl_c_stop` sets. A stop before
/// or during the call ends in `[status] stopped` without waiting out the
/// provider timeout.
pub fn run_notes_file_with_stop<F>(
    config: &AppRuntimeConfig,
    wav_path: &Path,
    should_stop: Option<Arc<AtomicBool>>,
    on_event: F,
) -> Result<()>
where
    F: Fn(AppEvent),
{
    let provider = transcription::build_provider(&config.transcription_provider)?;
    run_notes_file_with(config, wav_path, provider.as_ref(), should_stop, on_event)
}

fn run_notes_file_with<F>(
    config: &AppRuntimeConfig,
    wav_path: &Path,
    provider: &dyn crate::transcription::LocalTranscriptionProvider,
    should_stop: Option<Arc<AtomicBool>>,
    on_event: F,
) -> Result<()>
where
    F: Fn(AppEvent),
{
    if process_mode_for(config).is_some() {
        anyhow::bail!(
            "--file is the no-microphone path for --mode notes; drop --file or pass --mode notes"
        );
    }
    if !wav_path.is_file() {
        anyhow::bail!("no such WAV: {}", wav_path.display());
    }
    let duration_ms = notes_wav_duration_ms(wav_path)?;
    println!("provider: {}", provider.name());
    println!("mode:    notes (transcript only; processor and synthesizer are not used)");
    println!("file:    {}", wav_path.display());

    on_event(AppEvent::StatusChanged(AppStatus::Listening));
    if should_stop
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        on_event(AppEvent::StatusChanged(AppStatus::Stopped));
        return Ok(());
    }
    let path_str = wav_path.to_string_lossy();
    match provider.transcribe_until(&path_str, should_stop.as_deref()) {
        Ok(text) => on_event(build_transcript_event(
            1,
            text,
            config.transcription_provider.clone(),
            true,
            duration_ms,
        )),
        Err(_)
            if should_stop
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed)) =>
        {
            // Ctrl-C won the race with a late provider error. The
            // status below is the result the user asked for.
        }
        Err(err) => on_event(build_error_event(format!(
            "[utterance 1] transcription error: {err}"
        ))),
    }
    on_event(AppEvent::StatusChanged(AppStatus::Stopped));
    Ok(())
}

/// Discard capture until the gate allows draining again.
///
/// Runs **after** playback returned (`end_speaking`) and after the caller
/// cleared the buffer, so the only thing still blocking is the reverb tail.
/// Anything captured during this window is thrown away too: it can be room
/// reverb or the device's own output latency. Draining the playback backlog
/// is deliberately not this function's job — that is `MicInput::clear`,
/// because a single chunk can outlast the whole tail and the leftovers
/// would then be transcribed as our own voice. The pure decision lives in
/// [`crate::audio::gate::HalfDuplexGate::drain_allowed`].
fn discard_blocked_capture(
    mic: &MicInput,
    chunk_size: usize,
    tick: Duration,
    captured_ms: u64,
    gate: &mut HalfDuplexGate,
) {
    while !gate.drain_allowed() {
        if mic.next_chunk(chunk_size).is_some() {
            gate.advance(captured_ms);
        } else {
            // Nothing buffered: wait one tick and let the tail elapse.
            // `captured_ms` is 0 for a degenerate config, so fall back to
            // the tick length to guarantee progress.
            thread::sleep(tick);
            gate.advance(captured_ms.max(tick.as_millis() as u64));
        }
    }
}

// ===== Unit tests ========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processor::OutputKind;
    use crate::synthesis::MockSynthesizer;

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

    use std::sync::atomic::AtomicUsize;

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

        let spoke = stages.transcribe_process_and_speak(1, 1_000, &wav, None);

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

        let spoke =
            stages.transcribe_process_and_speak(2, 500, std::path::Path::new("clip.wav"), None);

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
        run_notes_file(&notes_config(), &wav, |event| {
            events.lock().expect("events").push(event);
        })
        .expect("notes file");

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
        let err = run_notes_file(&AppRuntimeConfig::default(), &wav, |_| {})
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
            |_| {},
        )
        .expect_err("missing file");
        assert!(err.to_string().contains("no such WAV"), "got: {err}");
    }

    #[test]
    fn capture_window_honors_a_stop_flag_and_the_timer() {
        let window = Duration::from_secs(10);
        assert!(!capture_window_ended(
            Duration::from_secs(1),
            Some(window),
            false
        ));
        assert!(capture_window_ended(
            Duration::from_secs(10),
            Some(window),
            false
        ));
        // A Ctrl-C flag must not disable the window, and it must end
        // the session before the window expires.
        assert!(capture_window_ended(
            Duration::from_secs(1),
            Some(window),
            true
        ));
        assert!(!capture_window_ended(Duration::from_secs(60), None, false));
        assert!(capture_window_ended(Duration::from_secs(1), None, true));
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
        let stages = UtteranceStages {
            provider: &provider,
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
        stop_live_session(&stages, None, &state, &cfg, &mut pending, &mut index, true)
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
            let result = run_notes_file(&notes_config(), &path, |_| {});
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

        fn transcribe(&self, _file_path: &str) -> Result<String> {
            self.started.store(true, Ordering::SeqCst);
            while !self.stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            anyhow::bail!("interrupted by stop")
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
        run_notes_file_with(&config, &wav, &provider, Some(Arc::clone(&stop)), |event| {
            events.lock().expect("events").push(event)
        })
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

    #[test]
    fn stop_during_a_hanging_whisper_returns_promptly() {
        // A worker that accepts the upload and then never answers. It
        // does not watch the stop flag; local-whisper has to stop
        // waiting on its own.
        let dir = fresh_dir("whisper-hang");
        let wav = write_one_second_wav(&dir);
        let accepted = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let accepted_for_server = Arc::clone(&accepted);
        let release_for_server = Arc::clone(&release);
        let server = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            accepted_for_server.store(true, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            while !release_for_server.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let client = crate::transcription::local_whisper::LocalWhisperClient::new(
            format!("http://{address}"),
            "base",
            None,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let accepted_for_stop = Arc::clone(&accepted);
        let stop_for_ctrlc = Arc::clone(&stop);
        thread::spawn(move || {
            while !accepted_for_stop.load(Ordering::SeqCst) {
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
        let started = std::time::Instant::now();
        run_notes_file_with(&config, &wav, &client, Some(Arc::clone(&stop)), |event| {
            events.lock().expect("events").push(event)
        })
        .expect("file run returns when stop is set");
        let elapsed = started.elapsed();
        release.store(true, Ordering::SeqCst);
        server.join().expect("hanging worker");

        assert!(
            accepted.load(Ordering::SeqCst),
            "stop must arrive after the worker has the request"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "stop must not wait out the whisper timeout, took {elapsed:?}"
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
}
