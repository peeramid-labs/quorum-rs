use std::future::{Future, IntoFuture};
use std::pin::Pin;

use chrono::{DateTime, SubsecRound, Utc};
use serde::Serialize;

use crate::checkpoints::{Applied, Armed, Effects, Pending, TimerOp, encode};
use crate::{Checkpoints, Error, State, names};

type Boxed<'a, O> = Pin<Box<dyn Future<Output = Result<O, Error>> + Send + 'a>>;

/// A running workflow, from [`Checkpoints::start`] or [`Checkpoints::resume`]: its id, its
/// state, and the revision it was last written at. Change `state`, then write it with
/// [`advance`](Self::advance); [`finish`](Self::finish) consumes the handle.
pub struct Workflow<T> {
    store: Checkpoints<T>,
    id: String,
    pub state: T,
    revision: u64,
    pub(crate) armed: Armed,
    applied: Applied,
}

impl<T: State> Workflow<T> {
    pub(crate) fn new(
        store: Checkpoints<T>,
        id: &str,
        state: T,
        revision: u64,
        armed: Armed,
        applied: Applied,
    ) -> Self {
        Self {
            store,
            id: id.to_string(),
            state,
            revision,
            armed,
            applied,
        }
    }

    /// When each timer set by a step is due, until a step handles or cancels it.
    pub fn timers(&self) -> &Armed {
        &self.armed
    }

    /// The id this handle writes, as stored.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether a step stored `input` with [`Step::applies`] or [`Start::applies`]: the input
    /// was applied, and a delivery of it again, however late, should change nothing. Inputs
    /// are kept for the workflow's life.
    pub fn applied(&self, input: &str) -> bool {
        self.applied.contains(input)
    }

    /// The revision `state` was last written at.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// A key for a side effect named `step` taken from this revision, to pass to the service
    /// that performs it: `<store>:<id>:<revision>:<step>`. A retry after a crash resumes at the
    /// same revision and sends the same key; once the step is stored, the next one differs.
    pub fn idempotency_key(&self, step: &str) -> String {
        format!("{}:{}:{}:{step}", self.store.name(), self.id, self.revision)
    }

    /// Write the current `state`, with the events added to the step, if this handle's
    /// revision is still the current one. Otherwise [`Error::Conflict`]: another writer
    /// took the workflow over, and this handle should be dropped; or [`Error::Finished`]:
    /// another writer finished it.
    pub fn advance(&mut self) -> Step<'_, T> {
        Step {
            workflow: self,
            events: Events::default(),
        }
    }

    /// End the workflow; the handle cannot be used after.
    pub fn finish(self) -> Finish<T> {
        Finish {
            workflow: self,
            events: Events::default(),
        }
    }
}

enum Payload {
    Value(serde_json::Value),
    State,
}

#[derive(Default)]
struct Events {
    queued: Vec<(String, Payload)>,
    ops: Vec<TimerOp>,
    inputs: Vec<String>,
    error: Option<Error>,
}

impl Events {
    fn add(&mut self, kind: &str, data: &impl Serialize) {
        match serde_json::to_value(data) {
            Ok(value) => self.queued.push((kind.to_string(), Payload::Value(value))),
            Err(e) => {
                self.error.get_or_insert(e.into());
            }
        }
    }

    fn add_state(&mut self, kind: &str) {
        self.queued.push((kind.to_string(), Payload::State));
    }

    fn timer(&mut self, timer: &str, op: TimerOp) {
        match names::store(timer) {
            Ok(_) => self.ops.push(op),
            Err(e) => {
                self.error.get_or_insert(e);
            }
        }
    }

    /// The effects of the step, the armed timers after it, and the inputs applied after it.
    fn resolve<T: State>(
        self,
        state: Option<&T>,
        armed: &Armed,
        applied: &Applied,
    ) -> Result<(Effects, Armed, Applied), Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let mut applied = applied.clone();
        applied.extend(self.inputs);
        let mut after = armed.clone();
        for op in &self.ops {
            match op {
                TimerOp::Set { timer, at } => after.insert(timer.clone(), *at),
                TimerOp::Cancel { timer } => after.remove(timer),
            };
        }
        let written_at = Utc::now();
        let mut events = Vec::with_capacity(self.queued.len());
        for (kind, carried) in self.queued {
            let json = match carried {
                Payload::Value(value) => value,
                Payload::State => serde_json::to_value(state)?,
            };
            events.push(Pending {
                kind,
                at: written_at,
                data: json,
            });
        }
        let effects = Effects {
            events,
            timers: self.ops,
            done: false,
        };
        Ok((effects, after, applied))
    }
}

macro_rules! emitters {
    ($ty:ident $(<$lt:lifetime>)?) => {
        impl<$($lt,)? T: State> $ty<$($lt,)? T> {
            /// Add an event of `kind` (a [`Lifecycle`](crate::Lifecycle), a string, or your
            /// own kind type) carrying `data`. `data` cannot borrow the workflow;
            /// use [`emit_state`](Self::emit_state) to carry its state.
            pub fn emit(mut self, kind: impl AsRef<str>, data: &impl Serialize) -> Self {
                self.events.add(kind.as_ref(), data);
                self
            }

            /// Add an event of `kind` carrying the state as it is written.
            pub fn emit_state(mut self, kind: impl AsRef<str>) -> Self {
                self.events.add_state(kind.as_ref());
                self
            }
        }
    };
}

