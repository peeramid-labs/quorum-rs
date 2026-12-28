//! What a hosted seat sends when it answers a job of one round, against what
//! a council seat sends in the first round of a longer job.
//!
//! Each request is built through the real `OpenAICompatibleModel` against a
//! scripted endpoint that keeps every request body.
//!
//! Run: `cargo test -p quorum-rs --test seat_request_size -- --nocapture`

mod common;

use std::sync::Arc;

use serde_json::{Value, json};

use common::{CHARS_PER_TOKEN, Reply, ScriptedEndpoint, messages, prompt_text, serialised};
use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::{
    AgentContext, CandidateProposal, DeliberationPhase, NsedAgent, Proposal,
    ProposerEvaluatorAgent, UserToolDefinition, UserToolHandlerTrait,
};
use quorum_rs::llms::OpenAICompatibleModel;
use quorum_rs::prompts::PromptSet;
use quorum_rs::prompts::defaults::DefaultPromptSet;

const SEAT: &str = "Seat";
const ONE_WORD_TASK: &str = "Reply with the single word pong.";
const ANSWER: &str = "pong";
const COUNCIL_ROUNDS: u32 = 2;

/// The most bytes of tool block and messages the first request of a
/// one-word task in a job of one round may carry.
const LONE_REQUEST_BUDGET_BYTES: usize = 4_096;

const LONE_SHARE_OF_COUNCIL: f64 = 1.0 / 3.0;

/// The tools that read other seats' work or earlier rounds, and the
/// evaluation's submission tool.
const COUNCIL_ONLY_TOOLS: [&str; 5] = [
    "read_proposal",
    "read_critiques",
    "read_own_proposal",
    "search_deliberation",
    "submit_batch_evaluation",
];

#[derive(Debug, Default)]
struct Answers;

#[async_trait::async_trait]
impl UserToolHandlerTrait for Answers {
    async fn handle_call(&self, _: &str, _: &str, _: u32, _: DeliberationPhase) -> String {
        "answered".to_string()
    }
}

fn lookup_tool(name: &str) -> UserToolDefinition {
    UserToolDefinition {
        name: name.to_string(),
        description: format!("Look up {name} records."),
        parameters: Some(json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        })),
        ..Default::default()
    }
}

fn context(total_rounds: u32, phase: DeliberationPhase) -> AgentContext {
    AgentContext {
        task_description: ONE_WORD_TASK.to_string(),
        round_number: 1,
        total_rounds,
        phase,
        session_id: Some("job-request-size".to_string()),
        issued_at: Some("2026-12-29".to_string()),
        store: Some(Arc::new(common::JobStore::default())),
        ..Default::default()
    }
}

fn with_user_tools(mut context: AgentContext) -> AgentContext {
    context.user_tools = vec![lookup_tool("orders"), lookup_tool("customers")];
    context.user_tool_handler = Some(Arc::new(Answers));
    context
}

fn evaluating(mut context: AgentContext) -> AgentContext {
    context.candidates = ["Candidate_A", "Candidate_B"]
        .iter()
        .map(|id| CandidateProposal {
            id: (*id).to_string(),
            proposal: Proposal {
                thought_process: format!("{id} reasoned."),
                content: format!("{id} answers {ANSWER}."),
                ..Default::default()
            },
        })
        .collect();
    context
}

fn submission() -> Reply {
    Reply::Call(
        "submit_proposal",
        json!({"thought_process": "The task asks for one word.", "solution_content": ANSWER})
            .to_string(),
    )
}

fn evaluation() -> Reply {
    let of = |id: &str| {
        json!({
            "agent_id": id, "endorsement_weight": 50, "justification": "j",
            "is_final_solution": true, "stance": "agree", "claim_assessments": [],
            "disagreements": [], "category_scores": null
        })
    };
    Reply::Call(
        "submit_batch_evaluation",
        json!({"evaluations": [of("Candidate_A"), of("Candidate_B")]}).to_string(),
    )
}

fn seat(endpoint: &ScriptedEndpoint) -> ProposerEvaluatorAgent {
    let config = AgentConfig {
        name: SEAT.to_string(),
        provider_id: "scripted".to_string(),
        model_name: "scripted-model".to_string(),
        use_streaming: false,
        ..Default::default()
    };
    let model = OpenAICompatibleModel::new(endpoint.server.uri(), "scripted-key".into(), None);
    ProposerEvaluatorAgent::new(
        config,
        Box::new(model),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    )
}

/// Proposes with `replies` scripted and returns the proposal and every
/// request body sent.
async fn propose(context: &AgentContext, replies: Vec<Reply>) -> (Proposal, Vec<Value>) {
    let endpoint = ScriptedEndpoint::start(false).await;
    endpoint.script(replies);
    let proposal = seat(&endpoint).propose(context).await.expect("propose");
    (proposal, endpoint.bodies())
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect()
}

fn system_message(body: &Value) -> String {
    messages(body)[0]["content"]
        .as_str()
        .expect("a system message")
        .to_string()
}

fn report(label: &str, body: &Value) {
    let total = prompt_text(body).len();
    println!(
        "{label:<8} bytes {total:>6} (~{:>5} tokens): tools {:>5}, messages {:>5}",
        total / CHARS_PER_TOKEN,
        serialised(body, "tools").len(),
        serialised(body, "messages").len()
    );
}

