//! What a hosted seat sends across a whole job.
//!
//! A seat is driven through three cycles of propose and evaluate against a
//! scripted endpoint, through the real `OpenAICompatibleModel` and the request
//! strategy of each provider path. Every request body is kept and compared
//! with the one before it: how much of it repeats the previous request, byte
//! for byte, is the part a provider's prefix cache can serve.
//!
//! Each run prints one row per request: `seat cycle phase step len lcp share`,
//! where `len` is the serialised tool block plus messages and `lcp` the bytes
//! it shares with the previous request.
//!
//! Run: `cargo test -p quorum-rs --test seat_request_prefix -- --nocapture`

mod common;

use std::sync::Arc;

use serde_json::{Value, json};

use common::{Reply, ScriptedEndpoint, common_prefix, messages, prompt_text, serialised};
use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::{
    AgentContext, CandidateProposal, DeliberationPhase, NsedAgent, Proposal, ProposerEvaluatorAgent,
};
use quorum_rs::llms::OpenAICompatibleModel;
use quorum_rs::prompts::defaults::DefaultPromptSet;

const TASK: &str = "Choose a sorting algorithm for a list of a million integers.";
const CYCLES: u32 = 3;
const SESSION: &str = "job-prefix-3c";
const ISSUED_AT: &str = "2026-12-24";

/// The ways a hosted seat builds and sends a request.
#[derive(Clone, Copy, Debug)]
enum Path {
    /// Native tool calls on the chat-completions wire.
    NativeTools,
    /// No system role: the system text rides in the first user message.
    MergedSystemPrompt,
    /// Tools described in the system message, called as text.
    TextTools,
    /// Tools described in the system message in the Nous format.
    NousTools,
}

impl Path {
    fn text_calls(self) -> bool {
        matches!(self, Path::TextTools | Path::NousTools)
    }

    fn config(self) -> AgentConfig {
        let mut config = AgentConfig {
            name: format!("Seat_{self:?}"),
            provider_id: "scripted".to_string(),
            model_name: "scripted-model".to_string(),
            use_streaming: false,
            max_retries: Some(3),
            ..Default::default()
        };
        config.conversation.append_only_requests = true;
        match self {
            Path::NativeTools => {}
            Path::MergedSystemPrompt => config.merge_system_prompt = true,
            Path::TextTools => config.disable_native_tools = true,
            Path::NousTools => {
                config.disable_native_tools = true;
                config.tool_format = Some("nous".to_string());
            }
        }
        config
    }
}

/// One request the seat sent, with where in the job it was sent.
struct Sent {
    cycle: u32,
    phase: &'static str,
    step: usize,
    body: Value,
}

fn candidate_text(id: &str, cycle: u32) -> String {
    format!("Peer {id}, cycle {cycle}: the system sorts the list in linear time.")
}

fn evaluation_args(cite: &str) -> String {
    let evaluation_of = |id: &str| {
        json!({
            "agent_id": id,
            "endorsement_weight": 40,
            "justification": "checked the bound",
            "is_final_solution": false,
            "stance": "agree",
            "claim_assessments": [{"claim": cite, "verdict": "verified", "reason": "r"}],
            "disagreements": [],
            "category_scores": null
        })
    };
    json!({"evaluations": [evaluation_of("Candidate_A"), evaluation_of("Candidate_B")]}).to_string()
}

/// Propose: a scratchpad note, a reader call, then the submission. Cycle 2
/// adds an empty submission first, which the seat must retry.
fn propose_script(cycle: u32) -> Vec<Reply> {
    let mut replies = vec![
        Reply::Call(
            "update_scratchpad",
            json!({"content": format!("<key_findings>cycle {cycle}: radix sort fits</key_findings>"), "mode": "append"})
                .to_string(),
        ),
        Reply::Call(
            "read_proposal",
            json!({"agent_id": "Candidate_A", "round": cycle.saturating_sub(1).max(1)}).to_string(),
        ),
    ];
    if cycle == 2 {
        replies.push(Reply::Call(
            "submit_proposal",
            json!({"thought_process": "t", "solution_content": ""}).to_string(),
        ));
    }
    replies.push(Reply::Call(
        "submit_proposal",
        json!({
            "thought_process": format!("Compared the candidates in cycle {cycle}."),
            "solution_content": format!("Use radix sort (cycle {cycle}).")
        })
        .to_string(),
    ));
    replies
}

