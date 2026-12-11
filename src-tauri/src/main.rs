fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    // A live Whisper child runs only HTTP, never another GUI instance.
    if let Some(result) = tardis::transcription::whisper_worker::maybe_run() {
        return if result.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    tardis_ui_shell::run();
    ExitCode::SUCCESS
}

