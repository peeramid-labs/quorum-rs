//! The consumers and buckets a running worker makes on the broker, for an id
//! of two parts and for an id of one.

use crate::common::*;
use async_nats::jetstream;
use serial_test::serial;
use std::time::Duration;

/// Runs a worker for `id` until its manifest consumer named `manifests` is on
/// the broker, and checks that the two buckets are there too.
async fn makes(id: &str, uid: &str, manifests: &str, buckets: [&str; 2]) {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let js = jetstream::new(client);
    let stream_name = format!("test_stream_{uid}");
    create_test_stream(&js, &stream_name, &subject_prefix(uid), &api_prefix(uid))
        .await
        .unwrap();
    let agent = MockAgent {
        agent_name: id.to_string(),
    };
    let config = test_worker_config(uid, id);
    let worker =
        quorum_rs::workers::NatsNsedWorker::new(agent, test_agent_config(id), config, None)
            .await
            .unwrap();
    assert_eq!(worker.agent_id(), id);
    let handle = tokio::spawn(async move { worker.run().await });

    let stream = js.get_stream(&stream_name).await.unwrap();
    let mut found = false;
    for _ in 0..50 {
        found = stream.consumer_info(manifests).await.is_ok();
        if found || handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let made = [
        js.get_key_value(buckets[0]).await.is_ok(),
        js.get_key_value(buckets[1]).await.is_ok(),
    ];
    let ended = handle.is_finished();
    handle.abort();
    let outcome = handle.await;
    for bucket in buckets {
        cleanup_kv_bucket(&js, bucket).await;
    }
    cleanup_nats_resources(&js, uid, id).await;
    assert!(
        found,
        "no consumer {manifests}; ended: {ended}, {outcome:?}"
    );
    assert_eq!(made, [true, true], "{buckets:?}");
}

#[tokio::test]
#[serial]
async fn a_two_part_id_names_consumers_and_buckets_by_its_operator() {
    let uid = unique_id();
    let operator = format!("op-{}", uid.replace('_', "-"));
    makes(
        &format!("{operator}.gpt-4o"),
        &uid,
        &format!("manifest_watcher_{operator}"),
        [
            &format!("nsed_proc_{operator}"),
            &format!("nsed_local_mem_{operator}"),
        ],
    )
    .await;
}

#[tokio::test]
#[serial]
async fn a_one_part_id_names_consumers_and_buckets_as_before() {
    let uid = unique_id();
    let safe = uid.replace('-', "_");
    makes(
        &format!("Coder-1_{uid}"),
        &uid,
        &format!("manifest_watcher_Coder-1_{uid}"),
        [
            &format!("nsed_proc_Coder_1_{safe}"),
            &format!("nsed_local_mem_Coder_1_{safe}"),
        ],
    )
    .await;
}
