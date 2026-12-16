//! Pure event-construction helpers for live-capture pipelines.
//!
//! Each function accepts the raw data produced by a live capture stage
//! and returns a typed [`crate::app::events::AppEvent`]. Pipelines
//! call these builders instead of constructing events by hand so the
//! field shapes stay consistent across CLI, Tauri, and future
//! consumers.
//!
//! All helpers are pure (no I/O, no CPAL, no network) and
//! unit-testable in isolation.

use crate::app::config::AudioSource;
use crate::app::events::{
    AppErrorEvent, AppEvent, AppOutputEvent, AppSpeechEvent, AppTranscriptEvent, TranscriptSpeaker,
};
use crate::processor::processor::Output;

/// Build an [`AppEvent::Transcript`] from the raw fields.
///
/// # Arguments
///
/// * `chunk_index` — 1-based index of the chunk in the capture window.
/// * `text` — recognised transcript text.
/// * `provider` — stable provider identifier (e.g. `"mock-local"`).
/// * `is_final` — `true` for terminal outputs of a chunk.
/// * `duration_ms` — length of the captured audio in milliseconds;
///   `0` when the flow is synthetic and no audio was captured.
/// * `source` — capture side this line came from (`Mic` or `System`).
///   The speaker is derived from it (`Mic` → `You`, `System` → `Remote`).
///   `Both` is a session mode. It is not a side, so this returns `Err`
///   instead of building an event.
pub fn build_transcript_event(
    chunk_index: usize,
    text: String,
    provider: String,
    is_final: bool,
    duration_ms: u64,
    source: AudioSource,
) -> Result<AppEvent, &'static str> {
    let Some(speaker) = TranscriptSpeaker::from_audio_source(source) else {
        return Err("an utterance source must be mic or system, not both");
    };
    Ok(AppEvent::Transcript(AppTranscriptEvent {
        chunk_index,
        text,
        provider,
        is_final,
        duration_ms,
        source,
        speaker,
    }))
}

/// Build an [`AppEvent::Output`] from the raw fields.
///
/// # Arguments
///
/// * `chunk_index` — 1-based index matching the source transcript.
/// * `kind` — which mode produced the line (`translate` / `respond`).
/// * `source_text` — original transcript text.
/// * `text` — rendered output.
/// * `source_language` — BCP-47-ish source code (e.g. `"en"`).
/// * `target_language` — BCP-47-ish output code (e.g. `"es"`).
/// * `is_final` — `true` for terminal outputs of a call.
pub fn build_output_event(chunk_index: usize, output: &Output) -> AppEvent {
    AppEvent::Output(AppOutputEvent {
        chunk_index,
        kind: output.kind,
        source_text: output.source_text.clone(),
        text: output.text.clone(),
        source_language: output.source_language.clone(),
        target_language: output.target_language.clone(),
        is_final: output.is_final,
        blocked: output.blocked,
    })
}

/// Build an [`AppEvent::Speech`] from the raw fields.
///
/// # Arguments
///
/// * `chunk_index` — 1-based index matching the transcript that
///   produced this utterance.
/// * `text` — the text that was synthesized.
/// * `language` — language the text was spoken in.
/// * `duration_ms` — rendered audio length, from
///   [`crate::synthesis::chunk_duration_ms`].
/// * `is_final` — `true` for terminal outputs of an utterance.
pub fn build_speech_event(
    chunk_index: usize,
    text: String,
    language: String,
    duration_ms: u64,
    is_final: bool,
) -> AppEvent {
    AppEvent::Speech(AppSpeechEvent {
        chunk_index,
        text,
        language,
        duration_ms,
        is_final,
    })
}

/// Build an [`AppEvent::Error`] from an error message.
pub fn build_error_event(message: impl Into<String>) -> AppEvent {
    AppEvent::Error(AppErrorEvent {
        message: message.into(),
    })
}

