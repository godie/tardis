//! Tardis CLI entrypoint.
//!
//! Modes:
//!   cargo run                -> devices
//!   cargo run -- devices     -> print host + input/output devices and exit
//!   cargo run -- devices --source system -> print the loopback inputs and exit (macOS)
//!   cargo run -- mic         -> capture from default mic until Ctrl+C
//!   cargo run -- mic-5s      -> capture from default mic for 5 seconds and exit
//!   cargo run -- record-5s   -> record 5 s of mic audio to output/mic_test.wav
//!   cargo run -- chunk-test  -> 10 s of mic capture, 1 s chunks, no WAV file
//!   cargo run -- mock-transcribe -> 10 s of mic, mock transcript vs silence per chunk
//!   cargo run -- save-chunks-test -> 10 s of mic, save each 1 s chunk as output/chunks/chunk_NNN.wav
//!   cargo run -- mock-transcribe-file <path> -> read a saved WAV from disk, run MockTranscriber on it
//!   cargo run -- mock-translate        -> 10 s of mic, mock transcript + mock translation per chunk (en -> es)
//!   cargo run -- local-transcribe-file [--provider <name>] <path> -> send a WAV file to a LocalTranscriptionProvider (default local-whisper)
//!   cargo run -- live-local-transcribe [--provider <name>] [--processor <name>] [--synthesizer <name>] [--source mic|system|both] [--input-device <id>] [--mode translate|respond|notes] [--file <wav>] [--remote-file <wav>] -> utterance-by-utterance live transcription (defaults: mock-local, mock, mock, mic, translate). `--mode notes` transcribes and stops, writing one notes file per session. `--file` runs that path on one WAV and does not open a microphone. `--source both` captures the microphone and system audio; with `--file` and `--remote-file` it does that from two WAVs and does not open a device.
//!   cargo run -- say-text "<text>"  -> speak one line through the local Piper TTS server + the real output device (needs Docker + a sound device)
//!   cargo run -- llm-translate-text "<text>"                 -> one real LLM round-trip, no mic (needs the LLM server)
//!   cargo run -- settings-default                           -> print the default AppRuntimeConfig as pretty JSON
//!   cargo run -- settings-validate <path>                   -> load + validate a settings JSON file (exit 0 on success, 1 on error)
//!   cargo run -- app-mock-flow                              -> exercise the mock AppService flow end-to-end (no mic, no Docker)
//!   cargo run -- mock-voice-flow                            -> full five-stage mock loop: transcript -> translation -> speech -> play (no mic, no Docker, no TTS)
//!   cargo run -- utterance-test                             -> feed a synthetic frame pattern through the endpointing state machine (no mic)
//!   cargo run -- session-export-demo                        -> run a mock session, then export it as JSON + text under the per-user data dir
//!
//! Only the `mic` mode runs forever; everything else exits on its own.

// Module declarations now live in `src/lib.rs` so this binary and
// the `tardis-ui-shell` desktop crate (`src-tauri`) share the same
// audio + transcription + translation surface through one library.
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tardis::{
    app::{
        config::{AppMode, AppRuntimeConfig, AudioSource, validate_runtime_config},
        events::{AppEvent, AppStatus, format_app_event_for_console, status_label},
        live_events::{build_output_event, build_speech_event, build_transcript_event},
        service::AppService,
        session::{TranscriptSession, apply_app_event_to_session, create_session},
        settings_store,
    },
    audio,
    audio::player::{MockPlayer, Player},
    config, processor,
    processor::processor::ProcessMode,
    processor::{DEFAULT_PROCESSOR_NAME, build_processor},
    session_store,
    synthesis::{MockSynthesizer, Speech, Synthesizer, chunk_duration_ms},
    transcription,
};

use anyhow::{Context, Result, anyhow};
use cpal::traits::StreamTrait;

fn main() -> Result<()> {
    if let Some(result) = transcription::whisper_worker::maybe_run() {
        return result;
    }
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        None | Some("devices") => run_devices(),
        Some("mic") => run_mic_continuous(),
        Some("mic-5s") => run_mic_for(Duration::from_secs(config::DEFAULT_SHORT_CAPTURE_SECONDS)),
        Some("record-5s") => run_record_5s(),
        Some("chunk-test") => run_chunk_test(),
        Some("mock-transcribe") => run_mock_transcribe(),
        Some("save-chunks-test") => run_save_chunks_test(),
        Some("mock-transcribe-file") => run_mock_transcribe_file(),
        Some("mock-translate") => run_mock_translate(),
        Some("local-transcribe-file") => run_local_transcribe_file(),
        Some("live-local-transcribe") => run_live_local_transcribe(),
        Some("say-text") => run_say_text(),
        Some("llm-translate-text") => run_llm_translate_text(),
        Some("app-mock-flow") => run_app_mock_flow(),
        Some("mock-voice-flow") => run_mock_voice_flow(),
        Some("session-export-demo") => run_session_export_demo(),
        Some("utterance-test") => {
            audio::endpoint::run_utterance_test();
            Ok(())
        }
        Some("settings-default") => run_settings_default(),
        Some("settings-validate") => run_settings_validate(),
        Some(other) => {
            eprintln!("Unknown mode: {other}");
            eprintln!(
                "Usage: cargo run [-- devices [--output] [--source mic|system] | -- mic | -- mic-5s | -- record-5s | -- chunk-test | -- mock-transcribe | -- save-chunks-test | -- mock-transcribe-file <path> | -- mock-translate | -- local-transcribe-file [--provider <name>] <path> | -- live-local-transcribe [--provider <name>] [--processor <name>] [--synthesizer <name>] [--source mic|system|both] [--input-device <id>] [--mode translate|respond|notes] [--file <wav>] [--remote-file <wav>] | -- say-text \"<text>\" | -- llm-translate-text \"<text>\" | -- app-mock-flow | -- mock-voice-flow | -- utterance-test | -- session-export-demo | -- settings-default | -- settings-validate <path>]"
            );
            std::process::exit(2);
        }
    }
}

