//! Inputs a workflow applied, recorded with the step that applied them, against a real JetStream.

mod support;

use async_nats::jetstream;
use nats_durable::{Checkpoints, Error, State, Workflow};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Tally {
    total: u32,
}

impl State for Tally {
    const NAME: &'static str = "tally";
    const VERSION: u32 = 1;
}

struct Fixture {
    store: Checkpoints<Tally>,
    js: jetstream::Context,
    bucket: String,
}

impl Fixture {
    async fn new(tag: &str) -> Option<Self> {
        let js = support::context().await?;
        let name = support::unique(tag);
        let store = Checkpoints::open_in(&js, &name).await.unwrap();
        Some(Self {
            store,
            js,
            bucket: format!("DURABLE_{name}_tally"),
        })
    }

    async fn drop(self) {
        support::drop_bucket(&self.js, &self.bucket).await;
        support::drop_stream(
            &self.js,
            &format!("DURABLE_{}_AUDIT", self.store.audit().name()),
        )
        .await;
    }
}

/// Count `input` once: the way a handler applies a delivery that may come again, or come to
/// two handlers at once.
async fn count_once(store: &Checkpoints<Tally>, id: &str, input: &str) -> bool {
    loop {
        let Some(mut wf) = store.resume(id).await.unwrap() else {
            return false;
        };
        if wf.applied(input) {
            return false;
        }
        wf.state.total += 1;
        match wf.advance().applies(input).await {
            Ok(()) => return true,
            Err(Error::Conflict { .. }) => continue,
            Err(e) => panic!("advance: {e}"),
        }
    }
}

#[tokio::test]
async fn an_input_is_applied_once_however_often_it_is_delivered() {
    let Some(fx) = Fixture::new("inputs_once").await else {
        return;
    };
    fx.store.start("wf-1", Tally { total: 0 }).await.unwrap();

    assert!(count_once(&fx.store, "wf-1", "round:1").await);
    assert!(!count_once(&fx.store, "wf-1", "round:1").await);
    assert!(count_once(&fx.store, "wf-1", "round:2").await);

    let wf = fx.store.resume("wf-1").await.unwrap().unwrap();
    assert_eq!(wf.state.total, 2);
    assert!(wf.applied("round:1") && wf.applied("round:2"));
    assert!(!wf.applied("round:3"));
    fx.drop().await;
}

#[tokio::test]
async fn two_handlers_of_one_input_count_it_once() {
    let Some(fx) = Fixture::new("inputs_race").await else {
        return;
    };
    fx.store.start("wf-1", Tally { total: 0 }).await.unwrap();

    let mut first: Workflow<Tally> = fx.store.resume("wf-1").await.unwrap().unwrap();
    let mut second: Workflow<Tally> = fx.store.resume("wf-1").await.unwrap().unwrap();
    assert!(!first.applied("complete") && !second.applied("complete"));
    first.state.total += 1;
    second.state.total += 1;
    first.advance().applies("complete").await.unwrap();
    assert!(matches!(
        second.advance().applies("complete").await,
        Err(Error::Conflict { .. })
    ));
    assert!(!count_once(&fx.store, "wf-1", "complete").await);

    let (a, b) = tokio::join!(
        count_once(&fx.store, "wf-1", "failed"),
        count_once(&fx.store, "wf-1", "failed"),
    );
    assert!(a ^ b, "exactly one handler applies the input");
    assert_eq!(fx.store.load("wf-1").await.unwrap().unwrap().state.total, 2);
    fx.drop().await;
}

#[tokio::test]
async fn a_start_records_its_input_and_a_conflicted_step_records_none() {
    let Some(fx) = Fixture::new("inputs_start").await else {
        return;
    };
    let started = fx
        .store
        .start("wf-1", Tally { total: 1 })
        .applies("admitted")
        .await
        .unwrap();
    assert!(started.applied("admitted"));

    let mut stale = fx.store.resume("wf-1").await.unwrap().unwrap();
    let mut current = fx.store.resume("wf-1").await.unwrap().unwrap();
    current.advance().await.unwrap();
    assert!(matches!(
        stale.advance().applies("late").await,
        Err(Error::Conflict { .. })
    ));
    assert!(!stale.applied("late"));

    let resumed = fx.store.resume("wf-1").await.unwrap().unwrap();
    assert!(resumed.applied("admitted"));
    assert!(!resumed.applied("late"));
    fx.drop().await;
}

#[tokio::test]
async fn a_checkpoint_written_before_inputs_were_kept_reads_with_none_applied() {
    let Some(fx) = Fixture::new("inputs_old").await else {
        return;
    };
    let kv = fx.js.get_key_value(&fx.bucket).await.unwrap();
    kv.put(
        "wf-1",
        r#"{"v":1,"state":{"total":4}}"#.as_bytes().to_vec().into(),
    )
    .await
    .unwrap();

    let mut wf = fx.store.resume("wf-1").await.unwrap().unwrap();
    assert_eq!(wf.state.total, 4);
    assert!(!wf.applied("round:1"));
    wf.advance().applies("round:1").await.unwrap();
    assert!(
        fx.store
            .resume("wf-1")
            .await
            .unwrap()
            .unwrap()
            .applied("round:1")
    );
    fx.drop().await;
}

#[tokio::test]
async fn a_lost_write_says_whether_the_workflow_moved_on_or_finished() {
    let Some(fx) = Fixture::new("inputs_lost").await else {
        return;
    };
    fx.store.start("wf-1", Tally { total: 0 }).await.unwrap();

    let mut stale = fx.store.resume("wf-1").await.unwrap().unwrap();
    let mut current = fx.store.resume("wf-1").await.unwrap().unwrap();
    current.state.total = 1;
    current.advance().await.unwrap();
    match stale.advance().await {
        Err(Error::Conflict { revision }) => assert_eq!(revision, current.revision()),
        other => panic!("expected a conflict at the current revision, got {other:?}"),
    }

    let mut late = fx.store.resume("wf-1").await.unwrap().unwrap();
    current.finish().await.unwrap();
    assert!(matches!(late.advance().await, Err(Error::Finished)));
    assert!(matches!(late.finish().await, Err(Error::Finished)));
    fx.drop().await;
}
