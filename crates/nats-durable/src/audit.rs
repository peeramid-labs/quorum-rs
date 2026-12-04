use std::time::Duration;

use async_nats::jetstream::{self, consumer, stream};
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};

use crate::error::nats;
use crate::{Error, names};

/// One thing that happened to a workflow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub workflow: String,
    /// The checkpoint revision the event belongs to.
    pub revision: u64,
    /// What happened, e.g. `started`, `advanced`, `finished`.
    pub kind: String,
    pub at: DateTime<Utc>,
    pub data: serde_json::Value,
}

impl Event {
    /// An event stamped now.
    pub fn new(workflow: &str, revision: u64, kind: &str, data: serde_json::Value) -> Self {
        Self {
            workflow: workflow.to_string(),
            revision,
            kind: kind.to_string(),
            at: Utc::now(),
            data,
        }
    }

    fn id(&self) -> String {
        format!("{}:{}:{}", self.workflow, self.revision, self.kind)
    }
}

/// Audit events of one kind of workflow, on the stream `DURABLE_<name>_AUDIT`.
#[derive(Clone)]
pub struct Audit {
    js: jetstream::Context,
    name: String,
    stream: String,
}

/// How a durable reader's consumer is configured: backpressure and redelivery. `None` fields
/// and an empty `backoff` leave the broker defaults in place.
#[derive(Debug, Clone, Default)]
pub struct ReaderOptions {
    /// Maximum unacknowledged messages in flight before the broker pauses delivery.
    pub max_ack_pending: Option<i64>,
    /// Maximum deliveries of one message before the broker stops redelivering it (a poison-pill
    /// bound). Default: unlimited.
    pub max_deliver: Option<i64>,
    /// How long to wait for an acknowledgement before redelivering.
    pub ack_wait: Option<Duration>,
    /// Backoff between redelivery attempts of an unacknowledged message.
    pub backoff: Vec<Duration>,
}

impl ReaderOptions {
    pub(crate) fn apply(&self, config: &mut consumer::pull::Config) {
        if let Some(v) = self.max_ack_pending {
            config.max_ack_pending = v;
        }
        if let Some(v) = self.max_deliver {
            config.max_deliver = v;
        }
        if let Some(v) = self.ack_wait {
            config.ack_wait = v;
        }
        if !self.backoff.is_empty() {
            config.backoff = self.backoff.clone();
        }
    }
}

/// How long a repeated event id is recognised as a retry.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(120);

impl Audit {
    /// The audit log named `name`, creating its stream on first use. Events are kept until
    /// every reader has acknowledged them, and not at all while nobody reads.
    pub(crate) async fn open(js: &jetstream::Context, name: &str) -> Result<Self, Error> {
        let name = names::store(name)?.to_string();
        let stream = format!("DURABLE_{name}_AUDIT");
        js.get_or_create_stream(stream::Config {
            name: stream.clone(),
            subjects: vec![format!("durable.{name}.audit.>")],
            retention: stream::RetentionPolicy::Interest,
            duplicate_window: DUPLICATE_WINDOW,
            ..Default::default()
        })
        .await
        .map_err(nats)?;
        Ok(Self {
            js: js.clone(),
            name,
            stream,
        })
    }

    /// What the sink writes as `source`, so several logs can share one table.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How many events wait for at least one reader's acknowledgement.
    pub async fn waiting(&self) -> Result<u64, Error> {
        let mut stream = self.js.get_stream(&self.stream).await.map_err(nats)?;
        Ok(stream.info().await.map_err(nats)?.state.messages)
    }

    /// Publish `event` and wait for the stream to hold it.
    pub(crate) async fn record(&self, event: &Event) -> Result<(), Error> {
        let workflow = names::workflow(&event.workflow)?;
        let subject = format!("durable.{}.audit.{workflow}", self.name);
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Msg-Id", event.id().as_str());
        self.js
            .publish_with_headers(subject, headers, serde_json::to_vec(event)?.into())
            .await
            .map_err(nats)?
            .await
            .map_err(nats)?;
        Ok(())
    }

    /// A durable reader named `name`; it sees every event recorded from its creation on.
    pub async fn reader(&self, name: &str) -> Result<Reader, Error> {
        self.open_reader(name, None).await
    }

    /// A durable reader named `name` with explicit backpressure and redelivery options; a
    /// reader of that name that already exists is updated to them. [`Self::reader`] leaves an
    /// existing reader's options as they are.
    pub async fn reader_with(&self, name: &str, options: &ReaderOptions) -> Result<Reader, Error> {
        self.open_reader(name, Some(options)).await
    }

    async fn open_reader(
        &self,
        name: &str,
        options: Option<&ReaderOptions>,
    ) -> Result<Reader, Error> {
        let durable = names::store(name)?.to_string();
        let stream = self.js.get_stream(&self.stream).await.map_err(nats)?;
        let mut config = consumer::pull::Config {
            durable_name: Some(durable.clone()),
            ack_policy: consumer::AckPolicy::Explicit,
            ..Default::default()
        };
        let consumer = match options {
            Some(options) => {
                options.apply(&mut config);
                stream.create_consumer(config).await.map_err(nats)?
            }
            None => stream
                .get_or_create_consumer(&durable, config)
                .await
                .map_err(nats)?,
        };
        Ok(Reader { consumer })
    }
}

/// A durable pull reader of an audit log.
pub struct Reader {
    consumer: consumer::PullConsumer,
}

/// An event handed to a reader, to acknowledge once it is safely handled.
pub struct Delivered {
    pub event: Event,
    message: jetstream::Message,
}

impl Delivered {
    /// Done with this event; once every reader is, the stream drops it.
    pub async fn ack(&self) -> Result<(), Error> {
        self.message.ack().await.map_err(nats)
    }

    /// Hand this event back for redelivery, optionally after `delay`, without acknowledging it.
    pub async fn nak(&self, delay: Option<Duration>) -> Result<(), Error> {
        self.message
            .ack_with(jetstream::AckKind::Nak(delay))
            .await
            .map_err(nats)
    }

    /// Stop the broker from redelivering this event without acknowledging it: a poison pill the
    /// reader gave up on. See [`ReaderOptions::max_deliver`] for a delivery bound instead.
    pub async fn term(&self) -> Result<(), Error> {
        self.message
            .ack_with(jetstream::AckKind::Term)
            .await
            .map_err(nats)
    }
}

/// How long `next_batch` waits for events before answering with what it has.
const WAIT: Duration = Duration::from_millis(500);

impl Reader {
    /// Up to `max` events not yet acknowledged, in order; fewer, or none, after a short wait.
    pub async fn next_batch(&self, max: usize) -> Result<Vec<Delivered>, Error> {
        self.next_batch_with(max, WAIT, None).await
    }

    /// Up to `max` events not yet acknowledged, waiting up to `expires`, and at most `max_bytes`
    /// of payload across the batch.
    pub async fn next_batch_with(
        &self,
        max: usize,
        expires: Duration,
        max_bytes: Option<usize>,
    ) -> Result<Vec<Delivered>, Error> {
        let mut fetch = self.consumer.fetch().max_messages(max).expires(expires);
        if let Some(bytes) = max_bytes {
            fetch = fetch.max_bytes(bytes);
        }
        let mut messages = fetch.messages().await.map_err(nats)?;
        let mut out = Vec::new();
        while let Some(message) = messages.next().await {
            let message = message.map_err(nats)?;
            let event = serde_json::from_slice(&message.payload)?;
            out.push(Delivered { event, message });
        }
        Ok(out)
    }
}
