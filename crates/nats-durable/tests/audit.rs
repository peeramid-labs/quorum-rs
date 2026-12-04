//! The audit stream and the Postgres sink against a real JetStream (and Postgres when
//! `QUORUM_TEST_DATABASE_URL` names one the test may create schemas in).

mod support;

use async_nats::jetstream;
use nats_durable::{Checkpoints, State};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize, Deserialize)]
struct Step {
    n: u32,
}

impl State for Step {
    const NAME: &'static str = "steps";
    const VERSION: u32 = 1;
}

async fn store(tag: &str) -> Option<(Checkpoints<Step>, jetstream::Context)> {
    let js = support::context().await?;
    let store = Checkpoints::open_in(&js, &support::unique(tag))
        .await
        .unwrap();
    Some((store, js))
}

async fn drop_all(store: &Checkpoints<Step>, js: &jetstream::Context) {
    let name = store.audit().name();
    support::drop_bucket(js, &format!("DURABLE_{name}")).await;
    support::drop_stream(js, &format!("DURABLE_{name}_AUDIT")).await;
}

#[tokio::test]
async fn an_event_is_kept_until_a_reader_takes_it() {
    let Some((store, js)) = store("audit").await else {
        return;
    };
    assert!(store.audit().name().ends_with("_steps"));
    let reader = store.audit().reader("check").await.unwrap();
    let mut wf = store
        .start("wf-1", Step { n: 1 })
        .emit("started", &json!({}))
        .await
        .unwrap();
    wf.state.n = 2;
    wf.advance().emit_state("advanced").await.unwrap();

    assert_eq!(store.audit().waiting().await.unwrap(), 2);
    let batch = reader.next_batch(10).await.unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].event.workflow, "wf-1");
    assert_eq!(batch[1].event.data, json!({ "n": 2 }));
    for item in batch {
        item.ack().await.unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(store.audit().waiting().await.unwrap(), 0);
    drop_all(&store, &js).await;
}

#[tokio::test]
async fn a_naked_event_is_redelivered_and_a_termed_one_is_dropped() {
    let Some((store, js)) = store("nak").await else {
        return;
    };
    let options = nats_durable::ReaderOptions {
        ack_wait: Some(std::time::Duration::from_millis(100)),
        ..Default::default()
    };
    let reader = store.audit().reader_with("check", &options).await.unwrap();
    store
        .start("wf-nak", Step { n: 1 })
        .emit("a", &json!({}))
        .await
        .unwrap();

    let batch = reader
        .next_batch_with(10, std::time::Duration::from_millis(500), Some(1_000_000))
        .await
        .unwrap();
    assert_eq!(batch.len(), 1);
    batch[0]
        .nak(Some(std::time::Duration::from_millis(100)))
        .await
        .unwrap();

    let again = reader
        .next_batch_with(10, std::time::Duration::from_secs(1), None)
        .await
        .unwrap();
    assert_eq!(again.len(), 1);
    again[0].term().await.unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(reader.next_batch(10).await.unwrap().is_empty());
    drop_all(&store, &js).await;
}

async fn max_deliver(js: &jetstream::Context, stream: &str, durable: &str) -> i64 {
    let mut consumer: jetstream::consumer::PullConsumer = js
        .get_stream(stream)
        .await
        .unwrap()
        .get_consumer(durable)
        .await
        .unwrap();
    consumer.info().await.unwrap().config.max_deliver
}

