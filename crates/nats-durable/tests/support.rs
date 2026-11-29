#![allow(dead_code)]
//! A JetStream context for the integration tests: `NATS_URL`, else localhost.
//! `None` skips a test when no broker answers; `REQUIRE_NATS=1` makes that a failure.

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
