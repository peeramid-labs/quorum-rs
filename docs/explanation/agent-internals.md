---
title: Agent internals
order: 2
tagline: The quorum-rs crate's library API and agent architecture for Rust developers.
---

# Agent internals

This document covers the internal architecture of the `quorum-rs` crate for developers who want to use it as a Rust library or understand how the reference agent works under the hood.

For running an agent from the CLI, install the `quorum` binary via `cargo install quorum-rs` — the CLI ships in the same crate as the SDK.

## Library Quick Start

```rust
use quorum_rs::agents::{AgentConfig, ProposerEvaluatorAgent};
use quorum_rs::llms::OpenAICompatibleModel;
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::workers::{NatsNsedWorker, NatsNsedWorkerExt, WorkerConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 1. Configure the agent
    let agent_config = AgentConfig {
        name: "my-agent".into(),
        provider_id: "together_ai".into(),
        model_name: "MiniMaxAI/MiniMax-M2.5".into(),
        ..Default::default()
    };

    // 2. Build LLM backend
    let model = OpenAICompatibleModel::new(
        "https://api.together.xyz/v1".into(),
        std::env::var("TOGETHER_AI_API_KEY").unwrap(),
        None,
    );

    // 3. Create the agent with default prompts
    let agent = ProposerEvaluatorAgent::new(
        agent_config,
        Box::new(model),
        Box::new(DefaultPromptSet::new()),
        vec![],  // propose-phase tools
        vec![],  // evaluate-phase tools
    );

    // 4. Connect to NATS and start processing tasks
    let config = WorkerConfig::new(
        "nats://localhost:4222".into(),
        "sphera_jobs".into(),
        "my_agent_consumer".into(),
    );

    // from_agent() auto-wires extensions (user tool handler, chat support)
    let worker = NatsNsedWorker::from_agent(agent, config).await?;
    worker.run().await
}
```

## Architecture

The orchestrator and agent are decoupled over NATS JetStream:

```mermaid
flowchart LR
    O["Orchestrator (Admin)<br/>creates stream 'sphera_jobs'"]
    A["Agent Process<br/>subscribes via NatsNsedWorker"]
    O <-->|NATS| A
```

| Direction | Subject | Purpose |
|-----------|---------|---------|
| Orchestrator → Agent | `nsed.{session}.task.{agent}.propose` | Dispatch propose task |
| Orchestrator → Agent | `nsed.{session}.task.{agent}.evaluate` | Dispatch evaluate task |
| Agent → Orchestrator | `nsed.{session}.result.{round}.{agent}.{action}` | Publish result |
| Orchestrator → All | `nsed.jobs.manifest.{job_id}` | Broadcast job manifest |
| Agent → Orchestrator | `nsed.jobs.ack.>` | Acknowledge manifest |

The orchestrator can run **without any agents**. Agents can **join and leave at any time** — the orchestrator dispatches tasks to whichever agents are online.

## Modules

