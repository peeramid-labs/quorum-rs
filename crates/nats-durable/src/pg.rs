use crate::{Audit, Error, Event, Reader};

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS durable_events (
    source    text        NOT NULL,
    workflow  text        NOT NULL,
    revision  bigint      NOT NULL,
    kind      text        NOT NULL,
    at        timestamptz NOT NULL,
    data      jsonb       NOT NULL,
    PRIMARY KEY (source, workflow, revision, kind)
)";

/// Copies an audit log into the `durable_events` table. Each batch is written in one
/// transaction and acknowledged after it commits; an event delivered again is not a second row.
pub struct PgSink {
    pool: sqlx::PgPool,
    reader: Reader,
    source: String,
}

impl PgSink {
    /// A sink reading `audit` as the durable reader `name`, creating its table if needed.
    pub async fn open(audit: &Audit, pool: sqlx::PgPool, name: &str) -> Result<Self, Error> {
        sqlx::query(SCHEMA).execute(&pool).await?;
        Ok(Self {
            reader: audit.reader(name).await?,
            pool,
            source: audit.name().to_string(),
        })
    }

    /// Copy what is waiting, up to `max` events; how many were copied.
    pub async fn drain(&self, max: usize) -> Result<usize, Error> {
        let batch = self.reader.next_batch(max).await?;
        if batch.is_empty() {
            return Ok(0);
        }
        let events: Vec<Event> = batch.iter().map(|d| d.event.clone()).collect();
        self.write(&events).await?;
        for delivered in &batch {
            delivered.ack().await?;
        }
        Ok(batch.len())
    }

    /// Write `events` in one transaction; an event already copied is left as it is.
    pub async fn write(&self, events: &[Event]) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        for e in events {
            sqlx::query(
                "INSERT INTO durable_events (source, workflow, revision, kind, at, data)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (source, workflow, revision, kind) DO NOTHING",
            )
            .bind(&self.source)
            .bind(&e.workflow)
            .bind(i64::try_from(e.revision).unwrap_or(i64::MAX))
            .bind(&e.kind)
            .bind(e.at)
            .bind(&e.data)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
