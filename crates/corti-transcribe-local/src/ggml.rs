use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

use crate::asr::DecodedRegion;
use crate::error::GgmlError;
use corti_transcribe::decode::{DecodeErrorCategory, RegionStatus};
use corti_transcribe::segment::Word;
use transcribe_cpp::{
    Backend, Model, ModelOptions, RunOptions, Session, SessionOptions, TimestampKind, Transcript,
};

// The tier closest to the int8 ONNX model that ships.
pub const DEFAULT_GGUF_FILE: &str = crate::models::GGML_FILE;
// Cargo pins the same revision; keep the two equal.
pub const TRANSCRIBE_CPP_REV: &str = "553f1099a2b3a5bc4421894be171f09960fc0f3a";
// Pinned to the revision whose checksum is in `model_catalog`.
pub const DEFAULT_GGUF_URL: &str = crate::models::GGML_URL;

// The native library writes a line per region to stderr by default, which would flood a long call.
static QUIET_NATIVE_LOGS: Once = Once::new();

pub fn resolve_gguf(
    override_path: Option<PathBuf>,
    model_dir: &Path,
) -> Result<PathBuf, GgmlError> {
    let path = override_path.unwrap_or_else(|| model_dir.join(DEFAULT_GGUF_FILE));
    if !path.is_file() {
        return Err(GgmlError::ModelNotFound(path));
    }
    Ok(path)
}

// The lock also gives the `Sync` that sharing needs; the library already runs one decode at a time.
pub struct GgmlAsr {
    session: Mutex<Session>,
}

impl GgmlAsr {
    // Metal is required, because a silent CPU fallback would falsify the benchmark.
    pub fn load(gguf: &Path, num_threads: i32) -> Result<Self, GgmlError> {
        if num_threads <= 0 {
            return Err(GgmlError::InvalidThreadCount);
        }
        QUIET_NATIVE_LOGS.call_once(transcribe_cpp::disable_logging);

        let started = std::time::Instant::now();
        let model = Model::load_with(
            gguf,
            &ModelOptions {
                backend: Backend::Metal,
                ..ModelOptions::default()
            },
        )
        .map_err(|source| GgmlError::Load {
            path: gguf.to_path_buf(),
            source,
        })?;
        let arch = model.arch();
        let variant = model.variant();
        if arch != "parakeet" || variant != "tdt-0.6b-v3" {
            return Err(GgmlError::UnexpectedModel {
                path: gguf.to_path_buf(),
                arch,
                variant,
            });
        }
        let backend = model.backend();
        let session = model
            .session_with(&SessionOptions {
                n_threads: num_threads,
                ..SessionOptions::default()
            })
            .map_err(GgmlError::OpenSession)?;
        tracing::info!(
            target: "corti::transcribe::local",
            model = "parakeet-ggml",
            path = %gguf.display(),
            arch,
            variant,
            backend,
            num_threads,
            transcribe_cpp_rev = TRANSCRIBE_CPP_REV,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "model loaded"
        );
        Ok(Self {
            session: Mutex::new(session),
        })
    }

    // Keeps partial output and reports it as incomplete.
    pub(crate) fn asr_segment(&self, samples_16k: &[f32], offset_sec: f64) -> DecodedRegion {
        let opts = RunOptions {
            timestamps: TimestampKind::Word,
            ..RunOptions::default()
        };
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        ggml_result(session.run(samples_16k, &opts), offset_sec)
    }
}

fn ggml_result(
    result: std::result::Result<Transcript, transcribe_cpp::Error>,
    offset_sec: f64,
) -> DecodedRegion {
    let (transcript, failure) = match result {
        Ok(t) => (Some(t), None),
        Err(transcribe_cpp::Error::Aborted { partial, .. }) => {
            (partial.map(|t| *t), Some(DecodeErrorCategory::Aborted))
        }
        Err(transcribe_cpp::Error::OutputTruncated { partial, .. }) => (
            partial.map(|t| *t),
            Some(DecodeErrorCategory::OutputTruncated),
        ),
        Err(_) => {
            return DecodedRegion {
                words: Vec::new(),
                status: RegionStatus::Failed(DecodeErrorCategory::BackendFailure),
            };
        }
    };
    let mut words = transcript
        .as_ref()
        .map_or_else(Vec::new, |t| words_from(t, offset_sec));
    let count = words.len();
    words.retain(|word| {
        word.start.is_finite()
            && word.end.is_finite()
            && word.start >= offset_sec
            && word.end >= word.start
    });
    let status = if let Some(category) = failure {
        RegionStatus::Partial(category)
    } else if words.len() != count {
        RegionStatus::Partial(DecodeErrorCategory::UnmappableResult)
    } else if words.is_empty() {
        RegionStatus::RecognizedEmpty
    } else {
        RegionStatus::Complete
    };
    DecodedRegion { words, status }
}