| Module | Key Types | Purpose |
|---|---|---|
| `agents` | `ProposerEvaluatorAgent`, `UserToolHandler`, `NatsUserToolHandlerFactory` | ReAct-style agent with tool-use loop + direct `chat()` method + `ChatCapable` impl |
| `providers` | `ProviderFactory`, `ProviderRegistry`, `ModelOffer`, `cli_base` | Dispatch registry mapping `provider.type` → factory that lists the provider's models and builds the agent (third parties register their own); `cli_base` holds the exec/mcp shared subprocess spawn + timeout helpers. See [About the provider registry](provider-registry.md). |
| `llms` | `OpenAICompatibleModel`, `RateLimiter` | LLM client (any compatible API) with streaming + rate limiting |
| `llms::strategies` | `NativeStrategy`, `HarmonyStrategy`, `XmlRegexStrategy` | Provider-specific request/response adaptation |
| `llms::simulated` | `SimulatedModel` | Deterministic model for testing |
| `prompts` | `DefaultPromptSet` | Benchmark-validated XML-structured prompts |
| `tools::context` | `ReadProposalTool`, `ReadCritiquesTool`, `ReadOwnProposalTool` | RAG tools for reading deliberation history |
| `tools::sandbox` | `ListFilesTool`, `ReadFileTool`, `WriteFileTool`, `ExecuteCommandTool` | Sandboxed execution tools |
| `tools::user_call` | `UserCallTool` | External tool forwarding via NATS KV |
| `llm_repair` | `repair_tool_calls`, `extract_xml_tool_calls`, `strip_thinking_prefix`, ... | Multi-stage JSON repair for unreliable model output (6 stages: truncation repair → escape repair → lossy sanitization → conversational/markdown extraction → merged field splitting → thinking-token prefix stripping) |
| `workers` | `NatsNsedWorker`, `WorkerConfig`, `NatsScratchpadStore`, `JobManifest`, `NatsNsedWorkerExt`, `NatsNsedWorkerStatusExt` | NATS JetStream worker runtime + ergonomic extension traits |
| `status` | `AgentStatusSnapshot`, `EventLogEntry`, `SharedAgentStatus` | Real-time agent status types |
| `status::server` | `StatusServer` | Embedded HTTP dashboard with chat + config API (feature: `status-server`) |

## How the Agent Works

The `ProposerEvaluatorAgent` implements the `NsedAgent` trait with two main methods, plus a direct chat method:

1. **`propose(ctx)`** -- Generates a solution proposal:
   - Runs a ReAct loop: system prompt -> tool calls -> observations -> ... -> final answer
   - Uses `generate_structured_output` to extract JSON from the model's response
   - Supports context tools (read previous proposals, critiques) and user-defined tools

2. **`evaluate(ctx)`** -- Evaluates peer proposals:
   - Receives all proposals from the current round via `AgentContext`
   - Uses batch evaluation prompts to score each proposal
   - Returns evaluations with scores, justifications, structured claim assessments, disagreement points, stance, and per-category quality scores
   - Extensive serde alias coverage handles LLM field-name hallucination (11+ aliases per field)

3. **`chat(messages)`** -- Direct conversation with the agent's LLM:
   - Bypasses the NSED deliberation protocol entirely
   - Uses the agent's persona with an `<internal_voice>` wrapper that signals the LLM to respond naturally
   - Accepts a full conversation history (`Vec<ChatCompletionRequestMessage>`)
   - Used by the dashboard chat interface (`POST /api/chat`)

### Read tools and write tools

A declared tool may state that it reads or writes (`agents::write_contract`). A read is answered during the cycles. A write is part of the proposal: it takes effect once, and only if that proposal is the settled answer.

```mermaid
sequenceDiagram
    participant Model
    participant Loop as Tool loop
    participant Ledger as Write ledger
    Model->>Loop: call a write tool
    Loop->>Ledger: record the call
    Loop-->>Model: "Recorded as write #n of your proposal"
    Model->>Loop: submit the proposal
    Loop->>Loop: assemble the whole proposal, check every write
    alt a write fails or a required write is missing
        Loop-->>Model: warning naming the tool, the pattern and what is missing
    else the writes pass
        Loop-->>Loop: hand the proposal in with its writes
    end
```

