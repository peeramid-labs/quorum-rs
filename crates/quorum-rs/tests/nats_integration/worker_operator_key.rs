//! What a worker announces and publishes under a key its operator derived, and
//! under a key its config names.

use crate::common::*;
use async_nats::jetstream;
use futures::StreamExt;
use quorum_rs::agents::{AgentConfig, AgentHeartbeat};
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::workers::NatsNsedWorker;
use serial_test::serial;
use std::time::Duration;

/// 32 bytes of 0x44, as a config names a seed.
fn configured_seed() -> Option<String> {
    Some("44".repeat(32))
}

async fn worker(id: &str, uid: &str, signing_key: Option<String>) -> NatsNsedWorker {
    let agent = MockAgent {
        agent_name: id.to_string(),
    };
    let config = AgentConfig {
        signing_key,
        ..test_agent_config(id)
    };
    NatsNsedWorker::new(agent, config, test_worker_config(uid, id), None)
        .await
        .unwrap()
}

/// Gives the worker one task, and returns the key its heartbeat announces and
/// the subjects its proposal went to.
async fn published(
    client: &async_nats::Client,
    uid: &str,
    worker: NatsNsedWorker,
) -> (Option<String>, Vec<String>) {
    let js = jetstream::new(client.clone());
    let id = worker.agent_id().to_string();
    let (nsed, api) = (subject_prefix(uid), api_prefix(uid));
    let mut beats = client
        .subscribe(format!("{api}.agent.heartbeat.>"))
        .await
        .unwrap();
    let mut results = client.subscribe(format!("{nsed}.job.>")).await.unwrap();
    create_test_stream(&js, &format!("test_stream_{uid}"), &nsed, &api)
        .await
        .unwrap();
    let handle = tokio::spawn(async move { worker.run().await });

    let task = serde_json::to_vec(&test_propose_context("job")).unwrap();
    js.publish(format!("{nsed}.job.task.{id}.propose"), task.into())
        .await
        .unwrap()
        .await
        .unwrap();

    let beat = tokio::time::timeout(Duration::from_secs(15), beats.next())
        .await
        .expect("a heartbeat")
        .unwrap();
    let beat: AgentHeartbeat = serde_json::from_slice(&beat.payload).unwrap();

    // A signed copy follows its result at once, so the wait after the result
    // is short.
    let mut subjects: Vec<String> = Vec::new();
    let mut wait = Duration::from_secs(15);
    while let Ok(Some(message)) = tokio::time::timeout(wait, results.next()).await {
        let subject = message.subject.to_string();
        if subject.contains(".task.") || !subject.ends_with(".propose") {
            continue;
        }
        wait = Duration::from_secs(1);
        subjects.push(subject);
    }
    handle.abort();
    let _ = handle.await;
    cleanup_nats_resources(&js, uid, &id).await;
    (beat.agent_pubkey, subjects)
}

#[tokio::test]
#[serial]
async fn an_agent_with_a_derived_key_announces_it_and_sends_no_signed_copy() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let uid = unique_id();
    let operator = OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default()).unwrap();
    let id = format!("{}.gpt-4o", operator.id());
    let worker = worker(&id, &uid, None)
        .await
        .with_operator_key(&operator)
        .unwrap();

    let (announced, subjects) = published(&client, &uid, worker).await;
    let derived = operator.agent_key("gpt-4o").unwrap().public_key_hex();
    assert_eq!(announced, Some(derived));
    let result = format!("{}.job.result.1.{id}.propose", subject_prefix(&uid));
    assert_eq!(subjects, [result]);

    let js = jetstream::new(client);
    cleanup_kv_bucket(&js, &format!("nsed_proc_{}", operator.id())).await;
    cleanup_kv_bucket(&js, &format!("nsed_local_mem_{}", operator.id())).await;
}

#[tokio::test]
#[serial]
async fn an_agent_with_a_configured_key_announces_it_and_sends_a_signed_copy() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let uid = unique_id();
    let id = format!("alone_{uid}");
    let worker = worker(&id, &uid, configured_seed()).await;

    let (announced, subjects) = published(&client, &uid, worker).await;
    let configured = quorum_rs::AgentKeyPair::from_seed(&[0x44; 32]).public_key_hex();
    assert_eq!(announced, Some(configured));
    let nsed = subject_prefix(&uid);
    assert_eq!(
        subjects,
        [
            format!("{nsed}.job.result.1.{id}.propose"),
            format!("{nsed}.job.audit.propose"),
        ]
    );
}

#[tokio::test]
#[serial]
async fn a_worker_takes_its_own_operator_s_key_and_no_second_one() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let js = jetstream::new(client);
    let uid = unique_id();
    let operator = OperatorKey::from_secret(&[8; 32], &KeyAlgorithms::default()).unwrap();
    let listed = format!("{}.gpt-4o", operator.id());
    for (id, signing_key, why) in [
        (format!("alone_{uid}"), None, "is no agent of operator"),
        (
            format!("other-{uid}.gpt-4o"),
            None,
            "is no agent of operator",
        ),
        (listed, configured_seed(), "`signing_key`"),
    ] {
        let refused = worker(&id, &uid, signing_key)
            .await
            .with_operator_key(&operator)
            .err()
            .expect("refused")
            .to_string();
        assert!(refused.contains(why), "{refused}");
        let participant: quorum_rs::participant_id::ParticipantId = id.parse().unwrap();
        cleanup_kv_bucket(&js, &participant.processed_bucket()).await;
        cleanup_kv_bucket(&js, &participant.scratchpad_bucket()).await;
    }
}
