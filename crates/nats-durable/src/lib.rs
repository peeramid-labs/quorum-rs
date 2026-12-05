//! Durable workflow state on NATS JetStream.
//!
//! - [`Checkpoints`]: the latest state of each workflow in a KV bucket. `start` and `resume`
//!   hand out a [`Workflow`] that owns the id, state and revision, and writes with
//!   compare-and-set. A step's events are stored with the state and published to the audit
//!   stream; [`Checkpoints::resume`] republishes them. A step records the inputs it applied, so a
//!   delivery seen again is recognised by [`Workflow::applied`].
//! - [`Audit`]: events on a stream with interest retention, deduplicated within its
//!   duplicate window. Readers receive an event at least once.
//! - [`Timers`]: one-shot wake-ups held by JetStream message schedules until due, read by a
//!   durable reader.
//! - `PgSink` (feature `postgres`): copies audit events into Postgres. Nothing reads them back.
//!
//! Steps are at-least-once: a side effect before a checkpoint repeats after a restart.

mod audit;
mod checkpoints;
mod error;
mod names;
#[cfg(feature = "postgres")]
mod pg;
#[cfg(test)]
mod tests;
mod timers;
mod workflow;

pub use audit::{Audit, Delivered, Event, Reader, ReaderOptions};
pub use checkpoints::{Checkpoint, Checkpoints, State};
pub use error::Error;
#[cfg(feature = "postgres")]
pub use pg::PgSink;
pub use timers::{Due, Timers, Wake, WakeReader};
pub use workflow::{Finish, Lifecycle, Start, Step, Workflow};
