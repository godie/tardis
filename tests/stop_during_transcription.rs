//! Known-failing repro of issue #114.
//!
//! Desktop Stop stores `true` in an `AtomicBool`. The live runner polls that
//! flag between utterances, then blocks in
//! [`LocalTranscriptionProvider::transcribe`] for the derived HTTP deadline
//! (audio length × 5 + 30 s). A 15 s utterance therefore waits up to 105 s,
//! and Start stays refused for that whole window.
//!
//! The capture device is not the hang. Once an utterance WAV exists, the
//! runner calls `transcribe` and does not pass the stop flag in. This test
//! starts there: a 15 s WAV, a server that accepts the upload and sends no
//! response, and the stop flag set. The request has to end within 2 s, with
//! no transcript. On current master it does not.

use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tardis::transcription::LocalTranscriptionProvider;
use tardis::transcription::local_whisper::{
    LocalWhisperClient, transcription_timeout_for_utterance,
};

const SAMPLE_RATE: u32 = 8_000;
const AUDIO_MS: u64 = 15_000;
const CANCEL_BUDGET: Duration = Duration::from_secs(2);
const SETUP_BUDGET: Duration = Duration::from_secs(10);

struct TestWav(PathBuf);

impl TestWav {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tardis-stop-inflight-{}-{}.wav",
            std::process::id(),
            AUDIO_MS
        ));
        let mut wav = hound::WavWriter::create(
            &path,
            hound::WavSpec {
                channels: 1,
                sample_rate: SAMPLE_RATE,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .expect("create wav");
        let frames = SAMPLE_RATE as u64 * AUDIO_MS / 1_000;
        for _ in 0..frames {
            wav.write_sample(0_i16).expect("write sample");
        }
        wav.finalize().expect("finalize wav");
        Self(path)
    }
}

impl Drop for TestWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn accept_upload(listener: TcpListener) -> TcpStream {
    let deadline = Instant::now() + SETUP_BUDGET;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "client did not connect");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accepting upload: {error}"),
        }
    };
    stream.set_nonblocking(false).expect("blocking socket");
    stream
        .set_read_timeout(Some(SETUP_BUDGET))
        .expect("read timeout");
    let mut request = BufReader::new(&mut stream);
    let mut line = String::new();
    request.read_line(&mut line).expect("request line");
    assert!(
        line.starts_with("POST /v1/audio/transcriptions "),
        "unexpected request: {line:?}"
    );
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(
            request.read_line(&mut line).expect("header"),
            0,
            "eof in headers"
        );
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<usize>().expect("content-length"));
        }
    }
    let mut body = vec![0; length.expect("multipart upload length")];
    request.read_exact(&mut body).expect("upload body");
    drop(request);
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("stall read timeout");
    stream
}

#[test]
#[ignore = "KNOWN-FAILING (#114): Stop does not cancel an in-flight local-whisper transcription"]
fn stop_during_inflight_whisper_request_ends_before_the_deadline() {
    let deadline = transcription_timeout_for_utterance(AUDIO_MS);
    assert!(
        CANCEL_BUDGET < deadline,
        "the cancel budget has to sit inside the derived deadline ({deadline:?})"
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let address = listener.local_addr().expect("local addr");
    let wav = TestWav::new();
    let client = LocalWhisperClient::new(format!("http://{address}"), "base", Some("en".into()));
    let stop = Arc::new(AtomicBool::new(false));
    let held: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel();

    let path = wav.0.to_str().expect("utf-8 temp path").to_string();
    let client_thread = thread::spawn(move || {
        let result = client.transcribe(&path);
        let _ = done_tx.send(result);
    });

    let held_for_server = Arc::clone(&held);
    let server_thread = thread::spawn(move || {
        let mut stream = accept_upload(listener);
        let parked = stream.try_clone().expect("clone socket");
        *held_for_server.lock().expect("held socket") = Some(parked);
        ready_tx.send(()).expect("signal upload");
        // Stay open until the client disconnects or the test shuts the socket.
        let mut probe = [0u8; 1];
        let _ = stream.read(&mut probe);
    });

    ready_rx
        .recv_timeout(SETUP_BUDGET)
        .expect("upload never arrived; the request was not in flight");

    // Same signal `stop_live_transcription` flips. `transcribe` does not take it.
    stop.store(true, Ordering::Relaxed);
    let stalled_for = Instant::now();

    match done_rx.recv_timeout(CANCEL_BUDGET) {
        Ok(Ok(text)) => {
            shutdown_held(&held);
            let _ = client_thread.join();
            let _ = server_thread.join();
            panic!("in-flight request returned a transcript after Stop: {text:?}");
        }
        Ok(Err(error)) => {
            let elapsed = stalled_for.elapsed();
            shutdown_held(&held);
            let _ = client_thread.join();
            let _ = server_thread.join();
            panic!(
                "in-flight request ended in {elapsed:?} with an error instead of staying \
                 open for the {deadline:?} deadline (stop={}): {error}",
                stop.load(Ordering::Relaxed)
            );
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let elapsed = stalled_for.elapsed();
            shutdown_held(&held);
            let unblocked = done_rx.recv_timeout(Duration::from_secs(5));
            if unblocked.is_ok() {
                let _ = client_thread.join();
            }
            let _ = server_thread.join();
            panic!(
                "KNOWN-FAILING (#114): Stop does not cancel an in-flight local-whisper \
                 transcription. stop={} was set after the WAV upload reached the server, and \
                 LocalTranscriptionProvider::transcribe was still blocked {elapsed:?} later. \
                 The derived deadline for this {AUDIO_MS} ms utterance is {deadline:?}. The \
                 live runner only polls the flag between utterances, so the desktop session \
                 stays in Stopping until that deadline. Closing the server socket afterwards \
                 unblocked the client: {unblocked:?}.",
                stop.load(Ordering::Relaxed)
            );
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            shutdown_held(&held);
            let _ = client_thread.join();
            let _ = server_thread.join();
            panic!("transcription thread ended without a result");
        }
    }
}

fn shutdown_held(held: &Mutex<Option<TcpStream>>) {
    if let Some(stream) = held.lock().expect("held socket").take() {
        let _ = stream.shutdown(Shutdown::Both);
    }
}
