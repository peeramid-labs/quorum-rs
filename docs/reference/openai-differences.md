---
title: OpenAI compatibility
order: 2
tagline: A program written for OpenAI's API runs with a new base URL and key once its read tools are marked; what works unchanged, what to know, the sphera object, the error codes, the settings and the routes.
---
# OpenAI compatibility

A program written for OpenAI's API runs against Noolog with a new base URL and key. Name `sphera` as the model, or `sphera-pro`, `sphera-fast` or `sphera-cheap` to have Sphera weigh answer quality, time or cost first; a model name the program already sends is answered by `sphera`. Each request field of `POST /v1/chat/completions` and `POST /v1/responses` is listed below under how it is handled, followed by the `sphera` object an answer carries, the error codes the routes add, the settings a client meets and the routes served under `/v1/`. `GET /v1/compat` serves the same tables as JSON, with the settings at the values the deployment runs.

The page is generated from the same tables.

## Do this: mark the tools that only read

A council calls a read tool while it deliberates and delivers a write once, in the settled answer. It can do that only when it knows which tools only read, so mark each tool that only reads.

1. `sphera.tool_effects`, a map from tool name to `"read"`
2. `effect: "read"` on the tool or on its function
3. MCP's `annotations.readOnlyHint: true` on the tool

A tool left unmarked is treated as a write: the council does not call it while it thinks, and its call comes once, at the end. A program that leaves its lookup tools unmarked still works, but its council reasons without ever seeing their results.

```python
# before: get_order is taken as a write, never called while the council thinks
client.chat.completions.create(model="sphera", messages=messages, tools=tools)
# after: the council calls get_order while it thinks
client.chat.completions.create(
    model="sphera", messages=messages, tools=tools,
    extra_body={"sphera": {"tool_effects": {"get_order": "read"}}})
```

## What works unchanged

Handled as OpenAI handles it. Status `honoured` in `GET /v1/compat`.

### `POST /v1/chat/completions`

| Field | Value | Note |
|---|---|---|
| `model` |  | Use `sphera`, `sphera-pro`, `sphera-fast` or `sphera-cheap`; an own agent's id, or an id `/v1/components` lists, runs that one model; another `sphera/…` or `<you>/…` name is not found; any other name is answered by `sphera`. |
| `stream` |  | Chunks in OpenAI's form: the rounds as reasoning, then the answer in one content delta. |
| `tool_choice` | `auto` | Seats call the tools as they judge. |
| `tool_choice` | `none` | No tool is offered. |
| `tool_choice` | `required` | The turn's answer calls a tool, a read or a write; once the turn has called one, a call repeating `required` may end in text. A write arrives once, in the settled answer. |
| `tool_choice` | `function` | Only that tool is offered, and the turn's answer calls it, a read or a write; a write arrives once, in the settled answer. |
| `parallel_tool_calls` | `true` | Seats may call several tools in a turn. |
| `messages` |  | The conversation. |
| `messages[].role` | `system` | Client instructions. |
| `messages[].role` | `developer` | Client instructions, as `system`. |
| `messages[].role` | `user` | A turn of the conversation. |
| `messages[].role` | `assistant` | An earlier answer, its tool calls rendered into the history. |
| `messages[].role` | `tool` | A tool's result, rendered into the history. |
| `messages[].content` |  | The text of a turn: a string, or parts. |
| `messages[].content[].type` | `text` | Text parts are joined in order. |
| `messages[].tool_calls` |  | An earlier answer's tool calls, rendered into the history seats read. |
| `messages[].tool_call_id` |  | The call a tool's result answers, rendered into the history. |
| `messages[].refusal` |  | An earlier answer's refusal, read as its text. |
| `tools[].function` |  | The function's definition. |
| `tools[].function.name` |  | The function's name. |
| `tools[].function.description` |  | What the function does, as the seats read it. |
| `tools[].function.parameters` |  | The JSON Schema of the arguments. |
| `tools[].function.strict` |  | Kept with the tool on a `sphera` job. |
| `response_format` | `text` | The answer is plain text. |
| `response_format` | `json_object` | The answer is one JSON object, or a refusal. |
| `response_format` | `json_schema` | The answer is JSON valid against the schema, or a refusal; `strict` gives the same guarantee. |
| `stream_options` |  | Options of a streamed answer. |
| `stream_options.include_usage` |  | A usage chunk with empty `choices` ends the stream. |
| `n` | `1` | One choice. |
| `stop` |  | The settled text is cut at the first stop sequence. |
| `logprobs` | `false` | No log probabilities. |
| `reasoning_effort` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` | How thoroughly the council works before it answers. |
| `modalities` | `text` | Seats answer in text only. |

### `POST /v1/responses`

| Field | Value | Note |
|---|---|---|
| `model` |  | Use `sphera`, `sphera-pro`, `sphera-fast` or `sphera-cheap`; an own agent's id, or an id `/v1/components` lists, runs that one model; another `sphera/…` or `<you>/…` name is not found; any other name is answered by `sphera`. |
| `stream` |  | Chunks in OpenAI's form: the rounds as reasoning, then the answer in one content delta. |
| `tool_choice` | `auto` | Seats call the tools as they judge. |
| `tool_choice` | `none` | No tool is offered. |
| `parallel_tool_calls` | `true` | Seats may call several tools in a turn. |
| `input` |  | The conversation: a string, or items. |
| `input[].type` | `message` | A turn of the conversation. |
| `input[].type` | `function_call` | An earlier tool call, rendered into the history. |
| `input[].type` | `function_call_output` | A tool's output, answering its call. |
| `input[].content[].type` | `input_text` | Text parts are joined in order. |
| `input[].content[].type` | `output_text` | An earlier answer's text. |
| `instructions` |  | Client instructions. |
| `tools[].name` |  | The function's name. |
| `tools[].description` |  | What the function does, as the seats read it. |
| `tools[].parameters` |  | The JSON Schema of the arguments. |
| `text` |  | Options of the answer's text. |
| `text.format` | `text` | The answer is plain text. |
| `reasoning` |  | Options of the council's reasoning. |
| `reasoning.effort` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` | How thoroughly the council works before it answers. |
| `background` | `false` | Answered in the call. |

