//! App-facing event stream.
//!
//! Types in this module are the canonical surface the
//! orchestration layer emits to its consumers (today: the CLI
//! smoke command; tomorrow: the Tauri webview). They are all
//! `Clone + PartialEq` so callers can drain them into a sink
//! without lifetime gymnastics and so unit tests can compare
//! emitted events to expected fixtures directly.
//!
//! Tests live in `#[cfg(test)] mod tests` per AGENTS.md
//! conventions; the helpers here are pure (no I/O, no CPAL).

use crate::app::config::AudioSource;
use crate::processor::processor::{BlockReason, OutputKind};

/// Coarse-grained lifecycle state of the app.
///
/// `Stopped` and `Error` are terminal sinks; `Idle` and
/// `Listening` are non-terminal. [`is_terminal_status`] is the
/// pure helper for callers that need to short-circuit on
/// terminal variants.
///
/// Distinct from the private `AppStatus` in `src-tauri` so the
/// Tauri shell cannot accidentally couple to the orchestration
/// layer's richer variant set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppStatus {
    Idle,
    Listening,
    Stopped,
    Error,
}

impl AppStatus {
    /// Canonical string label for UI display.
    ///
    /// Kept as a method (not just a free function) so callers
    /// with `&AppStatus` can read it without copying the
    /// variant.
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Listening => "Listening",
            Self::Stopped => "Stopped",
            Self::Error => "Error",
        }
    }
}

/// Pure helper: canonical label for an [`AppStatus`] variant.
///
/// Mirrors [`AppStatus::as_label`]; kept as a free function so
/// callers that hold `AppStatus` by copy can still look the
/// label up without taking a reference.
pub fn status_label(status: AppStatus) -> &'static str {
    status.as_label()
}

/// Pure helper: is `status` a terminal sink?
///
/// Terminal means the orchestration has stopped producing
/// non-error events: a future live pipeline can use this to
/// shortcut the capture loop without special-casing each
/// terminal variant.
pub fn is_terminal_status(status: AppStatus) -> bool {
    matches!(status, AppStatus::Stopped | AppStatus::Error)
}

/// Pure helper: stable kind tag for an [`AppEvent`] variant.
///
/// Returns one of `"status"`, `"transcript"`, `"output"`,
/// `"speech"`, or `"error"`. Useful for prefixing console output
/// without matching on every variant at every call site.
pub fn app_event_kind(event: &AppEvent) -> &'static str {
    match event {
        AppEvent::StatusChanged(_) => "status",
        AppEvent::Transcript(_) => "transcript",
        AppEvent::Output(_) => "output",
        AppEvent::Speech(_) => "speech",
        AppEvent::Error(_) => "error",
    }
}

/// Format an [`AppEvent`] as a single-line console string.
///
/// Pure: no I/O, no allocation beyond the returned `String`.
/// Used by the CLI and eventually by the Tauri shell log sink.
pub fn format_app_event_for_console(event: &AppEvent) -> String {
    match event {
        AppEvent::StatusChanged(status) => {
            format!("[status] {}", status_label(*status).to_lowercase())
        }
        AppEvent::Transcript(t) => {
            format!(
                "[chunk {}][transcript][provider={}][source={}][speaker={}] {}",
                t.chunk_index,
                t.provider,
                t.source.as_label(),
                t.speaker.as_label(),
                t.text
            )
        }
        AppEvent::Output(o) => {
            // The block rides on the same line: the reason is the first
            // thing the operator sees when the room went silent.
            let blocked = match o.blocked {
                Some(reason) => format!(" [blocked={}] ", reason.as_label()),
                None => String::new(),
            };
            format!(
                "[chunk {}][output {} {}->{}]{} {}",
                o.chunk_index,
                o.kind.as_label(),
                o.source_language,
                o.target_language,
                blocked,
                o.text
            )
        }
        AppEvent::Speech(s) => {
            format!(
                "[chunk {}][speech {} {}ms] {}",
                s.chunk_index, s.language, s.duration_ms, s.text
            )
        }
        AppEvent::Error(e) => {
            format!("[error] {}", e.message)
        }
    }
}

/// Who spoke a transcript line.
///
/// `You` is the local microphone. `Remote` is system audio, the other
/// side of a call. [`TranscriptSpeaker::as_label`] is the word a notes
/// line prints. [`TranscriptSpeaker::from_audio_source`] maps a single
/// capture side. `AudioSource::Both` is a session mode, not a side, and
/// maps to nothing so an utterance cannot store it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum TranscriptSpeaker {
    /// The local participant.
    #[default]
    You,
    /// The far side.
    Remote,
}

