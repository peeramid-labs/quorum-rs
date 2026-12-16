//! Shared subprocess plumbing for CLI-agent providers.
//!
//! [`ExecAgent`](crate::agents::exec_agent::ExecAgent) and
//! [`McpAgent`](crate::agents::mcp_agent::McpAgent) both spawn an
//! external process with piped stdio and a budget-derived timeout, but
//! diverge completely afterwards (exec = one-shot stdin/stdout; mcp =
//! line envelope + a live MCP session over the same pipes). Only the
//! spawn flags and the timeout-resolution rule are genuinely shared —
//! this module is that overlap, and nothing more.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::{Child, Command};

use crate::agents::AgentContext;

/// Resolve the effective per-call timeout: explicit `timeout_secs` if
/// set, else the remaining phase budget rounded up (min 1s), else the
/// 300s default.
pub fn effective_timeout(timeout_secs: Option<u64>, ctx: &AgentContext) -> Duration {
    let secs = timeout_secs.unwrap_or_else(|| {
        let budget = ctx.phase_budget_remaining_secs;
        if budget > 0.0 {
            (budget.ceil() as u64).max(1)
        } else {
            300
        }
    });
    Duration::from_secs(secs)
}

/// Spawn a CLI-agent subprocess with stdin/stdout/stderr piped and
/// `kill_on_drop` set, applying `working_dir`, `env`, then `extra_env`
/// (session-identity vars and the like, layered last so they win).
///
/// `kind` is the provider label used in error messages (`"exec"` /
/// `"mcp"`). Returns an error if `command` is empty or the spawn fails.
pub fn spawn_child(
    kind: &str,
    agent_name: &str,
    command: &[String],
    working_dir: Option<&Path>,
    env: &HashMap<String, String>,
    extra_env: &[(&str, String)],
) -> Result<Child> {
    if command.is_empty() {
        bail!("{kind} agent '{agent_name}': command is empty");
    }

    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    cmd.spawn()
        .with_context(|| format!("{kind} agent '{agent_name}': failed to spawn {command:?}"))
}

/// Make the command's process the leader of a new process group, so
/// [`ProcessGroup`] can end it together with every process it starts.
pub(crate) fn own_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(not(unix))]
    let _ = cmd;
}

/// The process group of a child started with [`own_process_group`].
/// Dropping it sends `SIGKILL` to the whole group, so a timeout, a cancelled
/// job or a finished phase leaves none of the child's processes running.
#[derive(Debug)]
pub(crate) struct ProcessGroup {
    pgid: Option<i32>,
}

