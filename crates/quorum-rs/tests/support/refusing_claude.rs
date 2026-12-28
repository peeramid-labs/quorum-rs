//! A stand-in `claude` program whose provider refuses requests.
//!
//! Like Claude Code, `--resume <id>` of a session it never started exits 1
//! with nothing on stderr, and `--session-id <id>` starts that session. A
//! run that reaches the provider is refused when it is one of the first
//! `refusals` such runs or its prompt holds [`REFUSE_ME`]: the provider's
//! notice as the `--output-format json` error result, exit 1. Any other run
//! answers through the seat's MCP server with `nsed_propose`.
//!
//! Each run appends `resume <id>` or `fresh <id>` to `calls` in the
//! program's directory.
//!
//! The including test also includes `support/test_program.rs` as
//! `test_program`.

#![allow(dead_code)]

use std::path::Path;

/// The provider's refusal notice, as the CLI reports it.
pub(crate) const NOTICE: &str = "API Error: Fable 5.2's safeguards flagged this message \
(https://www.anthropic.com/legal/aup).\\nIt looked like a request for Claude's internal \
reasoning. Start a new session, or later messages can be flagged too.";

/// The provider's sentence a refused seat's failure names.
pub(crate) const SENTENCE: &str =
    "Fable 5.2's safeguards flagged this message (https://www.anthropic.com/legal/aup).";

/// A task whose prompt holds this is refused on every run.
pub(crate) const REFUSE_ME: &str = "refuse-me";

/// The answer a run that is not refused submits.
pub(crate) const ANSWER: &str = "the answer";

/// Writes the program as `claude` into `dir`.
pub(crate) fn write(dir: &Path, refusals: usize) {
    std::fs::write(dir.join("refusals"), refusals.to_string()).expect("refusals file");
    let accept =
        "-H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream'";
    let script = format!(
        r#"#!/bin/sh
dir=$(dirname "$0")
mode=
id=
cfg=
prev=
for a in "$@"; do
  [ "$prev" = "--resume" ] && mode=resume && id=$a
  [ "$prev" = "--session-id" ] && mode=fresh && id=$a
  [ "$prev" = "--mcp-config" ] && [ -z "$cfg" ] && cfg=$a
  prev=$a
done
echo "$mode $id" >> "$dir/calls"
prompt=$(cat)
if [ "$mode" = resume ] && ! grep -qx "$id" "$dir/sessions" 2>/dev/null; then
  exit 1
fi
[ "$mode" = fresh ] && echo "$id" >> "$dir/sessions"
echo asked >> "$dir/asked"
asked=$(wc -l < "$dir/asked")
refuse=no
[ "$asked" -le "$(cat "$dir/refusals")" ] && refuse=yes
case "$prompt" in *{REFUSE_ME}*) refuse=yes ;; esac
if [ "$refuse" = yes ]; then
  cat <<'EOF'
{{"type":"result","subtype":"success","is_error":true,"result":"{NOTICE}"}}
EOF
  exit 1
fi
url=$(sed -E 's/.*"url":"([^"]+)".*/\1/' "$cfg")
sid=$(curl -s -D - -o /dev/null {accept} \
  -d '{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-03-26","capabilities":{{}},"clientInfo":{{"name":"fake","version":"1"}}}}}}' \
  "$url" | tr -d '\r' | sed -n 's/^[Mm][Cc][Pp]-[Ss]ession-[Ii][Dd]: //p')
curl -s -o /dev/null {accept} -H "Mcp-Session-Id: $sid" \
  -d '{{"jsonrpc":"2.0","method":"notifications/initialized"}}' "$url"
curl -s -o /dev/null {accept} -H "Mcp-Session-Id: $sid" \
  -d '{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"nsed_propose","arguments":{{"thought_process":"t","content":"{ANSWER}"}}}}}}' \
  "$url"
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done"}}'
"#
    );
    super::test_program::write_program(&dir.join("claude"), &script);
}

/// Refuses the next `n` runs of the program in `dir` that reach the
/// provider.
pub(crate) fn refuse_next(dir: &Path, n: usize) {
    let asked = std::fs::read_to_string(dir.join("asked"))
        .unwrap_or_default()
        .lines()
        .count();
    std::fs::write(dir.join("refusals"), (asked + n).to_string()).expect("refusals file");
}

/// Each run of the program in `dir`, in order: `resume <id>` or `fresh <id>`.
pub(crate) fn calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// A fleet of one `claude` agent named `name` that runs the program in `dir`
/// and waits through no limits.
pub(crate) fn fleet(dir: &Path, name: &str) -> quorum_rs::config::AgentFleetConfig {
    let yaml = format!(
        r#"
providers:
  claude_cli:
    type: claude
agents:
  - name: {name}
    provider_id: claude_cli
    model_name: sonnet
    limits:
      retries: 0
    provider_config:
      working_dir: "{dir}"
      env:
        PATH: "{dir}:/usr/bin:/bin"
"#,
        dir = dir.display(),
    );
    serde_yaml::from_str(&yaml).expect("fleet yaml must parse")
}

/// The `claude` agent `name` of [`fleet`], built through the registry.
pub(crate) fn agent(dir: &Path, name: &str) -> std::sync::Arc<dyn quorum_rs::agents::NsedAgent> {
    let registry = quorum_rs::providers::ProviderRegistry::with_builtins();
    let (cfg, provider) =
        quorum_rs::config::load_agent_from_config_with_registry(&fleet(dir, name), name, &registry)
            .expect("the claude agent loads");
    registry
        .build_agent("claude", &cfg, &provider)
        .expect("the claude factory runs")
        .expect("the claude factory builds an agent")
}