/// Evaluate: a search, then the submission. Cycle 2 cites a span no
/// candidate has, which the seat must re-quote.
fn evaluate_script(cycle: u32) -> Vec<Reply> {
    let mut replies = vec![Reply::Call(
        "search_deliberation",
        json!({"keywords": ["linear"]}).to_string(),
    )];
    if cycle == 2 {
        replies.push(Reply::Call(
            "submit_batch_evaluation",
            evaluation_args("runs in constant time"),
        ));
    }
    replies.push(Reply::Call(
        "submit_batch_evaluation",
        evaluation_args("sorts the list in linear time"),
    ));
    replies
}

fn base_context(
    cycle: u32,
    phase: DeliberationPhase,
    store: &Arc<common::JobStore>,
) -> AgentContext {
    AgentContext {
        task_description: TASK.to_string(),
        round_number: cycle,
        total_rounds: CYCLES,
        phase,
        session_id: Some(SESSION.to_string()),
        issued_at: Some(ISSUED_AT.to_string()),
        store: Some(store.clone()),
        ..Default::default()
    }
}

fn propose_context(
    cycle: u32,
    store: &Arc<common::JobStore>,
    previous: Option<&Proposal>,
) -> AgentContext {
    let mut context = base_context(cycle, DeliberationPhase::Proposing, store);
    if cycle > 1 {
        context.previous_round_matrix = Some(format!(
            "| agent | score |\n| --- | --- |\n| you | 0.6 |\n| peer | 0.4 |\n(round {})",
            cycle - 1
        ));
        context.previous_own_proposal = previous.cloned();
        context.previous_own_score = Some(0.6);
        context.previous_critiques = vec![format!(
            "Candidate_B: state the bound you rely on (round {}).",
            cycle - 1
        )];
    }
    context
}

fn evaluate_context(cycle: u32, store: &Arc<common::JobStore>, own: &Proposal) -> AgentContext {
    let mut context = base_context(cycle, DeliberationPhase::Evaluating, store);
    context.candidates = ["Candidate_A", "Candidate_B"]
        .iter()
        .map(|id| CandidateProposal {
            id: (*id).to_string(),
            proposal: Proposal {
                thought_process: format!("{id} measured it in cycle {cycle}."),
                content: candidate_text(id, cycle),
                ..Default::default()
            },
        })
        .collect();
    context.previous_own_proposal = Some(own.clone());
    context
}

/// Drives one seat through the whole job and returns every request it sent.
async fn run_job(path: Path) -> Vec<Sent> {
    run_job_with(path.config(), path).await
}

async fn run_job_with(config: AgentConfig, path: Path) -> Vec<Sent> {
    let endpoint = ScriptedEndpoint::start(path.text_calls()).await;
    let seat = ProposerEvaluatorAgent::new(
        config.clone(),
        Box::new(OpenAICompatibleModel::new(
            endpoint.server.uri(),
            "scripted-key".to_string(),
            None,
        )),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    );
    let store = Arc::new(common::JobStore::default());

    let mut sent: Vec<Sent> = Vec::new();
    let mut label = |cycle: u32, phase: &'static str, bodies: Vec<Value>| {
        let from = sent.len();
        for (step, body) in bodies.into_iter().skip(from).enumerate() {
            sent.push(Sent {
                cycle,
                phase,
                step,
                body,
            });
        }
    };

    let mut previous: Option<Proposal> = None;
    for cycle in 1..=CYCLES {
        endpoint.script(propose_script(cycle));
        let own = seat
            .propose(&propose_context(cycle, &store, previous.as_ref()))
            .await
            .unwrap_or_else(|e| panic!("{path:?} cycle {cycle} propose: {e:#}"));
        label(cycle, "propose", endpoint.bodies());

        endpoint.script(evaluate_script(cycle));
        seat.evaluate(&evaluate_context(cycle, &store, &own))
            .await
            .unwrap_or_else(|e| panic!("{path:?} cycle {cycle} evaluate: {e:#}"));
        label(cycle, "evaluate", endpoint.bodies());

        store.finish_round(
            cycle,
            &[
                (config.name.as_str(), own.content.as_str()),
                ("Peer_A", &candidate_text("Candidate_A", cycle)),
            ],
        );
        previous = Some(own);
    }
    sent
}