- While proposing, a call to a write tool reaches no handler; the propose task's ledger records it.
- A hosted seat offers the declared write tools in every phase, so each request of a job carries one tool block. A seat that runs Claude Code lists them in every phase so its resumed session keeps one tool list. While evaluating, a call to a write tool reaches no handler, is recorded nowhere and is answered with `WITHHELD_REPLY`. Evaluators see a proposal's writes after its text.
- Before a proposal is handed in, it is assembled whole (through the submission validator, when one is set) and each write is checked. A failed write is removed so the corrected call replaces it.
- After `write_contract.retries` corrections the task fails with the class `write_contract`, and the seat sits out that cycle.
- An exec seat runs once and answers once, so it has no session to correct its writes in: it hands them in as the proposal's `writes`, they are checked once, and a failure fails the task with the class `write_contract`.
- A job may require a tool call (`tool_required` on the context, `"any"` or `{"tool": "<name>"}`; absent by default, so a proposal may carry no tool call). The proposal is then handed in only after one of the seat's calls to a declared read was answered, or with a write that passes its check; a named tool must be the one called. Otherwise the seat is sent back with `ToolCallMissing`, which says what to call.
- A tool declared without an effect is dispatched as a read.
- A hosted seat whose job offers user tools has an `<external_tools>` block at the end of its system message, in every phase. It tells the seat to answer from what a tool returned, to say plainly that anything the results do not hold is its own guess, and to keep the answer as short as the question needs. A job without user tools sends the prompt set's system message unchanged.
- The orchestrator's relay takes a call only from an agent that sits in the job, which guards the tools of the job's caller and the answers given so far. It asks its owner through `JobSeats`, once for every call. Any other call is refused in the same words, whether or not the job exists, and a call is refused too when the question fails or has no answer within three seconds.
- The relay answers a read whose tool and arguments equal a call of the same job the caller already answered with that answer, without asking the caller again. `ToolCallRelayConfig::reuse_read_answers` turns this off, and `ToolCallRelay::answers_reused` counts the answers reused.

### What a seat sends on each request

A provider bills input it has read before at a lower rate when a request
starts with the same bytes as an earlier one. A hosted seat builds each
request so that everything the job repeats comes first and stays byte for
byte the same:

- **The stable opening.** Every request opens with the tool block, the system
  message, then one user message with the date the task was issued and the
  task. The tool block declares the deliberation readers, both submission
  tools and the job's declared tools, write tools included, in every round
  and phase.
- **A job of one round.** A seat proposing in a job of one round has no
  earlier round to read and no candidate to judge. Its tool block declares
  `submit_proposal`, the scratchpad tools and the job's declared tools, and
  its system message is the prompt set's `get_lone_system_message`: the
  default one states the goal, the proposing strategy and the rules. The
  first request of a one-word task is about a third of the size of a council
  seat's.
- **The phase's content.** A second user message carries what the phase is
  given, as the prompt set renders it, closed by a `<turn>` block with the
  round, the phase and the submission tool the phase accepts, then the
  scratchpad. Each phase starts afresh from the stable opening; nothing of an
  earlier phase's tool loop is sent again.
- **The tool loop.** Inside a phase each request is the previous one plus the
  new messages: notes stay as the `update_scratchpad` calls that made them,
  and in the last steps the tools stay while one note says only the
  submission is accepted. The tool list and `tool_choice` are the same on
  every request of a phase. A backend that refuses a forced `tool_choice`
  gets the same request without it, and the seat leaves the choice out of
  its later requests to that model.
- **The route's cache rules.** Where a route needs a marker to cache, or keeps
  a conversation on one upstream by a session field, each deliberation request
  carries them; the session field holds an opaque id of the seat and the job.
  A rule's `marker_on` puts the marker at the top level of the body
  (`request`), on every content block of every message (`each_block`), or on
  the last content block of the stable opening and the last content block of
  the request (`opening_and_last_block`). Marking every block marks the same
  blocks of each repeated message, so each request of a phase still starts
  with the previous one, byte for byte. With `opening_and_last_block` every
  text content is one text block and the marker on the request's last block
  moves to the next request's last block; the content a provider caches
  stays the previous request's, byte for byte. The stable opening is the tool
  block and the messages through the first user message, the one that
  carries the task; a request whose last message holds no block, an
  assistant turn of tool calls alone, carries the marker on the last message
  before it that holds one. A rule's `body_fields` are fixed fields at the
  top level of the body.

The cache use is reported on the telemetry stream. Each request's
`llm_request_complete` event says whether a cached read of the opening was
expected and how it turned out, and each propose or evaluate call's
`deliberation_context_assembled` event carries its requests, expected and
actual cached reads, the longest gap between two requests and the tool calls
that repeat an earlier cycle's. `AgentConfig.conversation` holds the switch; off, a phase sends its
prompt as one user message. To see the requests themselves, [dump the
outgoing prompts](../how-to/dump-outgoing-prompts.md).

