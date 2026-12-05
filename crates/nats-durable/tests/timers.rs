//! Timers set by workflow steps, against a real JetStream with message schedules (NATS 2.12+).

mod support;

use std::time::Duration;

use async_nats::jetstream;
use chrono::{DateTime, SubsecRound, Utc};
use nats_durable::{Checkpoints, Error, State, Timers, Wake, WakeReader};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Nap {
    naps: u32,
}

impl State for Nap {
    const NAME: &'static str = "naps";
    const VERSION: u32 = 1;
}

struct Fixture {
    js: jetstream::Context,
    store: Checkpoints<Nap>,
    timers: Timers,
    reader: WakeReader,
}

impl Fixture {
    async fn new(tag: &str) -> Option<Self> {
        let js = support::context().await?;
        let store = Checkpoints::open_in(&js, &support::unique(tag))
            .await
            .unwrap();
        let timers = store.timers().await.unwrap().clone();
        let reader = timers.reader("workers").await.unwrap();
        Some(Self {
            js,
            store,
            timers,
            reader,
        })
    }

    async fn due_within(&self, wait: Duration) -> Vec<Wake> {
        let until = tokio::time::Instant::now() + wait;
        let mut woken = Vec::new();
        while tokio::time::Instant::now() < until {
            for due in self.reader.next_batch(10).await.unwrap() {
                due.ack().await.unwrap();
                woken.push(due.wake);
            }
        }
        woken
    }

    async fn drop(self) {
        let name = self.store.audit().name().to_string();
        support::drop_bucket(&self.js, &format!("DURABLE_{name}")).await;
        for suffix in ["AUDIT", "TIMERS"] {
            support::drop_stream(&self.js, &format!("DURABLE_{name}_{suffix}")).await;
        }
    }
}

fn in_secs(secs: i64) -> DateTime<Utc> {
    (Utc::now() + chrono::Duration::seconds(secs)).trunc_subsecs(0)
}

#[tokio::test]
async fn a_timer_set_by_a_step_is_held_until_due_then_delivered_once() {
    let Some(fx) = Fixture::new("fire").await else {
        return;
    };
    let at = in_secs(2);
    let wf = fx
        .store
        .start("room-1", Nap { naps: 0 })
        .wake_at("deadline", at)
        .await
        .unwrap();
    assert_eq!(wf.timers().get("deadline"), Some(&at));
    assert_eq!(fx.timers.pending().await.unwrap(), 1);
    assert!(fx.reader.next_batch(10).await.unwrap().is_empty());

    let woken = fx.due_within(Duration::from_secs(5)).await;
    assert_eq!(
        woken,
        vec![Wake {
            workflow: "room-1".into(),
            timer: "deadline".into(),
            at,
        }]
    );
    assert_eq!(fx.timers.pending().await.unwrap(), 0);
    fx.drop().await;
}

#[tokio::test]
async fn a_wake_is_taken_once_its_handling_step_is_stored() {
    let Some(fx) = Fixture::new("once").await else {
        return;
    };
    let at = in_secs(1);
    fx.store
        .start("room-2", Nap { naps: 0 })
        .wake_at("nudge", at)
        .await
        .unwrap();
    let wake = fx.due_within(Duration::from_secs(4)).await.remove(0);

    let mut first = fx.store.wake(&wake).await.unwrap().unwrap();
    assert!(first.timers().is_empty());
    let mut again = fx.store.wake(&wake).await.unwrap().unwrap();
    first.state.naps += 1;
    first.advance().emit_state("napped").await.unwrap();

    assert!(fx.store.wake(&wake).await.unwrap().is_none());
    again.state.naps += 1;
    assert!(matches!(again.advance().await, Err(Error::Conflict { .. })));
    assert_eq!(
        fx.store.load("room-2").await.unwrap().unwrap().state,
        Nap { naps: 1 }
    );
    fx.drop().await;
}

#[tokio::test]
async fn setting_a_timer_again_moves_it_and_the_old_time_is_not_taken() {
    let Some(fx) = Fixture::new("move").await else {
        return;
    };
    let later = in_secs(600);
    let mut wf = fx
        .store
        .start("room-3", Nap { naps: 0 })
        .wake_at("nudge", later)
        .await
        .unwrap();
    let sooner = in_secs(2);
    wf.advance().wake_at("nudge", sooner).await.unwrap();
    assert_eq!(fx.timers.pending().await.unwrap(), 1);
    let woken = fx.due_within(Duration::from_secs(5)).await;
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].at, sooner);
    let stale = Wake {
        at: later,
        ..woken[0].clone()
    };
    assert!(fx.store.wake(&stale).await.unwrap().is_none());
    fx.drop().await;
}

