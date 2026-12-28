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
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

use common::{Reply, ScriptedEndpoint, common_prefix, messages, prompt_text, serialised};
use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::write_contract::WITHHELD_REPLY;
use quorum_rs::agents::{
    AgentContext, CandidateProposal, DeliberationPhase, NsedAgent, Proposal, ProposedWrite,
    ProposerEvaluatorAgent, ToolEffect, UserToolDefinition, UserToolHandlerTrait,
};
use quorum_rs::llms::OpenAICompatibleModel;
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::providers::cache_rules::{CacheRuleSet, CacheRuleSource};

const TASK: &str = "Choose a sorting algorithm for a list of a million integers.";
const CYCLES: u32 = 3;
const SESSION: &str = "job-prefix-3c";
const ISSUED_AT: &str = "2026-12-24";

const MESSAGES_ROUTE: &str = "https://api.anthropic.com/v1";

/// "You can define up to 4 cache breakpoints"
/// (<https://platform.claude.com/docs/en/build-with-claude/prompt-caching>).
const MESSAGES_BREAKPOINT_LIMIT: usize = 4;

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
    /// Native tool calls on Anthropic's Messages wire.
    MessagesApi,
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
        match self {
            Path::NativeTools | Path::MessagesApi => {}
            Path::MergedSystemPrompt => config.merge_system_prompt = true,
            Path::TextTools => config.disable_native_tools = true,
            Path::NousTools => {
                config.disable_native_tools = true;
                config.tool_format = Some("nous".to_string());
            }
        }
        config
    }

    async fn endpoint(self) -> ScriptedEndpoint {
        match self {
            Path::MessagesApi => ScriptedEndpoint::start_messages().await,
            _ => ScriptedEndpoint::start(self.text_calls()).await,
        }
    }

    fn model(self, endpoint: &ScriptedEndpoint) -> OpenAICompatibleModel {
        let uri = endpoint.server.uri();
        match self {
            Path::MessagesApi => OpenAICompatibleModel::new(
                uri,
                "scripted-key".to_string(),
                Some("anthropic".into()),
            )
            .with_cache_rules_of(MESSAGES_ROUTE),
            _ => OpenAICompatibleModel::new(uri, "scripted-key".to_string(), None),
        }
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
    run_job_on(config, path, None).await
}

/// Drives one seat through the whole job with the cache rules of `route`,
/// when one is named, applied to its requests.
async fn run_job_on(config: AgentConfig, path: Path, route: Option<&str>) -> Vec<Sent> {
    run_job_declaring(config, path, route, None).await.0
}