A seat that runs Claude Code or Codex keeps one CLI session per job and
resumes it in each phase, so the CLI builds the requests and the seat sees
one run per attempt. Its `deliberation_context_assembled` event counts those
runs: `requests` is the runs behind the call, `cache_reads` the resumed runs
whose result reported at least half the previous run's input as cached
(`DEFAULT_CLI_RESUME_READ_SHARE`), and `cache_reads_expected` the runs that
resumed the session within the cache lifetime the rules give the seat's
provider type, counted from the end of the session's previous run. In the
shipped rules that lifetime is ten minutes for Codex. For Claude Code it is
the seat's prompt cache lifetime described below, five minutes when none is
set. A run that starts a new session expects no read. A resumed run whose
session prefix has left the cache still reads the CLI's own system prompt and
tool definitions from cache, a small part of what the previous run sent, so
that count alone is no read. `longest_request_gap_ms`
is the longest wait between the end of one run of the session and the start
of the next, the time the session spent waiting for the other seats.

Claude Code caches a resumed session's prefix (system prompt, tool
definitions, messages), and a changed set of tool definitions ends that
prefix. The tool list a Claude Code seat advertises is therefore the same in
every phase of a job: `nsed_propose` carries the job's proposal schema in the
evaluate phase too, taken from the propose phase of the same job and session
when the evaluate task carries none, and the declared user tools are listed in
both phases. What a tool call may do still depends on the phase.

A Claude Code seat's provider entry may set `cache_lifetime` to a lifetime
its cache rules offer, `5m` or `1h` in the shipped rules; building the seat
refuses any other value. The seat exports it to the CLI as
`CLAUDE_CODE_PROMPT_CACHE_TTL`, which sets how long the provider keeps the
main conversation's prefix (Claude Code v2.1.242 or later), and counts the
expected reads of its runs with it. With `1h` a session keeps its cache while
the seat waits for the other seats; one-hour cache writes are billed at a
higher rate than five-minute ones. Claude Code requests the hour by itself on
a Claude subscription within its plan's usage, so there the field only makes
the count match; on a key billed per token the default is five minutes. A
`CLAUDE_CODE_PROMPT_CACHE_TTL` entry in the seat's `claude.env` takes
precedence over the field, for the CLI and for the count.

On 2026-12-25 one task's tool loop ran on four routes of Requesty EU, once
with the request shape before this design and once with it. *Allowed* is the
share of the loop's input tokens that repeats the previous request's prefix;
*read* is the share the provider reported as read from cache. After a 330 s
pause one more request showed whether the route still held the prefix.

| Route | Before: allowed / read | This design: allowed / read | Held after 330 s |
|---|---|---|---|
| `vertex/claude-haiku-5-5@eu` | 0.765 / 0.728 | 0.845 / 0.776 | no |
| `azure/gpt-5-mini@swedencentral` | 0.849 / 0.767 | 0.857 / 0.682 | yes |
| `sference/deepseek-v4-flash-0731` | 0.620 / 0.644 | 0.891 / 0.907 | yes |
| `nebius/openai/gpt-oss-120b` | 0.733 / 0.657 | 0.875 / 0.862 | yes |

The Claude route held a prefix for its documented five minutes; the other
three held theirs past the pause, and their cache rules name that lifetime.
The Claude run of this design carried Requesty's `auto_cache` marker, which
added about 26,000 tokens of billed cache writes; the route read from cache
without it, so a Claude request sets `auto_cache` to `false` and places its
own two markers, as the Requesty measurement below shows.

