use corti_core::QualityError;
use serde_json::error::Category;
use thiserror::Error;

pub type Result<T, E = JobsError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum JobsError {
    #[error("{step}")]
    Database {
        step: &'static str,
        #[source]
        source: rusqlite::Error,
    },
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid_recording_quality")]
    InvalidQuality(#[source] QualityError),
    // serde's own message can quote the payload, so only its category is kept.
    #[error("invalid_recording_quality: {0:?}")]
    MalformedQuality(Category),
    #[error("conflicting_recording_quality")]
    ConflictingQuality(#[source] QualityError),
    #[error("invalid_recording_job_payload")]
    InvalidPayload,
    #[error("invalid_recording_job_payload: {0:?}")]
    MalformedRecordingPayload(Category),
    #[error("conflicting_recording_job_identity")]
    ConflictingIdentity,
    #[error("stale_recording_claim")]
    StaleClaim,
    #[error("recording_rearm_requires_transaction")]
    RearmOutsideTransaction,
    #[error("conflicting_active_recording_jobs")]
    ConflictingActiveJobs,
    #[error("recording job requires an identity")]
    MissingIdentity,
    #[error("parsing payload of job {id}")]
    JobPayload {
        id: i64,
        #[source]
        source: serde_json::Error,
    },
    #[error("parsing payload")]
    Payload(#[source] serde_json::Error),
    #[error("parsing timestamp {text:?}")]
    Timestamp {
        text: String,
        #[source]
        source: chrono::ParseError,
    },
}

pub(crate) trait During<T> {
    fn during(self, step: &'static str) -> Result<T>;
}

impl<T> During<T> for rusqlite::Result<T> {
    fn during(self, step: &'static str) -> Result<T> {
        self.map_err(|source| JobsError::Database { step, source })
    }
}
