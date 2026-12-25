use super::tests::{ScriptedReply, VALID_PROPOSAL, proposer_with, seat_context};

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

#[tokio::test]
async fn a_silent_call_prices_its_cached_tokens_at_the_seats_cached_rate() {
    let reply = ScriptedReply {
        proposal_args: Some(VALID_PROPOSAL),
        text: "",
        prompt_tokens: 2000,
        completion_tokens: 400,
        cached_tokens: 1500,
        reported_cost_usd: None,
    };
    let mut agent = proposer_with(vec![reply], Some(2.0), Some(10.0));
    agent.config.cached_input_price_per_mtok = Some(0.2);
    let proposal = crate::agents::NsedAgent::propose(&agent, &seat_context())
        .await
        .expect("parses");
    let usage = proposal.token_usage_stats.expect("usage");
    let config = &agent.config;
    let expected = ((2000.0 - 1500.0) * config.input_price_per_mtok.unwrap()
        + 1500.0 * config.cached_input_price_per_mtok.unwrap()
        + 400.0 * config.output_price_per_mtok.unwrap())
        / 1_000_000.0;
    let estimated = usage.estimated_cost_usd.expect("priced");
    assert!(
        (estimated - expected).abs() < 1e-12,
        "{estimated} vs {expected}"
    );
    assert_eq!(usage.cached_tokens, Some(1500));
}

#[tokio::test]
async fn a_silent_chat_prices_its_cached_tokens_at_the_seats_cached_rate() {
    let reply = ScriptedReply {
        proposal_args: None,
        text: "in short",
        prompt_tokens: 2000,
        completion_tokens: 400,
        cached_tokens: 1500,
        reported_cost_usd: None,
    };
    let mut agent = proposer_with(vec![reply], Some(2.0), Some(10.0));
    agent.config.cached_input_price_per_mtok = Some(0.2);
    let reply = crate::agents::ChatCapable::chat_reported(&agent, vec![])
        .await
        .expect("the call answers");
    let config = &agent.config;
    let expected = ((2000.0 - 1500.0) * config.input_price_per_mtok.unwrap()
        + 1500.0 * config.cached_input_price_per_mtok.unwrap()
        + 400.0 * config.output_price_per_mtok.unwrap())
        / 1_000_000.0;
    let estimated = reply.estimated_cost_usd.expect("priced");
    assert!(
        (estimated - expected).abs() < 1e-12,
        "{estimated} vs {expected}"
    );
}

/// The gap is measured per conversation: the first request of each has
/// none, a later one the time since that conversation's previous one.
#[test]
fn a_seat_s_conversation_id_is_stable_per_job_and_seat() {
    let (one, two) = (
        super::cache_session_id("job-gap", "Seat_A"),
        super::cache_session_id("job-gap", "Seat_B"),
    );
    assert_ne!(one, two);
    assert_eq!(one, super::cache_session_id("job-gap", "Seat_A"));
}

#[test]
fn a_call_repeats_only_what_an_earlier_cycle_called_with_the_same_arguments() {
    let call = |args: &str, round| {
        super::repeats_an_earlier_cycle("job-repeat", "Seat_R", "read_file", args, round)
    };
    assert!(!call(r#"{"path": "a.rs", "offset": 0}"#, 1));
    assert!(!call(r#"{"path": "a.rs", "offset": 0}"#, 1), "same cycle");
    assert!(
        call(r#"{"offset": 0, "path": "a.rs"}"#, 2),
        "keys in another order"
    );
    assert!(!call(r#"{"path": "b.rs"}"#, 2), "other arguments");
    assert!(!super::repeats_an_earlier_cycle(
        "job-repeat",
        "Seat_S",
        "read_file",
        r#"{"path": "a.rs", "offset": 0}"#,
        2
    ));
}
