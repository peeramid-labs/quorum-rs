use super::ClaudeAgent;
use crate::agents::AgentContext;
use crate::agents::config::ClaudeProviderConfig;
use crate::agents::session_store::{RunUsage, SessionStore};
use std::sync::Arc;
use std::time::Instant;

/// The result line of `claude --print --output-format json` for a session
/// that has read `cached` input tokens from cache so far.
fn result(cached: u64) -> String {
    serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false, "result": "",
        "usage": {"input_tokens": 10, "output_tokens": 2,
            "cache_read_input_tokens": cached, "cache_creation_input_tokens": 0}
    })
    .to_string()
}

#[tokio::test]
async fn a_claude_phase_counts_its_runs_and_expects_a_read_only_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let name = format!("cache-agent-{}", uuid::Uuid::new_v4().simple());
    let mut agent = ClaudeAgent::new(
        crate::agents::AgentConfig {
            name: name.clone(),
            provider_id: "claude_cli".to_string(),
            model_name: "sonnet".to_string(),
            ..Default::default()
        },
        ClaudeProviderConfig::default(),
        Arc::new(crate::prompts::defaults::DefaultPromptSet::new()),
    );
    agent.run_usage = RunUsage::new(SessionStore::with_path(dir.path().join("s.json")));
    let ctx = AgentContext {
        session_id: Some("room-cache".into()),
        ..Default::default()
    };
    let uuid = ClaudeAgent::claude_session_uuid_for(&name, ctx.claude_session_key());

    agent
        .record_usage(&uuid, &result(0), Instant::now(), false)
        .await;
    let fresh = agent.take_cache(&ctx);
    assert_eq!(
        (fresh.requests, fresh.reads_expected, fresh.reads),
        (1, 0, 0)
    );

    agent
        .record_usage(&uuid, &result(0), Instant::now(), true)
        .await;
    agent
        .record_usage(&uuid, &result(40), Instant::now(), true)
        .await;
    let resumed = agent.take_cache(&ctx);
    assert_eq!(
        (resumed.requests, resumed.reads_expected, resumed.reads),
        (2, 2, 1),
        "two resumed runs within the lifetime; the second read from cache"
    );
    assert!(resumed.longest_gap_secs.is_some());
    assert_eq!(agent.take_cache(&ctx), Default::default(), "taken once");
}
