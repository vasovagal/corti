use std::path::PathBuf;

use corti_core::{OwningApp, RecordingMeta};
use corti_transcribe::Transcriber;
use corti_transcribe_local::{LocalConfig, LocalError, LocalTranscriber};

#[derive(Debug, thiserror::Error)]
enum ExampleError {
    #[error("usage: transcribe_file <recording.wav> [model_dir]")]
    Usage,
    #[error(transparent)]
    Local(#[from] LocalError),
}

fn main() -> Result<(), ExampleError> {
    let mut args = std::env::args().skip(1);
    let audio = PathBuf::from(args.next().ok_or(ExampleError::Usage)?);
    let model_dir = args.next().map(PathBuf::from);

    let cfg = LocalConfig {
        model_dir,
        ..LocalConfig::default()
    };

    let meta = RecordingMeta {
        started_at: chrono::Local::now(),
        ended_at: Some(chrono::Local::now()),
        owning_app: OwningApp::unknown(),
        audio_path: audio.clone(),
    };

    eprintln!("transcribing {} locally…", audio.display());
    let transcript = LocalTranscriber::new(cfg).transcribe(&audio, &meta)?;
    print!("{}", transcript.to_markdown());
    Ok(())
}
