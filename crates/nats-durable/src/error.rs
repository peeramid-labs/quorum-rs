/// Why a durable operation did not happen.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// `start` found the workflow already running.
    #[error("the workflow already exists")]
    Exists,
    /// A step was written from a revision that is no longer the current one: another writer
    /// moved the workflow on to `revision`. Take the workflow again to see what it holds now.
    #[error("the workflow moved on to revision {revision}")]
    Conflict { revision: u64 },
    #[error("the workflow has finished")]
    Finished,
    /// A stored state has a version this code cannot read or migrate.
    #[error("state version {0} cannot be read")]
    Version(u32),
    /// A workflow id or store name outside the characters a key or subject may hold.
    #[error("{0:?} is not a valid name")]
    Id(String),
    /// A state or event that did not encode or decode.
    #[error("encoding: {0}")]
    Encoding(#[from] serde_json::Error),
    #[error("history {0} is outside 1 to 64")]
    HistoryRange(i64),
    #[error("the bucket keeps {kept} checkpoints per workflow, not {requested}")]
    HistoryMismatch { requested: i64, kept: i64 },
    /// The broker refused or failed the request.
    #[error("nats: {message}")]
    Nats {
        message: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync + 'static>>,
    },
    /// The sink's database failed the write.
    #[cfg(feature = "postgres")]
    #[error("postgres: {0}")]
    Postgres(#[from] sqlx::Error),
    /// The sink's `durable_events` schema is newer than this crate knows how to migrate.
    #[cfg(feature = "postgres")]
    #[error("durable_events schema version {0} is newer than supported")]
    PostgresSchema(i32),
    /// A checkpoint revision does not fit the sink's `bigint` column.
    #[cfg(feature = "postgres")]
    #[error("revision {0} does not fit the sink")]
    PostgresRevision(u64),
}

pub(crate) fn nats(e: impl Into<Box<dyn std::error::Error + Send + Sync + 'static>>) -> Error {
    let boxed: Box<dyn std::error::Error + Send + Sync + 'static> = e.into();
    let message = boxed.to_string();
    Error::Nats {
        message,
        source: Some(boxed),
    }
}