// ===== Unit tests ========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::config::AudioSource;
    use crate::app::events::TranscriptSpeaker;
    use crate::processor::processor::{BlockReason, OutputKind};

    // ---- build_transcript_event ----------------------------------------

    #[test]
    fn build_transcript_event_creates_transcript_variant() {
        let e = build_transcript_event(
            1,
            "hello".to_string(),
            "mock-local".to_string(),
            true,
            0,
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side");
        assert!(matches!(e, AppEvent::Transcript(_)));
    }

    #[test]
    fn transcript_event_includes_chunk_index() {
        let e = build_transcript_event(
            7,
            "hi".to_string(),
            "p".to_string(),
            true,
            1_500,
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side");
        if let AppEvent::Transcript(t) = &e {
            assert_eq!(t.chunk_index, 7);
        } else {
            panic!("expected Transcript, got {e:?}");
        }
    }

    #[test]
    fn transcript_event_includes_provider() {
        let e = build_transcript_event(
            1,
            "hi".to_string(),
            "local-whisper".to_string(),
            true,
            2_000,
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side");
        if let AppEvent::Transcript(t) = &e {
            assert_eq!(t.provider, "local-whisper");
        } else {
            panic!("expected Transcript, got {e:?}");
        }
    }

    #[test]
    fn transcript_event_includes_final_flag() {
        let e = build_transcript_event(
            1,
            "hi".to_string(),
            "p".to_string(),
            false,
            0,
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side");
        if let AppEvent::Transcript(t) = &e {
            assert!(!t.is_final);
        } else {
            panic!("expected Transcript, got {e:?}");
        }
    }

    #[test]
    fn transcript_event_carries_captured_audio_duration() {
        let e = build_transcript_event(
            1,
            "hi".to_string(),
            "p".to_string(),
            true,
            4_320,
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side");
        if let AppEvent::Transcript(t) = &e {
            assert_eq!(t.duration_ms, 4_320);
        } else {
            panic!("expected Transcript, got {e:?}");
        }
    }

    #[test]
    fn transcript_event_derives_the_speaker_from_the_capture_source() {
        let mic = build_transcript_event(
            1,
            "hi".to_string(),
            "p".to_string(),
            true,
            0,
            AudioSource::Mic,
        )
        .expect("the microphone is a capture side");
        let system = build_transcript_event(
            1,
            "hi".to_string(),
            "p".to_string(),
            true,
            0,
            AudioSource::System,
        )
        .expect("system audio is a capture side");
        match mic {
            AppEvent::Transcript(t) => {
                assert_eq!(t.source, AudioSource::Mic);
                assert_eq!(t.speaker, TranscriptSpeaker::You);
            }
            other => panic!("expected Transcript, got {other:?}"),
        }
        let rejected = build_transcript_event(
            1,
            "hi".to_string(),
            "p".to_string(),
            true,
            0,
            AudioSource::Both,
        );
        assert_eq!(
            rejected,
            Err("an utterance source must be mic or system, not both")
        );
        match system {
            AppEvent::Transcript(t) => {
                assert_eq!(t.source, AudioSource::System);
                assert_eq!(t.speaker, TranscriptSpeaker::Remote);
            }
            other => panic!("expected Transcript, got {other:?}"),
        }
    }

    // ---- build_output_event ---------------------------------------

    fn translate_output() -> Output {
        Output {
            kind: OutputKind::Translate,
            source_text: "hello".to_string(),
            text: "hola".to_string(),
            source_language: "en".to_string(),
            target_language: "fr".to_string(),
            is_final: true,
            blocked: None,
        }
    }

    #[test]
    fn build_output_event_creates_translation_variant() {
        let e = build_output_event(1, &translate_output());
        assert!(matches!(e, AppEvent::Output(_)));
    }

    #[test]
    fn translation_event_includes_languages() {
        let e = build_output_event(2, &translate_output());
        if let AppEvent::Output(t) = &e {
            assert_eq!(t.source_language, "en");
            assert_eq!(t.target_language, "fr");
        } else {
            panic!("expected Output, got {e:?}");
        }
    }

    #[test]
    fn output_event_carries_the_block_reasons() {
        let output = Output {
            blocked: Some(BlockReason::Commitment),
            ..translate_output()
        };
        let e = build_output_event(3, &output);
        if let AppEvent::Output(t) = &e {
            assert_eq!(t.blocked, Some(BlockReason::Commitment));
        } else {
            panic!("expected Output, got {e:?}");
        }
    }

    // ---- build_speech_event --------------------------------------------

    #[test]
    fn build_speech_event_creates_speech_variant() {
        let e = build_speech_event(1, "hola".to_string(), "es".to_string(), 1_240, true);
        assert!(matches!(e, AppEvent::Speech(_)));
    }

    #[test]
    fn speech_event_maps_every_field() {
        let e = build_speech_event(4, "hola".to_string(), "es".to_string(), 960, false);
        match &e {
            AppEvent::Speech(s) => {
                assert_eq!(s.chunk_index, 4);
                assert_eq!(s.text, "hola");
                assert_eq!(s.language, "es");
                assert_eq!(s.duration_ms, 960);
                assert!(!s.is_final);
            }
            other => panic!("expected Speech, got {other:?}"),
        }
    }

    // ---- build_error_event ---------------------------------------------

    #[test]
    fn build_error_event_creates_error_variant() {
        let e = build_error_event("something went wrong");
        assert!(matches!(e, AppEvent::Error(_)));
        if let AppEvent::Error(err) = &e {
            assert_eq!(err.message, "something went wrong");
        } else {
            panic!("expected Error, got {e:?}");
        }
    }
}
