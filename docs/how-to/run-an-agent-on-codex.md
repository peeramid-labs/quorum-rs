---
title: Run an agent on Codex
order: 9
tagline: Run a quorum agent on the Codex CLI with your own ChatGPT plan or API key.
---
# Run an agent on Codex

This guide shows you how to run a quorum agent on the [Codex CLI](https://developers.openai.com/codex/), signed in with your ChatGPT plan or an OpenAI API key. The agent answers requests and takes part in deliberations by running `codex exec`; Codex submits its answer through quorum's MCP tools.

An agent on a personal plan answers its owner's requests only; agents that other people or councils use run on an API key.

## 1. Install and sign in to Codex

Install Codex 0.178.0 or newer, then sign in with Codex's own command. quorum never reads, stores or sends the sign-in.

```bash
npm install -g @openai/codex
codex login                                      # ChatGPT plan, in the browser
printenv OPENAI_API_KEY | codex login --with-api-key   # or an API key
codex login status                               # exits 0 when signed in
```

`quorum init` finds `codex` on `$PATH`, shows its version and sign-in state, and offers **Codex (your ChatGPT plan or API key)** as a provider.

## 2. Add the provider and an agent

```yaml
providers:
  codex_cli:
    type: codex

agents:
  - name: my-codex
    provider_id: codex_cli
    model_name: custom          # `custom` runs the model of Codex's own config
```

No `api_key`: Codex uses its own sign-in. To pick a model, set `model_name` to a model your plan offers (it is passed as `--model`).

## 3. Set its access, if needed

Options go under the agent's `provider_config:`. All are optional; the fields are documented on `CodexProviderConfig` in the rustdoc.

```yaml
    provider_config:
      working_dir: "/home/me/project"   # Codex's working root (--cd)
      context_files: ["docs/spec.md"]  # inlined into a new session's instructions
      writable: true                    # workspace-write sandbox instead of read-only
      add_dirs: ["/home/me/notes"]      # more writable roots (--add-dir)
      timeout_secs: 900
```

The default runs Codex's shell in its **read-only** sandbox with no approval prompts (`approval_policy = "never"`): the model's commands write nothing, and they read every file the user running quorum can read — outside `working_dir` too, Codex's own sign-in file in `~/.codex` among them. An agent that takes questions from other people therefore runs as a separate user, in a container or on a separate machine. Web search follows Codex's own configuration.

- For edits in the working directory and `add_dirs`, set `writable: true`.
- For full access, on a machine that is isolated by other means, set `sandbox_mode: "danger-full-access"`.
- Any other Codex option goes through `extra_args`, after the ones quorum sets — for example `extra_args: ["-c", "web_search=\"disabled\""]`.

Codex also loads your `~/.codex/config.toml` (or `$CODEX_HOME`), so settings there apply to the agent.

## 4. Run it

```bash
quorum serve --nats-url <url>
```

At start the agent checks once that `codex` exists and is new enough, and logs whether it is signed in. A thread or job keeps one Codex session: later turns resume it with `codex exec resume`.

## When it fails

| Message | What to do |
|---|---|
| `the Codex CLI was not found at codex` | Install it, or set `provider_config.binary` to its path. |
| `Codex CLI x is older than 0.178.0` | `npm install -g @openai/codex`. |
| `Codex is not signed in on this machine` | Run `codex login` or `codex login --with-api-key` as the user that runs quorum. |
| `the Codex plan limit is reached; it resets at …` | Nothing: the agent waits until the reset time and retries under its `limits:` policy (see [Run an agent fleet](run-an-agent-fleet.md#set-how-an-agent-waits-out-usage-limits-and-outages)). |
| `the model is not available to Codex` | Set `model_name` to a model your plan offers, or `custom`. |

Codex's error output is redacted before quorum logs or returns it.
