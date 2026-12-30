---
title: Provider registry
order: 5
tagline: Why providers are a registry of integrations that list their models and build agents, extendable without forking.
---

# Provider registry

Why agent providers are a registry of factories rather than a hard-coded `match`, and what that buys a third-party crate.

## The problem it replaces

`quorum serve` turns each agent in a fleet config into a running NATS worker. Picking *which* agent implementation to build is driven by one string — `provider.type` in the YAML:

```yaml
providers:
  my_llm:
    type: openai        # ← dispatch key
    base_url: "https://api.openai.com/v1"
    api_key: "${OPENAI_API_KEY}"
```

Historically that dispatch was a `match provider.provider_type { "exec" => …, "mcp" => …, "claude" => …, _ => … }` inside `serve::build_worker`, and the "is this provider local, so it needs no API key?" question was a second, separate `matches!()` list in `config.rs`. Adding a provider type meant editing both, plus the construction plumbing — and a downstream crate could not add a provider type **at all** without forking the SDK.

## The shape now

Every provider is a [`ProviderFactory`](../reference/README.md). A [`ProviderRegistry`](../reference/README.md) maps `provider_type` → factory. `build_worker` does one lookup; the factory owns construction.

```mermaid
flowchart TD
    A["quorum.yml<br/>provider.type"] --> B["build_worker"]
    B --> C["ProviderRegistry::build_agent(type, …)"]
    C -->|registered| D["ProviderFactory::build_agent"]
    C -->|unknown| E["Ok(None) — skip agent, warn"]
    D --> F["Arc&lt;dyn NsedAgent&gt;"]
    F --> G["NatsNsedWorker::from_dyn_agent"]
```

The trait is small. A factory is the integration for one provider type, with two jobs: list the models the provider offers, and build an agent for one of them.

```rust
#[async_trait::async_trait]
pub trait ProviderFactory: Send + Sync {
    fn provider_type(&self) -> &str;
    fn requires_api_key(&self) -> bool { false }   // remote deployments only
    async fn models(&self, provider: &ProviderEntry) -> Result<Vec<ModelOffer>>;  // default: the `models:` block
    fn direct_model(&self, agent_config: &AgentConfig, provider: &ProviderEntry)
        -> Option<Box<dyn AiModel>>;  // default: None; the model `quorum smoke` calls
    fn limit_signal(&self, error: &anyhow::Error) -> Option<LimitSignal>;  // default: None
    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>>;
}
```

### Two return signals

- `Ok(Some(agent))` — built; the worker boots.
- `Ok(None)` — **skip this agent cleanly**. The fleet keeps booting its other agents. Built-ins use this when a config section is missing (`provider_type=exec` with no `exec:` block) or unrecoverable (`ollama` with no `base_url`), having already logged *why*.
- `Err(_)` — surfaced as the worker-build error.

An unknown `provider_type` (typo, or a factory nobody registered) is itself an `Ok(None)` skip, with a warning that lists the registered set — the same fail-soft behaviour the old catch-all arm had.

### `requires_api_key` ⇒ `is_local`

`ProviderRegistry::is_local(type)` is `registered && !requires_api_key()`. This is the single source of truth for the placeholder-API-key exemption that used to be a hand-maintained `matches!("exec" | "mcp" | "claude" | …)`. A subprocess provider (`exec`, `mcp`, `claude`, `codex`), local Ollama, the simulator and `stub` are local; `openai` is not. The types `vllm` and `local` have no factory yet and stay exempt by name in `config.rs`.

## Built-in factories

`ProviderRegistry::with_builtins()` registers these providers:

| `type` | Factory | Agent | `requires_api_key` |
|---|---|---|---|
| `exec` | `ExecFactory` | `ExecAgent` | no |
| `mcp` | `McpFactory` | `McpAgent` | no |
| `claude` | `ClaudeFactory` | `ClaudeAgent` | no |
| `codex` | `CodexFactory` | `CodexAgent` | no |
| `openai` | `OpenAiCompatibleFactory` | `ProposerEvaluatorAgent` + `OpenAICompatibleModel` | **yes** |
| `ollama` | `OpenAiCompatibleFactory` | same | no |
| `simulated` | `OpenAiCompatibleFactory` | same | no |
| `stub` | `StubFactory` | none: `serve` skips the agent | no |

A `stub` agent runs with no model: a human-in-the-loop hook middleware answers for it. `StubFactory` builds no agent and logs that it skips one.

