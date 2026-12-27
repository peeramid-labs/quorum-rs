//! The model a job names for a CLI seat through `model.<agent name>`.

use quorum_rs::ClaudeAgent;
use quorum_rs::agents::config::ClaudeProviderConfig;
use quorum_rs::agents::{AgentConfig, AgentContext, job_model};
use quorum_rs::prompts::defaults::DefaultPromptSet;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn the_service_suffix_is_removed() {
    let v = vars(&[("model.runtime-1", "haiku@runtime-1")]);
    assert_eq!(job_model(&v, "runtime-1").as_deref(), Some("haiku"));
}

#[test]
fn only_the_last_at_part_is_the_service() {
    let v = vars(&[("model.runtime-1", "vertex/claude-sonnet-5@eu@svc")]);
    assert_eq!(
        job_model(&v, "runtime-1").as_deref(),
        Some("vertex/claude-sonnet-5@eu")
    );
}

#[test]
fn a_value_without_a_service_is_the_model() {
    let v = vars(&[("model.runtime-1", "claude-opus-4[1m]")]);
    assert_eq!(
        job_model(&v, "runtime-1").as_deref(),
        Some("claude-opus-4[1m]")
    );
}

#[test]
fn absent_blank_or_another_agents_variable_gives_none() {
    assert_eq!(job_model(&vars(&[]), "runtime-1"), None);
    assert_eq!(
        job_model(&vars(&[("model.runtime-1", "  ")]), "runtime-1"),
        None
    );
    assert_eq!(
        job_model(&vars(&[("model.runtime-1", "@runtime-1")]), "runtime-1"),
        None
    );
    assert_eq!(
        job_model(
            &vars(&[("model.runtime-2", "haiku@runtime-2")]),
            "runtime-1"
        ),
        None
    );
}

#[test]
fn a_malformed_model_gives_none() {
    for bad in [
        "hai ku@svc",
        "haiku;rm -rf@svc",
        "--dangerously-skip-permissions@svc",
        "haiku\n@svc",
    ] {
        let v = vars(&[("model.runtime-1", bad)]);
        assert_eq!(job_model(&v, "runtime-1"), None, "{bad:?}");
    }
    let long = format!("{}@svc", "a".repeat(101));
    assert_eq!(
        job_model(&vars(&[("model.runtime-1", &long)]), "runtime-1"),
        None
    );
    let max = format!("{}@svc", "a".repeat(100));
    assert_eq!(
        job_model(&vars(&[("model.runtime-1", &max)]), "runtime-1"),
        Some("a".repeat(100))
    );
}

fn claude_command(variables: BTreeMap<String, String>) -> Vec<String> {
    let agent = ClaudeAgent::new(
        AgentConfig {
            name: "runtime-1".into(),
            provider_id: "claude_cli".into(),
            model_name: "sonnet".into(),
            ..AgentConfig::default()
        },
        ClaudeProviderConfig::default(),
        Arc::new(DefaultPromptSet::new()),
    );
    let ctx = AgentContext {
        task_description: "task".into(),
        variables,
        ..Default::default()
    };
    agent.build_command(&ctx, Path::new("mcp.json")).0
}

fn model_arg(cmd: &[String]) -> Option<&str> {
    let at = cmd.iter().position(|a| a == "--model")?;
    cmd.get(at + 1).map(String::as_str)
}

#[test]
fn a_claude_seat_runs_the_model_its_job_names() {
    let cmd = claude_command(vars(&[("model.runtime-1", "haiku@runtime-1")]));
    assert_eq!(model_arg(&cmd), Some("haiku"));
}

#[test]
fn a_claude_seat_keeps_its_configured_model_otherwise() {
    assert_eq!(model_arg(&claude_command(vars(&[]))), Some("sonnet"));
    assert_eq!(
        model_arg(&claude_command(vars(&[("model.runtime-2", "haiku@x")]))),
        Some("sonnet")
    );
    assert_eq!(
        model_arg(&claude_command(vars(&[("model.runtime-1", "ha iku@x")]))),
        Some("sonnet")
    );
}
