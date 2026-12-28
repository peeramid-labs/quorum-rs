//! The `codex` provider: an agent that drives the Codex CLI (`codex exec`).
//!
//! Each phase call starts the in-process MCP server with the deliberation
//! tools, then runs `codex exec --json` with that server added for the one
//! run, the prompt on stdin and the Codex session of this thread resumed.
//! The model submits its result with `nsed_propose` / `nsed_evaluate`; the
//! JSON events on stdout give the session id, the errors and, when the tool
//! call did not reach the server, the arguments to recover it from.
//!
//! Codex signs in with its own `codex login`. This module never reads,
//! stores or passes its credentials; it only asks `codex login status`
//! whether a sign-in exists.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::claude_recovery::{LastFailureKind, RecoveryOutcome, retry_feedback_block};
use super::config::{AgentConfig, CodexProviderConfig};
use super::mcp_agent::{
    ActivePhase, NSED_TOOL_INSTRUCTIONS, context_file_blocks, evaluations_from_mcp,
    evaluator_prompts, extract_evaluate_args, extract_propose_args, proposer_prompts,
    start_http_mcp_server, with_batch_usage,
};
use super::mcp_tools::McpResult;
use super::session_store::{CliRun, RunUsage, SessionStore, UsageTotals};
use super::{AgentContext, Evaluation, NsedAgent, Proposal};
use crate::providers::cli_base::{self, ProcessGroup};

pub const MIN_CODEX_VERSION: &str = "0.178.0";

/// Name of the deliberation MCP server in the Codex configuration.
const MCP_SERVER_NAME: &str = "nsed";

/// What the Codex CLI on this machine can do, as found by [`probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexInstall {
    /// The program could not be started.
    Missing,
    /// The program is older than [`MIN_CODEX_VERSION`].
    TooOld { version: String },
    /// The program is usable; `signed_in` is the answer of
    /// `codex login status`.
    Ready { version: String, signed_in: bool },
}

/// Ask the Codex CLI at `binary` for its version and its sign-in state.
/// Only the exit status of `codex login status` is read, never its output.
pub fn probe(binary: &Path, env: &std::collections::HashMap<String, String>) -> CodexInstall {
    let run = |args: &[&str]| {
        std::process::Command::new(binary)
            .args(args)
            .envs(env)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
    };
    let Ok(out) = run(&["--version"]) else {
        return CodexInstall::Missing;
    };
    if !out.status.success() {
        return CodexInstall::Missing;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text
        .split_whitespace()
        .last()
        .unwrap_or_default()
        .to_string();
    let minimum = semver::Version::parse(MIN_CODEX_VERSION).expect("valid minimum version");
    match semver::Version::parse(&version) {
        Ok(found) if found >= minimum => {}
        _ => return CodexInstall::TooOld { version },
    }
    let signed_in = run(&["login", "status"])
        .map(|o| o.status.success())
        .unwrap_or(false);
    CodexInstall::Ready { version, signed_in }
}

/// Why a Codex run failed, as far as the agent acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexFailure {
    /// Codex has no sign-in for its model provider.
    NotSignedIn,
    /// The plan's usage limit is reached; `resets_at` is Codex's own wording
    /// of the reset time when it gave one, `wait` the time until it.
    UsageLimit {
        resets_at: Option<String>,
        wait: Option<Duration>,
    },
    /// The provider asked to slow down.
    RateLimited,
    /// The model does not exist or the account has no access to it.
    ModelUnavailable(String),
    /// The session to resume is not on disk.
    SessionMissing,
    /// Any other failure, with Codex's message redacted.
    Other(String),
}

impl CodexFailure {
    /// Classify an error message of Codex (a JSON `error` event or stderr).
    fn classify(message: &str) -> Self {
        let lower = message.to_lowercase();
        if lower.contains("no rollout found") || lower.contains("thread/resume failed") {
            return Self::SessionMissing;
        }
        if lower.contains("usage limit") {
            let resets_at = reset_time(message);
            let wait = resets_at
                .as_deref()
                .and_then(|t| wait_until(t, chrono::Local::now()));
            return Self::UsageLimit { resets_at, wait };
        }
        let status = http_status(&lower);
        if lower.contains("rate limit")
            || status == Some(429)
            || lower.contains("too many requests")
        {
            return Self::RateLimited;
        }
        if status == Some(401)
            || lower.contains("unauthorized")
            || lower.contains("not logged in")
            || lower.contains("codex login")
            || lower.contains("incorrect api key")
            || lower.contains("invalid api key")
            || lower.contains("missing api key")
        {
            return Self::NotSignedIn;
        }
        if lower.contains("model")
            && (lower.contains("does not exist")
                || lower.contains("not supported")
                || lower.contains("not available")
                || lower.contains("model_not_found"))
        {
            return Self::ModelUnavailable(cli_base::redact_secrets(message));
        }
        Self::Other(cli_base::redact_secrets(message))
    }
}

impl std::fmt::Display for CodexFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSignedIn => write!(
                f,
                "Codex is not signed in on this machine. Sign in with `codex login` \
                 (ChatGPT plan) or `codex login --with-api-key` (API key), then retry"
            ),
            Self::UsageLimit {
                resets_at: Some(at),
                ..
            } => write!(f, "the Codex plan limit is reached; it resets at {at}"),
            Self::UsageLimit {
                resets_at: None, ..
            } => {
                write!(f, "the Codex plan limit is reached")
            }
            Self::RateLimited => write!(f, "Codex was rate-limited"),
            Self::ModelUnavailable(m) => write!(f, "the model is not available to Codex: {m}"),
            Self::SessionMissing => write!(f, "the Codex session to resume is gone"),
            Self::Other(m) => write!(f, "Codex failed: {m}"),
        }
    }
}

impl std::error::Error for CodexFailure {}

/// The limit a failed Codex phase reported: its plan limit, with the reset
/// time Codex printed, or a rate limit.
pub(crate) fn limit_signal(error: &anyhow::Error) -> Option<super::limits::LimitSignal> {
    use super::limits::{LimitKind, LimitSignal};
    let failure = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<CodexFailure>())?;
    match failure {
        CodexFailure::UsageLimit { resets_at, wait } => {
            let mut signal = LimitSignal::new(LimitKind::UsageLimit);
            if let Some(at) = resets_at {
                signal = signal.with_resets(at.clone());
            }
            if let Some(wait) = wait {
                signal = signal.with_retry_after(*wait);
            }
            Some(signal)
        }
        CodexFailure::RateLimited => Some(LimitSignal::new(LimitKind::Overloaded)),
        _ => None,
    }
}

