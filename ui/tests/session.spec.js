// Browser-level tests for the Tauri shell's frontend (`ui/`).
//
// What this covers: the session lifecycle the shell owns — Start sends a
// complete `AppRuntimeConfig`, the controls lock while a session runs, Stop
// releases them only once the backend reports `stopped`, and the `app-event`
// payloads (including `speech`, the utterance the backend just spoke) land in
// the right panels.
//
// The controls are drawn from the `phase` the backend reports (`status`
// events, and `get_session_phase` when a command's outcome leaves it
// unknown), so each spec feeds the phase the real shell would send.
//
// What this does not cover: the Rust commands and the real microphone. Those
// are exercised by `cargo test --manifest-path src-tauri/Cargo.toml` and by the
// manual run in `docs/tauri-ui-shell.md`. The window itself is not automated
// because tauri-driver does not support macOS, so the suite talks to the same
// HTML/JS with a fake `window.__TAURI__` bridge installed before page scripts.
const { test, expect } = require("@playwright/test");

const DEFAULT_CONFIG = {
  transcription_provider: "mock-local",
  processor_provider: "mock",
  mode: { kind: "translate" },
  source_language: "en",
  target_language: "es",
  chunk_duration_ms: 1000,
  volume_threshold: 0.01,
  hangover_ms: 400,
  min_speech_ms: 200,
  max_utterance_ms: 15000,
  input_device: null,
  audio_source: "mic",
};

// Two fake input devices: the selector shows `name` and persists `id`.
const INPUT_DEVICES = [
  { id: "coreaudio:builtin", name: "Built-in Microphone" },
  { id: "coreaudio:usb", name: "USB Audio" },
];

// Runs in the page before `app.js`. `window.__tauriTest` is the inspection
// handle the tests use: every invoke is recorded, and `emitAppEvent` feeds the
// listener the frontend registered for `app-event`.
function installFakeBridge(page, config) {
  return page.addInitScript((initialConfig) => {
    // `phase` mirrors the backend's session slot: `get_session_phase`
    // answers it, and the specs set it when a command's outcome depends on
    // the slot rather than on the last event. `holdPhase` keeps the answer
    // in flight so a test can land an event first.
    const state = { calls: [], listeners: [], phase: "idle", holdStart: false, startResolvers: [], holdStop: false, stopResolvers: [], holdPhase: false, phaseResolvers: [] };
    // The file widget's re-entry guard is only observable while the first
    // transcription is still in flight, so its answer can be held open the
    // same way Start and Stop are.
    state.holdTranscribe = false;
    state.transcribeResolvers = [];
    window.__tauriTest = state;

    async function invoke(command, args) {
      state.calls.push({ command, args });
      switch (command) {
        case "get_app_status":
          return "Idle";
        case "get_session_phase":
          if (state.holdPhase) {
            return new Promise((resolve, reject) => {
              state.phaseResolvers.push({ resolve, reject });
            });
          }
          return state.phase;
        case "load_runtime_settings":
        case "get_default_runtime_config":
          return initialConfig;
        case "get_supported_transcription_providers":
          return ["mock-local", "local-whisper"];
        case "list_input_devices":
          return [
            { id: "coreaudio:builtin", name: "Built-in Microphone" },
            { id: "coreaudio:usb", name: "USB Audio" },
          ];
        case "get_supported_processor_providers":
          return ["mock", "llm"];
        case "start_live_transcription":
          // Ordering tests hold the invoke open and deliver events first.
          if (state.holdStart) {
            return new Promise((resolve, reject) => {
              state.startResolvers.push({ resolve, reject });
            });
          }
          return "Listening";
        case "stop_live_transcription":
          if (state.holdStop) {
            return new Promise((resolve, reject) => {
              state.stopResolvers.push({ resolve, reject });
            });
          }
          return "Stopped";
        case "transcribe_wav_file_local":
          // The file widget's re-entry guard is only observable while the
          // first transcription is still in flight.
          if (state.holdTranscribe) {
            return new Promise((resolve) => {
              state.transcribeResolvers.push(resolve);
            });
          }
          return "transcribed text";
        default:
          return null;
      }
    }

    window.__TAURI__ = {
      core: { invoke },
      event: {
        listen: async (name, handler) => {
          state.listeners.push({ name, handler });
          return () => {};
        },
      },
    };

    window.emitAppEvent = (payload) => {
      for (const { name, handler } of state.listeners) {
        if (name === "app-event") handler({ payload });
      }
    };
  }, config);
}

async function openShell(page) {
  await installFakeBridge(page, DEFAULT_CONFIG);
  await page.goto("/");
  // `syncInitialState` is async: wait until it has pulled the persisted
  // settings, so the inputs hold the config the tests will assert on.
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "load_runtime_settings"),
  );
}

function findCall(page, command) {
  return page.evaluate(
    (name) => window.__tauriTest.calls.find((call) => call.command === name) ?? null,
    command,
  );
}

test("the input-device selector lists devices and sends the chosen id", async ({ page }) => {
  await openShell(page);

  const select = page.locator("#input-device");
  // "System default" plus one row per device the backend reported.
  await expect(select.locator("option")).toHaveCount(1 + INPUT_DEVICES.length);
  await expect(select).toHaveValue("");
  await expect(select.locator("option").nth(1)).toHaveText("Built-in Microphone");

  await select.selectOption("coreaudio:usb");
  await page.locator("#start-button").click();

  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.input_device).toBe("coreaudio:usb");
});

test("a persisted device is preselected, and a missing one stays selected", async ({
  page,
}) => {
  // The saved id exists: the selector must show it, not "System default".
  await installFakeBridge(page, { ...DEFAULT_CONFIG, input_device: "coreaudio:builtin" });
  await page.goto("/");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "list_input_devices"),
  );
  await expect(page.locator("#input-device")).toHaveValue("coreaudio:builtin");

  // The saved id is a device that is gone (unplugged headset). The selector
  // keeps it as a "not connected" option: the backend already falls back to
  // the system default at Start, and an unrelated settings change must not
  // erase the choice before the headset comes back.
  await installFakeBridge(page, { ...DEFAULT_CONFIG, input_device: "coreaudio:gone" });
  await page.goto("/");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "list_input_devices"),
  );
  const select = page.locator("#input-device");
  await expect(select).toHaveValue("coreaudio:gone");
  await expect(select.locator("option[value='coreaudio:gone']")).toHaveText(
    "coreaudio:gone (not connected)",
  );

  // Changing something unrelated must persist the same id, not null.
  await page.locator("#target-language").selectOption("it");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );
  const save = await findCall(page, "save_runtime_settings");
  expect(save.args.config.input_device).toBe("coreaudio:gone");
});