fn run_devices() -> Result<()> {
    let host = cpal::default_host();
    let args: Vec<String> = std::env::args().collect();
    let mut output_only = false;
    let mut audio_source = AudioSource::Mic;

    let mut i = 2;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--output" => output_only = true,
            "--source" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    anyhow!(
                        "--source requires a value (e.g. --source system)\nUsage: cargo run -- devices [--output] [--source mic|system]"
                    )
                })?;
                audio_source = value.parse::<AudioSource>().map_err(|e| anyhow!("{e}"))?;
                i += 1;
            }
            other if other.starts_with("--source=") => {
                audio_source = other["--source=".len()..]
                    .parse::<AudioSource>()
                    .map_err(|e| anyhow!("{e}"))?;
            }
            other => {
                return Err(anyhow!(
                    "unexpected argument: {other}\nUsage: cargo run -- devices [--output] [--source mic|system]"
                ));
            }
        }
        i += 1;
    }

    if output_only && matches!(audio_source, AudioSource::System | AudioSource::Both) {
        return Err(anyhow!(
            "--output lists playback devices; --source {} lists capture devices. Pick one.",
            audio_source.as_label()
        ));
    }
    if output_only {
        // The situated check, per the piper ticket: without a sound
        // output device the real player cannot be exercised at all.
        return audio::devices::print_output_devices(&host);
    }
    match audio_source {
        AudioSource::Mic => audio::devices::print_device_info(&host),
        AudioSource::System => audio::devices::print_system_devices(&host),
        AudioSource::Both => Err(anyhow!(
            "--source both captures the microphone and system audio together; devices lists one source. Pass mic or system."
        )),
    }
}

/// Speak one line through the local Piper server and the real output
/// device, then exit. `say-text` minimizes the piper path to one
/// request with no microphone and no session: the same
/// [`tardis::synthesis::LocalHttpSynthesizer`] the live loop uses, the
/// same [`tardis::audio::player::CpalPlayer`], one chunk, one play.
///
/// Needs the Docker container up (`docker compose -f
/// docker/piper/docker-compose.yml up -d`) and an output device;
/// both failures print a readable error and exit non-zero.
fn run_say_text() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let text = args.get(2).ok_or_else(|| {
        anyhow!("say-text requires a text argument\nUsage: cargo run -- say-text \"<text>\"")
    })?;

    let speech = tardis::synthesis::Speech {
        text: text.clone(),
        language: config::DEFAULT_TARGET_LANGUAGE.to_string(),
    };
    // Synthesize first: a server problem should abort before the
    // player opens a device and speaks silence.
    let chunk = match tardis::synthesis::build_synthesizer("piper")?.synthesize(&speech) {
        Ok(Some(chunk)) => chunk,
        Ok(None) => anyhow::bail!("nothing to speak for the text given"),
        Err(e) => return Err(e),
    };
    println!(
        "speaking {} ms ({} samples, {} Hz, {} ch)...",
        tardis::synthesis::chunk_duration_ms(&chunk),
        chunk.samples.len(),
        chunk.sample_rate,
        chunk.channels,
    );

    let mut player = tardis::audio::player::CpalPlayer::new(&cpal::default_host(), None)
        .context("open the output device for say-text")?;
    player.play_chunk(&chunk)?;
    Ok(())
}

fn run_mic_continuous() -> Result<()> {
    // `stream` is held to keep the audio thread alive; the OS handles Ctrl+C
    // by tearing down the process, which drops the stream and stops capture.
    let stream = audio::mic::start_default_mic_capture()?;
    stream.play()?;
    println!("Listening to microphone... Press Ctrl+C to stop.");
    loop {
        thread::sleep(Duration::from_millis(500));
    }
}

fn run_mic_for(duration: Duration) -> Result<()> {
    let stream = audio::mic::start_default_mic_capture()?;
    stream.play()?;
    println!("Capturing for {} seconds...", duration.as_secs());
    let start = Instant::now();
    while start.elapsed() < duration {
        thread::sleep(Duration::from_millis(50));
    }
    println!("Capture finished.");
    Ok(())
}

/// Print the default [`AppRuntimeConfig`] as pretty JSON.
///
/// Mirrors the file the Tauri shell's `save_runtime_settings`
/// command would write for the same default. Useful for:
///
/// - Sanity-checking what the live backend starts with.
/// - Bootstrapping a fresh `runtime.json` (pipe into the
///   `<OS config dir>/tardis/runtime.json` path the
///   `settings-validate` command understands).
/// - Cross-checking the CLI defaults match the UI defaults
///   the Tauri shell pre-populates the settings panel with.
///
/// Pure: no FS, no microphone, no Docker. The output is
/// `serde_json::to_string_pretty` of the normalized default
/// config so it is directly pipe-able into a `runtime.json`
/// file.
fn run_settings_default() -> Result<()> {
    let json = settings_store::serialize_runtime_config(&AppRuntimeConfig::default())?;
    println!("{json}");
    Ok(())
}

