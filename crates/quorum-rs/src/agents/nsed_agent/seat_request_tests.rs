/// The tool block of every request a seat makes in a job is the same, so
/// a provider's prefix cache can serve it: the first round's proposal
/// declares the readers a later round's evaluation does.
#[test]
fn the_date_and_the_task_open_a_request_and_the_round_follows() {
    let prompt = "<clock>\nThe current date is 2026-12-24.\n</clock>\n\nAssess round 2.\n\n<task>\"Sort it\"</task>\n<candidates>A</candidates>\n\n<turn>Round 2</turn>";
    let (opening, rest) = super::split_opening(prompt);
    assert_eq!(
        opening.as_deref(),
        Some("<clock>\nThe current date is 2026-12-24.\n</clock>\n\n<task>\"Sort it\"</task>")
    );
    assert_eq!(
        rest,
        "Assess round 2.\n\n<candidates>A</candidates>\n\n<turn>Round 2</turn>"
    );
    assert_eq!(
        super::split_opening("no task here"),
        (None, "no task here".to_string())
    );
}