/// Drives one seat through the whole job with the cache rules of `route`,
/// when one is named, applied to its requests; with `declared`, the job
/// declares the `commit` write tool and the seat calls it first in every
/// phase. Returns every request and the proposals handed in.
async fn run_job_declaring(
    config: AgentConfig,
    path: Path,
    route: Option<&str>,
    declared: Option<Arc<Dispatches>>,
) -> (Vec<Sent>, Vec<Proposal>) {
    let declare = |mut context: AgentContext| {
        if let Some(handler) = &declared {
            context.user_tools = vec![commit_tool()];
            context.user_tool_handler = Some(handler.clone());
        }
        context
    };
    let script = |phase: &str, cycle: u32, replies: Vec<Reply>| -> Vec<Reply> {
        let commit = declared.as_ref().map(|_| commit_call(path, phase, cycle));
        commit.into_iter().chain(replies).collect()
    };
    let endpoint = path.endpoint().await;
    let mut model = path.model(&endpoint);
    if let Some(route) = route {
        model = model.with_cache_rules_of(route);
    }
    let seat = ProposerEvaluatorAgent::new(
        config.clone(),
        Box::new(model),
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
    let mut proposals = Vec::new();
    for cycle in 1..=CYCLES {
        endpoint.script(script("propose", cycle, propose_script(cycle)));
        let own = seat
            .propose(&declare(propose_context(cycle, &store, previous.as_ref())))
            .await
            .unwrap_or_else(|e| panic!("{path:?} cycle {cycle} propose: {e:#}"));
        label(cycle, "propose", endpoint.bodies());

        endpoint.script(script("evaluate", cycle, evaluate_script(cycle)));
        seat.evaluate(&declare(evaluate_context(cycle, &store, &own)))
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
        proposals.push(own.clone());
        previous = Some(own);
    }
    (sent, proposals)
}

/// A job's write-tool handler, counting the calls that reach it.
#[derive(Debug, Default)]
struct Dispatches(AtomicUsize);

#[async_trait::async_trait]
impl UserToolHandlerTrait for Dispatches {
    async fn handle_call(
        &self,
        _tool_name: &str,
        _arguments_json: &str,
        _round: u32,
        _phase: DeliberationPhase,
    ) -> String {
        self.0.fetch_add(1, Ordering::SeqCst);
        "dispatched".to_string()
    }
}

fn commit_tool() -> UserToolDefinition {
    UserToolDefinition {
        name: "commit".to_string(),
        description: "Commit a change to the repository.".to_string(),
        parameters: Some(json!({
            "type": "object",
            "properties": {"message": {"type": "string"}},
            "required": ["message"]
        })),
        effect: Some(ToolEffect::Write {
            required: false,
            check: None,
        }),
        ..Default::default()
    }
}

fn commit_message(phase: &str, cycle: u32) -> String {
    format!("feat: {phase} cycle {cycle}")
}

/// A call to the write tool in the form the path reads: the default text
/// format extracts a declared tool's call from a `{"tool", "args"}` object.
fn commit_call(path: Path, phase: &str, cycle: u32) -> Reply {
    let args = json!({"message": commit_message(phase, cycle)});
    match path {
        Path::TextTools => Reply::Text(json!({"tool": "user_commit", "args": args}).to_string()),
        _ => Reply::Call("user_commit", args.to_string()),
    }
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

#[tokio::test]
async fn a_seat_s_proposal_and_evaluation_requests_carry_the_same_system_message_and_tool_block() {
    let sent = run_job(Path::NativeTools).await;
    let proposal = sent
        .iter()
        .find(|r| r.phase == "propose")
        .expect("a proposal request");
    for evaluation in sent.iter().filter(|r| r.phase == "evaluate") {
        assert_eq!(
            system_message(&evaluation.body),
            system_message(&proposal.body),
            "cycle {} step {}",
            evaluation.cycle,
            evaluation.step
        );
        assert_eq!(
            serialised(&evaluation.body, "tools"),
            serialised(&proposal.body, "tools"),
            "cycle {} step {}",
            evaluation.cycle,
            evaluation.step
        );
    }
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

/// With the switch off, the one user turn of each phase opens with the date
/// and the task and closes with the round and phase, so the proposals of
/// every cycle share their start up to the end of the task.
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

/// A tool whose result is `BIG_RESULT_BYTES` long.
#[derive(Debug, Clone)]
struct BigResult;

/// Production's 90th percentile tool result.
const BIG_RESULT_BYTES: usize = 10_600;

#[async_trait::async_trait]
impl quorum_rs::tools::Tool for BigResult {
    fn name(&self) -> String {
        "read_file".to_string()
    }
    fn schema(&self) -> async_openai::types::ChatCompletionTool {
        async_openai::types::ChatCompletionTool {
            r#type: async_openai::types::ChatCompletionToolType::Function,
            function: async_openai::types::FunctionObject {
                name: "read_file".to_string(),
                description: Some("Read a file of the workspace.".to_string()),
                parameters: Some(
                    json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                ),
                strict: None,
            },
        }
    }
    async fn call(&self, _args: Value) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        Ok("x".repeat(BIG_RESULT_BYTES))
    }
}

/// One proposal loop of a native-tool seat with a file reader, its requests
/// in order.
async fn proposal_loop(config: AgentConfig, script: Vec<Reply>) -> Vec<Value> {
    let endpoint = ScriptedEndpoint::start(false).await;
    let seat = ProposerEvaluatorAgent::new(
        config,
        Box::new(OpenAICompatibleModel::new(
            endpoint.server.uri(),
            "scripted-key".to_string(),
            None,
        )),
        Box::new(DefaultPromptSet::new()),
        vec![Box::new(BigResult)],
        vec![],
    );
    endpoint.script(script);
    let store = Arc::new(common::JobStore::default());
    seat.propose(&propose_context(1, &store, None))
        .await
        .expect("the proposal is submitted");
    endpoint.bodies()
}

fn read_file() -> Reply {
    Reply::Call("read_file", json!({"path": "src/router.rs"}).to_string())
}

fn submit() -> Reply {
    Reply::Call(
        "submit_proposal",
        json!({"thought_process": "t", "solution_content": "s"}).to_string(),
    )
}

#[tokio::test]
async fn a_proposal_loop_s_request_parts_keep_their_recorded_sizes() {
    let bodies = proposal_loop(
        Path::NativeTools.config(),
        vec![read_file(), read_file(), submit()],
    )
    .await;
    let first = messages(&bodies[0]);
    let content = |i: usize| first[i]["content"].as_str().unwrap_or_default().len();
    let mut measured = vec![
        (
            "tool block".to_string(),
            serialised(&bodies[0], "tools").len(),
        ),
        ("system message".to_string(), content(0)),
        ("opening: date and task".to_string(), content(1)),
        ("phase content".to_string(), content(2)),
    ];
    for (i, body) in bodies.iter().enumerate() {
        measured.push((format!("request {}", i + 1), prompt_text(body).len()));
    }
    let table: String = measured
        .iter()
        .map(|(part, bytes)| format!("{part:24} {bytes:7}\n"))
        .collect();
    let recorded: Vec<(String, usize)> = RECORDED_LOOP_PARTS
        .iter()
        .map(|(p, b)| ((*p).to_string(), *b))
        .collect();
    assert_eq!(
        measured, recorded,
        "the loop's parts changed size:\n{table}"
    );
}

/// The recorded sizes in bytes of `a_proposal_loop_s_request_parts_keep_their_recorded_sizes`.
const RECORDED_LOOP_PARTS: &[(&str, usize)] = &[
    ("tool block", 8013),
    ("system message", 3322),
    ("opening: date and task", 393),
    ("phase content", 573),
    ("request 1", 12469),
    ("request 2", 23280),
    ("request 3", 34091),
];

#[tokio::test]
async fn a_clipped_tool_result_leaves_every_earlier_message_unchanged() {
    let mut config = Path::NativeTools.config();
    config.context_window = 8_000;
    let bodies = proposal_loop(config, vec![read_file(), read_file(), submit()]).await;
    let results: Vec<usize> = messages(bodies.last().expect("requests"))
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or_default().len())
        .collect();
    assert!(
        results.iter().all(|&n| n < BIG_RESULT_BYTES),
        "the results were clipped: {results:?}"
    );
    for pair in bodies.windows(2) {
        let (before, after) = (messages(&pair[0]), messages(&pair[1]));
        assert_eq!(after[..before.len()], before[..], "a sent message changed");
    }
}

/// A `compact_history` call folds the loop's earlier tool results: the
/// request after it starts again from the stable opening, which stays.
#[tokio::test]
async fn a_compact_history_call_rewrites_the_loop_and_keeps_the_stable_opening() {
    let bodies = proposal_loop(
        Path::NativeTools.config(),
        vec![
            read_file(),
            read_file(),
            read_file(),
            Reply::Call(
                "compact_history",
                json!({"keep_last_n_calls": 1}).to_string(),
            ),
            Reply::Text("The files agree on the router.".to_string()),
            submit(),
        ],
    )
    .await;
    let loop_requests: Vec<&Value> = bodies
        .iter()
        .filter(|b| !serialised(b, "tools").is_empty())
        .collect();
    let (before, after) = (
        loop_requests[loop_requests.len() - 2],
        loop_requests[loop_requests.len() - 1],
    );
    let (sent, next) = (messages(before), messages(after));
    assert!(
        next.len() < sent.len() || next[..sent.len()] != sent[..],
        "the fold rewrote earlier messages"
    );
    assert_eq!(stable_prefix(after), stable_prefix(loop_requests[0]));
}

/// What every request of the job repeats: the tool block, then the messages
/// up to and including the one that carries the task.
fn stable_prefix(body: &Value) -> (String, Vec<Value>) {
    let all = messages(body);
    let end = all
        .iter()
        .position(|m| content_text(m).contains("<task>"))
        .map_or(0, |i| i + 1);
    (serialised(body, "tools"), all[..end].to_vec())
}

fn content_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
        _ => String::new(),
    }
}