The three OpenAI-wire-compatible types share one factory implementation, registered three times with the per-type `requires_api_key` flag. Only `openai` gets the `https://api.openai.com/v1` base-URL default; the others must set `base_url` explicitly (a guard so a typoed `type:` can't leak an API key to api.openai.com).

## The `codex` provider beside `claude`

`codex` drives the Codex CLI the way `claude` drives Claude Code: per phase it starts the in-process MCP server with the deliberation tools, runs the CLI with the prompt on stdin, and takes the result the model submits with `nsed_propose` or `nsed_evaluate`. Both keep one CLI session per agent and thread (`conversation_id`, else `session_id`), give a new session the full prompt and instructions and a resumed one the delta, retry once on a lost session or a missing submit call, and wait through rate and plan limits instead of failing the phase. A timeout ends the phase, since it used the whole phase time. A request the provider refuses under its usage policy (Claude Code exits 1 naming its safeguards) is asked once more in a new session; a second refusal fails the task with reason `request_refused` and the provider's sentence. Their config fields share names where they mean the same: `model`, `working_dir`, `env`, `timeout_secs`, `writable`, `add_dirs`, `context_files`, `extra_args`.

They differ where the two programs differ:

| | `claude` | `codex` |
|---|---|---|
| Session id | derived from agent and thread, passed as `--session-id` | minted by Codex; quorum stores it in `~/.nsed/sessions.json` and passes `resume <id>`; a context with neither id gets a new session per phase |
| Instructions | replace Claude Code's system prompt (`--system-prompt`) | added to Codex's own as `developer_instructions` |
| Our MCP server | `--mcp-config` file | a `-c mcp_servers.nsed=…` override for the one run, its tools approved |
| Own tools, default | `bypassPermissions`; `Write`, `Edit`, `NotebookEdit` and `git` in Bash blocked unless `writable` | `approval_policy = "never"`; the `read-only` sandbox, `workspace-write` with `writable`, any mode with `sandbox_mode` |
| Recovering a lost submit | scans Claude's session transcript | reads the `mcp_tool_call` event of the run |
| Plan limit wait | the stated `retry-after`, else the agent's `limits.wait_secs` | until the reset time Codex prints, else the agent's `limits.wait_secs` |
| Program check | none | at start: present, at least 0.178.0, signed in (warning only) |
| Telemetry | `claude_subprocess_*` events | none of its own |
| Usage reported | tokens and `total_cost_usd` from the JSON result | tokens from `turn.completed` |
| Budget cap | `max_budget_usd` | none in Codex |
| Dashboard chat | `ChatCapable` | not offered |

## Usage limits and outages

Every provider meets the same situations: an account at its usage limit, a provider asking to slow down, a provider that is down. What differs is only how each one says so: the Claude CLI prints a notice, Codex an error event, an HTTP API a status code. So recognising a limit belongs to the provider's factory, as `limit_signal`, and everything after it belongs to the registry. `ProviderRegistry::build_agent` wraps each agent it builds in one wait-and-retry loop that asks the factory about every failed phase, waits under the agent's `limits:` policy and, once the retries run out, attaches an `Unavailable` notice that the worker reports the same way for every provider.

The seam sits on the factory, beside `requires_api_key` and `models`, because the registry already holds the factory of every agent it builds; the loop then needs no cooperation from the agent, and `NsedAgent` stays the deliberation contract alone. A factory that does not override `limit_signal` recognises nothing, so its agents' errors reach the worker unchanged. An agent built outside the registry, for example with `ClaudeAgent::new`, runs without the loop.

A wait for the provider is not work the agent does, so the phase's work budget does not shorten it.

## Listing models

A CLI tool such as opencode fronts many models, the same as an HTTP gateway such as OpenRouter, so listing belongs to the same integration that builds the agent. `models()` returns one `ModelOffer` per model: the name sent in requests, and the context window, prices, region, modalities and `Availability` the integration knows. A fact it does not know stays `None`.

| `type` | What `models()` lists |
|---|---|
| `exec`, `mcp`, `claude`, `codex` | the entries of the provider's `models:` block, `Unknown` |
| `stub` | nothing, whatever the `models:` block names |
| `openai`, `ollama`, `simulated` | the provider's `/models` catalog (`Available`, with the context window, prices and retirement date the catalog states), with prices from matching `models:` entries where the catalog states none; a configured model missing from the catalog is `Unavailable`. With no endpoint or an unreachable catalog, the `models:` entries, `Unknown` |

The catalog fetch is the same `ModelAvailability` probe that benches an agent whose model leaves the catalog. It reads prices and retirement dates in the shapes OpenRouter, Requesty and the OpenAI API publish; a catalog in another shape lists ids and context windows only. No built-in knows a region yet.

`ModelOffer::answers_chat` says which of them answer a chat: a model that takes text in and gives out text alone, and that has a chat among its calls where the list states them. `answers_chat_with(&["image"])` takes one that also draws. The list states it in the fields the provider's record names; a model of which nothing is known answers a chat.

What a list has wrong or lacks is set right in a file of models, a line each:

```yaml
example-model-1: text+image->text          # at every provider
example-gateway/example-model-1: text->edits   # at this one alone
```

A name is written in small letters, without what follows a `:` or an `@` in the provider's id. `text.parse::<KnownModels>()` reads the file, `with` adds it to the example the SDK ships, and `correct` puts its lines in the place of what a list of offers states.

The catalog's price is the provider's current rate, and a configured price is typed by hand and goes stale as rates move, so the catalog's price is the offer's price. A configured price that differs is kept beside it in `configured_input_price_per_mtok` and `configured_output_price_per_mtok`, so a stale or deliberately raised figure stays visible to whoever compares them.

## Provider records

A provider record states how one provider is reached: its address, the header its key is sent in, the shape of its model list, and how many requests it is sent. The SDK ships one as an example, `openai`, in `crates/quorum-rs/src/providers/records/shipped.yml`; the others are yours to write, in a file of the same format:

```yaml
- name: example-gateway
  base_url: https://gateway.example.com/v1
  key: {header: x-example-key}       # default: Authorization: Bearer <key>
  headers: {example-version: "1"}    # sent with every request
  models: {pages: after_id}          # default: /models, in one answer
  limits: {concurrency: 4, qps: 2}   # in flight, per second; default: none
```

`key_check` names the call that refuses a bad key, for a provider that shows its models to anyone, and `engine` names the request dialect. `ProviderRecords::shipped().get("openai")` reads a record; an address a person types gets the plain one, `ProviderRecord::custom(address)`. The records of your file are added with `with`, and one of the same name replaces the shipped one. An unknown field, or two records of one name in a file, is refused. The `openai` type takes its default address from the record, and the catalog probe takes the fields of a model's context window and prices from the plain record's list.

A fleet names its records in `provider_records`, a path from the configuration's folder, and an entry under `providers:` names the record it is reached by. The entry then needs its key alone:

```yaml
provider_records: providers.yml
providers:
  gateway:
    record: example-gateway
    api_key: "${GATEWAY_KEY}"
    qps: 1                                # instead of the record's
    key_header: {header: x-other-key}     # instead of the record's
```

`base_url`, `engine`, `concurrency` and `qps` of the entry win over the record's as well. A record that is not found stops the start with its name and the file. The address is the deployment's own choice, so it is called without the guard; a redirect is not followed. A program that builds its agents itself gets the same client from `OpenAiCompatibleFactory::client(entry)`: with the key as the record says, and with the entry's limits, which the clients of one factory share by address.

## Checking a key

`KeyCheck::check` answers the models a key reaches, or a `KeyFault`: `Limited`, `Refused`, `OutOfCredit` or `Unreachable`. The key goes out as the provider's record says, and every page of the list is read. A list tells a bad key only where the provider asks for one, so `key_check` names another call for a list that is open to anyone; without it such a list passes any key. An account without credit shows only where the provider answers `402`.

The caller passes in how a request starts, so an address a person typed goes through a client that vets it; that client must follow no redirect. `Bounds` caps the bytes, pages and time spent on one provider. What the provider wrote is in no error and no log line, since it may quote the key.

A service that runs no agent turns the default features off and `provider-records` on. It gets the records, this check and `answers_chat`, beside the address guard, without the factories, agents and model clients.

## A provider with a record

`OpenAICompatibleModel::for_record(record, key, own, client)` is the model client of a customer's key, and of any provider with a record. The key goes out as the record says, on the `GuardedClient` it is given, which vets the address at every connection and follows no redirect. The key is a `Secret`, and no public constructor pairs a record with a plain HTTP client. What the provider writes may quote the key, so errors and log lines leave it out and an error's detail names only the known phrases the agent acts on, such as `tool_choice`. A name that does not resolve is a transport error, which the agent tries again; an address that is not allowed is not. A call that keeps failing with a `5xx` is given up within a minute, and a connection that is not made in ten seconds is a transport error, so the agent's turn ends and its round goes on.

The client holds its operator's requests to one limit, in flight and per second: the operator's `own` value, else the record's, else `RequestLimits::CAREFUL` where the record states none. Its clones, one for each agent, share that limit, and another operator on the same address has its own. A request over the limit waits until its round ends and then fails with `LlmError::NoRoom`, without a call to the provider.

Of such a provider's answer an agent gets what the client rebuilt: the text, the calls to tools the request offered, the finish reason, and the token counts and cost as numbers. Every other field and header is left behind. An answer without `choices`, or a stream with an event of another form, fails as `LlmError::Parse`. A stream that ends with neither an end mark nor a finish reason is a transport error, which the agent tries again. The answers of a provider the fleet configures reach the agent as before.

## An operator's agents

`KeyAgents` makes the agents of one key: one for each chat model its provider lists, and the ones its owner added, each with settings of its own. All of them answer on one client. `list` gives each agent's configuration and model, and `OperatorWorker::set_each` makes and serves them, also in place of the ones it serves already. A value out of bounds leaves out the agent it belongs to and no other.

`KeyOf` says whose the key is. A customer pays the provider and may have named its address, so the agents of a customer's key report their tokens and no cost, neither one the provider states nor a price of its list. The agents of the deployment's own key report both.

`KeyAgents::follow` reads the provider's list once for all of them, every half hour. A new model becomes an agent, up to 1,500, and an agent its owner added runs on any model of the list; one that two lists in a row do not name leaves, and its agent finishes the tasks it has. A list that cannot be read or names no chat model changes nothing. No model is called to see whether it answers. An agent is down, and said to be in the operator's beat, after its provider says there is no such model or three of its tasks in a row fail on their call. It is up again after five minutes, up to thirty when that goes on, or once a task succeeds.

## How much of an answer is taken

The model client holds every answer to `AnswerLimits`: bytes of the whole, of a line and of one call's arguments, and time to the first byte, between two parts and for all of it. `AnswerLimits::CONFIGURED` holds a provider of the fleet and lies above the longest answer a model gives. `AnswerLimits::GUARDED` holds a provider with a record: it keeps less in memory and waits for an hour at most. `with_answer_limits` sets others. An answer that passes a limit fails with `LlmError::AnswerLimit`, is not asked for again, and no part of it reaches the agent.

## Shared subprocess plumbing

`exec` and `mcp` both spawn an external process with piped stdio and a budget-derived timeout, then diverge completely — `exec` is one-shot stdin→stdout; `mcp` writes a line envelope and then runs a live MCP session over the same pipes. Only that spawn-and-timeout prologue is genuinely shared, so it lives in one place (`providers::cli_base`): `effective_timeout` (explicit `timeout_secs`, else phase budget, else 300s) and `spawn_child` (pipes + `kill_on_drop`, `working_dir`, `env`, then `extra_env` layered last for session-identity vars). The protocol halves stay in their own agents — the base is the overlap and nothing more, not a `use_mcp`-flag mega-struct that fuses two unrelated protocols.

`cli_base` is **public** — a third-party CLI-agent provider reuses `spawn_child`/`effective_timeout` instead of reimplementing the spawn dance. Inside the crate it also holds the process group the `claude` and `codex` providers start their CLI in, so a finished phase, a timeout or a cancelled job ends the CLI together with every command it started, and the redaction applied to Codex's error output.

## Config without a core struct: `provider_config`

Built-in providers have typed config sections on `AgentConfig` (`exec:` / `mcp:` / `claude:`). A third-party provider can't add a field to that core struct without forking — so `AgentConfig` carries a generic `provider_config: HashMap<String, serde_yaml::Value>`. A factory deserializes the whole block into its own type with `AgentConfig::provider_config_as::<T>()`:

```rust
let cfg: MyConfig = agent_config.provider_config_as()?;
```

The typed built-in sections (`exec:` / `mcp:` / `claude:`) remain — `provider_config` is an additional channel, not a replacement. The built-in `claude` provider also reads from it: `ClaudeFactory` falls back to `provider_config` when no typed `claude:` section is set (the typed section wins when present), so the generic path is exercised by a real shipping provider, not only custom ones. The built-in `codex` provider has no typed section at all: it reads `CodexProviderConfig` from `provider_config`, which keeps `AgentConfig` unchanged.

## What a third party gets

A downstream crate implements `ProviderFactory` for its own type, registers it, and passes the registry to `serve_fleet` via `ServeOptions.registry` — no SDK change, no fork:

```rust
let mut registry = ProviderRegistry::with_builtins();
registry.register(Arc::new(MyFactory));
serve_fleet(&fleet, ServeOptions { registry: Some(Arc::new(registry)), ..Default::default() }).await?;
```

`ServeOptions.registry == None` (the default) uses `with_builtins()`, so existing callers and YAML configs are unaffected.

See the [how-to](../how-to/register-a-custom-provider.md) for a complete working factory.