Cache rules are data. The SDK ships one rule file,
[`crates/quorum-rs/src/providers/cache_rules/shipped.yml`](../../crates/quorum-rs/src/providers/cache_rules/shipped.yml),
embedded at build time, with each value's source quoted beside it. An entry
names host patterns and model patterns, where `*` stands for any run of
characters, and the rules of the routes they cover; the first entry that
covers a route decides, and a route no entry covers gets the default: the
provider caches by itself and the request carries nothing. A seat that runs a
CLI and has no base URL is matched by its provider type, `claude` or `codex`.

A fleet's `cache_rules` block adds entries in the same format, consulted
before the shipped ones; `shipped: false` makes them the whole set. A program
can register its own `CacheRuleSource` with
`ProviderRegistry::register_cache_rules`, consulted before both. An entry that
is not valid data refuses the fleet's config at load, naming the field.
`ProviderEntry.cache_lifetime` picks among the lifetimes the route's rules
offer.

```yaml
cache_rules:
  rules:
    - hosts: ["llm.example.test"]
      models: ["acme-*"]
      rules:
        marker: {cache: {on: true}}
        lifetimes: ["5m", "1h"]
        write_price_share: 1.25
        write_price_share_by_lifetime: {1h: 2.0}
        read_price_share: 0.1
        read_renews_lifetime: true
```

The shipped rules for each gateway and each provider's own OpenAI-compatible
endpoint are the ones its documentation states. Price shares are against plain input; a dash
is a fact the documentation leaves open or states only per model elsewhere,
and the rules hold it as unknown.

| Provider | Hosts | What the request carries | Lifetime | Minimum | Write / read | Cached count |
|---|---|---|---|---|---|---|
| OpenRouter, `anthropic/*` | `openrouter.ai`, `*.openrouter.ai` | top-level `cache_control` `{"type": "ephemeral"}`, with `ttl` when the lifetime asked for is the hour, and `session_id` | 5 min or 1 h | 512 to 4,096 by model | 1.25 (2 for the hour) / 0.1 | `prompt_tokens_details.cached_tokens`, `.cache_write_tokens` |
| OpenRouter, Alibaba (`qwen/qwen3-max`, `qwen/qwen-plus`, `qwen/qwen3.6-plus`, `qwen/qwen3-coder-plus`, `qwen/qwen3-coder-flash`, `deepseek/deepseek-v3.2`) | `openrouter.ai`, `*.openrouter.ai` | `cache_control` `{"type": "ephemeral"}` on every content block, and `session_id` | 5 min | 1,024 | 1.25 / 0.1 | `prompt_tokens_details.cached_tokens`, `.cache_write_tokens` |
| OpenRouter, OpenAI | `openrouter.ai`, `*.openrouter.ai` | `session_id` | – | 1,024 | – | `prompt_tokens_details.cached_tokens`, `.cache_write_tokens` |
| OpenRouter, other models | `openrouter.ai`, `*.openrouter.ai` | `session_id` | – | – | – | `prompt_tokens_details.cached_tokens`, `.cache_write_tokens` |
| Requesty, Claude models (`*claude*`) | `router.requesty.ai`, `router.eu.requesty.ai` | `requesty` `{"auto_cache": false}` at the top level (`body_fields`) and `cache_control` `{"type": "ephemeral"}` on the last block of the stable opening and on the last block of the request (`marker_on: opening_and_last_block`), as measured on Requesty EU on 28 December 2026 | 5 min | – | – | `prompt_tokens_details.cached_tokens`, `.caching_tokens` for writes |
| Requesty, other models | `router.requesty.ai`, `router.eu.requesty.ai` | nothing: Requesty caches on these upstreams by itself | 10 min on `azure/*` and `openai/*`; 335 s on `sference/*` and 332 s on `nebius/*`, measured lower bounds | – | – / 1 on `nebius/*` | `prompt_tokens_details.cached_tokens`, `.caching_tokens` for writes |
| Phala | `inference.phala.com` | nothing | – | – | the model's `pricing.input_cache_read` | `prompt_tokens_details.cached_tokens` |
| Anthropic | `api.anthropic.com` | nothing: the compatible endpoint caches nothing | – | – | – | none |
| OpenAI, GPT-5.6 and later | `api.openai.com` | nothing | 30 min, renewed by a read | 1,024 | 1.25 / 0.1 (0.05 on GPT-6.3 Astra, GPT-6.2 Astra and Sol, GPT-6.1 Sol and Terra) | `prompt_tokens_details.cached_tokens` |
| OpenAI, earlier models | `api.openai.com` | nothing | 10 min | – | 1 / – | `prompt_tokens_details.cached_tokens` |
| Alibaba Model Studio (Qwen) | `*.maas.aliyuncs.com`, `dashscope.aliyuncs.com`, `dashscope-intl.aliyuncs.com`, `cn-hongkong.dashscope.aliyuncs.com` | nothing: the implicit cache | – | 1,024 (GLM models: –) | 1 / – | `prompt_tokens_details.cached_tokens` |
| DeepSeek | `api.deepseek.com` | nothing | – | – | 1 / 0.02 on `deepseek-flash`, 0.033 on `deepseek-v4-pro` | `prompt_cache_hit_tokens` |
| Z.ai, Zhipu (GLM) | `api.z.ai`, `open.bigmodel.cn` | nothing | – | – | – | `prompt_tokens_details.cached_tokens` |
| Moonshot (Kimi K3) | `api.moonshot.ai`, `api.moonshot.cn` | nothing | 5 min, renewed by a read | – | 1 / 0.1 on `kimi-k3.1-pro` | `prompt_tokens_details.cached_tokens` |

