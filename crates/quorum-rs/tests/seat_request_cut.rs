//! A hosted seat's conversation that outgrows its context window is cut at a
//! cycle boundary: the oldest whole cycles give way to one summary turn,
//! the tool block, the system message and the first task turn stay byte for
//! byte, and the requests after the cut extend each other again.
//!
//! Run: `cargo test -p quorum-rs --test seat_request_cut -- --nocapture`

mod common;

use std::sync::Arc;

use serde_json::{Value, json};

use common::{Reply, ScriptedEndpoint, messages, prompt_text, serialised};
use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::{
    AgentContext, CandidateProposal, DeliberationPhase, NsedAgent, Proposal, ProposerEvaluatorAgent,
};
use quorum_rs::llms::OpenAICompatibleModel;
use quorum_rs::prompts::defaults::DefaultPromptSet;

const CYCLES: u32 = 6;
const SESSION: &str = "job-cut-6c";
/// The messages a cut keeps in front: the system message and the first task
/// turn.
const FIRST_TURN_END: usize = 2;
/// Characters of each peer's proposal: large enough that the cycles, not the
/// fixed start, fill the window.
const PEER_CHARS: usize = 4000;

fn seat_config(context_window: i32) -> AgentConfig {
    let mut config = AgentConfig {
        name: "Seat_Cut".to_string(),
        provider_id: "scripted".to_string(),
        model_name: "scripted-model".to_string(),
        use_streaming: false,
        max_retries: Some(3),
        context_window,
        chars_per_token: Some(common::CHARS_PER_TOKEN as f64),
        ..Default::default()
    };
    config.conversation.append_only_requests = true;
    config
}

fn seat(endpoint: &ScriptedEndpoint, config: AgentConfig) -> ProposerEvaluatorAgent {
    ProposerEvaluatorAgent::new(
        config,
        Box::new(OpenAICompatibleModel::new(
            endpoint.server.uri(),
            "scripted-key".to_string(),
            None,
        )),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    )
}

fn context(cycle: u32, phase: DeliberationPhase, store: &Arc<common::JobStore>) -> AgentContext {
    let mut context = AgentContext {
        task_description: "Summarise the incident report.".to_string(),
        round_number: cycle,
        total_rounds: CYCLES,
        phase,
        session_id: Some(SESSION.to_string()),
        issued_at: Some("2026-12-24".to_string()),
        store: Some(store.clone()),
        ..Default::default()
    };
    if cycle > 1 {
        context.previous_round_matrix = Some(format!("| you | 0.5 | (round {})", cycle - 1));
    }
    if phase == DeliberationPhase::Evaluating {
        context.candidates = ["Candidate_A", "Candidate_B"]
            .iter()
            .map(|id| CandidateProposal {
                id: (*id).to_string(),
                proposal: Proposal {
                    thought_process: format!("{id} cycle {cycle} ").repeat(PEER_CHARS / 16),
                    content: format!("{id} in cycle {cycle}: the outage began at the router. ")
                        .repeat(PEER_CHARS / 48),
                    ..Default::default()
                },
            })
            .collect();
    }
    context
}

fn submission(cycle: u32) -> Reply {
    Reply::Call(
        "submit_proposal",
        json!({"thought_process": "t", "solution_content": format!("Answer of cycle {cycle}.")})
            .to_string(),
    )
}

fn evaluation() -> Reply {
    let evaluation_of = |id: &str| {
        json!({"agent_id": id, "endorsement_weight": 10, "justification": "j",
               "claim_assessments": [{"claim": "the outage began at the router", "verdict": "verified", "reason": "r"}],
               "disagreements": []})
    };
    Reply::Call(
        "submit_batch_evaluation",
        json!({"evaluations": [evaluation_of("Candidate_A"), evaluation_of("Candidate_B")]})
            .to_string(),
    )
}

struct Sent {
    cycle: u32,
    phase: &'static str,
    body: Value,
}

