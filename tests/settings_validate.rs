//! `settings-validate` exits 0 for a valid settings file and non-zero
//! when the path cannot be loaded.

use std::process::Command;

/// A path that does not exist is not a valid settings file.
/// The command must not fall back to the default config and
/// report the path as valid.
#[test]
fn settings_validate_rejects_a_missing_file() {
    let path = std::env::temp_dir().join("tardis-settings-validate-missing-known-bug.json");
    let _ = std::fs::remove_file(&path);
    assert!(!path.exists(), "the missing-file fixture must not exist");

    let output = Command::new(env!("CARGO_BIN_EXE_tardis"))
        .args([
            "settings-validate",
            path.to_str().expect("temp path is utf-8"),
        ])
        .output()
        .expect("spawn settings-validate");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "a missing settings file must not be reported as valid (exit {:?}).\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status.code(),
    );
}
