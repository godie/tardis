//! Respond mode must not speak a weekday.
//!
//! Copied from the known-bug test in PR 117. The ignore marker is gone:
//! `Friday` and `el sábado` are dates, and a named request to meet on
//! Friday is a suggestion rather than an answer that can be synthesized.

/// Respond mode must not speak a date. The guard's own contract is that a
/// weekday blocks, in either language the app carries. `Friday` and
/// `el sábado` are weekdays, and a named "can we meet on Friday?" is a
/// booking request, which layer a surfaces as a suggestion.
#[test]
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
