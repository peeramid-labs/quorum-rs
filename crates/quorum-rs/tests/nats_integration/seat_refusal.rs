//! A worker whose `claude` seat process exits with the provider's refusal:
//! the task fails alone, with the refusal's reason and the provider's
//! sentence on its `.failed` marker, and the worker answers its next task.

use crate::common::*;
use crate::refusing_claude;
use async_nats::jetstream;
use futures::StreamExt;
use quorum_rs::agents::AgentContext;
use quorum_rs::agents::refusal::REFUSED_REASON;
use quorum_rs::workers::NatsNsedWorker;
use serial_test::serial;
use std::time::Duration;

/// Two refused sessions of a seat run in well under this.
const WITHIN: Duration = Duration::from_secs(30);

async fn publish(js: &jetstream::Context, sp: &str, session: &str, agent: &str, task: &str) {
    let context = AgentContext {
        task_description: task.into(),
        phase_budget_remaining_secs: WITHIN.as_secs_f64(),
        ..test_propose_context(session)
    };
    js.publish(
        format!("{sp}.{session}.task.{agent}.propose"),
        serde_json::to_vec(&context).unwrap().into(),
    )
    .await
    .expect("publish task")
    .await
    .expect("stream ack");
}

async fn next_json(sub: &mut async_nats::Subscriber) -> serde_json::Value {
    let msg = tokio::time::timeout(WITHIN, sub.next())
        .await
        .expect("message in time")
        .expect("subscription open");
    serde_json::from_slice(&msg.payload).expect("json")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
async fn a_refused_task_fails_alone_and_the_worker_answers_the_next() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let js = jetstream::new(client.clone());
    let uid = unique_id();
    let agent = format!("refused_seat_{uid}");
    let (sp, ap) = (subject_prefix(&uid), api_prefix(&uid));
    create_test_stream(&js, &format!("test_stream_{uid}"), &sp, &ap)
        .await
        .expect("stream");
    let dir = tempfile::tempdir().unwrap();
    refusing_claude::write(dir.path(), 0);
    let worker = NatsNsedWorker::from_dyn_agent(
        refusing_claude::agent(dir.path(), &agent),
        test_agent_config(&agent),
        test_worker_config(&uid, &agent),
        None,
    )
    .await
    .expect("worker");
    let w = worker.clone();
    let handle = tokio::spawn(async move {
        let _ = w.run().await;
    });
    tokio::time::sleep(Duration::from_millis(500)).await;

    let refused = format!("refused_{uid}");
    let mut failed = client
        .subscribe(format!("{sp}.{refused}.result.1.{agent}.propose.failed"))
        .await
        .unwrap();
    publish(&js, &sp, &refused, &agent, refusing_claude::REFUSE_ME).await;
    let marker = next_json(&mut failed).await;
    assert_eq!(marker["reason"], REFUSED_REASON, "{marker}");
    assert!(
        marker["error"]
            .as_str()
            .is_some_and(|e| e.contains(refusing_claude::SENTENCE)),
        "{marker}"
    );

    let next = format!("next_{uid}");
    let mut answered = client
        .subscribe(format!("{sp}.{next}.result.1.{agent}.propose"))
        .await
        .unwrap();
    publish(&js, &sp, &next, &agent, "hello").await;
    let result = next_json(&mut answered).await;
    assert!(
        result.to_string().contains(refusing_claude::ANSWER),
        "{result}"
    );
    assert!(
        !handle.is_finished(),
        "the worker stopped after the failure"
    );

    handle.abort();
    let _ = handle.await;
    cleanup_nats_resources(&js, &uid, &agent).await;
}