/// Every request of the job opens with the same tool block, system message
/// and task, ahead of anything that changes by round or phase; what follows
/// is the phase's own content, and a phase's first request carries no tool
/// call or result of a finished phase.
async fn assert_requests_open_with_one_stable_prefix(path: Path) {
    let sent = run_job(path).await;
    report(path, &sent);
    let first = stable_prefix(&sent[0].body);
    assert!(!first.1.is_empty(), "the task is in the stable part");
    let stable = serde_json::to_string(&first.1).expect("serialises");
    assert!(
        !stable.contains("</turn>") && !stable.contains("Round 1 of"),
        "the stable part holds nothing of the round: {stable}"
    );
    for request in &sent {
        assert_eq!(
            stable_prefix(&request.body),
            first,
            "cycle {} {} step {}",
            request.cycle,
            request.phase,
            request.step
        );
        if request.step == 0 {
            let carried = messages(&request.body)
                .iter()
                .filter(|m| m["role"] == "tool" || m["role"] == "assistant")
                .count();
            assert_eq!(
                carried, 0,
                "cycle {} {} starts fresh",
                request.cycle, request.phase
            );
        }
    }
}

#[tokio::test]
async fn native_tool_requests_open_with_one_stable_prefix() {
    assert_requests_open_with_one_stable_prefix(Path::NativeTools).await;
}

