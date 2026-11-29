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

/// A name unique to each call, so parallel tests never share a bucket, stream or schema. The
/// process id and a process-wide counter make it unique within a run and across runs at once;
/// the seconds only keep a leftover from an earlier run apart and readable. The clock alone
/// collides: it resolves to microseconds on macOS.
pub fn unique(tag: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("t_{tag}_{secs}_{}_{n}", std::process::id())
}

pub async fn drop_bucket(js: &jetstream::Context, bucket: &str) {
    let _ = js.delete_key_value(bucket).await;
}

pub async fn drop_stream(js: &jetstream::Context, stream: &str) {
    let _ = js.delete_stream(stream).await;
}