/// Load + validate a settings JSON file at `<path>` and print
/// whether it is valid.
///
/// Exit codes:
/// - `0` — file loaded and validated successfully. The
///   resolved values are printed so the operator can confirm
///   which provider / language pair the file pins.
/// - `1` — the path is missing, or the file failed to parse,
///   failed validation, or hit another I/O error. The original
///   `SettingsStoreError` is preserved in the error output so
///   the operator can tell a missing file from a parse error
///   or an out-of-bounds threshold without re-running the
///   command.
///
/// A file that passes here is one the Tauri shell's
/// `load_runtime_settings` command will accept on next launch.
/// That command still returns the default config when its own
/// settings file is absent. This command reports a missing path
/// as an error.
fn run_settings_validate() -> Result<()> {
    let path = std::env::args().nth(2).ok_or_else(|| {
        anyhow!(
            "settings-validate requires a path argument.\n\
             Usage: cargo run -- settings-validate <path-to-runtime.json>"
        )
    })?;
    let path_buf = std::path::PathBuf::from(&path);
    match settings_store::load_from_path(&path_buf) {
        Ok(cfg) => {
            println!("valid: {path}");
            println!("transcription_provider: {}", cfg.transcription_provider);
            println!("source_language:        {}", cfg.source_language);
            println!("target_language:        {}", cfg.target_language);
            println!("chunk_duration_ms:      {}", cfg.chunk_duration_ms);
            println!("volume_threshold:       {}", cfg.volume_threshold);
            Ok(())
        }
        Err(e) => {
            eprintln!("invalid: {path}");
            // `{e:#}` prints the full anyhow error chain (Display
            // alone only shows the top-level message), so the
            // underlying `serde_json` parse error's line/column
            // and the validator's first-violation message both
            // surface in the operator's terminal.
            eprintln!("reason: {e:#}");
            std::process::exit(1);
        }
    }
}

/// Manual smoke test for the [`tardis::app`] orchestration
/// layer.
///
/// What it does:
/// 1. Builds an [`AppService`] from the default
///    [`AppRuntimeConfig`] (provider `mock-local`, languages
///    `en -> es`).
/// 2. Calls `start_listening_mock`, prints the resulting event.
/// 3. Runs `run_mock_text_flow` with the
///    `"mock transcript: speech detected"` string used by the
///    existing mock UI surface, prints the emitted transcript
///    + translation events.
/// 4. Calls `stop_listening`, prints the resulting event.
/// 5. Prints the final state summary.
///
/// What it deliberately does **not** do (despite the word
/// "listening" in the helper names):
/// - Open the microphone or start a CPAL stream.
/// - Reach the faster-whisper Docker container.
/// - Bind to a Tauri runtime.
/// - Persist anything to disk.
///
/// This command exists for the developer to validate that the
/// `app` module + `MockProcessor` are wired together end-to-end
/// in one short synchronous run.
fn run_app_mock_flow() -> Result<()> {
    println!("=== app-mock-flow (sync smoke for AppService) ===\n");

    let mut service = AppService::new(AppRuntimeConfig::default())
        .map_err(|e| anyhow!("AppService::new with default config failed: {e}"))?;

    // 1. Start listening (one StatusChanged(Listening) event).
    print_step("start_listening_mock");
    print_events(&service.start_listening_mock());

    // 2. Run mock text flow with the canonical UI mock phrase.
    print_step("run_mock_text_flow(\"mock transcript: speech detected\")");
    print_events(&service.run_mock_text_flow("mock transcript: speech detected"));

    // 3. Stop listening (one StatusChanged(Stopped) event).
    print_step("stop_listening");
    print_events(&service.stop_listening());

    // 4. Demonstrate the silent-skip path. `run_mock_text_flow`
    //    returns an empty `Vec<AppEvent>` for empty / whitespace
    //    input so `print_events` shows "(no events)". The UI shell
    //    must not render an "empty transcript" toast on
    //    every capture tick and the CLI follows the same
    //    philosophy.
    print_step("run_mock_text_flow(\"\")  // silent-skip demo");
    print_events(&service.run_mock_text_flow(""));

    // 5. Final summary so the operator can sanity-check the
    //    resulting state without re-reading the event log.
    println!("\n=== summary ===");
    let state = service.state();
    println!("final status:     {}", status_label(state.status));
    println!("last_transcript:  {:?}", state.last_transcript);
    println!("last_output: {:?}", state.last_output);
    println!("\n=== done ===");
    Ok(())
}

