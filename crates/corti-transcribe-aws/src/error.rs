use std::path::PathBuf;
use std::time::Duration;

use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::operation::delete_object::DeleteObjectError;
use aws_sdk_s3::operation::get_object::GetObjectError;
use aws_sdk_s3::operation::put_object::PutObjectError;
use aws_sdk_s3::primitives::ByteStreamError;
use aws_sdk_transcribe::operation::delete_transcription_job::DeleteTranscriptionJobError;
use aws_sdk_transcribe::operation::get_transcription_job::GetTranscriptionJobError;
use aws_sdk_transcribe::operation::start_transcription_job::StartTranscriptionJobError;
use corti_core::ErrorChain;
use thiserror::Error;

pub type Result<T, E = AwsError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum AwsError {
    #[error("AwsOptions.bucket is empty — set the S3 bucket to {purpose}")]
    MissingBucket { purpose: &'static str },
    #[error("building tokio runtime for {purpose}")]
    Runtime {
        purpose: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("probing stable Transcribe job")]
    ProbeJob(#[source] Box<SdkError<GetTranscriptionJobError>>),
    #[error("StartTranscriptionJob failed")]
    StartJob(#[source] Box<SdkError<StartTranscriptionJobError>>),
    #[error("GetTranscriptionJob failed")]
    GetJob(#[source] Box<SdkError<GetTranscriptionJobError>>),
    #[error("GetTranscriptionJob returned no job")]
    NoJob,
    #[error("DeleteTranscriptionJob failed")]
    DeleteJob(#[source] Box<SdkError<DeleteTranscriptionJobError>>),
    #[error("deleting terminal AWS job {job} before retry (failure: {reason})")]
    ResetFailedJob {
        job: String,
        reason: String,
        #[source]
        source: Box<AwsError>,
    },
    #[error("deleting completed AWS job {job} whose output is missing")]
    ResetOutputlessJob {
        job: String,
        #[source]
        source: Box<AwsError>,
    },
    #[error("transcription job failed: {0}")]
    JobFailed(String),
    #[error("transcription job did not finish within {0:?}")]
    DeadlineExceeded(Duration),
    #[error("reading {} for upload", path.display())]
    ReadUpload {
        path: PathBuf,
        #[source]
        source: ByteStreamError,
    },
    #[error("uploading s3://{bucket}/{key}")]
    Upload {
        bucket: String,
        key: String,
        #[source]
        source: Box<SdkError<PutObjectError>>,
    },
    #[error("completed transcription output s3://{bucket}/{key} is missing")]
    OutputMissing { bucket: String, key: String },
    #[error("fetching transcript s3://{bucket}/{key}")]
    Fetch {
        bucket: String,
        key: String,
        #[source]
        source: Box<SdkError<GetObjectError>>,
    },
    #[error("reading transcript body")]
    ReadTranscript(#[source] ByteStreamError),
    #[error("deleting s3://{bucket}/{key}")]
    DeleteObject {
        bucket: String,
        key: String,
        #[source]
        source: Box<SdkError<DeleteObjectError>>,
    },
    #[error(
        "input cleanup failed: {}; output cleanup failed: {}",
        ErrorChain(input),
        ErrorChain(output)
    )]
    CleanUp {
        input: Box<AwsError>,
        output: Box<AwsError>,
    },
    #[error("parsing AWS Transcribe result JSON")]
    ParseTranscript(#[source] serde_json::Error),
    #[error("transcript JSON has no channel_labels (was channel identification enabled?)")]
    MissingChannelLabels,
    #[error("{action} {}{purpose}", path.display())]
    OpenWav {
        action: &'static str,
        path: PathBuf,
        purpose: &'static str,
        #[source]
        source: hound::Error,
    },
    #[error("{step}")]
    Wav {
        step: &'static str,
        #[source]
        source: hound::Error,
    },
}