test("a persisted system source survives save and start", async ({ page }) => {
  await installFakeBridge(page, { ...DEFAULT_CONFIG, audio_source: "system" });
  await page.goto("/");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "load_runtime_settings"),
  );

  await expect(page.locator("#audio-source")).toHaveValue("system");
  await expect(page.locator("#input-device-label")).toHaveText("System device");

  // An unrelated settings change must not write `mic` back over the
  // persisted source (serde would otherwise default the omitted field).
  await page.locator("#target-language").selectOption("it");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );
  const save = await findCall(page, "save_runtime_settings");
  expect(save.args.config.audio_source).toBe("system");

  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.audio_source).toBe("system");
});

const RESPOND_MODE = {
  kind: "respond",
  policy: {
    host_names: ["Ana"],
    answer_questions_only: true,
    require_name: true,
    allow_commitments: false,
  },
};

test("a persisted respond mode restores the controls and Start sends it", async ({ page }) => {
  await installFakeBridge(page, { ...DEFAULT_CONFIG, mode: RESPOND_MODE });
  await page.goto("/");
  await waitForSettingsReady(page);

  await expect(page.locator("#mode-select")).toHaveValue("respond");
  await expect(page.locator("#host-names")).toHaveValue("Ana");

  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.mode).toEqual(RESPOND_MODE);
});

test("a persisted both source is shown, saved, and sent on start", async ({ page }) => {
  await installFakeBridge(page, {
    ...DEFAULT_CONFIG,
    audio_source: "both",
    input_device: "coreaudio:builtin",
  });
  await page.goto("/");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "load_runtime_settings"),
  );

  const source = page.locator("#audio-source");
  await expect(source).toHaveValue("both");
  await expect(source.locator("option[value='both']")).toHaveText("Mic and system");
  // `both` uses `input_device` for the microphone. The loopback is the
  // first system-audio device, which the backend does not let the shell pick.
  await expect(page.locator("#input-device-label")).toHaveText("Microphone");
  await expect(page.locator("#audio-source-hint")).toHaveText(
    "Picks the microphone. System audio is the first loopback device.",
  );
  await expect(page.locator("#input-device")).toHaveValue("coreaudio:builtin");

  await page.locator("#target-language").selectOption("it");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );
  const save = await findCall(page, "save_runtime_settings");
  expect(save.args.config.audio_source).toBe("both");
  expect(save.args.config.input_device).toBe("coreaudio:builtin");

  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.audio_source).toBe("both");
  expect(start.args.config.input_device).toBe("coreaudio:builtin");
  await expect(source).toBeDisabled();

  await page.evaluate(() => {
    window.emitAppEvent({
      kind: "transcript",
      text: "from the mic",
      provider: "mock-local",
      duration_ms: 1000,
      source: "mic",
      speaker: "You",
    });
    window.emitAppEvent({
      kind: "transcript",
      text: "from the call",
      provider: "mock-local",
      duration_ms: 1200,
      source: "system",
      speaker: "Remote",
    });
  });
  const rows = page.locator("#transcript-content .history-item");
  await expect(rows).toHaveCount(2);
  await expect(rows.nth(0).locator(".history-text")).toHaveText("from the mic");
  await expect(rows.nth(0).locator(".history-meta")).toHaveText("You \u00b7 1.0 s \u00b7 mock-local");
  await expect(rows.nth(1).locator(".history-text")).toHaveText("from the call");
  await expect(rows.nth(1).locator(".history-meta")).toHaveText(
    "Remote \u00b7 1.2 s \u00b7 mock-local",
  );
});

test("a microphone id stays for both and is dropped for system", async ({ page }) => {
  await installFakeBridge(page, {
    ...DEFAULT_CONFIG,
    audio_source: "mic",
    input_device: "coreaudio:builtin",
  });
  await page.goto("/");
  await page.waitForFunction(() => document.querySelector("#input-device").value === "coreaudio:builtin");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "get_supported_processor_providers"),
  );

  // `both` uses the same id as the microphone. `system` rejects it.
  await page.locator("#audio-source").selectOption("both");
  await expect(page.locator("#input-device")).toHaveValue("coreaudio:builtin");
  await page.locator("#audio-source").selectOption("system");
  await expect(page.locator("#input-device")).toHaveValue("");
  await expect(page.locator("#input-device-label")).toHaveText("System device");

  const saves = await page.evaluate(() =>
    window.__tauriTest.calls.filter((call) => call.command === "save_runtime_settings"),
  );
  const bothSave = saves.find((call) => call.args.config.audio_source === "both");
  const systemSave = saves.filter((call) => call.args.config.audio_source === "system").at(-1);
  expect(bothSave.args.config.input_device).toBe("coreaudio:builtin");
  expect(systemSave.args.config.audio_source).toBe("system");
  expect(systemSave.args.config.input_device).toBe(null);

  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.audio_source).toBe("system");
  expect(start.args.config.input_device).toBe(null);

  // A loopback id saved for system must not become the microphone for both.
  await installFakeBridge(page, {
    ...DEFAULT_CONFIG,
    audio_source: "system",
    input_device: "coreaudio:blackhole",
  });
  await page.goto("/");
  await page.waitForFunction(
    () => document.querySelector("#input-device").value === "coreaudio:blackhole",
  );
  await page.locator("#audio-source").selectOption("both");
  await expect(page.locator("#input-device")).toHaveValue("");
  await expect(page.locator("#input-device-label")).toHaveText("Microphone");
});

