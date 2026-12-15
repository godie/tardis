//! Behavior that is wrong on master, pinned so the failures stay visible.
//!
//! Each test is `#[ignore]` with the bug in the reason. `cargo test` lists
//! them as ignored. `cargo test -- --ignored` runs them and they fail.
//! They assert the behavior the product promises, not a private helper.

use std::process::Command;

/// `settings-validate` is documented as exit 0 when the file is valid and
/// exit 1 when it is not. A path that does not exist is not a valid file.
/// The command uses `load_from_path_or_default`, which turns "not found"
/// into the default config, then prints `valid:`.
///
/// Repro: `cargo run -- settings-validate /path/that/does/not/exist`
/// prints `valid:` and exits 0. Owner: Rust CLI (`src/main.rs`).
#[test]
#[ignore = "known bug: settings-validate reports a missing file as valid and exits 0"]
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

/// Respond mode must not speak a date. The guard's own contract is that a
/// weekday blocks, in either language the app carries. `Friday` and
/// `el sábado` are weekdays, and a named "can we meet on Friday?" is a
/// booking request, which layer a is supposed to surface as a suggestion
/// rather than an answer that can be synthesized.
///
/// Repro: `validate_reply("See you on Friday")` is allowed, and
/// `decide_should_respond("Ana, can we meet on Friday?", …)` is `Answer`.
/// Owner: Rust backend (`processor::guard`, `processor::decision`).
#[test]
#[ignore = "known bug: Friday and sábado are not treated as dates, so respond mode can speak them"]
fn an_omitted_weekday_is_not_spoken() {
    let friday = tardis::processor::guard::validate_reply("See you on Friday");
    assert!(
        !friday.allowed,
        "a Friday reply must not be spoken, reasons: {:?}",
        friday.reasons
    );

    let saturday = tardis::processor::guard::validate_reply("Nos vemos el sábado");
    assert!(
        !saturday.allowed,
        "a sábado reply must not be spoken, reasons: {:?}",
        saturday.reasons
    );

    let policy = tardis::processor::RespondPolicy {
        host_names: vec!["Ana".to_string()],
        answer_questions_only: true,
        require_name: true,
        allow_commitments: false,
    };
    let decision = tardis::processor::decide_should_respond("Ana, can we meet on Friday?", &policy);
    assert!(
        matches!(decision, tardis::processor::Decision::Suggest { .. }),
        "a named Friday request must be a suggestion, got {decision:?}"
    );
}