Anthropic's compatible endpoint states that prompt caching is supported only
on the native Claude API, and it returns `prompt_tokens_details` empty, so a
Claude seat on it reads nothing from cache and its requests report no cached
count. Requesty sells the hour on Anthropic and Vertex through a `ttl` on a
block marker; its rules offer no hour.

On Requesty EU on 28 December 2026, `vertex/claude-sonnet-5@eu` with an
opening of 9,279 tokens, a request that carried nothing was forwarded with
no breakpoint on the first request of every phase: it read and wrote
nothing and was billed at the full input price. With `requesty.auto_cache:
false` and the two block markers, the first request of a phase read the
9,279 tokens of the opening and each later request read the previous one.
Left unset, `auto_cache` adds Requesty's own breakpoints beside the
request's, and three of five later requests wrote the whole prompt again, so
a Claude request sets it to `false`. The seat's expected cache reads count
the first request of a phase on this route, as on every route whose opening
repeats within its lifetime. Model Studio also offers an explicit cache, a `cache_control` marker
on a message block with a five-minute lifetime; a seat uses the implicit one,
which needs no marker. The Z.ai caching page bills a hit at "usually 50%" of
input while its pricing table lists GLM-5.4's cached input at under a fifth,
so the rules leave that share open. Moonshot sells an hour through
`prompt_cache_options`; its rules send nothing and offer the five-minute
default.

A seat on its own key, or on a route that reports no cost, is billed at its
own estimate, and the estimate prices cache tokens at the route's shares.
`write_price_share` is the share of a write at the route's default lifetime;
`write_price_share_by_lifetime` states the share of any other lifetime whose
writes cost differently, such as `{1h: 2.0}` on OpenRouter's Claude models,
and a lifetime it names must be one `lifetimes` offers. The model puts the
shares beside the usage it returns (`ProviderUsage.cache_write_price_share`
and `.cache_read_price_share`), the write share being that of the lifetime
the request asked for: the seat's `cache_lifetime` on a deliberation request,
which carries the marker, and the route's default on any other. The estimate
prices each token read from cache at the seat's `cached_input_price_per_mtok`
when it is set, the operator's own figure, else at the read share of
`input_price_per_mtok`, else at `input_price_per_mtok`; each token written to
cache at the write share of `input_price_per_mtok`, else at
`input_price_per_mtok`. A gateway's usage gives one count of written tokens,
so every write of a call is priced at the share of the lifetime its request
asked for. A cost the provider reports is billed in place of the estimate.