## What to know

Handled with the difference the note states. Status `differs` in `GET /v1/compat`.

- A tool left unmarked is a write: the council does not call it while it thinks, and its call arrives once, in the settled answer.
- Writes arrive once, as the settled answer's `tool_calls`; a losing seat's write reaches no client.
- A read that several seats ask with the same arguments is asked of the caller once.
- `tool_choice: "required"` or a named function holds for the turn: once the turn has called a tool, a call repeating the choice may end in text.
- `parallel_tool_calls: false` gives one call per turn.
- A call can take minutes: stream it, or set the client's timeout above `blocking_limit_secs` from `GET /v1/compat`.
- The same body sent again while its job runs joins that job instead of starting another.
- Every job is kept, and the routes that read a stored answer back (`store`) are not offered.
- A hosted single model named from `/v1/components` takes no tools.

### `POST /v1/chat/completions`

| Field | Value | Note |
|---|---|---|
| `store` |  | Every job is kept and read at `/deliberation/{id}/details`; the routes that read a stored answer back are not offered. |
| `sphera` |  | The extension object: `POST /deliberation` fields for a `sphera` job, and `tool_effects` by tool name; `nsed` is its alias. |
| `tools` |  | Tools the seats may call: a read is asked during the job, and a tool stating no effect is a write, asked once in the settled answer's tool calls. |
| `tools[].effect` |  | The tool's effect: `read`, `write` or a full effect; a tool stating none is a write. |
| `tools[].annotations` |  | MCP's annotations: `readOnlyHint: true` marks the tool a read. |
| `parallel_tool_calls` | `false` | One call per turn: the read calls one by one, the settled writes one by one. |
| `tools[].type` | `function` | A function the seats may call. |
| `tools[].function.effect` |  | The tool's effect: `read`, `write` or a full effect; it comes before `tools[].effect`. |
| `tools[].function.annotations` |  | MCP's annotations: `readOnlyHint: true` marks the tool a read. |

### `POST /v1/responses`

| Field | Value | Note |
|---|---|---|
| `store` |  | Every job is kept and read at `/deliberation/{id}/details`; the routes that read a stored answer back are not offered. |
| `sphera` |  | The extension object: `POST /deliberation` fields for a `sphera` job, and `tool_effects` by tool name; `nsed` is its alias. |
| `tools` |  | Tools the seats may call: a read is asked during the job, and a tool stating no effect is a write, asked once in the settled answer's tool calls. |
| `tools[].effect` |  | The tool's effect: `read`, `write` or a full effect; a tool stating none is a write. |
| `tools[].annotations` |  | MCP's annotations: `readOnlyHint: true` marks the tool a read. |
| `tools[].type` | `function` | A function the seats may call, in the flat form. |
| `previous_response_id` |  | Carries tool outputs to the running job, or steers it. |

## Accepted without effect

Accepted without effect and named in `sphera.unapplied` of the answer. Status `accepted_unapplied` in `GET /v1/compat`.

### `POST /v1/chat/completions`