test("choosing both from the source select saves it and start sends it", async ({ page }) => {
  await openShell(page);
  await expect(page.locator("#audio-source")).toHaveValue("mic");
  await expect(page.locator("#input-device-label")).toHaveText("Input");
  await expect(page.locator("#audio-source-hint")).toBeHidden();

  await page.locator("#audio-source").selectOption("both");
  await expect(page.locator("#audio-source")).toHaveValue("both");
  await expect(page.locator("#input-device-label")).toHaveText("Microphone");
  await expect(page.locator("#audio-source-hint")).toBeVisible();

  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );
  const save = await findCall(page, "save_runtime_settings");
  expect(save.args.config.audio_source).toBe("both");

  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.audio_source).toBe("both");
});

test("a failed device enumeration does not erase the saved id", async ({ page }) => {
  await installFakeBridge(page, { ...DEFAULT_CONFIG, input_device: "coreaudio:usb" });
  await page.addInitScript(() => {
    window.__TAURI__.core.invoke = ((invoke) =>
      async (command, args) => {
        if (command === "list_input_devices") {
          throw new Error("could not enumerate input devices");
        }
        return invoke(command, args);
      })(window.__TAURI__.core.invoke);
  });
  await page.goto("/");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "load_runtime_settings"),
  );

  await page.locator("#target-language").selectOption("it");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );
  const save = await findCall(page, "save_runtime_settings");
  expect(save.args.config.input_device).toBe("coreaudio:usb");
});

test("start sends the whole runtime config and locks the panel", async ({ page }) => {
  await openShell(page);

  await page.locator("#start-button").click();

  await expect(page.locator("#start-button")).toBeDisabled();
  await expect(page.locator("#stop-button")).toBeEnabled();

  const start = await findCall(page, "start_live_transcription");
  expect(start).not.toBeNull();
  expect(start.args.config).toEqual(DEFAULT_CONFIG);

  // The pill follows the backend's first event, not the command's return:
  // `start_live_transcription` resolves before the worker has started.
  await page.evaluate(() => window.emitAppEvent({ kind: "status", status: "listening" }));
  await expect(page.locator("#status-indicator")).toHaveText("Listening");

  // The panel is locked for the duration, endpointing fields included: a
  // mid-session edit would not reach the running worker.
  for (const selector of ["#chunk-duration-ms", "#hangover-ms", "#min-speech-ms", "#max-utterance-ms", "#mode-select", "#host-names", "#audio-source"]) {
    await expect(page.locator(selector)).toBeDisabled();
  }
});

// Notes stops after the transcript. A persisted `{"kind":"notes"}` must
// come back as notes, Save and Start must send that kind, and the process
// controls (target language, host names, processor, rendered output) leave
// until the mode changes back.
test("notes mode loads, saves, and is what Start sends", async ({ page }) => {
  await installFakeBridge(page, {
    ...DEFAULT_CONFIG,
    mode: { kind: "notes" },
    target_language: "ja",
    processor_provider: "llm",
  });
  await page.goto("/");
  await waitForSettingsReady(page);

  const mode = page.locator("#mode-select");
  await expect(mode).toHaveValue("notes");
  await expect(page.locator("#target-language-field")).toBeHidden();
  await expect(page.locator("#host-names-field")).toBeHidden();
  await expect(page.locator("#processor-field")).toBeHidden();
  await expect(page.locator("#output-panel")).toBeHidden();
  await expect(page.locator("#source-language")).toBeEnabled();
  await expect(page.locator("#provider-select")).toBeEnabled();
  await expect(page.locator("#chunk-duration-ms")).toBeEnabled();
  await expect(page.locator("#min-speech-ms")).toBeEnabled();
  await expect(page.locator("#language-hint")).toContainText("stops there");

  await mode.selectOption("translate");
  await expect(page.locator("#target-language-field")).toBeVisible();
  await expect(page.locator("#target-language")).toBeEnabled();
  await expect(page.locator("#target-language")).toHaveValue("ja");
  await expect(page.locator("#processor-field")).toBeVisible();
  await expect(page.locator("#processor-select")).toBeEnabled();
  await expect(page.locator("#processor-select")).toHaveValue("llm");
  await expect(page.locator("#output-panel")).toBeVisible();
  await expect(page.locator("#host-names-field")).toBeVisible();
  await expect(page.locator("#host-names")).toBeDisabled();

  await page.locator("#target-language").selectOption("it");

  await mode.selectOption("respond");
  const hosts = page.locator("#host-names");
  await expect(hosts).toBeEnabled();
  await expect(page.locator("#target-language")).toBeEnabled();
  await hosts.fill("Ana, Diego");

  await mode.selectOption("notes");
  await expect(page.locator("#target-language-field")).toBeHidden();
  await expect(page.locator("#host-names-field")).toBeHidden();
  await expect(page.locator("#processor-field")).toBeHidden();
  await expect(page.locator("#output-panel")).toBeHidden();

  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );
  const save = await page.evaluate(() => {
    const saves = window.__tauriTest.calls.filter(
      (call) => call.command === "save_runtime_settings",
    );
    return saves[saves.length - 1];
  });
  expect(save.args.config.mode).toEqual({ kind: "notes" });
  expect(save.args.config.target_language).toBe("it");
  expect(save.args.config.processor_provider).toBe("llm");

  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.mode).toEqual({ kind: "notes" });
  expect(start.args.config.target_language).toBe("it");
  expect(start.args.config.source_language).toBe("en");
  expect(start.args.config.processor_provider).toBe("llm");

  await page.evaluate(() =>
    window.emitAppEvent({ kind: "status", status: "stopped", phase: "idle" }),
  );
  await expect(mode).toBeEnabled();
  await mode.selectOption("translate");
  await expect(page.locator("#target-language")).toBeEnabled();
  await expect(page.locator("#target-language")).toHaveValue("it");
  await expect(page.locator("#processor-select")).toBeEnabled();
  await expect(page.locator("#processor-select")).toHaveValue("llm");
  await mode.selectOption("respond");
  await expect(hosts).toBeEnabled();
  await expect(hosts).toHaveValue("Ana, Diego");
});

