//! Jobs this seat was told to stop, and the cancel token each running task of
//! a job waits on.

use crate::agents::usage_meter::MeterReading;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The `reason` of the `.failed` marker a seat publishes for a stopped task.
pub(crate) const STOPPED_REASON: &str = "stopped";

/// The job a `job_stop` message stops: the one its subject and its text name
/// alike. The broker sends its receipts to any subject an asker names, so the
/// subject alone is no stop. The subject holds the id as a subject's token.
pub(crate) fn stopped_job(message: &async_nats::Message, prefix: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Stop {
        job_id: String,
    }
    let job = super::session_id_from_subject(&message.subject, prefix);
    let stop: Stop = serde_json::from_slice(&message.payload).ok()?;
    (super::sanitize_subject_component(&stop.job_id) == job).then_some(job)
}

#[derive(Debug, Default)]
struct JobEntry {
    token: CancellationToken,
    running: usize,
    stopped_at: Option<Instant>,
}

/// Cancel tokens by job. A job's entry lives while a task of it runs, and for
/// the retention after its stop so a task delivered late is not run.
#[derive(Debug, Clone)]
pub(crate) struct JobStops {
    jobs: Arc<Mutex<HashMap<String, JobEntry>>>,
    retention: Duration,
}

/// A running task's hold on its job's token; releases it when dropped.
#[derive(Debug)]
pub(crate) struct RunningTask {
    stops: JobStops,
    job: String,
    pub token: CancellationToken,
}

impl JobStops {
    pub(crate) fn new(retention: Duration) -> Self {
        Self {
            jobs: Arc::default(),
            retention,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, JobEntry>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn forget_expired(&self, jobs: &mut HashMap<String, JobEntry>) {
        let retention = self.retention;
        jobs.retain(|_, e| e.running > 0 || e.stopped_at.is_some_and(|t| t.elapsed() < retention));
    }

    /// Cancels every running task of `job` and every task of it that arrives
    /// within the retention.
    pub(crate) fn stop(&self, job: &str) {
        let mut jobs = self.lock();
        self.forget_expired(&mut jobs);
        let entry = jobs.entry(job.to_string()).or_default();
        entry.stopped_at = Some(Instant::now());
        entry.token.cancel();
    }

    /// Registers a task of `job`; its token is already cancelled when the job
    /// was stopped.
    pub(crate) fn start(&self, job: &str) -> RunningTask {
        let mut jobs = self.lock();
        self.forget_expired(&mut jobs);
        let entry = jobs.entry(job.to_string()).or_default();
        entry.running += 1;
        RunningTask {
            stops: self.clone(),
            job: job.to_string(),
            token: entry.token.clone(),
        }
    }
}

impl Drop for RunningTask {
    fn drop(&mut self) {
        let mut jobs = self.stops.lock();
        if let Some(entry) = jobs.get_mut(&self.job) {
            entry.running = entry.running.saturating_sub(1);
            if entry.running == 0 && entry.stopped_at.is_none() {
                jobs.remove(&self.job);
            }
        }
    }
}

/// The `.failed` marker confirming a stopped task, with what its calls used.
pub(crate) fn stopped_marker(
    agent_id: &str,
    round: u32,
    action: &str,
    reading: &MeterReading,
) -> serde_json::Value {
    serde_json::json!({
        "agent_id": agent_id,
        "round": round,
        "action": action,
        "error": STOPPED_REASON,
        "status": "Failed",
        "reason": STOPPED_REASON,
        "usage": reading.usage.clone().unwrap_or_default(),
        "calls_in_flight": reading.calls_in_flight,
    })
}

#[cfg(test)]
mod tests;
