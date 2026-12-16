//! Local faster-whisper HTTP client + pure helpers.
//!
//! [`LocalWhisperClient`] POSTs a WAV file to the OpenAI-compatible
//! `/v1/audio/transcriptions` endpoint exposed by a self-hosted
//! [`fedirz/faster-whisper-server`] (or any same-shape HTTP server:
//! `whisper.cpp --openai-api`, OpenAI's own cloud API, etc.).
//!
//! This module is the **first real local transcription provider** in
//! the crate; future providers (`whisper.cpp` binary, cloud APIs,
//! etc.) implement [`crate::transcription::LocalTranscriptionProvider`]
//! and can be swapped in without changing CLI callers.
//!
//! [`fedirz/faster-whisper-server`]: https://github.com/fedirz/faster-whisper-server

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use crate::config;
use crate::http_body::read_capped_body;

/// OpenAI-compatible transcription endpoint suffix. Server base URL
/// + this string is what [`build_transcription_url`] joins.
const TRANSCRIPTION_PATH: &str = "/v1/audio/transcriptions";

/// Largest response body accepted, in bytes.
///
/// One utterance's transcript is a few KB. The cap stops a broken
/// server or a proxy error page from buffering megabytes in the capture
/// thread; the response is refused, not parsed. Matches the LLM client's
/// [`crate::processor::llm::MAX_RESPONSE_BYTES`].
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Pure helper: build the canonical transcription URL from a server
/// base. Trims any number of trailing `/` so the result never
/// contains `//`, regardless of how the caller stored the base URL.
///
/// Used by [`LocalWhisperClient::transcribe_wav_file`] internally;
/// exposed publicly so future providers (or CLI diagnostics) can
/// reuse the same URL shape.
pub fn build_transcription_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    format!("{}{}", trimmed, TRANSCRIPTION_PATH)
}

/// Pure helper: extract the `text` field from an OpenAI-style
/// transcription response. Returns an error if `text` is missing or
/// not a JSON string; an empty string is a *valid* transcript
/// (silence-only chunk), not an error.
pub fn extract_text_from_response_json(json: &serde_json::Value) -> Result<String> {
    match json.get("text") {
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(anyhow!(
            "response JSON has a 'text' field but it is not a string"
        )),
        None => Err(anyhow!(
            "response JSON is missing the required 'text' field"
        )),
    }
}

/// Pure helper: how long one transcription request may take for an
/// utterance of `audio_ms` milliseconds.
///
/// The documented CPU model runs at most
/// [`config::LOCAL_WHISPER_CPU_SPEED_FACTOR`] times realtime. The
/// margin covers the WAV upload, a cold model, and response formatting.
/// A 15 s utterance therefore allows 105 s and a 60 s utterance allows
/// 330 s, instead of reqwest's 30 s default.
pub fn transcription_timeout_for_utterance(audio_ms: u64) -> Duration {
    Duration::from_millis(audio_ms) * config::LOCAL_WHISPER_CPU_SPEED_FACTOR
        + Duration::from_secs(config::LOCAL_WHISPER_TIMEOUT_MARGIN_SECS)
}

/// Read a WAV file's duration in milliseconds from its header.
///
/// The [`LocalWhisperClient`] derives each request's timeout from the
/// audio it is about to upload, so a long file gets a longer deadline
/// than a short live utterance.
fn wav_duration_ms(path: &Path) -> Result<u64> {
    let reader = hound::WavReader::open(path)
        .with_context(|| format!("opening WAV file {}", path.display()))?;
    let sample_rate = reader.spec().sample_rate;
    if sample_rate == 0 {
        return Err(anyhow!(
            "WAV file has a zero sample rate: {}",
            path.display()
        ));
    }
    Ok(u64::from(reader.duration()) * 1_000 / u64::from(sample_rate))
}

