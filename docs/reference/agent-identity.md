---
title: Agent Identity Keys
order: 16
tagline: The keys an agent declares, the signatures an operator attaches to a held response, and what is carried but not yet checked.
---
# Agent identity keys

An agent is addressed by its `name` everywhere — subjects, rosters, config. These
fields add the keys that name binds to, so a reader holding both can tell whether
a signature came from the agent it claims to.

> **Written and checkable; not yet checked for you.** `read_audit_record` verifies
> a record off the trail and reports an altered one as tampered — proven against a
> real signed record, not a fixture. But nothing subscribes to the trail
> automatically, so provenance is something a consumer must go and verify, not a
> guarantee the pipeline enforces on your behalf. Operator signatures on a held
> response (below) are stored and shape-checked only; nothing verifies those.

## Where an agent's key comes from

| The agent | Its key | Signed copies of its results |
| --- | --- | --- |
| runs alone, under a name of one part | a seed its config names in `signing_key` | sent |
| belongs to an operator, under an id `{operator}.{agent}` | derived from the operator's secret | not sent |

Signed copies go to a subject every agent may listen to, so an operator's agents
send none. Both kinds of agent announce their public key in the
[heartbeat](#heartbeat).

## Keys derived from an operator's secret

An operator has one secret of 32 random bytes. `quorum_rs::operator_key::OperatorKey`
makes everything else from it, the same on every start and every host.

`KeyAlgorithms` names the signature scheme of the keys and the derivation of their
seeds, `ed25519` and `hmac-sha256` by default. Another scheme, one of the crypto
core or one you register, gives the operator another id and other keys.

| Value | How it is made |
| --- | --- |
| A seed | The derivation of four texts, with the secret as its key: `quorum-seed-v1`, the derivation's name, the scheme's name and the purpose |
| The purpose of the operator's key | `quorum-operator-key` |
| The purpose of an agent's key | `quorum-operator-agent-key:` followed by the agent's part of its id |
| The operator's id | `op-` and the first 40 hex digits of the SHA-256 of four values: `quorum-operator-id-v1`, `sha256`, the scheme's name and the bytes of the operator's public key |

Each of the four stands after its length in bytes, a big-endian number of 4 bytes.

- A derivation cannot be run backwards: an agent's key gives neither the
  operator's secret nor the key of another agent.
- The secret and the derived seeds stay in the process. They are not stored,
  sent or logged, and they are wiped from memory when the key is dropped.
- Finding a second key with the same id takes about 2^160 tries.
- An agent that runs alone must not have a name of this form, which
  `is_operator_id` tells: consumers, buckets and subjects are named after it.
- A new secret means a new operator: its id and all of its agents' keys change.

Test vectors, for a secret of 32 bytes of `0x07` and the derivation `hmac-sha256`:

| Scheme | Operator's id | Public key of the agent `gpt-4o` |
| --- | --- | --- |
| `ed25519` | `op-86400d3de17bf099ac2da33bdabf5dcac136486a` | `aa35d0bb1a76f6e06bb36d7c04dd7b04d7d0e5ca0b4b2791341b9449043db897` |
| `secp256k1` | `op-4d2340ebf64f7abcf415d74613029c083e6038c5` | `032dda30b32f9933d9fb7e53d693087f1e4827709578b39502b585c04ce98da289` |

## Agent config

```yaml
- name: "Reviewer"
  model: "some-provider.some-model"
  signing_key: "${REVIEWER_SIGNING_SEED}"   # or: file:~/.nsed/reviewer.key
  operator_pubkeys:
    - "0x03bb…"
    - "0x03cc…"
```

| Field | Default | Meaning |
| --- | --- | --- |
| `signing_key` | unset | Reference to the agent's own signing key: `${VAR}`, `file:<path>`, or a literal, each naming a hex-encoded 32-byte Ed25519 seed. Unset means the agent signs nothing. |
| `operator_pubkeys` | empty | Public keys authorised to act for this agent, i.e. an operator editing a held response. A list, because an agent may have more than one operator and because a key must be rotatable without a window where neither the old nor the new one works. |

**Put the reference in config, not the key.** `signing_key` names where the seed
lives so the seed itself is not carried by a file that gets committed, copied, or
serialized back out. A literal is accepted because the resolver allows one, but
writing a seed inline puts a private key wherever that file goes. A key file
should be readable only by the account running the agent.

The two fields are asymmetric on purpose. An agent holds its *own* private key, so
its public identity is **derived** from that key — never declared. A declared
public key would be unverifiable decoration: nothing reconciles it against the key
actually doing the signing, and the two could disagree silently. Operator keys are
the opposite case — those private keys belong to people, elsewhere, so naming
which public keys may act for the agent is the only way to state it.

A reference that resolves to nothing, or to something that is not 32 bytes, yields
no identity rather than a different one: the agent announces no key instead of one
nobody can check.

### What a configured key switches on

A configured key installs the **audit trail**: every result is published as normal,
and a signed copy of it goes to a parallel subject.

| working subject | audit copy |
| --- | --- |
| `{prefix}.{job}.result.{round}.{agent}.propose` | `{prefix}.{job}.audit.propose` |
| `{prefix}.{job}.result.{round}.{agent}.evaluate` | `{prefix}.{job}.audit.evaluate` |

An agent of an operator, whose id has two parts (`acme.gpt-4o`), sends no copies:
they travel where every agent may listen.

Control-plane traffic — heartbeats, ACKs, lifecycle events — is not copied. The
copy is published after the result and never instead of it: a trail that cannot be
written is worth less than the answer it describes, so a failure there is logged
rather than failing the task.

This is the shape the orchestrator already uses for its own trail, so one consumer
pattern reads both.

### Reading the trail

`read_audit_record(bytes, &registry)` verifies one record and reports:

| outcome | meaning |
| --- | --- |
| `Verified` | every signature in the chain covers the payload it claims to |
| `Tampered` | the record parsed but its chain did not verify — altered after signing, or a key that does not match |
| `Unsigned` | the record carried no signature at all |

A failing chain is a *verdict*, not an error: an error is reserved for bytes that
are not a record. A reader that discarded a failed verification as a parse problem
would lose the one event the trail exists to catch. A verifier that errors — an
unknown algorithm, a malformed key — reads as `Tampered` too, since not being able
to check a record is not a reason to trust it.

### Reading a whole job's trail

`verify_job_trail(&nats, prefix, job_id, &registry, idle)` subscribes to
`{prefix}.{job}.audit.>`, reads until `idle` passes with no message, and tallies
what it saw:

| field | meaning |
| --- | --- |
| `verified` | records whose chain covered their payload |
| `tampered` | the **agent ids** whose records did not verify — named, not counted, because the next question is always *whose* |
| `unsigned` | records carrying no signature |
| `unreadable` | bytes that were not a record at all |

`summary.is_sound()` requires `verified > 0` alongside empty failures. **An empty
trail is not sound**: nothing was recorded, so nothing was shown, and a reader
asking this question wants evidence — absence is not evidence. The same reasoning
makes one bad record cost only itself: a trail is still readable, and still worth
tallying, when part of it fails.

Two properties of the transport shape how a caller uses this:

- **The trail is a live stream, not a store.** Subscribe before the records are
  published or they are simply missed. The audit subtree is not captured by the
  per-job result stream, so there is no replay.
- **`idle` is the only terminator.** There is no end-of-trail marker, so the call
  returns once nothing has arrived for that long. Too short a value on a slow
  broker reports a short trail rather than an error.

**What a key does *not* switch on** is `SigningHook`, which replaces the payload
with the envelope rather than copying it. That ties signing to delivery: a receiver
parsing the subject into a `Proposal` cannot read an envelope, so the result is
lost. It stays an explicit `with_hook(signing_hook_from(...))` for a deployment
whose far side unwraps envelopes.

### What a signed payload may carry

A signature covers bytes, and a verifier does not hold the author's Rust types: it
parses the record into `AuditEnvelope<serde_json::Value>` and re-serializes the
payload to rebuild the bytes the signature claims to cover. A payload must
therefore survive that untyped round-trip byte-for-byte.

| carried as | verifies | note |
| --- | --- | --- |
| any integer inside `u64` / `i64` | yes | exact; `Value` has variants for both |
| `u128` / `i128` beyond `u64::MAX` | **no** | `Value` has no 128-bit variant, so the literal comes back as a float and an untouched record reads as `Tampered`. Carry a wide integer as a string. |
| any `f64`, including subnormals | yes | shortest round-trip form, no locale, no platform variance |
| `NaN` / `Infinity` | n/a | serialize to `null` — stable, but the value is gone |
| object key order | yes | `serde_json/preserve_order` is a load-bearing dependency feature, not a preference; dropping it makes every struct-signed record read as tampered |

The boundary is pinned by
`a_signed_payload_verifies_across_the_numeric_range_it_may_carry`, so adding a
128-bit field to a signed type fails there with the reason rather than in
production as an unexplained tampered record.

### Adding a key backend

The reference resolves to an `AuditSigner`, not to key material. The schemes above
name a *stored secret*, which is read into a software Ed25519 signer, but a token,
a TPM or a secure enclave never surrenders its private key — it signs on request.
Those are added as further arms of the same resolver and need no change at any
call site, because nothing downstream ever sees a seed.

## Heartbeat

The public half of the agent's key is published on every heartbeat as
`agent_pubkey` (`{api_prefix}.agent.heartbeat.{agent_id}`). The orchestrator holds
no copy of an agent's config, so the heartbeat is the only route by which a key
reaches the registry that would later have to check a signature against it.

The public half of a `signing_key` is derived per heartbeat rather than cached, so
an agent whose key reference stops resolving announces nothing rather than a key
it can no longer use. `agent_pubkey` is absent when the agent has neither a
`signing_key` nor a key derived by its operator.

## The list of an operator's agents

An operator sends the heartbeats of all its agents in one list when they change,
and a small beat in between (`quorum_rs::operator_list`).

| Message | Subject | Fields |
| --- | --- | --- |
| List | `{api_prefix}.operator.list.{operator}` | `operator`, `revision`, `key_scheme`, `agents` |
| Beat | `{api_prefix}.operator.beat.{operator}` | `operator`, `revision`, `down` |

- An element of `agents` is a heartbeat. Its `agent_id` is the agent's part of
  the id alone, `model_name` is its model, and `agent_pubkey` is the key its
  operator derives for it.
- `key_scheme` names the signature scheme of every `agent_pubkey` in the list,
  `ed25519` for example. A reader that has no verifier of that name takes the
  list and leaves the keys aside. The heartbeat of an agent that runs alone names
  no scheme: its key is an Ed25519 key.
- A list replaces the one before it. A list that names an agent twice is refused,
  by the sender and by the reader.
- `revision` is the time in milliseconds when the list was made, or one more than
  the revision before where that is higher. The higher revision is the newer
  list, also after the operator restarted.
- `down` names the agents that are down now, of the list with the beat's
  `revision`. The others are up.
- The broker keeps the last list of each operator in the stream
  `{api_prefix}_operator_lists`, which the first reader makes. A reader that
  starts late gets the kept lists first. Beats are not kept.
- A list must fit in one message. One that is over the server's `max_payload`
  is refused before it is sent, with both sizes in the error. An agent takes
  about 600 bytes.
- The messages are not signed. The operator's id is the last part of the subject,
  so the broker's credential can hold an operator to its own, and a message that
  names another operator than its subject is refused.

## Operator signatures on a held response

An operator editing a buffered response may attach signatures over the edit:

```http
PUT /api/agents/{name}/buffer/{id}
```

```json
{
  "content": { "…": "…" },
  "operator_comment": "tightened the second claim",
  "signatures": [
    {
      "algorithm": "ed25519",
      "public_key": "0x03bb…",
      "signature": "3q2+7w==",
      "role": "operator",
      "signer_id": "alice"
    }
  ]
}
```

They are recorded on the resulting `OperatorAnnotation` and travel with the audit
trail.

| Field | Meaning |
| --- | --- |
| `algorithm` | Names the scheme, e.g. `ed25519`, `secp256k1`, `ml-dsa-65`. A verifier dispatches on this string, so a signature without it names nothing that could check it. |
| `public_key` | The signer's key, hex-encoded. Carried alongside rather than looked up, so a reader need not guess among an agent's operators. |
| `signature` | The signature bytes, base64-encoded. |
| `role` | `author`, `evaluator`, `orchestrator`, `operator`, or `witness`. |
| `signer_id` | Who signed — an agent id, an operator principal. |

### Why a list

The audit envelope this feeds is multi-signature, and a classical and a
post-quantum signature over the same edit are separate entries rather than one
opaque blob. A reader can then see which algorithms actually covered the edit,
instead of inferring it. Signing both ways is best-effort: if the post-quantum
signer fails, a classical-only signature is still produced, and that difference is
only legible if the entries are distinct.

### What is rejected

`signatures` is optional — an unsigned edit is accepted, and whether *unsigned* is
acceptable is the release path's decision, not this type's. What is refused, with
`400`, is a signature that could never be checked:

- an entry missing its `algorithm`, `public_key`, or `signature`
- any of those present but blank — an empty string satisfies a presence check
  while carrying nothing, which is how a fail-closed check becomes fail-open

Both edit shapes are validated: a comment-only edit carrying a malformed
signature is refused exactly like a content edit carrying one.

## Fleet bearer token

The internal agent fleet authenticates to the orchestrator with a bearer
token derived from the NATS account seed, so the seed is the only secret both
sides hold. `quorum_rs::crypto::system_agent_token(account_seed)`.

| Property | Value |
|---|---|
| Algorithm | HMAC-SHA256 |
| Key | the account seed, surrounding whitespace trimmed |
| Message | the label `nsed-system-agent-v1` |
| Output | 64 lowercase hex characters |
| Test vector | seed `SAABC1234567890` → `34778fde3a360d9f9ead0ac361ded638d47a31551119939c9c16cdbc8908381f` |

The orchestrator computes it to recognise the fleet; the fleet computes it to
present. The derivation is one-way: a leaked token does not reveal the seed.
Rotating the token means rotating the seed, or changing the label on both
sides in the same release.