/// Manual smoke test for the full five-stage mock loop:
/// transcript -> translation -> synthesis -> playback.
///
/// What it does:
/// 1. Takes the canonical mock phrase as the transcript (the capture
///    and transcribe stages collapse into that literal; both real
///    stages are exercised by their own modes).
/// 2. Runs it through [`MockProcessor`] with the default language
///    pair from [`AppRuntimeConfig::default`].
/// 3. Synthesizes the rendered text with [`MockSynthesizer`] and hands
///    the chunk to [`MockPlayer`], which records instead of playing.
/// 4. Prints one console line per event, using the same
///    [`format_app_event_for_console`] the live pipeline uses.
///
/// What it deliberately does **not** do: open the microphone, reach
/// Docker, call a TTS service, or make a sound. It is the cheapest way
/// to confirm the stage contracts line up (`speech` event included)
/// on a machine with no audio hardware at all.
fn run_mock_voice_flow() -> Result<()> {
    println!("=== mock-voice-flow (five-stage mock loop: text -> speech) ===\n");

    let config = AppRuntimeConfig::default();
    let transcript_text = "mock transcript: speech detected";

    let processor = build_processor(DEFAULT_PROCESSOR_NAME)?;
    let mode = ProcessMode::Translate {
        source_language: config.source_language.clone(),
        target_language: config.target_language.clone(),
    };
    let synthesizer = MockSynthesizer::new();
    let mut player = MockPlayer::new();
    let mut events: Vec<AppEvent> = Vec::with_capacity(3);

    // 1. Transcript (capture + transcribe).
    events.push(
        build_transcript_event(
            1,
            transcript_text.to_string(),
            config.transcription_provider.clone(),
            true,
            // Synthetic text: this flow never captured audio.
            0,
            // No capture device. The host microphone is the attribution a
            // text-only flow has always had.
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side"),
    );

    // 2. Process (translate mode; `build_processor` dispatch).
    let output = processor
        .process(transcript_text, &mode)?
        .ok_or_else(|| anyhow!("mock processor returned no output for a non-empty transcript"))?;
    let spoken_text = output.text.clone();
    events.push(build_output_event(1, &output));

    // 3. Synthesize + 4. play. `Ok(None)` is a normal "nothing to
    //    say"; for the canonical phrase it must not happen, so treat it
    //    as a contract violation here.
    let speech = Speech {
        text: spoken_text,
        language: config.target_language.clone(),
    };
    let chunk = match synthesizer.synthesize(&speech) {
        Ok(Some(chunk)) => chunk,
        Ok(None) => anyhow::bail!("mock synthesizer returned no audio for non-empty speech"),
        Err(e) => return Err(e.context("mock synthesizer failed")), // unreachable for the deterministic mock
    };
    let duration_ms = chunk_duration_ms(&chunk);
    player
        .play_chunk(&chunk)
        .context("mock player failed to accept the chunk")?;
    events.push(build_speech_event(
        1,
        speech.text,
        speech.language,
        duration_ms,
        chunk.is_final,
    ));

    println!();
    for event in &events {
        // Errors to stderr, same routing as the live loop: scripts
        // that read stdout must not end up swallowing a failure.
        match event {
            AppEvent::Error(_) => eprintln!("{}", format_app_event_for_console(event)),
            _ => println!("{}", format_app_event_for_console(event)),
        }
    }

    println!("\n=== summary ===");
    println!("provider:  {}", config.transcription_provider);
    println!(
        "languages: {} -> {}",
        config.source_language, config.target_language
    );
    println!(
        "spoken:    {} chunk(s), {} ms via mock player (nothing audible)",
        player.played_count(),
        player.played_duration_ms(),
    );
    println!("\n=== done ===");
    Ok(())
}

/// CLI smoke surface for the session export.
///
/// Runs a mock session through [`AppService`] plus the same event builders
/// the live runner uses, folds every event into a
/// [`TranscriptSession`] via [`apply_app_event_to_session`], and exports
/// the finished session once at close. The JSON and text files go under
/// the OS per-user data directory (`session_export_dir`), never the repo
/// working directory; see issue #77 for the location policy.
///
/// Folding is incremental, like the future Tauri export buttons will be:
/// the aggregation sink is kept current while the session runs, and the
/// render + write happen at the moment the export is asked for (here,
/// after `stopped`).
///
/// No microphone, no Docker, no network. The JSON is read back and
/// deserialized before the summary prints, so the round trip the ticket
/// asks for is proven by the command itself.
fn run_session_export_demo() -> Result<()> {
    println!("=== session-export-demo (mock session -> JSON + text export) ===\n");

    let config = AppRuntimeConfig::default();
    let mut service = AppService::new(config.clone())
        .map_err(|e| anyhow!("AppService::new with default config failed: {e}"))?;

    let mut events = service.start_listening_mock();
    // Chunk 1: the service's synthetic flow (transcript + output).
    events.extend(service.run_mock_text_flow("mock transcript: speech detected"));

    // Chunk 2: the service pins its synthetic flow to chunk 1, so a second
    // chunk is built from the same builders the live runner uses. That
    // gives the export more than one entry without inventing a new
    // pipeline.
    let second_text = "the demo folds events as the session runs";
    let processor = build_processor(DEFAULT_PROCESSOR_NAME)?;
    let mode = ProcessMode::Translate {
        source_language: config.source_language.clone(),
        target_language: config.target_language.clone(),
    };
    let output = processor
        .process(second_text, &mode)?
        .ok_or_else(|| anyhow!("mock processor returned no output for a non-empty transcript"))?;
    events.push(
        build_transcript_event(
            2,
            second_text.to_string(),
            config.transcription_provider.clone(),
            true,
            // Synthetic text: this flow never captured audio.
            0,
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side"),
    );
    events.push(build_output_event(2, &output));
    events.extend(service.stop_listening());

    let mut session = create_session(
        "demo".to_string(),
        config.transcription_provider.clone(),
        config.source_language.clone(),
        config.target_language.clone(),
        timestamp_label(),
    );
    for event in &events {
        apply_app_event_to_session(&mut session, event);
        if let AppEvent::StatusChanged(AppStatus::Stopped) = event {
            session.ended_at = Some(timestamp_label());
        }
    }

    let export_dir = session_store::session_export_dir(&platform_data_dir()?);
    let paths = session_store::export_session(&session, &export_dir)?;

    let json = std::fs::read_to_string(&paths.json)
        .with_context(|| format!("could not read back {}", paths.json.display()))?;
    let parsed: TranscriptSession = serde_json::from_str(&json)
        .with_context(|| format!("exported JSON at {} does not parse", paths.json.display()))?;
    if parsed != session {
        anyhow::bail!("exported JSON does not round-trip back to the session");
    }

    println!("\n=== summary ===");
    println!("entries:    {}", session.entries.len());
    println!("json:       {}", paths.json.display());
    println!("text:       {}", paths.text.display());
    println!("round trip: ok");
    println!("\n=== done ===");
    Ok(())
}

/// OS per-user data directory the session exports live under.
///
/// Mirrors the audit line from issue #77: a session artefact never lands
/// in the repository working directory. The Tauri shell asks
/// `tauri::Manager::path()`; the CLI reads the platform's standard
/// variable instead of adding a platform crate for one path.
fn platform_data_dir() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Ok(require_env(
            "HOME",
            "HOME is not set; cannot resolve the per-user data directory",
        )?
        .join("Library")
        .join("Application Support"))
    }
    #[cfg(windows)]
    {
        require_env(
            "APPDATA",
            "APPDATA is not set; cannot resolve the per-user data directory",
        )
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        linux_data_dir_from(xdg_data_home, home).ok_or_else(|| {
            anyhow!(
                "neither XDG_DATA_HOME nor HOME is an absolute path; \
                 cannot resolve the per-user data directory"
            )
        })
    }
}