/// First local transcription provider in this crate.
///
/// Talks to a self-hosted faster-whisper (or compatible) HTTP server
/// exposing the OpenAI `/v1/audio/transcriptions` endpoint.
///
/// Implements [`crate::transcription::LocalTranscriptionProvider`] so
/// future providers (`whisper.cpp` binary, cloud APIs, etc.) can be
/// substituted at the call site without altering CLI code.
///
/// The three configuration fields are `pub` so the CLI can print them
/// as diagnostics without going through getters; the constructor
/// [`LocalWhisperClient::new`] is the recommended entry point and
/// matches the field-for-field parameters of
/// [`crate::config::LOCAL_WHISPER_*`]. The HTTP client is private and
/// built once per provider. Calls made in the same process can reuse
/// connections; cancellable live requests each use a separate worker.
pub struct LocalWhisperClient {
    /// Base URL of the local server, e.g. `http://localhost:8000`.
    /// Must **not** include the `/v1/audio/transcriptions` suffix;
    /// [`build_transcription_url`] appends it.
    pub base_url: String,
    /// faster-whisper model id passed as the multipart `model`
    /// field. Valid IDs: `tiny`, `base`, `small`, `medium`,
    /// `large-v2`, `large-v3`. Must match the value the server is
    /// configured to load (see `WHISPER_MODEL` in
    /// `docker/faster-whisper/docker-compose.yml`).
    pub model: String,
    /// Optional BCP-47-ish language code (e.g. `en`, `es`). `Some`
    /// adds a `language` form field; `None` omits it so the server
    /// runs auto-detection.
    pub language: Option<String>,
    /// Reused across [`LocalWhisperClient::transcribe_wav_file`] calls so
    /// a long session keeps its connections alive.
    client: reqwest::blocking::Client,
}

impl LocalWhisperClient {
    /// Construct from `(base_url, model, language)`. The `Option`
    /// dimension lets callers skip the language form field for
    /// auto-detection when desired.
    ///
    /// Fallible because the HTTP client is built here, once per
    /// provider. Nothing is sent over the network: a missing Docker
    /// container is still a `transcribe_wav_file` error, not a
    /// construction one.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        language: Option<String>,
    ) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .build()
            .context("building the faster-whisper HTTP client")?;
        Ok(Self {
            base_url: base_url.into(),
            model: model.into(),
            language,
            client,
        })
    }

    /// POST a WAV file on disk to `/v1/audio/transcriptions` and
    /// return the plaintext transcript.
    ///
    /// Error surfaces:
    ///
    /// * File missing on disk → `WAV file does not exist: <path>`
    /// * Connection refused / DNS failure → wrapped error mentioning
    ///   the local URL and pointing at the compose file
    /// * Request slower than the derived timeout → error naming the
    ///   deadline and the audio length it covers
    /// * HTTP non-2xx → `server returned status <code>: <body>`
    /// * JSON missing/non-string `text` → see
    ///   [`extract_text_from_response_json`]
    pub fn transcribe_wav_file(&self, file_path: &str) -> Result<String> {
        let path = Path::new(file_path);
        if !path.is_file() {
            return Err(anyhow!("WAV file does not exist: {}", file_path));
        }

        let audio_ms = wav_duration_ms(path)?;
        let timeout = transcription_timeout_for_utterance(audio_ms);
        let url = build_transcription_url(&self.base_url);
        let json = self.post_multipart(&url, path, timeout, audio_ms)?;
        extract_text_from_response_json(&json)
            .with_context(|| format!("parsing 'text' from response of {}", url))
    }

    /// Build the multipart body and POST it. Factored out so
    /// [`transcribe_wav_file`] stays small and the multipart payload
    /// shape is documented in one place.
    fn post_multipart(
        &self,
        url: &str,
        path: &Path,
        timeout: Duration,
        audio_ms: u64,
    ) -> Result<serde_json::Value> {
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "audio.wav".to_string());

        let file_part = reqwest::blocking::multipart::Part::file(path)
            .with_context(|| format!("opening WAV file for upload: {}", path.display()))?
            .file_name(file_name)
            .mime_str("audio/wav")
            .context("setting audio/wav mime on multipart file part")?;

        let mut form = reqwest::blocking::multipart::Form::new()
            .part("file", file_part)
            .text("model", self.model.clone());

        if let Some(lang) = &self.language {
            form = form.text("language", lang.clone());
        }

        // A streamed multipart body is sent on a rendezvous channel, and
        // the blocking client waits for that send before it reads the
        // response. Connection refused drops the channel first, so
        // `send` returns a body disconnect (`is_connect()` is false) and
        // the Docker hint is skipped. Bytes have no channel, so the
        // connect error is the one `execute` returns. The client itself
        // is the one built in `new`, reused across requests.
        let mut request = self
            .client
            .post(url)
            .timeout(timeout)
            .multipart(form)
            .build()
            .context("building local transcription request")?;
        if let Some(body) = request.body_mut().as_mut() {
            body.buffer().context("buffering multipart upload")?;
        }

        let response = self
            .client
            .execute(request)
            .map_err(|err| whisper_request_error(err, url, timeout, audio_ms))?;

        let status = response.status();
        let body = read_capped_body(response, MAX_RESPONSE_BYTES);
        if !status.is_success() {
            // A failed status is the actionable fact, and the Tauri error
            // classifier keys on "returned status". Keep it even when the
            // error body itself is unreadable or over the cap.
            let detail = match &body {
                Ok(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                Err(err) => format!("<unreadable response body: {err}>"),
            };
            return Err(anyhow!(
                "local faster-whisper server at {} returned status {}: {}",
                url,
                status,
                detail
            ));
        }
        // The request timeout also covers the body read, so a stalled
        // body reports the same deadline message as a stalled head.
        let body = body.map_err(|err| {
            let timed_out = err.chain().any(|cause| {
                cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    io.kind() == std::io::ErrorKind::TimedOut
                        || io
                            .get_ref()
                            .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
                            .is_some_and(reqwest::Error::is_timeout)
                })
            });
            if timed_out {
                request_timeout_error(url, "did not finish the response body", timeout, audio_ms)
            } else {
                err.context(format!("reading response body from {url}"))
            }
        })?;

        serde_json::from_slice(&body).with_context(|| format!("parsing JSON response from {}", url))
    }
}

