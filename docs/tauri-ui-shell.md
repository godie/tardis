# TARDIS v1 Tauri UI Shell

This document covers the Tauri desktop shell. The shell runs live
microphone transcription, a runtime settings panel (with the translate /
respond mode select and the respond host names input, both locked while
a session runs), and a file-based local transcription flow that reuses
the existing `transcription::local_whisper::LocalWhisperClient` against
`docker/faster-whisper/`. It also keeps a set of zero-side-effect mock
commands for UI development.

## The session state machine, in one place

The lifecycle every surface agrees on lives in
[`src/app/session_phase.rs`](../src/app/session_phase.rs): `idle →
starting → listening → stopping → (stopped) → idle`, plus `error →
idle`. The backend stays the source of truth — `AppStatus` events carry
only `listening` / `stopped` / `idle` / `error`, with the same labels
they always had — and the UI keeps one `sessionPhase` variable whose
**guards** enforce the same rules the Rust table tests: a Start invoke
holds an in-flight guard until it settles (order-aware, so backend
events landing before the response cannot open or close the lifecycle
for it), a Stop owns `stopping` until the `stopped` event or its own
rejection lands, and a delayed `listening` cannot pull a Stop back to
listening. The ordering is covered by conformance specs in
`ui/tests/session.spec.js` that run these rules through the real
listener and invoke paths, not through a mirrored table. Nothing else
in the app is allowed to hold a second copy of this machine.

Every other implicit state machine in the repo is already pure and
table-tested where it matters, so new work should read them instead of
re-derivating: `audio::endpoint` (open / accruing / hangover / flush or
discard, from counters), `audio::gate` (speaking + reverb tail), the
respond-mode decision (`processor::decision`, Answer / Suggest /
Ignore), and the backlog-trigger labels
(`ready-for-agent → agent-wip → agent-stuck`,
[docs/agent-backlog-trigger.md](agent-backlog-trigger.md)).


It does **not** call a real translation provider yet, and it does
**not** alter the existing CLI audio or transcription pipeline.

## What was added

- `src-tauri/`: isolated Tauri Rust crate for the desktop shell.
- `ui/`: static HTML/CSS/JS frontend loaded by the Tauri window.
- Mock-only controls (preserved for dev convenience):
  - `get_app_status() -> String`
  - `start_mock_listening() -> String`
  - `stop_mock_listening() -> String`
  - `get_mock_transcript() -> String`
  - `get_mock_translation() -> String`
- Live transcription commands:
  - `start_live_transcription(config: Option<AppRuntimeConfig>) -> Result<String, String>`
    Spawns a background thread that captures audio, transcribes
    chunks, and emits `app-event` Tauri events (kind: `status`,
    `transcript`, `translation`, `error`) to the frontend.
  - `stop_live_transcription() -> Result<String, String>`
    Signals the active session to stop and discards pending audio. If a
    live `local-whisper` request is in flight, the session terminates and
    reaps the subprocess making it, closing the client connection without
    waiting for the transcription deadline. The server may still finish
    inference. The session slot stays reserved through capture cleanup;
    the backend emits `status: stopped` and the thread exits. This does not
    cancel file transcription, processing, synthesis, or playback.
  - `get_supported_transcription_providers() -> Vec<String>`
    Returns `["mock-local", "local-whisper"]`.
- File-based local transcription:
  - `transcribe_wav_file_local(file_path: String) -> Result<String, String>`
    Delegates to `tardis::transcription::build_provider("local-whisper")`
    so the same client served by `cargo run -- local-transcribe-file`
    is reachable from the UI without duplicating the HTTP layer. The
    command is async and runs the blocking client on Tauri's blocking
    pool, so a long transcription does not freeze the window.
- UI event payloads (serializable):
  - `tardis::app::ui_events::UiAppEvent`: flat struct emitted as
    `app-event` to the frontend.
  - `tardis::app::ui_events::app_event_to_ui_event`: pure converter
    from backend `AppEvent` to `UiAppEvent`.
- Pure helpers (unit-testable):
  - `validate_wav_path_input(path: &str) -> Result<String, String>`
    Rejects empty/whitespace inputs; returns the trimmed path on
    success.
  - `normalize_local_transcription_error(error: &str) -> String`
    Maps provider error strings to user-facing prefixes while
    preserving the original detail.

## How to run the UI

### Option 1: run the Tauri binary directly

From the repo root:

```bash
cargo run --manifest-path src-tauri/Cargo.toml
```

This opens the `TARDIS v1` window and loads the static frontend from
`ui/`.

### Option 2: use the standard Tauri CLI workflow

If you want the standard Tauri dev command, install the CLI first:

```bash
cargo install tauri-cli --locked --version "^2"
```

Then run:

```bash
cd src-tauri
cargo tauri dev
```

This follows Tauri's standard `frontendDist` development flow.

## Manual flow: live transcription from the UI

1. **Open the Tauri UI** (Option 1 or 2 above).

2. **Select a provider** in the "Transcription provider" dropdown.
   - `mock-local` works without Docker (default, deterministic).
   - `local-whisper` requires the Docker container running.

3. **Click Start Listening**. The status pill changes to
   `Listening`. Speak into the default microphone.

4. **Watch the transcript panel**: each speech-like chunk is
   transcribed via the selected provider and the result appears
   as a Tauri event. The translation panel updates with mock
   translations.

5. **Click Stop**. The status pill changes to `Stopped` and the
   session ends cleanly.

Expected behavior with `mock-local`:
- Transcript: `mock transcript for live_chunk_NNN.wav`
- Translation: `[mock es] mock translation: "..."`

Expected behavior with `local-whisper`:
- Transcript: real faster-whisper output for each chunk.
- If Docker is not running, an error event is emitted.
- With a slow or cold server, click Stop after speaking and before the
  transcript arrives. The session should stop without a transcript or error
  for that utterance. Start Listening should work again without waiting for
  that request's original deadline.

## Manual flow: transcribe a WAV from the UI

This flow reuses the existing
`cargo run -- save-chunks-test` + `cargo run -- local-transcribe-file`
stack; the UI is a thin caller of the same Rust provider.

1. **Start the Docker service** (loopback only):

   ```bash
   docker compose -f docker/faster-whisper/docker-compose.yml up
   ```

2. **Generate WAV chunks** from the default microphone:

   ```bash
   cargo run -- save-chunks-test
   ```

3. **Open the Tauri UI** (Option 1 or 2 above).

4. **Transcribe a chunk from the UI**:
   - Path input pre-filled with `output/chunks/chunk_001.wav`.
   - Click `Transcribe File`.

5. **Same path via the CLI** for verification:

   ```bash
   cargo run -- local-transcribe-file output/chunks/chunk_001.wav
   ```

## What is live (connected)

- `Start Listening` spawns a background thread that captures audio
  from the default microphone in the requested window, classifies each
  window with the requested threshold, groups windows into utterances
  with the endpointing settings, and transcribes each finished utterance
  through the selected provider.
- Settings panel: provider / source language / target language /
  chunk duration / volume threshold / pause before closing / minimum
  speech / maximum utterance are populated from
  `tardis::app::config::AppRuntimeConfig::default()` on first load
  **or** from the previously-saved
  `<OS config dir>/tardis/runtime.json` (via
  `load_runtime_settings`), and the provider dropdown is rebuilt
  from the backend's `get_supported_transcription_providers` list
  so a future provider shows up without touching the HTML. Backend
  re-validates any field the user changes, and the UI calls
  `save_runtime_settings` on every committed change so a Tauri
  restart returns the user's last selection.
- `Stop` signals the background thread to stop; the session exits
  cleanly. Settings re-enable when the worker emits `Stopped`.
- Backend `AppEvent`s are converted to serializable `UiAppEvent`
  payloads and emitted as Tauri `app-event` events to the frontend.

## Runtime settings: what each field does

The settings panel sends a full `AppRuntimeConfig` to the Tauri
command `start_live_transcription { config: {...} }`. The same JSON
shape is validated by `tardis::app::config::validate_runtime_config`
and consumed by `tardis::transcription::live_local::run_live_local_transcription_with_config_and_events`.

| Field | Default | Bounds | Behaviour |
| --- | --- | --- | --- |
| `transcription_provider` | `"mock-local"` | one of [`tardis::app::config::supported_transcription_providers`] | selects the file-based transcription backend |
| `source_language` | `"en"` | non-empty | BCP-47-ish source code piped to the translator |
| `target_language` | `"es"` | non-empty | BCP-47-ish target code piped to the translator |
| `chunk_duration_ms` | `1000` | `[250, 5000]` | capture window the live runner drains; also the endpointing frame |
| `volume_threshold` | `0.01` | `[0.0, 1.0]` | silence/speech threshold (same scale as `audio::volume::calculate_average_volume`) |
| `hangover_ms` | `400` | `[0, 5000]` | pause tolerated inside one utterance before it closes |
| `min_speech_ms` | `200` | `[0, 5000]` | shorter bursts are discarded: no transcript, no provider call |
| `max_utterance_ms` | `15000` | `(0, 60000]`, at least `min_speech_ms` | burst cap: a speaker who never pauses is flushed at this length |