#[tokio::test]
async fn merged_system_prompt_requests_open_with_one_stable_prefix() {
    assert_requests_open_with_one_stable_prefix(Path::MergedSystemPrompt).await;
}

#[tokio::test]
async fn text_tool_requests_open_with_one_stable_prefix() {
    assert_requests_open_with_one_stable_prefix(Path::TextTools).await;
}

#[tokio::test]
async fn nous_tool_requests_open_with_one_stable_prefix() {
    assert_requests_open_with_one_stable_prefix(Path::NousTools).await;
}

/// A job that declares a write tool: every request of every phase opens with
/// the same tool block, write tool included, and the same stable opening; a
/// write called while evaluating is answered with the refusal, reaches no
/// handler and lands in no proposal.
async fn assert_a_write_tool_keeps_one_tool_block(path: Path) {
    let handler = Arc::new(Dispatches::default());
    let (sent, proposals) =
        run_job_declaring(path.config(), path, None, Some(handler.clone())).await;
    report(path, &sent);
    let first = stable_prefix(&sent[0].body);
    assert!(!first.1.is_empty(), "the task is in the stable part");
    assert!(
        serde_json::to_string(&first)
            .expect("serialises")
            .contains("user_commit"),
        "the write tool is declared in the first request"
    );
    for request in &sent {
        assert_eq!(
            stable_prefix(&request.body),
            first,
            "cycle {} {} step {}",
            request.cycle,
            request.phase,
            request.step
        );
    }
    for cycle in 1..=CYCLES {
        let refused = sent
            .iter()
            .filter(|r| (r.cycle, r.phase) == (cycle, "evaluate"))
            .any(|r| serialised(&r.body, "messages").contains(WITHHELD_REPLY));
        assert!(refused, "cycle {cycle}: the evaluate write is refused");
    }
    assert_eq!(
        handler.0.load(Ordering::SeqCst),
        0,
        "no write reaches the handler"
    );
    for (cycle, proposal) in (1..=CYCLES).zip(&proposals) {
        assert_eq!(
            proposal.writes,
            vec![ProposedWrite {
                tool: "commit".to_string(),
                arguments: json!({"message": commit_message("propose", cycle)}),
            }],
            "cycle {cycle}: only the propose write is recorded"
        );
    }
}