/// A [`Checkpoints::start`] to add events to and await.
pub struct Start<T> {
    store: Checkpoints<T>,
    id: String,
    state: T,
    events: Events,
}

impl<T: State> Start<T> {
    pub(crate) fn new(store: Checkpoints<T>, id: &str, state: T) -> Self {
        Self {
            store,
            id: id.to_string(),
            state,
            events: Events::default(),
        }
    }
}

/// A [`Workflow::advance`] to add events to and await.
pub struct Step<'a, T> {
    workflow: &'a mut Workflow<T>,
    events: Events,
}

/// A [`Workflow::finish`] to add events to and await.
pub struct Finish<T> {
    workflow: Workflow<T>,
    events: Events,
}

emitters!(Start);
emitters!(Step<'a>);
emitters!(Finish);

/// `at` rounded up to the next whole second, or itself when already whole.
fn whole_second_up(at: DateTime<Utc>) -> DateTime<Utc> {
    let down = at.trunc_subsecs(0);
    if down == at {
        at
    } else {
        down + chrono::Duration::seconds(1)
    }
}

macro_rules! wakers {
    ($ty:ident $(<$lt:lifetime>)?) => {
        impl<$($lt,)? T: State> $ty<$($lt,)? T> {
            /// Wake the workflow at `at` under `timer` once this step is stored; setting a
            /// timer again moves it. Read due wake-ups with [`Checkpoints::timers`] and take
            /// them with [`Checkpoints::wake`]. `at` is rounded up to the second, the JetStream
            /// schedule resolution, so the wake-up never comes before it.
            pub fn wake_at(mut self, timer: &str, at: DateTime<Utc>) -> Self {
                let at = whole_second_up(at);
                let op = TimerOp::Set {
                    timer: timer.to_string(),
                    at,
                };
                self.events.timer(timer, op);
                self
            }

            /// Record `input` as applied by this step, in the same write as the state it
            /// changed, so [`Workflow::applied`] answers for it from then on. Name an input by
            /// what identifies it to its sender (a message id, `round:3`), not by when it came.
            pub fn applies(mut self, input: impl Into<String>) -> Self {
                self.events.inputs.push(input.into());
                self
            }

            /// Drop `timer` once this step is stored, if it has not fired.
            pub fn cancel_wake(mut self, timer: &str) -> Self {
                let op = TimerOp::Cancel {
                    timer: timer.to_string(),
                };
                self.events.timer(timer, op);
                self
            }

        }
    };
}

wakers!(Start);
wakers!(Step<'a>);

impl<T: State> IntoFuture for Start<T> {
    type Output = Result<Workflow<T>, Error>;
    type IntoFuture = Boxed<'static, Workflow<T>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let Start {
                store,
                id,
                state,
                events,
            } = self;
            let key = names::workflow(&id)?;
            let (effects, armed, applied) =
                events.resolve(Some(&state), &Armed::new(), &Applied::new())?;
            let body = encode(Some(&state), &effects, &armed, &applied)?;
            let revision = match store.create(key, body.clone()).await {
                Err(Error::Exists) if store.resume(key).await?.is_none() => {
                    store.create(key, body).await?
                }
                other => other?,
            };
            store.apply(key, revision, &effects).await?;
            tracing::debug!(workflow = key, revision, "workflow started");
            Ok(Workflow::new(store, key, state, revision, armed, applied))
        })
    }
}

impl<'a, T: State> IntoFuture for Step<'a, T> {
    type Output = Result<(), Error>;
    type IntoFuture = Boxed<'a, ()>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let Step { workflow, events } = self;
            let (effects, armed, applied) =
                events.resolve(Some(&workflow.state), &workflow.armed, &workflow.applied)?;
            let body = encode(Some(&workflow.state), &effects, &armed, &applied)?;
            let next = workflow
                .store
                .swap(&workflow.id, body, workflow.revision)
                .await?;
            workflow.revision = next;
            workflow.armed = armed;
            workflow.applied = applied;
            tracing::debug!(workflow = %workflow.id, revision = next, "workflow advanced");
            workflow.store.apply(&workflow.id, next, &effects).await
        })
    }
}

impl<T: State> IntoFuture for Finish<T> {
    type Output = Result<(), Error>;
    type IntoFuture = Boxed<'static, ()>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let Finish { workflow, events } = self;
            let (mut effects, _, _) =
                events.resolve(Some(&workflow.state), &Armed::new(), &Applied::new())?;
            effects.done = true;
            let body = encode::<T>(None, &effects, &Armed::new(), &Applied::new())?;
            let last = workflow
                .store
                .swap(&workflow.id, body, workflow.revision)
                .await?;
            tracing::debug!(workflow = %workflow.id, revision = last, "workflow finished");
            workflow.store.apply(&workflow.id, last, &effects).await
        })
    }
}

/// Event kinds for plain state tracking; domain events can use any other kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Started,
    Advanced,
    Finished,
}

impl AsRef<str> for Lifecycle {
    fn as_ref(&self) -> &str {
        match self {
            Self::Started => "started",
            Self::Advanced => "advanced",
            Self::Finished => "finished",
        }
    }
}
