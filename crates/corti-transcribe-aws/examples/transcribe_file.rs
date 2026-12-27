use std::path::PathBuf;

use aws_config::BehaviorVersion;
use corti_core::{OwningApp, RecordingMeta};
use corti_transcribe::Transcriber;
use corti_transcribe_aws::{AwsError, AwsOptions, AwsTranscriber};

#[derive(Debug, thiserror::Error)]
enum ExampleError {
    #[error("usage: transcribe_file <recording.wav>")]
    Usage,
    #[error("set CORTI_AWS_BUCKET to an S3 bucket to stage audio in")]
    Bucket(#[source] std::env::VarError),
    #[error("building the tokio runtime")]
    Runtime(#[source] std::io::Error),
    #[error(transparent)]
    Aws(#[from] AwsError),
}

fn main() -> Result<(), ExampleError> {
    let audio = PathBuf::from(std::env::args().nth(1).ok_or(ExampleError::Usage)?);
    let bucket = std::env::var("CORTI_AWS_BUCKET").map_err(ExampleError::Bucket)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ExampleError::Runtime)?;
    let sdk_config =
        rt.block_on(async { aws_config::defaults(BehaviorVersion::latest()).load().await });

    let transcriber = AwsTranscriber::new(&sdk_config, AwsOptions::new(bucket));

    let meta = RecordingMeta {
        started_at: chrono::Local::now(),
        ended_at: Some(chrono::Local::now()),
        owning_app: OwningApp::unknown(),
        audio_path: audio.clone(),
    };

    println!("transcribing {} via AWS Transcribe…", audio.display());
    let transcript = transcriber.transcribe(&audio, &meta)?;
    println!("\n{}", transcript.to_markdown());
    Ok(())
}
