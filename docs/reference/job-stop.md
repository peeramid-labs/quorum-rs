---
title: Job stop
order: 11
tagline: How a seat drops the tasks of a stopped job and reports what its calls used.
---
# Job stop

The orchestrator stops a job by publishing one event. Each seat drops its
running task of that job, ends its model calls, and confirms with its
`.failed` marker.

## Signal

Subject: `{prefix}.{job}.result.event.job_stop`

| field | type | meaning |
|---|---|---|
| `job_id` | string | The stopped job. |
| `round` | integer | The round the stop arrived in. |
| `requested_at` | RFC 3339 string | When the orchestrator saw the stop. |

The worker subscribes on `{prefix}.*.result.event.job_stop`. A message stops a
job when `job_id` and the subject name the same one, and the worker ignores any
other: the broker sends its receipts to whatever subject a request names. In
the subject, every character of the id but letters, digits, `-` and `_` is `_`.

## Seat behaviour

- A running `propose` or `evaluate` task of the job is dropped at once,
  together with every model call under it. A CLI child process is killed on
  drop; an HTTP request is closed on drop.
- The task is acked after its marker is published, so it is not redelivered.
- A task of the job delivered within `WorkerConfig::stopped_job_retention_secs`
  (default `DEFAULT_STOPPED_JOB_RETENTION_SECS`, one hour) after the stop is
  acked with a marker carrying zero usage, without calling the model.
- Tasks of other jobs are unaffected.

## Confirmation

Subject: `{prefix}.{job}.result.{round}.{agent}.{propose|evaluate}.failed`

| field | type | meaning |
|---|---|---|
| `reason` | string | `stopped` |
| `usage` | `TokenUsage` | What the task's answered model calls used. |
| `calls_in_flight` | integer | Model calls issued that had not answered when the task was dropped. |

`agent_id`, `round`, `action`, `error` and `status` are as on every
`.failed` marker. A call cut mid-request reports no usage: it is counted in
`calls_in_flight` only.

## Usage on other failures

A task that fails for any other reason carries the same `usage` field on its
`.failed` marker when its calls used anything, next to the `reason` its
failure classifies as.

## What is counted

Every call made through an `AiModel` client inside `ProposerEvaluatorAgent`
is counted from the moment it is issued. An agent that calls a model by other
means adds each answered call with `quorum_rs::agents::record_usage`.
