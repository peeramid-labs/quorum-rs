#![allow(dead_code)]
//! A JetStream context for the integration tests: `NATS_URL`, else localhost.
//! `None` skips a test when no broker answers; `REQUIRE_NATS=1` makes that a failure. The
//! Postgres tests read `QUORUM_TEST_DATABASE_URL` the same way, with `REQUIRE_POSTGRES=1`.

use async_nats::jetstream;

pub async fn context() -> Option<jetstream::Context> {
    let url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());
    match async_nats::connect(&url).await {
        Ok(client) => Some(jetstream::new(client)),
        Err(e) => {
            assert!(
                std::env::var("REQUIRE_NATS").is_err(),
                "REQUIRE_NATS set and {url} unreachable: {e}"
            );
            eprintln!("no NATS at {url}: {e}; skipping");
            None
        }
    }
}

/// The database the Postgres tests may create schemas in, or `None` to skip them.
pub fn database_url() -> Option<String> {
    match std::env::var("QUORUM_TEST_DATABASE_URL") {
        Ok(url) => Some(url),
        Err(_) => {
            assert!(
                std::env::var("REQUIRE_POSTGRES").is_err(),
                "REQUIRE_POSTGRES set and QUORUM_TEST_DATABASE_URL unset"
            );
            eprintln!("QUORUM_TEST_DATABASE_URL unset; skipping");
            None
        }
    }
}

/// A name unique to this run, so parallel tests never share a bucket or stream.
pub fn unique(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("t_{tag}_{nanos}")
}

pub async fn drop_bucket(js: &jetstream::Context, bucket: &str) {
    let _ = js.delete_key_value(bucket).await;
}

pub async fn drop_stream(js: &jetstream::Context, stream: &str) {
    let _ = js.delete_stream(stream).await;
}

/// Named faults a test can trigger against a store to exercise its error paths.
pub struct Faults<'a> {
    js: &'a jetstream::Context,
    store: &'a str,
}

impl<'a> Faults<'a> {
    pub fn new(js: &'a jetstream::Context, store: &'a str) -> Self {
        Self { js, store }
    }

    /// Drop the KV bucket, so the next `create` or `swap` fails with a broker error.
    pub async fn drop_bucket(&self) {
        drop_bucket(self.js, &format!("DURABLE_{}", self.store)).await;
    }

    /// Drop the audit stream, so the next publish fails.
    pub async fn drop_audit(&self) {
        drop_stream(self.js, &format!("DURABLE_{}_AUDIT", self.store)).await;
    }

    /// Drop the timers stream, so the next schedule or cancel fails.
    pub async fn drop_timers(&self) {
        drop_stream(self.js, &format!("DURABLE_{}_TIMERS", self.store)).await;
    }
}