#[tokio::test]
async fn native_tool_requests_keep_one_tool_block_with_a_write_tool() {
    assert_a_write_tool_keeps_one_tool_block(Path::NativeTools).await;
}

#[tokio::test]
async fn merged_system_prompt_requests_keep_one_tool_block_with_a_write_tool() {
    assert_a_write_tool_keeps_one_tool_block(Path::MergedSystemPrompt).await;
}

#[tokio::test]
async fn text_tool_requests_keep_one_tool_block_with_a_write_tool() {
    assert_a_write_tool_keeps_one_tool_block(Path::TextTools).await;
}

#[tokio::test]
async fn nous_tool_requests_keep_one_tool_block_with_a_write_tool() {
    assert_a_write_tool_keeps_one_tool_block(Path::NousTools).await;
}

#[tokio::test]
async fn a_seat_reports_the_cached_input_its_provider_counted() {
    assert_the_seat_reports_the_cached_input(Path::NativeTools).await;
}

/// The Messages API counts cached reads apart from `input_tokens`; the seat
/// reports them as cached input all the same.
#[tokio::test]
async fn a_messages_seat_reports_the_cached_input_its_provider_counted() {
    assert_the_seat_reports_the_cached_input(Path::MessagesApi).await;
}

async fn assert_the_seat_reports_the_cached_input(path: Path) {
    let endpoint = path.endpoint().await;
    let seat = ProposerEvaluatorAgent::new(
        path.config(),
        Box::new(path.model(&endpoint)),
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

fn messages_marker(model: &str) -> Value {
    let mut body = json!({});
    CacheRuleSet::shipped()
        .rules(&format!("{MESSAGES_ROUTE}/messages"), model)
        .apply(&mut body, "", None);
    body["cache_control"].clone()
}

/// The last block of the first user turn: the end of the opening.
fn opening_block(body: &Value) -> Value {
    messages(body)
        .iter()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_array()?.last().cloned())
        .unwrap_or(Value::Null)
}

/// Across three cycles, every Messages request carries the route's marker at
/// the top level and on the end of the opening, within the API's breakpoint
/// limit; the tools, the system blocks and the opening are the same bytes in
/// every request, and inside a phase each request is the previous one plus
/// new turns.
#[tokio::test]
async fn messages_requests_mark_one_stable_opening_and_stay_append_only() {
    let path = Path::MessagesApi;
    let sent = run_job(path).await;
    report(path, &sent);
    let marker = messages_marker(&path.config().model_name);
    assert!(marker.is_object(), "the route's rules name a marker");
    let first = &sent[0].body;
    assert!(first["system"].is_array(), "the system message is a block");
    for request in &sent {
        let body = &request.body;
        let at = format!(
            "cycle {} {} step {}",
            request.cycle, request.phase, request.step
        );
        assert_eq!(body["cache_control"], marker, "{at}");
        assert_eq!(opening_block(body)["cache_control"], marker, "{at}");
        let breakpoints = body.to_string().matches("\"cache_control\"").count();
        assert!(
            breakpoints <= MESSAGES_BREAKPOINT_LIMIT,
            "{at}: {breakpoints}"
        );
        assert!(body.get("session_id").is_none(), "{at}");
        assert_eq!(
            serialised(body, "tools"),
            serialised(first, "tools"),
            "{at}"
        );
        assert_eq!(body["system"], first["system"], "{at}");
        assert_eq!(messages(body)[0], messages(first)[0], "{at}");
    }
    for pair in sent.windows(2) {
        if (pair[0].cycle, pair[0].phase) == (pair[1].cycle, pair[1].phase) {
            assert_extends(&pair[0], &pair[1]);
        }
    }
}

#[tokio::test]
async fn each_messages_request_starts_with_what_the_previous_one_cached() {
    let sent = run_job(Path::MessagesApi).await;
    let first = &sent[0].body;
    let opening = format!(
        "{}{}[{}",
        serialised(first, "tools"),
        serialised(first, "system"),
        serde_json::to_string(&messages(first)[0]).expect("serialises")
    );
    for pair in sent.windows(2) {
        let (before, after) = (prompt_text(&pair[0].body), prompt_text(&pair[1].body));
        let at = format!(
            "cycle {} {} step {}",
            pair[1].cycle, pair[1].phase, pair[1].step
        );
        assert!(after.starts_with(&opening), "{at}");
        if (pair[0].cycle, pair[0].phase) == (pair[1].cycle, pair[1].phase) {
            assert!(after.starts_with(before.trim_end_matches(']')), "{at}");
        }
    }
}

#[test]
fn the_turn_footer_closes_the_turn_with_round_phase_and_hosted_tool() {
    use quorum_rs::prompts::PromptSet;
    let ps = quorum_rs::prompts::defaults::DefaultPromptSet::new();
    let p = ps.get_turn_footer(2, 5, quorum_rs::agents::DeliberationPhase::Proposing);
    assert!(p.starts_with("\n\n<turn>"), "{p}");
    assert!(p.ends_with("</turn>"), "{p}");
    assert!(p.contains("Round 2 of 5. Phase: Proposing."));
    assert!(p.contains("`submit_proposal`"));
    let e = ps.get_turn_footer(3, 5, quorum_rs::agents::DeliberationPhase::Evaluating);
    assert!(e.contains("Phase: Evaluating"));
    assert!(e.contains("`submit_batch_evaluation`"));
    let c = ps.get_turn_footer(5, 5, quorum_rs::agents::DeliberationPhase::ConsensusCheck);
    assert!(c.contains("phase=\"evaluating\""));
    assert!(c.contains("`submit_batch_evaluation`"));
}

/// A proposal schema a middleware declared, which forces the submission
/// call (`tool_choice: required`) on a path with native tools.
fn proposal_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "thought_process": {"type": "string"},
            "solution_content": {"type": "string"}
        }
    })
}