impl TranscriptSpeaker {
    /// `"You"` or `"Remote"`, the same spelling serde writes.
    pub fn as_label(self) -> &'static str {
        match self {
            Self::You => "You",
            Self::Remote => "Remote",
        }
    }

    /// Microphone audio is the host. System audio is the other party.
    ///
    /// `Both` is how a session captures, not which side spoke. Callers
    /// pass the side that produced the samples.
    pub fn from_audio_source(source: AudioSource) -> Option<Self> {
        match source {
            AudioSource::Mic => Some(Self::You),
            AudioSource::System => Some(Self::Remote),
            AudioSource::Both => None,
        }
    }
}

/// Per-chunk transcript event emitted after the active
/// `Transcriber` produced a transcript.
///
/// Today `AppService::run_mock_text_flow` synthesises one of
/// these per non-empty call; the live capture pipeline emits one
/// per detected utterance.
///
/// `source` and `speaker` default when a payload omits them: the
/// microphone and `You`, the same default [`AudioSource`] already
/// has. Live construction sets both from the capture source, so a
/// system-audio line is `Remote` rather than the default.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AppTranscriptEvent {
    /// 1-based chunk index inside the current capture window.
    /// Today fixed at `1` for synthetic flows.
    pub chunk_index: usize,
    /// Recognised text. Verbatim for the mock; model-decoded
    /// for real impls.
    pub text: String,
    /// Stable provider identifier (e.g. `"mock-local"`,
    /// `"local-whisper"`). Stored as owned `String` so future
    /// runtime-configured providers (custom URLs, dynamic
    /// binary paths) can flow through without `'static`
    /// coupling.
    pub provider: String,
    /// `true` for terminal outputs of a chunk. Real streaming
    /// impls may additionally yield `is_final = false` partials
    /// while the chunk is still being decoded.
    pub is_final: bool,
    /// Length of the audio this transcript came from, in
    /// milliseconds. `0` for synthetic flows that never captured
    /// audio. The transcript history shows it so a reader can tell a
    /// clipped word from a full sentence.
    pub duration_ms: u64,
    /// Capture device this line came from. Missing on an older
    /// payload, which loads as [`AudioSource::Mic`].
    #[serde(default)]
    pub source: AudioSource,
    /// Who spoke, derived from [`source`](Self::source) when the
    /// event is built. Missing on an older payload, which loads as
    /// [`TranscriptSpeaker::You`].
    #[serde(default)]
    pub speaker: TranscriptSpeaker,
}

/// Per-call output event emitted after a successful
/// [`crate::processor::Processor::process`] roundtrip.
///
/// Carries [`OutputKind`] so the event layer never has to infer which mode
/// produced the line from the language pair or from config that may have
/// changed since.
#[derive(Debug, Clone, PartialEq)]
pub struct AppOutputEvent {
    pub chunk_index: usize,
    /// Which mode produced this line (`translate` or `respond`).
    pub kind: OutputKind,
    pub source_text: String,
    /// Rendered output (was `translated_text`).
    pub text: String,
    pub source_language: String,
    pub target_language: String,
    pub is_final: bool,
    /// Why the reply must not be spoken, from the respond-mode safety
    /// layers; `None` for a translated line. The event is emitted either
    /// way so the operator sees exactly what stayed silent.
    pub blocked: Option<BlockReason>,
}

/// Per-utterance speech event emitted after the [`crate::synthesis::Synthesizer`]
/// rendered the text the [`crate::audio::player::Player`] was asked to speak.
///
/// The runner emits this only when synthesis returned `Some`: a
/// `None` synthesis is "nothing to say" and produces no event, so the
/// stream does not fill with zero-length speech lines.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSpeechEvent {
    /// 1-based chunk index matching the transcript / translation that
    /// produced this line.
    pub chunk_index: usize,
    /// The text that was synthesized (rendered output, not the source
    /// transcript).
    pub text: String,
    /// Language the text was spoken in.
    pub language: String,
    /// Rendered length of the audio, in milliseconds, as reported by
    /// [`crate::synthesis::chunk_duration_ms`].
    pub duration_ms: u64,
    /// `true` for terminal outputs of an utterance. Real streaming
    /// providers may emit partials with `is_final = false` first.
    pub is_final: bool,
}

