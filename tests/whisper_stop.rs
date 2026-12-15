use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tardis::transcription::local_whisper::LocalWhisperClient;
use tardis::transcription::{LiveStop, LocalTranscriptionProvider};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

struct TestWav(PathBuf);

impl TestWav {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "tardis-whisper-stop-{}-{}.wav",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut wav = hound::WavWriter::create(
            &path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 8000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        wav.write_sample(0_i16).unwrap();
        wav.finalize().unwrap();
        Self(path)
    }
}

impl Drop for TestWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn listen() -> (TcpListener, LocalWhisperClient) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let client = LocalWhisperClient::new(format!("http://{address}"), "base", Some("en".into()))
        .expect("build Whisper client");
    (listener, client)
}

fn receive_upload(listener: TcpListener) -> TcpStream {
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "worker did not connect");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accepting worker connection: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    let mut request = BufReader::new(&mut stream);
    let mut line = String::new();
    request.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST /v1/audio/transcriptions "));
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(request.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse().unwrap());
        }
    }
    let mut body = vec![0; length.expect("multipart upload length")];
    request.read_exact(&mut body).unwrap();
    stream
}

fn run_worker(client: &LocalWhisperClient, wav: &TestWav, stop: &AtomicBool) -> Option<String> {
    client
        .transcribe_live(
            wav.0.to_str().unwrap(),
            &LiveStop {
                signal: stop,
                worker_exe: Path::new(env!("CARGO_BIN_EXE_tardis")),
            },
        )
        .unwrap()
}

fn cancel_stalled_request(partial_response: &[u8]) {
    let (listener, client) = listen();
    let wav = TestWav::new();
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let mut stream = receive_upload(listener);
            stream.write_all(partial_response).unwrap();
            // Cancel only after the real upload arrives. Keep the server
            // open until the client disconnects, not the other way around.
            stop.store(true, Ordering::Relaxed);
            match stream.read(&mut [0]) {
                Ok(0) => {}
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                other => panic!("client should disconnect promptly, got {other:?}"),
            }
        });
        assert_eq!(run_worker(&client, &wav, &stop), None);
        peer.join().unwrap();
    });
    // The cancelled request must leave the WAV ready for session cleanup.
    std::fs::remove_file(&wav.0).unwrap();
}

#[test]
fn stop_disconnects_while_waiting_for_response_headers() {
    cancel_stalled_request(b"");
}

#[test]
fn stop_disconnects_during_a_partial_response() {
    cancel_stalled_request(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"text\":");
}

#[test]
fn live_worker_returns_a_transcript_larger_than_a_small_pipe_buffer() {
    let (listener, client) = listen();
    let wav = TestWav::new();
    let text = "hello ".repeat(8_000);
    thread::scope(|scope| {
        let text = &text;
        scope.spawn(move || {
            let mut stream = receive_upload(listener);
            let body = serde_json::json!({ "text": text }).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        assert_eq!(
            run_worker(&client, &wav, &AtomicBool::new(false)).as_ref(),
            Some(text)
        );
    });
}
