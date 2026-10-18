# Files pipeline

`quorum_rs::pipeline`: how an upload travels from its producer to the store
that keeps it, through NATS. Available without default features.

```mermaid
sequenceDiagram
    participant A as Producer (agent or node)
    participant I as files_inbox (object store)
    participant Q as FILES_PIPELINE (work queue)
    participant N as Node
    A->>I: put bytes as upload_id
    A->>Q: Staged on files.received.<owner>
    Q->>N: admit: owner from subject, plan steps
    N->>Q: files.step.<step> ... files.step.commit
    I->>N: open(): bytes re-hashed against the digest
    N->>I: discard()
```

| Item | Meaning |
|---|---|
| `INBOX` | `files_inbox`, the shared object store; objects expire after `INBOX_MAX_AGE` (24 h) |
| `STREAM` | `FILES_PIPELINE`, work queue over `files.received.*` and `files.step.*` |
| `received_subject(owner)` | `files.received.<owner>`; producers' NATS credentials grant only their own operator |
| `step_subject(step)` | `files.step.<step>`; `COMMIT` (`commit`) is always the last step |
| `ensure(js, inbox_max_bytes)` | creates the inbox and stream if missing |
| `stage(js, owner, reader, meta)` | puts the bytes, announces a `Staged`; returns the upload id |
| `Staged` | `upload_id`, `owner` (filled by the node), `meta`, `encryption`, `plan`, `derived`, `notes` |
| `Staged::advance(js)` | drops the step just done, publishes to the next |
| `open(js, staged)` | the staged bytes behind `Verified`, which fails with `InvalidData` at the end unless length and SHA-256 match |
| `discard(js, staged)` | deletes the source and derived objects; idempotent |
| `derived_name(upload_id, name)` | inbox name of a derived object |

Messages carry ids and metadata, never bytes. Staged objects are plaintext
(`Encryption::None`) until steps run in attested enclaves with released keys;
the inbox is readable by every producer until per-operator NATS tenancy.