test("notes mode with both source hides the processor and Start sends both", async ({
  page,
}) => {
  await installFakeBridge(page, {
    ...DEFAULT_CONFIG,
    mode: { kind: "notes" },
    audio_source: "both",
    input_device: "coreaudio:builtin",
  });
  await page.goto("/");
  await waitForSettingsReady(page);

  await expect(page.locator("#mode-select")).toHaveValue("notes");
  await expect(page.locator("#audio-source")).toHaveValue("both");
  await expect(page.locator("#processor-field")).toBeHidden();
  await expect(page.locator("#output-panel")).toBeHidden();
  await expect(page.locator("#input-device-label")).toHaveText("Microphone");
  await expect(page.locator("#audio-source")).toBeEnabled();

  await page.locator("#source-language").selectOption("fr");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );
  const save = await findCall(page, "save_runtime_settings");
  expect(save.args.config.mode).toEqual({ kind: "notes" });
  expect(save.args.config.audio_source).toBe("both");
  expect(save.args.config.input_device).toBe("coreaudio:builtin");

  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.mode).toEqual({ kind: "notes" });
  expect(start.args.config.audio_source).toBe("both");
  expect(start.args.config.input_device).toBe("coreaudio:builtin");
});

test("utterance events fill the transcript, output and speech lines", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();

  const spoken = "[mock es] mock translation: \"hola mundo\"";
  await page.evaluate((text) => {
    window.emitAppEvent({ kind: "status", status: "listening" });
    window.emitAppEvent({
      kind: "transcript",
      index: 1,
      text: "hola mundo",
      provider: "mock-local",
      duration_ms: 4320,
      is_final: true,
      source: "mic",
      speaker: "You",
    });
    window.emitAppEvent({
      kind: "output",
      index: 1,
      text,
      source_text: "hola mundo",
      source_language: "en",
      target_language: "es",
      is_final: true,
    });
    // One `speech` event per closed utterance; `duration_ms` comes from the
    // same pure helper the CLI prints.
    window.emitAppEvent({
      kind: "speech",
      index: 1,
      text,
      target_language: "es",
      duration_ms: 4320,
      is_final: true,
    });
  }, spoken);

  const row = page.locator("#transcript-content .history-item").first();
  await expect(row.locator(".history-text")).toHaveText("hola mundo");
  // Duration and provider come from the event, so the row can be read later
  // without re-listening to the audio.
  await expect(row.locator(".history-meta")).toHaveText("4.3 s \u00b7 mock-local");
  await expect(row.locator(".history-time")).not.toBeEmpty();
  // The rendered output gets the same treatment: a row of its own, tagged
  // with the language pair that produced it.
  const rendered = page.locator("#translation-content .history-item").first();
  await expect(rendered.locator(".history-text")).toHaveText(spoken);
  await expect(rendered.locator(".history-meta")).toHaveText("en \u2192 es");
  await expect(page.locator("#translation-empty")).toBeHidden();
  await expect(page.locator("#speech-status")).toBeVisible();
  await expect(page.locator("#speech-status")).toHaveText(`Spoken · 4.3 s · es — ${spoken}`);
  await expect(page.locator("#live-error")).toBeHidden();
});

test("app-event payloads stay out of the webview console", async ({ page }) => {
  // The backend's payloads carry live conversation text, so the handler must
  // not echo them to the console. Record every `console.log` argument in a
  // form that serializes an object the way the developer console shows it;
  // otherwise a logged payload would collapse to "[object Object]" and the
  // assertion would pass without proving anything.
  await page.addInitScript(() => {
    window.__consoleLines = [];
    const log = console.log;
    console.log = (...args) => {
      window.__consoleLines.push(
        args
          .map((arg) => {
            if (typeof arg === "string") return arg;
            try {
              return JSON.stringify(arg);
            } catch {
              return String(arg);
            }
          })
          .join(" "),
      );
      log.apply(console, args);
    };
  });
  await openShell(page);
  await page.locator("#start-button").click();

  const texts = {
    transcript: "transcript-private-marker",
    output: "output-private-marker",
    speech: "speech-private-marker",
  };
  await page.evaluate((markers) => {
    window.emitAppEvent({
      kind: "transcript",
      index: 1,
      text: markers.transcript,
      provider: "mock-local",
      duration_ms: 1000,
      is_final: true,
    });
    window.emitAppEvent({
      kind: "output",
      index: 1,
      text: markers.output,
      source_text: markers.transcript,
      source_language: "en",
      target_language: "es",
      is_final: true,
    });
    window.emitAppEvent({
      kind: "speech",
      index: 1,
      text: markers.speech,
      target_language: "es",
      duration_ms: 1000,
      is_final: true,
    });
  }, texts);

  // The panels prove the handler ran and consumed each payload; the console
  // must not have seen any of their text.
  await expect(page.locator("#transcript-content .history-text").first()).toHaveText(texts.transcript);
  await expect(page.locator("#translation-content .history-text").first()).toHaveText(texts.output);
  await expect(page.locator("#speech-status")).toContainText(texts.speech);
  const leaked = await page.evaluate((markers) => {
    const values = Object.values(markers);
    return window.__consoleLines.filter((line) => values.some((value) => line.includes(value)));
  }, texts);
  expect(leaked).toEqual([]);
});

// Transcript text stays in the panel. The webview console must not receive
// it. This is the `secret meeting phrase` case from the known-bug suite
// (issue #85), now expected to pass.
test("live transcript text is not written to the console", async ({ page }) => {
  const lines = [];
  page.on("console", (msg) => lines.push(msg.text()));
  await openShell(page);
  await page.locator("#start-button").click();
  await page.evaluate(() => {
    window.emitAppEvent({
      kind: "transcript",
      text: "secret meeting phrase",
      provider: "mock-local",
      duration_ms: 1200,
      is_final: true,
    });
  });
  await expect(page.locator("#transcript-content")).toContainText("secret meeting phrase");
  expect(lines.join("\n")).not.toContain("secret meeting phrase");
});

