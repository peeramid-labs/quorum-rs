//! The checkpoint store and workflow handles against a real JetStream.

mod support;

use std::collections::HashMap;

use async_nats::jetstream;
use nats_durable::{Checkpoints, Delivered, Error, Event, Lifecycle, State};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Counter {
    step: u32,
    note: String,
}

impl State for Counter {
    const NAME: &'static str = "counter";
    const VERSION: u32 = 2;

    /// Version 1 had no note.
    fn migrate(from: u32, raw: serde_json::Value) -> Result<Self, Error> {
        match from {
            1 => Ok(Counter {
                step: raw["step"].as_u64().unwrap_or(0) as u32,
                note: String::new(),
            }),
            v => Err(Error::Version(v)),
        }
    }
}

fn counter(step: u32) -> Counter {
    Counter {
        step,
        note: String::new(),
    }
}

struct Fixture {
    store: Checkpoints<Counter>,
    js: jetstream::Context,
    bucket: String,
    namespace: String,
}

impl Fixture {
    async fn new(tag: &str) -> Option<Self> {
        let js = support::context().await?;
        let name = support::unique(tag);
        let store = Checkpoints::open_in(&js, &name).await.unwrap();
        Some(Self {
            store,
            js,
            bucket: format!("DURABLE_{name}_counter"),
            namespace: name,
        })
    }