/// Prints the table and returns, per cycle, the share of request bytes that
/// repeat the previous request.
fn report(path: Path, sent: &[Sent]) -> Vec<f64> {
    println!(
        "{:<20} {:>5} {:>8} {:>4} {:>8} {:>8} {:>6}",
        "seat", "cycle", "phase", "step", "len", "lcp", "share"
    );
    let mut per_cycle = vec![(0usize, 0usize); CYCLES as usize];
    let mut previous = String::new();
    for request in sent {
        let text = prompt_text(&request.body);
        let lcp = common_prefix(&previous, &text);
        println!(
            "{:<20} {:>5} {:>8} {:>4} {:>8} {:>8} {:>6.3}",
            format!("{path:?}"),
            request.cycle,
            request.phase,
            request.step,
            text.len(),
            lcp,
            lcp as f64 / text.len().max(1) as f64
        );
        let slot = &mut per_cycle[(request.cycle - 1) as usize];
        slot.0 += lcp;
        slot.1 += text.len();
        previous = text;
    }
    let shares: Vec<f64> = per_cycle
        .iter()
        .map(|(lcp, len)| *lcp as f64 / (*len).max(1) as f64)
        .collect();
    println!(
        "{path:?} share of request bytes repeating the previous request, per cycle: {shares:.3?}"
    );
    shares
}

/// The content of the system message of a request, when it has one.
fn system_message(body: &Value) -> Option<String> {
    messages(body)
        .first()
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].to_string())
}

fn assert_system_message_repeats(sent: &[Sent]) {
    assert!(
        sent.len() > 2 * CYCLES as usize,
        "every phase reached the model"
    );
    let first = system_message(&sent[0].body).expect("a system message");
    for request in sent {
        assert_eq!(
            system_message(&request.body).as_deref(),
            Some(first.as_str()),
            "cycle {} {} step {}",
            request.cycle,
            request.phase,
            request.step
        );
    }
}

#[tokio::test]
async fn native_tool_requests_repeat_the_system_message() {
    let sent = run_job(Path::NativeTools).await;
    report(Path::NativeTools, &sent);
    assert_system_message_repeats(&sent);
}

#[tokio::test]
async fn merged_system_prompt_requests_are_measured() {
    let sent = run_job(Path::MergedSystemPrompt).await;
    report(Path::MergedSystemPrompt, &sent);
    assert!(sent.iter().all(|r| system_message(&r.body).is_none()));
}

/// A seat that calls tools as text has the tool list in its system message,
/// so the same tools in every request keep that message the same.
#[tokio::test]
async fn text_tool_requests_repeat_the_system_message() {
    let sent = run_job(Path::TextTools).await;
    report(Path::TextTools, &sent);
    assert!(sent.iter().all(|r| serialised(&r.body, "tools").is_empty()));
    assert_system_message_repeats(&sent);
}

#[tokio::test]
async fn nous_tool_requests_repeat_the_system_message() {
    let sent = run_job(Path::NousTools).await;
    report(Path::NousTools, &sent);
    assert!(sent.iter().all(|r| serialised(&r.body, "tools").is_empty()));
    assert_system_message_repeats(&sent);
}