| Field | Value | Note |
|---|---|---|
| `temperature` |  | Each seat keeps its own sampling. |
| `top_p` |  | Each seat keeps its own sampling. |
| `metadata` |  | Not kept with the job. |
| `user` |  | Not kept with the job. |
| `safety_identifier` |  | Not kept with the job. |
| `prompt_cache_key` |  | Each seat caches by its own provider's rules. |
| `service_tier` |  | State it as `sphera.service_tier` to pass it to the seats' provider. |
| `messages[].name` |  | Seats see no sender names. |
| `stream_options.include_obfuscation` |  | No obfuscation padding is sent. |
| `max_tokens` |  | The answer is not capped; `finish_reason` is never `length`. |
| `max_completion_tokens` |  | The answer is not capped; `finish_reason` is never `length`. |
| `presence_penalty` |  | Each seat keeps its own sampling. |
| `frequency_penalty` |  | Each seat keeps its own sampling. |
| `seed` |  | Several models over several rounds are not reproducible. |
| `verbosity` |  | Each seat writes at its own length. |
| `prediction` |  | Predicted outputs are not used. |

### `POST /v1/responses`

| Field | Value | Note |
|---|---|---|
| `temperature` |  | Each seat keeps its own sampling. |
| `top_p` |  | Each seat keeps its own sampling. |
| `metadata` |  | Not kept with the job. |
| `user` |  | Not kept with the job. |
| `safety_identifier` |  | Not kept with the job. |
| `prompt_cache_key` |  | Each seat caches by its own provider's rules. |
| `service_tier` |  | State it as `sphera.service_tier` to pass it to the seats' provider. |
| `tools[].strict` |  | Arguments are not held to the schema. |
| `max_output_tokens` |  | The answer is not capped; `finish_reason` is never `length`. |
| `truncation` |  | Each seat fits the conversation to its own context. |
| `include` |  | No extra output is included. |
| `reasoning.summary` |  | Rounds stream as reasoning; no summary is made. |

## Refused

Answered `400` with `invalid_request_error` and `param` naming the field. Status `refused` in `GET /v1/compat`.

### `POST /v1/chat/completions`

| Field | Value | Note |
|---|---|---|
| `tool_choice` | any other | Only `auto`, `none`, `required` and a named function are served. |
| `messages[].role` | any other | Not a chat role. |
| `messages[].content[].type` | `image_url`, `input_audio`, `file` | Seats read text only. |
| `messages[].content[].type` | any other | Not a content part. |
| `messages[].audio` |  | Seats read text only. |
| `messages[].function_call` |  | Deprecated by OpenAI; send `tool_calls`. |
| `tools[].type` | any other | Only function tools are served. |
| `functions` |  | Deprecated by OpenAI; send `tools`. |
| `function_call` |  | Deprecated by OpenAI; send `tool_choice`. |
| `response_format` | any other | Only `text`, `json_object` and `json_schema` are formats. |
| `n` | any other | A council settles one answer; only `1` is served. |
| `logprobs` | any other | No one model's token probabilities describe a council's answer. |
| `top_logprobs` |  | No one model's token probabilities describe a council's answer. |
| `logit_bias` |  | Each seat keeps its own sampling. |
| `reasoning_effort` | any other | `none`, `minimal`, `low`, `medium`, `high` and `xhigh` are served. |
| `modalities` | any other | Seats answer in text only. |
| `audio` |  | Seats answer in text only. |
| `web_search_options` |  | Web search is a seat's capability: require it in `sphera.requirements.capabilities`. |

### `POST /v1/responses`

| Field | Value | Note |
|---|---|---|
| `tool_choice` | `required` | A required tool choice is not yet served here. |
| `tool_choice` | `function` | A named tool choice is not yet served here. |
| `tool_choice` | any other | Only `auto` and `none` are served. |
| `parallel_tool_calls` | `false` | One tool call per turn is not yet served here. |
| `input[].type` | any other | Not an input item served. |
| `input[].content[].type` | `input_image`, `input_file`, `input_audio` | Seats read text only. |
| `input[].content[].type` | any other | Not a content part. |
| `tools[].type` | any other | Only function tools are served; built-in tools are not. |
| `text.format` | `json_object` | A JSON object answer is not yet served. |
| `text.format` | `json_schema` | A JSON Schema answer is not yet served. |
| `text.format` | any other | Only `text`, `json_object` and `json_schema` are formats. |
| `reasoning.effort` | any other | `none`, `minimal`, `low`, `medium`, `high` and `xhigh` are served. |
| `background` | any other | Background responses are not served; stream instead. |
| `conversation` |  | Conversation objects are not served; send the turns in `input`. |
| `prompt` |  | Stored prompts are not served. |

## Other spellings

| Sent as | Read as |
|---|---|
| `nsed` | `sphera` |
| `reasoningEffort` | `reasoning_effort` |

## The `sphera` object

The final answer of a chat call Sphera answers, and its last stream chunk; a turn ending in read calls carries `job_id` and `pending`.