/// The HTTP status code in an error message, read only where a status code
/// stands: after `status` or `code`, or before its reason phrase.
fn http_status(lower: &str) -> Option<u16> {
    use std::sync::LazyLock;
    static STATUS: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(
            r"\b(?:status|code)\b\D{0,3}\b(\d{3})\b|\b(\d{3}) (?:too many requests|unauthorized|forbidden|not found)\b",
        )
        .ok()
    });
    let caps = STATUS.as_ref()?.captures(lower)?;
    caps.get(1).or_else(|| caps.get(2))?.as_str().parse().ok()
}

/// The reset time in a usage-limit message, e.g. `11:13 AM` from
/// "... or try again at 11:13 AM."
fn reset_time(message: &str) -> Option<String> {
    let idx = message.to_lowercase().rfind("try again at ")?;
    let tail = message[idx + "try again at ".len()..].trim();
    let tail = tail.strip_suffix('.').unwrap_or(tail).trim();
    (!tail.is_empty()).then(|| tail.to_string())
}

/// Time from `now` to the next `h:mm AM/PM` in local time, or `None` when
/// `at` is in another format.
fn wait_until(at: &str, now: chrono::DateTime<chrono::Local>) -> Option<Duration> {
    use chrono::TimeZone;
    let time = chrono::NaiveTime::parse_from_str(at, "%I:%M %p").ok()?;
    let mut day = now.date_naive();
    loop {
        let candidate = chrono::Local
            .from_local_datetime(&day.and_time(time))
            .earliest()?;
        if candidate > now {
            return (candidate - now).to_std().ok();
        }
        day = day.succ_opt()?;
    }
}

/// What one `codex exec --json` run reported on stdout.
#[derive(Debug, Default)]
struct RunEvents {
    thread_id: Option<String>,
    /// The session's running totals from the last `turn.completed`.
    totals: Option<UsageTotals>,
    error: Option<String>,
    /// Arguments of the last call to the phase's submit tool.
    submit_args: Option<serde_json::Value>,
}

impl RunEvents {
    /// Fold one JSONL line into the record. Lines that are not JSON events
    /// are ignored.
    fn take_line(&mut self, line: &str, submit_tool: &str) {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        match event.get("type").and_then(|t| t.as_str()) {
            Some("thread.started") => {
                self.thread_id = event
                    .get("thread_id")
                    .and_then(|t| t.as_str())
                    .map(str::to_string);
            }
            Some("error") => {
                self.error = event
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string);
            }
            Some("turn.completed") => {
                self.error = None;
                let count = |key: &str| {
                    event
                        .pointer(&format!("/usage/{key}"))
                        .and_then(|n| n.as_u64())
                        .unwrap_or(0)
                };
                self.totals = Some(UsageTotals {
                    input_tokens: count("input_tokens"),
                    output_tokens: count("output_tokens"),
                    cached_tokens: count("cached_input_tokens"),
                    cache_write_tokens: count("cache_write_input_tokens"),
                    cost_usd: None,
                });
            }
            Some("turn.failed") => {
                if let Some(m) = event.pointer("/error/message").and_then(|m| m.as_str()) {
                    self.error = Some(m.to_string());
                }
            }
            Some("item.started" | "item.completed") => {
                let Some(item) = event.get("item") else {
                    return;
                };
                let is_submit = item.get("type").and_then(|t| t.as_str()) == Some("mcp_tool_call")
                    && item.get("server").and_then(|s| s.as_str()) == Some(MCP_SERVER_NAME)
                    && item.get("tool").and_then(|t| t.as_str()) == Some(submit_tool);
                if is_submit && let Some(args) = item.get("arguments") {
                    self.submit_args = Some(args.clone());
                }
            }
            _ => {}
        }
    }
}

/// A failed attempt: the error, its classification and the retry it allows.
struct AttemptFailure {
    error: anyhow::Error,
    failure: Option<CodexFailure>,
    retry: Option<LastFailureKind>,
    /// The Codex session the attempt ran in, when Codex announced it.
    thread_id: Option<String>,
}

impl AttemptFailure {
    fn new(error: anyhow::Error) -> Self {
        Self {
            error,
            failure: None,
            retry: None,
            thread_id: None,
        }
    }
}

/// One `codex exec` run: its arguments, stdin prompt, context and time limit.
struct Run<'a> {
    args: &'a [String],
    prompt: &'a str,
    ctx: &'a AgentContext,
    phase: &'a str,
    timeout: Duration,
    /// What the run used is counted under this key.
    usage_key: &'a str,
}

/// An agent that runs the Codex CLI with the deliberation tools over MCP.
#[derive(Debug, Clone)]
pub struct CodexAgent {
    name: String,
    agent_config: AgentConfig,
    codex_config: CodexProviderConfig,
    prompt_set: Arc<dyn crate::prompts::PromptSet>,
    sessions: SessionStore,
    run_usage: RunUsage,
    cache_rules: crate::providers::cache_rules::CacheRules,
}

