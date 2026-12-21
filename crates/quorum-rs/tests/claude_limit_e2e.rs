//! A `claude` agent whose model account is at its usage limit.
//!
//! A stand-in `claude` program prints the CLI's limit notice and exits 1, on
//! stdout as the `--output-format json` result or on stderr. Through the
//! registry (fleet YAML → the `claude` factory → `propose`) the agent must
//! report the limit, with its reset time, and give up without waiting when
//! the fleet sets no retries, in its `limits:` block or with the legacy
//! `provider_config.limit_retries` key.
//!
//! Run: `cargo test -p quorum-rs --test claude_limit_e2e`

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use quorum_rs::agents::AgentContext;
use quorum_rs::config::{AgentFleetConfig, load_agent_from_config_with_registry};
use quorum_rs::providers::ProviderRegistry;

const NOTICE: &str = "You've hit your 5-hour limit · resets 7am (Europe/Madrid)";

/// The result line `claude --print --output-format json` writes for a turn
/// that ended in an error.
fn json_result() -> String {
    format!(r#"{{"type":"result","subtype":"success","is_error":true,"result":"{NOTICE}"}}"#)
}

/// Writes a `claude` program into `dir` that runs `body` (after reading the
/// prompt when `reads_prompt`).
fn fake_claude(dir: &Path, body: &str, reads_prompt: bool) {
    let read = if reads_prompt {
        "cat > /dev/null\n"
    } else {
        ""
    };
    let bin = dir.join("claude");
    std::fs::write(&bin, format!("#!/bin/sh\n{read}{body}\n")).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Where a fleet sets no retries: YAML lines for the agent and for its
/// `provider_config`.
struct NoRetries {
    agent: &'static str,
    provider_config: &'static str,
}

/// The legacy key inside `provider_config`.
const LEGACY_NO_RETRIES: NoRetries = NoRetries {
    agent: "",
    provider_config: "      limit_retries: 0\n",
};

/// The agent's `limits:` block.
const NO_RETRIES: NoRetries = NoRetries {
    agent: "    limits:\n      retries: 0\n",
    provider_config: "",
};

fn fleet(bin_dir: &Path, retries: &NoRetries) -> AgentFleetConfig {
    let yaml = format!(
        r#"
providers:
  claude_cli:
    type: claude
agents:
  - name: Avatar
    provider_id: claude_cli
    model_name: sonnet
{agent}    provider_config:
      working_dir: "{dir}"
      env:
        PATH: "{dir}:/usr/bin:/bin"
{provider_config}"#,
        dir = bin_dir.display(),
        agent = retries.agent,
        provider_config = retries.provider_config,
    );
    serde_yaml::from_str(&yaml).expect("fleet yaml must parse")
}

async fn propose_error(body: &str, reads_prompt: bool) -> (anyhow::Error, Duration) {
    propose_error_with(body, reads_prompt, &LEGACY_NO_RETRIES).await
}

async fn propose_error_with(
    body: &str,
    reads_prompt: bool,
    retries: &NoRetries,
) -> (anyhow::Error, Duration) {
    let dir = tempfile::tempdir().unwrap();
    fake_claude(dir.path(), body, reads_prompt);
    let registry = ProviderRegistry::with_builtins();
    let (cfg, provider) =
        load_agent_from_config_with_registry(&fleet(dir.path(), retries), "Avatar", &registry)
            .expect("the claude agent loads");
    let agent = registry
        .build_agent("claude", &cfg, &provider)
        .unwrap()
        .expect("the claude factory builds an agent");
    let ctx = AgentContext {
        task_description: "hello".into(),
        session_id: Some(format!("limit-{}", uuid::Uuid::new_v4())),
        total_rounds: 1,
        phase_budget_remaining_secs: 60.0,
        ..Default::default()
    };
    let started = Instant::now();
    let err = agent
        .propose(&ctx)
        .await
        .expect_err("a limited account cannot answer");
    (err, started.elapsed())
}

/// The outermost message names the limit and its reset; the run does not wait.
fn assert_limit(err: &anyhow::Error, took: Duration) {
    let said = err.to_string();
    assert!(
        said.contains("usage limit"),
        "limit not recognised: {err:#}"
    );
    assert!(
        said.contains("7am (Europe/Madrid)"),
        "reset time lost: {err:#}"
    );
    assert!(
        took < Duration::from_secs(30),
        "waited {took:?} with no retries set"
    );
}

#[tokio::test]
async fn a_limit_notice_on_stdout_with_empty_stderr_is_recognised() {
    let (err, took) = propose_error(
        &format!("cat <<'EOF'\n{}\nEOF\nexit 1", json_result()),
        true,
    )
    .await;
    assert_limit(&err, took);
}

#[tokio::test]
async fn a_limit_notice_on_stderr_is_recognised() {
    let (err, took) = propose_error(&format!("echo \"{NOTICE}\" >&2\nexit 1"), true).await;
    assert_limit(&err, took);
}

#[tokio::test]
async fn a_limit_notice_before_the_prompt_is_read_is_recognised() {
    let (err, took) = propose_error(
        &format!("cat <<'EOF'\n{}\nEOF\nexit 1", json_result()),
        false,
    )
    .await;
    assert_limit(&err, took);
}

#[tokio::test]
async fn an_overloaded_model_is_reported_as_not_answering() {
    let (err, took) = propose_error("echo 'overloaded_error: Overloaded' >&2\nexit 1", true).await;
    assert!(
        err.to_string().contains("not answering"),
        "outage not recognised: {err:#}"
    );
    assert!(
        took < Duration::from_secs(30),
        "waited {took:?} with no retries set"
    );
}

#[tokio::test]
async fn the_agents_limits_block_reports_the_limit_at_once() {
    let (err, took) =
        propose_error_with(&format!("echo \"{NOTICE}\" >&2\nexit 1"), true, &NO_RETRIES).await;
    assert_limit(&err, took);
    let notice = err
        .downcast_ref::<quorum_rs::agents::limits::Unavailable>()
        .expect("the notice is attached");
    assert_eq!(notice.reason(), "limit_reached");
}
