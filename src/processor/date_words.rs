//! Date and booking phrases for respond mode.
//!
//! Layer a ([`crate::processor::decision`]) and layer b
//! ([`crate::processor::guard`]) both have to recognize the same dates.
//! One list keeps a weekday that blocks a reply from also counting as a
//! commitment request.

/// Phrases that mark a date or a booking window.
///
/// Callers lowercase and trim before searching. Spanish weekdays keep the
/// article form the old lists used (`el` plus the day), with the
/// unaccented spelling next to the accented one. English weekdays are the
/// bare name.
pub(crate) const DATE_WORDS: &[&str] = &[
    "mañana",
    "manana",
    "tomorrow",
    "next week",
    "la semana que viene",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "el lunes",
    "el martes",
    "el miércoles",
    "el miercoles",
    "el jueves",
    "el viernes",
    "el sábado",
    "el sabado",
    "el domingo",
];

/// Whether `lowered` contains a date phrase.
///
/// `lowered` is the caller's already-lowercased text. Matching stays a
/// substring check, same as the two lists this replaced.
pub(crate) fn contains_date_word(lowered: &str) -> bool {
    DATE_WORDS.iter().any(|word| lowered.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every weekday the app ships, in the forms the matchers already use:
    /// English bare name, Spanish `el` plus accented and unaccented spelling.
    const WEEKDAY_FORMS: [&str; 16] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
        "el lunes",
        "el martes",
        "el miércoles",
        "el miercoles",
        "el jueves",
        "el viernes",
        "el sábado",
        "el sabado",
        "el domingo",
    ];

    #[test]
    fn every_weekday_form_is_in_the_shared_list() {
        for form in WEEKDAY_FORMS {
            assert!(DATE_WORDS.contains(&form), "{form} missing from DATE_WORDS");
            assert!(
                contains_date_word(&format!("see you {form}")),
                "{form} must count as a date inside a sentence"
            );
        }
    }

    #[test]
    fn the_booking_phrases_that_were_already_listed_stay() {
        for phrase in [
            "mañana",
            "manana",
            "tomorrow",
            "next week",
            "la semana que viene",
        ] {
            assert!(
                DATE_WORDS.contains(&phrase),
                "{phrase} dropped out of DATE_WORDS"
            );
        }
    }

    #[test]
    fn a_sentence_without_a_date_does_not_match() {
        assert!(!contains_date_word("se está cerrando a las cinco"));
        assert!(!contains_date_word("the office is open"));
    }
}