// Falls back to segments and then to the bare text, so speech is never dropped for lack of fine
// timing.
fn words_from(t: &Transcript, offset_sec: f64) -> Vec<Word> {
    let word = |t0_ms: i64, t1_ms: i64, text: &str| {
        let text = text.trim();
        (!text.is_empty()).then(|| Word {
            start: offset_sec + t0_ms as f64 / 1000.0,
            end: offset_sec + t1_ms as f64 / 1000.0,
            text: text.to_string(),
        })
    };
    if !t.words.is_empty() {
        let words: Vec<_> = t
            .words
            .iter()
            .filter_map(|w| word(w.t0_ms, w.t1_ms, &w.text))
            .collect();
        if !words.is_empty() {
            return words;
        }
    }
    if !t.segments.is_empty() {
        let words: Vec<_> = t
            .segments
            .iter()
            .filter_map(|s| word(s.t0_ms, s.t1_ms, &s.text))
            .collect();
        if !words.is_empty() {
            return words;
        }
    }
    word(0, 0, &t.text).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ggml_errors_are_content_free_and_keep_native_partial_words() {
        let ordinary = ggml_result(
            Err(transcribe_cpp::Error::Backend(
                "synthetic private error".into(),
            )),
            4.0,
        );
        assert_eq!(
            ordinary,
            DecodedRegion {
                words: vec![],
                status: RegionStatus::Failed(DecodeErrorCategory::BackendFailure)
            }
        );
        let partial = Transcript {
            words: vec![transcribe_cpp::Word {
                t0_ms: 125,
                t1_ms: 625,
                text: "synthetic".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        for truncated in [false, true] {
            for transcript in [
                None,
                Some(Box::new(Transcript::default())),
                Some(Box::new(partial.clone())),
            ] {
                let expected = transcript
                    .as_ref()
                    .map_or_else(Vec::new, |t| words_from(t, 4.0));
                let error = if truncated {
                    transcribe_cpp::Error::OutputTruncated {
                        message: "synthetic private error".into(),
                        partial: transcript,
                    }
                } else {
                    transcribe_cpp::Error::Aborted {
                        message: "synthetic private error".into(),
                        partial: transcript,
                    }
                };
                let result = ggml_result(Err(error), 4.0);
                assert_eq!(result.words, expected);
                assert_eq!(
                    result.status,
                    RegionStatus::Partial(if truncated {
                        DecodeErrorCategory::OutputTruncated
                    } else {
                        DecodeErrorCategory::Aborted
                    })
                );
            }
        }
        assert_eq!(
            ggml_result(Ok(Transcript::default()), 4.0).status,
            RegionStatus::RecognizedEmpty
        );
    }

    // Reads the native result directly, because an empty word list can't tell silence from a
    // failure.
    #[test]
    #[ignore = "needs pinned GGUF and synthetic 16 kHz WAV; writes CORTI_VERIFY_METAL_RESULT"]
    fn quality_probe_metal() {
        let dir = PathBuf::from(std::env::var("CORTI_VERIFY_MODEL_DIR").expect("model directory"));
        let wav = std::env::var("CORTI_VERIFY_WAV").expect("synthetic fixture");
        let result = std::env::var("CORTI_VERIFY_METAL_RESULT").expect("probe result path");
        let mut reader = hound::WavReader::open(wav).expect("open synthetic WAV");
        assert_eq!(reader.spec().sample_rate, 16_000);
        assert_eq!(reader.spec().channels, 1);
        assert_eq!(reader.spec().bits_per_sample, 16);
        let samples: Vec<f32> = reader
            .samples::<i16>()
            .take(16_000)
            .map(|sample| f32::from(sample.expect("fixture sample")) / 32_768.0)
            .collect();
        assert_eq!(samples.len(), 16_000, "probe must decode one second");
        let path = resolve_gguf(None, &dir).expect("verified GGUF must exist");
        let available = GgmlAsr::load(&path, 4).is_ok_and(|asr| {
            asr.session
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .run(&samples, &RunOptions::default())
                .is_ok()
        });
        std::fs::write(
            result,
            if available {
                "available"
            } else {
                "unavailable"
            },
        )
        .expect("write Metal probe result");
    }

    #[test]
    fn words_map_with_offset() {
        let t = Transcript {
            text: "hello world".into(),
            words: vec![
                transcribe_cpp::Word {
                    t0_ms: 0,
                    t1_ms: 400,
                    text: " hello".into(),
                    ..Default::default()
                },
                transcribe_cpp::Word {
                    t0_ms: 500,
                    t1_ms: 900,
                    text: "world".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let words = words_from(&t, 10.0);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "hello");
        assert!((words[0].start - 10.0).abs() < 1e-9);
        assert!((words[0].end - 10.4).abs() < 1e-9);
        assert!((words[1].start - 10.5).abs() < 1e-9);
    }

    #[test]
    fn falls_back_to_segments_then_text() {
        let t = Transcript {
            text: "a b".into(),
            segments: vec![transcribe_cpp::Segment {
                t0_ms: 1000,
                t1_ms: 2000,
                text: "a b".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let words = words_from(&t, 5.0);
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "a b");
        assert!((words[0].start - 6.0).abs() < 1e-9);

        let t = Transcript {
            text: " just text ".into(),
            ..Default::default()
        };
        let words = words_from(&t, 3.0);
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "just text");
        assert!((words[0].start - 3.0).abs() < 1e-9);

        let t = Transcript {
            text: "fallback".into(),
            words: vec![transcribe_cpp::Word {
                text: "  ".into(),
                ..Default::default()
            }],
            segments: vec![transcribe_cpp::Segment {
                text: " ".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(words_from(&t, 2.0)[0].text, "fallback");

        assert!(words_from(&Transcript::default(), 0.0).is_empty());
    }
}
