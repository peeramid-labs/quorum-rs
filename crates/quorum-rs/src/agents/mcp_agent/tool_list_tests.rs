use super::{ActivePhase, ClaudeAgent, NsedMcpServer};
use crate::agents::config::ClaudeProviderConfig;
use crate::agents::write_contract::WriteLedger;
use crate::agents::{
    AgentConfig, AgentContext, DeliberationPhase, ToolEffect, UserToolDefinition,
    UserToolHandlerTrait,
};
use std::sync::Arc;

#[derive(Debug)]
struct Answers;

#[async_trait::async_trait]
impl UserToolHandlerTrait for Answers {
    async fn handle_call(&self, _: &str, _: &str, _: u32, _: DeliberationPhase) -> String {
        String::new()
    }
}

fn agent() -> ClaudeAgent {
    ClaudeAgent::new(
        AgentConfig {
            name: format!("tool-list-{}", uuid::Uuid::new_v4().simple()),
            provider_id: "claude_cli".to_string(),
            model_name: "sonnet".to_string(),
            ..Default::default()
        },
        ClaudeProviderConfig::default(),
        Arc::new(crate::prompts::defaults::DefaultPromptSet::new()),
    )
}

fn proposal_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": { "reply": { "type": "string" }, "ops": { "type": "array" } },
        "required": ["reply", "ops"]
    })
}

/// A job's context in `phase`, with a read tool and a write tool declared.
fn job_context(phase: DeliberationPhase, schema: Option<serde_json::Value>) -> AgentContext {
    AgentContext {
        session_id: Some("job-tool-list".into()),
        phase,
        forced_proposal_schema: schema,
        user_tools: vec![
            UserToolDefinition {
                name: "ask_user".into(),
                description: "Ask the operator".into(),
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": { "question": { "type": "string" } }
                })),
                ..Default::default()
            },
            UserToolDefinition {
                name: "commit".into(),
                description: "Commit a change".into(),
                effect: Some(ToolEffect::Write {
                    required: false,
                    check: None,
                }),
                ..Default::default()
            },
        ],
        user_tool_handler: Some(Arc::new(Answers)),
        ..Default::default()
    }
}

/// The bytes of the tool list `agent` advertises in `phase` for `ctx`, built
/// as its propose and evaluate calls build the context their server gets.
fn advertised(agent: &ClaudeAgent, phase: ActivePhase, ctx: &AgentContext) -> Vec<u8> {
    let ledger = match phase {
        ActivePhase::Proposing => WriteLedger::for_tools(&ctx.user_tools, Default::default()),
        ActivePhase::Evaluating => None,
    };
    let ctx = ctx.with_write_ledger(&ledger);
    let ctx = agent.with_job_proposal_schema(phase, &ctx);
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let server = NsedMcpServer::new(ctx.into_owned(), phase, None, tx);
    serde_json::to_vec(&server.advertised_tools()).unwrap()
}

#[test]
fn propose_and_evaluate_of_one_job_advertise_the_same_tool_list() {
    let cases = [
        ("no schema", None, None),
        (
            "schema in both phases",
            Some(proposal_schema()),
            Some(proposal_schema()),
        ),
        (
            "schema in the propose phase only",
            Some(proposal_schema()),
            None,
        ),
    ];
    for (case, propose_schema, evaluate_schema) in cases {
        let agent = agent();
        let propose = advertised(
            &agent,
            ActivePhase::Proposing,
            &job_context(DeliberationPhase::Proposing, propose_schema),
        );
        let evaluate = advertised(
            &agent,
            ActivePhase::Evaluating,
            &job_context(DeliberationPhase::Evaluating, evaluate_schema),
        );
        assert_eq!(
            String::from_utf8_lossy(&propose),
            String::from_utf8_lossy(&evaluate),
            "{case}"
        );
    }
}

#[test]
fn the_remembered_schema_is_advertised_on_nsed_propose() {
    let agent = agent();
    advertised(
        &agent,
        ActivePhase::Proposing,
        &job_context(DeliberationPhase::Proposing, Some(proposal_schema())),
    );
    let evaluate: serde_json::Value = serde_json::from_slice(&advertised(
        &agent,
        ActivePhase::Evaluating,
        &job_context(DeliberationPhase::Evaluating, None),
    ))
    .unwrap();
    let propose_tool = evaluate
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "nsed_propose")
        .unwrap();
    assert_eq!(propose_tool["inputSchema"], proposal_schema());
}

#[test]
fn another_job_on_the_same_session_does_not_get_the_remembered_schema() {
    let agent = agent();
    let mut first = job_context(DeliberationPhase::Proposing, Some(proposal_schema()));
    first.conversation_id = Some("thread".into());
    advertised(&agent, ActivePhase::Proposing, &first);

    let mut next = job_context(DeliberationPhase::Evaluating, None);
    next.conversation_id = Some("thread".into());
    next.session_id = Some("job-next".into());
    let ctx = agent.with_job_proposal_schema(ActivePhase::Evaluating, &next);
    assert_eq!(ctx.forced_proposal_schema, None);
}

#[test]
fn a_propose_phase_without_a_schema_forgets_the_one_remembered() {
    let agent = agent();
    advertised(
        &agent,
        ActivePhase::Proposing,
        &job_context(DeliberationPhase::Proposing, Some(proposal_schema())),
    );
    advertised(
        &agent,
        ActivePhase::Proposing,
        &job_context(DeliberationPhase::Proposing, None),
    );
    let evaluate = job_context(DeliberationPhase::Evaluating, None);
    let ctx = agent.with_job_proposal_schema(ActivePhase::Evaluating, &evaluate);
    assert_eq!(ctx.forced_proposal_schema, None);
}
