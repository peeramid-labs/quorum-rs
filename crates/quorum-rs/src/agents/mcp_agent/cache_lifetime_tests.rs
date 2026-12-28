use super::{ClaudeAgent, PROMPT_CACHE_TTL_ENV};
use crate::agents::config::ClaudeProviderConfig;
use crate::agents::session_store::{RunUsage, SessionStore};
use crate::agents::{AgentConfig, AgentContext, NsedAgent};
use crate::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource, CacheRules};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn offered() -> Vec<String> {
    CacheRuleRegistry::shipped()
        .rules("claude", "sonnet")
        .lifetimes
}

fn default_lifetime() -> String {
    offered()[0].clone()
}

fn long_lifetime() -> String {
    offered()[1].clone()
}

fn agent(claude_config: ClaudeProviderConfig) -> ClaudeAgent {
    ClaudeAgent::new(
        AgentConfig {
            name: format!("cache-lifetime-{}", uuid::Uuid::new_v4().simple()),
            provider_id: "claude_cli".to_string(),
            model_name: "sonnet".to_string(),
            ..Default::default()
        },
        claude_config,
        Arc::new(crate::prompts::defaults::DefaultPromptSet::new()),
    )
}

/// A seat whose `claude` is a fake that writes the prompt cache variable it
/// was started with, or `unset`, to the file it returns.
fn seat_with_fake_cli(
    env: &[(&str, &str)],
) -> (ClaudeAgent, tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("ttl");
    crate::test_program::write_program(
        &dir.path().join("claude"),
        &format!(
            "#!/bin/sh\ncat > /dev/null\nprintf '%s' \"${{{PROMPT_CACHE_TTL_ENV}-unset}}\" > \"$TTL_SEEN\"\n"
        ),
    );
    let mut config = ClaudeProviderConfig {
        working_dir: Some(dir.path().to_path_buf()),
        timeout_secs: Some(30),
        ..Default::default()
    };
    config.env.insert(
        "PATH".into(),
        format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        ),
    );
    config
        .env
        .insert("TTL_SEEN".into(), seen.display().to_string());
    for (k, v) in env {
        config.env.insert((*k).to_string(), (*v).to_string());
    }
    (agent(config), dir, seen)
}

/// What the fake CLI saw after one propose call, which fails because the
/// fake submits nothing.
async fn seen_by_cli(agent: &ClaudeAgent, seen: &std::path::Path) -> String {
    assert!(agent.propose(&AgentContext::default()).await.is_err());
    std::fs::read_to_string(seen).unwrap()
}

#[tokio::test]
async fn a_configured_lifetime_is_exported_to_the_cli() {
    let (agent, _dir, seen) = seat_with_fake_cli(&[]);
    let agent = agent
        .with_cache_lifetime(Some(long_lifetime().as_str()))
        .unwrap();
    assert_eq!(seen_by_cli(&agent, &seen).await, long_lifetime());
}

#[tokio::test]
async fn no_configured_lifetime_exports_nothing() {
    let (agent, _dir, seen) = seat_with_fake_cli(&[]);
    let agent = agent.with_cache_lifetime(None).unwrap();
    let inherited = std::env::var(PROMPT_CACHE_TTL_ENV).unwrap_or_else(|_| "unset".into());
    assert_eq!(seen_by_cli(&agent, &seen).await, inherited);
}

#[tokio::test]
async fn the_operator_env_entry_wins_over_the_configured_lifetime() {
    let (agent, _dir, seen) =
        seat_with_fake_cli(&[(PROMPT_CACHE_TTL_ENV, default_lifetime().as_str())]);
    let agent = agent
        .with_cache_lifetime(Some(long_lifetime().as_str()))
        .unwrap();
    assert_eq!(seen_by_cli(&agent, &seen).await, default_lifetime());
}

#[test]
fn a_lifetime_claude_code_does_not_accept_is_refused() {
    let err = agent(ClaudeProviderConfig::default())
        .with_cache_lifetime(Some("30m"))
        .unwrap_err()
        .to_string();
    for named in ["cache_lifetime".to_string(), "30m".to_string()]
        .into_iter()
        .chain(offered())
    {
        assert!(err.contains(&named), "{named} in {err}");
    }
}

fn lifetime(name: String) -> Duration {
    Duration::from_secs(
        CacheRules {
            lifetimes: vec![name],
            ..Default::default()
        }
        .lifetime_secs(None),
    )
}

fn result_line() -> String {
    serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false, "result": "",
        "usage": {"input_tokens": 10, "output_tokens": 2,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
    })
    .to_string()
}

/// `cache_reads_expected` of a run that resumes the session after `wait`.
async fn reads_expected_after(agent: &ClaudeAgent, wait: Duration) -> u32 {
    let dir = tempfile::tempdir().unwrap();
    let mut agent = agent.clone();
    agent.run_usage = RunUsage::new(SessionStore::with_path(dir.path().join("s.json")));
    let ctx = AgentContext {
        session_id: Some("job-cache-lifetime".into()),
        ..Default::default()
    };
    let session = ClaudeAgent::claude_session_uuid_for(&agent.name, ctx.claude_session_key());
    agent
        .record_usage(&session, &result_line(), Instant::now(), false)
        .await;
    agent.take_cache(&ctx);
    agent
        .record_usage(&session, &result_line(), Instant::now() + wait, true)
        .await;
    agent.take_cache(&ctx).reads_expected
}

#[tokio::test]
async fn the_configured_lifetime_decides_the_expected_read() {
    let short = lifetime(default_lifetime());
    let wait = short + (lifetime(long_lifetime()) - short) / 2;

    let hour = agent(ClaudeProviderConfig::default())
        .with_cache_lifetime(Some(long_lifetime().as_str()))
        .unwrap();
    assert_eq!(reads_expected_after(&hour, wait).await, 1);

    let unset = agent(ClaudeProviderConfig::default());
    assert_eq!(reads_expected_after(&unset, wait).await, 0);
}

#[tokio::test]
async fn the_operator_env_entry_decides_the_expected_read() {
    let short = lifetime(default_lifetime());
    let wait = short + (lifetime(long_lifetime()) - short) / 2;
    let mut config = ClaudeProviderConfig::default();
    config
        .env
        .insert(PROMPT_CACHE_TTL_ENV.into(), long_lifetime());
    assert_eq!(reads_expected_after(&agent(config), wait).await, 1);
}