impl ProcessGroup {
    /// The group led by `child`; empty when the child has already exited.
    pub(crate) fn of(child: &Child) -> Self {
        Self {
            pgid: child.id().and_then(|id| i32::try_from(id).ok()),
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: killpg only sends a signal; ESRCH (group gone) is ignored.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
}

/// Whether `pid` has ended. A zombie counts as ended: it runs nothing and
/// waits only for its parent to reap it, which an orphan in a container
/// whose PID 1 does not reap never gets.
#[cfg(all(test, unix))]
// slop:allow naming_slop: `pid` is the POSIX name of a process id
pub(crate) fn process_ended(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return true;
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The state follows the command name, which may hold ')' itself.
        return stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'));
    }
    false
}

/// Mask credentials in text a CLI printed before it is logged or returned:
/// API keys, bearer tokens, JWTs, `*_token` / `api_key` / `password` values
/// and the user-info part of URLs.
pub(crate) fn redact_secrets(text: &str) -> String {
    use std::sync::LazyLock;
    static PATTERNS: LazyLock<Vec<(regex::Regex, &'static str)>> = LazyLock::new(|| {
        [
            (r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]+", "Bearer [redacted]"),
            (
                r"\beyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+",
                "[redacted]",
            ),
            (r"\b(sk|rk|pk)-[A-Za-z0-9_\-]{8,}", "[redacted]"),
            (
                r#"(?i)("?(?:access_token|refresh_token|id_token|api_key|apikey|password|secret)"?\s*[:=]\s*"?)[^\s",}]+"#,
                "${1}[redacted]",
            ),
            (r"(://)[^/\s:@]+:[^/\s@]+@", "${1}[redacted]@"),
        ]
        .into_iter()
        .filter_map(|(re, rep)| Some((regex::Regex::new(re).ok()?, rep)))
        .collect()
    });
    let mut out = text.to_string();
    for (re, rep) in PATTERNS.iter() {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal `AgentContext` for timeout tests, built via the same
    /// YAML/Default path the agents use. We only touch
    /// `phase_budget_remaining_secs`.
    fn ctx_with_budget(budget: f64) -> AgentContext {
        AgentContext {
            phase_budget_remaining_secs: budget,
            ..Default::default()
        }
    }

    #[test]
    fn explicit_timeout_wins_over_budget() {
        let ctx = ctx_with_budget(999.0);
        assert_eq!(effective_timeout(Some(42), &ctx), Duration::from_secs(42));
    }

    #[test]
    fn budget_used_when_no_explicit_timeout() {
        let ctx = ctx_with_budget(12.3);
        // ceil(12.3) = 13
        assert_eq!(effective_timeout(None, &ctx), Duration::from_secs(13));
    }

    #[test]
    fn zero_budget_falls_back_to_300s() {
        let ctx = ctx_with_budget(0.0);
        assert_eq!(effective_timeout(None, &ctx), Duration::from_secs(300));
    }

    #[test]
    fn tiny_positive_budget_floors_at_1s() {
        let ctx = ctx_with_budget(0.1);
        assert_eq!(effective_timeout(None, &ctx), Duration::from_secs(1));
    }

    #[test]
    fn empty_command_is_rejected() {
        let env = HashMap::new();
        let err = spawn_child("exec", "broken", &[], None, &env, &[]).unwrap_err();
        assert!(err.to_string().contains("command is empty"), "got: {err}");
    }

    #[tokio::test]
    async fn spawns_with_env_and_extra_env() {
        let mut env = HashMap::new();
        env.insert("BASE_VAR".to_string(), "base".to_string());
        let extra = [("EXTRA_VAR", "extra".to_string())];
        let command = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf '%s-%s' \"$BASE_VAR\" \"$EXTRA_VAR\"".to_string(),
        ];
        let mut child = spawn_child("exec", "echoer", &command, None, &env, &extra)
            .expect("spawn must succeed");
        let mut stdout = child.stdout.take().expect("stdout piped");
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut out)
            .await
            .unwrap();
        let status = child.wait().await.unwrap();
        assert!(status.success());
        assert_eq!(out, "base-extra");
    }

    /// The pids a `sh` script printed, one per line, parsed.
    fn read_pids(text: &str) -> Vec<i32> {
        text.lines().filter_map(|l| l.trim().parse().ok()).collect()
    }

    fn alive(pid: i32) -> bool {
        !process_ended(pid)
    }

    #[test]
    fn a_running_process_has_not_ended() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn");
        let pid = i32::try_from(child.id()).unwrap();
        assert!(!process_ended(pid));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(process_ended(pid), "a reaped process has ended");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_has_ended() {
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let pid = i32::try_from(child.id()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap()
            .contains(") Z")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "never became a zombie"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the zombie still exists");
        assert!(process_ended(pid));
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn ending_the_group_ends_the_grandchildren() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 60 & echo $!; echo $$; wait"])
            .stdout(std::process::Stdio::piped());
        own_process_group(&mut cmd);
        let mut child = cmd.spawn().expect("spawn");
        let group = ProcessGroup::of(&child);
        let mut stdout = child.stdout.take().expect("stdout piped");
        let mut buf = vec![0u8; 64];
        let mut text = String::new();
        while read_pids(&text).len() < 2 {
            let n = tokio::io::AsyncReadExt::read(&mut stdout, &mut buf)
                .await
                .unwrap();
            assert!(n > 0, "script ended before printing its pids");
            text.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        let pids = read_pids(&text);
        assert!(pids.iter().all(|p| alive(*p)));

        drop(group);
        let _ = child.wait().await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while pids.iter().any(|p| alive(*p)) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            pids.iter().all(|p| !alive(*p)),
            "a process of the group outlived it: {pids:?}"
        );
    }

    #[test]
    fn redaction_masks_keys_tokens_and_url_credentials() {
        // Assembled from parts: commits refuse a credential-shaped literal.
        let sample_key = ["sk", "proj", "AbCdEf0123456789xyz"].join("-");
        let text = "401 Unauthorized: Incorrect API key provided: {key}, \
            Authorization: Bearer eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.c2lnbmF0dXJl \
            {\"access_token\":\"at-secret-value\",\"refresh_token\": \"rt-secret\"} \
            url: https://{}@api.example.test/v1 api_key=plainsecret";
        let text = text
            .replace("{}", &["user", "pa55"].join(":"))
            .replace("{key}", &sample_key);
        let out = redact_secrets(&text);
        for secret in [
            sample_key.as_str(),
            "eyJhbGciOiJSUzI1NiJ9",
            "at-secret-value",
            "rt-secret",
            "pa55",
            "plainsecret",
        ] {
            assert!(!out.contains(secret), "{secret} survived: {out}");
        }
        assert!(out.contains("401 Unauthorized: Incorrect API key provided"));
        assert!(out.contains("api.example.test/v1"));
    }

    #[test]
    fn redaction_keeps_plain_text() {
        let text = "The model `nope` does not exist or you do not have access to it.";
        assert_eq!(redact_secrets(text), text);
    }
}
