//! The lease that lets one process at a time run an operator.
//!
//! The lease is an entry in a bucket that all operators share, under the
//! operator's id. The broker drops it [`LEASE`] after it was last written, so
//! the clocks of the hosts play no part. A process that takes the lease writes
//! it again every [`RENEW_INTERVAL`]. When it has had no renewal confirmed for
//! [`STOP_AFTER`] it takes the lease for lost, before the broker drops it and
//! before the broker gives the tasks it worked on to another process.
//!
//! The lease keeps two processes apart and does not tell who they are: a stolen
//! copy of an operator's secret takes over once the process that ran is gone.

use async_nats::HeaderMap;
use async_nats::jetstream::{
    self,
    context::{PublishError, PublishErrorKind},
    kv,
    stream::DirectGetErrorKind,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

/// How long the broker keeps a lease that is not renewed.
pub const LEASE: Duration = Duration::from_secs(20);
/// Time between two renewals, and between two tries of a process that waits.
pub const RENEW_INTERVAL: Duration = Duration::from_secs(5);
/// A process stops this long after it sent the last renewal that was confirmed.
pub const STOP_AFTER: Duration = Duration::from_secs(15);

const _: () = assert!(
    RENEW_INTERVAL.as_secs() * 2 < STOP_AFTER.as_secs()
        && STOP_AFTER.as_secs() < LEASE.as_secs()
        && LEASE.as_secs() < crate::workers::TASK_ACK_WAIT.as_secs()
);

/// The bucket of the leases.
pub fn lease_bucket(api_prefix: &str) -> String {
    let prefix = crate::nats_utils::sanitize_subject_component(api_prefix);
    format!("{prefix}_operator_leases")
}

/// The subject `operator`'s lease is written, renewed and released on.
pub fn lease_subject(api_prefix: &str, operator: &str) -> String {
    format!("$KV.{}.{operator}", lease_bucket(api_prefix))
}

/// The subjects `operator` publishes to for its lease: the one it writes and
/// the one it reads its own entry with. Nothing else is needed once the bucket
/// is there.
pub fn lease_grants(api_prefix: &str, operator: &str) -> [String; 2] {
    let subject = lease_subject(api_prefix, operator);
    let read = format!(
        "$JS.API.DIRECT.GET.KV_{}.{subject}",
        lease_bucket(api_prefix)
    );
    [subject, read]
}

/// Makes the bucket of the leases when there is none. A process that may make
/// streams does so when it first asks for a lease.
pub async fn make_lease_bucket(js: &jetstream::Context, api_prefix: &str) -> anyhow::Result<()> {
    let config = kv::Config {
        bucket: lease_bucket(api_prefix),
        description: "The process that runs each operator".to_string(),
        max_age: LEASE,
        ..Default::default()
    };
    crate::nats_utils::ensure_kv_bucket(js, config).await?;
    Ok(())
}

/// The process no longer runs its operator, and another one may.
///
/// End the process when `OperatorWorker::run` returns this. Answers the client
/// had not sent when its connection broke would go out when it connects again,
/// after another process has answered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the lease on operator {0} is lost, and this process must end")]
pub struct LeaseLost(pub String);

/// Why a lease was not taken or renewed.
#[derive(Debug, thiserror::Error)]
pub enum LeaseError {
    #[error("a process on {host} runs the operator")]
    Held { host: String },
    #[error("NATS: {0}")]
    Nats(#[source] async_nats::Error),
}

fn nats(error: impl Into<async_nats::Error>) -> LeaseError {
    LeaseError::Nats(error.into())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseEntry {
    host: String,
    /// Tells two processes of one host apart.
    process: String,
}

/// One process's hold on an operator, or its wish for it.
#[derive(Debug)]
pub struct OperatorLease {
    js: jetstream::Context,
    api_prefix: String,
    operator: String,
    own: LeaseEntry,
    /// The broker's number of the entry the next write replaces; 0 for none.
    replaces: u64,
    /// When the last write that was confirmed was sent.
    confirmed: Option<Instant>,
}

impl OperatorLease {
    /// `HOSTNAME` names the host to a process that waits for the lease.
    pub fn new(js: jetstream::Context, api_prefix: &str, operator: &str) -> Self {
        let host = std::env::var("HOSTNAME").ok().filter(|h| !h.is_empty());
        Self {
            js,
            api_prefix: api_prefix.to_string(),
            operator: operator.to_string(),
            own: LeaseEntry {
                host: host.unwrap_or_else(|| "a host without a HOSTNAME".to_string()),
                process: uuid::Uuid::new_v4().to_string(),
            },
            replaces: 0,
            confirmed: None,
        }
    }

    /// Takes the lease, or renews it, unless another process has it.
    pub async fn hold(&mut self) -> Result<(), LeaseError> {
        let mut tries = 0;
        loop {
            let sent = Instant::now();
            let failed = match self.write(HeaderMap::new()).await {
                Ok(written) => {
                    self.replaces = written;
                    self.confirmed = Some(sent);
                    return Ok(());
                }
                Err(e) => e,
            };
            tries += 1;
            if tries == 2 {
                return Err(nats(failed));
            }
            self.replaces = if failed.kind() == PublishErrorKind::StreamNotFound {
                let made = make_lease_bucket(&self.js, &self.api_prefix).await;
                made.map(|()| 0).map_err(nats)?
            } else {
                self.read().await?
            };
        }
    }

    async fn write(&self, mut headers: HeaderMap) -> Result<u64, PublishError> {
        let replaces = self.replaces.to_string();
        headers.insert("Nats-Expected-Last-Subject-Sequence", replaces.as_str());
        let own = serde_json::to_vec(&self.own)
            .map_err(|e| PublishError::with_source(PublishErrorKind::Other, e))?;
        let subject = lease_subject(&self.api_prefix, &self.operator);
        let write = self.js.publish_with_headers(subject, headers, own.into());
        Ok(write.await?.await?.sequence)
    }

    /// The number of the entry a write may replace: 0 when there is none,
    /// that of a released one, or that of this process's own, left by a write
    /// whose confirmation was lost.
    async fn read(&self) -> Result<u64, LeaseError> {
        let bucket = format!("KV_{}", lease_bucket(&self.api_prefix));
        let stream = self.js.get_stream_no_info(bucket).await.map_err(nats)?;
        let subject = lease_subject(&self.api_prefix, &self.operator);
        let entry = match stream.direct_get_last_for_subject(subject).await {
            Err(e) if e.kind() == DirectGetErrorKind::NotFound => return Ok(0),
            entry => entry.map_err(nats)?,
        };
        let held: LeaseEntry = serde_json::from_slice(&entry.payload).map_err(nats)?;
        let released = entry.headers.get("KV-Operation").is_some();
        if released || held.process == self.own.process {
            return Ok(entry.sequence);
        }
        Err(LeaseError::Held { host: held.host })
    }

    /// Waits until this process has the lease.
    pub async fn take(&mut self) {
        while let Err(e) = self.hold().await {
            warn!(operator = %self.operator, "waiting for the lease: {e}");
            tokio::time::sleep(RENEW_INTERVAL).await;
        }
    }

    /// Renews the lease until it is lost.
    pub async fn keep(&mut self) -> LeaseLost {
        while let Some(confirmed) = self.confirmed {
            let renewed = async {
                tokio::time::sleep(RENEW_INTERVAL).await;
                while let Err(e) = self.hold().await {
                    warn!(operator = %self.operator, "lease not renewed: {e}");
                    if matches!(e, LeaseError::Held { .. }) {
                        return false;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                true
            };
            let renewed = tokio::time::timeout_at(confirmed + STOP_AFTER, renewed).await;
            if renewed != Ok(true) {
                self.confirmed = None;
            }
        }
        LeaseLost(self.operator.clone())
    }

    /// Lets another process take the lease at once, if this one has it.
    pub async fn release(&mut self) {
        if self.confirmed.take().is_none() {
            return;
        }
        let mut headers = HeaderMap::new();
        headers.insert("KV-Operation", "DEL");
        if let Err(e) = self.write(headers).await {
            warn!(operator = %self.operator, "lease not released: {e}");
        }
    }
}
