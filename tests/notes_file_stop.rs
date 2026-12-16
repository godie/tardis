//! `--file` + local-whisper must stop promptly when the live stop flag flips.
//!
//! The stub worker accepts the upload and never answers. Stop is raised
//! only after that connection exists. The notes file path uses the same
//! `LiveStop` the live runner uses, which kills the Whisper worker instead
//! of waiting out the request timeout.

use std::io::Read;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tardis::app::config::{AppMode, AppRuntimeConfig, AudioSource};
use tardis::app::events::{AppEvent, AppStatus, format_app_event_for_console};
use tardis::audio::chunk_recorder::write_chunk_wav;
use tardis::transcription::LiveStop;
use tardis::transcription::live_local::run_notes_file_with;
use tardis::transcription::local_whisper::LocalWhisperClient;

#[test]
fn stop_during_a_hanging_whisper_returns_promptly() {
    let dir = std::env::temp_dir().join(format!(
        "tardis-notes-hang-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("sample.wav");
    write_chunk_wav(&wav, &[0.2_f32; 16_000], 1, 16_000).unwrap();

    let accepted = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let accepted_for_server = Arc::clone(&accepted);
    let release_for_server = Arc::clone(&release);
    let server = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        accepted_for_server.store(true, Ordering::SeqCst);
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf);
        while !release_for_server.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(20));
        }
    });

    let client = LocalWhisperClient::new(format!("http://{address}"), "base", None)
        .expect("build Whisper client");
    let accepted_for_stop = Arc::clone(&accepted);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_for_ctrlc = Arc::clone(&stop_flag);
    thread::spawn(move || {
        while !accepted_for_stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        stop_for_ctrlc.store(true, Ordering::SeqCst);
    });

    let config = AppRuntimeConfig {
        transcription_provider: "local-whisper".to_string(),
        mode: AppMode::Notes,
        ..AppRuntimeConfig::default()
    };
    let events = Mutex::new(Vec::new());
    let live_stop = LiveStop {
        signal: &stop_flag,
        worker_exe: Path::new(env!("CARGO_BIN_EXE_tardis")),
    };
    let started = Instant::now();
    run_notes_file_with(
        &config,
        &dir,
        &[(wav.as_path(), AudioSource::Mic)],
        &client,
        Some(&live_stop),
        |event| {
            events.lock().expect("events").push(event);
        },
    )
    .expect("file run returns when stop is set");
    let elapsed = started.elapsed();
    release.store(true, Ordering::SeqCst);
    server.join().expect("hanging worker");

    assert!(
        accepted.load(Ordering::SeqCst),
        "stop must arrive after the worker has the request"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "stop must not wait out the whisper timeout, took {elapsed:?}"
    );
    let events = events.lock().expect("events");
    let stopped = events
        .iter()
        .find(|event| matches!(event, AppEvent::StatusChanged(AppStatus::Stopped)))
        .expect("a stopped status");
    assert_eq!(format_app_event_for_console(stopped), "[status] stopped");
    let _ = std::fs::remove_dir_all(&dir);
}