| Call on OpenRouter `anthropic/claude-sonnet-5.5`, input $3, output $15 per million | Estimate |
|---|---|
| 8,000 prompt tokens, 5,000 of them written for five minutes, 200 output | $0.03075 |
| the same, written for the hour | $0.042 |
| 8,000 prompt tokens, 5,000 of them read, 200 output | $0.0135 |
| any of the three on a route whose rules state no share | $0.027 |

## NATS Worker Lifecycle

1. **Connect** -- `NatsNsedWorker::new()` connects to NATS and creates per-agent KV buckets for idempotency and scratchpad storage.
2. **Subscribe** -- Binds durable pull consumers for task and manifest subjects.
3. **Manifest ACK** -- When the orchestrator broadcasts a job manifest listing this agent, the worker sends an `agent_accepted` event.
4. **Task Processing** -- For each incoming task:
   - Deduplicates via idempotency KV bucket
   - Publishes `agent_working` SSE event
   - Attaches `NatsScratchpadStore` for persistent memory
   - Runs `propose` or `evaluate` based on the action in the subject
   - Publishes result (or `agent_error` on failure)

### The worker of an operator

`OperatorWorker` serves every agent of one operator over one connection and one
durable consumer, `agent_{operator}`, which reads `{prefix}.*.task.{operator}.>`.
Each agent runs a task as described above.

- The worker's credential allows what `operator_grants` lists and no making of
  streams, so whoever grants it makes the operator's buckets first, with
  `make_operator_buckets`. The worker opens them when it connects, and a missing
  one is an error that names it. On a connection without a credential, such as a
  broker on a developer's own machine, the worker makes them itself: starting it
  is the one step.
- One process at a time runs an operator. It takes a lease before it reads a task
  or sends the list, and renews it every 5 seconds. Another process waits and
  takes over about 25 seconds after the first is gone, or about 5 seconds when
  the first was shut down and released the lease. The tasks of the first come
  again within 30 seconds. A process that could not
  renew for 15 seconds drops its tasks without an answer and `run` returns
  `LeaseLost`; the process must then end. A broker that is away for longer ends
  every operator's process.
- A task goes to the agent its subject names. An agent that the operator does not
  have, or that is paused, fails its task at once with the round's `.failed`
  marker.
- Up to `OPERATOR_TASKS_AT_ONCE` (1,000) tasks of all agents and jobs run side by
  side; `WorkerConfig::max_concurrent_jobs` sets another number. The broker holds
  the next task back until one is answered.
- The worker reads no job manifests. An agent accepts a job on
  `{api_prefix}.jobs.ack.{job}.{operator}.{agent}` when its first task of that job
  arrives.
- An operator's agent sends no `agent_accepted`, `agent_working` or `agent_error`
  event: their subject names no agent, so with the right to send them one operator
  could speak for another. A failed task, one whose call was not paid among them,
  is heard by its `.failed` marker alone.
- One subscription hears that a job was stopped, and one takes the direct calls
  to all agents.