test("a double click and Enter during a transcription start one run", async ({ page }) => {
  await openShell(page);
  await page.evaluate(() => {
    window.__tauriTest.holdTranscribe = true;
  });

  // Two clicks and Enter, all before the first command settles. The disabled
  // attribute covers a user's second click, so the events are dispatched
  // directly to exercise the widget's own re-entry guard as well.
  await page.evaluate(() => {
    const button = document.querySelector("#transcribe-file-button");
    const input = document.querySelector("#wav-file-path");
    button.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    button.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  });

  const calls = await page.evaluate(() =>
    window.__tauriTest.calls.filter((call) => call.command === "transcribe_wav_file_local"),
  );
  expect(calls).toHaveLength(1);
  await expect(page.locator("#transcribe-file-button")).toBeDisabled();

  // The held run settles into `done` and unlocks the button again.
  await page.evaluate(() => {
    window.__tauriTest.transcribeResolvers.shift()("hola mundo");
  });
  await expect(page.locator("#file-transcribe-status")).toHaveText(
    "Done \u2014 transcribed output/chunks/chunk_001.wav",
  );
  await expect(page.locator("#transcribe-file-button")).toBeEnabled();
});

test("each utterance appends to the transcript and translation histories instead of replacing them", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();

  await page.evaluate(() => {
    window.emitAppEvent({ kind: "status", status: "listening" });
    window.emitAppEvent({
      kind: "transcript",
      index: 1,
      text: "first thing heard",
      provider: "mock-local",
      duration_ms: 1000,
      is_final: true,
    });
    window.emitAppEvent({
      kind: "transcript",
      index: 2,
      text: "second thing heard",
      provider: "local-whisper",
      duration_ms: 2500,
      is_final: true,
    });
    window.emitAppEvent({
      kind: "output",
      index: 1,
      text: "lo primero oido",
      source_language: "en",
      target_language: "es",
      output_kind: "translate",
      is_final: true,
    });
    window.emitAppEvent({
      kind: "output",
      index: 2,
      text: "lo segundo oido",
      source_language: "en",
      target_language: "es",
      output_kind: "translate",
      is_final: true,
    });
  });

  const rows = page.locator("#transcript-content .history-item");
  await expect(rows).toHaveCount(2);
  await expect(rows.nth(0).locator(".history-text")).toHaveText("first thing heard");
  await expect(rows.nth(1).locator(".history-text")).toHaveText("second thing heard");
  await expect(rows.nth(1).locator(".history-meta")).toHaveText("2.5 s \u00b7 local-whisper");

  // Same for the rendered lines: the second must not replace the first.
  const rendered = page.locator("#translation-content .history-item");
  await expect(rendered).toHaveCount(2);
  await expect(rendered.nth(0).locator(".history-text")).toHaveText("lo primero oido");
  await expect(rendered.nth(1).locator(".history-text")).toHaveText("lo segundo oido");

  // The empty-state hints are gone once there is something to read.
  await expect(page.locator("#transcript-empty")).toBeHidden();
  await expect(page.locator("#translation-empty")).toBeHidden();
});

test("history panels keep only the newest rows", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();

  // A long session must not grow the webview's DOM without bound. The file
  // on disk still gets every record; the panels keep the recent tail.
  await page.evaluate(() => {
    window.emitAppEvent({ kind: "status", status: "listening" });
    for (let i = 1; i <= 205; i += 1) {
      window.emitAppEvent({
        kind: "transcript",
        index: i,
        text: `utterance ${i}`,
        provider: "mock-local",
        duration_ms: 1000,
        is_final: true,
      });
    }
  });

  const rows = page.locator("#transcript-content .history-item");
  await expect(rows).toHaveCount(200);
  // The oldest rows are the ones retired; the newest is still last.
  await expect(rows.first().locator(".history-text")).toHaveText("utterance 6");
  await expect(rows.last().locator(".history-text")).toHaveText("utterance 205");
});

test("stop keeps the panel locked until the backend reports stopped", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();
  await expect(page.locator("#start-button")).toBeDisabled();

  await page.locator("#stop-button").click();

  // The command returns once the worker has the stop flag, not once it has
  // exited: only the `stopped` status event may unlock the panel.
  await expect(page.locator("#status-indicator")).toHaveText("Stopping…");
  await expect(page.locator("#stop-button")).toBeDisabled();
  await expect(page.locator("#start-button")).toBeDisabled();
  await expect(page.locator("#hangover-ms")).toBeDisabled();
  expect(await findCall(page, "stop_live_transcription")).not.toBeNull();

  await page.evaluate(() => window.emitAppEvent({ kind: "status", status: "stopped" }));

  await expect(page.locator("#status-indicator")).toHaveText("Stopped");
  await expect(page.locator("#start-button")).toBeEnabled();
  await expect(page.locator("#stop-button")).toBeDisabled();
  await expect(page.locator("#hangover-ms")).toBeEnabled();
});

test("a second click while starting does not spawn a second session", async ({ page }) => {
  await openShell(page);

  const start = page.locator("#start-button");
  await start.click();
  // The button is disabled by the first click; a forced second click must not
  // reach the backend either.
  await start.dispatchEvent("click");
  await page.waitForTimeout(50);

  const starts = await page.evaluate(
    () => window.__tauriTest.calls.filter((call) => call.command === "start_live_transcription").length,
  );
  expect(starts).toBe(1);
});

test("an impossible endpointing pair blocks the start", async ({ page }) => {
  await openShell(page);

  await page.locator("#min-speech-ms").fill("3000");
  await page.locator("#max-utterance-ms").fill("1000");
  await page.locator("#start-button").click();

  await expect(page.locator("#live-error")).toBeVisible();
  await expect(page.locator("#live-error")).toContainText("Maximum utterance");
  await expect(page.locator("#max-utterance-ms")).toHaveAttribute("aria-invalid", "true");
  expect(await findCall(page, "start_live_transcription")).toBeNull();
  await expect(page.locator("#start-button")).toBeEnabled();
});

// The Tauri 2 ACL rejects `event.listen` unless a capability grants
// `core:event:allow-listen`. Swallowing that rejection is what makes the shell
// wait forever for a `stopped` event that can never arrive (the "stuck on
// Stopping…" symptom). The failure has to be visible, not silent.
test("a rejected event subscription surfaces an error instead of hanging", async ({ page }) => {
  await installFakeBridge(page, DEFAULT_CONFIG);
  await page.addInitScript(() => {
    window.__TAURI__.event.listen = async () => {
      throw new Error(
        "event.listen not allowed. Permissions associated with this command: core:event:allow-listen",
      );
    };
  });
  await page.goto("/");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "load_runtime_settings"),
  );

  await expect(page.locator("#live-error")).toBeVisible();
  await expect(page.locator("#live-error")).toContainText("Could not subscribe to backend events");
  await expect(page.locator("#status-indicator")).toHaveText("Error");
});

