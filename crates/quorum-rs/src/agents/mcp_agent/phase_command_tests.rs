use super::ClaudeAgent;
use crate::agents::config::{ClaudeProviderConfig, ClaudeSubAgentDef};
use crate::agents::{AgentConfig, AgentContext, DeliberationPhase};
use std::collections::HashMap;
use std::sync::Arc;

/// A seat with every per-request flag of the prefix configured.
fn agent() -> ClaudeAgent {
    ClaudeAgent::new(
        AgentConfig {
            name: "phase-command".to_string(),
            provider_id: "claude_cli".to_string(),
            model_name: "sonnet".to_string(),
            persona: Some("A careful reviewer.".to_string()),
            ..Default::default()
        },
        ClaudeProviderConfig {
            model: Some("sonnet".to_string()),
            allowed_tools: vec!["Read".to_string(), "Grep".to_string()],
            disallowed_tools: vec!["Bash(rm:*)".to_string()],
            add_dirs: vec!["/srv/shared".into()],
            agents: HashMap::from([(
                "checker".to_string(),
                ClaudeSubAgentDef {
                    description: "Checks one claim".to_string(),
                    prompt: "Check the claim.".to_string(),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        },
        Arc::new(crate::prompts::defaults::DefaultPromptSet::new()),
    )
}

fn context(phase: DeliberationPhase) -> AgentContext {
    AgentContext {
        session_id: Some("job-phase-command".into()),
        round_number: 1,
        total_rounds: 3,
        phase,
        ..Default::default()
    }
}

/// The command line a resumed propose run and a resumed evaluate run of one
/// job send is the same: model, session, permissions, `--allowed-tools`,
/// `--disallowed-tools`, `--add-dir` and `--agents`.
#[test]
fn propose_and_evaluate_of_one_job_resume_with_the_same_command() {
    let agent = agent();
    let dir = tempfile::tempdir().unwrap();
    let config = &dir.path().join("mcp.json");
    let (propose, _) = agent.build_command(&context(DeliberationPhase::Proposing), config);
    let (evaluate, _) = agent.build_command(&context(DeliberationPhase::Evaluating), config);
    assert_eq!(propose, evaluate);
    for flag in [
        "--model",
        "--allowed-tools",
        "--disallowed-tools",
        "--agents",
    ] {
        assert!(propose.iter().any(|a| a == flag), "{flag} in {propose:?}");
    }
}

#[test]
fn a_session_started_in_either_phase_gets_the_same_system_prompt() {
    let agent = agent();
    let dir = tempfile::tempdir().unwrap();
    let config = &dir.path().join("mcp.json");
    let (propose, _) = agent.build_command_fresh(&context(DeliberationPhase::Proposing), config);
    let (evaluate, _) = agent.build_command_fresh(&context(DeliberationPhase::Evaluating), config);
    assert_eq!(propose, evaluate);
    assert!(propose.iter().any(|a| a == "--system-prompt"));
}
