//! Process boundary for cancellable live Whisper requests. Killing the child
//! closes the client connection; the server may still finish its inference.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use super::local_whisper::{LocalWhisperClient, MAX_RESPONSE_BYTES};
use crate::http_body::read_capped_body;

const MODE: &str = "--internal-whisper-worker";
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(25);
// JSON escaping can expand a provider error (which may include a capped HTTP
// body) by up to six bytes per byte. Leave room for the envelope and context.
const MAX_REPLY_BYTES: usize = 6 * MAX_RESPONSE_BYTES + 4096;

type Reply = std::result::Result<String, String>;

/// Handle the private worker mode before starting the CLI or desktop shell.
/// The worker sends one JSON reply over its private stdout pipe.
#[doc(hidden)]
pub fn maybe_run() -> Option<Result<()>> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != MODE {
        return None;
    }
    Some((|| {
        let args: Vec<_> = args
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| anyhow!("invalid Whisper worker argument"))
            })
            .collect::<Result<_>>()?;
        let (path, base_url, model, language) = match args.as_slice() {
            [path, url, model] => (path, url, model, None),
            [path, url, model, language] => (path, url, model, Some(language.clone())),
            _ => return Err(anyhow!("invalid Whisper worker arguments")),
        };
        let reply = LocalWhisperClient::new(base_url.as_str(), model.as_str(), language)
            .and_then(|client| client.transcribe_wav_file(path))
            .map_err(|err| err.to_string());
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, &reply).context("writing Whisper worker reply")?;
        stdout.flush().context("flushing Whisper worker reply")
    })())
}

/// Keep ownership of the child until it has finished or has been killed and
/// reaped. In particular, don't leave a request holding the WAV open after Stop.
struct WhisperChild(Child);

impl Drop for WhisperChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub(super) fn transcribe(
    executable: &Path,
    client: &LocalWhisperClient,
    file_path: &str,
    stop: &AtomicBool,
) -> Result<Option<String>> {
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut command = Command::new(executable);
    command
        .args([MODE, file_path, &client.base_url, &client.model])
        .args(client.language.as_ref())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Don't open a console window for each utterance on Windows.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    thread::scope(|scope| {
        let mut child = WhisperChild(command.spawn().context("starting Whisper worker")?);
        let stdout = child
            .0
            .stdout
            .take()
            .context("opening Whisper worker pipe")?;
        // Drain even when the reply will not fit in an OS pipe buffer. On
        // Stop, the child guard drops before the scope joins this reader.
        let reader = thread::Builder::new()
            .spawn_scoped(scope, move || read_capped_body(stdout, MAX_REPLY_BYTES))
            .context("starting Whisper worker reply reader")?;
        let status = loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if let Some(status) = child.0.try_wait().context("waiting for Whisper worker")? {
                break status;
            }
            thread::sleep(STOP_POLL_INTERVAL);
        };
        let bytes = reader
            .join()
            .map_err(|_| anyhow!("Whisper worker reply reader panicked"))??;
        if !status.success() {
            return Err(anyhow!("Whisper worker exited with {status}"));
        }
        let reply: Reply =
            serde_json::from_slice(&bytes).context("reading Whisper worker reply")?;
        reply.map(Some).map_err(anyhow::Error::msg)
    })
}