#[tokio::test]
async fn cancelled_and_finished_timers_never_fire_and_other_workflows_keep_theirs() {
    let Some(fx) = Fixture::new("cancel").await else {
        return;
    };
    let a = fx
        .store
        .start("a", Nap { naps: 0 })
        .wake_at("one", in_secs(2))
        .wake_at("two", in_secs(2))
        .await
        .unwrap();
    fx.store
        .start("a.b", Nap { naps: 0 })
        .wake_at("one", in_secs(2))
        .await
        .unwrap();
    let mut c = fx
        .store
        .start("c", Nap { naps: 0 })
        .wake_at("one", in_secs(2))
        .await
        .unwrap();
    a.finish().await.unwrap();
    c.advance().cancel_wake("one").await.unwrap();
    assert!(c.timers().is_empty());

    let woken = fx.due_within(Duration::from_secs(5)).await;
    assert_eq!(
        woken
            .iter()
            .map(|w| (w.workflow.as_str(), w.timer.as_str()))
            .collect::<Vec<_>>(),
        [("a.b", "one")]
    );
    fx.drop().await;
}

#[tokio::test]
async fn a_timer_whose_step_was_stored_but_not_scheduled_is_scheduled_by_resume() {
    let Some(fx) = Fixture::new("crash").await else {
        return;
    };
    let at = in_secs(2);
    let body = serde_json::json!({
        "v": 1,
        "state": { "naps": 0 },
        "timers": [{ "set": { "timer": "deadline", "at": at } }],
        "armed": { "deadline": at },
    });
    let kv = fx
        .js
        .get_key_value(format!("DURABLE_{}", fx.store.audit().name()))
        .await
        .unwrap();
    kv.put("room-4", serde_json::to_vec(&body).unwrap().into())
        .await
        .unwrap();
    assert_eq!(fx.timers.pending().await.unwrap(), 0);

    fx.store.resume("room-4").await.unwrap().unwrap();
    assert_eq!(fx.timers.pending().await.unwrap(), 1);
    let woken = fx.due_within(Duration::from_secs(5)).await;
    assert_eq!(woken.len(), 1);
    assert!(fx.store.wake(&woken[0]).await.unwrap().is_some());
    fx.drop().await;
}

#[tokio::test]
async fn a_step_with_a_bad_timer_name_writes_nothing() {
    let Some(fx) = Fixture::new("badname").await else {
        return;
    };
    let mut wf = fx.store.start("room-5", Nap { naps: 0 }).await.unwrap();
    let before = wf.revision();
    assert!(matches!(
        wf.advance().wake_at("a.b", in_secs(60)).await,
        Err(Error::Id(_))
    ));
    assert_eq!(wf.revision(), before);
    assert_eq!(fx.timers.pending().await.unwrap(), 0);
    fx.drop().await;
}

#[tokio::test]
async fn a_fired_and_handled_timer_is_not_re_scheduled_by_resume_or_wake() {
    let Some(fx) = Fixture::new("norearm").await else {
        return;
    };
    let at = in_secs(1);
    fx.store
        .start("room-6", Nap { naps: 0 })
        .wake_at("nudge", at)
        .await
        .unwrap();
    let wake = fx.due_within(Duration::from_secs(4)).await.remove(0);

    let mut wf = fx.store.wake(&wake).await.unwrap().unwrap();
    assert!(wf.timers().is_empty());
    wf.state.naps += 1;
    wf.advance().emit_state("napped").await.unwrap();

    fx.store.resume("room-6").await.unwrap().unwrap();
    assert_eq!(fx.timers.pending().await.unwrap(), 0);
    assert!(fx.reader.next_batch(10).await.unwrap().is_empty());
    fx.drop().await;
}

#[tokio::test]
async fn a_timer_set_for_a_moment_already_past_wakes_the_workflow_now() {
    let Some(fx) = Fixture::new("overdue").await else {
        return;
    };
    let at = in_secs(-5);
    fx.store
        .start("room-o1", Nap { naps: 0 })
        .wake_at("t", at)
        .await
        .unwrap();
    let woken = fx.due_within(Duration::from_secs(2)).await;
    assert_eq!(
        woken,
        vec![Wake {
            workflow: "room-o1".into(),
            timer: "t".into(),
            at,
        }]
    );
    assert!(fx.store.wake(&woken[0]).await.unwrap().is_some());
    fx.drop().await;
}