impl CodexAgent {
    /// An agent for `agent_config` with the Codex options `codex_config`.
    pub fn new(
        agent_config: AgentConfig,
        codex_config: CodexProviderConfig,
        prompt_set: Arc<dyn crate::prompts::PromptSet>,
    ) -> Self {
        use crate::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource};
        Self {
            name: agent_config.name.clone(),
            cache_rules: CacheRuleRegistry::shipped().rules("codex", &agent_config.model_name),
            agent_config,
            codex_config,
            prompt_set,
            sessions: SessionStore::new(),
            run_usage: RunUsage::new(SessionStore::new()),
        }
    }

    /// The agent with the cache rules of the route Codex caches on, which
    /// give the lifetime its expected cache reads count with; unset, the
    /// shipped rules for the `codex` provider type.
    pub fn with_cache_rules(mut self, rules: crate::providers::cache_rules::CacheRules) -> Self {
        self.cache_rules = rules;
        self
    }

    #[cfg(test)]
    fn with_sessions(mut self, sessions: SessionStore) -> Self {
        self.run_usage = RunUsage::new(sessions.clone());
        self.sessions = sessions;
        self
    }

    /// The `codex` program this agent runs.
    pub fn binary(config: &CodexProviderConfig) -> PathBuf {
        config
            .binary
            .clone()
            .unwrap_or_else(|| PathBuf::from("codex"))
    }

    fn session_agent_key(&self) -> String {
        format!("codex:{}", self.name)
    }

    /// The Codex session of this agent for the thread or job of `ctx`.
    /// A context without a thread or job key has none, so each of its
    /// phases starts a new session.
    fn stored_thread(&self, ctx: &AgentContext) -> Option<String> {
        self.sessions
            .get(ctx.claude_session_key()?, &self.session_agent_key())
    }

    /// The key the runs of one phase count their usage under: the thread or
    /// job, or an id of its own for a context without either.
    fn usage_key(ctx: &AgentContext) -> String {
        ctx.claude_session_key()
            .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string)
    }

    fn phase_working_dir(&self, ctx: &AgentContext) -> PathBuf {
        ctx.working_dir_override
            .clone()
            .or_else(|| self.codex_config.working_dir.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()))
    }

    fn sandbox_mode(&self) -> String {
        self.codex_config.sandbox_mode.clone().unwrap_or_else(|| {
            if self.codex_config.writable {
                "workspace-write".to_string()
            } else {
                "read-only".to_string()
            }
        })
    }

    fn developer_instructions(&self, ctx: &AgentContext) -> String {
        let mut parts = vec![
            self.prompt_set.get_system_message(
                &self.name,
                ctx.round_number as usize,
                ctx.total_rounds as usize,
                ctx.phase,
            ),
            NSED_TOOL_INSTRUCTIONS.to_string(),
        ];
        parts.extend(self.agent_config.persona.clone());
        parts.extend(self.agent_config.system_prompt_override.clone());
        let wd = ctx
            .working_dir_override
            .as_ref()
            .or(self.codex_config.working_dir.as_ref());
        parts.extend(context_file_blocks(&self.codex_config.context_files, wd));
        parts.join("\n\n")
    }

    /// The arguments after `codex`: a new session when `resume` is `None`,
    /// else the given Codex session. The prompt comes on stdin (`-`).
    pub fn build_args(
        &self,
        ctx: &AgentContext,
        mcp_port: u16,
        resume: Option<&str>,
    ) -> Vec<String> {
        let mut args: Vec<String> = ["exec", "--json", "--skip-git-repo-check"]
            .map(String::from)
            .to_vec();
        args.extend(["--sandbox".into(), self.sandbox_mode()]);
        args.extend([
            "--cd".into(),
            self.phase_working_dir(ctx).display().to_string(),
        ]);
        for dir in &self.codex_config.add_dirs {
            args.extend(["--add-dir".into(), dir.display().to_string()]);
        }
        let job_model = super::job_model(&ctx.variables, &self.name);
        let model = job_model.as_deref().unwrap_or(
            self.codex_config
                .model
                .as_deref()
                .unwrap_or(&self.agent_config.model_name),
        );
        if model != "custom" && !model.is_empty() {
            args.extend(["--model".into(), model.to_string()]);
        }
        args.extend(["-c".into(), "approval_policy=\"never\"".into()]);
        args.extend([
            "-c".into(),
            format!(
                "mcp_servers.{MCP_SERVER_NAME}={{url=\"http://127.0.0.1:{mcp_port}/mcp\",\
                 required=true,default_tools_approval_mode=\"approve\"}}"
            ),
        ]);
        if resume.is_none() {
            let text = serde_json::to_string(&self.developer_instructions(ctx))
                .expect("a string serializes");
            args.extend(["-c".into(), format!("developer_instructions={text}")]);
        }
        args.extend(self.codex_config.extra_args.clone());
        if let Some(thread) = resume {
            args.extend(["resume".into(), thread.to_string()]);
        }
        args.push("-".into());
        args
    }

    /// The `codex` process for one run, in a process group of its own.
    fn command(&self, run: &Run<'_>) -> Command {
        let mut cmd = Command::new(Self::binary(&self.codex_config));
        cmd.args(run.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .current_dir(self.phase_working_dir(run.ctx))
            .envs(&self.codex_config.env)
            .env("NSED_AGENT_NAME", &self.name)
            .env("NSED_ROUND", run.ctx.round_number.to_string())
            .env("NSED_PHASE", run.phase);
        if let Some(sid) = &run.ctx.session_id {
            cmd.env("NSED_SESSION_ID", sid);
        }
        cli_base::own_process_group(&mut cmd);
        cmd
    }

    /// Store the Codex session id under this agent and thread.
    async fn remember_thread(&self, ctx: &AgentContext, thread: String) {
        let Some(key) = ctx.claude_session_key().map(str::to_string) else {
            return;
        };
        let store = self.sessions.clone();
        let agent = self.session_agent_key();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(e) = store.record(&key, &agent, &thread) {
                tracing::warn!(error = %e, "Failed to persist the Codex session");
            }
        })
        .await;
    }

    async fn read_events(
        &self,
        run: &Run<'_>,
        child: &mut tokio::process::Child,
        events: &mut RunEvents,
    ) -> std::io::Result<std::process::ExitStatus> {
        let submit_tool = format!("nsed_{}", run.phase);
        let stdout = child.stdout.take().expect("stdout piped");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let known = events.thread_id.clone();
            events.take_line(&line, &submit_tool);
            if let Some(thread) = events.thread_id.clone()
                && known.as_ref() != Some(&thread)
            {
                self.remember_thread(run.ctx, thread).await;
            }
        }
        child.wait().await
    }

    /// One `codex exec` run. `Ok` carries the submitted result.
    async fn attempt(
        &self,
        run: Run<'_>,
        result_rx: &mut oneshot::Receiver<McpResult>,
    ) -> Result<McpResult, AttemptFailure> {
        crate::dump_prompts::dump(
            &crate::dump_prompts::Meta {
                agent: &self.name,
                round: Some(run.ctx.round_number),
                phase: Some(run.phase),
            },
            "codex",
            "txt",
            &crate::dump_prompts::render_claude(run.args, run.prompt),
        );
        tracing::info!(
            agent = %self.name,
            phase = %run.phase,
            resumed = run.args.iter().any(|a| a == "resume"),
            "Spawning Codex CLI"
        );
        let started = std::time::Instant::now();
        let mut child = self.command(&run).spawn().map_err(|e| {
            AttemptFailure::new(anyhow::Error::from(e).context(format!(
                "codex agent '{}': failed to start {}",
                self.name,
                Self::binary(&self.codex_config).display()
            )))
        })?;
        let _group = ProcessGroup::of(&child);

        let mut stdin = child.stdin.take().expect("stdin piped");
        // A Codex that exits before reading the prompt closes the pipe; its
        // stderr and events say why.
        let _ = stdin.write_all(run.prompt.as_bytes()).await;
        drop(stdin);
        let mut stderr_pipe = child.stderr.take().expect("stderr piped");
        let stderr_task = tokio::spawn(async move {
            let mut buf = String::new();
            let _ = tokio::io::AsyncReadExt::read_to_string(&mut stderr_pipe, &mut buf).await;
            buf
        });

        let mut events = RunEvents::default();
        let status =
            tokio::time::timeout(run.timeout, self.read_events(&run, &mut child, &mut events))
                .await;
        if let (Some(thread), Some(totals)) = (&events.thread_id, events.totals) {
            let agent = format!("usage:codex:{}", self.name);
            let cli_run = CliRun {
                started,
                ended: std::time::Instant::now(),
                resumed: run.args.iter().any(|a| a == "resume"),
                lifetime_secs: self.cache_rules.lifetime_secs(None),
            };
            self.run_usage
                .record(run.usage_key, thread, &agent, totals, cli_run)
                .await;
        }
        if let Ok(result) = result_rx.try_recv() {
            return Ok(result);
        }
        let thread_id = events.thread_id.clone();
        let Ok(status) = status else {
            return Err(AttemptFailure {
                thread_id,
                ..AttemptFailure::new(anyhow::anyhow!(
                    "codex agent '{}': timed out after {}s",
                    self.name,
                    run.timeout.as_secs()
                ))
            });
        };
        let stderr = cli_base::redact_secrets(&stderr_task.await.unwrap_or_default());
        for line in stderr.lines().filter(|l| !l.trim().is_empty()) {
            tracing::warn!(agent = %self.name, "[codex stderr] {line}");
        }
        let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
        self.outcome(&run, events, &stderr, code)
            .map_err(|failed| AttemptFailure {
                thread_id,
                ..failed
            })
    }

    fn outcome(
        &self,
        run: &Run<'_>,
        mut events: RunEvents,
        stderr: &str,
        code: i32,
    ) -> Result<McpResult, AttemptFailure> {
        let message = events.error.clone().or_else(|| {
            (code != 0).then(|| {
                stderr
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("exited with code {code}"))
            })
        });
        if let Some(message) = message {
            let failure = CodexFailure::classify(&message);
            return Err(AttemptFailure {
                failure: Some(failure.clone()),
                ..AttemptFailure::new(
                    anyhow::Error::new(failure)
                        .context(format!("codex agent '{}' (exit {code})", self.name)),
                )
            });
        }
        let phase = run.phase;
        let recovered = events.submit_args.take().map(|raw| match phase {
            "propose" => extract_propose_args(raw, run.ctx.forced_proposal_schema.as_ref()),
            _ => extract_evaluate_args(raw),
        });
        let (error, retry) = match recovered {
            Some(RecoveryOutcome::Recovered(result)) => {
                tracing::warn!(
                    agent = %self.name,
                    phase = %phase,
                    "Recovered the submit tool arguments from the Codex events"
                );
                return Ok(result);
            }
            Some(RecoveryOutcome::Malformed(reason)) => (
                anyhow::anyhow!(
                    "codex agent '{}': nsed_{phase} call had malformed args: {reason}",
                    self.name
                ),
                LastFailureKind::MalformedArgs { reason },
            ),
            _ => (
                anyhow::anyhow!(
                    "codex agent '{}': Codex did not call the nsed_{phase} tool",
                    self.name
                ),
                LastFailureKind::MissingTerminalCall,
            ),
        };
        Err(AttemptFailure {
            retry: Some(retry),
            ..AttemptFailure::new(error)
        })
    }

    /// The session and prompt of the one retry after `failed`, or `None`
    /// when the failure allows none: a lost session restarts fresh with the
    /// full prompt, a missing or malformed submit call resumes with feedback.
    fn retry_plan(
        &self,
        failed: &AttemptFailure,
        ctx: &AgentContext,
        phase: &str,
        prompts: (&str, &str),
    ) -> Option<(Option<String>, String)> {
        let (prompt, full_prompt) = prompts;
        let fresh = matches!(failed.failure, Some(CodexFailure::SessionMissing));
        if !fresh && failed.retry.is_none() {
            return None;
        }
        if fresh && ctx.round_number > 0 {
            tracing::warn!(
                agent = %self.name,
                phase = %phase,
                round = ctx.round_number,
                "RESUME DEGRADED: the Codex session was not found — re-sending the full prompt"
            );
        }
        let resume = if fresh {
            None
        } else {
            failed.thread_id.clone()
        };
        let retry_prompt = match (&failed.retry, &resume) {
            (Some(kind), Some(_)) => format!(
                "{}\n\n{prompt}",
                retry_feedback_block(kind, &format!("nsed_{phase}"))
            ),
            (_, Some(_)) => prompt.to_string(),
            (_, None) => full_prompt.to_string(),
        };
        Some((resume, retry_prompt))
    }

    /// One phase: resume this thread's Codex session (or start one), and
    /// retry once on a lost session or a missing submit call. A timeout ends
    /// the phase: it used the whole phase time.
    async fn run_phase(
        &self,
        phase: &str,
        prompt: &str,
        full_prompt: &str,
        ctx: &AgentContext,
        usage_key: &str,
    ) -> Result<McpResult> {
        let active_phase = match phase {
            "propose" => ActivePhase::Proposing,
            "evaluate" => ActivePhase::Evaluating,
            _ => bail!("invalid phase: {phase}"),
        };
        let timeout = cli_base::effective_timeout(self.codex_config.timeout_secs, ctx);
        let started = std::time::Instant::now();

        let stored = self.stored_thread(ctx);
        let (port, server, mut result_rx) = start_http_mcp_server(ctx, active_phase).await?;
        let _server = CancelOnDrop(server);
        let args = self.build_args(ctx, port, stored.as_deref());
        let run = Run {
            args: &args,
            prompt: if stored.is_some() {
                prompt
            } else {
                full_prompt
            },
            ctx,
            phase,
            timeout,
            usage_key,
        };
        let failed = match self.attempt(run, &mut result_rx).await {
            Ok(result) => return Ok(result),
            Err(failed) => failed,
        };

        let remaining = timeout.saturating_sub(started.elapsed());
        let Some((resume, retry_prompt)) = self
            .retry_plan(&failed, ctx, phase, (prompt, full_prompt))
            .filter(|_| !remaining.is_zero())
        else {
            return Err(failed.error);
        };
        let (port, server, mut result_rx) = start_http_mcp_server(ctx, active_phase).await?;
        let _server = CancelOnDrop(server);
        let args = self.build_args(ctx, port, resume.as_deref());
        let run = Run {
            args: &args,
            prompt: &retry_prompt,
            ctx,
            phase,
            timeout: remaining,
            usage_key,
        };
        self.attempt(run, &mut result_rx).await.map_err(|f| f.error)
    }
}