fn whisper_request_error(
    err: reqwest::Error,
    url: &str,
    timeout: Duration,
    audio_ms: u64,
) -> anyhow::Error {
    if err.is_timeout() {
        request_timeout_error(url, "did not answer", timeout, audio_ms)
    } else if err.is_connect() {
        anyhow::Error::new(err).context(format!(
            "sending POST request to local faster-whisper server at {url} \
             — is the Docker container running? \
             (try: docker compose -f docker/faster-whisper/docker-compose.yml up)"
        ))
    } else {
        anyhow::Error::new(err).context(format!("sending POST request to local server at {url}"))
    }
}

/// The timeout message for one stage of the request. `stage` names what
/// ran out of time, so a body stall is not reported as silence.
fn request_timeout_error(
    url: &str,
    stage: &str,
    timeout: Duration,
    audio_ms: u64,
) -> anyhow::Error {
    anyhow!(
        "local faster-whisper server at {} {} within {} s; \
         the deadline covers {} ms of audio at the documented {}x \
         worst-case CPU speed plus a {} s margin",
        url,
        stage,
        timeout.as_secs_f64(),
        audio_ms,
        config::LOCAL_WHISPER_CPU_SPEED_FACTOR,
        config::LOCAL_WHISPER_TIMEOUT_MARGIN_SECS,
    )
}

// ===== Trait binding =====================================================

impl crate::transcription::LocalTranscriptionProvider for LocalWhisperClient {
    fn name(&self) -> &'static str {
        "local-whisper (faster-whisper Docker HTTP, OpenAI-compatible)"
    }

    fn transcribe(
        &self,
        file_path: &str,
        stop: Option<&super::LiveStop<'_>>,
    ) -> Result<Option<String>> {
        // Live Stop kills the worker process, which closes the HTTP
        // connection. File transcription passes None and keeps the
        // audio-derived deadline in this process. The worker calls
        // `transcribe_wav_file`, so this arm does not recurse.
        match stop {
            Some(stop) => {
                super::whisper_worker::transcribe(stop.worker_exe, self, file_path, stop.signal)
            }
            None => self.transcribe_wav_file(file_path).map(Some),
        }
    }
}