/// Pick the Linux data directory from the values already read from the
/// environment.
///
/// A relative value is ignored. XDG says a relative `XDG_DATA_HOME` is
/// invalid, and honoring one would put the export under the working
/// directory. Pure, so the guard is testable without touching the process
/// environment.
#[cfg(not(any(target_os = "macos", windows)))]
fn linux_data_dir_from(xdg_data_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    xdg_data_home.filter(|path| path.is_absolute()).or_else(|| {
        home.filter(|path| path.is_absolute())
            .map(|home| home.join(".local").join("share"))
    })
}

#[cfg(any(target_os = "macos", windows))]
fn require_env(name: &str, message: &str) -> Result<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| anyhow!("{message}"))
}

/// Caller-supplied timestamp for the session metadata block.
///
/// Epoch seconds keep the model free of a date/time dependency; the
/// export struct documents the field as an opaque caller string.
fn timestamp_label() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => format!("unix:{}", elapsed.as_secs()),
        Err(_) => "unix:0".to_string(),
    }
}

fn print_step(name: &str) {
    println!("\n[step] {name}");
}

fn print_events(events: &[AppEvent]) {
    if events.is_empty() {
        println!("  (no events)");
        return;
    }
    for (i, event) in events.iter().enumerate() {
        // `{:#?}` prints each event on its own block with field
        // labels so the operator can scan transcript vs
        // translation shapes at a glance.
        println!("  [event {i}] {event:#?}");
    }
}

fn run_record_5s() -> Result<()> {
    audio::recorder::record_default_mic_to_wav_for_seconds(
        config::DEFAULT_SHORT_CAPTURE_SECONDS,
        config::DEFAULT_MIC_RECORDING_PATH,
    )
}

fn run_chunk_test() -> Result<()> {
    audio::chunker::run_chunk_test(
        config::DEFAULT_PIPELINE_TEST_SECONDS,
        config::DEFAULT_CHUNK_DURATION_MS,
    )
}

fn run_mock_transcribe() -> Result<()> {
    transcription::pipeline::run_mock_transcription_test(
        config::DEFAULT_PIPELINE_TEST_SECONDS,
        config::DEFAULT_CHUNK_DURATION_MS,
    )
}

fn run_save_chunks_test() -> Result<()> {
    audio::chunk_recorder::run_save_chunks_test(
        config::DEFAULT_PIPELINE_TEST_SECONDS,
        config::DEFAULT_CHUNK_DURATION_MS,
        config::DEFAULT_CHUNKS_DIR,
    )
}

fn run_mock_transcribe_file() -> Result<()> {
    let path = std::env::args().nth(2).ok_or_else(|| {
        anyhow!("mock-transcribe-file requires a path argument.\nUsage: cargo run -- mock-transcribe-file <path-to-wav>")
    })?;
    transcription::file_pipeline::run_mock_transcribe_file(&path)
}

fn run_mock_translate() -> Result<()> {
    processor::pipeline::run_mock_translate_test(
        config::DEFAULT_PIPELINE_TEST_SECONDS,
        config::DEFAULT_CHUNK_DURATION_MS,
        config::DEFAULT_SOURCE_LANGUAGE,
        config::DEFAULT_TARGET_LANGUAGE,
    )
}