/// Stops the MCP server when the phase ends, however it ends.
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[async_trait]
impl NsedAgent for CodexAgent {
    async fn propose(&self, context: &AgentContext) -> Result<Proposal> {
        let ledger =
            super::write_contract::WriteLedger::for_task(context, self.agent_config.write_contract);
        let context = context.with_write_ledger(&ledger);
        let context = &*context;
        let (prompt, full_prompt) = proposer_prompts(self.prompt_set.as_ref(), context);
        let usage_key = Self::usage_key(context);
        match self
            .run_phase("propose", &prompt, &full_prompt, context, &usage_key)
            .await?
        {
            McpResult::Proposal {
                thought_process,
                content,
            } => {
                super::nsed_agent::emit_context_assembled(
                    context,
                    None,
                    0,
                    &self.run_usage.take_cache(&usage_key),
                );
                Ok(Proposal {
                    writes: match &ledger {
                        Some(ledger) => {
                            super::write_contract::settle(context, &content, ledger).await?
                        }
                        None => Vec::new(),
                    },
                    thought_process,
                    content,
                    token_usage_stats: self.run_usage.take(&usage_key),
                    ..Default::default()
                })
            }
            McpResult::Evaluations(_) => bail!(
                "codex agent '{}': expected Proposal result but got Evaluations",
                self.name
            ),
        }
    }