/// One propose and one evaluate phase of a seat on `path` whose tasks
/// declare [`proposal_schema`], with `first` answered before the scripts.
/// Returns each phase's requests in order.
async fn forced_phases(config: AgentConfig, path: Path, first: Option<Reply>) -> [Vec<Value>; 2] {
    let endpoint = ScriptedEndpoint::start(path.text_calls()).await;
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
    let store = Arc::new(common::JobStore::default());
    let mut propose = propose_context(1, &store, None);
    propose.forced_proposal_schema = Some(proposal_schema());
    endpoint.script(first.into_iter().chain(propose_script(1)));
    let own = seat
        .propose(&propose)
        .await
        .unwrap_or_else(|e| panic!("{path:?} propose: {e:#}"));
    let proposed = endpoint.bodies().len();
    let mut evaluate = evaluate_context(1, &store, &own);
    evaluate.forced_proposal_schema = Some(proposal_schema());
    endpoint.script(evaluate_script(1));
    seat.evaluate(&evaluate)
        .await
        .unwrap_or_else(|e| panic!("{path:?} evaluate: {e:#}"));
    let bodies = endpoint.bodies();
    [bodies[..proposed].to_vec(), bodies[proposed..].to_vec()]
}

/// Every request of `phase` carries the same `tool_choice` and tool list.
fn assert_one_choice_and_tool_list(phase: &[Value], at: &str) {
    let tools = serialised(&phase[0], "tools");
    for (step, body) in phase.iter().enumerate() {
        assert_eq!(
            body.get("tool_choice"),
            phase[0].get("tool_choice"),
            "{at} step {step}"
        );
        assert!(
            serialised(body, "tools") == tools,
            "{at} step {step}: the tool list changed"
        );
    }
}

