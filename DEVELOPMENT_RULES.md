# Development Rules

This project follows three rules for every new feature. They keep the
codebase verifiable on a machine with no real microphone, no Tauri UI, and
no internet, and give every hardware-facing feature a cheap, scriptable
sanity check you can run by hand.

## The rules

### 1. Pure logic gets `#[cfg(test)] mod tests`

A function is pure when it depends only on its arguments (no globals, no
time, no IO, no thread-state) and returns the same output for the same
input. Any module that exposes pure helpers must include a
`#[cfg(test)] mod tests` block at the bottom of the file, exercising the
boundary cases, the equality edges, and any clamping/saturation behaviour
relevant to the float math. Tests run via `cargo test`.

If a behaviour is hard to test in isolation, factor it into a pure helper
and test that. Leave the hardware glue (`build_input_stream`, microphone
permission, mutex-wrapped audio buffers) for manual checks. File I/O is not
exempt: when it owns logic worth pinning, test it against a temp directory,
as `settings_store` and the Tauri history writer do.

f32 boundaries are the trap in this codebase. Assert on exact values, not on
accumulations: `vec![0.01_f32; 1000]` sums slightly above `0.01` because of
rounding drift and takes the wrong branch. Use a single-sample slab, as
`transcription::mock::tests::volume_equal_to_threshold_returns_none` does.

### 2. Never unit test CPAL, real microphones, permissions, or physical devices

Hardware-facing code (anything that opens a CPAL stream, requires a real
input device, or depends on OS-level audio permissions) is not a `cargo
test` target: CI can't rely on it, and a unit test can't mock it
meaningfully. Don't try. Split the logic into a pure function so rule 1
covers the decision, then exercise the hardware glue manually (rule 3).

### 3. Every hardware/audio feature ships with a `cargo run -- <mode>`

Every new hardware-facing feature must be exposed as a small CLI mode the
user can run from the terminal. Add an entry to the match in `src/main.rs`,
update the mode docs at the top of that file, and update the table below.
Modes exit on their own (a fixed window + drain) and must clean up CPAL
streams on exit so they can be re-run.

### Capture backend boundary

Keep async calls and callbacks inside the capture backend. The runner
pulls chunks through the existing synchronous capture interface.
`LocalTranscriptionProvider` still blocks, and HTTP providers still use
`reqwest::blocking`.