#[tokio::test]
async fn resume_fires_an_overdue_timer_whose_schedule_was_never_written() {
    let Some(fx) = Fixture::new("lostsched").await else {
        return;
    };
    let at = in_secs(1);
    fx.store
        .start("room-o2", Nap { naps: 0 })
        .wake_at("t", at)
        .await
        .unwrap();
    let stream = fx
        .js
        .get_stream(format!("DURABLE_{}_TIMERS", fx.store.audit().name()))
        .await
        .unwrap();
    stream
        .purge()
        .filter(format!("durable.{}.timers.>", fx.store.audit().name()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(fx.due_within(Duration::from_millis(600)).await.is_empty());

    fx.store.resume("room-o2").await.unwrap().unwrap();
    let woken = fx.due_within(Duration::from_secs(2)).await;
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].at, at);
    fx.drop().await;
}

#[tokio::test]
async fn taking_a_due_wake_does_not_fire_that_timer_again() {
    let Some(fx) = Fixture::new("noecho").await else {
        return;
    };
    fx.store
        .start("room-o3", Nap { naps: 0 })
        .wake_at("t", in_secs(1))
        .await
        .unwrap();
    let wake = fx.due_within(Duration::from_secs(4)).await.remove(0);
    assert!(fx.store.wake(&wake).await.unwrap().is_some());
    assert!(fx.due_within(Duration::from_secs(1)).await.is_empty());
    fx.drop().await;
}

#[tokio::test]
async fn a_wake_for_a_finished_workflow_is_none() {
    let Some(fx) = Fixture::new("finishedwake").await else {
        return;
    };
    let wf = fx.store.start("room-7", Nap { naps: 0 }).await.unwrap();
    wf.finish().await.unwrap();
    let wake = Wake {
        workflow: "room-7".into(),
        timer: "t".into(),
        at: in_secs(0),
    };
    assert!(fx.store.wake(&wake).await.unwrap().is_none());
    fx.drop().await;
}

#[tokio::test]
async fn a_due_wake_can_be_termed_and_a_reader_takes_options() {
    let Some(js) = support::context().await else {
        return;
    };
    let name = support::unique("wakeopts");
    let store = Checkpoints::<Nap>::open_in(&js, &name).await.unwrap();
    let timers = store.timers().await.unwrap().clone();
    let options = nats_durable::ReaderOptions {
        max_ack_pending: Some(10),
        max_deliver: Some(5),
        ..Default::default()
    };
    let reader = timers.reader_with("workers", &options).await.unwrap();

    store
        .start("room-9", Nap { naps: 0 })
        .wake_at("t", in_secs(1))
        .await
        .unwrap();
    let due = reader
        .next_batch_with(10, Duration::from_secs(5), Some(1_000_000))
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    due[0].term().await.unwrap();
    assert!(reader.next_batch(10).await.unwrap().is_empty());

    for suffix in ["AUDIT", "TIMERS"] {
        support::drop_stream(&js, &format!("DURABLE_{name}_naps_{suffix}")).await;
    }
    support::drop_bucket(&js, &format!("DURABLE_{name}_naps")).await;
}

#[tokio::test]
async fn a_timer_is_rounded_up_to_the_second() {
    let Some(fx) = Fixture::new("round").await else {
        return;
    };
    let at = Utc::now() + chrono::Duration::milliseconds(2500);
    let whole = in_secs(4);
    let wf = fx
        .store
        .start("room-8", Nap { naps: 0 })
        .wake_at("t", at)
        .wake_at("u", whole)
        .await
        .unwrap();
    let up = at.trunc_subsecs(0) + chrono::Duration::seconds(1);
    assert_eq!(wf.timers().get("t"), Some(&up));
    assert_eq!(wf.timers().get("u"), Some(&whole));
    fx.drop().await;
}

#[tokio::test]
async fn a_timer_less_than_a_second_ahead_still_wakes_the_workflow() {
    let Some(fx) = Fixture::new("subsec").await else {
        return;
    };
    for i in 0..5 {
        fx.store
            .start(&format!("room-s{i}"), Nap { naps: 0 })
            .wake_at("t", Utc::now() + chrono::Duration::milliseconds(400))
            .await
            .unwrap();
    }
    let woken = fx.due_within(Duration::from_secs(3)).await;
    assert_eq!(woken.len(), 5);
    fx.drop().await;
}