/// Generic error event surfaced when the orchestration layer
/// cannot continue without intervention.
///
/// Today the only emitter is the future CLI / UI layer; the
/// runtime config validator returns `Result<(), String>` rather
/// than emit `AppErrorEvent`. The single `message` field keeps
/// the event shape minimal; a future `AppErrorKind` enum is
/// deliberately out of scope until a second error path lands.
#[derive(Debug, Clone, PartialEq)]
pub struct AppErrorEvent {
    pub message: String,
}

/// Canonical app-facing event stream item.
///
/// `AppState`'s mutators return a single [`AppEvent`] per call;
/// `AppService` returns `Vec<AppEvent>` so a multi-step
/// operation (`run_mock_text_flow`) can emit a transcript and an
/// output (or speech) event from one invocation.
#[derive(Debug, Clone, PartialEq)]
pub enum AppEvent {
    StatusChanged(AppStatus),
    Transcript(AppTranscriptEvent),
    Output(AppOutputEvent),
    Speech(AppSpeechEvent),
    Error(AppErrorEvent),
}

// ===== Unit tests ========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::config::AudioSource;

    // ---- status_label / AppStatus::as_label ---------------------------

    #[test]
    fn idle_label() {
        assert_eq!(status_label(AppStatus::Idle), "Idle");
        assert_eq!(AppStatus::Idle.as_label(), "Idle");
    }

    #[test]
    fn listening_label() {
        assert_eq!(status_label(AppStatus::Listening), "Listening");
        assert_eq!(AppStatus::Listening.as_label(), "Listening");
    }

    #[test]
    fn stopped_label() {
        assert_eq!(status_label(AppStatus::Stopped), "Stopped");
        assert_eq!(AppStatus::Stopped.as_label(), "Stopped");
    }

    #[test]
    fn error_label() {
        assert_eq!(status_label(AppStatus::Error), "Error");
        assert_eq!(AppStatus::Error.as_label(), "Error");
    }

    // ---- is_terminal_status -------------------------------------------

    #[test]
    fn idle_is_not_terminal() {
        assert!(!is_terminal_status(AppStatus::Idle));
    }

    #[test]
    fn listening_is_not_terminal() {
        assert!(!is_terminal_status(AppStatus::Listening));
    }

    #[test]
    fn stopped_is_terminal() {
        assert!(is_terminal_status(AppStatus::Stopped));
    }

    #[test]
    fn error_is_terminal() {
        assert!(is_terminal_status(AppStatus::Error));
    }

    // ---- PartialEq for event structs ----------------------------------

    #[test]
    fn transcript_events_are_comparable() {
        let a = AppTranscriptEvent {
            chunk_index: 1,
            text: "hello".to_string(),
            provider: "mock-local".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        };
        let b = AppTranscriptEvent {
            chunk_index: 1,
            text: "hello".to_string(),
            provider: "mock-local".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        };
        let c = AppTranscriptEvent {
            chunk_index: 1,
            text: "hello".to_string(),
            provider: "local-whisper".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        };
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn translation_events_are_comparable() {
        let a = AppOutputEvent {
            chunk_index: 1,
            kind: OutputKind::Translate,
            source_text: "hello".to_string(),
            text: "[mock es] mock translation: \"hello\"".to_string(),
            source_language: "en".to_string(),
            target_language: "es".to_string(),
            is_final: true,
            blocked: None,
        };
        let b = a.clone();
        let mut c = a.clone();
        c.target_language = "fr".to_string();
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn error_events_are_comparable() {
        let a = AppErrorEvent {
            message: "boom".to_string(),
        };
        let b = AppErrorEvent {
            message: "boom".to_string(),
        };
        let c = AppErrorEvent {
            message: "different".to_string(),
        };
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn app_event_variants_are_distinct() {
        // Two AppEvent values built from different variants must
        // not compare equal even if their inner payloads were
        // miraculously identical; the variant tag is part of
        // equality.
        let status = AppEvent::StatusChanged(AppStatus::Idle);
        let error = AppEvent::Error(AppErrorEvent {
            message: "x".to_string(),
        });
        assert_ne!(status, error);

        let transcript = AppEvent::Transcript(AppTranscriptEvent {
            chunk_index: 1,
            text: "x".to_string(),
            provider: "p".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        });
        let translation = AppEvent::Output(AppOutputEvent {
            chunk_index: 1,
            kind: OutputKind::Translate,
            source_text: "x".to_string(),
            text: "y".to_string(),
            source_language: "en".to_string(),
            target_language: "es".to_string(),
            is_final: true,
            blocked: None,
        });
        assert_ne!(transcript, translation);
    }

    // ---- app_event_kind -----------------------------------------------

    #[test]
    fn app_event_kind_status() {
        let e = AppEvent::StatusChanged(AppStatus::Listening);
        assert_eq!(app_event_kind(&e), "status");
    }

    #[test]
    fn app_event_kind_transcript() {
        let e = AppEvent::Transcript(AppTranscriptEvent {
            chunk_index: 1,
            text: "hi".to_string(),
            provider: "p".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        });
        assert_eq!(app_event_kind(&e), "transcript");
    }

    #[test]
    fn app_event_kind_translation() {
        let e = AppEvent::Output(AppOutputEvent {
            chunk_index: 1,
            kind: OutputKind::Translate,
            source_text: "hi".to_string(),
            text: "hola".to_string(),
            source_language: "en".to_string(),
            target_language: "es".to_string(),
            is_final: true,
            blocked: None,
        });
        assert_eq!(app_event_kind(&e), "output");
    }

    #[test]
    fn app_event_kind_error() {
        let e = AppEvent::Error(AppErrorEvent {
            message: "boom".to_string(),
        });
        assert_eq!(app_event_kind(&e), "error");
    }

    // ---- format_app_event_for_console ---------------------------------

    #[test]
    fn format_status_event_is_readable() {
        let e = AppEvent::StatusChanged(AppStatus::Listening);
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("listening"),
            "status event should contain 'listening', got: {s}"
        );
    }

    #[test]
    fn format_transcript_event_includes_chunk_index() {
        let e = AppEvent::Transcript(AppTranscriptEvent {
            chunk_index: 3,
            text: "hello".to_string(),
            provider: "mock-local".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("chunk 3"),
            "transcript event should include chunk index, got: {s}"
        );
    }

    #[test]
    fn format_transcript_event_includes_provider() {
        let e = AppEvent::Transcript(AppTranscriptEvent {
            chunk_index: 1,
            text: "hi".to_string(),
            provider: "local-whisper".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("local-whisper"),
            "transcript event should include provider, got: {s}"
        );
    }

    #[test]
    fn format_transcript_event_includes_text() {
        let e = AppEvent::Transcript(AppTranscriptEvent {
            chunk_index: 1,
            text: "hello world".to_string(),
            provider: "p".to_string(),
            is_final: true,
            duration_ms: 1_200,
            source: AudioSource::Mic,
            speaker: TranscriptSpeaker::You,
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("hello world"),
            "transcript event should include text, got: {s}"
        );
    }

    #[test]
    fn format_translation_event_includes_languages() {
        let e = AppEvent::Output(AppOutputEvent {
            chunk_index: 2,
            kind: OutputKind::Translate,
            source_text: "hello".to_string(),
            text: "hola".to_string(),
            source_language: "en".to_string(),
            target_language: "es".to_string(),
            is_final: true,
            blocked: None,
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("en->es"),
            "translation event should include language pair, got: {s}"
        );
    }

    #[test]
    fn format_translation_event_includes_text() {
        let e = AppEvent::Output(AppOutputEvent {
            chunk_index: 1,
            kind: OutputKind::Translate,
            source_text: "hello".to_string(),
            text: "[mock es] mock translation: \"hello\"".to_string(),
            source_language: "en".to_string(),
            target_language: "es".to_string(),
            is_final: true,
            blocked: None,
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("mock translation"),
            "translation event should include translated text, got: {s}"
        );
    }

    // ---- Speech -------------------------------------------------------

    #[test]
    fn speech_events_are_comparable() {
        let a = AppSpeechEvent {
            chunk_index: 1,
            text: "hola".to_string(),
            language: "es".to_string(),
            duration_ms: 1_240,
            is_final: true,
        };
        let b = a.clone();
        let mut c = a.clone();
        c.duration_ms = 60;
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn app_event_kind_speech() {
        let e = AppEvent::Speech(AppSpeechEvent {
            chunk_index: 1,
            text: "hola".to_string(),
            language: "es".to_string(),
            duration_ms: 60,
            is_final: true,
        });
        assert_eq!(app_event_kind(&e), "speech");
    }

    #[test]
    fn format_speech_event_includes_language_and_duration() {
        let e = AppEvent::Speech(AppSpeechEvent {
            chunk_index: 3,
            text: "hola".to_string(),
            language: "es".to_string(),
            duration_ms: 1_240,
            is_final: true,
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("chunk 3"),
            "speech event should include chunk index, got: {s}"
        );
        assert!(
            s.contains("speech es 1240ms"),
            "speech event should include language and duration, got: {s}"
        );
        assert!(
            s.contains("hola"),
            "speech event should include the spoken text, got: {s}"
        );
    }

    #[test]
    fn format_error_event_includes_message() {
        let e = AppEvent::Error(AppErrorEvent {
            message: "connection refused".to_string(),
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("connection refused"),
            "error event should include message, got: {s}"
        );
    }

    // ---- source / speaker ---------------------------------------------

    #[test]
    fn mic_maps_to_you_and_system_maps_to_remote() {
        assert_eq!(
            TranscriptSpeaker::from_audio_source(AudioSource::Mic),
            Some(TranscriptSpeaker::You)
        );
        assert_eq!(
            TranscriptSpeaker::from_audio_source(AudioSource::System),
            Some(TranscriptSpeaker::Remote)
        );
        assert_eq!(
            TranscriptSpeaker::from_audio_source(AudioSource::Both),
            None,
            "a both session stores each side, not Both"
        );
    }

    #[test]
    fn speaker_label_matches_the_wire_form() {
        for speaker in [TranscriptSpeaker::You, TranscriptSpeaker::Remote] {
            let json = serde_json::to_string(&speaker).expect("speaker serializes");
            assert_eq!(json, format!("\"{}\"", speaker.as_label()));
        }
    }

    #[test]
    fn format_transcript_event_includes_source_and_speaker() {
        let e = AppEvent::Transcript(AppTranscriptEvent {
            chunk_index: 1,
            text: "hello".to_string(),
            provider: "mock-local".to_string(),
            is_final: true,
            duration_ms: 1_000,
            source: AudioSource::System,
            speaker: TranscriptSpeaker::Remote,
        });
        let s = format_app_event_for_console(&e);
        assert!(
            s.contains("[source=system]"),
            "transcript line should name the capture source, got: {s}"
        );
        assert!(
            s.contains("[speaker=Remote]"),
            "transcript line should name the speaker, got: {s}"
        );
    }

    #[test]
    fn transcript_event_round_trips_system_audio_as_remote() {
        let event = AppTranscriptEvent {
            chunk_index: 4,
            text: "over there".to_string(),
            provider: "mock-local".to_string(),
            is_final: true,
            duration_ms: 800,
            source: AudioSource::System,
            speaker: TranscriptSpeaker::Remote,
        };
        let json = serde_json::to_string(&event).expect("serializes");
        assert!(json.contains(r#""source":"system""#), "{json}");
        assert!(json.contains(r#""speaker":"Remote""#), "{json}");
        let back: AppTranscriptEvent = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back, event);
    }

    #[test]
    fn transcript_event_without_source_or_speaker_defaults_to_the_host() {
        // A payload from before attribution existed. Both fields load as
        // the microphone / You, which is what that session captured.
        let old = r#"{"chunk_index":1,"text":"hello","provider":"mock-local","is_final":true,"duration_ms":1200}"#;
        let event: AppTranscriptEvent = serde_json::from_str(old).expect("old payload");
        assert_eq!(event.chunk_index, 1);
        assert_eq!(event.text, "hello");
        assert_eq!(event.provider, "mock-local");
        assert!(event.is_final);
        assert_eq!(event.duration_ms, 1_200);
        assert_eq!(event.source, AudioSource::Mic);
        assert_eq!(event.speaker, TranscriptSpeaker::You);
    }

    #[test]
    fn transcript_event_keeps_a_source_when_the_speaker_field_is_absent() {
        // Defaults are independent. Live construction always sets both;
        // a hand-edited payload that names only the source does not
        // recompute the speaker.
        let json = r#"{"chunk_index":1,"text":"hello","provider":"mock-local","is_final":true,"duration_ms":1200,"source":"system"}"#;
        let event: AppTranscriptEvent = serde_json::from_str(json).expect("partial payload");
        assert_eq!(event.source, AudioSource::System);
        assert_eq!(event.speaker, TranscriptSpeaker::You);
    }
}