async fn run(config: AgentConfig, extra_propose: impl Fn(u32) -> Vec<Reply>) -> Vec<Sent> {
    let endpoint = ScriptedEndpoint::start(false).await;
    let seat = seat(&endpoint, config);
    let store = Arc::new(common::JobStore::default());
    let mut sent = Vec::new();
    for cycle in 1..=CYCLES {
        let mut script = extra_propose(cycle);
        script.push(submission(cycle));
        endpoint.script(script);
        seat.propose(&context(cycle, DeliberationPhase::Proposing, &store))
            .await
            .expect("propose");
        let received = endpoint.bodies();
        for body in received.into_iter().skip(sent.len()) {
            sent.push(Sent {
                cycle,
                phase: "propose",
                body,
            });
        }
        endpoint.script([evaluation()]);
        seat.evaluate(&context(cycle, DeliberationPhase::Evaluating, &store))
            .await
            .expect("evaluate");
        let received = endpoint.bodies();
        for body in received.into_iter().skip(sent.len()) {
            sent.push(Sent {
                cycle,
                phase: "evaluate",
                body,
            });
        }
    }
    sent
}

fn extends(earlier: &Value, later: &Value) -> bool {
    let (before, after) = (messages(earlier), messages(later));
    after.len() > before.len() && before.iter().zip(&after).all(|(a, b)| a == b)
}

/// The index of every request that does not extend the one before it.
fn cuts(sent: &[Sent]) -> Vec<usize> {
    (1..sent.len())
        .filter(|&i| !extends(&sent[i - 1].body, &sent[i].body))
        .collect()
}

/// A window the uncut job outgrows at the start of cycle 4: measured on the
/// same job with a window too large to cut.
async fn window_crossed_in_cycle_four() -> i32 {
    let sent = run(seat_config(i32::MAX / 2), |_| vec![]).await;
    assert!(
        cuts(&sent).is_empty(),
        "a job inside its window is never cut"
    );
    let end_of_cycle_three = sent
        .iter()
        .rev()
        .find(|r| r.cycle == 3)
        .expect("cycle 3 ran");
    let tokens = (prompt_text(&end_of_cycle_three.body).len() / common::CHARS_PER_TOKEN) as f64;
    let threshold = quorum_rs::agents::config::DEFAULT_CUT_THRESHOLD;
    (tokens / threshold * 0.95) as i32
}

#[tokio::test]
async fn a_conversation_over_its_window_is_cut_at_cycle_boundaries_with_cycles_between() {
    let window = window_crossed_in_cycle_four().await;
    let sent = run(seat_config(window), |_| vec![]).await;
    for request in &sent {
        println!(
            "cycle {} {:<8} len {:>7} messages {:>3}",
            request.cycle,
            request.phase,
            prompt_text(&request.body).len(),
            messages(&request.body).len()
        );
    }

    let cut_at = cuts(&sent);
    assert!(!cut_at.is_empty(), "the job outgrows its window and is cut");
    let first = &sent[0].body;
    for &i in &cut_at {
        assert_eq!(sent[i].phase, "propose", "a cut falls on a cycle boundary");
        assert_eq!(
            serialised(&sent[i].body, "tools"),
            serialised(first, "tools"),
            "the tool block is kept"
        );
        assert_eq!(
            messages(&sent[i].body)[..FIRST_TURN_END],
            messages(first)[..FIRST_TURN_END],
            "the system message and first task turn are kept"
        );
    }
    for pair in cut_at.windows(2) {
        assert!(
            sent[pair[1]].cycle > sent[pair[0]].cycle + 1,
            "a cut is followed by cycles without one"
        );
    }
    let last = messages(&sent.last().expect("requests").body);
    let summaries = last
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("<earlier_cycles>"))
        })
        .count();
    assert_eq!(summaries, 1, "one summary stands for every cycle removed");
}

#[tokio::test]
async fn a_compact_history_call_changes_no_message_already_sent() {
    let sent = run(seat_config(i32::MAX / 2), |cycle| {
        if cycle == 2 {
            vec![Reply::Call(
                "compact_history",
                json!({"keep_last_n_calls": 1}).to_string(),
            )]
        } else {
            vec![]
        }
    })
    .await;
    let compacted = sent
        .iter()
        .position(|r| r.cycle == 2 && r.phase == "propose")
        .expect("cycle 2 proposes")
        + 1;
    assert!(
        extends(&sent[compacted - 1].body, &sent[compacted].body),
        "the request after compact_history extends the one before"
    );
    let answer = messages(&sent[compacted].body)
        .last()
        .and_then(|m| m["content"].as_str().map(str::to_string))
        .unwrap_or_default();
    assert!(answer.contains("next cycle"), "{answer}");
}