    async fn evaluate(&self, context: &AgentContext) -> Result<Vec<(String, Evaluation)>> {
        let (prompt, full_prompt) = evaluator_prompts(self.prompt_set.as_ref(), context);
        let usage_key = Self::usage_key(context);
        match self
            .run_phase("evaluate", &prompt, &full_prompt, context, &usage_key)
            .await?
        {
            McpResult::Evaluations(evals) => {
                super::nsed_agent::emit_context_assembled(
                    context,
                    None,
                    context.candidates.len() as u32,
                    &self.run_usage.take_cache(&usage_key),
                );
                Ok(with_batch_usage(
                    evaluations_from_mcp(context, evals),
                    self.run_usage.take(&usage_key),
                ))
            }
            McpResult::Proposal { .. } => bail!(
                "codex agent '{}': expected Evaluations result but got Proposal",
                self.name
            ),
        }
    }

    fn name(&self) -> String {
        self.name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A stand-in for `codex`: answers `--version` and `login status`, and
    /// for each `exec` run `n` records its arguments (`args.n`, NUL-separated)
    /// and stdin (`stdin.n`), then plays `err.n` to stderr, `out.n` to stdout
    /// and exits with `exit.n`. With `sleep.n` it first waits on a child
    /// process whose pid goes to `grandchild.n`.
    const FAKE_CODEX: &str = r#"#!/bin/sh
d="$FAKE_DIR"
case "$1" in
  --version) echo "codex-cli ${FAKE_VERSION:-0.178.0}"; exit 0 ;;
  login) if [ -f "$d/signed_out" ]; then echo "Not logged in"; exit 1; fi; echo "Logged in"; exit 0 ;;
