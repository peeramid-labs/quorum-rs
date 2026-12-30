//! What the workers of one operator's agents keep in the two buckets they
//! share, and what the worker of a lone agent keeps in its own.

use crate::common::*;
use async_nats::jetstream::{self, kv};
use async_trait::async_trait;
use futures::StreamExt;
use quorum_rs::agents::{AgentContext, Evaluation, NsedAgent, Proposal};
use quorum_rs::operator_lease::lease_bucket;
use quorum_rs::workers::NatsNsedWorker;
use serial_test::serial;
use std::time::Duration;

/// Adds its name to its notes and answers with them.
#[derive(Debug, Clone)]
struct NoteTaker(String);

#[async_trait]
impl NsedAgent for NoteTaker {
    async fn propose(&self, context: &AgentContext) -> anyhow::Result<Proposal> {
        let store = context.store.as_ref().unwrap();
        store.append("scratchpad", &format!("[{}]", self.0)).await?;
        Ok(Proposal {
            content: store.get("scratchpad").await?.unwrap(),
            ..Default::default()
        })
    }

    async fn evaluate(&self, _: &AgentContext) -> anyhow::Result<Vec<(String, Evaluation)>> {
        Ok(Vec::new())
    }

    fn name(&self) -> String {
        self.0.clone()
    }
}

async fn worker(uid: &str, id: &str) -> NatsNsedWorker {
    let agent = NoteTaker(id.to_string());
    let config = test_worker_config(uid, id);
    NatsNsedWorker::new(agent, test_agent_config(id), config, None)
        .await
        .unwrap()
}

/// Gives each agent in turn one task of the job `job`, and returns the notes
/// each answered with and the keys the notes and the handled tasks stand under.
async fn notes_and_keys(
    client: &async_nats::Client,
    uid: &str,
    ids: &[&str],
    turns: &[&str],
    buckets: [&str; 2],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let js = jetstream::new(client.clone());
    let nsed = subject_prefix(uid);
    let mut results = client
        .subscribe(format!("{nsed}.job.result.1.>"))
        .await
        .unwrap();
    create_test_stream(&js, &format!("test_stream_{uid}"), &nsed, &api_prefix(uid))
        .await
        .unwrap();
    let mut running = Vec::new();
    for id in ids {
        let worker = worker(uid, id).await;
        running.push(tokio::spawn(async move { worker.run().await }));
    }
    let mut notes = Vec::new();
    for id in turns {
        let task = serde_json::to_vec(&test_propose_context("job")).unwrap();
        js.publish(format!("{nsed}.job.task.{id}.propose"), task.into())
            .await
            .unwrap()
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(15), results.next())
            .await
            .expect("a proposal")
            .unwrap();
        let proposal: Proposal = serde_json::from_slice(&result.payload).unwrap();
        notes.push(proposal.content);
    }
    let [handled, kept] = buckets;
    // A task is marked as handled just after its answer is sent.
    let mut tasks = Vec::new();
    for _ in 0..50 {
        tasks = keys(&js, handled).await;
        if tasks.len() == turns.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let note_keys = keys(&js, kept).await;
    for task in running {
        task.abort();
    }
    let _ = js.delete_stream(format!("test_stream_{uid}")).await;
    for bucket in buckets {
        cleanup_kv_bucket(&js, bucket).await;
    }
    (notes, note_keys, tasks)
}

async fn keys(js: &jetstream::Context, bucket: &str) -> Vec<String> {
    let store: kv::Store = js.get_key_value(bucket).await.unwrap();
    let mut keys: Vec<String> = store
        .keys()
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;
    keys.sort();
    keys
}

#[tokio::test]
#[serial]
async fn two_agents_of_one_operator_in_one_job_keep_their_own_notes_and_tasks() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let uid = unique_id();
    let operator = format!("op-{uid}");
    let (one, two) = (format!("{operator}.one"), format!("{operator}.two"));
    let buckets = [
        &*format!("nsed_proc_{operator}"),
        &*format!("nsed_local_mem_{operator}"),
    ];
    let (notes, note_keys, tasks) =
        notes_and_keys(&client, &uid, &[&one, &two], &[&one, &two, &one], buckets).await;
    assert_eq!(
        notes,
        [
            format!("[{one}]"),
            format!("[{two}]"),
            format!("[{one}][{one}]")
        ]
    );
    assert_eq!(note_keys, ["job.one.scratchpad", "job.two.scratchpad"]);
    let of = |id: &str| tasks.iter().filter(|key| key.contains(id)).count();
    assert_eq!((of(&one), of(&two)), (2, 1), "{tasks:?}");
}

#[tokio::test]
#[serial]
async fn a_lone_agent_s_notes_stand_under_the_job_as_before() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let uid = unique_id();
    let id = format!("alone_{uid}");
    let buckets = [
        &*format!("nsed_proc_{id}"),
        &*format!("nsed_local_mem_{id}"),
    ];
    let (notes, note_keys, _) = notes_and_keys(&client, &uid, &[&id], &[&id], buckets).await;
    assert_eq!(notes, [format!("[{id}]")]);
    assert_eq!(note_keys, ["job.scratchpad"]);
}

/// The buckets are there once the operator's first agent has started.
#[tokio::test]
#[serial]
async fn a_hundred_more_agents_of_an_operator_make_no_stream() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let js = jetstream::new(client);
    let uid = unique_id();
    let operator = format!("op-{uid}");
    let streams = || async {
        let names: Vec<String> = js.stream_names().map(Result::unwrap).collect().await;
        names.into_iter().filter(|n| n.contains(&uid)).count()
    };
    let first = worker(&uid, &format!("{operator}.first")).await;
    assert_eq!(streams().await, 3);
    let mut more = Vec::new();
    for n in 0..100 {
        more.push(worker(&uid, &format!("{operator}.agent-{n}")).await);
    }
    assert_eq!(streams().await, 3);
    drop((first, more));
    cleanup_kv_bucket(&js, &format!("nsed_proc_{operator}")).await;
    cleanup_kv_bucket(&js, &format!("nsed_local_mem_{operator}")).await;
    cleanup_kv_bucket(&js, &lease_bucket(&api_prefix(&uid), &operator)).await;
}
