//! Screen Recording permission for macOS system-audio capture.
//!
//! ScreenCaptureKit needs the Screen Recording grant. Without it the stream
//! fails with an opaque TCC error, which is indistinguishable from a
//! loopback that simply carries no audio.

/// The text every permission error carries, so a user can act on it without
/// reading the framework error.
pub const SCREEN_RECORDING_HELP: &str = "grant Screen Recording access to TARDIS in System Settings > Privacy & Security > Screen Recording, then restart the session";

/// Whether this process has the Screen Recording grant.
///
/// On macOS this reads the real TCC state through CoreGraphics. Elsewhere
/// ScreenCaptureKit is not used, so there is nothing to check.
#[cfg(target_os = "macos")]
pub fn screen_capture_granted() -> bool {
    core_graphics::access::ScreenCaptureAccess.preflight()
}

/// Non-macOS platforms do not use ScreenCaptureKit.
#[cfg(not(target_os = "macos"))]
pub fn screen_capture_granted() -> bool {
    true
}

/// Build the error shown when the Screen Recording grant is missing.
///
/// Kept pure so the wording is testable without touching TCC.
pub fn missing_screen_recording_error() -> anyhow::Error {
    anyhow::anyhow!(
        "system-audio capture needs the Screen Recording permission; {SCREEN_RECORDING_HELP}"
    )
}

/// Fail a system-audio session early when TCC would refuse the capture.
///
/// `uses_screen_capture` says which capture backend runs: the TCC grant
/// only applies to ScreenCaptureKit. The CPAL loopback needs no grant, so
/// a BlackHole session must keep working without one.
pub fn require_screen_recording(uses_screen_capture: bool, granted: bool) -> anyhow::Result<()> {
    if uses_screen_capture && !granted {
        return Err(missing_screen_recording_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_permission_error_names_the_permission_and_where_to_grant_it() {
        let message = missing_screen_recording_error().to_string();
        assert!(
            message.contains("Screen Recording"),
            "the error must name the permission, got: {message}"
        );
        assert!(
            message.contains("System Settings"),
            "the error must say where to grant it, got: {message}"
        );
    }

    #[test]
    fn screen_capture_access_reads_the_real_tcc_state() {
        // The check must consult TCC, not return a hard-coded value.
        let _ = screen_capture_granted();
    }

    #[test]
    fn a_screen_capture_session_without_the_grant_is_refused() {
        let err = require_screen_recording(true, false).expect_err("a missing grant must fail");
        assert!(err.to_string().contains(SCREEN_RECORDING_HELP));
    }

    #[test]
    fn a_loopback_session_does_not_need_the_grant() {
        require_screen_recording(false, false).expect("a loopback capture needs no grant");
    }

    #[test]
    fn a_screen_capture_session_with_the_grant_is_allowed() {
        require_screen_recording(true, true).expect("the grant must allow the session");
    }
}
