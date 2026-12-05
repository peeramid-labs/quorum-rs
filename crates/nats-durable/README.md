# nats-durable

Workflow checkpoints and audit events on NATS JetStream, with an optional one-way copy of the
events into Postgres (feature `postgres`).

```mermaid
flowchart LR
    W[worker] -->|"start / advance / finish: state + changes"| C[(KV DURABLE_name)]
    W -->|publish changes| A[[stream DURABLE_name_AUDIT]]
    C -.->|resume republishes| A
    C -.->|step timers, after the write| T[[stream DURABLE_name_TIMERS]]
    T -->|due wake-up| W
    A -->|durable reader| S[PgSink]
    S -->|insert, commit, ack| P[(Postgres durable_events)]
```

## Why nats-durable

- **Checkpoints, not replay**: no determinism rules; schema versioned via `State::migrate`.
- **O(1) state**: one KV entry per active workflow.
- **No extra server**: library over JetStream.
- **Compare-and-set + in-entry outbox**: events and timers commit with state.
- **Inputs applied once**: a step records the inputs it applied with its state, so a redelivery
  changes nothing, however late.
- **Durable timers**: JetStream schedules; no worker held.
- **History as stream**: sinks never block execution.

Not included: replay, work routing, payloads over the NATS limit (1 MB default), exactly-once
external effects (use `idempotency_key`).

## Checkpoints

`Checkpoints<T>` stores the latest state of each workflow of `T` in the KV bucket
`DURABLE_<T::NAME>` (`history: 1`), wrapped with `T::VERSION`. Its audit stream and timers
carry the same name, so they cannot drift apart. `open_in(js, namespace)` uses
`<namespace>_<T::NAME>` instead, for tests or tenants on one JetStream. Two state types must
not share a `NAME`.

It hands out `Workflow<T>` handles, which own the id, the state, the revision last written and
the armed timers.

| Call | Gives | Writes | Fails with |
|---|---|---|---|
| `store.start(id, state)` | `Workflow<T>` | creates the key | `Error::Exists` if the key is there |
| `store.resume(id)` | `Option<Workflow<T>>` | re-applies the current entry's events and timer changes; completes a pending finish | |
| `store.wake(&wake)` | `Option<Workflow<T>>` | as `resume`; `None` unless that timer is armed for that time | |
| `store.load(id)` | `Option<Checkpoint<T>>` | nothing | |
| `store.load_revision(id, rev)` | `Option<Checkpoint<T>>` | nothing; the state as written at `rev` | |
| `store.history(id)` | `Vec<Checkpoint<T>>` | nothing; every kept checkpoint, oldest first | |
| `workflow.advance()` | | updates the key if the handle's revision is current | `Error::Conflict { revision }`, `Error::Finished` |
| `workflow.finish()` | | writes a final entry if the revision is current, publishes, cancels the workflow's timers, then purges the key's messages up to it | `Error::Conflict { revision }`, `Error::Finished` |

`open` and `open_in` keep one checkpoint per workflow, or whatever an existing bucket was created
with. `open_with_history` / `open_in_with_history` keep 1 to 64 per workflow (`Error::HistoryRange`
otherwise), so `load_revision` and `history` can read past states for audit or time-travel;
`stored()` then counts revisions, not workflows. An existing bucket created with another history
gives `Error::HistoryMismatch` rather than silently dropping or promising checkpoints.
`store.keeps()` is the history the broker holds.

A step (`start`, `advance`, `finish`) takes its effects before it is awaited:

| Builder call | Effect, once the entry is stored |
|---|---|
| `.emit(kind, &data)` | event carrying any `Serialize` value that does not borrow the handle |
| `.emit_state(kind)` | event carrying the state as written |
| `.wake_at(timer, at)` | schedules `timer` (not on `finish`); setting it again moves it; an `at` already past is delivered at once |
| `.cancel_wake(timer)` | drops `timer` (not on `finish`) |
| `.applies(input)` | records `input` as applied (not on `finish`); see [Inputs](#inputs) |

- `kind` is anything `AsRef<str>`: `Lifecycle::{Started, Advanced, Finished}` for plain state
  tracking, a string or your own enum for domain events.
- The effects of a step are stored in the same entry as the state and carried out after the
  compare-and-set succeeds. A step that fails with `Error::Conflict` or `Error::Finished` has
  no effects. If the
  writer stops between the write and the effects, `resume` (or `wake`, or `start` of the same
  id) carries them out.
- `workflow.idempotency_key(step)` is `<store>:<id>:<revision>:<step>`. Pass it to the
  service performing a side effect: a retry after a crash resumes at the same revision and
  sends the same key; after the step is stored, the next key differs.
- `finish` takes the handle by value. After `Error::Conflict { revision }`, drop the handle:
  another writer moved the workflow on to `revision`; take it again to see its state. After
  `Error::Finished`, another writer finished it and there is nothing to take.
- An entry with an older `v` is passed to `State::migrate` on load.

## Inputs

A message that drives a workflow (a request, an event from another service) arrives at least
once, and may reach two handlers at once. Name each input by what identifies it to its sender,
check it on the handle, and record it in the step that applies it:

```rust,ignore
loop {
    let Some(mut job) = jobs.resume(&id).await? else { break };
    if job.applied("round:3") {
        break;
    }
    job.state.settled.insert(3);
    match job.advance().applies("round:3").await {
        Err(Error::Conflict { .. }) => continue,
        Err(Error::Finished) => break,
        stored => {
            stored?;
            break;
        }
    }
}
```

- The record is part of the entry the compare-and-set writes: of two handlers of one input, one
  stores it and the other gets `Error::Conflict`, resumes, and finds it applied. A handler that
  loses to a `finish` gets `Error::Finished` instead, and has nothing left to apply.
- Inputs are kept for the workflow's life, with no time window: a redelivery days later is
  still recognised. A finished workflow keeps nothing, so a handler should not start a workflow
  for an input that may come after its finish.
- A side effect the handler takes before its step can still run twice (two handlers, or a crash
  before the step); pass the service a key that names the input, such as `<id>:round:3`.

## Audit

`Audit` is the stream `DURABLE_<name>_AUDIT`, subjects `durable.<name>.audit.>`, interest
retention: an event is kept until every reader has acknowledged it, and not kept while there
are no readers. Open readers before the first event they need.

Each event carries `Nats-Msg-Id = workflow:revision:kind`. JetStream drops a repeat inside the
stream's 2-minute duplicate window and accepts it after. Readers receive an event at least
once and should key on workflow, revision and kind.

`audit.reader_with(name, &ReaderOptions)` tunes the consumer: `max_ack_pending` (backpressure),
`max_deliver` (a poison-pill bound), `ack_wait`, and `backoff`. A `Delivered` event can be
`ack`ed, `nak(delay)`ed for redelivery, or `term`ed to drop it for good. `reader_with` on a name
that already exists updates that consumer to the options given; `reader(name)` leaves an existing
consumer's options as they are.

## Timers

`store.timers()` opens the stream `DURABLE_<name>_TIMERS` (NATS 2.12 or later) with message
schedules allowed, work-queue retention and one message per subject. A step's `wake_at`
publishes a one-shot `Nats-Schedule: @at <at>` on `durable.<name>.timers.<workflow hex>.<timer>`;
the workflow id is hex encoded, so ids with dots never share a subject. When `at` comes,
JetStream publishes `Wake { workflow, timer, at }` to `durable.<name>.wake.<workflow hex>.<timer>`
and drops the schedule. `at` is rounded up to the second, the schedule resolution, so a wake-up
never comes early. An `at` already past when the step is applied (a writer that stopped before
scheduling, resumed later) is published to the wake subject at once instead; that subject keeps
one message, so a wake-up still waiting there is replaced, not doubled. `store.wake` does not
re-fire the timer it is taking.

`timers.reader(name)` reads due wake-ups; workers sharing a name share them, and a wake-up
leaves the stream when acknowledged. Take one with `store.wake(&due.wake)`: the handle comes
back with the timer disarmed, so the step that handles it records it as handled. A wake-up
delivered again after that step, or one for a moved or cancelled timer or a finished
workflow, gets `None`. A wake-up handled without a step is handled again on redelivery.

```rust,ignore
let wakes = rooms.timers().await?.reader("workers").await?;
for due in wakes.next_batch(10).await? {
    if let Some(mut room) = rooms.wake(&due.wake).await? {
        room.state.round += 1;
        room.advance().emit("deadline", &due.wake).await?;
    }
    due.ack().await?;
}
```

## PgSink

`PgSink` reads the audit stream as a durable reader and inserts each batch into
`durable_events` in one transaction, primary key `(source, workflow, revision, kind)`,
`ON CONFLICT DO NOTHING`. It acknowledges the batch after the commit. Nothing reads the table
back. The table is created and migrated through a versioned `durable_schema_version` row, in one
transaction under an advisory lock, so sinks opening at once migrate one after the other; a
transient write is retried with backoff, and a revision that does not fit `bigint` fails with
`Error::PostgresRevision`.

## Limits

- No replay: state is what the caller checkpoints.
- Steps are at-least-once. A step that has a side effect before its checkpoint repeats it after
  a restart; send the service `idempotency_key`, or a key naming the input it applies.
- Applied inputs live in the entry: one that applies many thousands of inputs grows towards the
  NATS payload limit.
- The KV bucket is not a change log: it keeps one message per key, so tailing it skips
  revisions.

## Use

```rust,ignore
use nats_durable::{Checkpoints, Lifecycle, PgSink, State};

#[derive(serde::Serialize, serde::Deserialize)]
struct Room { round: u32 }
impl State for Room {
    const NAME: &'static str = "rooms";
    const VERSION: u32 = 1;
}

let rooms: Checkpoints<Room> = Checkpoints::open(&js).await?;
let sink = PgSink::open(rooms.audit(), pool, "pg").await?;

let mut room = rooms.start("room-1", Room { round: 0 }).await?;
room.state.round = 1;
room.advance()
    .emit_state(Lifecycle::Advanced)
    .wake_at("deadline", Utc::now() + chrono::Duration::days(30))
    .await?;
room.finish().emit(Lifecycle::Finished, &()).await?;
```

Names: a store name is up to 128 letters, digits, `_` and `-`. A workflow id may also hold `=` and inner
dots.

## Tests

Unit tests live in `src/tests/`, integration tests in `tests/`. The integration tests need a
JetStream at `NATS_URL` (default `nats://localhost:4222`); without one they skip, and
`REQUIRE_NATS=1` turns a skip into a failure. The sink test also needs
`QUORUM_TEST_DATABASE_URL`, a Postgres the test may create and drop schemas in:

```sh
REQUIRE_NATS=1 QUORUM_TEST_DATABASE_URL=postgres://… cargo test -p nats-durable --all-features
```
