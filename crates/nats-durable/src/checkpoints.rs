use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Arc;

use async_nats::jetstream::{self, kv, stream};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::nats;
use crate::workflow::{Start, Workflow};
use crate::{Audit, Error, Event, Timers, Wake, names};

/// A workflow's state as it is checkpointed.
pub trait State: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// The store this state lives in: its bucket, audit stream and timers are named after it.
    /// Letters, digits, `_` and `-`. Two state types must not share one.
    const NAME: &'static str;

    /// The version written with every checkpoint. Bump it when the shape changes, and teach
    /// [`State::migrate`] the older one.
    const VERSION: u32;

    /// A state stored under an older `from` version, as this one. The default reads none.
    fn migrate(from: u32, raw: serde_json::Value) -> Result<Self, Error> {
        let _ = raw;
        Err(Error::Version(from))
    }
}

/// A state read with [`Checkpoints::load`], and the revision it was read at.
#[derive(Debug, Clone)]
pub struct Checkpoint<T> {
    pub state: T,
    pub revision: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Pending {
    pub(crate) kind: String,
    pub(crate) at: DateTime<Utc>,
    pub(crate) data: serde_json::Value,
}

/// What a step does once its entry is stored: publish events, change timers, and for a
/// finish, close the workflow.
#[derive(Default)]
pub(crate) struct Effects {
    pub(crate) events: Vec<Pending>,
    pub(crate) timers: Vec<TimerOp>,
    pub(crate) done: bool,
}

/// A timer change written with a step, applied once the step is stored.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TimerOp {
    Set { timer: String, at: DateTime<Utc> },
    Cancel { timer: String },
}

#[derive(Serialize, Deserialize)]
struct Envelope<S, E, W, A> {
    v: u32,
    state: S,
    #[serde(default)]
    events: E,
    #[serde(default)]
    timers: W,
    /// The timers set and not yet handled, by when they are due.
    #[serde(default)]
    armed: A,
    /// Written by `finish`: the workflow is over, and only its last events remain to publish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    done: bool,
}

pub(crate) type Armed = BTreeMap<String, DateTime<Utc>>;

type Stored = Envelope<serde_json::Value, Vec<Pending>, Vec<TimerOp>, Armed>;

struct Inner {
    js: jetstream::Context,
    name: String,
    kv: kv::Store,
    stream: stream::Stream,
    audit: Audit,
    timers: tokio::sync::OnceCell<Timers>,
    bucket: String,
}

/// Workflow checkpoints of the state `T`, in the KV bucket `DURABLE_<T::NAME>`, with their
/// events on the audit stream and timers of the same name. It hands out [`Workflow`] handles;
/// a clone shares the same bucket.
pub struct Checkpoints<T> {
    inner: Arc<Inner>,
    _state: PhantomData<fn() -> T>,
}

impl<T> Clone for Checkpoints<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            _state: PhantomData,
        }
    }
}

impl<T: State> Checkpoints<T> {
    /// The store of `T`, creating its bucket and audit stream on first use. The bucket keeps
    /// one value per key.
    pub async fn open(js: &jetstream::Context) -> Result<Self, Error> {
        Self::named(js, T::NAME.to_string()).await
    }

    /// The store of `T` within `namespace`, named `<namespace>_<T::NAME>`, for tests or tenants
    /// sharing one JetStream.
    pub async fn open_in(js: &jetstream::Context, namespace: &str) -> Result<Self, Error> {
        Self::named(js, format!("{namespace}_{}", T::NAME)).await
    }