- The agents are announced in [one list](../reference/agent-identity.md#the-list-of-an-operators-agents),
  and one beat every ten seconds stands for all of them. The first beat follows
  once the broker keeps the list. After a new connection the list is sent again
  under the same revision. A beat names an agent as down while it is paused or
  its model is gone.
- A task whose process died comes again after 30 seconds and is answered by the
  process that runs then. If the first one died after it sent the answer and
  before the broker heard that the task was done, the task is answered twice.

## Status Dashboard & Event Log

The `status` module provides real-time agent monitoring, gated behind the `status-server` feature flag.

### Architecture

```mermaid
flowchart TD
    W["NatsNsedWorker<br/>(push events)"] -->|push events| S["SharedAgentStatus<br/>Arc&lt;RwLock&lt;Snapshot&gt;&gt;"]
    S -->|poll every 2s| SS["StatusServer (axum)<br/>GET /api/status<br/>GET /api/config<br/>POST /api/chat"]
```

- **`AgentStatusSnapshot`** — Shared state with identity, counters, current job, recent tasks (max 20), and event log (max 200 entries). Defined in `quorum-rs`.
- **`EventLogEntry`** — Timestamped lifecycle event (`event_type`, `job_id`, `detail`). Defined in `quorum-rs`.
- **`StatusServer::run(port, status, chat_agent, agent_config)`** — Spawns an embedded axum HTTP server. Uses `Option<Arc<dyn ChatCapable>>` for chat support.

### Event Types

The worker pushes events at each lifecycle transition:

| Event | When | Detail |
|-------|------|--------|
| `connected` | Worker starts listening | `"NATS connected, listening for tasks"` |
| `agent_accepted` | Manifest received, agent selected | `"Accepted job manifest ({task})"` |
| `agent_working` | Task execution begins | `"Round {n} {action}"` |
| `task_complete` | Task finishes successfully | `"{action} ok {ms}ms"` |
| `agent_error` | Task fails | `"{action} failed: {error}"` |
| `heartbeat` | Every 10s | `"idle  uptime {n}s"` or `"busy  uptime {n}s"` |

### Chat API

The `POST /api/chat` endpoint accepts `{ messages: [{ role, content }] }` and forwards the conversation to `agent.chat()`. The system prompt includes the agent's persona with an `<internal_voice>` block that bypasses NSED deliberation constraints.

## LLM Strategies

The `OpenAICompatibleModel` delegates provider-specific quirks to strategy implementations:

| Strategy | When Used | What It Does |
|---|---|---|
| `NativeStrategy` | Default for most providers | Standard tool calling API, handles Cloudflare/vLLM/Together quirks |
| `HarmonyStrategy` | gpt-oss via `harmony` engine | Encodes tool schemas into system prompt for models without native tool support |
| `XmlRegexStrategy` | vLLM with `guided_regex` | Uses XML-based tool calling with regex-guided decoding |

## Rust Configuration Types

### `AgentConfig`

```rust
AgentConfig {
    name: "my-agent".into(),           // Unique agent identifier
    provider_id: "together".into(),     // Provider for strategy selection
    model_name: "meta-llama/...".into(), // Model identifier
    max_iterations: 10,                 // Max ReAct loop iterations
    context_window: 128_000,            // Max context tokens
    temperature: Some(0.7),             // Sampling temperature
    task_precision: TaskPrecision::Standard, // Controls structured output strictness
    ..Default::default()
}
```

### `WorkerConfig`

```rust
WorkerConfig::new(
    "nats://localhost:4222".into(),   // NATS server URL
    "sphera_jobs".into(),             // JetStream stream name
    "agent_consumer".into(),          // Durable consumer name
)
.with_subject_prefix("nsed".into())    // Subject namespace (default: "nsed")
.with_scratchpad_retention(86400 * 7)  // Scratchpad TTL in seconds (default: 7 days)
```

## Trait / implementation map

The agent contract is defined by traits in `quorum_rs::agents` and friends. The reference implementations shipped in this crate map as follows:

| Trait | Reference impl |
|---|---|
| `NsedAgent` | `ProposerEvaluatorAgent` |
| `AiModel` | `OpenAICompatibleModel`, `SimulatedModel`, `SimpleOpenAIModel` |
| `PromptSet` | `DefaultPromptSet` |
| `Tool` | `ReadProposalTool`, `UserCallTool`, sandbox tools, … |
| `UserToolHandlerTrait` | `UserToolHandler` |
| `UserToolHandlerFactory` | `NatsUserToolHandlerFactory` |
| `ChatCapable` | `ProposerEvaluatorAgent` (via `impl ChatCapable`) |
| `ChatStrategy` | `NativeStrategy`, `HarmonyStrategy`, `XmlRegexStrategy` |

Custom agents can implement `NsedAgent` directly. To start from a ready-made ReAct loop with rate-limited LLM access, default prompts, and built-in tools, use `ProposerEvaluatorAgent` (see [`how-to/agent-development.md`](../how-to/agent-development.md)).