#[tokio::test]
async fn options_given_for_an_existing_reader_take_effect_and_a_plain_open_keeps_them() {
    let Some((store, js)) = store("readeropts").await else {
        return;
    };
    let stream = format!("DURABLE_{}_AUDIT", store.audit().name());
    let at = |n| nats_durable::ReaderOptions {
        max_deliver: Some(n),
        ..Default::default()
    };
    store.audit().reader_with("check", &at(5)).await.unwrap();
    store.audit().reader_with("check", &at(2)).await.unwrap();
    assert_eq!(max_deliver(&js, &stream, "check").await, 2);
    store.audit().reader("check").await.unwrap();
    assert_eq!(max_deliver(&js, &stream, "check").await, 2);

    let timers = store.timers().await.unwrap().clone();
    let tstream = format!("DURABLE_{}_TIMERS", store.audit().name());
    timers.reader_with("workers", &at(5)).await.unwrap();
    timers.reader_with("workers", &at(3)).await.unwrap();
    assert_eq!(max_deliver(&js, &tstream, "workers").await, 3);
    timers.reader("workers").await.unwrap();
    assert_eq!(max_deliver(&js, &tstream, "workers").await, 3);

    support::drop_stream(&js, &tstream).await;
    drop_all(&store, &js).await;
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    use nats_durable::{Event, PgSink};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    async fn pool() -> Option<(sqlx::PgPool, sqlx::PgPool, String)> {
        let url = std::env::var("QUORUM_TEST_DATABASE_URL").ok()?;
        let options: PgConnectOptions = url.parse().unwrap();
        let schema = support::unique("pg");
        let admin = sqlx::PgPool::connect_with(options.clone()).await.unwrap();
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await
            .unwrap();
        Some((pool, admin, schema))
    }

    #[tokio::test]
    async fn the_sink_copies_each_event_once_and_only_then_lets_nats_drop_it() {
        let Some((store, js)) = store("sink").await else {
            return;
        };
        let Some((pool, admin, schema)) = pool().await else {
            eprintln!("QUORUM_TEST_DATABASE_URL unset; skipping");
            return;
        };
        let sink = PgSink::open(store.audit(), pool.clone(), "pg")
            .await
            .unwrap();
        let mut wf = store
            .start("wf-9", Step { n: 1 })
            .emit_state("started")
            .await
            .unwrap();
        for n in 2..=3 {
            wf.state.n = n;
            wf.advance().emit_state("advanced").await.unwrap();
        }
        let last = wf.revision();
        wf.finish().emit("finished", &()).await.unwrap();

        assert_eq!(sink.drain(100).await.unwrap(), 4);
        assert_eq!(sink.drain(100).await.unwrap(), 0);
        let rows: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT workflow, revision, kind FROM durable_events ORDER BY revision, kind",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3], ("wf-9".into(), last as i64 + 1, "finished".into()));
        let source: String = sqlx::query_scalar("SELECT DISTINCT source FROM durable_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(source, store.audit().name());

        let again = Event::new("wf-9", rows[1].1 as u64, "advanced", json!({ "n": 2 }));
        sink.write(&[again]).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM durable_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 4, "an event delivered again is no second row");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(store.audit().waiting().await.unwrap(), 0);

        drop_all(&store, &js).await;
        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_sink_versions_its_schema_and_rejects_an_overflowing_revision() {
        let Some((store, js)) = store("schemavers").await else {
            return;
        };
        let Some((pool, admin, schema)) = pool().await else {
            eprintln!("QUORUM_TEST_DATABASE_URL unset; skipping");
            return;
        };
        let sink = PgSink::open(store.audit(), pool.clone(), "pg")
            .await
            .unwrap();

        let version: i32 = sqlx::query_scalar("SELECT version FROM durable_schema_version")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, 1);

        let overflow = Event::new("wf", u64::MAX, "started", json!({}));
        assert!(matches!(
            sink.write(&[overflow]).await,
            Err(nats_durable::Error::PostgresRevision(u64::MAX))
        ));

        drop_all(&store, &js).await;
        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sinks_opening_at_once_migrate_the_schema_once() {
        let Some((store, js)) = store("schemarace").await else {
            return;
        };
        let Some((pool, admin, schema)) = pool().await else {
            eprintln!("QUORUM_TEST_DATABASE_URL unset; skipping");
            return;
        };
        for round in 0..5 {
            sqlx::query("DROP TABLE IF EXISTS durable_events, durable_schema_version")
                .execute(&pool)
                .await
                .unwrap();
            let opens = (0..8).map(|i| {
                let (audit, pool) = (store.audit().clone(), pool.clone());
                tokio::spawn(async move {
                    PgSink::open(&audit, pool, &format!("pg{round}x{i}"))
                        .await
                        .map(|_| ())
                })
            });
            for open in futures::future::join_all(opens).await {
                open.unwrap().unwrap();
            }
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM durable_schema_version")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(rows, 1);
        }

        drop_all(&store, &js).await;
        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
    }
}