    async fn named(js: &jetstream::Context, name: String) -> Result<Self, Error> {
        let bucket = format!("DURABLE_{}", names::store(&name)?);
        let kv = match js.get_key_value(&bucket).await {
            Ok(kv) => kv,
            Err(_) => js
                .create_key_value(kv::Config {
                    bucket: bucket.clone(),
                    history: 1,
                    ..Default::default()
                })
                .await
                .map_err(nats)?,
        };
        let stream = js.get_stream(format!("KV_{bucket}")).await.map_err(nats)?;
        Ok(Self {
            inner: Arc::new(Inner {
                audit: Audit::open(js, &name).await?,
                js: js.clone(),
                name,
                kv,
                stream,
                timers: tokio::sync::OnceCell::new(),
                bucket,
            }),
            _state: PhantomData,
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.inner.name
    }

    /// Open readers and sinks on this before the first step whose events they must see.
    pub fn audit(&self) -> &Audit {
        &self.inner.audit
    }

    /// The timers of this store, creating their stream on first use. Needs NATS 2.12 or later.
    pub async fn timers(&self) -> Result<&Timers, Error> {
        self.inner
            .timers
            .get_or_try_init(|| Timers::open(&self.inner.js, &self.inner.name))
            .await
    }

    async fn existing_timers(&self) -> Result<Option<&Timers>, Error> {
        if self.inner.timers.initialized()
            || self
                .inner
                .js
                .get_stream(Timers::stream_name(&self.inner.name))
                .await
                .is_ok()
        {
            return Ok(Some(self.timers().await?));
        }
        Ok(None)
    }

    /// How many workflows hold a checkpoint: one stored value each, however many steps ran.
    pub async fn stored(&self) -> Result<u64, Error> {
        let mut stream = self.inner.stream.clone();
        Ok(stream.info().await.map_err(nats)?.state.messages)
    }

    /// Begin workflow `id` at `state`. Awaiting it gives the [`Workflow`], or
    /// [`Error::Exists`] when `id` is running. A `finish` of `id` that stopped before
    /// removing it is completed first.
    pub fn start(&self, id: &str, state: T) -> Start<T> {
        Start::new(self.clone(), id, state)
    }

    /// The current state of `id`, or `None` when it is not running. Reads only.
    pub async fn load(&self, id: &str) -> Result<Option<Checkpoint<T>>, Error> {
        match self.read(names::workflow(id)?).await? {
            Some((revision, raw)) if !raw.done => Ok(Some(checkpoint(revision, raw)?)),
            _ => Ok(None),
        }
    }

    /// Take over `id` as a [`Workflow`], after publishing the events stored with its current
    /// checkpoint, which the last writer may have stopped before publishing. A `finish` that
    /// stopped before removing `id` is completed, and `None` returned.
    pub async fn resume(&self, id: &str) -> Result<Option<Workflow<T>>, Error> {
        self.take_over(id, None).await
    }

    async fn take_over(
        &self,
        id: &str,
        taking: Option<&Wake>,
    ) -> Result<Option<Workflow<T>>, Error> {
        let key = names::workflow(id)?;
        let Some((revision, mut raw)) = self.read(key).await? else {
            return Ok(None);
        };
        let effects = Effects {
            events: std::mem::take(&mut raw.events),
            timers: std::mem::take(&mut raw.timers),
            done: raw.done,
        };
        self.reapply(key, revision, &effects, taking).await?;
        if effects.done {
            return Ok(None);
        }
        let armed = std::mem::take(&mut raw.armed);
        let Checkpoint { state, revision } = checkpoint(revision, raw)?;
        Ok(Some(Workflow::new(
            self.clone(),
            key,
            state,
            revision,
            armed,
        )))
    }

    /// The workflow a due `wake` is for, to handle it and then write a step; the timer is
    /// disarmed in the handle, so that step records it as handled. `None` when the wake-up is
    /// no longer armed: handled by a step already (a redelivery), moved, cancelled, or the
    /// workflow finished.
    pub async fn wake(&self, wake: &Wake) -> Result<Option<Workflow<T>>, Error> {
        let Some(mut workflow) = self.take_over(&wake.workflow, Some(wake)).await? else {
            return Ok(None);
        };
        if workflow.armed.get(&wake.timer) != Some(&wake.at) {
            return Ok(None);
        }
        workflow.armed.remove(&wake.timer);
        Ok(Some(workflow))
    }

    async fn read(&self, key: &str) -> Result<Option<(u64, Stored)>, Error> {
        let Some(entry) = self.inner.kv.entry(key).await.map_err(nats)? else {
            return Ok(None);
        };
        if entry.operation != kv::Operation::Put {
            return Ok(None);
        }
        Ok(Some((
            entry.revision,
            serde_json::from_slice(&entry.value)?,
        )))
    }

    pub(crate) async fn create(&self, key: &str, body: bytes::Bytes) -> Result<u64, Error> {
        match self.inner.kv.create(key, body).await {
            Ok(revision) => Ok(revision),
            Err(e) if e.kind() == kv::CreateErrorKind::AlreadyExists => Err(Error::Exists),
            Err(e) => Err(nats(e)),
        }
    }

    pub(crate) async fn swap(
        &self,
        key: &str,
        body: bytes::Bytes,
        revision: u64,
    ) -> Result<u64, Error> {
        match self.inner.kv.update(key, body, revision).await {
            Ok(next) => Ok(next),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => Err(Error::Conflict),
            Err(e) => Err(nats(e)),
        }
    }

    /// Carry out the effects of the step stored at `revision`.
    pub(crate) async fn apply(
        &self,
        key: &str,
        revision: u64,
        effects: &Effects,
    ) -> Result<(), Error> {
        self.reapply(key, revision, effects, None).await
    }

    /// As `apply`, except that the timer of `taking`, the wake-up being handled, is not fired
    /// again: it is the one that just fired.
    async fn reapply(
        &self,
        key: &str,
        revision: u64,
        effects: &Effects,
        taking: Option<&Wake>,
    ) -> Result<(), Error> {
        self.publish(key, revision, &effects.events).await?;
        self.schedule(key, &effects.timers, taking).await?;
        if effects.done {
            self.close(key, revision).await?;
        }
        Ok(())
    }

    /// Schedule each set timer, or deliver it now when its time has passed: a fired timer is
    /// recognised by the step that handled it, which no longer carries the set, so a past time
    /// here is one whose schedule was never written (the writer stopped first) or set late.
    async fn schedule(
        &self,
        key: &str,
        ops: &[TimerOp],
        taking: Option<&Wake>,
    ) -> Result<(), Error> {
        if ops.is_empty() {
            return Ok(());
        }
        let timers = self.timers().await?;
        for op in ops {
            match op {
                TimerOp::Set { timer, at }
                    if taking.is_some_and(|w| w.timer == *timer && w.at == *at) => {}
                TimerOp::Set { timer, at } if *at > Utc::now() => {
                    timers.set(key, timer, *at).await?
                }
                TimerOp::Set { timer, at } => timers.fire(key, timer, *at).await?,
                TimerOp::Cancel { timer } => timers.cancel(key, timer).await?,
            }
        }
        Ok(())
    }

    /// Cancel a finished workflow's timers and remove its messages up to `last`.
    async fn close(&self, key: &str, last: u64) -> Result<(), Error> {
        if let Some(timers) = self.existing_timers().await? {
            timers.cancel_all(key).await?;
        }
        self.remove(key, last).await
    }

    async fn publish(&self, key: &str, revision: u64, events: &[Pending]) -> Result<(), Error> {
        for p in events {
            self.inner
                .audit
                .record(&Event {
                    workflow: key.to_string(),
                    revision,
                    kind: p.kind.clone(),
                    at: p.at,
                    data: p.data.clone(),
                })
                .await?;
        }
        Ok(())
    }

    /// Drop `key`'s messages up to `last`, so an id started again after `last` is kept.
    async fn remove(&self, key: &str, last: u64) -> Result<(), Error> {
        self.inner
            .stream
            .purge()
            .filter(format!("$KV.{}.{key}", self.inner.bucket))
            .sequence(last + 1)
            .await
            .map_err(nats)?;
        Ok(())
    }
}

fn checkpoint<T: State>(revision: u64, raw: Stored) -> Result<Checkpoint<T>, Error> {
    let state = if raw.v == T::VERSION {
        serde_json::from_value(raw.state)?
    } else {
        T::migrate(raw.v, raw.state)?
    };
    Ok(Checkpoint { state, revision })
}

pub(crate) fn encode<T: State>(
    state: Option<&T>,
    effects: &Effects,
    armed: &Armed,
) -> Result<bytes::Bytes, Error> {
    let body = serde_json::to_vec(&Envelope {
        v: T::VERSION,
        state,
        events: &effects.events,
        timers: &effects.timers,
        armed,
        done: effects.done,
    })?;
    Ok(body.into())
}