// ---- ordering conformance with src/app/session_phase.rs ---------------
// The Rust table is normative; these specs exercise the same governance
// rules the Rust transition tests cover, through the UI's real event
// listener and invoke guards.

test("a listening event cannot open the lifecycle before the start response", async ({ page }) => {
  await openShell(page);
  await page.evaluate(() => {
    window.__tauriTest.holdStart = true;
  });

  await page.locator("#start-button").click();
  // A non-terminal event from a previous session must not open the
  // lifecycle for an invoke still settling.
  await page.evaluate(() => window.emitAppEvent({ kind: "status", status: "listening" }));
  // A second click while in flight is a no-op even though an event just
  // moved the phase state around.
  await page.locator("#start-button").dispatchEvent("click");
  await page.waitForTimeout(30);
  await page.evaluate(() => {
    window.__tauriTest.startResolvers.forEach((resolver) => resolver.resolve("Listening"));
    window.__tauriTest.holdStart = false;
  });
  await page.waitForTimeout(30);

  const starts = await page.evaluate(
    () => window.__tauriTest.calls.filter((call) => call.command === "start_live_transcription").length,
  );
  expect(starts).toBe(1);
  // The settled invoke owns the move: the session is live afterwards.
  await expect(page.locator("#start-button")).toBeDisabled();
  await expect(page.locator("#stop-button")).toBeEnabled();
});

// ---- worker failure (#64) ---------------------------------------------
// The worker runs inside the start invoke, so a failed start (no
// microphone permission, no output device, or a mid-session provider error)
// reaches the UI as `error` followed by `stopped`. The status reports are
// what unlocks Start; the error alone must not leave the panel locked on a
// session the backend has already given up on.

test("a worker failure unlocks the panel once error is followed by stopped", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();
  await expect(page.locator("#start-button")).toBeDisabled();
  await page.evaluate(() => window.emitAppEvent({ kind: "status", status: "listening" }));

  const failure = "Live transcription failed: no input device available";
  await page.evaluate((message) => window.emitAppEvent({ kind: "error", message }), failure);
  // The error is the operator's explanation, not a lifecycle event: the
  // panel stays locked until the worker says it is gone.
  await expect(page.locator("#live-error")).toHaveText(failure);
  await expect(page.locator("#start-button")).toBeDisabled();

  await page.evaluate(() => window.emitAppEvent({ kind: "status", status: "stopped" }));

  await expect(page.locator("#status-indicator")).toHaveText("Stopped");
  await expect(page.locator("#start-button")).toBeEnabled();
  await expect(page.locator("#stop-button")).toBeDisabled();
  // Every settings field unlocks with Start, endpointing included.
  // Host names stay off: this session is translate, and Stop must not
  // turn a respond-only field back on. The source select unlocks with
  // the rest of the panel.
  for (const selector of ["#chunk-duration-ms", "#hangover-ms", "#min-speech-ms", "#max-utterance-ms", "#mode-select", "#audio-source"]) {
    await expect(page.locator(selector)).toBeEnabled();
  }
  await expect(page.locator("#host-names")).toBeDisabled();
  // The failure stays readable after the session ends.
  await expect(page.locator("#live-error")).toHaveText(failure);
});

test("a stopped event before the start response ends the UI in idle", async ({ page }) => {
  await openShell(page);
  await page.evaluate(() => {
    window.__tauriTest.holdStart = true;
  });
  await page.locator("#start-button").click();

  // A start that dies immediately: the worker emits its terminal pair while
  // the invoke that spawned it is still settling.
  await page.evaluate(() => {
    window.emitAppEvent({
      kind: "error",
      message: "Live transcription failed: microphone access denied",
    });
    window.emitAppEvent({ kind: "status", status: "stopped" });
  });
  await page.evaluate(() => {
    window.__tauriTest.startResolvers.forEach((resolver) =>
      resolver.resolve("started with provider mock-local"),
    );
    window.__tauriTest.holdStart = false;
  });
  await page.waitForTimeout(30);

  // The settled invoke must not revive the session it learned was over.
  await expect(page.locator("#status-indicator")).toHaveText("Stopped");
  await expect(page.locator("#start-button")).toBeEnabled();
  await expect(page.locator("#stop-button")).toBeDisabled();
  await expect(page.locator("#hangover-ms")).toBeEnabled();
  await expect(page.locator("#live-error")).toContainText("microphone access denied");
});

test("a delayed listening event cannot pull a Stop attempt back to listening", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();
  await expect(page.locator("#stop-button")).toBeEnabled();

  // Hold the stop invoke in flight, then deliver a stale listening
  // event: the Stop that owns the phase must keep it.
  await page.evaluate(() => {
    window.__tauriTest.holdStop = true;
  });
  await page.locator("#stop-button").click();
  await page.evaluate(() => window.emitAppEvent({ kind: "status", status: "listening" }));
  await expect(page.locator("#stop-button")).toBeEnabled();
  await expect(page.locator("#start-button")).toBeDisabled();

  // The backend eventually reports stopped, because the worker really
  // exited: the event wins over the still-pending invoke, and the
  // stop's rejection afterwards cannot restore anything.
  await page.evaluate(() => window.emitAppEvent({ kind: "status", status: "stopped" }));
  await expect(page.locator("#start-button")).toBeEnabled();
  await page.evaluate(() => {
    window.__tauriTest.stopResolvers.forEach((resolver) => resolver.reject("No live transcription session is running"));
    window.__tauriTest.holdStop = false;
  });
  await page.waitForTimeout(30);
  await expect(page.locator("#start-button")).toBeEnabled();

  const stops = await page.evaluate(
    () => window.__tauriTest.calls.filter((call) => call.command === "stop_live_transcription").length,
  );
  expect(stops).toBe(1);
});