/// Send a WAV file on disk to a
/// [`transcription::LocalTranscriptionProvider`] selected by the
/// `--provider` flag and print the plaintext transcript.
///
/// Default provider is `"local-whisper"` (the self-hosted
/// faster-whisper Docker HTTP server). Pass `--provider mock-local`
/// to use the deterministic offline stub instead. It needs no Docker
/// and echoes `"mock transcript for <basename>"` for whatever
/// path is given. Connection-level errors from the Docker provider
/// still carry an explicit "is the Docker container running?"
/// remediation hint.
///
/// Usage:
///   cargo run -- local-transcribe-file [--provider <name>] <path-to-wav>
/// Live chunk-by-chunk local transcription from the default
/// microphone. Defaults: `--provider mock-local` (no Docker
/// required), `--processor mock`, `--synthesizer mock` (counts instead
/// of playing, no sound device required). Pass `--synthesizer piper`
/// to speak replies through the local Piper TTS server and the real
/// output device, optionally `--device <substring>` to pick it.
/// `--mode notes` transcribes each utterance and stops: no processor,
/// no synthesizer, no playback. Each notes session writes a new file
/// under `output/notes`. `--file <wav>` runs that notes path on one
/// file and does not open a capture device. `--source both` with
/// `--file` and `--remote-file` writes both sides from WAVs.
///
/// The CLI builds the [`AppRuntimeConfig`] itself and calls the
/// canonical driver, the same one the Tauri shell uses.
///
/// This is **not** true streaming: each speech-like chunk is
/// written to a temporary WAV file in `output/live_chunks/`,
/// sent through the selected
/// [`transcription::LocalTranscriptionProvider`], and deleted
/// after transcription. Silence chunks are skipped.
fn run_live_local_transcribe() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    let mut provider_name = "mock-local".to_string();
    let mut processor_name = processor::DEFAULT_PROCESSOR_NAME.to_string();
    let mut synthesizer_name = "mock".to_string();
    let mut audio_source = AudioSource::Mic;
    let mut input_device: Option<String> = None;
    let mut player_device: Option<String> = None;
    let mut host_names: Vec<String> = Vec::new();
    let mut requested_mode = RequestedMode::Translate;
    let mut dry_run = false;
    let mut wav_file: Option<String> = None;
    let mut remote_file: Option<String> = None;
    let mut source_was_set = false;

    // [0] = binary path, [1] = "live-local-transcribe"; start at [2].
    let mut i = 2;
    while i < args.len() {
        let arg = &args[i];
        if let Some(value) = flag_value(arg, &args, &mut i, "--provider", "mock-local")? {
            provider_name = value;
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--processor", "llm")? {
            processor_name = value;
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--synthesizer", "piper")? {
            synthesizer_name = value;
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--source", "system")? {
            source_was_set = true;
            audio_source = value.parse::<AudioSource>().map_err(|e| anyhow!("{e}"))?;
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--input-device", "<device id>")?
        {
            input_device = Some(value.trim().to_string());
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--device", "<output device>")? {
            player_device = Some(value.trim().to_string());
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--mode", "notes")? {
            requested_mode = parse_requested_mode(&value)?;
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--remote-file", "<wav>")? {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(anyhow!("--remote-file requires a WAV path"));
            }
            remote_file = Some(trimmed.to_string());
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--file", "<wav>")? {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(anyhow!("--file requires a WAV path"));
            }
            wav_file = Some(trimmed.to_string());
        } else if let Some(value) = flag_value(arg, &args, &mut i, "--host", "<name>")? {
            host_names.push(value.trim().to_string());
        } else if arg == "--dry-run" {
            dry_run = true;
        } else {
            return Err(anyhow!(
                "unexpected argument: {arg}\nUsage: cargo run -- live-local-transcribe [--provider <name>] [--processor <name>] [--synthesizer <name>] [--source mic|system|both] [--input-device <id>] [--device <output device>] [--mode translate|respond|notes] [--host <name>] [--dry-run] [--file <wav>] [--remote-file <wav>]"
            ));
        }
        i += 1;
    }
    if dry_run && !matches!(requested_mode, RequestedMode::Respond) {
        return Err(anyhow!("--dry-run only means something in --mode respond"));
    }
    if !matches!(requested_mode, RequestedMode::Respond) && !host_names.is_empty() {
        return Err(anyhow!(
            "--host is a respond-mode flag: add --mode respond or drop it"
        ));
    }
    if wav_file.is_some() && !matches!(requested_mode, RequestedMode::Notes) {
        return Err(anyhow!(
            "--file is the no-microphone path for --mode notes; drop --file or pass --mode notes"
        ));
    }
    if remote_file.is_some() && wav_file.is_none() {
        return Err(anyhow!(
            "--remote-file needs --file for the microphone side"
        ));
    }
    if remote_file.is_some() && audio_source != AudioSource::Both {
        return Err(anyhow!("--remote-file is only for --source both"));
    }
    if remote_file.is_some() && !matches!(requested_mode, RequestedMode::Notes) {
        return Err(anyhow!(
            "--remote-file is the no-device path for --mode notes"
        ));
    }
    if let Err(message) = reject_capture_flags_on_a_file_run(
        wav_file.is_some(),
        remote_file.is_some(),
        source_was_set,
        input_device.is_some(),
    ) {
        return Err(anyhow!(message));
    }
    let mode = match requested_mode {
        RequestedMode::Respond => AppMode::Respond {
            policy: crate::processor::processor::RespondPolicy {
                host_names,
                answer_questions_only: true,
                require_name: true,
                allow_commitments: false,
            },
        },
        RequestedMode::Translate => AppMode::Translate,
        RequestedMode::Notes => AppMode::Notes,
    };

    let config = AppRuntimeConfig {
        transcription_provider: provider_name,
        processor_provider: processor_name,
        synthesizer_provider: synthesizer_name,
        player_device,
        source_language: config::DEFAULT_SOURCE_LANGUAGE.to_string(),
        target_language: config::DEFAULT_TARGET_LANGUAGE.to_string(),
        chunk_duration_ms: config::DEFAULT_CHUNK_DURATION_MS,
        volume_threshold: config::DEFAULT_VOLUME_THRESHOLD,
        hangover_ms: config::DEFAULT_HANGOVER_MS,
        min_speech_ms: config::DEFAULT_MIN_SPEECH_MS,
        max_utterance_ms: config::DEFAULT_MAX_UTTERANCE_MS,
        input_device,
        audio_source,
        mode,
        dry_run,
    };
    // The CLI builds its own config rather than loading one, so it runs the
    // same validation the Tauri command does: a system session whose player
    // names the captured loopback must fail here, not echo on the first
    // utterance.
    validate_runtime_config(&config).map_err(|e| anyhow!("invalid session config: {e}"))?;
    // One handler for the capture loop and for `--file`. The file path
    // used to return before this was installed, so Ctrl-C during
    // `--provider local-whisper` killed the process before `[status] stopped`.
    let stop = install_ctrl_c_stop()?;
    let worker_exe = std::env::current_exe()
        .context("locate this executable so Stop can cancel a Whisper request")?;
    let live_stop = transcription::LiveStop {
        signal: &stop,
        worker_exe: &worker_exe,
    };
    let notes_dir = std::path::Path::new(config::NOTES_DIR);
    if let (Some(mic_path), Some(remote_path)) = (wav_file.as_deref(), remote_file.as_deref()) {
        return transcription::live_local::run_notes_files_with_stop(
            &config,
            notes_dir,
            &[
                (std::path::Path::new(mic_path), AudioSource::Mic),
                (std::path::Path::new(remote_path), AudioSource::System),
            ],
            Some(&live_stop),
            print_live_event,
        )
        .map(|_| ());
    }
    if let Some(path) = wav_file {
        return transcription::live_local::run_notes_file_with_stop(
            &config,
            std::path::Path::new(&path),
            notes_dir,
            Some(&live_stop),
            print_live_event,
        )
        .map(|_| ());
    }
    transcription::live_local::run_live_local_transcription_with_config_and_events(
        config,
        std::path::Path::new(config::LIVE_CHUNKS_DIR),
        Some(config::DEFAULT_PIPELINE_TEST_SECONDS),
        Some(live_stop),
        print_live_event,
    )
}

