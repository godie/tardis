# TARDIS v1
> Transcription And Real-time Dual-input Interpretation System

TARDIS is a Rust-first foundation for a future desktop app that listens to audio, transcribes it, and translates it locally. Today the repository ships a working CLI audio pipeline, a file-based local transcription provider backed by `faster-whisper`, mock translation flows, and a Tauri shell that drives the same backend from a desktop UI.

## Current State

- CLI modes exist for device inspection, microphone capture, WAV recording, chunking, chunk saving, mock transcription, mock translation, and file-based local transcription.
- Live audio capture is implemented with `cpal 0.18`.
- The process stage runs two modes on the same `Processor`: `translate` (mock + real LLM providers) and `respond`, which answers as the host under two-layer commitment safety (classifier + reply guard, `--dry-run` CLI path, mode select in the shell). Respond replies fail closed: they stay on screen until a host-approval step exists, so v1 never speaks one. `notes` (`--mode notes`) transcribes and stops, so it never builds a processor or a synthesizer. `--file <wav>` runs that path on one WAV without a microphone.
- A real local transcription provider exists for WAV files sent to a self-hosted `faster-whisper` HTTP server.
- A second local provider, `mock-local`, exists for deterministic offline development.
- Translation runs on the `mock` processor (deterministic) and on `llm` (OpenAI-compatible endpoint); the shell offers both in the Processor dropdown.
- The Tauri shell supports live microphone transcription via `start_live_transcription` / `stop_live_transcription`. Backend `AppEvent`s are converted to serializable `UiAppEvent` payloads and emitted as Tauri events to the frontend. The UI offers two providers: `mock-local` without Docker and `local-whisper` with it.
- The app-facing orchestration layer (`src/app/`) is in place: `AppService` + `AppState` + `AppRuntimeConfig` + a typed `AppEvent` stream. The CLI and the Tauri shell both reuse its config, event, and UI-payload types; `cargo run -- app-mock-flow` exercises the mock service without microphone or Docker.
- The runtime settings selected in the UI (provider, language pair, capture window, volume threshold, utterance boundaries) **persist across sessions** in `<OS config dir>/tardis/runtime.json` via the `src/app/settings_store` pure helpers (atomic write-then-rename, load-returns-default-on-missing, normalize-and-validate round trip). See [Persistence](#persistence) below.
- `cargo test` covers the pure helper logic, provider dispatch, the `src/app/` layer, and the `settings_store` persistence layer. The Tauri command tests live in the separate `src-tauri` crate: `cargo test --manifest-path src-tauri/Cargo.toml`.

## Stack

- Rust 2024
- `cpal` 0.18 for audio device access and microphone capture
- `hound` for WAV read/write
- `reqwest` + `serde` + `serde_json` for local HTTP transcription provider calls and runtime-settings persistence
- Tauri 2 for the desktop shell (uses `tauri::Manager::path()` for the canonical OS config dir)

## Quick Start

Prerequisites: Node 24 (pinned in `.nvmrc`; run `nvm install`) and a stable Rust toolchain ≥ 1.85 (required for the `edition = "2024"` workspace).

### Backend

```bash
cargo check
cargo test
cargo run
```

`cargo run` defaults to `devices`.

On Linux, the live-mic modes (`mic`, `mic-5s`, `record-5s`, `chunk-test`, `save-chunks-test`, `mock-transcribe`, `mock-translate`, `live-local-transcribe`) also need `libasound2-dev` at build time via the `cpal` ALSA backend. The [`apt-get` block under Tauri UI Shell Setup](#tauri-ui-shell-setup) installs it alongside the Tauri GUI deps.

### End-to-end UI tests (Playwright)

This block mirrors the [`ui-tests` job in `.github/workflows/ci.yml`](.github/workflows/ci.yml) step-by-step. The CI job has four steps after `actions/checkout@v4`: `actions/setup-node@v4` (with `node-version: '24'` plus `cache: 'npm'`), `actions/cache@v4` of `~/.cache/ms-playwright`, `install playwright + chromium` (runs `npm ci && npx playwright install --with-deps chromium`), and `run playwright tests`. Locally the browser cache is implicit (Playwright writes to `~/.cache/ms-playwright` by default) and the npm cache is implicit (npm caches in the user-level cache).

Run once per fresh checkout.

1. **Node version**: switch to the pinned Node. Equivalent to the `setup-node` step (`node-version: '24'`, `cache: 'npm'`):

   ```bash
   nvm use 24
   ```

2. **JS dependencies**: clean install from the lockfile. Equivalent to the `npm ci` half of the `install playwright + chromium` step:

   ```bash
   npm ci
   ```

3. **Playwright browser + Linux system deps**: equivalent to the `npx playwright install --with-deps chromium` half of the same step. On Linux the `--with-deps` half requires `sudo` (the `apt-get` libs are shared with the Tauri shell's GUI deps listed in [Tauri UI Shell Setup](#tauri-ui-shell-setup)):

   ```bash
   npx playwright install --with-deps chromium
   ```

4. **Run the e2e suite**: equivalent to the `run playwright tests` step:

   ```bash
   npm run test:e2e
   ```

The suite lives in [`ui/tests/`](ui/tests) and is configured by [`playwright.config.js`](playwright.config.js), which serves `ui/` over plain HTTP with `ui/tests/serve.mjs` (no dependencies, nothing written to disk). `session.spec.js` starts and stops a session and asserts the lifecycle the shell owns: the full `AppRuntimeConfig` is sent on Start (endpointing fields included), the settings panel locks for the duration, Stop only releases it once the backend reports `stopped`, the `transcript` / `output` / `speech` payloads land in their panels, a double Start does not spawn two sessions, and an impossible endpointing pair is rejected before reaching the backend.

> **Scope**: the tests inject a fake `window.__TAURI__` bridge before the page scripts run, so they exercise the real `ui/` HTML/CSS/JS, not the Rust commands. The window itself is not automated because `tauri-driver` does not support macOS; the Rust side is covered by `cargo test --manifest-path src-tauri/Cargo.toml` and the manual flow in [`docs/tauri-ui-shell.md`](docs/tauri-ui-shell.md).

### Run the desktop UI (Tauri)

The Tauri shell bundles the same backend you just built into a desktop window with a settings panel, a live transcript / translation feed, and a local-WAV transcription card. Default workflow (works without extra tools):

```bash
cargo run --manifest-path src-tauri/Cargo.toml
```

On Debian / Ubuntu, install the system deps from [Tauri UI Shell Setup](#tauri-ui-shell-setup) before the first run. macOS / Windows / non-Debian Linux do not need that block.

Alternative (Tauri's standard `frontendDist` workflow, livelier devtools + automatic webview reload on `ui/` changes):

```bash
cargo install tauri-cli --locked --version "^2"
cd src-tauri && cargo tauri dev
```

Both commands open the **TARDIS v1** window. Pick a provider, click **Start Listening**, and speak. [docs/tauri-ui-shell.md](docs/tauri-ui-shell.md) has the manual checklist.

## CLI Modes

| Command | Purpose | Auto-exit |
| --- | --- | --- |
| `cargo run -- devices` | Print host, input devices, output devices, and defaults. Add `--output` to print only the output devices, the preflight for picking a `--device` substring; add `--source system` to print the system-audio loopback inputs (macOS) and the one `--source system` will capture. | Yes |
| `cargo run -- devices --source system` | Print the loopback input devices a system-audio session can use (BlackHole on macOS, per [docs/system-audio.md](docs/system-audio.md)). Fails with a readable not-supported error on Linux and Windows, where this release ships no backend. | Yes |
| `cargo run -- mic` | Capture from the default microphone continuously. | No |
| `cargo run -- mic-5s` | Capture from the default microphone for 5 seconds. | Yes |
| `cargo run -- record-5s` | Record 5 seconds to `output/mic_test.wav`. | Yes |
| `cargo run -- chunk-test` | Capture 10 seconds and print 1-second chunk metadata. | Yes |
| `cargo run -- save-chunks-test` | Capture 10 seconds and save each 1-second chunk under `output/chunks/`. | Yes |
| `cargo run -- mock-transcribe` | Capture, classify chunks, and print mock transcript results. | Yes |
| `cargo run -- mock-transcribe-file output/chunks/chunk_001.wav` | Run the mock transcriber over a saved WAV chunk. | Yes |
| `cargo run -- mock-translate` | Capture, mock-transcribe, then mock-translate each chunk. | Yes |
| `cargo run -- local-transcribe-file [--provider <name>] <path>` | Send a WAV file to a local transcription provider and print plaintext output. | Yes |
| `cargo run -- live-local-transcribe [--provider <name>] [--processor <name>] [--synthesizer <name>] [--source mic\|system\|both] [--input-device <id>] [--device <substring>] [--mode translate\|respond\|notes] [--host <name>] [--dry-run] [--file <wav>] [--remote-file <wav>]` | Utterance-by-utterance live transcription from the default microphone or, with `--source system`, from a loopback input such as BlackHole (see [docs/system-audio.md](docs/system-audio.md)). `--input-device` pins a specific capture device id; with `--source system` it must be a loopback. Silence endpointing decides where a turn ends. Emits typed `AppEvent`s (`StatusChanged`, `Transcript`, `Output`, `Speech`, `Error`) to the console via `format_app_event_for_console`, the same event stream the Tauri shell consumes. Defaults are `mock-local`, `mock`, `mock`, `mic` and `translate`, so it runs with no Docker, no TTS server and no sound device. `--synthesizer piper` speaks replies through the local Piper server; pair it with `--device` to pick a non-default output device, which must be distinct from the system-audio capture device. `--mode respond` runs the host-answering mode under the two-layer commitment safety: only the named host's questions get answers, commitment-shaped requests surface as suggestions, and replies fail closed on screen because v1 has no host-approval step (`--dry-run` changes nothing there, it only silences the player). `--source both` captures the microphone and system audio together; each utterance keeps the side it came from. `--mode notes` transcribes each utterance and stops: the processor and the synthesizer are not built, nothing is played, and each session writes a new file under `output/notes` (`notes-YYYYMMDD-HHMMSS.md`, UTC). `--file <wav>` is that notes path on one WAV, with no capture device; the file is left on disk. `--file` plus `--remote-file` with `--source both` writes both sides from two WAVs. Silence only closes an utterance; short bursts are discarded and never reach the provider. This is **not** true streaming. | Yes (or Ctrl+C) |
| `cargo run -- say-text "<text>"` | One TTS round-trip with no microphone, session or LLM: the same `LocalHttpSynthesizer` + `CpalPlayer` the live loop uses, one request, the sentence out of the speakers. Needs the Piper container up (`docker compose -f docker/piper/docker-compose.yml up -d`) and an output device. | Yes |
| `cargo run -- llm-translate-text "<text>"` | One LLM round-trip with no microphone, TTS or capture: the same translate prompt the live loop uses, one request, the rendered line on stdout. Use it to check `TARDIS_LLM_API_KEY`, base URL and model before wiring live capture. | Yes |
| `cargo run -- app-mock-flow` | Sync smoke test of the `app` orchestration layer: `start_listening_mock` &rarr; `run_mock_text_flow("mock transcript: speech detected")` &rarr; `run_mock_text_flow("")` (silent-skip demo) &rarr; `stop_listening`. Prints every emitted event and the final state. No microphone, no Docker, no fs. | Yes |
| `cargo run -- session-export-demo` | Run a mock session, fold every event into a `TranscriptSession`, and export it once at close as `session_demo.json` + `session_demo.txt` under the per-user data directory (`$XDG_DATA_HOME/tardis/sessions` or `~/.local/share/tardis/sessions` on Linux, `~/Library/Application Support/tardis/sessions` on macOS, `%APPDATA%\tardis\sessions` on Windows; owner-only on Unix). Prints both paths and reads the JSON back to confirm it deserializes. Never writes into the repo working directory. No microphone, no Docker. | Yes |
| `cargo run -- settings-default` | Print the default `AppRuntimeConfig` as pretty JSON. Mirrors the file the Tauri shell writes on first save, so it can be piped into a fresh `runtime.json`. No FS writes, no microphone, no Docker. | Yes |
| `cargo run -- settings-validate <path>` | Load + validate a settings JSON file at `<path>`. Prints the resolved values and exits `0` on success. A missing file, bad JSON, a validation failure, or another I/O error exits `1` and prints the `SettingsStoreError`. `load_runtime_settings` still returns the default config when the app's settings file is absent. | Yes |

## Local Transcription Providers

The provider selected by `local-transcribe-file` implements the shared `transcription::LocalTranscriptionProvider` trait.

| Provider | Selector | What it does |
| --- | --- | --- |
| Local faster-whisper HTTP server | `--provider local-whisper` or omit the flag (for `local-transcribe-file`) | Sends a WAV file to `http://localhost:8000/v1/audio/transcriptions` and prints the `text` field from the OpenAI-style JSON response. |
| Deterministic offline stub | `--provider mock-local` (default for `live-local-transcribe`) | Returns `mock transcript for <basename>` without using the network. |

Start the Docker-backed provider with:

```bash
docker compose -f docker/faster-whisper/docker-compose.yml up
```

Then transcribe a saved chunk:

```bash
cargo run -- local-transcribe-file output/chunks/chunk_001.wav
```

Or run utterance-by-utterance live transcription (no Docker needed with the default `mock-local` provider):

```bash
cargo run -- live-local-transcribe
cargo run -- live-local-transcribe --provider local-whisper
```

Operator details for that container live in [docker/faster-whisper/README.md](docker/faster-whisper/README.md).

## Process Providers (LLM)

The process stage picks a `Processor` with `processor_provider` (`mock` or
`llm`, default `mock`) in `runtime.json`, `--processor` on the CLI, and the
**Processor** dropdown in the shell. Both speak the same
`processor::Processor` contract; only the implementation differs.

| Provider | Selector | What it does |
| --- | --- | --- |
| Deterministic stub | `--processor mock` (default) | Renders `[mock <target>] mock translation: "<text>"` with no network. |
| OpenAI-compatible chat endpoint | `--processor llm` | Posts the translate prompt to `<base_url>/chat/completions` and speaks the reply. Works with Ollama, llama.cpp server, LM Studio or a cloud endpoint. |

Defaults are `http://localhost:11434/v1` and `qwen2.5:7b-instruct`; the key
comes from `TARDIS_LLM_API_KEY` (empty is valid for local Ollama) and is
never written to `runtime.json`. The endpoint is contacted at the first
utterance, not at startup, so a missing model does not block Start.

```bash
ollama serve
ollama pull qwen2.5:7b-instruct
cargo run -- llm-translate-text "the meeting moved to Thursday"
cargo run -- live-local-transcribe --processor llm
```

`processor::llm` is synchronous, one request at a time, from the capture
thread: a cold 7B model stalls the loop (default timeout 20 s). Streaming
needs the explicit go-ahead described in
[docs/core-pipeline-plan.md](docs/core-pipeline-plan.md) §4.2.

`processor::llm` is synchronous, one request at a time, from the capture
thread: a cold 7B model stalls the loop (default timeout 20 s). Streaming
needs the explicit go-ahead described in
[docs/core-pipeline-plan.md](docs/core-pipeline-plan.md) §4.2.

## Process Modes

The process stage runs `translate` or `respond` (`mode` in `runtime.json`,
or `--mode` / the **Mode** select in the shell). Those two run on the same
`Processor`; they differ in prompt and acting rule. `notes` is selected
the same way and never reaches the processor.

| Mode | What it does | Safety |
| --- | --- | --- |
| `translate` (default) | Renders every speech segment in the target language. | n/a — it never decides, it restates. |
| `respond` | Answers as the host. Only the named host's questions get an answer; everything else stays silent. Answers stay on screen: v1 has no host-approval step, so none is synthesized. | Two independent lexical layers: the classifier (`processor::decision`) and the reply guard (`processor::guard`). A commitment-shaped request (dates, money, "can you … by …") is surfaced as a suggestion; a generated reply carrying a date, an acceptance word or an amount is blocked with that reason. Everything else is blocked as `approval-required`, because no surface can approve a reply yet. Every block still appears in the UI. `allow_commitments` is refused by validation in v1: a product promise, not a TODO. |
| `notes` | Transcribes every speech segment and stops. No processor, no synthesizer, no playback. Ctrl-C ends the live session with `[status] stopped` and leaves the captured WAVs in a new directory under `output/live_chunks`. `--file <wav>` runs one 16 kHz mono 16-bit WAV without a microphone; any other rate or channel count is an error. | n/a — it does not generate a reply. |

```bash
cargo run -- live-local-transcribe --mode notes --provider mock-local --file path/to/clip.wav
cargo run -- live-local-transcribe --mode respond --host "Ana" --dry-run
```

A blocked output still appears in the UI (and `[blocked=<reason>]` on the
console): silent in the room, visible on screen. Both layers are lexical,
so an unusual phrasing can slip through; the fail-closed `approval-required`
default is what keeps a leak like `Sí, hagámoslo.` off the speakers until
the host can approve it.

## Synthesis Providers (TTS)

The synthesis stage picks a `Synthesizer` with `synthesizer_provider`
(`mock` or `piper`, default `mock`) in `runtime.json` and
`--synthesizer` on the CLI. Both implement the same
`synthesis::Synthesizer` contract. When the provider is `piper` the
loop also opens a real output device (`CpalPlayer`); `player_device`
(or `--device`) selects it by case-insensitive substring, or leaves
the OS default.

| Provider | Selector | What it does |
| --- | --- | --- |
| Deterministic tone | `--synthesizer mock` (default) | Renders a fixed square wave whose length is a pure function of the text. No network, no sound device. |
| Local Piper HTTP server | `--synthesizer piper` | Posts the text to `http://localhost:5002/synthesize` and parses the 22050 Hz WAV reply. Needs the Docker container running; a dead server surfaces as an error event, never as silence. |

```bash
docker compose -f docker/piper/docker-compose.yml up -d
cargo run -- say-text "hola desde tardis"
cargo run -- devices --output          # pick a player_device substring
cargo run -- live-local-transcribe --synthesizer piper
```

See [docker/piper/README.md](docker/piper/README.md) for health checks,
voice selection and privacy notes.

## Tauri UI Shell Setup

The CLI commands in [Quick Start](#quick-start) and [CLI Modes](#cli-modes) compile against `cpal` and `hound` with no GUI dependencies. The Tauri shell additionally pulls in the WebKit / GTK / appindicator toolchain, which Debian / Ubuntu systems do not ship by default. Before the first `cargo run --manifest-path src-tauri/Cargo.toml`, install the system deps that CI installs (the bash block below is verbatim from `.github/workflows/ci.yml` lines 19–28):

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  libasound2-dev \
  libwebkit2gtk-4.1-dev \
  libgtk-3-dev \
  libappindicator3-dev \
  librsvg2-dev \
  patchelf
```

macOS, Windows, and non-Debian / Ubuntu Linux distributions do not need this block. The WebKit / GTK surface is only required for the Tauri webview to render on Debian / Ubuntu.

## Tauri UI Shell

The repo now includes a desktop shell in `src-tauri/` plus static frontend assets in `ui/`.

Run it with:

```bash
cargo run --manifest-path src-tauri/Cargo.toml
```

What the shell does today:

- **Session settings panel**: pick an **input device** (or leave it on "System default"), a `transcription_provider`, a `processor_provider` (`mock` offline or `llm` OpenAI-compatible), `source_language`, `target_language`, `chunk_duration_ms`, `volume_threshold`, `hangover_ms`, `min_speech_ms`, and `max_utterance_ms` before pressing **Start Listening**. The device list comes from the backend ([`tardis::audio::capture::list_input_devices`](src/audio/capture.rs)) and the selector stores the device's stable `cpal` id, not its index or name, so the choice survives replugs and reboots; if that device is gone at Start the runner falls back to the system default and says so on stderr, and the selector keeps the saved id as a "not connected" option so an unrelated settings change does not erase it. Every capture stream is folded down to **mono** before the volume gate, the endpointing frames, and the WAV sent to the provider, and the mix is built from the channels that actually carry energy in each block ([`mono_mix_weights`](src/audio/capture.rs)): virtual loopback devices such as BlackHole 16ch/64ch report 16/64 channels with the signal on only one or two of them, and averaging all of them divides the level by 8/32, so loud speech reads as silence and nothing is transcribed. Settings are pre-populated from a persisted `runtime.json` if one exists, otherwise from `AppRuntimeConfig::default()` ([`src/app/config.rs`](src/app/config.rs)). The provider and processor dropdowns are rebuilt from the backend's supported lists so a future implementation shows up without touching the HTML. The settings lock while a session is in progress.
- **Live transcription**: Click Start Listening to capture audio from the default microphone in the requested window, classify each window with the requested threshold, group windows into utterances with the endpointing settings, and transcribe each finished utterance through the selected provider. The transcript then goes through the selected processor (mock or LLM). Transcript, output and speech events flow into the window via Tauri events. Click Stop to end the session. Translation uses the selected source/target language pair (no hardcoded en/es).
- **Session history**: every stage output is appended to a scrolling list in its panel: the Transcript panel gets one row per utterance (local time, the text exactly as the provider returned it, the captured audio length, and which provider produced it), the Translation panel gets one row per rendered output (local time, the rendered text, and the language pair). Both kinds are also appended to `history.jsonl` under the OS per-user app-data directory, in the order they happened, one JSON object per line tagged with `kind`: `{"kind":"transcript","at_ms":…,"text":…,"duration_ms":…,"provider":…}` and `{"kind":"output","at_ms":…,"text":…,"source_language":…,"target_language":…,"output_kind":…}`. On Unix the directory is `0700` and the file `0600`, so another local account cannot read the meeting. A history file left at `output/history.jsonl` by an older release is tightened to `0600` when the shell starts from that same directory; an older file written from a different working directory has to be removed by hand. A session therefore survives closing the window and stays readable with `tail`, `grep '"kind":"output"'`, or any JSONL tool. The panels themselves keep the newest 200 rows so a long session does not grow the webview's DOM without bound; the file keeps every record. Empty text is skipped rather than written as blank rows. The file is append-only, an unterminated trailing record left by a crash is dropped before the next append, and a failed write is reported on stderr without stopping the session.
- **Diagnostics**: the worker thread prints every utterance (`[utterance 2] speech (3200 ms) | saved …`), every discarded burst, and every half-duplex backlog drop to **stdout in both CLI and Tauri mode**, so `cargo run --manifest-path src-tauri/Cargo.toml > app.log` leaves a readable trace of a live session. Panics are captured by a hook installed before any worker starts: location, message and a forced backtrace go to stderr **and** to `<OS config dir>/tardis/panic.log`, next to `runtime.json`, after a `=== shell started at <epoch> (pid …) ===` marker. A `panic.log` with the marker and no panic record means the process was killed from outside, not that it crashed.
- **Provider selector**: choose `mock-local` (no Docker, deterministic) or `local-whisper` (requires Docker).
- Default `transcription_provider` is `mock-local`; `local-whisper` requires the Docker container to be running.
- Mock-only controls preserved for dev reference: `start_mock_listening`, `get_mock_transcript`, `get_mock_translation`.
- "Local WAV Transcription" card: validate a path, call `transcribe_wav_file_local`, surface the transcript or a user-facing error.

The desktop shell exposes the following `#[tauri::command]` entry points. All paths and event types are unit-tested against the documented contracts in `src-tauri/src/lib.rs`; the binding to the Tauri runtime is verified manually ([docs/tauri-ui-shell.md](docs/tauri-ui-shell.md)):

| Command | Purpose |
| --- | --- |
| `start_live_transcription(config: Option<AppRuntimeConfig>)` | Spawns a background worker thread that captures audio from the default mic, transcribes speech-like chunks via the selected provider, and emits an `app-event` Tauri event for every [`AppEvent`]. Returns `"started with provider <name>"`. |
| `stop_live_transcription()` | Signals the active session to stop; the worker thread exits and the [`SessionCleanupGuard`] applies `WorkerExited` (phase back to `Idle`) and clears `stop_signal`. Idempotent: a stale Stop on a torn-down session returns `NO_SESSION_RUNNING_ERR`. |
| `transcribe_wav_file_local(file_path: String)` | File-based local transcription through `local-whisper` (delegates to the same [`LocalWhisperClient`] the CLI uses; "Docker not running?" errors are normalised into a user-facing string). |
| `get_supported_transcription_providers()` | Backend's `["mock-local", "local-whisper"]` list. The UI rebuilds the provider dropdown from this, so a future provider shows up without touching the HTML. |
| `list_input_devices()` | `[{id, name}]` for every input device the host reports; the UI rebuilds the device selector from it and persists the `id`. |
| `get_default_runtime_config()` | Default [`AppRuntimeConfig`] for first-load pre-population. |
| `load_runtime_settings()` | Loads `<OS config dir>/tardis/runtime.json`, falls back to defaults on first run or if the file is missing. |
| `save_runtime_settings(config)` | Atomically writes the validated + normalised config (write-then-rename via `<file>.tmp`). |

Five mock-only controls preserved for dev reference (no microphone, no Docker, no CPAL): `get_app_status()`, `start_mock_listening()`, `stop_mock_listening()`, `get_mock_transcript()`, `get_mock_translation()`.

What it does not do yet:

- System-audio capture is **macOS-only** in this release: `--source system` and `--source both` need a BlackHole loopback input, while Linux and Windows return a not-supported error. Setup, the distinct playback device rule, and the future Linux/Windows backends are in [docs/system-audio.md](docs/system-audio.md). `--mode notes --source both --file <mic.wav> --remote-file <system.wav>` writes both sides without a device.
- Streaming/partial transcripts
- History **import and in-app export**: the Tauri shell writes `history.jsonl` but has no Export buttons, CSV, session reloading, or configurable path. `cargo run -- session-export-demo` writes mock session JSON and text under the per-user data directory.
- Recording / permission UX before any release candidate

More detail lives in [docs/tauri-ui-shell.md](docs/tauri-ui-shell.md).

## Persistence

The Tauri shell persists session settings to `<OS config dir>/tardis/runtime.json` so the same provider / language pair / capture window / threshold / utterance boundaries come back next launch:

- Linux: `$XDG_CONFIG_HOME/tardis/runtime.json` (typically `~/.config/tardis/runtime.json`).
- macOS: `~/Library/Application Support/tardis/runtime.json`.
- Windows: `%APPDATA%\tardis\runtime.json`.

Pure helpers live in [`src/app/settings_store.rs`](src/app/settings_store.rs): atomic write (write-then-rename via `<path>.tmp`), load-returns-default-on-missing, normalize-and-validate round-trip. The Tauri commands `load_runtime_settings` / `save_runtime_settings` resolve the OS path via `tauri::Manager::path()` and delegate to the pure helpers; the UI calls `load_runtime_settings` on init (falling back to `get_default_runtime_config` if the file is missing or unreadable) and `save_runtime_settings` on every committed settings change.

CI does **not** verify the actual filesystem path on a developer machine, only the pure round-trip behaviour in unit tests. The first-run contract is documented in [docs/tauri-ui-shell.md](docs/tauri-ui-shell.md).

## Project Layout

```text
src/
  main.rs                  CLI dispatcher
  lib.rs                   Library surface shared by the CLI binary and src-tauri
  config.rs                Centralized constants
  audio/                   CPAL capture, chunking, recording, pure audio helpers
  transcription/           Traits, mocks, file pipeline, local providers, live-local pipeline
  translation/             Traits, mocks, live mock translation pipeline
  app/                     App-facing orchestration layer (CLI + Tauri shared boundary)
    events/                AppStatus + AppEvent stream + payload structs
    config/                AppRuntimeConfig + validate_runtime_config + normalize_runtime_config + supported providers
    settings_store/        Pure load/save to <OS config dir>/tardis/runtime.json (atomic write, normalize-and-validate round trip)
    state/                 AppState (status + config + last_transcript/translation)
    service/               AppService orchestrator (start_listening_mock, stop_listening, run_mock_text_flow)
src-tauri/                 Tauri shell crate (mock commands + transcribe_wav_file_local + load_runtime_settings + save_runtime_settings)
ui/                        Static frontend assets for the shell
docker/faster-whisper/     Local Docker transcription stack
docs/                      Supplemental project notes
```

The `src/app/` layer is the code the CLI and the Tauri shell share:
`cargo run -- app-mock-flow` exercises it, and the shell reuses its
config, event, and UI-payload types.

## CI

GitHub Actions runs on every pull request and on every push to `master` (the default branch).

| Check | Command |
| --- | --- |
| Formatting | `cargo fmt --check` |
| Compilation | `cargo check` |
| Tauri compilation | `cargo check --manifest-path src-tauri/Cargo.toml` |
| Lints | `cargo clippy --all-targets -- -D warnings` |
| Lints (Tauri) | `cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings` |
| Unit tests | `cargo test` |

CI does **not** run hardware/audio/manual commands (`live-local-transcribe`, `mic`, `record-5s`, etc.); those remain local validation only. CPAL streams, microphones, Docker providers, and Tauri runtime are not exercised in CI.

## Generating a release

`src-tauri/Cargo.toml` + `src-tauri/tauri.conf.json` configure Tauri 2 so `cargo tauri build --bundles <list>` produces native installers for the host it runs on. Covering all three platforms needs a 3-runner CI matrix; the project does not ship binaries yet. Anything below prefaced with `[x]` already ships with `tardis-v0.1.0` (the Node-24-pin / Linux-libasound2 / Tauri-shell-setup / UI-tests-CI-gate milestone at `bf39ea2`); unchecked items are required before the next tag ships.

- [x] **Per-OS bundle config is wired.** `src-tauri/Cargo.toml` + `src-tauri/tauri.conf.json` configure Tauri 2. `bundle.active` is `false`, so `cargo tauri build` needs an explicit `--bundles <list>`: the release workflow passes `deb,appimage` / `dmg` / `msi,nsis` per runner. Without the flag the build exits 0 and produces no installers.
- [x] **Linux `apt-get` block** + macOS / Windows / non-Debian Linux note live in [Tauri UI Shell Setup](#tauri-ui-shell-setup); the same block CI installs is what a developer needs locally.
- [ ] **Pick the next tag.** Once the session-export feature lands and the translation quality work (model choice and prompt tuning) is done, the natural next milestone is `tardis-v0.2.0` (a bigger bundle than `tardis-v0.1.0`, which marks the Node-24 / linux-libasound2 / Tauri-shell-setup / UI-tests-CI-gate milestone).
- [ ] **Bump version strings.** `Cargo.toml` (`tardis` CLI), `src-tauri/Cargo.toml` (`tardis-ui-shell`), and `src-tauri/tauri.conf.json` (`identifier`, `version`, `productName`) must all agree for consistent metadata (CLI binary version, Tauri bundle installer version, AppImage / `/usr/bin/tardis-ui-shell` version). Mismatches do not fail the build but produce inconsistent version strings across artefacts.
- [ ] **Run `cargo build --release` for the CLI binary** (no UI shell, useful for headless / CI smoke users who do not need the desktop app).
- [ ] **Run `cargo tauri build` for the desktop shell** to produce native bundles:
  - `.deb` + `.AppImage` (Linux: needs `dpkg-deb`, `fakeroot`, `appimagetool`). `.rpm` is available from the same builder (`--bundles rpm`, needs `rpmbuild`), but the release matrix only asks for `deb,appimage`, so no `.rpm` is published.
  - `.dmg` (macOS: `cargo tauri build` does the disk-image; code signing needs `codesign` + `notarytool` for notarisation)
  - `.msi` + `.exe` (Windows: needs `signtool` for Authenticode signing; WiX for `.msi` already ships with Tauri 2)
  - **Build matrix:** each platform builds on its own host, because Tauri 2 has no first-class OS-cross-compile path (the project itself does not adopt `cargo-zigbuild` or `cargo-xwin` workarounds; they remain an opt-in for downstream forks). CI needs three runners (`ubuntu-latest` / `macos-latest` / `windows-latest`).
- [ ] **Code signing + notarisation.**
  - macOS: `codesign --deep --timestamp --options=runtime` + `xcrun notarytool submit --wait` + staple the ticket.
  - Windows: `signtool sign /fd SHA256 /tr http://timestamp.digicert.com` + Authenticode timestamp authority.
  - Linux: GPG `.sig` artifacts sidecar to `.deb` / `.rpm` (`.AppImage` is unsigned by convention; document that).
  - Tauri's `tauri.conf.json` `bundle.macOS.signingIdentity`, `bundle.windows.certificateThumbprint`, and `bundle.beforeBundleCommand` are where these hooks live.
- [x] **GitHub Release workflow** (`.github/workflows/release.yml`): triggers on the canonical `tardis-vX.Y.Z` SemVer tag pattern (the `v*.*.*` legacy form was retired alongside the deprecated `v0.1.0` tag; see [RELEASES.md § Tagging convention](RELEASES.md#tagging-convention) for the namespace rationale), runs the build matrix above, uploads `.deb`, `.dmg`, `.msi`, `.AppImage`, plus checksums (`SHA256SUMS.txt`) to a GitHub Release with auto-generated notes from commits since the prior tag.
- [ ] **Lockfile reproducibility.** `Cargo.lock` commits prevent supply-chain drift across builds; bump it on every release-prep with `cargo update --workspace` and review the diff in the same commit that bumps version strings.
- [ ] **First-run UX + privacy.** Per the [Privacy Note](#privacy-note): visible recording-state indicator, microphone-permission prompt honouring the OS convention, and a "Stop" button reachable in one click, all required before any external distribution.
- [x] **Install / update docs.** A `RELEASES.md` (or a `## Releases` section heading) linking to the GitHub Releases page plus per-platform install walkthrough (`apt install ./tardis.deb`, `brew install --cask tardis`, `winget install tardis`/next-next-finish on Windows) ships next to the binary in the same release commit.

## Testing Model

This repo deliberately separates pure logic from hardware glue.

- Unit tests cover pure helpers and provider-selection logic.
- CPAL streams, device permissions, microphones, and filesystem-heavy audio flows are verified through `cargo run -- <mode>`.
- The working conventions are documented in [AGENTS.md](AGENTS.md) and [DEVELOPMENT_RULES.md](DEVELOPMENT_RULES.md).

## Architecture

Current backend flow:

```text
Microphone or WAV file
  -> audio helpers / chunking
  -> activity classification
  -> transcription trait boundary
  -> optional translation trait boundary
  -> console output or the Tauri event stream
```

The `AppEvent` stream is the typed event surface emitted by
`AppService` in the `src/app/` orchestration layer. The CLI prints
these events with `format_app_event_for_console`; the Tauri shell maps
them to `UiAppEvent` and emits them to the webview.

Design constraints that shape the codebase:

- Pure logic should stay testable next to the module that owns it.
- CPAL and file I/O glue should remain small and manually verifiable.
- Real backends should fit behind existing transcription and translation abstractions.
- The Tauri shell should reuse the backend rather than fork its own audio pipeline.

## Skills for agent workflows

The PR gate in [AGENTS.md](AGENTS.md#before-opening-a-pr) calls three skills.
They live in this repo under [`.agents/skills/`](.agents/skills/), which is
the agent-agnostic project layout: any agent that reads project skills finds
them without an install step.

| Skill | What it does | Path |
| --- | --- | --- |
| `no-ai-slop` | prose pass over the PR body, commit messages and new docs | [`.agents/skills/no-ai-slop`](.agents/skills/no-ai-slop) |
| `ponytail-review` | quality review of the diff: logic, safety, load, tests, dead code | [`.agents/skills/ponytail-review`](.agents/skills/ponytail-review) |
| `caveman-review` | second, compressed local review; one line per finding | [`.agents/skills/caveman-review`](.agents/skills/caveman-review) |

An agent that only reads a global skills directory gets them from the
installer. It links by default, so the repo copy stays the only copy:

```sh
scripts/install-skills.sh                              # -> ~/.agents/skills
scripts/install-skills.sh --target ~/.claude/skills
scripts/install-skills.sh --target ~/.config/opencode/skills
scripts/install-skills.sh --copy                       # copy instead of link
```

If the same skill is installed globally as well, keep one copy so the two do
not drift. If one is missing, the gate falls back to doing that pass by hand;
[AGENTS.md](AGENTS.md#before-opening-a-pr) says what to report.

Two more are per machine, not per repo:

```sh
# Qodo CLI: PR review, and the qodo-review / qodo-review-resolver skills
curl -fsSL https://get.qodo.ai | sh
qodo setup                    # log in and activate the skills for your agents
qodo skills list              # confirm qodo-review is installed

# The rest of ponytail (audit, debt, help, gain), if you want it
# add to ~/.config/opencode/opencode.json:
#   "plugin": ["@dietrichgebert/ponytail"]
```

Provenance and the update procedure for the vendored copies are in
[`.agents/skills/README.md`](.agents/skills/README.md).

## Related Docs

- [ROADMAP.md](ROADMAP.md)
- [DEVELOPMENT_RULES.md](DEVELOPMENT_RULES.md)
- [docs/tauri-ui-shell.md](docs/tauri-ui-shell.md)
- [docker/faster-whisper/README.md](docker/faster-whisper/README.md)

## Privacy Note

The project handles microphone audio and may later handle system audio. Any production UI should surface explicit recording state, permission handling, and clear user controls before this becomes a real end-user application.