esac
n=$(( $(cat "$d/count" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$d/count"
for a in "$@"; do printf '%s\0' "$a"; done > "$d/args.$n"
cat > "$d/stdin.$n"
env > "$d/env.$n"
if [ -f "$d/sleep.$n" ]; then sleep 60 & echo $! > "$d/grandchild.$n"; wait; fi
if [ -f "$d/err.$n" ]; then cat "$d/err.$n" >&2; fi
if [ -f "$d/out.$n" ]; then cat "$d/out.$n"; fi
exit $(cat "$d/exit.$n" 2>/dev/null || echo 0)
"#;

    pub(super) struct Fake {
        dir: tempfile::TempDir,
    }

    impl Fake {
        pub(super) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            crate::test_program::write_program(&dir.path().join("codex"), FAKE_CODEX);
            Self { dir }
        }
        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }
        pub(super) fn set(&self, name: &str, body: &str) {
            std::fs::write(self.path(name), body).unwrap();
        }
        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.path(name)).unwrap_or_default()
        }
        fn runs(&self) -> u32 {
            self.read("count").trim().parse().unwrap_or(0)
        }
        fn args(&self, n: u32) -> Vec<String> {
            self.read(&format!("args.{n}"))
                .split('\0')
                .filter(|a| !a.is_empty())
                .map(str::to_string)
                .collect()
        }
        pub(super) fn config(&self) -> CodexProviderConfig {
            CodexProviderConfig {
                binary: Some(self.path("codex")),
                working_dir: Some(self.dir.path().to_path_buf()),
                env: HashMap::from([(
                    "FAKE_DIR".to_string(),
                    self.dir.path().display().to_string(),
                )]),
                ..Default::default()
            }
        }
        pub(super) fn agent(&self, config: CodexProviderConfig) -> CodexAgent {
            CodexAgent::new(
                AgentConfig {
                    name: "codex-a".into(),
                    provider_id: "codex".into(),
                    model_name: "gpt-test".into(),
                    ..Default::default()
                },
                config,
                Arc::new(crate::prompts::defaults::DefaultPromptSet::new()),
            )
            .with_sessions(SessionStore::with_path(self.path("sessions.json")))
        }
    }

    pub(super) fn ctx() -> AgentContext {
        AgentContext {
            task_description: "the full task".to_string(),
            session_id: Some("room-1".into()),
            round_number: 0,
            total_rounds: 3,
            phase: crate::DeliberationPhase::Proposing,
            phase_budget_remaining_secs: 30.0,
            ..Default::default()
        }
    }

    const PROPOSED: &str = r#"{"type":"thread.started","thread_id":"T-1"}
{"type":"turn.started"}
{"type":"item.completed","item":{"id":"item_1","type":"mcp_tool_call","server":"nsed","tool":"nsed_propose","arguments":{"thought_process":"why","content":"the answer"},"status":"completed"}}
{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}
"#;

    fn failed(message: &str) -> String {
        format!(
            "{{\"type\":\"thread.started\",\"thread_id\":\"T-1\"}}\n\
             {{\"type\":\"error\",\"message\":{m}}}\n\
             {{\"type\":\"turn.failed\",\"error\":{{\"message\":{m}}}}}\n",
            m = serde_json::to_string(message).unwrap()
        )
    }

    #[test]
    fn probe_reports_missing_old_and_sign_in_state() {
        let fake = Fake::new();
        let env = fake.config().env;
        assert_eq!(
            probe(&fake.path("no-such-codex"), &env),
            CodexInstall::Missing
        );
        assert_eq!(
            probe(&fake.path("codex"), &env),
            CodexInstall::Ready {
                version: MIN_CODEX_VERSION.into(),
                signed_in: true
            }
        );
        fake.set("signed_out", "");
        assert_eq!(
            probe(&fake.path("codex"), &env),
            CodexInstall::Ready {
                version: MIN_CODEX_VERSION.into(),
                signed_in: false
            }
        );
        let mut old = env.clone();
        old.insert("FAKE_VERSION".into(), "0.1.0".into());
        assert_eq!(
            probe(&fake.path("codex"), &old),
            CodexInstall::TooOld {
                version: "0.1.0".into()
            }
        );
    }

    #[test]
    fn classify_names_each_failure() {
        assert_eq!(
            CodexFailure::classify(
                "Error: thread/resume: thread/resume failed: no rollout found for thread id x"
            ),
            CodexFailure::SessionMissing
        );
        assert_eq!(
            CodexFailure::classify("You’ve hit your usage limit. Try again later."),
            CodexFailure::UsageLimit {
                resets_at: None,
                wait: None
            }
        );
        match CodexFailure::classify(
            "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), \
             visit https://chatgpt.com/settings/usage to purchase more credits or try again at 11:13 AM.",
        ) {
            CodexFailure::UsageLimit { resets_at, wait } => {
                assert_eq!(resets_at.as_deref(), Some("11:13 AM"));
                assert!(wait.is_some_and(|w| w <= Duration::from_secs(24 * 3600)));
            }
            other => panic!("expected a usage limit, got {other:?}"),
        }
        assert_eq!(
            CodexFailure::classify("exceeded retry limit, last status: 429 Too Many Requests"),
            CodexFailure::RateLimited
        );
        assert_eq!(
            CodexFailure::classify(
                "unexpected status 401 Unauthorized: Incorrect API key provided, url: http://x/v1"
            ),
            CodexFailure::NotSignedIn
        );
        assert!(matches!(
            CodexFailure::classify(
                "The model `nope` does not exist or you do not have access to it."
            ),
            CodexFailure::ModelUnavailable(_)
        ));
        assert_eq!(
            CodexFailure::classify("stream closed: token sk-abcdefghijklmnop leaked"),
            CodexFailure::Other("stream closed: token [redacted] leaked".into())
        );
    }

    #[test]
    fn wait_until_finds_the_next_occurrence_of_a_clock_time() {
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 12, 16, 10, 0, 0)
            .earliest()
            .unwrap();
        assert_eq!(
            wait_until("11:13 AM", now),
            Some(Duration::from_secs(73 * 60))
        );
        assert_eq!(
            wait_until("9:00 AM", now),
            Some(Duration::from_secs(23 * 3600))
        );
        assert_eq!(wait_until("Dec 17th", now), None);
    }

    #[test]
    fn events_give_thread_error_and_submit_args() {
        let mut events = RunEvents::default();
        for line in PROPOSED.lines().chain(["not json"]) {
            events.take_line(line, "nsed_propose");
        }
        assert_eq!(events.thread_id.as_deref(), Some("T-1"));
        assert_eq!(events.error, None);
        assert_eq!(
            events.submit_args,
            Some(serde_json::json!({"thought_process": "why", "content": "the answer"}))
        );

        let mut events = RunEvents::default();
        for line in failed("boom").lines() {
            events.take_line(line, "nsed_evaluate");
        }
        assert_eq!(events.error.as_deref(), Some("boom"));
        assert_eq!(events.submit_args, None);
    }

    #[test]
    fn a_new_session_gets_the_instructions_and_our_mcp_server() {
        let fake = Fake::new();
        let agent = fake.agent(CodexProviderConfig {
            add_dirs: vec!["/data/out".into()],
            extra_args: vec!["-c".into(), "web_search=\"disabled\"".into()],
            ..fake.config()
        });
        let args = agent.build_args(&ctx(), 4321, None);
        let at = |flag: &str| args[args.iter().position(|a| a == flag).unwrap() + 1].clone();
        assert_eq!(&args[..3], ["exec", "--json", "--skip-git-repo-check"]);
        assert_eq!(at("--sandbox"), "read-only");
        assert_eq!(at("--cd"), fake.dir.path().display().to_string());
        assert_eq!(at("--add-dir"), "/data/out");
        assert_eq!(at("--model"), "gpt-test");
        assert!(args.contains(&"approval_policy=\"never\"".to_string()));
        assert!(args.contains(
            &"mcp_servers.nsed={url=\"http://127.0.0.1:4321/mcp\",required=true,default_tools_approval_mode=\"approve\"}"
                .to_string()
        ));
        let instructions = args
            .iter()
            .find(|a| a.starts_with("developer_instructions="))
            .expect("a new session carries the instructions");
        assert!(instructions.contains("nsed_propose"));
        assert!(!args.contains(&"resume".to_string()));
        assert_eq!(
            args[args.len() - 3..],
            ["-c", "web_search=\"disabled\"", "-"]
        );
    }

    #[test]
    fn a_resumed_session_names_its_thread_and_skips_the_instructions() {
        let fake = Fake::new();
        let agent = fake.agent(CodexProviderConfig {
            writable: true,
            model: Some("custom".into()),
            ..fake.config()
        });
        let args = agent.build_args(&ctx(), 1, Some("T-9"));
        assert!(
            args.iter()
                .all(|a| !a.starts_with("developer_instructions="))
        );
        assert!(!args.contains(&"--model".to_string()));
        assert!(args.contains(&"workspace-write".to_string()));
        assert_eq!(args[args.len() - 3..], ["resume", "T-9", "-"]);

        let agent = fake.agent(CodexProviderConfig {
            writable: true,
            sandbox_mode: Some("danger-full-access".into()),
            ..fake.config()
        });
        assert!(
            agent
                .build_args(&ctx(), 1, None)
                .contains(&"danger-full-access".to_string())
        );
    }

    #[tokio::test]
    async fn propose_starts_a_session_and_the_next_round_resumes_it() {
        let fake = Fake::new();
        fake.set("out.1", PROPOSED);
        fake.set("out.2", &PROPOSED.replace("the answer", "round two"));
        let agent = fake.agent(fake.config());

        let first = agent.propose(&ctx()).await.unwrap();
        assert_eq!(first.content, "the answer");
        assert_eq!(first.thought_process, "why");
        assert!(!fake.args(1).contains(&"resume".to_string()));
        assert!(fake.read("stdin.1").contains("the full task"));
        assert!(fake.read("env.1").contains("NSED_AGENT_NAME=codex-a"));

        let mut next = ctx();
        next.round_number = 1;
        next.new_turn = Some("only the new turn".into());
        let second = agent.propose(&next).await.unwrap();
        assert_eq!(second.content, "round two");
        let args = fake.args(2);
        assert_eq!(args[args.len() - 3..], ["resume", "T-1", "-"]);
        assert!(fake.read("stdin.2").contains("only the new turn"));
        assert!(!fake.read("stdin.2").contains("the full task"));
    }

    fn ctx_with_commit(required: bool) -> AgentContext {
        use crate::agents::{ToolEffect, UserToolDefinition};
        AgentContext {
            user_tools: vec![UserToolDefinition {
                name: "commit".into(),
                effect: Some(ToolEffect::Write {
                    required,
                    check: None,
                }),
                ..Default::default()
            }],
            ..ctx()
        }
    }

    #[tokio::test]
    async fn a_codex_seat_hands_in_its_recorded_writes() {
        let fake = Fake::new();
        fake.set("out.1", PROPOSED);
        let agent = fake.agent(fake.config());

        let proposal = agent.propose(&ctx_with_commit(false)).await.unwrap();
        assert_eq!(proposal.content, "the answer");
        assert!(proposal.writes.is_empty(), "no write was called");
    }

    #[tokio::test]
    async fn a_codex_seat_missing_a_required_write_fails_with_write_contract() {
        let fake = Fake::new();
        fake.set("out.1", PROPOSED);
        let agent = fake.agent(fake.config());

        let err = agent.propose(&ctx_with_commit(true)).await.unwrap_err();
        assert!(
            err.downcast_ref::<crate::agents::write_contract::WriteContractExhausted>()
                .is_some(),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_lost_session_restarts_fresh_with_the_full_prompt() {
        let fake = Fake::new();
        SessionStore::with_path(fake.path("sessions.json"))
            .record("room-1", "codex:codex-a", "T-gone")
            .unwrap();
        fake.set(
            "err.1",
            "Error: thread/resume: thread/resume failed: no rollout found for thread id T-gone (code -32600)\n",
        );
        fake.set("exit.1", "1");
        fake.set("out.2", PROPOSED);
        let agent = fake.agent(fake.config());

        let proposal = agent.propose(&ctx()).await.unwrap();
        assert_eq!(proposal.content, "the answer");
        assert!(fake.args(1).contains(&"T-gone".to_string()));
        assert!(!fake.args(2).contains(&"resume".to_string()));
        assert!(fake.read("stdin.2").contains("the full task"));
        assert_eq!(agent.stored_thread(&ctx()).as_deref(), Some("T-1"));
    }

    #[tokio::test]
    async fn a_missing_submit_call_is_retried_once_with_feedback() {
        let fake = Fake::new();
        fake.set(
            "out.1",
            "{\"type\":\"thread.started\",\"thread_id\":\"T-1\"}\n\
             {\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"done\"}}\n",
        );
        fake.set("out.2", PROPOSED);
        let agent = fake.agent(fake.config());

        assert_eq!(agent.propose(&ctx()).await.unwrap().content, "the answer");
        let args = fake.args(2);
        assert_eq!(args[args.len() - 3..], ["resume", "T-1", "-"]);
        assert!(fake.read("stdin.2").contains("<previous_attempt_failed>"));

        let fake = Fake::new();
        let agent = fake.agent(fake.config());
        let err = agent.propose(&ctx()).await.unwrap_err();
        assert!(format!("{err:#}").contains("did not call the nsed_propose tool"));
        assert_eq!(fake.runs(), 2);
    }

    #[tokio::test]
    async fn not_signed_in_fails_at_once_with_the_sign_in_command() {
        let fake = Fake::new();
        fake.set(
            "out.1",
            &failed("unexpected status 401 Unauthorized: Missing bearer or basic authentication"),
        );
        fake.set("exit.1", "1");
        let agent = fake.agent(fake.config());
        let err = agent.propose(&ctx()).await.unwrap_err();
        assert_eq!(
            err.downcast_ref::<CodexFailure>(),
            Some(&CodexFailure::NotSignedIn)
        );
        assert!(format!("{err:#}").contains("codex login"));
        assert_eq!(fake.runs(), 1);
    }

    #[tokio::test]
    async fn a_missing_model_fails_at_once() {
        let fake = Fake::new();
        fake.set(
            "out.1",
            &failed("The model `nope` does not exist or you do not have access to it."),
        );
        fake.set("exit.1", "1");
        let agent = fake.agent(fake.config());
        let err = agent.propose(&ctx()).await.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<CodexFailure>(),
            Some(CodexFailure::ModelUnavailable(_))
        ));
        assert_eq!(fake.runs(), 1);
    }

    #[tokio::test]
    async fn a_plan_limit_is_retried_under_the_policy_then_reported() {
        use crate::agents::limits::{LimitPolicy, LimitRetry, Unavailable};
        let fake = Fake::new();
        let message = "You’ve hit your usage limit. Try again later.";
        for n in 1..=3 {
            fake.set(&format!("out.{n}"), &failed(message));
            fake.set(&format!("exit.{n}"), "1");
        }
        let agent = LimitRetry::wrap(
            Arc::new(fake.agent(fake.config())),
            LimitPolicy {
                retries: 1,
                wait_secs: 0,
            },
            Arc::new(crate::providers::builtins::CodexFactory),
        );
        let err = agent.propose(&ctx()).await.unwrap_err();
        assert_eq!(fake.runs(), 2, "one run and one retry");
        assert_eq!(
            err.downcast_ref::<Unavailable>(),
            Some(&Unavailable::LimitReached { resets: None })
        );
        assert!(matches!(
            err.downcast_ref::<CodexFailure>(),
            Some(CodexFailure::UsageLimit { .. })
        ));
    }

    #[test]
    fn limit_signal_reads_plan_and_rate_limits() {
        use crate::agents::limits::LimitKind;
        let plan = anyhow::Error::new(CodexFailure::UsageLimit {
            resets_at: Some("11:13 AM".into()),
            wait: Some(Duration::from_secs(60)),
        })
        .context("codex agent 'x': propose failed");
        let signal = limit_signal(&plan).unwrap();
        assert_eq!(signal.kind, LimitKind::UsageLimit);
        assert_eq!(signal.resets.as_deref(), Some("11:13 AM"));
        assert_eq!(signal.retry_after, Some(Duration::from_secs(60)));

        let bare = anyhow::Error::new(CodexFailure::UsageLimit {
            resets_at: None,
            wait: None,
        });
        let signal = limit_signal(&bare).unwrap();
        assert_eq!((signal.resets, signal.retry_after), (None, None));

        let rate = limit_signal(&anyhow::Error::new(CodexFailure::RateLimited)).unwrap();
        assert_eq!(rate.kind, LimitKind::Overloaded);

        for other in [
            CodexFailure::NotSignedIn,
            CodexFailure::SessionMissing,
            CodexFailure::ModelUnavailable("m".into()),
            CodexFailure::Other("x".into()),
        ] {
            assert!(limit_signal(&anyhow::Error::new(other)).is_none());
        }
        assert!(limit_signal(&anyhow::anyhow!("usage limit")).is_none());
    }

    #[tokio::test]
    async fn a_timeout_ends_every_process_codex_started() {
        // Long enough for the fake to start its child on a loaded machine.
        let limit = 5;
        let fake = Fake::new();
        fake.set("sleep.1", "");
        let agent = fake.agent(CodexProviderConfig {
            timeout_secs: Some(limit),
            ..fake.config()
        });
        let err = agent.propose(&ctx()).await.unwrap_err();
        assert!(format!("{err:#}").contains(&format!("timed out after {limit}s")));

        let pid: i32 = fake.read("grandchild.1").trim().parse().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let ended = || crate::providers::cli_base::process_ended(pid);
        while !ended() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ended(), "the grandchild outlived the timeout");
        assert_eq!(fake.runs(), 1, "no budget is left for a retry");
    }

    #[tokio::test]
    async fn codex_error_output_is_redacted() {
        let fake = Fake::new();
        fake.set("err.1", "debug: Authorization: Bearer abc.def-secret\n");
        fake.set(
            "out.1",
            &failed("stream error: refresh_token=rt-very-secret was rejected"),
        );
        fake.set("exit.1", "1");
        let agent = fake.agent(fake.config());
        let err = format!("{:#}", agent.propose(&ctx()).await.unwrap_err());
        assert!(!err.contains("rt-very-secret"), "{err}");
        assert!(err.contains("refresh_token=[redacted]"), "{err}");
    }

    fn keyless_ctx() -> AgentContext {
        AgentContext {
            session_id: None,
            conversation_id: None,
            ..ctx()
        }
    }

    #[tokio::test]
    async fn jobs_without_a_session_key_never_share_a_codex_session() {
        let fake = Fake::new();
        fake.set("out.1", PROPOSED);
        fake.set("out.2", PROPOSED);
        let agent = fake.agent(fake.config());

        agent.propose(&keyless_ctx()).await.unwrap();
        agent.propose(&keyless_ctx()).await.unwrap();
        assert!(!fake.args(2).contains(&"resume".to_string()));
        assert!(fake.read("stdin.2").contains("the full task"));
        assert_eq!(agent.stored_thread(&keyless_ctx()), None);
    }

    #[tokio::test]
    async fn a_keyless_phase_retry_resumes_the_session_it_started() {
        let fake = Fake::new();
        fake.set(
            "out.1",
            "{\"type\":\"thread.started\",\"thread_id\":\"T-1\"}\n",
        );
        fake.set("out.2", PROPOSED);
        let agent = fake.agent(fake.config());

        agent.propose(&keyless_ctx()).await.unwrap();
        let args = fake.args(2);
        assert_eq!(args[args.len() - 3..], ["resume", "T-1", "-"]);
    }

    #[tokio::test]
    async fn a_passing_error_before_a_completed_turn_is_no_failure() {
        let fake = Fake::new();
        fake.set(
            "out.1",
            &format!(
                "{{\"type\":\"thread.started\",\"thread_id\":\"T-1\"}}\n\
                 {{\"type\":\"error\",\"message\":\"Reconnecting... 1/5\"}}\n{}",
                PROPOSED.lines().skip(1).collect::<Vec<_>>().join("\n")
            ),
        );
        let agent = fake.agent(fake.config());
        assert_eq!(agent.propose(&ctx()).await.unwrap().content, "the answer");
        assert_eq!(fake.runs(), 1);
    }

    #[test]
    fn status_codes_count_only_as_status_codes() {
        for text in [
            "stream ended after it used 14290 tokens",
            "request 4010 of the batch failed",
            "file has 429 lines",
        ] {
            assert!(
                matches!(CodexFailure::classify(text), CodexFailure::Other(_)),
                "{text}"
            );
        }
        assert_eq!(
            CodexFailure::classify("unexpected status 429 Too Many Requests"),
            CodexFailure::RateLimited
        );
        assert_eq!(
            CodexFailure::classify("http status: 401"),
            CodexFailure::NotSignedIn
        );
    }

    #[tokio::test]
    async fn a_failed_job_without_a_key_leaves_no_usage_for_the_next_one() {
        let fake = Fake::new();
        let failed = "{\"type\":\"thread.started\",\"thread_id\":\"T-failed\"}\n\
             {\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":700,\"output_tokens\":70}}\n";
        fake.set("out.1", failed);
        fake.set("out.2", failed);
        fake.set("out.3", PROPOSED);
        let agent = fake.agent(fake.config());

        assert!(agent.propose(&keyless_ctx()).await.is_err());
        let next = agent.propose(&keyless_ctx()).await.unwrap();
        let usage = next.token_usage_stats.expect("the run's usage");
        assert_eq!((usage.input_tokens, usage.output_tokens), (10, 5));
    }

    #[tokio::test]
    async fn each_round_reports_what_its_run_added_to_the_session() {
        let fake = Fake::new();
        let usage = |input: u32, cached: u32, output: u32| {
            format!(
                "{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":{input},\
                 \"cached_input_tokens\":{cached},\"cache_write_input_tokens\":0,\
                 \"output_tokens\":{output},\"reasoning_output_tokens\":0}}}}"
            )
        };
        let events = PROPOSED.lines().take(3).collect::<Vec<_>>().join("\n");
        fake.set("out.1", &format!("{events}\n{}\n", usage(100, 40, 10)));
        fake.set("out.2", &format!("{events}\n{}\n", usage(160, 70, 25)));
        let agent = fake.agent(fake.config());

        let first = agent.propose(&ctx()).await.unwrap();
        let first = first.token_usage_stats.expect("the run's usage");
        assert_eq!((first.input_tokens, first.output_tokens), (100, 10));
        assert_eq!(first.cached_tokens, Some(40));
        assert_eq!(first.own_account_cost_usd, None, "Codex reports no value");

        let mut next = ctx();
        next.round_number = 1;
        let second = agent.propose(&next).await.unwrap();
        let second = second.token_usage_stats.expect("the run's usage");
        assert_eq!((second.input_tokens, second.output_tokens), (60, 15));
        assert_eq!(second.cached_tokens, Some(30));
    }
}

#[cfg(test)]
mod cache_use_tests;
#[cfg(test)]
mod job_model_tests;
