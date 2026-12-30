//! What an operator's credential allows, and the buckets made for it.
//!
//! Operators of different owners may share an account of the broker, and then
//! the subjects of a credential are all that keeps them apart. Every subject in
//! [`operator_grants`] holds the operator's id, but for the notice that a job
//! was stopped.
//!
//! Whoever grants the credential calls [`make_operator_buckets`] first: an
//! operator with the right to make a stream could fill it from the stream of
//! jobs and read every task.
//!
//! The broker answers a request on whatever subject the request names, and no
//! credential limits that. So a direct read, which answers with the stored bytes
//! alone, is not granted, and a reader takes a message for what its text says:
//! a receipt of the broker can arrive under any subject.

#[cfg(feature = "agent-runtime")]
use crate::nats_utils::NatsAuth;
use crate::nats_utils::{inbox_prefix, sanitize_subject_component};
use crate::participant_id::{ParticipantId, is_operator_id};
use crate::passthrough::PASSTHROUGH_SUBJECT_SUFFIX;
use crate::status::agent_events::{AgentEventStore, SUBJECT_ROOT};
#[cfg(feature = "agent-runtime")]
use crate::workers::WorkerConfig;
use anyhow::{Result, ensure};
use async_nats::jetstream::{self, stream};
use std::time::Duration;

/// How long the broker keeps an operator's lease that is not renewed.
pub const LEASE: Duration = Duration::from_secs(20);
/// How long the broker remembers which tasks were handled.
const HANDLED_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// How long the notes of an agent on a job are kept, and how many versions.
const NOTES_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const NOTES_HISTORY: i64 = 5;

/// The bucket of `operator`'s lease.
pub fn lease_bucket(api_prefix: &str, operator: &str) -> String {
    let prefix = sanitize_subject_component(api_prefix);
    format!("{prefix}_operator_lease_{operator}")
}

/// The subject of `operator`'s lists; `*` stands for every operator.
pub fn list_subject(api_prefix: &str, operator: &str) -> String {
    format!("{api_prefix}.operator.list.{operator}")
}

/// The subject of `operator`'s beats; `*` stands for every operator.
pub fn beat_subject(api_prefix: &str, operator: &str) -> String {
    format!("{api_prefix}.operator.beat.{operator}")
}

/// The rights of one operator with all its agents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorGrants {
    pub publish: Vec<String>,
    pub subscribe: Vec<String>,
    /// How long it may answer a message that names where to, once: the direct
    /// call to an agent. In a NATS credential it is `resp`, with `max` 1 and
    /// this for `ttl`.
    pub answer_within: Duration,
}

/// What the worker of `operator` publishes and hears, and nothing of others.
/// Refused for a name without the form of an operator's id.
///
/// `subject_prefix`, `api_prefix` and `jobs_stream` are those of its
/// [`WorkerConfig`].
pub fn operator_grants(
    subject_prefix: &str,
    api_prefix: &str,
    jobs_stream: &str,
    operator: &str,
) -> Result<OperatorGrants> {
    ensure!(
        is_operator_id(operator),
        "`{operator}` is not an operator's id"
    );
    let names = ParticipantId::new(operator, "any")?;
    let consumer = names.task_consumer();
    let (sp, ap) = (subject_prefix, api_prefix);
    let mut publish = vec![
        // `>`: an agent, an action, and `failed` or `skipped` after it.
        format!("{sp}.*.result.*.{operator}.>"),
        format!("{sp}.*.toolcall.{operator}.*"),
        format!("{sp}.content.*.{operator}.*.put"),
        format!("{sp}.content.*.{operator}.*.get"),
        format!("{ap}.jobs.ack.*.{operator}.*"),
        list_subject(ap, operator),
        beat_subject(ap, operator),
        format!("{SUBJECT_ROOT}.{operator}.*"),
        // The broker holds a consumer to the filter in the subject.
        format!("$JS.API.CONSUMER.CREATE.{jobs_stream}.{consumer}.{sp}.*.task.{operator}.>"),
        format!("$JS.API.CONSUMER.INFO.{jobs_stream}.{consumer}"),
        format!("$JS.API.CONSUMER.MSG.NEXT.{jobs_stream}.{consumer}"),
        format!("$JS.ACK.{jobs_stream}.{consumer}.>"),
    ];
    for (bucket, ..) in buckets(api_prefix, operator)? {
        publish.extend([
            format!("$JS.API.STREAM.INFO.KV_{bucket}"),
            format!("$JS.API.STREAM.MSG.GET.KV_{bucket}"),
            format!("$KV.{bucket}.>"),
        ]);
    }
    let subscribe = vec![
        format!("{}.>", inbox_prefix(operator)),
        format!("{sp}.agent.{operator}.*.{PASSTHROUGH_SUBJECT_SUFFIX}"),
        // Any job's: the event names the job alone.
        format!("{sp}.*.result.event.job_stop"),
    ];
    Ok(OperatorGrants {
        publish,
        subscribe,
        answer_within: Duration::from_secs(60 * 60),
    })
}

/// The buckets of `operator`: its lease, its handled tasks and its notes, each
/// with how long an entry is kept and how many versions of it.
fn buckets(api_prefix: &str, operator: &str) -> Result<[(String, Duration, i64); 3]> {
    let names = ParticipantId::new(operator, "any")?;
    Ok([
        (lease_bucket(api_prefix, operator), LEASE, 1),
        (names.processed_bucket(), HANDLED_FOR, 1),
        (names.scratchpad_bucket(), NOTES_FOR, NOTES_HISTORY),
    ])
}

/// Makes the buckets of `operator` and the stream of all agents' events, and
/// corrects a bucket that is there. The buckets take no direct read.
pub async fn make_operator_buckets(
    js: &jetstream::Context,
    api_prefix: &str,
    operator: &str,
) -> Result<()> {
    for (bucket, max_age, history) in buckets(api_prefix, operator)? {
        js.create_or_update_stream(stream::Config {
            name: format!("KV_{bucket}"),
            subjects: vec![format!("$KV.{bucket}.>")],
            max_messages_per_subject: history,
            max_age,
            discard: stream::DiscardPolicy::New,
            deny_delete: true,
            ..Default::default()
        })
        .await?;
    }
    AgentEventStore::ensure_stream(js).await
}

/// Opens the buckets of handled tasks and of notes, and sees that the one of
/// the lease is there. A connection without a credential may do everything, so
/// it makes them itself.
#[cfg(feature = "agent-runtime")]
pub(crate) async fn open_operator_buckets(
    js: &jetstream::Context,
    config: &WorkerConfig,
    operator: &str,
) -> Result<(jetstream::kv::Store, jetstream::kv::Store)> {
    use anyhow::Context as _;
    let auth = config.nats_auth.as_ref();
    if !auth.is_some_and(NatsAuth::is_configured) {
        make_operator_buckets(js, &config.api_prefix, operator).await?;
    }
    let open = async |(bucket, ..): (String, Duration, i64)| {
        js.get_key_value(&bucket).await.with_context(|| {
            format!(
                "the bucket '{bucket}' is missing, or this credential does not open it: whoever \
                 grants operator {operator} its credential makes it with `make_operator_buckets`"
            )
        })
    };
    let [lease, handled, notes] = buckets(&config.api_prefix, operator)?;
    open(lease).await?;
    Ok((open(handled).await?, open(notes).await?))
}