// ===== Unit tests ========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};

    // ---- build_transcription_url --------------------------------------

    #[test]
    fn build_url_without_trailing_slash() {
        assert_eq!(
            build_transcription_url("http://localhost:8000"),
            "http://localhost:8000/v1/audio/transcriptions"
        );
    }

    #[test]
    fn build_url_with_single_trailing_slash() {
        assert_eq!(
            build_transcription_url("http://localhost:8000/"),
            "http://localhost:8000/v1/audio/transcriptions"
        );
    }

    #[test]
    fn build_url_strips_multiple_trailing_slashes() {
        // Defensive: even if a caller passes "http://localhost:8000///",
        // the result must not contain a doubled "//v1/..." path segment.
        assert_eq!(
            build_transcription_url("http://localhost:8000///"),
            "http://localhost:8000/v1/audio/transcriptions"
        );
    }

    // ---- extract_text_from_response_json ------------------------------

    #[test]
    fn extract_text_from_valid_json() {
        let v = json!({"text": "hello world"});
        assert_eq!(extract_text_from_response_json(&v).unwrap(), "hello world");
    }

    #[test]
    fn extract_text_empty_string_is_ok() {
        // An empty transcript is a *valid* transcript (silence-only
        // chunk); not an error.
        let v = json!({"text": ""});
        assert_eq!(extract_text_from_response_json(&v).unwrap(), "");
    }

    #[test]
    fn extract_text_missing_field_returns_error() {
        let v = json!({"other": "x"});
        let err = extract_text_from_response_json(&v).unwrap_err();
        assert!(
            err.to_string().contains("missing"),
            "error message should mention missing field, got: {}",
            err
        );
    }

    #[test]
    fn extract_text_non_string_returns_error() {
        let v = json!({"text": 42});
        let err = extract_text_from_response_json(&v).unwrap_err();
        assert!(
            err.to_string().contains("not a string"),
            "error message should mention non-string, got: {}",
            err
        );
    }

    #[test]
    fn extract_text_null_returns_error() {
        let v = json!({"text": null});
        let err = extract_text_from_response_json(&v).unwrap_err();
        assert!(
            err.to_string().contains("not a string"),
            "error message should mention non-string, got: {}",
            err
        );
    }

    // ---- wav_duration_ms / transcription_timeout_for_utterance --------

    fn stub_wav_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tardis_whisper_{tag}_{}.wav", std::process::id()))
    }

    fn write_test_wav(path: &std::path::Path, samples: u32) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create test WAV");
        for _ in 0..samples {
            writer.write_sample(0_i16).expect("write test sample");
        }
        writer.finalize().expect("finalize test WAV");
    }

    /// Write a minimal 44-byte WAV whose header claims a zero sample
    /// rate. `hound` cannot author one, and the guard exists for exactly
    /// this corrupt header.
    fn write_zero_rate_wav(path: &std::path::Path) {
        let mut header = Vec::with_capacity(44);
        header.extend_from_slice(b"RIFF");
        header.extend_from_slice(&36u32.to_le_bytes());
        header.extend_from_slice(b"WAVEfmt ");
        header.extend_from_slice(&16u32.to_le_bytes());
        header.extend_from_slice(&1u16.to_le_bytes()); // PCM
        header.extend_from_slice(&1u16.to_le_bytes()); // mono
        header.extend_from_slice(&0u32.to_le_bytes()); // sample rate
        header.extend_from_slice(&0u32.to_le_bytes()); // byte rate
        header.extend_from_slice(&2u16.to_le_bytes()); // block align
        header.extend_from_slice(&16u16.to_le_bytes()); // bits
        header.extend_from_slice(b"data");
        header.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(path, header).expect("write zero-rate WAV");
    }

    #[test]
    fn a_zero_sample_rate_header_is_refused_instead_of_divided_by() {
        let path = stub_wav_path("zero_rate");
        write_zero_rate_wav(&path);
        let err = wav_duration_ms(&path).expect_err("a zero sample rate must be refused");
        let _ = std::fs::remove_file(&path);
        assert!(
            err.to_string().contains("zero sample rate"),
            "error should name the corrupt header, got: {err}"
        );
    }

    #[test]
    fn wav_duration_reads_milliseconds_from_the_header() {
        let path = stub_wav_path("duration");
        for (samples, expected_ms) in [(8_000_u32, 1_000_u64), (4_000, 500)] {
            write_test_wav(&path, samples);
            assert_eq!(wav_duration_ms(&path).unwrap(), expected_ms);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn timeout_covers_a_fifteen_second_utterance() {
        // 15 s of audio at the documented worst case (5x realtime) plus
        // the margin, well past reqwest's 30 s default.
        assert_eq!(
            transcription_timeout_for_utterance(15_000),
            Duration::from_secs(15 * 5 + 30)
        );
    }

    #[test]
    fn timeout_covers_a_sixty_second_file() {
        assert_eq!(
            transcription_timeout_for_utterance(60_000),
            Duration::from_secs(60 * 5 + 30)
        );
    }

    #[test]
    fn timeout_scales_linearly_with_the_audio_length() {
        assert_eq!(
            transcription_timeout_for_utterance(2_000) - transcription_timeout_for_utterance(1_000),
            Duration::from_secs(5)
        );
    }

    // ---- delayed local server ----------------------------------------

    fn spawn_stalling_server(
        response: Option<Vec<u8>>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let address = listener.local_addr().expect("listener address");
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buffer = [0u8; 1024];
                        let _ = std::io::Read::read(&mut stream, &mut buffer);
                        if let Some(bytes) = response {
                            let _ = std::io::Write::write_all(&mut stream, &bytes);
                            let _ = std::io::Write::flush(&mut stream);
                        }
                        std::thread::sleep(Duration::from_millis(400));
                        return;
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
        });
        (address, server)
    }

    fn stub_upload_file(tag: &str) -> std::path::PathBuf {
        let path = stub_wav_path(tag);
        // The stalled-server tests call `post_multipart` directly, so the
        // bytes only need to exist for the multipart file part.
        std::fs::write(&path, b"RIFF").expect("write stub upload");
        path
    }

    #[test]
    fn a_stalled_local_server_hits_the_request_timeout() {
        let (address, server) = spawn_stalling_server(None);
        let path = stub_upload_file("stalled_head");
        let client = LocalWhisperClient::new(format!("http://{address}"), "base", None).unwrap();

        let started = std::time::Instant::now();
        let err = client
            .post_multipart(
                &build_transcription_url(&client.base_url),
                &path,
                Duration::from_millis(100),
                60_000,
            )
            .expect_err("a stalled server must produce a timeout error");
        let elapsed = started.elapsed();
        let _ = std::fs::remove_file(&path);

        assert!(
            elapsed < Duration::from_secs(2),
            "timeout should fire promptly, took {elapsed:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("did not answer within"),
            "error should name the timeout, got: {message}"
        );
        assert!(
            message.contains("60000 ms of audio"),
            "error should name the audio length, got: {message}"
        );
        server.join().expect("server thread");
    }

    #[test]
    fn a_stalled_response_body_hits_the_request_timeout() {
        // Headers arrive, then the body stops partway through. The
        // request timeout also covers the body read.
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"text\":".to_vec();
        let (address, server) = spawn_stalling_server(Some(response));
        let path = stub_upload_file("stalled_body");
        let client = LocalWhisperClient::new(format!("http://{address}"), "base", None).unwrap();

        let err = client
            .post_multipart(
                &build_transcription_url(&client.base_url),
                &path,
                Duration::from_millis(100),
                5_000,
            )
            .expect_err("a stalled body must produce a timeout error");
        let _ = std::fs::remove_file(&path);

        // The server did answer: it sent 200 and stopped mid-body, so the
        // message must not claim silence.
        let message = err.to_string();
        assert!(
            message.contains("did not finish the response body within 0.1 s"),
            "error should name the stalled stage and sub-second deadline, got: {message}"
        );
        server.join().expect("server thread");
    }

    fn refused_address() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
        listener.local_addr().expect("listener address")
    }

    #[test]
    fn connection_refused_keeps_the_docker_hint() {
        let url = build_transcription_url(&format!("http://{}", refused_address()));
        let timeout = Duration::from_secs(2);
        // A buffered request has no upload channel that can mask the connect error.
        let err = reqwest::blocking::Client::new()
            .post(&url)
            .timeout(timeout)
            .send()
            .expect_err("a refused connection must produce an error");
        assert!(err.is_connect(), "expected a connection error: {err:?}");
        let err = whisper_request_error(err, &url, timeout, 1_000);

        assert!(
            err.to_string().contains("Docker container running"),
            "connect failures should keep the Docker hint, got: {err}"
        );
    }

    #[test]
    fn refused_multipart_upload_reports_the_post_and_url() {
        let address = refused_address();
        let path = stub_wav_path("refused_upload");
        write_test_wav(&path, 512_000);
        let client = LocalWhisperClient::new(format!("http://{address}"), "base", None).unwrap();
        let url = build_transcription_url(&client.base_url);
        let result = client.post_multipart(&url, &path, Duration::from_secs(2), 64_000);
        std::fs::remove_file(&path).expect("remove upload fixture");

        // The multipart body is buffered before `execute`, so a refused
        // connect stays a connect error and keeps the Docker hint. Without
        // the buffer, reqwest reports a dropped upload channel instead, and
        // the hint is lost.
        let err = result.expect_err("a refused upload must produce an error");
        let message = err.to_string();
        assert!(message.starts_with("sending POST request"), "{err:#}");
        assert!(message.contains(&url), "{err:#}");
        let cause = err.downcast_ref::<reqwest::Error>().expect("reqwest cause");
        assert!(cause.is_connect(), "expected a connection error: {err:#}");
        assert!(
            message.contains("Docker container running"),
            "connect failures should keep the Docker hint, got: {err:#}"
        );
    }

    // ---- new ----------------------------------------------------------

    #[test]
    fn new_builds_the_client_and_keeps_the_config() {
        // Building an HTTP client sends nothing: the Docker container is
        // only reached from `transcribe_wav_file`.
        let client = LocalWhisperClient::new("http://localhost:8000", "base", Some("es".into()))
            .expect("building the HTTP client must succeed");
        assert_eq!(client.base_url, "http://localhost:8000");
        assert_eq!(client.model, "base");
        assert_eq!(client.language.as_deref(), Some("es"));
    }

    // ---- client reuse --------------------------------------------------

    // A loopback stub, not Docker: two requests served over one connection.
    // The assertions below fail if a per-call client comes back, because
    // the second request would arrive on a second connection.

    /// One HTTP/1.1 response body the stub sends for every request.
    const STUB_BODY: &[u8] = br#"{"text": "stub transcript"}"#;

    /// Serve `requests` requests, reusing the connection whenever the
    /// client does, and return how many connections it took.
    fn serve_keep_alive(
        listener: std::net::TcpListener,
        requests: usize,
    ) -> std::io::Result<usize> {
        let mut connections = 0;
        let mut served = 0;
        while served < requests {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
            connections += 1;
            while served < requests {
                if read_request(&mut stream)?.is_none() {
                    break;
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    STUB_BODY.len()
                )?;
                stream.write_all(STUB_BODY)?;
                served += 1;
            }
        }
        Ok(connections)
    }

    /// Consume one request (header block + declared body) so the next read
    /// starts at the next request. `Ok(None)` means the client closed.
    fn read_request(stream: &mut std::net::TcpStream) -> std::io::Result<Option<()>> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let body_start = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Ok(None);
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let needed = body_start + content_length(&buf[..body_start])?;
        while buf.len() < needed {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Ok(None);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(Some(()))
    }

    /// `Content-Length` from a header block, `0` when absent.
    fn content_length(headers: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(headers);
        for line in text.lines() {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                return value.trim().parse().map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "bad content-length")
                });
            }
        }
        Ok(0)
    }

    #[test]
    fn two_transcriptions_reuse_one_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback stub");
        let address = listener.local_addr().expect("stub address");
        let server = std::thread::spawn(move || serve_keep_alive(listener, 2));

        let wav = stub_wav_path("client_reuse");
        write_test_wav(&wav, 8_000);
        let wav_arg = wav.to_string_lossy().to_string();
        let client = LocalWhisperClient::new(format!("http://{address}"), "base", None)
            .expect("build the HTTP client");

        assert_eq!(
            client.transcribe_wav_file(&wav_arg).expect("first request"),
            "stub transcript"
        );
        assert_eq!(
            client
                .transcribe_wav_file(&wav_arg)
                .expect("second request"),
            "stub transcript"
        );

        let connections = server.join().expect("stub thread").expect("stub IO");
        std::fs::remove_file(&wav).expect("remove temp WAV");
        assert_eq!(
            connections, 1,
            "both requests must share the provider's one HTTP client"
        );
    }
}
