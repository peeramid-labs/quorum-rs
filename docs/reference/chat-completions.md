---
title: Chat Completions API
order: 2
tagline: The OpenAI-compatible /v1/chat/completions endpoint, answered by a deliberation Sphera seats.
---
# Chat Completions API

`POST /v1/chat/completions` takes OpenAI's Chat Completions request and
answers it with a deliberation: a council of seats proposes, judges and
settles one answer. An OpenAI client works with it unchanged, by its base URL
and a token.

What works unchanged, what to know, the `sphera` object, the added error
codes, the settings and the routes are listed in
[OpenAI compatibility](openai-differences.md).

## Do this: mark the tools that only read

A council calls a read tool while it deliberates and delivers a write once,
in the settled answer. It can do that only when it knows which tools only
read, so mark each tool that only reads, one of three ways
([Tool effects](#tool-effects)): `sphera.tool_effects`, `effect: "read"` on
the tool or its function, or MCP's `annotations.readOnlyHint: true`. A tool
left unmarked is treated as a write: the council does not call it while it
thinks, and its call comes once, at the end. A program that leaves its lookup
tools unmarked still works, but its council reasons without ever seeing their
results.

```python
# before: get_order is taken as a write, never called while the council thinks
client.chat.completions.create(model="sphera", messages=messages, tools=tools)
# after: the council calls get_order while it thinks
client.chat.completions.create(
    model="sphera", messages=messages, tools=tools,
    extra_body={"sphera": {"tool_effects": {"get_order": "read"}}})
```

## Endpoint

```http
POST /v1/chat/completions
Authorization: Bearer <token>
Content-Type: application/json
```

## Request

```json
{
  "model": "sphera",
  "messages": [
    {"role": "system", "content": "You are a helpful assistant."},
    {"role": "user", "content": "What is 2 + 2?"}
  ],
  "stream": true,
  "tools": [
    {
      "type": "function",
      "function": {
        "name": "calculator",
        "description": "Evaluate math expressions",
        "effect": "read",
        "parameters": {"type": "object", "properties": {}}
      }
    }
  ]
}
```

### Request fields

Each request field of `POST /v1/chat/completions` and `POST /v1/responses`
has one handling: honoured, honoured with a stated difference, accepted
without effect, or refused. A field outside the list, or one it refuses,
answers `400` with `type: "invalid_request_error"` and `param` naming the
field as sent (`n`, `tools[1].type`, `messages[0].weight`). A field whose
value is `null` reads as absent.

`reasoning_effort` takes each value OpenAI defines and sets how thoroughly the
council works before it answers: `none`, `minimal` and `low` as `low`,
`medium` as `medium`, `high` and `xhigh` as `high`. `effort` in the `sphera`
object wins over it. `reasoningEffort` is read as `reasoning_effort`.

```json
{"error": {"message": "`n` is refused: A council settles one answer; only `1` is served.",
           "type": "invalid_request_error", "param": "n", "code": null}}
```

### Messages and history

| Request | What the seats read |
|---|---|
| `content` as text parts | the parts' text, joined in order with a newline |
| a `system` or `developer` message | client instructions, ahead of the conversation |
| an assistant message with `refusal` and no `content` | a turn `[assistant] <refusal>` |
| an assistant message with `tool_calls` | a turn `[assistant] called <name> with <arguments> (call <id>)` |
| a `role: "tool"` message | a turn `[tool] result of call <tool_call_id>: <content>` |

## Model

Four models are offered. Each is answered by Sphera, which picks the seats and
the rounds:

| Model | Sphera weighs first |
|---|---|
| `sphera` | its own balance of quality, time and cost |
| `sphera-pro` | the answer's quality |
| `sphera-fast` | time |
| `sphera-cheap` | cost |

`priorities` in the [`sphera` object](#the-sphera-object) wins over the
model's. The answer's `model` and its `x-nsed-model` header name the model
that answered.

| Model string | Answered by | Reported as |
|---|---|---|
| `sphera`, `sphera-pro`, `sphera-fast`, `sphera-cheap` | Sphera | the name sent |
| an agent id the caller owns | that agent alone | the agent id |
| an id `GET /v1/components` lists for the caller | that one model alone | the name sent |
| another name starting with `sphera/` or the caller's own name and `/` | nobody: `404` with `code: "model_not_found"` and `param: "model"` | — |
| a name with an `eu` segment (`sphera:eu:cheap`), or naming a policy that runs only in the EU | Sphera, with `requirements.regions: ["eu"]` | `sphera` |
| a name of a confidential policy (`nsed:confidential:cheap`, `nsed:tee:phala`) | that policy, on its enclave seats | the name sent |
| a name with a `confidential` or `tee` segment that names no confidential policy | nobody: `404` with `code: "model_not_found"` and `param: "model"` | — |
| a name of an application's team (`nsed:legal-se:0v1`) | that team's policy | the name sent |
| any other name (`nsed:*`, `gpt-4o`, a policy id) | Sphera, as `sphera` | `sphera` |

## The `sphera` object

A request states native job fields in a top-level `sphera` object, each read
as the `POST /deliberation` field of the same name. `nsed` is its alias; a
body with both is a `400` with `param: "nsed"`.

| Key | Holds |
|---|---|
| `requirements` | policies, models, agents, capabilities, regions and cost ceiling the job requires |
| `cost_ceiling` | the same as `requirements.cost_ceiling`, in USD |
| `priorities` | weights on cost, accuracy and speed |
| `variables` | values forwarded to the seats |
| `room_id`, `conversation_id`, `parent_job_id`, `new_turn` | the job's room and thread |
| `timeout_seconds`, `scope`, `time_dial` | the job's time limit |
| `deliberation_rounds`, `min_rounds`, `round_interval_secs`, `effort` | the job's rounds; `effort` overrides `reasoning_effort` |
| `allowed_regions`, `agent_filter`, `service_tier`, `output` | the fields of the same name |
| `unattended` | `true` for a call the caller makes by itself, with nobody to ask |
| `tool_effects` | each tool's effect by name; see [Tool effects](#tool-effects) |

A field the call already carries (`messages`, the tools) or that Sphera
decides (the agents, the policy), any other key, or a value of the wrong
type is a `400`.

```json
{
  "model": "sphera",
  "messages": [{"role": "user", "content": "Is a verbal contract binding in Sweden?"}],
  "sphera": {"requirements": {"regions": ["eu"]}, "cost_ceiling": 0.05}
}
```

## Tool effects

Each tool reads or writes. Its effect is the first found of:

1. `sphera.tool_effects`, a map from tool name to effect;
2. `effect` in the tool: `tools[].function.effect`, or `tools[].effect`;
3. MCP's `annotations.readOnlyHint: true`, in the same two places, a read.

An effect is `"read"`, `"write"`, or a full effect,
`{"type": "write", "required": true, "check": {…}}`. A tool stating none is a
write unless the deployment sets otherwise, and the answer names it in
`sphera.tools.assumed_write`. A wrong effect, or a map entry naming no tool,
is a `400` with `param` naming where it was sent
(`tools[0].function.effect`, `sphera.tool_effects.send_email`).

| `tool_choice` | The seats are offered |
|---|---|
| `auto` | every tool |
| `none` | no tool |
| `required` | every tool, and the turn's answer calls one: a read the council asks, or a write of the settled answer |
| `{"type": "function", "function": {"name": …}}` | that tool alone, and the turn's answer calls it, a read or a write |

`required` and a named function hold for the turn. Once the turn has called a
tool, the call that sends the tool results may end in text while it still
says `required`. A write named this way arrives once, in the settled answer.
`required` with no tool sent, or a function naming no tool of `tools`, is a
`400` with `param: "tool_choice"`.

`POST /v1/responses` delivers no settled writes yet: a tool there that
writes, a tool stating no effect included, is refused with `400` and `param`
naming it.

## The tool loop

A job is one assistant turn that the client drives over several calls, as
OpenAI's loop does:

1. Mark each tool `read` or `write` ([Tool effects](#tool-effects)).
2. Send the call. When the seats ask a read, the answer is an assistant
   message with `tool_calls` and `finish_reason: "tool_calls"`, sent once the
   first read is pending and `orchestrator.compat.tool_gather_ms` (default
   `1500`) has passed. The same read asked by several seats is one call. A
   call id is `call_<job id>_r<n>`.
3. Run each read and send the conversation again with one `role: "tool"`
   message per call at its end. Those trailing results answer the job; the
   answer continues the same job: more reads, or the end.
4. The end is the settled text as `content`. When the settled answer
   writes, its writes are the message's `tool_calls`, each once, in order,
   with ids `call_<job id>_<n>`, and `finish_reason: "tool_calls"`; a losing
   seat's write is never sent. Run them, then send their results as in step 3.
5. For writes the request marked `write`, that call is answered at once with
   the settled text and `finish_reason: "stop"`. When a write was assumed,
   its result may be a read the answer needs: that call starts a new job
   whose history holds the calls and their results.

`parallel_tool_calls: false` gives one call per turn: the reads one by one,
then the writes one by one, the text with the first write. A streamed turn
sends each call whole in one `delta.tool_calls` entry, then the finish chunk,
then `[DONE]`. The same call sent again returns the same ids. Tool results
whose ids name a job of another caller, a read of a finished job, a job no
longer kept, or calls of two jobs answer `409` with
`code: "tool_call_expired"`; no job is started.

A job reading one order and sending one email, non-streaming:

```json
→ {"model": "sphera",
   "messages": [{"role": "user", "content": "Where is order 42? Tell the customer."}],
   "tools": [{"type": "function", "function": {"name": "get_order", "effect": "read", "parameters": {"type": "object"}}},
             {"type": "function", "function": {"name": "send_email", "effect": "write", "parameters": {"type": "object"}}}]}
← {"id": "chatcmpl-sphera-7f…", "object": "chat.completion", "model": "sphera",
   "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": null,
     "tool_calls": [{"id": "call_sphera-7f…_r1", "type": "function",
                     "function": {"name": "get_order", "arguments": "{\"order\":\"42\"}"}}]}}],
   "sphera": {"job_id": "sphera-7f…", "pending": true}}

→ the same body, its messages followed by
  {"role": "assistant", "content": null, "tool_calls": [{"id": "call_sphera-7f…_r1", …}]},
  {"role": "tool", "tool_call_id": "call_sphera-7f…_r1", "content": "Shipped on Monday."}
← {"id": "chatcmpl-sphera-7f…", "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
     "role": "assistant", "content": "Order 42 shipped on Monday; I emailed the customer.",
     "tool_calls": [{"id": "call_sphera-7f…_1", "type": "function",
                     "function": {"name": "send_email", "arguments": "{\"to\":\"ann@example.com\"}"}}]}}],
   "usage": {"prompt_tokens": 5120, "completion_tokens": 940, "total_tokens": 6060},
   "sphera": {"job_id": "sphera-7f…", "consensus": 0.82, "settled": true, "rounds": 2, …,
              "tools": {"assumed_write": [], "reads": 1, "writes": 1}}}

→ the same body again, its messages followed by that assistant message and
  {"role": "tool", "tool_call_id": "call_sphera-7f…_1", "content": "sent"}
← {"id": "chatcmpl-sphera-7f…", "choices": [{"index": 0, "finish_reason": "stop", "message": {
     "role": "assistant", "content": "Order 42 shipped on Monday; I emailed the customer."}}], …}
```

## A JSON answer

`response_format` `json_schema` or `json_object` on a call Sphera answers:

| Step | What happens |
|---|---|
| The call arrives | The schema is compiled. One that does not compile, or that refers to a document elsewhere, is a `400` with `param: "response_format.json_schema.schema"`, and no job starts. |
| The seats answer | The client instructions state the format and the schema to every seat. |
| The answer settles | It is read as JSON, a Markdown code fence around it removed, and checked against the schema; `json_object` takes one JSON object. |
| It fails the check | A job of one round writes it again, given the answer and the check's first error, up to `orchestrator.compat.structured_repair_attempts` (default `1`) times. |
| It still fails | A refusal in OpenAI's shape: `message.content: null`, `message.refusal` naming the error, `finish_reason: "stop"`. |

`strict: true` and `strict: false` give the same check. A stream gives the
checked JSON whole in one `content` delta, or the refusal in a
`delta.refusal` chunk, then the finish chunk. With tools, the format holds
for the settled text and the writes come beside it.

## Response

### Non-streaming (`stream: false`)

```json
{"id": "chatcmpl-sphera-…", "object": "chat.completion", "model": "sphera",
 "choices": [{"index": 0, "message": {"role": "assistant", "content": "Yes."}, "finish_reason": "stop"}],
 "usage": {"prompt_tokens": 5120, "completion_tokens": 940, "total_tokens": 6060},
 "sphera": {"job_id": "sphera-…", "consensus": 0.82, "settled": true, "rounds": 2,
            "seats": [{"id": "hosted--op_ann--peer-01", "model": "deepseek-v4"}, {"id": "agent-7"}],
            "claims": [{"claim": "A verbal contract binds.", "verdict": "verified", "reason": "Avtalslagen 1 §"}],
            "claims_truncated": false, "unapplied": ["temperature"],
            "details": "/deliberation/sphera-…/details"}}
```

### Streaming (`stream: true`)

An SSE stream of `chat.completion.chunk` events. Rounds stream as
`reasoning_content` deltas; the answer arrives whole in one `content` delta.

```text
data: {"id":"chatcmpl-abc","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}

data: {"id":"chatcmpl-abc","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"reasoning_content":"Round 1 complete"},"finish_reason":null}]}

data: {"id":"chatcmpl-abc","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"The answer is 4."},"finish_reason":null}]}

data: {"id":"chatcmpl-abc","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]
```

During idle periods the server sends an SSE comment `: keep-alive` every 15
seconds.

### `usage` and the `sphera` object

The final answer of a call Sphera answers carries `usage` and one `sphera`
object. `usage` holds `prompt_tokens`, `completion_tokens` and
`total_tokens`, added up over every seat's calls in the job and its repair
jobs. A council over several rounds reads many times what one model would.

| Field | What it is |
|---|---|
| `job_id` | The job. |
| `pending` | `true` on a turn that ends in read calls the caller answers. |
| `consensus` | The room's agreement after the last round, from 0 to 1; `null` before a round is judged. |
| `settled` | Whether the room agreed enough to call the answer settled. |
| `rounds` | The rounds the job ran. |
| `seats` | `[{id, model}]`, every seat that wrote or judged; `model` is named for the caller's own seats only. |
| `claims` | `[{claim, verdict, reason}]`, each claim the judges assessed in the answer, once, with its worst verdict (`wrong`, `contested`, `unverified`, `unknown`, `verified`); at most `orchestrator.compat.sphera_max_claims` (default `50`). |
| `claims_truncated` | More claims were assessed than are listed. |
| `unapplied` | The request fields accepted without effect. |
| `details` | `/deliberation/{job_id}/details`, where every round, evaluation and the trail are read. |
| `tools` | On a call with tools: `assumed_write`, the tools taken as writes; `reads`, the read calls the caller was asked; `writes`, the writes of the settled answer. |

A stream carries `sphera` on its finish chunk. With
`stream_options.include_usage: true` it ends with a chunk whose `choices` is
empty, carrying `usage` and `sphera`, before `[DONE]`. A turn that ends in
read calls carries `sphera: {"job_id": …, "pending": true}` and no `usage`.
`stop` cuts the settled text at the first stop sequence found, before a JSON
format is checked.

### The job id

The job id is the `x-nsed-session-id` response header, on streaming and
non-streaming answers, and `delta.nsed_session_id` on the first chunk. The
completion id is `chatcmpl-<job id>`, and each call id of the
[tool loop](#the-tool-loop) names the job. A client that drops unknown fields
reads the job id from the header and the rest from `details`.

### Stream delta fields

| Field | When | Holds |
|---|---|---|
| `nsed_session_id` | First chunk of the stream | The job id. |
| `nsed_waiting` | First chunk, and a later chunk when the job starts to wait | The job's wait for approval or for its start, `null` when it runs. |
| `nsed_round` | Each proposal and each round summary | `{round, total_rounds, progress, scored, candidates}`, each candidate `{agent_id, score, content_preview, thought_preview, claims}`. |
| `nsed_injected` | A follow-up injected into the running job | `{message, round, sequence}` |
| `nsed_finalized` | A local user pick | `{chosen_agent_id, round}` |

## A call sent again, a long call, a call over its ceiling

| Call | Answer |
|---|---|
| The same body from the same caller within the dedup window, or the same `Idempotency-Key` header | It joins the job the first call started, streamed or not; no second job runs. |
| A non-streaming call whose job has not settled within `orchestrator.compat.blocking_limit_secs` (default `540`) | `504` with `type: "api_error"`, `code: "deliberation_still_running"` and the job in `error.job_id`. The job runs on, and the same call sent again within the dedup window joins it. |
| A non-streaming call whose job is predicted above its ceiling | `403` with `type: "permission_error"`, `code: "cost_ceiling_exceeded"`, `predicted_cost` and `cost_ceiling`; nothing is kept. |

```json
{"error": {"message": "The deliberation sphera-… is still running. Send the same call again to wait for it, or stream it from GET /v1/chat/completions/sphera-…/resume.",
           "type": "api_error", "param": null, "code": "deliberation_still_running",
           "job_id": "sphera-…"}}
```

`GET /v1/chat/completions/{job_id}/resume` streams a chat call's job again
from its first event, in the same shape as the original stream.

## Model list (`GET /v1/models`)

`GET /v1/models` answers every caller, with a token or without, an OpenAI
model list of the four models:

```json
{"object": "list", "data": [
  {"id": "sphera", "object": "model", "created": 0, "owned_by": "sphera"},
  {"id": "sphera-pro", "object": "model", "created": 0, "owned_by": "sphera"},
  {"id": "sphera-fast", "object": "model", "created": 0, "owned_by": "sphera"},
  {"id": "sphera-cheap", "object": "model", "created": 0, "owned_by": "sphera"}
]}
```

`GET /v1/models/{model}` answers one entry of the list. Any other id answers
`404`:

```json
{"error": {"message": "The model `gpt-4o` does not exist or you do not have access to it.",
           "type": "invalid_request_error", "param": "model", "code": "model_not_found"}}
```

## Components (`GET /v1/components`)

`GET /v1/components` answers a caller with a token the models they may name
in `model` to run one directly, as `<operator>/<provider>/<model>`. Every
entry listed runs:

| Entry | Listed when | Naming it runs |
|---|---|---|
| `<your name>/<provider>/<model>` | exactly one online agent of yours runs the model | that agent alone, on both routes |
| `sphera/<provider>/<model>` | a single-model policy you may use answers on a hosted agent running it | that model alone, on `POST /v1/chat/completions` |

```json
{"object": "list", "data": [
  {"id": "ann/anthropic/claude-opus-4", "object": "component", "owned_by": "ann"},
  {"id": "sphera/openrouter/deepseek/v4-flash", "object": "component", "owned_by": "sphera"}
]}
```

A hosted component's answer is the model's text with `finish_reason: "stop"`,
`model` the id, `usage` when the model reports its token counts,
`nsed_metadata.mode: "passthrough"`, and no `sphera` object. Streamed, it is
a role chunk, one content chunk, the finish chunk, a usage chunk with
`stream_options.include_usage`, then `[DONE]`. `tools`, a JSON
`response_format` and the `sphera` object answer `400` naming the field.

Without a token the route answers `401`; another caller's entries never
show. `GET /v1/components/{id}` answers one entry; any other id answers
`404` with `code: "model_not_found"`.

## Routes under `/v1/`

| Route | Serves |
|---|---|
| `POST /v1/chat/completions` | Chat Completions, answered by a deliberation. |
| `GET /v1/chat/completions/{job_id}/resume` | The stream of a chat call's job again, from its first event. |
| `POST /v1/responses` | Responses, answered by a deliberation. |
| `GET /v1/models` | `sphera`, `sphera-pro`, `sphera-fast` and `sphera-cheap`. |
| `GET /v1/models/{model}` | One entry of `/v1/models`. |
| `GET /v1/components` | The models a caller may name in `model` to run one directly, their own and the hosted ones they may use. |
| `GET /v1/components/{id}` | One entry of `/v1/components`. |
| `GET /v1/compat` | The [compatibility tables](openai-differences.md) as JSON with a `version` key, the settings at the values the deployment runs; answers without a token. |

Every other route under `/v1/`, such as `POST /v1/embeddings`, answers `404`
with `code: "unknown_url"`, its message naming the method and path sent.

## Client configuration

### Cursor

```json
{
  "openai.apiBase": "http://localhost:8080/v1",
  "openai.apiKey": "your-token"
}
```

### Chatbox

Provider: OpenAI-compatible
Base URL: `http://localhost:8080/v1`
Model: `sphera`

### Vercel AI SDK

```typescript
import { createOpenAI } from '@ai-sdk/openai';

const nsed = createOpenAI({
  baseURL: 'http://localhost:8080/v1',
  apiKey: 'your-token',
});
```
