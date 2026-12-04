use std::time::Duration;

use crate::{Audit, Error, Event, Reader};

/// The `durable_events` schema this crate knows how to migrate.
const SCHEMA_VERSION: i32 = 1;

const EVENTS_TABLE: &str = "CREATE TABLE IF NOT EXISTS durable_events (
    source    text        NOT NULL,
    workflow  text        NOT NULL,
    revision  bigint      NOT NULL,
    kind      text        NOT NULL,
    at        timestamptz NOT NULL,
    data      jsonb       NOT NULL,
    PRIMARY KEY (source, workflow, revision, kind)
)";

const SCHEMA_TABLE: &str = "CREATE TABLE IF NOT EXISTS durable_schema_version (
    singleton boolean PRIMARY KEY DEFAULT true,
    version   integer NOT NULL,
    CHECK (singleton)
)";

/// How long `drain` waits for events before answering with what it has.
const WAIT: Duration = Duration::from_millis(500);

/// A transient database write is retried this many times before the error surfaces.
const WRITE_RETRIES: u32 = 3;

/// Copies an audit log into the `durable_events` table. Each batch is written in one
/// transaction and acknowledged after it commits; an event delivered again is not a second row.
pub struct PgSink {
    pool: sqlx::PgPool,
    reader: Reader,
    source: String,
}

impl PgSink {
    /// A sink reading `audit` as the durable reader `name`, creating and migrating its table if
    /// needed.
    pub async fn open(audit: &Audit, pool: sqlx::PgPool, name: &str) -> Result<Self, Error> {
        migrate(&pool).await?;
        Ok(Self {
            reader: audit.reader(name).await?,
            pool,
            source: audit.name().to_string(),
        })
    }

    /// Copy what is waiting, up to `max` events; how many were copied.
    pub async fn drain(&self, max: usize) -> Result<usize, Error> {
        self.drain_with(max, WAIT).await
    }

    /// Copy what is waiting, up to `max` events, waiting up to `expires`; how many were copied.
    pub async fn drain_with(&self, max: usize, expires: Duration) -> Result<usize, Error> {
        let batch = self.reader.next_batch_with(max, expires, None).await?;
        if batch.is_empty() {
            return Ok(0);
        }
        let events: Vec<Event> = batch.iter().map(|d| d.event.clone()).collect();
        self.write(&events).await?;
        for delivered in &batch {
            delivered.ack().await?;
        }
        tracing::debug!(count = batch.len(), "sink copied a batch");
        Ok(batch.len())
    }

    /// Write `events` in one transaction, retrying a transient failure; an event already copied
    /// is left as it is.
    pub async fn write(&self, events: &[Event]) -> Result<(), Error> {
        let mut attempt = 0u32;
        loop {
            match self.try_write(events).await {
                Ok(()) => return Ok(()),
                Err(Error::Postgres(_)) if attempt < WRITE_RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(50 * (1 << attempt))).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn try_write(&self, events: &[Event]) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        for e in events {
            let revision =
                i64::try_from(e.revision).map_err(|_| Error::PostgresRevision(e.revision))?;
            sqlx::query(
                "INSERT INTO durable_events (source, workflow, revision, kind, at, data)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (source, workflow, revision, kind) DO NOTHING",
            )
            .bind(&self.source)
            .bind(&e.workflow)
            .bind(revision)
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

/// Key of the advisory lock that serialises migrations of `durable_events` across sinks.
const MIGRATION_LOCK: i64 = 0x6475_7261_626c_6501;

/// Create the `durable_events` table at [`SCHEMA_VERSION`], running any migrations in between.
/// One transaction under an advisory lock: sinks opening at once migrate one after the other, and
/// a migration that fails leaves nothing applied.
async fn migrate(pool: &sqlx::PgPool) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(MIGRATION_LOCK)
        .execute(&mut *tx)
        .await?;
    sqlx::query(SCHEMA_TABLE).execute(&mut *tx).await?;
    let current: Option<i32> = sqlx::query_scalar("SELECT version FROM durable_schema_version")
        .fetch_optional(&mut *tx)
        .await?;
    let mut version = current.unwrap_or(0);
    if version > SCHEMA_VERSION {
        return Err(Error::PostgresSchema(version));
    }
    while version < SCHEMA_VERSION {
        version += 1;
        match version {
            1 => {
                sqlx::query(EVENTS_TABLE).execute(&mut *tx).await?;
            }
            other => return Err(Error::PostgresSchema(other)),
        }
    }
    sqlx::query(
        "INSERT INTO durable_schema_version (version) VALUES ($1)
         ON CONFLICT (singleton) DO UPDATE SET version = EXCLUDED.version",
    )
    .bind(version)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