#[tokio::test]
async fn a_lone_seat_s_request_fits_its_budget_and_its_answer_is_accepted() {
    let (proposal, lone) = propose(
        &context(1, DeliberationPhase::Proposing),
        vec![submission()],
    )
    .await;
    let (_, council) = propose(
        &context(COUNCIL_ROUNDS, DeliberationPhase::Proposing),
        vec![submission()],
    )
    .await;
    report("lone", &lone[0]);
    report("council", &council[0]);

    let (lone_size, council_size) = (prompt_text(&lone[0]).len(), prompt_text(&council[0]).len());
    assert!(
        lone_size <= LONE_REQUEST_BUDGET_BYTES,
        "{lone_size} bytes exceed the budget"
    );
    assert!(
        lone_size as f64 <= council_size as f64 * LONE_SHARE_OF_COUNCIL,
        "{lone_size} of {council_size} bytes"
    );
    assert_eq!(proposal.content, ANSWER);
    assert_eq!(lone.len(), 1, "one request answered the job");

    let names = tool_names(&lone[0]);
    assert!(names.contains(&"submit_proposal".to_string()));
    for name in COUNCIL_ONLY_TOOLS {
        assert!(!names.contains(&name.to_string()), "{name} is declared");
    }
    let system = system_message(&lone[0]);
    assert_eq!(
        Some(system.as_str()),
        DefaultPromptSet::new()
            .get_lone_system_message(SEAT)
            .as_deref()
    );
    assert!(!system.contains("phase=\"evaluating\""));
    assert!(!system.contains("Critique Integration"));
}

#[tokio::test]
async fn a_lone_seat_is_offered_the_job_s_own_tools() {
    let (proposal, lone) = propose(
        &with_user_tools(context(1, DeliberationPhase::Proposing)),
        vec![
            Reply::Call("user_orders", json!({"query": "today"}).to_string()),
            submission(),
        ],
    )
    .await;
    report("lone+2", &lone[0]);
    assert_eq!(proposal.content, ANSWER);
    let names = tool_names(&lone[0]);
    for name in ["user_orders", "user_customers", "submit_proposal"] {
        assert!(names.contains(&name.to_string()), "{name} is missing");
    }
    for name in COUNCIL_ONLY_TOOLS {
        assert!(!names.contains(&name.to_string()), "{name} is declared");
    }
    assert!(system_message(&lone[0]).contains("<external_tools>"));
    assert!(serialised(&lone[1], "messages").contains("answered"));
}

#[tokio::test]
async fn a_council_seat_s_first_proposal_request_opens_like_its_evaluation() {
    let (_, proposing) = propose(
        &with_user_tools(context(COUNCIL_ROUNDS, DeliberationPhase::Proposing)),
        vec![submission()],
    )
    .await;
    let endpoint = ScriptedEndpoint::start(false).await;
    endpoint.script([evaluation()]);
    seat(&endpoint)
        .evaluate(&evaluating(with_user_tools(context(
            COUNCIL_ROUNDS,
            DeliberationPhase::Evaluating,
        ))))
        .await
        .expect("evaluate");
    let judging = endpoint.bodies();

    assert_eq!(
        serialised(&proposing[0], "tools"),
        serialised(&judging[0], "tools")
    );
    assert_eq!(system_message(&proposing[0]), system_message(&judging[0]));
    let names = tool_names(&proposing[0]);
    for name in COUNCIL_ONLY_TOOLS {
        assert!(names.contains(&name.to_string()), "{name} is missing");
    }
    assert!(system_message(&proposing[0]).starts_with(
        &DefaultPromptSet::new().get_system_message(
            SEAT,
            1,
            COUNCIL_ROUNDS as usize,
            DeliberationPhase::Proposing
        )
    ));
}

/// An evaluation in a job of one round is sent the council's request.
#[tokio::test]
async fn an_evaluation_in_a_job_of_one_round_keeps_the_council_s_tools() {
    let endpoint = ScriptedEndpoint::start(false).await;
    endpoint.script([evaluation()]);
    seat(&endpoint)
        .evaluate(&evaluating(context(1, DeliberationPhase::Evaluating)))
        .await
        .expect("evaluate");
    let names = tool_names(&endpoint.bodies()[0]);
    for name in COUNCIL_ONLY_TOOLS {
        assert!(names.contains(&name.to_string()), "{name} is missing");
    }
}

#[tokio::test]
async fn a_lone_seat_that_calls_a_council_tool_is_refused_and_still_answers() {
    let (proposal, sent) = propose(
        &context(1, DeliberationPhase::Proposing),
        vec![
            Reply::Call(
                "read_proposal",
                json!({"agent_id": "Candidate_A", "round": 1}).to_string(),
            ),
            evaluation(),
            submission(),
        ],
    )
    .await;
    assert_eq!(proposal.content, ANSWER);
    assert_eq!(sent.len(), 3);
    let after_reader = serialised(&sent[1], "messages");
    assert!(
        after_reader.contains("Tool `read_proposal` does not exist in this task"),
        "{after_reader}"
    );
    let after_evaluation = serialised(&sent[2], "messages");
    assert!(
        after_evaluation.contains("Tool `submit_batch_evaluation` does not exist in this task"),
        "{after_evaluation}"
    );
}
