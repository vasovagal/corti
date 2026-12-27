//! Transcribe a recorded 2-track WAV fully offline with the local (Parakeet/ONNX) backend and print the
//! diarized Markdown. Plays the app's role: ch0 → `Me`, ch1 → diarized far-end speakers (`Them 1/2/…`).
//!
//! ```sh
//! # models default to ~/Library/Caches/corti/models (fetch once with fetch-models.sh):
//! cargo run -p corti-transcribe-local --example transcribe_file -- /path/to/recording.wav
//! # or point at an explicit model dir:
//! cargo run -p corti-transcribe-local --example transcribe_file -- recording.wav /path/to/models
//! ```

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

    // The detector would supply real metadata; the local backend only needs the audio path.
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
