use super::CodexAgent;
use crate::agents::AgentContext;
use crate::agents::config::{AgentConfig, CodexProviderConfig};
use std::sync::Arc;

fn args(pairs: &[(&str, &str)]) -> Vec<String> {
    let agent = CodexAgent::new(
        AgentConfig {
            name: "runtime-1".into(),
            provider_id: "codex_cli".into(),
            model_name: "gpt-test".into(),
            ..Default::default()
        },
        CodexProviderConfig::default(),
        Arc::new(crate::prompts::defaults::DefaultPromptSet::new()),
    );
    let ctx = AgentContext {
        task_description: "task".into(),
        variables: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Default::default()
    };
    agent.build_args(&ctx, 1, None)
}

fn model_arg(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|a| a == "--model")?;
    args.get(at + 1).map(String::as_str)
}

#[test]
fn a_codex_seat_runs_the_model_its_job_names() {
    let args = args(&[("model.runtime-1", "gpt-5-mini@runtime-1")]);
    assert_eq!(model_arg(&args), Some("gpt-5-mini"));
}

#[test]
fn a_codex_seat_keeps_its_configured_model_otherwise() {
    assert_eq!(model_arg(&args(&[])), Some("gpt-test"));
    assert_eq!(
        model_arg(&args(&[("model.runtime-2", "gpt-5-mini@x")])),
        Some("gpt-test")
    );
    assert_eq!(
        model_arg(&args(&[("model.runtime-1", "gpt 5@x")])),
        Some("gpt-test")
    );
}