/// First Ctrl-C asks the session to stop. A second one exits if a provider
/// call is stuck and the flag is already set. Shared by the live capture
/// loop and `--file`, which can block inside local-whisper.
fn install_ctrl_c_stop() -> Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_handler = Arc::clone(&stop);
    ctrlc::set_handler(move || {
        if stop_for_handler.swap(true, Ordering::SeqCst) {
            std::process::exit(130);
        }
    })
    .context("install the Ctrl-C handler for the live session")?;
    Ok(stop)
}

/// Which `--mode` the CLI was asked for, before respond's host list is
/// attached. Notes and translate carry no extra payload.
#[derive(Debug)]
enum RequestedMode {
    Translate,
    Respond,
    Notes,
}

/// Parse `--mode`. Case-insensitive and trimmed, because it comes from a
/// shell. An unknown value lists the accepted names.
fn parse_requested_mode(value: &str) -> Result<RequestedMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "translate" => Ok(RequestedMode::Translate),
        "respond" => Ok(RequestedMode::Respond),
        "notes" => Ok(RequestedMode::Notes),
        other => Err(anyhow!(
            "unknown mode \"{other}\": valid values are translate, respond, notes"
        )),
    }
}

/// Errors go to stderr so redirecting stdout keeps the transcript clean
/// and scripts can detect failures.
fn print_live_event(event: AppEvent) {
    let line = format_app_event_for_console(&event);
    match event {
        AppEvent::Error(_) => eprintln!("{line}"),
        _ => println!("{line}"),
    }
}

/// Parse one `--flag value` / `--flag=value` occurrence at `args[i]`.
///
/// Returns `Ok(None)` when `arg` is not this flag, `Ok(Some(value))`
/// when it is, and an error with remediation when `--flag` dangles
/// without a value. The `missing_example` text names the flag's shape
/// in the error, so the fix is on the same line as the problem.
fn flag_value(
    arg: &str,
    args: &[String],
    i: &mut usize,
    flag: &str,
    missing_example: &str,
) -> Result<Option<String>> {
    let (value, advance) = if arg == flag {
        let next = *i + 1;
        let value = args.get(next).ok_or_else(|| {
            anyhow!(
                "{flag} requires a value (e.g. {flag} {missing_example})\nUsage: cargo run -- live-local-transcribe [--provider <name>] [--processor <name>] [--synthesizer <name>] [--mode translate|respond|notes] [--file <wav>]"
            )
        })?;
        (value.clone(), true)
    } else if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
        (value.to_string(), false)
    } else {
        return Ok(None);
    };
    if advance {
        *i += 1;
    }
    Ok(Some(value))
}

