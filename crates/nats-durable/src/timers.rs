use std::time::Duration;

use async_nats::jetstream::{self, consumer, stream};
use chrono::{DateTime, SecondsFormat, Utc};
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};

use crate::audit::ReaderOptions;
use crate::error::nats;
use crate::{Error, names};

/// Wake-ups for the workflows of one store, from [`Checkpoints::timers`](crate::Checkpoints::timers),
/// held by JetStream on the stream `DURABLE_<name>_TIMERS` until they are due.
#[derive(Clone)]
pub struct Timers {
    js: jetstream::Context,
    name: String,
    stream: String,
}

/// A timer that came due.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wake {
    pub workflow: String,
    pub timer: String,
    /// When it was set to fire.
    pub at: DateTime<Utc>,
}

/// A [`Wake`] handed to a reader, to acknowledge once handled.
pub struct Due {
    pub wake: Wake,
    message: jetstream::Message,
}

impl Due {
    /// Handled; the wake-up leaves the stream.
    pub async fn ack(&self) -> Result<(), Error> {
        self.message.ack().await.map_err(nats)
    }

    /// Hand this wake-up back for redelivery, optionally after `delay`.
    pub async fn nak(&self, delay: Option<Duration>) -> Result<(), Error> {
        self.message
            .ack_with(jetstream::AckKind::Nak(delay))
            .await
            .map_err(nats)
    }

    /// Stop the broker from redelivering this wake-up without acknowledging it.
    pub async fn term(&self) -> Result<(), Error> {
        self.message
            .ack_with(jetstream::AckKind::Term)
            .await
            .map_err(nats)
    }
}

/// A durable reader of due wake-ups; several workers sharing one name share the work.
pub struct WakeReader {
    consumer: consumer::PullConsumer,
}

const WAIT: Duration = Duration::from_millis(500);