/// Every request of a job declares the same tools: the readers from the
/// first round on and both submission tools in every phase.
#[tokio::test]
async fn tool_definitions_are_identical_in_every_request_of_a_job() {
    let sent = run_job(Path::NativeTools).await;
    let first = serialised(&sent[0].body, "tools");
    for name in [
        "submit_proposal",
        "submit_batch_evaluation",
        "read_proposal",
        "read_critiques",
        "read_own_proposal",
        "search_deliberation",
    ] {
        assert!(
            first.contains(&format!("\"name\":\"{name}\"")),
            "{name} is declared in the first request"
        );
    }
    for request in &sent {
        assert_eq!(
            serialised(&request.body, "tools"),
            first,
            "cycle {} {} step {}",
            request.cycle,
            request.phase,
            request.step
        );
    }
}

/// A seat that starts each phase afresh opens the first user turn with the
/// date and the task and closes it with the round and phase, so the
/// proposals of every cycle share their start up to the end of the task.
#[tokio::test]
async fn every_fresh_proposal_turn_opens_with_the_same_task() {
    let mut config = Path::NativeTools.config();
    config.conversation.append_only_requests = false;
    let sent = run_job_with(config, Path::NativeTools).await;
    let first_turn = |request: &Sent| -> String {
        messages(&request.body)
            .iter()
            .find(|m| m["role"] == "user")
            .and_then(|m| m["content"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    let opening: Vec<String> = sent
        .iter()
        .filter(|r| r.phase == "propose" && r.step == 0)
        .map(first_turn)
        .collect();
    assert_eq!(opening.len(), CYCLES as usize);
    let task_end = opening[0]
        .find("</task>")
        .expect("the turn carries the task")
        + "</task>".len();
    for turn in &opening[1..] {
        assert!(
            common_prefix(&opening[0], turn) >= task_end,
            "the task is not at the shared start:\n{turn}"
        );
    }
    for request in sent.iter().filter(|r| r.step == 0) {
        let turn = first_turn(request);
        let footer = turn.find("<turn>").expect("a turn footer");
        assert!(
            turn[footer..].contains(&format!("Round {} of {CYCLES}.", request.cycle)),
            "the footer states the round: {turn}"
        );
        assert!(
            turn.find("<task>").is_none_or(|task| task < footer),
            "the footer follows the task: {turn}"
        );
    }
}

/// `later` starts with every message of `earlier`, unchanged, and adds more.
fn assert_extends(earlier: &Sent, later: &Sent) {
    let (before, after) = (messages(&earlier.body), messages(&later.body));
    let at = format!(
        "cycle {} {} step {} -> cycle {} {} step {}",
        earlier.cycle, earlier.phase, earlier.step, later.cycle, later.phase, later.step
    );
    assert!(after.len() > before.len(), "{at}: no message was added");
    for (i, (was, is)) in before.iter().zip(&after).enumerate() {
        assert_eq!(was, is, "{at}: message {i} changed");
    }
}

/// Inside one phase, retries included, each request is the previous one
/// plus the messages since.
async fn assert_phases_are_append_only(path: Path) {
    let sent = run_job(path).await;
    report(path, &sent);
    for pair in sent.windows(2) {
        if (pair[0].cycle, pair[0].phase) == (pair[1].cycle, pair[1].phase) {
            assert_extends(&pair[0], &pair[1]);
        }
    }
}

#[tokio::test]
async fn native_tool_phases_are_append_only() {
    assert_phases_are_append_only(Path::NativeTools).await;
}

#[tokio::test]
async fn merged_system_prompt_phases_are_append_only() {
    assert_phases_are_append_only(Path::MergedSystemPrompt).await;
}

#[tokio::test]
async fn text_tool_phases_are_append_only() {
    assert_phases_are_append_only(Path::TextTools).await;
}

#[tokio::test]
async fn nous_tool_phases_are_append_only() {
    assert_phases_are_append_only(Path::NousTools).await;
}

#[tokio::test]
async fn the_last_steps_keep_every_tool_and_accept_only_the_submission() {
    let endpoint = ScriptedEndpoint::start(false).await;
    let mut config = Path::NativeTools.config();
    config.max_react_iterations = Some(4);
    let seat = ProposerEvaluatorAgent::new(
        config,
        Box::new(OpenAICompatibleModel::new(
            endpoint.server.uri(),
            "scripted-key".to_string(),
            None,
        )),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    );
    let note = || {
        Reply::Call(
            "update_scratchpad",
            json!({"content": "note", "mode": "append"}).to_string(),
        )
    };
    endpoint.script([
        note(),
        note(),
        Reply::Call(
            "submit_proposal",
            json!({"thought_process": "t", "solution_content": "s"}).to_string(),
        ),
    ]);
    let store = Arc::new(common::JobStore::default());
    seat.propose(&propose_context(1, &store, None))
        .await
        .expect("the submission is accepted");

    let bodies = endpoint.bodies();
    assert_eq!(bodies.len(), 3);
    let tools = serialised(&bodies[0], "tools");
    assert!(bodies.iter().all(|b| serialised(b, "tools") == tools));
    let last = messages(&bodies[2]);
    let notes = last
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("Only `submit_proposal` is accepted"))
        })
        .count();
    assert_eq!(notes, 1, "the note is written once");
    let refused = last
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .any(|c| c.contains("withdrawn"));
    assert!(
        refused,
        "a non-submission call in the last steps is refused"
    );
}

