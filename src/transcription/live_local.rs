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
    !dry_run && !matches!(mode, AppMode::Respond { .. })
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
///   When `should_stop` is `Some`, the timer is bypassed (the
///   existing CLI / Tauri contract) so a long-running Tauri
///   session can pass `None` while a finite CLI smoke test
///   passes `Some(10)`.
/// * `should_stop` — optional stop signal and Whisper worker executable.
///   The flag stops capture and cancels an in-flight Whisper request.
///   Without it, the loop exits via the elapsed-time check.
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
    println!("processor: {}", config.processor_provider);
    // Build every stage that can fail *before* the session announces
    // Listening: a processor that cannot be constructed (bad LLM client,
    // future provider config) must not leave the shell in a listening
    // state it never gets out of.
    let processor = build_processor(&config.processor_provider)?;
    // The synthesizer is selected by the same dispatch the other stages
    // use; "piper" only wires an HTTP client here, the server is
    // contacted on the first utterance, where a failure becomes an
    // error event and the session keeps running.
    let synthesizer = build_synthesizer(&config.synthesizer_provider)?;

    // The real player is CPAL glue and can fail on a machine with no
    // output device, so like every stage that can fail it is built
    // before the session announces Listening.
    println!("synthesizer: {}", config.synthesizer_provider);
    // The real player's resolved label, when there is one. The system-source
    // echo check below compares it with the actual capture device; the mock
    // and dry-run players open nothing, so they leave it `None`.
    let mut player_label: Option<String> = None;
    let mut player: Box<dyn Player> = if !playback_can_occur(&config.mode, config.dry_run) {
        // A dry run and respond mode both stay silent: the counting sink
        // keeps the event stream honest while the room stays silent.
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
                // The device rate is what the queue was resampled to; print
                // it because a voice mismatch would be invisible otherwise.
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
    // The process stage is built above, with the other stages, so a
    // construction failure happens before the session announces Listening.
    // The mode field is a lean discriminant: the languages the stage call
    // carries come from the top-level pair, so there is one source of
    // truth for both.
    let process_mode = match &config.mode {
        AppMode::Respond { policy } => ProcessMode::Respond {
            source_language: config.source_language.clone(),
            target_language: config.target_language.clone(),
            policy: policy.clone(),
        },
        AppMode::Translate => ProcessMode::Translate {
            source_language: config.source_language.clone(),
            target_language: config.target_language.clone(),
        },
    };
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
    };
    let stages = UtteranceStages {
        provider: provider.as_ref(),
        should_stop: should_stop.as_ref(),
        provider_name: &provider_name,
        processor: processor.as_ref(),
        process_mode: &process_mode,
        synthesizer: synthesizer.as_ref(),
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
                    // Stop was pressed while this utterance was queued: do
                    // not start another (possibly slow) model request after
                    // cancellation. The audio is dropped, not flushed.
                    if stop_requested() {
                        pending_samples.clear();
                        return Ok(ChunkDrain::Stop);
                    }
                    utterance_index += 1;
                    let utterance = std::mem::take(&mut pending_samples);
                    if stages.run(utterance_index, frames, &utterance, &mut speaker)? {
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

    // Capture can stop mid-utterance. A timer-driven end (CLI) flushes the
    // last turn so it is not silently dropped; an explicit Stop drops it,
    // because the user asked the session to end and a queued utterance
    // would make shutdown wait for another full model timeout.
    let stop_cause = if stop_requested() {
        StopCause::StopSignal
    } else {
        StopCause::TimerExpired
    };
    match stop_flush(
        &endpoint_state,
        &endpoint_config,
        pending_samples.len(),
        stop_cause,
    ) {
        StopFlush::Speak { frames } => {
            utterance_index += 1;
            let utterance = std::mem::take(&mut pending_samples);
            stages.run(utterance_index, frames, &utterance, &mut speaker)?;
        }
        StopFlush::Drop => pending_samples.clear(),
    }

    // Counters out of the speaker first: it borrows the mic (and the
    // gate) for the whole session, and `drop(mic)` needs that borrow
    // released.
    let spoken = speaker.spoken;
    let spoken_ms = speaker.spoken_ms;
    drop(mic);

    // Emit the final event: capture has stopped.
    on_event(AppEvent::StatusChanged(AppStatus::Stopped));
    println!(
        "\nLive local transcription finished. {utterance_index} utterance(s) processed, {spoken} spoken ({spoken_ms} ms)."
    );

    // Clean up the output directory if empty.
    let _ = fs::remove_dir(output_dir);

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

/// The stages every closed utterance goes through: one WAV, one provider
/// call, one process call, one synthesis, one playback.
///
/// Owns nothing; the runner owns the handles. Extracted so the capture loop
/// can flush an utterance both mid-session and at teardown without repeating
/// the sequence.
struct UtteranceStages<'a, F> {
    provider: &'a dyn LocalTranscriptionProvider,
    should_stop: Option<&'a LiveStop<'a>>,
    provider_name: &'a str,
    processor: &'a dyn Processor,
    process_mode: &'a ProcessMode,
    synthesizer: &'a dyn Synthesizer,
    on_event: &'a F,
    output_dir: &'a Path,
    sample_rate: u32,
    channels: u16,
    chunk_duration_ms: u64,
    target_language: &'a str,
}

impl<F> UtteranceStages<'_, F>
where
    F: Fn(AppEvent) + Send + Sync + 'static,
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
        speaker: &mut Speaker<'_>,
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

        // Delete the temporary WAV whatever the provider did with it.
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
        speaker: &mut Speaker<'_>,
    ) -> bool {
        let wav_path_str = wav_path.to_string_lossy().to_string();
        let result = self.provider.transcribe(&wav_path_str, self.should_stop);
        // Stop may race with a reply already in the pipe. Do not start
        // downstream work or report a provider error for a discarded turn.
        if self.should_stop.is_some_and(LiveStop::requested) {
            return false;
        }
        match result {
            Ok(None) => false,
            Ok(Some(text)) => {
                (self.on_event)(build_transcript_event(
                    utterance_index,
                    text.clone(),
                    self.provider_name.to_string(),
                    true,
                    duration_ms,
                ));

                match self.processor.process(&text, self.process_mode) {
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
                            self.process_mode,
                            &output,
                            self.synthesizer,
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

/// When the capture loop should leave.
///
/// A stop flag, when the caller supplied one, is the only way out: the
/// timer is ignored, which is how a Tauri session runs until Stop. With
/// no flag, `total_duration` is the window.
struct SessionLimit<'a> {
    started: Instant,
    total_duration: Option<Duration>,
    should_stop: Option<&'a LiveStop<'a>>,
}

impl SessionLimit<'_> {
    fn reached(&self) -> bool {
        if let Some(stop) = self.should_stop {
            return stop.requested();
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
}
