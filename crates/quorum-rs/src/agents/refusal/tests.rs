use super::*;

const NOTICE: &str = "claude agent 'a': process exited with code 1: API Error: Fable 5.2's \
safeguards flagged this message (https://www.anthropic.com/legal/aup).\n\
It looked like a request for Claude's internal reasoning.";

#[test]
fn a_refusal_notice_on_the_refusal_exit_code_is_recognised() {
    let refused = Refused::from_exit(REFUSAL_EXIT_CODE, NOTICE).expect("refused");
    assert_eq!(
        refused.sentence(),
        "Fable 5.2's safeguards flagged this message (https://www.anthropic.com/legal/aup)."
    );
    assert_eq!(refused.reason(), REFUSED_REASON);
    assert!(refused.to_string().ends_with(refused.sentence()));
}

#[test]
fn each_marker_alone_is_recognised() {
    for marker in REFUSAL_MARKERS {
        let text = format!("API Error: {}", marker.to_uppercase());
        assert!(
            Refused::from_exit(REFUSAL_EXIT_CODE, &text).is_some(),
            "{marker}"
        );
    }
}

#[test]
fn another_exit_code_or_another_error_is_no_refusal() {
    assert_eq!(Refused::from_exit(REFUSAL_EXIT_CODE + 1, NOTICE), None);
    assert_eq!(
        Refused::from_exit(REFUSAL_EXIT_CODE, "You've hit your 5-hour limit"),
        None
    );
    assert_eq!(Refused::from_exit(REFUSAL_EXIT_CODE, ""), None);
}

#[test]
fn a_marker_line_without_the_prefix_is_the_sentence() {
    let refused =
        Refused::from_exit(REFUSAL_EXIT_CODE, "noise\n  safeguards flagged it  ").expect("refused");
    assert_eq!(refused.sentence(), "safeguards flagged it");
}
