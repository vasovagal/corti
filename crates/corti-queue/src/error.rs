use std::num::TryFromIntError;
use std::path::PathBuf;

use corti_core::JobStatus;
use corti_jobs::JobsError;
use corti_postprocess::{IdentifierError, PricingError};
use thiserror::Error;

pub type Result<T, E = QueueError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum QueueError {
    #[error("cannot resolve $HOME")]
    HomeUnknown,
    #[error("{step} {}", path.display())]
    Io {
        step: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("opening {}", path.display())]
    Open {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("{step}")]
    Database {
        step: &'static str,
        #[source]
        source: rusqlite::Error,
    },
    #[error("opening {} read-only", path.display())]
    OpenReadOnly {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("probing for recordings.{column}")]
    ProbeColumn {
        column: &'static str,
        #[source]
        source: rusqlite::Error,
    },
    #[error("adding recordings.{column}")]
    AddColumn {
        column: &'static str,
        #[source]
        source: rusqlite::Error,
    },
    #[error("rewriting timestamps for {id}")]
    RewriteTimestamps {
        id: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error("{step}")]
    Migration {
        step: &'static str,
        #[source]
        source: Box<QueueError>,
    },
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Jobs(#[from] JobsError),
    #[error("queue schema version {found} is newer than supported version {supported}")]
    NewerSchema { found: i64, supported: i64 },
    #[error("no recording with id {0}")]
    UnknownRecording(String),
    #[error("no Failed recording with id {0}")]
    NotFailed(String),
    #[error("manual retry cannot reset to {0:?}")]
    InvalidRetryStatus(JobStatus),
    #[error("conflicting_recording_job_identity")]
    ConflictingIdentity,
    #[error("metered postprocess cost is missing tariff provenance")]
    MissingTariff,
    #[error("unknown/subscription/local postprocess cost must remain null")]
    UnexpectedCost,
    #[error("invalid postprocess recording id")]
    InvalidRecordingId,
    #[error("postprocess attempt number must be positive")]
    InvalidAttempt,
    #[error("reading postprocess {field}")]
    Identifier {
        field: &'static str,
        #[source]
        source: IdentifierError,
    },
    #[error("reading postprocess currency")]
    Currency(#[source] PricingError),
    #[error("parsing timestamp {text:?}")]
    Timestamp {
        text: String,
        #[source]
        source: chrono::ParseError,
    },
    #[error("parsing postprocess UTC timestamp")]
    PostprocessTimestamp(#[source] chrono::ParseError),
    #[error("unrecognized JobStatus {text:?}")]
    UnknownStatus {
        text: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("serializing content-free enum token")]
    EncodeToken(#[source] serde_json::Error),
    #[error("content-free enum did not serialize as a string")]
    TokenNotString,
    #[error("unrecognized content-free enum token")]
    UnknownToken(#[source] serde_json::Error),
    #[error("{field} {problem}")]
    IntegerRange {
        field: &'static str,
        problem: &'static str,
        #[source]
        source: TryFromIntError,
    },
    #[error("{0} is not a SQLite boolean")]
    NotBoolean(&'static str),
}

pub(crate) trait During<T> {
    fn during(self, step: &'static str) -> Result<T>;
}

impl<T> During<T> for rusqlite::Result<T> {
    fn during(self, step: &'static str) -> Result<T> {
        self.map_err(|source| QueueError::Database { step, source })
    }
}

pub(crate) trait ReadingField<T> {
    fn reading(self, field: &'static str) -> Result<T>;
}

impl<T> ReadingField<T> for std::result::Result<T, IdentifierError> {
    fn reading(self, field: &'static str) -> Result<T> {
        self.map_err(|source| QueueError::Identifier { field, source })
    }
}