#[tokio::test]
async fn every_request_of_a_phase_carries_one_tool_choice_and_one_tool_list() {
    for path in [
        Path::NativeTools,
        Path::MergedSystemPrompt,
        Path::TextTools,
        Path::NousTools,
    ] {
        let [propose, evaluate] = forced_phases(path.config(), path, None).await;
        assert!(propose.len() > 1 && evaluate.len() > 1, "{path:?}");
        assert_one_choice_and_tool_list(&propose, &format!("{path:?} propose"));
        assert_one_choice_and_tool_list(&evaluate, &format!("{path:?} evaluate"));
        if !path.text_calls() {
            assert_eq!(propose[0]["tool_choice"], "required", "{path:?}");
        }
    }
}

/// A backend that refuses the forced choice gets the same request without
/// it, and every later request of the job leaves the choice out.
#[tokio::test]
async fn a_refused_forced_choice_is_retried_unchanged_and_left_out_for_the_rest_of_the_job() {
    let mut config = Path::NativeTools.config();
    config.model_name = "refuses-a-forced-choice".to_string();
    let refusal = Reply::Refuse("`tool_choice` of `required` is not supported for this model");
    let [propose, evaluate] = forced_phases(config, Path::NativeTools, Some(refusal)).await;

    let (refused, answered) = propose.split_first().expect("requests");
    assert_eq!(refused["tool_choice"], "required");
    let mut relaxed = refused.clone();
    relaxed
        .as_object_mut()
        .expect("an object")
        .remove("tool_choice");
    assert_eq!(answered[0], relaxed, "the retry is the refused request");
    assert_one_choice_and_tool_list(answered, "propose after the refusal");
    assert!(answered[0].get("tool_choice").is_none());
    assert_one_choice_and_tool_list(&evaluate, "evaluate");
    assert!(evaluate[0].get("tool_choice").is_none());
    for pair in answered.windows(2) {
        let (before, after) = (messages(&pair[0]), messages(&pair[1]));
        assert_eq!(after[..before.len()], before[..], "a sent message changed");
    }
}

/// The requests of a phase as each text strategy renders them: the
/// `vllm` XML strategy's messages and the Harmony strategy's tokens, for
/// every pair of consecutive requests of one phase.
async fn rendered_pairs(path: Path) -> Vec<(String, [Value; 2])> {
    use quorum_rs::llms::RequestConfig;
    use quorum_rs::llms::strategies::harmony::HarmonyStrategy;
    use quorum_rs::llms::strategies::xml_regex::XmlRegexStrategy;
    use quorum_rs::llms::strategies::{ChatStrategy, RequestOverrides};

    let config = path.config();
    let request = |body: &Value| RequestConfig {
        messages: serde_json::from_value(body["messages"].clone()).expect("messages"),
        tools: body
            .get("tools")
            .map(|t| serde_json::from_value(t.clone()).expect("tools")),
        tool_choice: None,
        presence_penalty: None,
        service_tier: None,
    };
    let overrides = RequestOverrides::default();
    let strategies: [(&str, Box<dyn ChatStrategy>); 2] = [
        (
            "xml",
            Box::new(XmlRegexStrategy::new(Some("vllm".to_string()))),
        ),
        ("harmony", Box::new(HarmonyStrategy)),
    ];
    let sent = run_job(path).await;
    let mut pairs = Vec::new();
    for pair in sent.windows(2) {
        if (pair[0].cycle, pair[0].phase) != (pair[1].cycle, pair[1].phase) {
            continue;
        }
        for (name, strategy) in &strategies {
            let mut rendered = Vec::new();
            for sent in pair {
                rendered.push(
                    strategy
                        .prepare_request(&config, &request(&sent.body), &overrides)
                        .await
                        .expect("the strategy renders the request"),
                );
            }
            let at = format!(
                "{path:?} {name} cycle {} {} step {}",
                pair[1].cycle, pair[1].phase, pair[1].step
            );
            pairs.push((at, [rendered[0].clone(), rendered[1].clone()]));
        }
    }
    pairs
}

