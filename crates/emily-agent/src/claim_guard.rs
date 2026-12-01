//! The claim guard: a reply that says "I saved it" while no tool succeeded this turn is asked
//! again once, so the model either makes the call or says honestly that nothing happened.
//!
//! Only a first-person claim of an action counts ("I've saved the file", "it has been sent",
//! a bare "Started."). Praise, states and plans do not ("Well done!", "Your coffee is ready.",
//! "I'll save it once you confirm"), because a false alarm costs a whole extra model round.

use std::sync::OnceLock;

use regex::Regex;

/// The note given to the model when its reply claims an action that no tool result backs.
pub(crate) const UNBACKED_CLAIM_NOTE: &str = "[System note: no tool succeeded this turn, but \
your reply says an action happened. Either call the tool now, or tell the user honestly what \
did not happen and what you will do next.]";

/// Past-tense action verbs that say something was done to the user's things.
const ACTION_VERBS: &str = "started|saved|created|written|wrote|updated|sent|added|deleted|\
removed|moved|renamed|opened|generated|scheduled|finished|completed|launched|kicked off|set up|ran|set";

fn claim_regex() -> &'static Regex {
    static CLAIM: OnceLock<Regex> = OnceLock::new();
    #[allow(clippy::expect_used)] // a literal pattern, exercised by the tests
    CLAIM.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)\b(?:(?:i|we)(?:'ve| have)?\s+(?:just\s+|now\s+|already\s+|also\s+)?(?:{ACTION_VERBS})|(?:has|have|'s) been (?:{ACTION_VERBS}))\b|^\W*(?:all )?(?:started|saved|sent|done)\W*$"
        ))
        .expect("static regex")
    })
}

fn negation_regex() -> &'static Regex {
    static NEGATED: OnceLock<Regex> = OnceLock::new();
    #[allow(clippy::expect_used)] // a literal pattern, exercised by the tests
    NEGATED.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:not|no|nothing|never|none|failed|fail|fails|error|cannot|unable|when|once|until|if|will|should|would|could|want)\b|n't|'ll",
        )
        .expect("static regex")
    })
}

/// Whether `text` says in the first person that something was started, done, saved or sent.
/// Questions and sentences with a negation or a failure word are not claims ("I couldn't save
/// it", "Should I start it?").
pub(crate) fn claims_unbacked_action(text: &str) -> bool {
    let (claim, negated) = (claim_regex(), negation_regex());
    text.split_inclusive(['.', '!', '?', '\n'])
        .map(str::trim)
        .filter(|s| !s.ends_with('?'))
        .any(|s| claim.is_match(s) && !negated.is_match(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_person_claims_are_found() {
        for claim in [
            "Started. The CV rewrite is running.",
            "I've saved the file to your workspace.",
            "I created the PDF next to the original.",
            "Done!",
            "All done, the email has been sent.",
            "Okay. I have updated your CV.",
            "We just scheduled the reminder.",
            "I ran the tests.",
            "The report has been created.",
        ] {
            assert!(claims_unbacked_action(claim), "{claim}");
        }
    }

    #[test]
    fn praise_states_plans_and_failures_are_not_claims() {
        for honest in [
            "Well done!",
            "Your coffee is ready.",
            "Dinner is done at seven.",
            "I made a mistake earlier.",
            "Python is running version 3.12.",
            "Yes, it's running now.",
            "The report is ready.",
            "I couldn't start it: the call failed. I will try again.",
            "Nothing is running right now.",
            "I haven't started yet.",
            "Should I start it now?",
            "Tell me when it's done.",
            "I'll save it once you confirm.",
            "The weather in Hanoi is 25 degrees.",
            "The tool failed, so I have not saved anything.",
            "",
        ] {
            assert!(!claims_unbacked_action(honest), "{honest}");
        }
    }
}