### Manual test: `mock-local` provider (default, no Docker)

1. Open the Tauri UI (`cargo run --manifest-path src-tauri/Cargo.toml`).
2. Leave `transcription_provider` at `mock-local`.
3. Check `source_language` = `en` and `target_language` = `es`.
4. Click **Start Listening**. The status pill flips to `Listening`.
5. Speak into the default microphone. The transcript panel shows
   `mock transcript for live_utterance_NNN.wav` once per utterance
   (one line per finished turn, not per capture window); the
   translation panel shows the deterministic mock translation.
6. Click **Stop**. The status pill flips to `Stopped`, and the next
   Start works without re-launching the shell.

### Manual test: Docker `local-whisper` provider

1. Start Docker:
   ```bash
   docker compose -f docker/faster-whisper/docker-compose.yml up
   ```
2. Re-open the Tauri UI and pick `transcription_provider` =
   `local-whisper`.
3. Click **Start Listening** and speak. Real transcripts replace
   the mock ones in the record panel, and translations use the
   selected target language.
4. If Docker is not running, the backend emits an error event
   via `app-event` with the user-facing message produced by
   `normalize_local_transcription_error`.

### Manual test: changing the target language

1. Pick `transcription_provider` = `mock-local`,
   `source_language` = `en`, `target_language` = `fr`.
2. Click **Start Listening**, speak. Each translation event uses
   `[mock fr]` (instead of `[mock es]`), which proves the language
   pair from the settings panel reaches the translator.

### Manual test: changing the volume threshold

1. Set `volume_threshold` = `0.5` (only loud chunks become
   "speech-like" and reach the provider).
2. Speak very softly. Most chunks are filtered out as silence,
   so the transcript / translation panels stay quiet.
3. Drop to `0.0` to force "always speech" for the same window,
   so every captured chunk reaches the provider.

### Manual test: invalid config (server-side rejection)

The backend re-validates any field the UI submits. To surface
that path, edit the HTML `min` / `max` attributes down to 0
in the inspector and click **Start Listening**. The start
button handler catches the returned error, sets the status
pill to `Error`, and shows the validator's first violation
message in the live-error panel ("`chunk_duration_ms must be
greater than 0`"; values between 1 and 249 report "is below
the minimum of 250 ms").

Settings are **persisted across sessions** to
`<OS config dir>/tardis/runtime.json` (Linux:
`~/.config/tardis/runtime.json`, macOS:
`~/Library/Application Support/tardis/runtime.json`, Windows:
`%APPDATA%\tardis\runtime.json`). The first save creates the
parent `tardis/` subdirectory automatically; subsequent saves
overwrite atomically (write-then-rename with `<file>.tmp`),
so a crash mid-write either leaves the previous file untouched or
replaces it cleanly. A corrupt or out-of-bounds file is surfaced
on the next launch; the UI falls back to the canonical defaults
from `get_default_runtime_config` so first-run UX matches the
getting-started docs exactly.

## What is mocked (preserved for dev reference)

- The original `start_mock_listening` / `get_mock_transcript` /
  `get_mock_translation` commands still exist for smoke-testing the
  UI without a microphone.
- Transcript panel (mock flow): `mock transcript: speech detected`
- Translation panel (mock flow): `[mock es] mock transcript: speech detected`

## File-based transcription (connected)

- `Transcribe File` button: validates the path, calls
  `transcribe_wav_file_local`, surfaces the transcript or a
  user-facing error.
- No async runtime: the command runs synchronously on Tauri's IPC
  thread and returns `Result<String, String>`.

## What is not connected yet

- No system audio capture from the UI.
- Translation is still mock-only (the backend uses `MockTranslator`).
- No real cloud or remote transcription providers.
- No streaming/partial transcripts: each chunk is transcribed as a
  whole via a temporary WAV file.

## Next integration points

1. Add a real translation provider behind the `Translator` trait.
2. Add system audio capture support.
3. Add explicit permission and recording-state UX.
