//! Steps that fail for encoding or publish reasons, against a real JetStream.

mod support;

use std::collections::HashMap;

use async_nats::jetstream;
use nats_durable::{Checkpoints, Error, State};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Plain {
    n: u32,
}

impl State for Plain {
    const NAME: &'static str = "plain";
    const VERSION: u32 = 1;
}

#[derive(Serialize, Deserialize)]
struct MapState {
    map: HashMap<(u8, u8), u8>,
}

impl State for MapState {
    const NAME: &'static str = "mapstate";
    const VERSION: u32 = 1;
}

async fn cleanup(js: &jetstream::Context, name: &str) {
    support::drop_bucket(js, &format!("DURABLE_{name}")).await;
    support::drop_stream(js, &format!("DURABLE_{name}_AUDIT")).await;
}

fn tuple_map() -> HashMap<(u8, u8), u8> {
    HashMap::from([((1, 2), 3)])
}

#[tokio::test]
async fn a_state_that_does_not_serialize_fails_the_start() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("badstate");
    let store = Checkpoints::<MapState>::open_in(&js, &name).await.unwrap();
    assert!(matches!(
        store.start("wf", MapState { map: tuple_map() }).await,
        Err(Error::Encoding(_))
    ));
    assert!(store.load("wf").await.unwrap().is_none());
    cleanup(&js, store.audit().name()).await;
}

#[tokio::test]
async fn an_event_that_does_not_serialize_fails_a_start_and_a_finish() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("badevent");
    let store = Checkpoints::<Plain>::open_in(&js, &name).await.unwrap();

    assert!(matches!(
        store
            .start("wf", Plain { n: 0 })
            .emit("bad", &tuple_map())
            .await,
        Err(Error::Encoding(_))
    ));
    assert!(store.load("wf").await.unwrap().is_none());

    let wf = store.start("wf", Plain { n: 0 }).await.unwrap();
    assert!(matches!(
        wf.finish().emit("bad", &tuple_map()).await,
        Err(Error::Encoding(_))
    ));
    assert_eq!(store.load("wf").await.unwrap().unwrap().state.n, 0);
    cleanup(&js, store.audit().name()).await;
}

#[tokio::test]
async fn a_failed_publish_is_reported_when_the_audit_stream_is_lost() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("publishlost");
    let store = Checkpoints::<Plain>::open_in(&js, &name).await.unwrap();
    let audit = format!("DURABLE_{}_AUDIT", store.audit().name());

    let mut wf = store.start("wf-2", Plain { n: 0 }).await.unwrap();
    support::drop_stream(&js, &audit).await;

    wf.state.n = 1;
    assert!(matches!(
        wf.advance().emit("advanced", &0u8).await,
        Err(Error::Nats { .. })
    ));
    assert!(matches!(
        wf.finish().emit("finished", &0u8).await,
        Err(Error::Nats { .. })
    ));
    assert!(matches!(
        store
            .start("wf-3", Plain { n: 0 })
            .emit("started", &0u8)
            .await,
        Err(Error::Nats { .. })
    ));

    cleanup(&js, store.audit().name()).await;
}
