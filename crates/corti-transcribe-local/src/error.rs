use std::path::PathBuf;

use thiserror::Error;

pub type Result<T, E = LocalError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum LocalError {
    #[error("cannot resolve a cache directory")]
    NoCacheDirectory,
    #[error(
        "local transcription models are missing under {dir}:\n{list}\n\nFetch them once with:\n  crates/corti-transcribe-local/fetch-models.sh {dir}",
        dir = dir.display(),
        list = bullet_list(missing)
    )]
    MissingModels { dir: PathBuf, missing: Vec<PathBuf> },
    #[error("unknown ASR engine `{0}` (expected `sherpa` or `ggml`)")]
    UnknownEngine(String),
    #[error("creating resampler {from_hz} → {to_hz} Hz")]
    Resampler { from_hz: i32, to_hz: i32 },
    #[error("failed to create {0}")]
    Create(&'static str),
    #[error(transparent)]
    Quality(#[from] corti_core::QualityError),
    #[error("local transcription incomplete")]
    Incomplete,
    #[error("opening WAV {}", path.display())]
    OpenWav {
        path: PathBuf,
        #[source]
        source: hound::Error,
    },
    #[error("decoding {format} WAV samples")]
    DecodeWav {
        format: &'static str,
        #[source]
        source: hound::Error,
    },
    #[error("unsupported channel count {0} (expected 1 or 2)")]
    ChannelCount(u16),
    #[cfg(not(feature = "ggml"))]
    #[error(
        "ASR engine `ggml` is not compiled into this build — rebuild with the `ggml` feature of corti-transcribe-local (ADR 0011)"
    )]
    GgmlNotCompiled,
    #[cfg(feature = "ggml")]
    #[error(transparent)]
    Ggml(#[from] GgmlError),
}

#[cfg(feature = "ggml")]
#[derive(Debug, Error)]
pub enum GgmlError {
    #[error(
        "ggml ASR model not found at {path}\n\nDownload it in Corti Settings → Models, or run:\n  curl -L --create-dirs -o {path} \\\n    {url}",
        path = _0.display(),
        url = crate::models::GGML_URL
    )]
    ModelNotFound(PathBuf),
    #[error("transcribe.cpp thread count must be positive")]
    InvalidThreadCount,
    #[error("loading GGUF model {} with Metal", path.display())]
    Load {
        path: PathBuf,
        #[source]
        source: transcribe_cpp::Error,
    },
    #[error("GGUF model {} is {arch}/{variant}, expected parakeet/tdt-0.6b-v3", path.display())]
    UnexpectedModel {
        path: PathBuf,
        arch: String,
        variant: String,
    },
    #[error("opening a transcribe.cpp session")]
    OpenSession(#[source] transcribe_cpp::Error),
}

fn bullet_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| format!("  - {}", path.display()))
        .collect::<Vec<_>>()
        .join("\n")
}