/// One LLM round-trip with no microphone and no TTS.
///
/// Use it to check `TARDIS_LLM_API_KEY`, `LLM_BASE_URL` and `LLM_MODEL`
/// against a working server before wiring live capture: the same prompt the
/// loop uses, one request, the translation on stdout.
fn run_llm_translate_text() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let text = args.get(2).ok_or_else(|| {
        anyhow!(
            "llm-translate-text requires a text argument\nUsage: cargo run -- llm-translate-text \"<text>\""
        )
    })?;
    let processor = build_processor("llm")?;
    let mode = ProcessMode::Translate {
        source_language: config::DEFAULT_SOURCE_LANGUAGE.to_string(),
        target_language: config::DEFAULT_TARGET_LANGUAGE.to_string(),
    };
    match processor.process(text, &mode) {
        Ok(Some(output)) => {
            println!("{}", output.text);
            Ok(())
        }
        Ok(None) => Err(anyhow!(
            "the llm processor produced no output for non-empty input"
        )),
        Err(err) => Err(err.context("the llm processor failed")),
    }
}

fn run_local_transcribe_file() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    let mut provider_name = "local-whisper".to_string();
    let mut path: Option<String> = None;

    // [0] = binary path, [1] = "local-transcribe-file"; start at [2].
    let mut i = 2;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--provider" {
            i += 1;
            if i >= args.len() {
                return Err(anyhow!(
                    "--provider requires a value (e.g. --provider mock-local)\nUsage: cargo run -- local-transcribe-file [--provider <name>] <path-to-wav>"
                ));
            }
            provider_name = args[i].clone();
        } else if let Some(value) = arg.strip_prefix("--provider=") {
            provider_name = value.to_string();
        } else {
            // Positional argument: must be the path. Reject extras
            // rather than silently dropping them so the user can fix
            // the order on their side.
            if path.is_some() {
                return Err(anyhow!(
                    "unexpected extra positional argument: {arg}\nUsage: cargo run -- local-transcribe-file [--provider <name>] <path-to-wav>"
                ));
            }
            path = Some(arg.clone());
        }
        i += 1;
    }

    let path = path.ok_or_else(|| {
        anyhow!("Usage: cargo run -- local-transcribe-file [--provider <name>] <path-to-wav>")
    })?;

    let provider = transcription::build_provider(&provider_name)?;

    println!("file:     {}", path);
    println!("provider: {}", provider.name());
    println!("transcribing...\n");

    match provider.transcribe(&path, None) {
        Ok(Some(text)) => {
            println!("transcript:");
            println!("{}", text);
            Ok(())
        }
        Ok(None) => Err(anyhow!("transcription cancelled without a stop signal")),
        Err(e) => Err(e),
    }
}

// ===== Unit tests ========================================================

/// `--file` never opens a capture device, including the two-WAV both path.
/// A single file also rejects `--source`, because that path has one side.
fn reject_capture_flags_on_a_file_run(
    has_wav: bool,
    has_remote: bool,
    source_was_set: bool,
    has_input_device: bool,
) -> Result<(), &'static str> {
    if has_wav && !has_remote && (source_was_set || has_input_device) {
        return Err(
            "--file reads one WAV and does not open a capture device; drop --source and --input-device",
        );
    }
    if has_wav && has_input_device {
        return Err("--file does not open a capture device; drop --input-device");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::RequestedMode;
    use super::parse_requested_mode;
    use super::reject_capture_flags_on_a_file_run;

    #[test]
    fn parse_requested_mode_accepts_notes() {
        assert!(matches!(
            parse_requested_mode(" notes ").unwrap(),
            RequestedMode::Notes
        ));
        assert!(matches!(
            parse_requested_mode("NOTES").unwrap(),
            RequestedMode::Notes
        ));
    }

    #[test]
    fn two_file_notes_rejects_an_input_device() {
        let err = reject_capture_flags_on_a_file_run(true, true, true, true).unwrap_err();
        assert!(err.contains("--input-device"), "got: {err}");
        assert!(reject_capture_flags_on_a_file_run(true, true, true, false).is_ok());
    }

    #[test]
    fn one_file_notes_rejects_source_and_input_device() {
        let err = reject_capture_flags_on_a_file_run(true, false, false, true).unwrap_err();
        assert!(err.contains("--input-device"), "got: {err}");
        let err = reject_capture_flags_on_a_file_run(true, false, true, false).unwrap_err();
        assert!(err.contains("--source"), "got: {err}");
    }

    #[test]
    fn parse_requested_mode_lists_the_three_names() {
        let err = parse_requested_mode("interrogate").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("interrogate"), "got: {msg}");
        assert!(msg.contains("translate"), "got: {msg}");
        assert!(msg.contains("respond"), "got: {msg}");
        assert!(msg.contains("notes"), "got: {msg}");
    }
}

#[cfg(all(test, not(any(target_os = "macos", windows))))]
mod linux_data_dir_tests {
    use super::*;

    #[test]
    fn linux_data_dir_prefers_an_absolute_xdg_dir() {
        assert_eq!(
            linux_data_dir_from(
                Some(PathBuf::from("/xdg/data")),
                Some(PathBuf::from("/home/person"))
            ),
            Some(PathBuf::from("/xdg/data"))
        );
    }

    #[test]
    fn linux_data_dir_ignores_a_relative_xdg_dir() {
        // A relative XDG_DATA_HOME is invalid per XDG and would point into
        // the working directory, so it must not win.
        assert_eq!(
            linux_data_dir_from(
                Some(PathBuf::from("relative")),
                Some(PathBuf::from("/home/person"))
            ),
            Some(PathBuf::from("/home/person/.local/share"))
        );
    }

    #[test]
    fn linux_data_dir_refuses_two_relative_values() {
        assert_eq!(
            linux_data_dir_from(Some(PathBuf::from("relative")), Some(PathBuf::from("home"))),
            None
        );
    }
}