test("a stopped event during the stop flight is not overwritten by its response", async ({
  page,
}) => {
  await openShell(page);
  await page.locator("#start-button").click();
  await expect(page.locator("#stop-button")).toBeEnabled();

  await page.evaluate(() => {
    window.__tauriTest.holdStop = true;
  });
  await page.locator("#stop-button").click();
  // The worker exits before the stop command answers. A `stopping` drawn
  // over this would leave Start disabled with no event left to unlock it.
  await page.evaluate(() =>
    window.emitAppEvent({ kind: "status", status: "stopped", phase: "idle" }),
  );
  await expect(page.locator("#start-button")).toBeEnabled();

  await page.evaluate(() => {
    window.__tauriTest.stopResolvers.forEach((resolver) => resolver.resolve("stopping"));
    window.__tauriTest.holdStop = false;
  });
  await page.waitForTimeout(30);
  await expect(page.locator("#start-button")).toBeEnabled();
  await expect(page.locator("#stop-button")).toBeDisabled();
  await expect(page.locator("#hangover-ms")).toBeEnabled();
});

test("a late listening event does not re-enable Stop after an accepted one", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();
  await expect(page.locator("#stop-button")).toBeEnabled();
  await page.locator("#stop-button").click();
  // The Stop was accepted: the worker is draining, and the backend has
  // already taken its stop signal.
  await expect(page.locator("#stop-button")).toBeDisabled();

  // This session's own `listening` status was queued behind the Stop
  // command. Drawing it would offer a second Stop the backend refuses.
  await page.evaluate(() =>
    window.emitAppEvent({ kind: "status", status: "listening", phase: "listening" }),
  );
  await page.waitForTimeout(30);
  await expect(page.locator("#stop-button")).toBeDisabled();
  await expect(page.locator("#start-button")).toBeDisabled();
  await expect(page.locator("#hangover-ms")).toBeDisabled();

  // The worker exits and releases the panel as usual.
  await page.evaluate(() =>
    window.emitAppEvent({ kind: "status", status: "stopped", phase: "idle" }),
  );
  await expect(page.locator("#start-button")).toBeEnabled();
});

// ---- pill phase --------------------------------------------------------
// The pill's colour is `data-phase`, the backend's `SessionPhase`; the
// visible text and the `aria-label` stay the status label. The selectors
// moved off text prefixes because "Starting…" from the UI and "Starting"
// from the backend are one phase.

test("the status pill carries the session phase next to the status text", async ({ page }) => {
  await openShell(page);
  const pill = page.locator("#status-indicator");
  await expect(pill).toHaveAttribute("data-phase", "idle");

  // The click is `StartAccepted`, so the pill is `starting` before any
  // status event arrives, and the text keeps its ellipsis.
  await page.evaluate(() => {
    window.__tauriTest.holdStart = true;
  });
  await page.locator("#start-button").click();
  await expect(pill).toHaveAttribute("data-phase", "starting");
  await expect(pill).toHaveText("Starting…");

  // The backend's listening status moves the phase and the label together.
  await page.evaluate(() =>
    window.emitAppEvent({ kind: "status", status: "listening", phase: "listening" }),
  );
  await expect(pill).toHaveAttribute("data-phase", "listening");
  await expect(pill).toHaveText("Listening");
  await expect(page.locator("#status-announcer")).toHaveText("Status: Listening");

  // A Stop click labels the pill `Stopping…` while the backend has not
  // accepted it yet, so the phase is still `listening`: the pill follows
  // the phase, not the label.
  await page.evaluate(() => {
    window.__tauriTest.holdStop = true;
  });
  await page.locator("#stop-button").click();
  await expect(pill).toHaveText("Stopping…");
  await expect(pill).toHaveAttribute("data-phase", "listening");

  // The accepted Stop moves the phase, and the label keeps the ellipsis
  // that the old prefix selector tripped on.
  await page.evaluate(() => {
    window.__tauriTest.stopResolvers.forEach((resolver) => resolver.resolve("stopping"));
    window.__tauriTest.holdStop = false;
  });
  await expect(pill).toHaveAttribute("data-phase", "stopping");
  await expect(pill).toHaveText("Stopping…");

  // The terminal `stopped` lands on idle; the label still says stopped.
  await page.evaluate(() =>
    window.emitAppEvent({ kind: "status", status: "stopped", phase: "idle" }),
  );
  await expect(pill).toHaveAttribute("data-phase", "idle");
  await expect(pill).toHaveText("Stopped");
});

// ---- phase resync ------------------------------------------------------
// The UI draws the phase the backend reports. When a command's outcome is
// the only place that phase could come from, it asks `get_session_phase`
// instead of guessing one: guessing `listening` after a refused Stop is
// what left the panel locked on a session the backend had already dropped.

test("a refused Stop resyncs the UI to the backend's idle phase", async ({ page }) => {
  await openShell(page);
  await page.locator("#start-button").click();
  await expect(page.locator("#start-button")).toBeDisabled();

  // The worker died without the UI seeing a terminal event, so the phase
  // copied here is still `listening` and the backend's slot is `idle`.
  await page.evaluate(() => {
    window.__tauriTest.holdStop = true;
    window.__tauriTest.phase = "idle";
  });
  await page.locator("#stop-button").click();
  // Stop is the one command that can tell the UI its phase is stale.
  await page.evaluate(() => {
    window.__tauriTest.stopResolvers.forEach((resolver) =>
      resolver.reject("No live transcription session is running"),
    );
    window.__tauriTest.holdStop = false;
  });

  await expect(page.locator("#live-error")).toContainText(
    "No live transcription session is running",
  );
  // The resync, not a local guess, is what unlocks the panel: boot asked
  // once, and the refused Stop asks again.
  await expect(page.locator("#start-button")).toBeEnabled();
  await expect(page.locator("#stop-button")).toBeDisabled();
  for (const selector of ["#chunk-duration-ms", "#hangover-ms", "#min-speech-ms", "#max-utterance-ms", "#mode-select", "#audio-source"]) {
    await expect(page.locator(selector)).toBeEnabled();
  }
  const resyncs = await page.evaluate(
    () => window.__tauriTest.calls.filter((call) => call.command === "get_session_phase").length,
  );
  expect(resyncs).toBeGreaterThan(1);
});

