//! `Checkpoints::open` (the state's own name) and the read/resume edge paths.

mod support;

use async_nats::jetstream;
use nats_durable::{Checkpoints, State};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Probe {
    n: u32,
}

impl State for Probe {
    const NAME: &'static str = "probe";
    const VERSION: u32 = 1;
}

async fn cleanup(js: &jetstream::Context, name: &str) {
    support::drop_bucket(js, &format!("DURABLE_{name}")).await;
    support::drop_stream(js, &format!("DURABLE_{name}_AUDIT")).await;
}

#[tokio::test]
async fn open_uses_the_states_own_name() {
    let Some(js) = support::context().await else {
        return;
    };
    let store = Checkpoints::<Probe>::open(&js).await.unwrap();
    assert_eq!(store.audit().name(), "probe");
    let wf = store.start("wf", Probe { n: 1 }).await.unwrap();
    assert_eq!(
        store.load("wf").await.unwrap().unwrap().state,
        Probe { n: 1 }
    );
    drop(wf);
    cleanup(&js, "probe").await;
}

#[tokio::test]
async fn resume_of_an_unknown_workflow_is_none() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("resume-none");
    let store = Checkpoints::<Probe>::open_in(&js, &name).await.unwrap();
    assert!(store.resume("missing").await.unwrap().is_none());
    cleanup(&js, store.audit().name()).await;
}

#[tokio::test]
async fn a_deleted_key_reads_as_none() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("delete");
    let store = Checkpoints::<Probe>::open_in(&js, &name).await.unwrap();
    store.start("wf", Probe { n: 1 }).await.unwrap();
    let kv = js
        .get_key_value(format!("DURABLE_{name}_probe"))
        .await
        .unwrap();
    kv.delete("wf").await.unwrap();
    assert!(store.load("wf").await.unwrap().is_none());
    cleanup(&js, store.audit().name()).await;
}

#[tokio::test]
async fn a_history_outside_one_to_sixty_four_is_refused() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("histrange");
    for bad in [0, -1, 65] {
        assert!(matches!(
            Checkpoints::<Probe>::open_in_with_history(&js, &name, bad).await,
            Err(nats_durable::Error::HistoryRange(h)) if h == bad
        ));
    }
    assert!(
        js.get_key_value(format!("DURABLE_{name}_probe"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_existing_bucket_keeps_its_own_history() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("histkeep");
    let made = Checkpoints::<Probe>::open_in_with_history(&js, &name, 5)
        .await
        .unwrap();
    assert_eq!(made.keeps(), 5);

    let plain = Checkpoints::<Probe>::open_in(&js, &name).await.unwrap();
    assert_eq!(plain.keeps(), 5);
    assert!(matches!(
        Checkpoints::<Probe>::open_in_with_history(&js, &name, 3).await,
        Err(nats_durable::Error::HistoryMismatch {
            requested: 3,
            kept: 5
        })
    ));
    let same = Checkpoints::<Probe>::open_in_with_history(&js, &name, 5)
        .await
        .unwrap();
    assert_eq!(same.keeps(), 5);
    cleanup(&js, &format!("{name}_probe")).await;
}