impl Timers {
    pub(crate) async fn open(js: &jetstream::Context, name: &str) -> Result<Self, Error> {
        let name = names::store(name)?.to_string();
        let stream = Self::stream_name(&name);
        js.get_or_create_stream(stream::Config {
            name: stream.clone(),
            subjects: vec![
                format!("durable.{name}.timers.>"),
                format!("durable.{name}.wake.>"),
            ],
            retention: stream::RetentionPolicy::WorkQueue,
            allow_message_schedules: true,
            max_messages_per_subject: 1,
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

    pub(crate) fn stream_name(name: &str) -> String {
        format!("DURABLE_{name}_TIMERS")
    }

    /// Wake `workflow` at `at` under `timer`. Setting the same timer again moves it.
    pub(crate) async fn set(
        &self,
        workflow: &str,
        timer: &str,
        at: DateTime<Utc>,
    ) -> Result<(), Error> {
        let (schedule, target) = self.subjects(workflow, timer)?;
        let wake = Wake {
            workflow: workflow.to_string(),
            timer: timer.to_string(),
            at,
        };
        let mut headers = async_nats::HeaderMap::new();
        let when = format!("@at {}", at.to_rfc3339_opts(SecondsFormat::Secs, true));
        headers.insert("Nats-Schedule", when.as_str());
        headers.insert("Nats-Schedule-Target", target.as_str());
        self.js
            .publish_with_headers(schedule, headers, serde_json::to_vec(&wake)?.into())
            .await
            .map_err(nats)?
            .await
            .map_err(nats)?;
        Ok(())
    }

    /// Deliver the wake-up of `timer` for `workflow` now: its time has passed, and a schedule
    /// for a past moment would never fire. The wake subject keeps one message, so a wake-up
    /// still waiting there is replaced, not doubled.
    pub(crate) async fn fire(
        &self,
        workflow: &str,
        timer: &str,
        at: DateTime<Utc>,
    ) -> Result<(), Error> {
        let (_, target) = self.subjects(workflow, timer)?;
        let wake = Wake {
            workflow: workflow.to_string(),
            timer: timer.to_string(),
            at,
        };
        self.js
            .publish(target, serde_json::to_vec(&wake)?.into())
            .await
            .map_err(nats)?
            .await
            .map_err(nats)?;
        Ok(())
    }

    /// Drop `timer` of `workflow` if it has not fired.
    pub(crate) async fn cancel(&self, workflow: &str, timer: &str) -> Result<(), Error> {
        let (schedule, _) = self.subjects(workflow, timer)?;
        self.purge(schedule).await
    }

    /// Drop every timer of `workflow` that has not fired.
    pub(crate) async fn cancel_all(&self, workflow: &str) -> Result<(), Error> {
        let token = workflow_token(workflow)?;
        self.purge(format!("durable.{}.timers.{token}.*", self.name))
            .await
    }

    /// Timers set and not yet fired.
    pub async fn pending(&self) -> Result<u64, Error> {
        let stream = self.js.get_stream(&self.stream).await.map_err(nats)?;
        let mut subjects = stream
            .info_with_subjects(format!("durable.{}.timers.>", self.name))
            .await
            .map_err(nats)?;
        let mut count = 0;
        while let Some(entry) = subjects.next().await {
            count += entry.map_err(nats)?.1 as u64;
        }
        Ok(count)
    }

    /// A durable reader named `name` of the wake-ups that came due.
    pub async fn reader(&self, name: &str) -> Result<WakeReader, Error> {
        self.open_reader(name, None).await
    }

    /// A durable reader named `name` with explicit backpressure and redelivery options; a
    /// reader of that name that already exists is updated to them. [`Self::reader`] leaves an
    /// existing reader's options as they are.
    pub async fn reader_with(
        &self,
        name: &str,
        options: &ReaderOptions,
    ) -> Result<WakeReader, Error> {
        self.open_reader(name, Some(options)).await
    }

    async fn open_reader(
        &self,
        name: &str,
        options: Option<&ReaderOptions>,
    ) -> Result<WakeReader, Error> {
        let durable = names::store(name)?.to_string();
        let stream = self.js.get_stream(&self.stream).await.map_err(nats)?;
        let mut config = consumer::pull::Config {
            durable_name: Some(durable.clone()),
            filter_subject: format!("durable.{}.wake.>", self.name),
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
        Ok(WakeReader { consumer })
    }

    fn subjects(&self, workflow: &str, timer: &str) -> Result<(String, String), Error> {
        let token = workflow_token(workflow)?;
        let timer = names::store(timer)?;
        Ok((
            format!("durable.{}.timers.{token}.{timer}", self.name),
            format!("durable.{}.wake.{token}.{timer}", self.name),
        ))
    }

    async fn purge(&self, filter: String) -> Result<(), Error> {
        let stream = self.js.get_stream(&self.stream).await.map_err(nats)?;
        stream.purge().filter(filter).await.map_err(nats)?;
        Ok(())
    }
}

impl WakeReader {
    /// Up to `max` due wake-ups not yet acknowledged; fewer, or none, after a short wait.
    pub async fn next_batch(&self, max: usize) -> Result<Vec<Due>, Error> {
        self.next_batch_with(max, WAIT, None).await
    }

    /// Up to `max` due wake-ups, waiting up to `expires`, and at most `max_bytes` of payload.
    pub async fn next_batch_with(
        &self,
        max: usize,
        expires: Duration,
        max_bytes: Option<usize>,
    ) -> Result<Vec<Due>, Error> {
        let mut fetch = self.consumer.fetch().max_messages(max).expires(expires);
        if let Some(bytes) = max_bytes {
            fetch = fetch.max_bytes(bytes);
        }
        let mut messages = fetch.messages().await.map_err(nats)?;
        let mut out = Vec::new();
        while let Some(message) = messages.next().await {
            let message = message.map_err(nats)?;
            let wake = serde_json::from_slice(&message.payload)?;
            out.push(Due { wake, message });
        }
        Ok(out)
    }
}

/// One subject token per workflow id, so that ids with dots cannot reach each other's timers.
fn workflow_token(workflow: &str) -> Result<String, Error> {
    let id = names::workflow(workflow)?;
    Ok(id.bytes().map(|b| format!("{b:02x}")).collect())
}