/// Across the whole job, phases and cycles included, each request is the
/// previous one plus new messages at its end.
async fn assert_job_is_append_only(path: Path) -> Vec<Sent> {
    let sent = run_job(path).await;
    report(path, &sent);
    for pair in sent.windows(2) {
        assert_extends(&pair[0], &pair[1]);
    }
    sent
}

#[tokio::test]
async fn native_tool_requests_extend_the_previous_request() {
    assert_job_is_append_only(Path::NativeTools).await;
}

#[tokio::test]
async fn merged_system_prompt_requests_extend_the_previous_request() {
    assert_job_is_append_only(Path::MergedSystemPrompt).await;
}

/// Seats that call tools as text often run chat templates that require
/// user and assistant turns to alternate.
fn assert_turns_alternate(sent: &[Sent]) {
    let last = messages(&sent.last().expect("requests").body);
    for pair in last.windows(2) {
        assert_ne!(pair[0]["role"], pair[1]["role"], "{pair:?}");
    }
}

#[tokio::test]
async fn text_tool_requests_extend_the_previous_request() {
    let sent = assert_job_is_append_only(Path::TextTools).await;
    assert_turns_alternate(&sent);
}

#[tokio::test]
async fn nous_tool_requests_extend_the_previous_request() {
    let sent = assert_job_is_append_only(Path::NousTools).await;
    assert_turns_alternate(&sent);
}

#[tokio::test]
async fn a_seat_reports_the_cached_input_its_provider_counted() {
    let endpoint = ScriptedEndpoint::start(false).await;
    let seat = ProposerEvaluatorAgent::new(
        Path::NativeTools.config(),
        Box::new(OpenAICompatibleModel::new(
            endpoint.server.uri(),
            "scripted-key".to_string(),
            None,
        )),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    );
    let store = Arc::new(common::JobStore::default());
    endpoint.script(propose_script(1));
    let own = seat
        .propose(&propose_context(1, &store, None))
        .await
        .expect("propose");
    let proposed = endpoint.bodies().len();
    endpoint.script(evaluate_script(1));
    let evaluations = seat
        .evaluate(&evaluate_context(1, &store, &own))
        .await
        .expect("evaluate");

    let bodies = endpoint.bodies();
    let counted: u32 = (proposed..bodies.len())
        .map(|i| {
            (common_prefix(&prompt_text(&bodies[i - 1]), &prompt_text(&bodies[i]))
                / common::CHARS_PER_TOKEN) as u32
        })
        .sum();
    let reported = evaluations[0]
        .1
        .token_usage
        .as_ref()
        .and_then(|u| u.cached_tokens);
    assert!(
        counted > 0,
        "the evaluation repeats the proposal's requests"
    );
    assert_eq!(reported, Some(counted));
}
