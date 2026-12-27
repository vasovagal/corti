use std::path::Path;

use corti_core::{DiarizedTranscript, QualityRecord, RecordingMeta};

pub mod boundary;

pub mod decode;

pub mod evidence;

pub mod segment;

// Covers only this decode, not losses in capture or earlier live failures.
#[derive(Debug, Clone)]
pub struct TranscriptionOutcome {
    pub transcript: DiarizedTranscript,
    pub quality: QualityRecord,
    pub decode_complete: bool,
}

// Blocking on purpose: it runs after the call and off the UI thread, which keeps async out of the
// trait.
pub trait Transcriber {
    type Error: std::error::Error + Send + Sync + 'static;

    fn transcribe(
        &self,
        audio: &Path,
        meta: &RecordingMeta,
    ) -> Result<DiarizedTranscript, Self::Error>;

    fn transcribe_with_quality(
        &self,
        audio: &Path,
        meta: &RecordingMeta,
        quality: &QualityRecord,
    ) -> Result<TranscriptionOutcome, Self::Error> {
        Ok(TranscriptionOutcome {
            transcript: self.transcribe(audio, meta)?,
            quality: quality.clone(),
            decode_complete: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corti_core::{OwningApp, QualityClass, QualityResolution};
    use std::cell::Cell;

    struct WholeFileBackend {
        calls: Cell<usize>,
        fail: bool,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("whole-file decode failed")]
    struct WholeFileFailed;

    impl Transcriber for WholeFileBackend {
        type Error = WholeFileFailed;

        fn transcribe(
            &self,
            _audio: &Path,
            _meta: &RecordingMeta,
        ) -> Result<DiarizedTranscript, WholeFileFailed> {
            self.calls.set(self.calls.get() + 1);
            if self.fail {
                return Err(WholeFileFailed);
            }
            Ok(DiarizedTranscript::default())
        }
    }

    fn meta() -> RecordingMeta {
        RecordingMeta {
            started_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            ended_at: None,
            owning_app: OwningApp {
                bundle_id: None,
                name: "Synthetic".into(),
            },
            audio_path: "unused.wav".into(),
        }
    }

    #[test]
    fn additive_default_calls_existing_backend_once_without_upgrading_capture_quality() {
        let backend = WholeFileBackend {
            calls: Cell::new(0),
            fail: false,
        };
        let mut quality = QualityRecord::default();
        quality
            .record_omitted_spans(
                QualityClass::ProcessingLoss,
                QualityResolution::Outstanding,
                1,
            )
            .unwrap();
        let metadata = meta();
        let result = backend
            .transcribe_with_quality(&metadata.audio_path, &metadata, &quality)
            .unwrap();
        assert_eq!(backend.calls.get(), 1);
        assert!(
            result.decode_complete,
            "valid empty recognition completes this decode"
        );
        assert!(result.transcript.segments.is_empty());
        assert_eq!(
            result.quality, quality,
            "capture and historical failures remain unchanged"
        );
    }

    #[test]
    fn additive_default_preserves_whole_file_errors_without_a_second_attempt() {
        let backend = WholeFileBackend {
            calls: Cell::new(0),
            fail: true,
        };
        let metadata = meta();
        assert!(
            backend
                .transcribe_with_quality(&metadata.audio_path, &metadata, &QualityRecord::default())
                .is_err()
        );
        assert_eq!(backend.calls.get(), 1);
    }
}
