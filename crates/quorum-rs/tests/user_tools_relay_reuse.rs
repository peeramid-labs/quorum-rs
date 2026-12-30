//! The relay answers a read repeated within a job from the job's answered
//! calls, without asking the caller again. Needs NATS at `NATS_URL`; skips
//! without it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::StreamExt;
use quorum_rs::user_tools::{
    DEFAULT_REUSE_READ_ANSWERS, DeliberationPhase, JobSeats, PendingToolCall, ToolCallRelay,
    ToolCallRelayConfig, ToolCallStatus, UserToolHandler, toolcalls_bucket_name,
};
use uuid::Uuid;

async fn nats() -> Option<(async_nats::Client, async_nats::jetstream::Context)> {
    let url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".to_string());
    let client = async_nats::connect(&url).await.ok()?;
    let js = async_nats::jetstream::new(client.clone());
    Some((client, js))
}

/// The caller: answers every pending call in `bucket` with `answer-<n>`,
/// counting the calls it was asked.
fn caller(js: async_nats::jetstream::Context, bucket: String, asked: Arc<AtomicUsize>) {
    tokio::spawn(async move {
        let store = js.get_key_value(&bucket).await.unwrap();
        let mut watch = store.watch_all().await.unwrap();
        while let Some(Ok(entry)) = watch.next().await {
            let Ok(mut call) = serde_json::from_slice::<PendingToolCall>(&entry.value) else {
                continue;
            };
            if call.status != ToolCallStatus::Pending {
                continue;
            }
            let n = asked.fetch_add(1, Ordering::SeqCst) + 1;
            call.status = ToolCallStatus::Responded;
            call.result = Some(format!("answer-{n}"));
            let _ = store
                .update(
                    &entry.key,
                    serde_json::to_vec(&call).unwrap().into(),
                    entry.revision,
                )
                .await;
        }
    });
}

struct Seated;

#[async_trait::async_trait]
impl JobSeats for Seated {
    async fn seated(&self, _job: &str, _agent: &str) -> anyhow::Result<bool> {
        Ok(true)
    }
}

struct Job {
    client: async_nats::Client,
    js: async_nats::jetstream::Context,
    prefix: String,
    bucket: String,
    relay: ToolCallRelay,
    serving: tokio::task::JoinHandle<()>,
    asked: Arc<AtomicUsize>,
}

impl Job {
    async fn start(config: ToolCallRelayConfig) -> Option<Self> {
        let (client, js) = nats().await?;
        let prefix = format!("reuse{}", Uuid::new_v4().simple());
        let bucket = toolcalls_bucket_name(&prefix, "job-1");
        js.create_key_value(async_nats::jetstream::kv::Config {
            bucket: bucket.clone(),
            history: 5,
            ..Default::default()
        })
        .await
        .unwrap();
        let relay =
            ToolCallRelay::new(client.clone(), js.clone(), prefix.clone(), Arc::new(Seated))
                .with_config(config);
        let serving = relay.clone().serve().await.unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        caller(js.clone(), bucket.clone(), asked.clone());
        Some(Self {
            client,
            js,
            prefix,
            bucket,
            relay,
            serving,
            asked,
        })
    }

    async fn call(&self, agent: &str, tool: &str, arguments: &str) -> String {
        UserToolHandler::new(
            self.client.clone(),
            self.js.clone(),
            "job-1".into(),
            agent.into(),
            60.0,
        )
        .with_subject_prefix(self.prefix.clone())
        .with_finalization_reserve(1.0, 0.01)
        .handle_call(tool, arguments, 1, DeliberationPhase::Proposing)
        .await
    }

    async fn records(&self) -> usize {
        let store = self.js.get_key_value(&self.bucket).await.unwrap();
        store.keys().await.unwrap().count().await
    }

    async fn stop(self) {
        self.serving.abort();
        let _ = self.js.delete_key_value(&self.bucket).await;
    }
}

#[test]
fn reuse_is_on_by_default() {
    assert_eq!(
        ToolCallRelayConfig::default().reuse_read_answers,
        DEFAULT_REUSE_READ_ANSWERS
    );
}

#[tokio::test]
async fn the_same_read_from_another_seat_is_answered_without_asking_again() {
    let Some(job) = Job::start(ToolCallRelayConfig::default()).await else {
        eprintln!("Skipping: NATS unavailable");
        return;
    };

    let first = job
        .call("ALPHA", "user_weather", r#"{"city":"Oslo","unit":"C"}"#)
        .await;
    assert!(first.contains("answer-1"), "{first}");

    // Same tool, same arguments in another key order, another seat.
    let again = job
        .call("BETA", "user_weather", r#"{"unit":"C","city":"Oslo"}"#)
        .await;
    assert!(again.contains("answer-1"), "{again}");
    assert_eq!(job.asked.load(Ordering::SeqCst), 1);
    assert_eq!(job.records().await, 1, "no second record for the caller");
    assert_eq!(job.relay.answers_reused(), 1);

    // Other arguments, or another tool, are asked.
    let other = job
        .call("BETA", "user_weather", r#"{"city":"Bergen","unit":"C"}"#)
        .await;
    assert!(other.contains("answer-2"), "{other}");
    let tool = job
        .call("BETA", "user_forecast", r#"{"city":"Oslo","unit":"C"}"#)
        .await;
    assert!(tool.contains("answer-3"), "{tool}");
    assert_eq!(job.relay.answers_reused(), 1);

    job.stop().await;
}

#[tokio::test]
async fn with_reuse_off_every_read_is_asked() {
    let Some(job) = Job::start(ToolCallRelayConfig {
        reuse_read_answers: false,
    })
    .await
    else {
        eprintln!("Skipping: NATS unavailable");
        return;
    };

    let first = job
        .call("ALPHA", "user_weather", r#"{"city":"Oslo"}"#)
        .await;
    let again = job.call("BETA", "user_weather", r#"{"city":"Oslo"}"#).await;
    assert!(first.contains("answer-1"), "{first}");
    assert!(again.contains("answer-2"), "{again}");
    assert_eq!(job.asked.load(Ordering::SeqCst), 2);
    assert_eq!(job.relay.answers_reused(), 0);

    job.stop().await;
}