/// The tokens Harmony appends to open the assistant's turn.
async fn harmony_turn_opening() -> Vec<Value> {
    use openai_harmony::chat::{Message, Role};
    use openai_harmony::{HarmonyEncodingName, load_harmony_encoding};
    let encoding =
        tokio::task::spawn_blocking(|| load_harmony_encoding(HarmonyEncodingName::HarmonyGptOss))
            .await
            .expect("the loader runs")
            .expect("the encoding loads");
    encoding
        .render_conversation_for_completion(&Vec::<Message>::new(), Role::Assistant, None)
        .expect("renders")
        .into_iter()
        .map(|t| json!(t))
        .collect()
}

#[tokio::test]
async fn the_xml_and_harmony_strategies_keep_a_phase_s_requests_append_only() {
    let opening = harmony_turn_opening().await;
    for path in [Path::NativeTools, Path::TextTools] {
        for (at, [before, after]) in rendered_pairs(path).await {
            if let Some(before) = before["messages"].as_array() {
                let after = after["messages"].as_array().expect("messages");
                assert!(after.len() > before.len(), "{at}");
                assert_eq!(after[..before.len()], before[..], "{at}");
            } else {
                let (before, after) = (
                    before["prompt"].as_array().expect("tokens"),
                    after["prompt"].as_array().expect("tokens"),
                );
                let kept = before.len() - opening.len();
                assert_eq!(before[kept..], opening[..], "{at}");
                assert_eq!(after[..kept], before[..kept], "{at}");
            }
        }
    }
}

/// Gateway routes whose cache rules add a marker to a seat's requests: one
/// at the top level of the body, one on every content block.
const MARKED_ROUTES: [(&str, &str); 2] = [
    (
        "https://openrouter.ai/api/v1",
        "anthropic/claude-sonnet-5.5",
    ),
    ("https://openrouter.ai/api/v1", "qwen/qwen3.6-plus"),
];

#[tokio::test]
async fn a_gateway_route_s_marked_requests_stay_append_only_with_one_stable_prefix() {
    use quorum_rs::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource, MarkerPlacement};
    for (route, model) in MARKED_ROUTES {
        let path = Path::NativeTools;
        let config = AgentConfig {
            model_name: model.to_string(),
            ..path.config()
        };
        let sent = run_job_on(config, path, Some(route)).await;
        report(path, &sent);
        let rules = CacheRuleRegistry::shipped().rules(route, model);
        let marker = rules.marker.clone().expect("the route marks its requests");
        for request in &sent {
            let carried = match rules.marker_on {
                MarkerPlacement::Request => marker
                    .as_object()
                    .expect("an object")
                    .iter()
                    .all(|(key, value)| request.body.get(key) == Some(value)),
                MarkerPlacement::EachBlock => messages(&request.body)
                    .iter()
                    .all(|m| !m["content"].as_str().is_some_and(|t| !t.is_empty())),
            };
            assert!(carried, "{route} {model}: {}", request.body);
        }
        for pair in sent.windows(2) {
            if (pair[0].cycle, pair[0].phase) == (pair[1].cycle, pair[1].phase) {
                assert_extends(&pair[0], &pair[1]);
            }
        }
        let first = stable_prefix(&sent[0].body);
        assert!(
            !first.1.is_empty(),
            "{route}: the task is in the stable part"
        );
        for request in &sent {
            assert_eq!(
                stable_prefix(&request.body),
                first,
                "{route} {model} cycle {} {} step {}",
                request.cycle,
                request.phase,
                request.step
            );
        }
    }
}
