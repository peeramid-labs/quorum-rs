//! A `claude` seat whose provider refuses its request under the usage policy.
//!
//! Through the registry (fleet YAML → the `claude` factory → `propose`) with
//! a stand-in `claude` program: one refusal is asked again once in a new
//! session, which answers; a refusal in the new session too fails the phase
//! with the provider's sentence and the refusal's reason.
//!
//! Run: `cargo test -p quorum-rs --test claude_seat_refusal`

use quorum_rs::agents::AgentContext;
use quorum_rs::agents::refusal::{REFUSED_REASON, Refused};

#[path = "support/test_program.rs"]
mod test_program;

#[path = "support/refusing_claude.rs"]
mod refusing_claude;

const NAME: &str = "Avatar";

fn context(task: &str) -> AgentContext {
    AgentContext {
        task_description: task.into(),
        session_id: Some(format!("refusal-{}", uuid::Uuid::new_v4())),
        total_rounds: 1,
        phase_budget_remaining_secs: 60.0,
        ..Default::default()
    }
}

/// The sessions the runs started anew, in order.
fn fresh_sessions(calls: &[String]) -> Vec<&str> {
    calls
        .iter()
        .filter_map(|c| c.strip_prefix("fresh "))
        .collect()
}

#[tokio::test]
async fn one_refusal_is_asked_again_in_one_new_session_that_answers() {
    let dir = tempfile::tempdir().unwrap();
    refusing_claude::write(dir.path(), 1);
    let proposal = refusing_claude::agent(dir.path(), NAME)
        .propose(&context("hello"))
        .await
        .expect("the new session answers");
    assert_eq!(proposal.content, refusing_claude::ANSWER);

    let calls = refusing_claude::calls(dir.path());
    let fresh = fresh_sessions(&calls);
    assert_eq!(
        fresh.len(),
        2,
        "the refused session and exactly one new one: {calls:?}"
    );
    let refused_resumed = calls
        .iter()
        .skip_while(|c| !c.starts_with("fresh "))
        .any(|c| c.starts_with("resume "));
    assert!(
        !refused_resumed,
        "the refused session was resumed: {calls:?}"
    );
}

#[tokio::test]
async fn a_refusal_in_the_new_session_too_fails_with_the_providers_sentence() {
    let dir = tempfile::tempdir().unwrap();
    refusing_claude::write(dir.path(), 2);
    let err = refusing_claude::agent(dir.path(), NAME)
        .propose(&context("hello"))
        .await
        .expect_err("the provider refuses both sessions");

    let refused = err
        .downcast_ref::<Refused>()
        .unwrap_or_else(|| panic!("the refusal is attached: {err:#}"));
    assert_eq!(refused.reason(), REFUSED_REASON);
    assert_eq!(refused.sentence(), refusing_claude::SENTENCE);
    assert!(format!("{err:#}").contains(refusing_claude::SENTENCE));

    let calls = refusing_claude::calls(dir.path());
    assert_eq!(
        fresh_sessions(&calls).len(),
        2,
        "one new session after the first refusal, none after the second: {calls:?}"
    );
}

#[tokio::test]
async fn a_refusal_of_a_resumed_session_starts_one_new_session() {
    let dir = tempfile::tempdir().unwrap();
    refusing_claude::write(dir.path(), 0);
    let agent = refusing_claude::agent(dir.path(), NAME);
    let ctx = context("hello");
    agent.propose(&ctx).await.expect("the first round answers");
    let before = refusing_claude::calls(dir.path()).len();

    refusing_claude::refuse_next(dir.path(), 2);
    let err = agent
        .propose(&AgentContext {
            round_number: 1,
            ..ctx
        })
        .await
        .expect_err("the provider refuses both sessions");
    assert!(err.downcast_ref::<Refused>().is_some(), "{err:#}");

    let calls = refusing_claude::calls(dir.path());
    let later: Vec<&str> = calls[before..].iter().map(String::as_str).collect();
    assert!(
        later.first().is_some_and(|c| c.starts_with("resume ")),
        "the round resumes its session first: {later:?}"
    );
    assert_eq!(
        fresh_sessions(&calls[before..]).len(),
        1,
        "the refused session is replaced by exactly one new one: {later:?}"
    );
}