    /// What a writer leaves when it stops after its checkpoint and before its publish.
    async fn written_unpublished(&self, key: &str, body: &str) -> u64 {
        let kv = self.js.get_key_value(&self.bucket).await.unwrap();
        kv.put(key, body.as_bytes().to_vec().into()).await.unwrap()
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

fn kinds(batch: &[Delivered]) -> Vec<(u64, String)> {
    batch
        .iter()
        .map(|d| (d.event.revision, d.event.kind.clone()))
        .collect()
}

const ADVANCED_UNPUBLISHED: &str = r#"{"v":2,"state":{"step":3,"note":""},"events":[{"kind":"advanced","at":"2026-11-29T00:00:00Z","data":{"step":3}}]}"#;
const FINISHED_UNREMOVED: &str = r#"{"v":2,"state":null,"events":[{"kind":"finished","at":"2026-11-29T00:00:00Z","data":{}}],"done":true}"#;

#[tokio::test]
async fn a_workflow_starts_once_and_a_handle_taken_over_writes_nothing() {
    let Some(fx) = Fixture::new("advance").await else {
        return;
    };
    let mut first = fx.store.start("wf-1", counter(1)).await.unwrap();
    assert_eq!(first.id(), "wf-1");
    assert!(matches!(
        fx.store.start("wf-1", counter(1)).await,
        Err(Error::Exists)
    ));
    let loaded = fx.store.load("wf-1").await.unwrap().unwrap();
    assert_eq!(
        (loaded.state, loaded.revision),
        (counter(1), first.revision())
    );

    let mut second = fx.store.resume("wf-1").await.unwrap().unwrap();
    second.state.step = 2;
    second.advance().await.unwrap();
    assert!(second.revision() > first.revision());

    first.state.step = 99;
    assert!(matches!(first.advance().await, Err(Error::Conflict { .. })));
    assert!(matches!(first.finish().await, Err(Error::Conflict { .. })));
    assert_eq!(
        fx.store.load("wf-1").await.unwrap().unwrap().state,
        counter(2)
    );
    fx.drop().await;
}

#[tokio::test]
async fn a_finished_workflow_leaves_no_message_and_its_id_can_start_again() {
    let Some(fx) = Fixture::new("finish").await else {
        return;
    };
    let wf = fx.store.start("wf-2", counter(1)).await.unwrap();
    wf.finish().await.unwrap();
    assert!(fx.store.load("wf-2").await.unwrap().is_none());
    assert_eq!(fx.store.stored().await.unwrap(), 0);
    fx.store.start("wf-2", counter(1)).await.unwrap();
    fx.drop().await;
}

#[tokio::test]
async fn only_the_current_state_is_kept_however_many_steps_ran() {
    let Some(fx) = Fixture::new("compact").await else {
        return;
    };
    let mut wf = fx.store.start("wf-3", counter(0)).await.unwrap();
    for step in 1..=20 {
        wf.state.step = step;
        wf.advance().await.unwrap();
    }
    assert_eq!(fx.store.stored().await.unwrap(), 1);
    fx.drop().await;
}

#[tokio::test]
async fn an_older_state_version_is_migrated_on_load() {
    let Some(fx) = Fixture::new("migrate").await else {
        return;
    };
    fx.written_unpublished("wf-4", r#"{"v":1,"state":{"step":7}}"#)
        .await;
    assert_eq!(
        fx.store.load("wf-4").await.unwrap().unwrap().state,
        counter(7)
    );
    fx.written_unpublished("wf-5", r#"{"v":9,"state":{}}"#)
        .await;
    assert!(matches!(
        fx.store.load("wf-5").await,
        Err(Error::Version(9))
    ));
    fx.drop().await;
}

#[tokio::test]
async fn an_id_that_is_not_a_plain_key_is_refused() {
    let Some(fx) = Fixture::new("ids").await else {
        return;
    };
    for bad in ["", "a b", "a*", "a>", ".a", "a."] {
        assert!(
            matches!(fx.store.start(bad, counter(0)).await, Err(Error::Id(_))),
            "{bad:?}"
        );
    }
    fx.drop().await;
}

#[tokio::test]
async fn each_step_publishes_its_events_at_the_revision_it_wrote() {
    let Some(fx) = Fixture::new("events").await else {
        return;
    };
    let reader = fx.store.audit().reader("check").await.unwrap();
    let mut wf = fx
        .store
        .start("wf-6", counter(0))
        .emit_state("started")
        .await
        .unwrap();
    let r1 = wf.revision();
    wf.state.step = 1;
    wf.advance()
        .emit("advanced", &json!({ "step": 1 }))
        .emit_state("state")
        .await
        .unwrap();
    let r2 = wf.revision();
    wf.finish().emit("finished", &()).await.unwrap();

    let batch = reader.next_batch(10).await.unwrap();
    assert_eq!(
        kinds(&batch),
        vec![
            (r1, "started".into()),
            (r2, "advanced".into()),
            (r2, "state".into()),
            (r2 + 1, "finished".into()),
        ]
    );
    assert_eq!(batch[0].event.data, json!({ "step": 0, "note": "" }));
    assert_eq!(batch[1].event.data["step"], 1);
    assert_eq!(batch[2].event.data, json!({ "step": 1, "note": "" }));
    assert_eq!(fx.store.stored().await.unwrap(), 0);
    fx.drop().await;
}

#[tokio::test]
async fn an_event_that_does_not_serialize_fails_the_step_and_writes_nothing() {
    let Some(fx) = Fixture::new("badevent").await else {
        return;
    };
    let mut wf = fx.store.start("wf-12", counter(0)).await.unwrap();
    let before = wf.revision();
    let tuple_keys: HashMap<(u8, u8), u8> = HashMap::from([((1, 2), 3)]);
    wf.state.step = 1;
    assert!(matches!(
        wf.advance().emit("bad", &tuple_keys).await,
        Err(Error::Encoding(_))
    ));
    assert_eq!(wf.revision(), before);
    assert_eq!(
        fx.store.load("wf-12").await.unwrap().unwrap().state,
        counter(0)
    );
    fx.drop().await;
}

#[tokio::test]
async fn resume_publishes_what_the_last_writer_did_not_and_a_repeat_within_the_window_is_dropped() {
    let Some(fx) = Fixture::new("crash").await else {
        return;
    };
    let reader = fx.store.audit().reader("check").await.unwrap();
    let rev = fx.written_unpublished("wf-7", ADVANCED_UNPUBLISHED).await;
    let wf = fx.store.resume("wf-7").await.unwrap().unwrap();
    assert_eq!((wf.revision(), wf.state), (rev, counter(3)));
    fx.store.resume("wf-7").await.unwrap();
    let batch = reader.next_batch(10).await.unwrap();
    assert_eq!(kinds(&batch), vec![(rev, "advanced".into())]);
    assert_eq!(
        batch[0].event,
        Event {
            workflow: "wf-7".into(),
            revision: rev,
            kind: "advanced".into(),
            at: "2026-11-29T00:00:00Z".parse().unwrap(),
            data: json!({ "step": 3 }),
        }
    );
    fx.drop().await;
}

#[tokio::test]
async fn a_finish_that_stopped_before_removal_is_completed_by_resume_or_start() {
    let Some(fx) = Fixture::new("halfdone").await else {
        return;
    };
    let reader = fx.store.audit().reader("check").await.unwrap();
    let rev = fx.written_unpublished("wf-8", FINISHED_UNREMOVED).await;
    assert!(fx.store.resume("wf-8").await.unwrap().is_none());
    assert_eq!(
        kinds(&reader.next_batch(10).await.unwrap()),
        vec![(rev, "finished".into())]
    );
    assert_eq!(fx.store.stored().await.unwrap(), 0);

    let rev = fx.written_unpublished("wf-8", FINISHED_UNREMOVED).await;
    let wf = fx.store.start("wf-8", counter(5)).await.unwrap();
    assert_eq!(
        kinds(&reader.next_batch(10).await.unwrap()),
        vec![(rev, "finished".into())]
    );
    let loaded = fx.store.load("wf-8").await.unwrap().unwrap();
    assert_eq!((loaded.state, loaded.revision), (counter(5), wf.revision()));
    fx.drop().await;
}

#[tokio::test]
async fn load_publishes_nothing_and_leaves_an_unremoved_finish_in_place() {
    let Some(fx) = Fixture::new("readonly").await else {
        return;
    };
    let reader = fx.store.audit().reader("check").await.unwrap();
    fx.written_unpublished("wf-10", ADVANCED_UNPUBLISHED).await;
    fx.written_unpublished("wf-11", FINISHED_UNREMOVED).await;
    assert_eq!(
        fx.store.load("wf-10").await.unwrap().unwrap().state,
        counter(3)
    );
    assert!(fx.store.load("wf-11").await.unwrap().is_none());
    assert!(reader.next_batch(10).await.unwrap().is_empty());
    assert_eq!(fx.store.stored().await.unwrap(), 2);
    fx.drop().await;
}

#[tokio::test]
async fn an_idempotency_key_holds_across_a_resume_and_changes_once_the_step_is_stored() {
    let Some(fx) = Fixture::new("idem").await else {
        return;
    };
    let mut wf = fx.store.start("wf-13", counter(0)).await.unwrap();
    let charge = wf.idempotency_key("charge");
    assert_eq!(
        charge,
        format!("{}:wf-13:{}:charge", fx.store.audit().name(), wf.revision())
    );
    assert_ne!(wf.idempotency_key("refund"), charge);

    let resumed = fx.store.resume("wf-13").await.unwrap().unwrap();
    assert_eq!(resumed.idempotency_key("charge"), charge);

    wf.state.step = 1;
    wf.advance().await.unwrap();
    assert_ne!(wf.idempotency_key("charge"), charge);
    fx.drop().await;
}

#[tokio::test]
async fn lifecycle_kinds_and_domain_kinds_go_out_under_their_names() {
    let Some(fx) = Fixture::new("kinds").await else {
        return;
    };
    let reader = fx.store.audit().reader("check").await.unwrap();
    let mut wf = fx
        .store
        .start("wf-14", counter(0))
        .emit_state(Lifecycle::Started)
        .await
        .unwrap();
    wf.state.step = 1;
    wf.advance()
        .emit_state(Lifecycle::Advanced)
        .emit("hypothesis_rejected", &json!({ "reason": "contradicted" }))
        .await
        .unwrap();
    wf.finish().emit(Lifecycle::Finished, &()).await.unwrap();
    let batch = reader.next_batch(10).await.unwrap();
    assert_eq!(
        batch
            .iter()
            .map(|d| d.event.kind.as_str())
            .collect::<Vec<_>>(),
        ["started", "advanced", "hypothesis_rejected", "finished"]
    );
    fx.drop().await;
}

#[tokio::test]
async fn an_older_state_version_is_migrated_on_resume_and_then_writable() {
    let Some(fx) = Fixture::new("migrateresume").await else {
        return;
    };
    let rev = fx
        .written_unpublished("wf-15", r#"{"v":1,"state":{"step":7}}"#)
        .await;
    let mut wf = fx.store.resume("wf-15").await.unwrap().unwrap();
    assert_eq!(wf.revision(), rev);
    assert_eq!(&wf.state, &counter(7));
    wf.state.step = 8;
    wf.advance().emit_state("advanced").await.unwrap();
    assert_eq!(
        fx.store.load("wf-15").await.unwrap().unwrap().state,
        counter(8)
    );
    fx.drop().await;
}

#[tokio::test]
async fn opening_the_same_store_again_shares_its_bucket() {
    let Some(fx) = Fixture::new("reopen").await else {
        return;
    };
    let again = Checkpoints::<Counter>::open_in(&fx.js, &fx.namespace)
        .await
        .unwrap();
    let wf = again.start("wf-16", counter(1)).await.unwrap();
    assert_eq!(
        fx.store.load("wf-16").await.unwrap().unwrap().state,
        counter(1)
    );
    assert_eq!(fx.store.stored().await.unwrap(), 1);
    drop(wf);
    fx.drop().await;
}

#[tokio::test]
async fn a_nats_failure_is_reported_when_the_bucket_is_lost() {
    let Some(fx) = Fixture::new("bucketlost").await else {
        return;
    };
    let mut wf = fx.store.start("wf-17", counter(1)).await.unwrap();
    support::Faults::new(&fx.js, fx.store.audit().name())
        .drop_bucket()
        .await;

    assert!(matches!(
        fx.store.start("wf-18", counter(1)).await,
        Err(Error::Nats { .. })
    ));
    wf.state.step = 2;
    assert!(matches!(wf.advance().await, Err(Error::Nats { .. })));
    fx.drop().await;
}

#[tokio::test]
async fn history_and_load_revision_read_past_checkpoints() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("history");
    let store = Checkpoints::<Counter>::open_in_with_history(&js, &name, 5)
        .await
        .unwrap();
    assert_eq!(store.keeps(), 5);
    let mut wf = store.start("wf-h", counter(0)).await.unwrap();
    let first = wf.revision();
    for step in 1..=3 {
        wf.state.step = step;
        wf.advance().await.unwrap();
    }
    let last = wf.revision();

    let all = store.history("wf-h").await.unwrap();
    assert_eq!(
        all.iter().map(|c| c.state.step).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(all[0].revision, first);
    assert_eq!(all[3].revision, last);
    assert_eq!(
        store
            .load_revision("wf-h", all[1].revision)
            .await
            .unwrap()
            .unwrap()
            .state,
        counter(1)
    );
    assert!(store.load_revision("wf-h", 99_999).await.unwrap().is_none());

    support::drop_bucket(&js, &format!("DURABLE_{}", store.audit().name())).await;
    support::drop_stream(&js, &format!("DURABLE_{}_AUDIT", store.audit().name())).await;
}