For the macOS backend in [#143](https://github.com/godie/tardis/issues/143),
prefer [`screencapturekit`](https://docs.rs/crate/screencapturekit/12.0.2)
without its `async` feature. It provides blocking discovery, start and stop
calls and delivers samples on a dispatch queue. Pass samples from the
callback to the synchronous handle without a Rust executor.

## Validation matrix

Run the row for every area the change touches. A change that spans areas runs
every matching row. Green here is the price of asking the user to commit.

| Area touched | Gate |
| --- | --- |
| Rust library or CLI (`src/`) | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `smells check --policy quality-policy.json --base origin/master` |
| Tauri crate (`src-tauri/`) | the `src/` row, plus `cargo test --manifest-path src-tauri/Cargo.toml` and `cargo check --manifest-path src-tauri/Cargo.toml` |
| Frontend (`ui/`, including `ui/tests/`) | the `src-tauri/` row, plus `npm run test:e2e` |
| Shell tooling (`scripts/`) | `sh -n <script>` on every script you edit, plus `sh scripts/install-skills.test.sh` (initial install, repeat run, copy mode, forced replacement, and the two refusals: source directory and a symlink alias to it) |
| CPAL, Docker, or a real model | the rows above, plus the manual `cargo run -- <mode>` named in that module's row below. Unit tests never cover this. |
| Docs only (`*.md`) | none. Check that the links and command names still resolve. |

Record the numbers in the PR body, next to the command that produced them.
Keep them out of docs and source comments, where they drift within a week.
Only when the change touches code or tests: a docs-only PR has nothing to
count.

## Existing coverage

The modules below follow this split. When you add a new module,
mirror one of these rows.

| Module | Pure-logic test surface | Manual CLI command |
| --- | --- | --- |
| `audio::devices::print_device_info` | n/a (pure printing) | `cargo run -- devices` |
| `audio::volume` (avg / threshold / i16 / u16) | `tests` in `src/audio/volume.rs` | `cargo run -- mic`, `mic-5s` |
| `audio::activity` (silence vs speech-like classification) | `tests` in `src/audio/activity.rs` | `cargo run -- mic`, `mock-transcribe`, `mock-translate`, `mock-transcribe-file output/chunks/chunk_001.wav` |
| `audio::permissions` (Screen Recording preflight + the actionable error for a denied grant) | `tests` in `src/audio/permissions.rs` (message wording and the gate's three branches); the TCC read itself has none | `cargo run -- live-local-transcribe --source system\|both` on macOS without the grant: the session must refuse with the permission message and not open a silent stream |
| `audio::chunker` (chunk-size + zero-size guard + drain helpers) | `tests` in `src/audio/chunker.rs` | `cargo run -- chunk-test` |
| `audio::capture` (device resolution, `mono_mix_weights` energy-based downmix, chunk drain, `SystemInput` + `is_system_audio_device_name` loopback matching, `system_audio_supported` platform gate) | `mono_mix_weights`, `parse_device_id` and system-audio name-matching tests in `src/audio/capture.rs`; the CPAL stream itself has none | every capture mode: `chunk-test`, `record-5s`, `save-chunks-test`, `mock-transcribe`, `mock-translate`, `live-local-transcribe`; `cargo run -- devices --source system`, `cargo run -- live-local-transcribe --source system` (macOS with BlackHole) |
| `audio::chunk_recorder` (chunk filename + f32->i16 helpers + output-dir creation and WAV-write errors, temp-dir tested; WAVs created owner-only) | `tests` in `src/audio/chunk_recorder.rs` | `cargo run -- save-chunks-test` |
| `audio::recorder::record_default_mic_to_wav_for_seconds` | n/a (hound + filesystem glue) | `cargo run -- record-5s` |
| `audio::mic` (`start_default_mic_capture`: CPAL stream builder + volume logging) | n/a (CPAL + hardware) | `cargo run -- mic`, `mic-5s` |
| `audio::player` (`Player` trait + `CountingPlayer` (counts chunks) + `CpalPlayer`'s pure adapters: `drain_output`, `adapt_chunk_to_device`, `output_device_matches`) | `tests` in `src/audio/player.rs` | `cargo run -- mock-voice-flow`, `cargo run -- live-local-transcribe`; the CPAL stream itself: `cargo run -- say-text "hola"` |
| `audio::gate` (`HalfDuplexGate`: speaking blocks draining, reverb tail, tail advance) | `tests` in `src/audio/gate.rs` | `cargo run -- live-local-transcribe` (speak, then confirm the next utterance is not clipped) |
| `audio::endpoint` (`EndpointState` + `advance` / `finish`: onset, hangover close, min-speech discard, burst cap, frames↔ms) | `tests` in `src/audio/endpoint.rs` | `cargo run -- utterance-test`, then `cargo run -- live-local-transcribe` (speak a sentence with a pause inside it; expect one transcript line) |
| `config` constants | n/a (value-only constants) | consumed by `mic-5s`, `record-5s`, `chunk-test`, `mock-transcribe`, `save-chunks-test`, `mock-transcribe-file`, `mock-translate` |
| `http_body` (`read_capped_body` bounded response read: below, at, and over the limit, plus an endless stream) | `tests` in `src/http_body.rs` | consumed by the `local-whisper` transcription and `piper` synthesis HTTP calls |
| `private_fs` (owner-only directory / file creation, repair of looser modes left by older builds) | `tests` in `src/private_fs.rs` (temp-dir modes) | consumed by the Tauri history writer, `write_chunk_wav`, the live runner's output directory, and the shell's app-data directory |
| `transcription` (`ProviderKind` parse + `build_provider` dispatch) | `tests` in `src/transcription/mod.rs` | consumed by `local-transcribe-file`, `live-local-transcribe` |
| `transcription::mock_local` (`MockLocalProvider`) | `tests` in `src/transcription/mock_local.rs` | `cargo run -- live-local-transcribe` (default provider) |
| `transcription::local_whisper` (`LocalWhisperClient`, HTTP client for the faster-whisper server + `transcription_timeout_for_utterance` derived from the uploaded WAV's audio length) | `tests` in `src/transcription/local_whisper.rs`, including stalled loopback servers for the response head and body (no external network); `tests/stop_during_transcription.rs` (Stop during an in-flight request); `tests/notes_file_stop.rs` (Ctrl-C during a notes `--file` transcription) | `cargo run -- local-transcribe-file <path>`, `cargo run -- live-local-transcribe --provider local-whisper` |
| `transcription::mock` (`MockTranscriber`) | `tests` in `src/transcription/mock.rs` | `cargo run -- mock-transcribe`, `mock-transcribe-file output/chunks/chunk_001.wav`, `mock-translate` |
| `transcription::file_pipeline` (i16->f32 conversion + WAV-driven mock run) | `tests` in `src/transcription/file_pipeline.rs` | `cargo run -- mock-transcribe-file output/chunks/chunk_001.wav` |
| `transcription::pipeline::run_mock_transcription_test` | n/a (CPAL driver) | `cargo run -- mock-transcribe` |
| `transcription::live_local` (live utterance filename + should_transcribe + status message helpers + `process_mode_for`, which is `None` for notes + notes-file transcription with `mock-local` + transcript source/speaker: Mic → You, System → Remote, never Both + per-side endpointing for `--source both` + one notes file per notes session + `playback_can_occur` / `synthesize_output`, which keep respond replies off the speakers) | `tests` in `src/transcription/live_local.rs` | `cargo run -- live-local-transcribe [--provider <name>] [--source mic|system|both] [--mode notes] [--file <wav>] [--remote-file <wav>]` |
| `transcription::live_local::run_live_local_transcription_with_config_and_events` (canonical live runner: endpointing decides when a WAV is written and sent, an open utterance is flushed when the capture timer expires, and Stop discards pending audio except in notes mode, which flushes and keeps the WAVs in a fresh session directory; the caller supplies the output directory; the CLI and the Tauri shell both call it; notes mode skips the processor and the synthesizer; respond mode builds them but does not open a player) | `live_capture_stops_at_its_limit_when_the_source_never_drains` in `src/transcription/live_local.rs` (the window is checked while chunks are still buffered); the notes skip, the speaker attribution, and the respond silence are unit-tested; the CPAL stream itself has none | `cargo run -- live-local-transcribe [--provider <name>] [--synthesizer <name>] [--device <substring>] [--mode notes]`, then stop mid-sentence and confirm the last turn is transcribed. Without a microphone: `cargo run -- live-local-transcribe --mode notes --provider mock-local --file <wav>` |
| `transcription::transcriber` trait / result types | n/a (abstraction surface, no behavior) | exercised indirectly by `mock-transcribe`, `mock-transcribe-file`, `mock-translate` |
| `synthesis` (`Synthesizer` trait + `Speech` / `AudioChunk` + `chunk_duration_ms`) | `tests` in `src/synthesis/mod.rs` | consumed by `mock-voice-flow`, `live-local-transcribe` |
| `synthesis::mock` (`MockSynthesizer`: deterministic square wave, skip-on-empty) | `tests` in `src/synthesis/mock.rs` | `cargo run -- mock-voice-flow`, `cargo run -- live-local-transcribe` |
| `synthesis::local_http` (`LocalHttpSynthesizer` + `build_synthesizer` dispatch + pure WAV parsing `parse_wav_body` + `resample_linear`) | `tests` in `src/synthesis/local_http.rs` and `src/synthesis/mod.rs`; the HTTP call itself has none | `cargo run -- say-text "hola"`, `cargo run -- live-local-transcribe --synthesizer piper` |
| `docker/piper` (Piper TTS server: voice download + `http_server --model`) | n/a (Docker glue) | see [docker/piper/README.md](docker/piper/README.md): container health + `cargo run -- say-text` |
| `processor::mock` (`MockProcessor`) | `tests` in `src/processor/mock.rs` | `cargo run -- mock-translate`, `cargo run -- mock-voice-flow` |
| `processor::pipeline::run_mock_translate_test` | n/a (CPAL driver) | `cargo run -- mock-translate` |
| `processor` (`ProcessorKind` parse + `build_processor` dispatch) | `tests` in `src/processor/mod.rs` | consumed by `mock-translate`, `mock-voice-flow`, `live-local-transcribe`, `app-mock-flow` |
| `processor::processor` trait / result types (`Output`, `OutputKind`, `ProcessMode`, `RespondPolicy`, `BlockReason`) | `tests` in `src/processor/processor.rs` | exercised indirectly by `mock-translate`, `mock-voice-flow`, `live-local-transcribe --mode respond` |
| `processor::decision` (respond-mode layer a: `is_question`, `is_commitment_request`, `decide_should_respond`) | table `tests` in `src/processor/decision.rs` (the plan's decision table: name + question = Answer, commitment = Suggest, the rest = Ignore) | `cargo run -- live-local-transcribe --mode respond --dry-run` |
| `processor::date_words` (shared date and weekday phrases for layer a and layer b) | `tests` in `src/processor/date_words.rs` | exercised by `decide_should_respond` and `validate_reply` |
| `processor::guard` (respond-mode layer b: `validate_reply` + `gate_respond_reply`, which fails closed until a reply can be approved) | table `tests` in `src/processor/guard.rs` (date / acceptance / amount / empty blocks; a clean answer still `approval-required`; the guard's reason wins) | exercised by the processor on every respond reply |
| `processor::prompt` (translate + respond system prompts + `<transcript>` wrapper + untrusted-data notice) | `tests` in `src/processor/prompt.rs` | exercised by `llm-translate-text`, `live-local-transcribe --processor llm` |
| `processor::llm` (`LlmProcessor` client + `Secret` redaction + request body / completion parsing / status mapping) | `tests` in `src/processor/llm.rs` (no network: construction, helpers, redaction; `process` is manual) | `cargo run -- llm-translate-text "the meeting moved to Thursday"`, `cargo run -- live-local-transcribe --processor llm` |
| `app::config` (`AppRuntimeConfig` serde derives + `AppMode` including `Notes` + `AudioSource` parse / legacy default / system-vs-player rule + `validate_runtime_config` + `normalize_runtime_config` + `supported_transcription_providers` / `is_supported_transcription_provider` + `supported_processor_providers` / `is_supported_processor_provider` + `supported_synthesizer_providers` / `is_supported_synthesizer_provider` + respond-policy v1 bounds + chunk-duration / threshold / endpointing bounds) | `tests` in `src/app/config.rs` | consumed by `app-mock-flow`, `live-local-transcribe`, Tauri `start_live_transcription` and `get_default_runtime_config` |
| `app::history` (JSONL record formatting + `is_recordable`, empty text skipped) | `tests` in `src/app/history.rs` | consumed by the Tauri `append_history` writer; the panels are covered by `ui/tests/session.spec.js` |
| `app::notes` (`format_note_line` with `TranscriptSpeaker`, `NotesWriter::create_session` one `notes-YYYYMMDD-HHMMSS.md` per session in UTC with `-2` on collision, `open` / `append_utterance`: elapsed `HH:MM:SS`, You/Remote, newline folding, per-utterance flush while the writer is still open, blank skip, torn-tail repair, open errors, owner-only file, existing parent directory left unchanged) | `tests` in `src/app/notes.rs` (temp dir; two sessions, two files; the old speaker type is absent) | `cargo run -- live-local-transcribe --mode notes --provider mock-local --file <wav>` |
| `app::settings_store` (`settings_file_path` + atomic `save_to_path` + `load_from_path` rejects a missing file + load-returns-default-on-missing + `SettingsStoreError` + spec-aligned pure `serialize_runtime_config` / `deserialize_runtime_config` / `default_settings_file_name`) | `tests` in `src/app/settings_store.rs` (round trip in tempdir, corrupt JSON, out-of-bounds on disk, parent-dir create, no temp leftover, default-JSON-contains-provider, valid-JSON round trip, whitespace normalize, invalid-JSON error, unsupported-provider error, empty-source-language error, default file name lock-in, settings_file_path composes with default file name, `load_from_path` rejects a missing file; §2.4 mode seven: legacy without / with null mode, respond round trip, notes round trip, unknown kind rejected, respond without hosts rejected, `allow_commitments` rejected, padded host names normalized) | consumed by Tauri `load_runtime_settings` / `save_runtime_settings`, CLI `settings-default` / `settings-validate` |
| CLI `settings-default` (pretty-print default `AppRuntimeConfig` as JSON) | n/a (pure print) | `cargo run -- settings-default` |
| CLI `settings-validate <path>` (load + validate a settings JSON file; a missing path is an error) | `tests/settings_validate.rs` (`settings_validate_rejects_a_missing_file`) | `cargo run -- settings-validate <path>` |
| `transcription::live_local::run_live_local_transcription_with_config_and_events` (canonical live runner) | `live_capture_stops_at_its_limit_when_the_source_never_drains` in `src/transcription/live_local.rs`; the CPAL stream itself has none | `cargo run -- live-local-transcribe [--provider <name>] [--mode notes]` |
| CLI `devices [--output] [--source mic\|system]` (host + I/O device listing; `--output` for the player preflight; `--source system` for the loopback preflight) | n/a (pure print) | `cargo run -- devices`, `cargo run -- devices --output`, `cargo run -- devices --source system` |
| CLI `say-text "<text>"` (one TTS request + one playback, no mic) | n/a (HTTP + CPAL glue) | `cargo run -- say-text "hola desde tardis"` |
| `src-tauri::start_live_transcription` (`Option<AppRuntimeConfig>` arg + session lifecycle + `worker_exit_events`, the `error`+`stopped` pair a failed run pins so Start unlocks) | `worker_exit_events` tests in `src-tauri/src/lib.rs`; the Tauri runtime and threads have none | `cargo run --manifest-path src-tauri/Cargo.toml` |
| `src-tauri::LiveSessionState` (phase slot: `StartAccepted` / `StopAccepted` / `Status` / `WorkerExited` transitions, the `current_phase_label` reader, stop-signal handoff, poisoned-mutex recovery) | `tests` in `src-tauri/src/lib.rs` | `cargo run --manifest-path src-tauri/Cargo.toml` (start, double-start, stop mid-session) |
| `src-tauri::get_default_runtime_config` / `get_supported_transcription_providers` (UI populators) | n/a (pure, exercised via the running shell) | `cargo run --manifest-path src-tauri/Cargo.toml` |
| `src-tauri::load_runtime_settings` / `save_runtime_settings` (resolve OS config dir → call `app::settings_store`) | n/a (Tauri runtime + FS) | `cargo run --manifest-path src-tauri/Cargo.toml` |
| `src-tauri::session_paths` / `append_record_to` / `restrict_legacy_history` (desktop live-WAV and history paths under the per-user app-data dir, partial-tail repair, owner-only directory and file, legacy file tightened in place) | `session_paths_*`, `append_record_to_*`, `legacy_history_*` and the Unix mode tests in `src-tauri/src/lib.rs` | `cargo run --manifest-path src-tauri/Cargo.toml` (start a session; WAVs and history land under the app-data dir at `0700`/`0600`) |
| `app::events` (AppEvent / AppStatus / payload structs incl. `AppSpeechEvent` / `TranscriptSpeaker` / `status_label` / `is_terminal_status`) | `tests` in `src/app/events.rs` | consumed by `app-mock-flow`, `mock-voice-flow` |
| `app::state` (AppState mutators + Default) | `tests` in `src/app/state.rs` | consumed by `app-mock-flow` |
| `app::service` (AppService, injected `Processor`, no CPAL/Docker/HTTP/fs) | `tests` in `src/app/service.rs` | `cargo run -- app-mock-flow` |
| `app::session` (`TranscriptSession` + `create_session` + `apply_app_event_to_session` / `merge_*`: newest-final-wins, monotonic finality, blocked outputs excluded) | `tests` in `src/app/session.rs` | consumed by `session-export-demo`; the Tauri export buttons are future work |
| `app::session_export` (`session_to_json` + `session_to_plain_text` + `default_session_filename`) | `tests` in `src/app/session_export.rs` | consumed by `session-export-demo` |
| `session_store` (`session_export_dir` + `export_session`, staged writes, owner-only modes, linked destinations and repeat exports) | `tests` in `src/session_store.rs` | `cargo run -- session-export-demo` |
| CLI `session-export-demo` (mock `AppService` flow + event folding + per-user data-dir resolution + JSON round-trip check) | n/a (mock flow + writer glue; helpers tested above) | `cargo run -- session-export-demo` |
| `app::session_phase` (`SessionPhase` + `SessionInput` transition table + `as_label` / `session_running`) | `tests` in `src/app/session_phase.rs` | n/a (pure; not wired yet) |
| `app::events` (format_app_event_for_console + app_event_kind) | `tests` in `src/app/events.rs` | consumed by `live-local-transcribe` |
| `app::live_events` (build_transcript_event, which takes the capture source and derives the speaker, + build_translation_event + build_speech_event + build_error_event) | `tests` in `src/app/live_events.rs` | consumed by `live-local-transcribe`, `mock-voice-flow` |
| `app::ui_events` (UiAppEvent + app_event_to_ui_event, incl. `speech` / `duration_ms` / status-only `phase` / optional transcript `source` and `speaker`) | `tests` in `src/app/ui_events.rs` | consumed by Tauri `start_live_transcription` |
| `src-tauri` (`start_live_transcription`, `stop_live_transcription`, `get_session_phase`, `get_supported_transcription_providers`) | n/a (Tauri runtime + threads) | `cargo run --manifest-path src-tauri/Cargo.toml` |

## How to add a new feature

1. Identify the decision logic. If it's pure (depends only on arguments),
   implement it as a `pub fn` in a small module and add a `#[cfg(test)] mod
   tests` covering the boundary cases. Examples: `mock_transcribe_chunk`,
   `drain_chunk`, `normalize_sample_i16`.
2. Identify the IO/hardware surface (CPAL stream, file write, thread
   spawn). Build it around the pure helper from step 1.
3. Wire it into `src/main.rs` as a new `cargo run -- <mode>` arm, update
   the mode docs at the top of the file, and add a matching row to the
   table above with the mode name(s) and the test location.
4. Run the [validation matrix](#validation-matrix) for the areas you
   touched, then `cargo run -- <mode>` by hand to confirm the hardware glue
   still works end-to-end.

## When to refactor

The capture-loop body (open host, pick device, build F32/I16/U16 stream,
tick-drain-drop) lives in `audio/capture.rs`: `DefaultInput` resolves the
device and `MicInput` builds the stream and drains complete chunks. The
drivers (`audio/chunker.rs`, `audio/chunk_recorder.rs`, `audio/recorder.rs`,
`transcription/pipeline.rs`, `processor/pipeline.rs`) keep only their own
loop shape, banner text, and per-chunk work. Change the shared helper when
the loop needs to change; do not copy it back into a driver.