test("a stale phase response does not overwrite a newer status event", async ({ page }) => {
  await installFakeBridge(page, DEFAULT_CONFIG);
  await page.addInitScript(() => {
    window.__tauriTest.holdPhase = true;
  });
  await page.goto("/");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "get_session_phase"),
  );

  // The worker reports listening while the boot query is still pending:
  // the event is newer than the slot that command read.
  await page.evaluate(() =>
    window.emitAppEvent({ kind: "status", status: "listening", phase: "listening" }),
  );
  await expect(page.locator("#stop-button")).toBeEnabled();

  // The late answer must not move the panel back to `starting`, where Stop
  // is disabled and no further status is guaranteed.
  await page.evaluate(() => {
    window.__tauriTest.phaseResolvers.forEach((resolver) => resolver.resolve("starting"));
    window.__tauriTest.holdPhase = false;
  });
  await page.waitForTimeout(30);
  await expect(page.locator("#stop-button")).toBeEnabled();
  await expect(page.locator("#start-button")).toBeDisabled();
  await expect(page.locator("#hangover-ms")).toBeDisabled();
});

test("a worker failure during the start flight accepts an immediate restart", async ({ page }) => {
  await openShell(page);
  await page.evaluate(() => {
    window.__tauriTest.holdStart = true;
  });
  await page.locator("#start-button").click();

  // The worker dies before Start's invoke resolves: the terminal pair is
  // the only thing that can unlock the panel, and it lands mid-flight.
  await page.evaluate(() => {
    window.emitAppEvent({
      kind: "error",
      message: "Live transcription failed: microphone access denied",
    });
    window.emitAppEvent({ kind: "status", status: "stopped", phase: "idle" });
  });
  await expect(page.locator("#start-button")).toBeEnabled();

  // The doomed invoke settles and must not revive the session it learned
  // was over.
  await page.evaluate(() => {
    window.__tauriTest.startResolvers.forEach((resolver) =>
      resolver.resolve("started with provider mock-local"),
    );
    window.__tauriTest.holdStart = false;
  });
  await page.waitForTimeout(30);
  await expect(page.locator("#start-button")).toBeEnabled();
  await expect(page.locator("#stop-button")).toBeDisabled();

  // A restart is accepted, and it is one worker per click: the retry is
  // not swallowed, and a second click on the live session spawns nothing.
  await page.locator("#start-button").click();
  await expect(page.locator("#stop-button")).toBeEnabled();
  await page.locator("#start-button").dispatchEvent("click");
  await page.waitForTimeout(30);
  const starts = await page.evaluate(
    () => window.__tauriTest.calls.filter((call) => call.command === "start_live_transcription").length,
  );
  expect(starts).toBe(2);
  await expect(page.locator("#start-button")).toBeDisabled();
});

// Load finishes by rebuilding the processor list. The option labels in the
// HTML are the offline hints ("mock (offline)"); the backend list replaces
// them with the bare names. Waiting for that label means the settings
// populator has applied persisted values.
async function waitForSettingsReady(page) {
  await page.waitForFunction(() => {
    const select = document.querySelector("#processor-select");
    return select && [...select.options].some((option) => option.textContent === "mock");
  });
}

test("a persisted local-whisper provider is what the selector and Start send", async ({
  page,
}) => {
  await installFakeBridge(page, {
    ...DEFAULT_CONFIG,
    transcription_provider: "local-whisper",
  });
  await page.goto("/");
  await waitForSettingsReady(page);

  await expect(page.locator("#provider-select")).toHaveValue("local-whisper");
  await page.locator("#start-button").click();
  const start = await findCall(page, "start_live_transcription");
  expect(start.args.config.transcription_provider).toBe("local-whisper");
});

// Start builds `mode` in `buildAppMode`. Save has to send that same object:
// a missing `mode` deserializes as translate, and the host names live inside
// it, so the next launch drops both.
test("a respond-mode choice survives the settings save", async ({ page }) => {
  await openShell(page);
  await waitForSettingsReady(page);

  await page.locator("#mode-select").selectOption("respond");
  await page.locator("#host-names").fill("Ana, Diego");
  await page.locator("#host-names").blur();
  await page.locator("#target-language").selectOption("it");
  await page.waitForFunction(() =>
    window.__tauriTest.calls.some((call) => call.command === "save_runtime_settings"),
  );

  const saves = await page.evaluate(() =>
    window.__tauriTest.calls.filter((call) => call.command === "save_runtime_settings"),
  );
  const last = saves[saves.length - 1];
  expect(last.args.config.mode).toEqual({
    kind: "respond",
    policy: {
      host_names: ["Ana", "Diego"],
      answer_questions_only: true,
      require_name: true,
      allow_commitments: false,
    },
  });
});

test("a transcript row renders from an old payload and from one with source and speaker", async ({
  page,
}) => {
  await openShell(page);
  await page.locator("#start-button").click();

  await page.evaluate(() => {
    window.emitAppEvent({ kind: "status", status: "listening", phase: "listening" });
    // Payload from before attribution. No `source`, no `speaker`.
    window.emitAppEvent({
      kind: "transcript",
      chunk_index: 3,
      provider: "mock-local",
      text: "hello from before",
      is_final: true,
      duration_ms: 4320,
    });
    // The two keys PR #130 appends. The panel does not read them.
    window.emitAppEvent({
      kind: "transcript",
      chunk_index: 4,
      provider: "mock-local",
      text: "hello from after",
      is_final: true,
      duration_ms: 1000,
      source: "system",
      speaker: "Remote",
    });
  });

  const rows = page.locator("#transcript-content .history-item");
  await expect(rows).toHaveCount(2);
  await expect(rows.nth(0).locator(".history-text")).toHaveText("hello from before");
  await expect(rows.nth(0).locator(".history-meta")).toHaveText("4.3 s \u00b7 mock-local");
  await expect(rows.nth(1).locator(".history-text")).toHaveText("hello from after");
  await expect(rows.nth(1).locator(".history-meta")).toHaveText("1.0 s \u00b7 mock-local");
});