| Key | Holds |
|---|---|
| `job_id` | The deliberation's id. |
| `pending` | `true` on a turn that ends in read calls the caller answers. |
| `consensus` | How far the seats agreed after the last round, from 0 to 1; `null` before a round is judged and for an answer one seat wrote alone. |
| `settled` | Whether the seats agreed enough to call the answer settled; `null` for an answer one seat wrote alone. |
| `answered_by` | `one_seat` when one seat wrote the answer alone, `council` when seats judged one another's proposals. |
| `checked` | Whether another seat judged a proposal of the job. |
| `proposed` | How many seats proposed. |
| `checked_by` | How many seats judged another seat's proposal. |
| `rounds` | The rounds the job ran. |
| `seats` | Each seat of the job as `{id}`, with `model` for the caller's own seats. |
| `claims` | Each claim of the settled answer as `{claim, verdict, reason}`, with the worst verdict its judges gave. |
| `claims_truncated` | Whether claims past `sphera_max_claims` were left out of `claims`. |
| `unapplied` | The request fields accepted without effect. |
| `details` | The path of the job's full record: rounds, proposals, evaluations and trail. |
| `tools` | What the job did with the call's tools; absent for a call without tools. |
| `tools.assumed_write` | The tools that stated no effect and were taken as writes, in order. |
| `tools.reads` | The read calls the caller was asked, one per tool and arguments. |
| `tools.writes` | The writes of the settled answer. |
| `cost` | What the job cost, as the ledger settled it. |
| `cost.usd` | `cost.units` in USD; `null` while the job is not settled. |
| `cost.units` | The units the caller was charged for the job, the jobs it delegated and its repairs; `null` while the job is not settled. |
| `cost.ceiling_usd` | The cost ceiling in USD the job's predicted cost was checked against before it started; `null` without one and for a job Sphera did not seat. |
| `cost.own` | `true` for a job held to the caller's own agents and seated on them alone, which costs nothing. |
| `same_model` | `true` when the council's seats ran one model, seated so because the call set `requirements.allow_same_model`; absent otherwise. |
| `limited_by_models` | `true` when the caller's key offered fewer different models than it has seats, so the council had one seat per model; absent otherwise. |

## Error codes

| `code` | Status | `type` | When |
|---|---|---|---|
| `model_not_found` | 404 | `invalid_request_error` | No model this caller may name holds the name sent; `param` is `model`. |
| `unknown_url` | 404 | `invalid_request_error` | The route under `/v1/` is not served; the message names the method and path sent. |
| `tool_call_expired` | 409 | `invalid_request_error` | The tool results name a call no running job of the caller waits on; no job is started. |
| `deliberation_still_running` | 504 | `api_error` | A non-streaming call outlasted `blocking_limit_secs`; `error.job_id` names the job, which the same call sent again joins. |
| `cost_ceiling_exceeded` | 403 | `permission_error` | The job's predicted cost is above its ceiling; `error.predicted_cost` and `error.cost_ceiling` state both. |
| `insufficient_permissions` | 403 | `permission_error` | The key lacks `post_deliberation`, as a key that may only read answers does; no job is started, joined or changed. |
| `low_diversity` | 409 | `invalid_request_error` | Every seat of the caller's own council would run one model; the message names it. Pick more models on the key, or send `nsed.requirements.allow_same_model: true`; no job is started. |

## Settings

| Setting | Default | Holds |
|---|---|---|
| `orchestrator.compat.tool_gather_ms` | 1500ms | How long a chat turn waits after the first pending read call before it ends with every read call gathered. |
| `orchestrator.compat.blocking_limit_secs` | 540s | How long a non-streaming call waits for its job before it answers `504` with `deliberation_still_running`. |
| `orchestrator.compat.structured_repair_attempts` | 1 | How many times a settled answer that fails the call's JSON format is written again before it is refused. |
| `orchestrator.compat.sphera_max_claims` | 50 | The most claims `sphera.claims` lists. |
| `orchestrator.compat.charge_wait_ms` | 3000ms | How long a finished answer waits for the ledger to settle its job before `sphera.cost` is given without the charge. |

## Routes

| Route | Serves |
|---|---|
| `POST /v1/chat/completions` | Chat Completions, answered by a deliberation. |
| `GET /v1/chat/completions/{job_id}/resume` | The stream of a chat call's job again, from its first event. |
| `POST /v1/responses` | Responses, answered by a deliberation. |
| `GET /v1/models` | `sphera`, `sphera-pro`, `sphera-fast` and `sphera-cheap`. |
| `GET /v1/models/{model}` | One entry of `/v1/models`. |
| `GET /v1/components` | The models a caller may name in `model` to run one directly, their own and the hosted ones they may use, as `operator/provider/model`. |
| `GET /v1/components/{id}` | One entry of `/v1/components`. |
| `GET /v1/compat` | These tables as JSON, the settings at the values the deployment runs. |

Every other route under `/v1/` answers `404` with `unknown_url`.
