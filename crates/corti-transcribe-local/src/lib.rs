use std::path::{Path, PathBuf};
use std::sync::Arc;

use corti_core::{
    DiarizedTranscript, QualityClass, QualityRecord, QualityResolution, QualityStage, QualityTrack,
    RecordingMeta, Speaker, insert_retained_processing_loss,
};
use corti_transcribe::decode::{
    DecodeErrorCategory, DecodeReport, InputSpan, RegionOutcome, RegionStatus,
};
use corti_transcribe::segment::{SEGMENT_GAP, diarize_words, merge_by_time, words_to_segments};
use corti_transcribe::{Transcriber, TranscriptionOutcome};

mod asr;
mod audio;
mod engine;
mod error;
#[cfg(feature = "ggml")]
pub mod ggml;
mod input_clock;
mod live;
pub mod models;
mod resample;

pub use asr::Asr;
pub use corti_transcribe::segment::Word;
#[cfg(feature = "ggml")]
pub use error::GgmlError;
pub use error::{LocalError, Result};
#[doc(hidden)]
pub use live::{
    BoundaryCapacity, BoundaryError, BoundaryInput, BoundaryKind, BoundaryLimits, BoundaryProgress,
    BoundaryResamplerBounds, BoundarySnapshot, BoundaryToken, boundary_resampler_bounds,
};
pub use live::{LiveEngine, LiveTranscriber};
#[cfg(feature = "stream")]
pub use live::{LiveSink, LiveStreamCompletion, LiveWordStream, live_word_stream};

#[derive(Debug, Clone)]
pub struct LocalConfig {
    // `None` uses `~/Library/Caches/corti/models/`.
    pub model_dir: Option<PathBuf>,
    // Low by default to save battery.
    pub num_threads: i32,
    pub diarize_far_end: bool,
    // An unknown id falls back to the default.
    pub embedding_model: String,
    // Higher gives fewer speakers.
    pub diarize_threshold: f32,
    // Lower drops fewer words but reacts more to noise.
    pub vad_threshold: f32,
    // Tuned by benchmark; shorter values split words across chunks.
    pub vad_min_silence: f32,
    // `-1` estimates it from `diarize_threshold`.
    pub diarize_num_clusters: i32,
    pub diarize_min_duration_on: f32,
    pub diarize_min_duration_off: f32,
    // `None` keeps the native default.
    pub asr_decoding: Option<String>,
    // `None` keeps the native default.
    pub asr_max_active_paths: Option<i32>,
    // Higher drops fewer words but may invent some.
    pub asr_blank_penalty: Option<f32>,
    // `ggml` needs a build with that feature; anything else is an error.
    pub asr_engine: String,
    // `None` uses the default file in the model directory.
    pub ggml_model: Option<PathBuf>,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            model_dir: None,
            num_threads: 4,
            diarize_far_end: false,
            embedding_model: models::DEFAULT_EMBEDDING_ID.to_string(),
            diarize_threshold: 0.5,
            vad_threshold: 0.5,
            vad_min_silence: 1.0,

            diarize_num_clusters: -1,
            diarize_min_duration_on: 0.3,
            diarize_min_duration_off: 0.5,
            asr_decoding: None,
            asr_max_active_paths: None,
            asr_blank_penalty: None,
            asr_engine: "sherpa".to_string(),
            ggml_model: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalTranscriber {
    cfg: LocalConfig,
}

impl LocalTranscriber {
    pub fn new(cfg: LocalConfig) -> Self {
        Self { cfg }
    }

    // Loads nothing, and asks only for the files the chosen engine needs.
    pub fn validate_models(&self) -> Result<()> {
        let dir = models::resolve_dir(self.cfg.model_dir.clone())?;
        let wants_ggml = asr::wants_ggml(&self.cfg.asr_engine)?;
        models::discover_for(
            &dir,
            !wants_ggml,
            self.cfg.diarize_far_end,
            &self.cfg.embedding_model,
        )?;
        if wants_ggml {
            self.validate_ggml_model(&dir)?;
        }
        Ok(())
    }

    #[cfg(feature = "ggml")]
    fn validate_ggml_model(&self, model_dir: &Path) -> Result<()> {
        ggml::resolve_gguf(self.cfg.ggml_model.clone(), model_dir)?;
        Ok(())
    }

    #[cfg(not(feature = "ggml"))]
    fn validate_ggml_model(&self, _model_dir: &Path) -> Result<()> {
        Err(LocalError::GgmlNotCompiled)
    }

    // One diarizer serves every window, so the whole call's audio is never needed.
    pub fn live_engine(&self) -> Result<LiveEngine> {
        let dir = models::resolve_dir(self.cfg.model_dir.clone())?;
        let wants_ggml = asr::wants_ggml(&self.cfg.asr_engine)?;
        let m = models::discover_for(
            &dir,
            !wants_ggml,
            self.cfg.diarize_far_end,
            &self.cfg.embedding_model,
        )?;
        let asr = self.build_asr(wants_ggml, &m, &dir)?;
        let diarizer = self
            .cfg
            .diarize_far_end
            .then(|| {
                engine::build_diarizer(
                    &m,
                    self.cfg.num_threads,
                    self.cfg.diarize_threshold,
                    self.cfg.diarize_num_clusters,
                    self.cfg.diarize_min_duration_on,
                    self.cfg.diarize_min_duration_off,
                )
            })
            .transpose()?;
        Ok(LiveEngine::new(
            asr,
            m,
            self.cfg.vad_threshold,
            self.cfg.vad_min_silence,
            diarizer,
        ))
    }

    fn build_asr(&self, wants_ggml: bool, m: &models::Models, model_dir: &Path) -> Result<Asr> {
        if !wants_ggml {
            return Ok(Asr::Sherpa(engine::build_recognizer(
                m,
                self.cfg.num_threads,
                self.cfg.asr_decoding.as_deref(),
                self.cfg.asr_max_active_paths,
                self.cfg.asr_blank_penalty,
            )?));
        }
        self.build_ggml_asr(model_dir)
    }

    #[cfg(feature = "ggml")]
    fn build_ggml_asr(&self, model_dir: &Path) -> Result<Asr> {
        let gguf = ggml::resolve_gguf(self.cfg.ggml_model.clone(), model_dir)?;
        Ok(Asr::Ggml(ggml::GgmlAsr::load(&gguf, self.cfg.num_threads)?))
    }

    #[cfg(not(feature = "ggml"))]
    fn build_ggml_asr(&self, _model_dir: &Path) -> Result<Asr> {
        Err(LocalError::GgmlNotCompiled)
    }
}

impl Transcriber for LocalTranscriber {
    type Error = LocalError;

    fn transcribe(&self, audio: &Path, meta: &RecordingMeta) -> Result<DiarizedTranscript> {
        let outcome = self.transcribe_with_quality(audio, meta, &QualityRecord::default())?;
        if !outcome.decode_complete {
            return Err(LocalError::Incomplete);
        }
        Ok(outcome.transcript)
    }

    fn transcribe_with_quality(
        &self,
        audio: &Path,
        _meta: &RecordingMeta,
        quality: &QualityRecord,
    ) -> Result<TranscriptionOutcome> {
        let mut quality = quality.clone();
        let mut decode_complete = true;
        let job_started = std::time::Instant::now();
        tracing::info!(
            target: "corti::transcribe::local",
            path = %audio.display(),
            "local transcription started"
        );
        let dir = models::resolve_dir(self.cfg.model_dir.clone())?;
        let wants_ggml = asr::wants_ggml(&self.cfg.asr_engine)?;
        let m = models::discover_for(
            &dir,
            !wants_ggml,
            self.cfg.diarize_far_end,
            &self.cfg.embedding_model,
        )?;
        if wants_ggml {
            // Fails before a long recording is decoded.
            self.validate_ggml_model(&dir)?;
        }
        let track = audio::read_two_track(audio)?;
        let threads = self.cfg.num_threads;

        let rec = Arc::new(self.build_asr(wants_ggml, &m, &dir)?);
        let mut segments = Vec::new();

        if !track.mic.is_empty() {
            match engine::resample_to_16k(&track.mic, track.sample_rate) {
                Ok(mic) => {
                    let vad =
                        engine::build_vad(&m, self.cfg.vad_threshold, self.cfg.vad_min_silence)?;
                    let (words, report, complete) = engine::transcribe_resampled_channel(
                        Arc::clone(&rec),
                        vad,
                        &mic,
                        track.mic.len(),
                        track.sample_rate as u32,
                    );
                    decode_complete &= complete;
                    apply_batch_report(&mut quality, QualityTrack::Mic, report)?;
                    segments.extend(words_to_segments(&words, Speaker::Me, SEGMENT_GAP));
                }
                Err(_) => {
                    decode_complete = false;
                    apply_batch_report(
                        &mut quality,
                        QualityTrack::Mic,
                        resampler_failure(track.mic.len()),
                    )?;
                }
            }
        }

        if !track.them.is_empty() {
            let them = match engine::resample_to_16k(&track.them, track.sample_rate) {
                Ok(them) => Some(them),
                Err(_) => {
                    decode_complete = false;
                    apply_batch_report(
                        &mut quality,
                        QualityTrack::Tap,
                        resampler_failure(track.them.len()),
                    )?;
                    None
                }
            };
            if let Some(them) = them {
                let vad = engine::build_vad(&m, self.cfg.vad_threshold, self.cfg.vad_min_silence)?;
                let (words, report, complete) = engine::transcribe_resampled_channel(
                    Arc::clone(&rec),
                    vad,
                    &them,
                    track.them.len(),
                    track.sample_rate as u32,
                );
                decode_complete &= complete;
                apply_batch_report(&mut quality, QualityTrack::Tap, report)?;
                if self.cfg.diarize_far_end {
                    let diar = engine::build_diarizer(
                        &m,
                        threads,
                        self.cfg.diarize_threshold,
                        self.cfg.diarize_num_clusters,
                        self.cfg.diarize_min_duration_on,
                        self.cfg.diarize_min_duration_off,
                    )?;
                    let turns = engine::diarize_channel(&diar, &them);
                    segments.extend(diarize_words(&words, &turns, SEGMENT_GAP, "Them"));
                } else {
                    let them_speaker = Speaker::Other("Them".to_string());
                    segments.extend(words_to_segments(&words, them_speaker, SEGMENT_GAP));
                }
            }
        }

        let transcript = DiarizedTranscript::new(merge_by_time(segments));
        tracing::info!(
            target: "corti::transcribe::local",
            elapsed_ms = job_started.elapsed().as_millis() as u64,
            segments = transcript.segments.len(),
            "local transcription finished"
        );
        Ok(TranscriptionOutcome {
            transcript,
            quality,
            decode_complete,
        })
    }
}

fn resampler_failure(frames: usize) -> DecodeReport {
    let mut report = DecodeReport::default();
    report.record(RegionOutcome {
        span: InputSpan {
            start_frame: 0,
            end_frame: frames as u64,
        },
        status: RegionStatus::Failed(DecodeErrorCategory::ResamplerUnavailable),
    });
    report
}

fn apply_batch_report(
    quality: &mut QualityRecord,
    track: QualityTrack,
    report: DecodeReport,
) -> Result<()> {
    quality.record_omitted_spans(
        QualityClass::DegradedOnly,
        QualityResolution::Outstanding,
        report.omitted_metadata(),
    )?;
    quality.record_omitted_spans(
        QualityClass::ProcessingLoss,
        QualityResolution::Outstanding,
        report.omitted_failures(),
    )?;
    for outcome in report.outcomes() {
        if let RegionStatus::Failed(category) | RegionStatus::Partial(category) = outcome.status {
            insert_retained_processing_loss(
                quality,
                outcome.span.start_frame,
                outcome.span.end_frame,
                track,
                category.quality_cause(),
                QualityStage::Batch,
            )?;
        }
    }
    if report.counter_saturated() {
        quality.overflow.counter_saturated = true;
    }
    Ok(())
}

#[cfg(test)]
mod quality_tests {
    use super::*;
    use corti_core::{CaptureEpoch, CaptureEpochReason, QualityCause};

    #[test]
    fn batch_cap_metadata_accumulates_both_channels_without_processing_loss() {
        let mut quality = QualityRecord::observed();
        quality
            .record_omitted_spans(
                QualityClass::DegradedOnly,
                QualityResolution::Outstanding,
                7,
            )
            .unwrap();
        for (track, status) in [
            (QualityTrack::Mic, RegionStatus::Complete),
            (QualityTrack::Tap, RegionStatus::RecognizedEmpty),
        ] {
            let mut report = DecodeReport::default();
            for frame in 0..257 {
                report.record(RegionOutcome {
                    span: InputSpan {
                        start_frame: frame,
                        end_frame: frame + 1,
                    },
                    status,
                });
            }
            assert!(report.is_complete());
            apply_batch_report(&mut quality, track, report).unwrap();
        }
        assert_eq!(quality.overflow.outstanding_omitted_spans, [0, 0, 9]);
        assert_eq!(quality.overflow.omitted_spans, [0, 0, 9]);
        assert!(!quality.requires_batch_recovery());
        assert_eq!(
            quality.completeness(),
            corti_core::SourceCompleteness::Complete
        );
        assert!(quality.spans.is_empty());
        apply_batch_report(&mut quality, QualityTrack::Mic, DecodeReport::default()).unwrap();
        assert_eq!(quality.overflow.outstanding_omitted_spans, [0, 0, 9]);
    }

    #[test]
    fn batch_metadata_cap_preserves_existing_source_and_decode_failure_facts() {
        let mut quality = QualityRecord::observed();
        quality
            .insert_epoch(CaptureEpoch {
                id: 0,
                source_start_ns: Some(0),
                source_rate_hz: 16_000,
                source_frame_base: 0,
                retained_start_frame: 0,
                retained_rate_hz: 16_000,
                mic_channels: 1,
                tap_channels: 1,
                reason: CaptureEpochReason::Start,
            })
            .unwrap();
        quality
            .record_omitted_spans(QualityClass::SourceLoss, QualityResolution::Outstanding, 2)
            .unwrap();
        quality
            .record_omitted_spans(
                QualityClass::DegradedOnly,
                QualityResolution::Outstanding,
                3,
            )
            .unwrap();
        for track in [QualityTrack::Mic, QualityTrack::Tap] {
            let mut report = DecodeReport::default();
            for frame in 0..256 {
                report.record(RegionOutcome {
                    span: InputSpan {
                        start_frame: frame,
                        end_frame: frame + 1,
                    },
                    status: RegionStatus::RecognizedEmpty,
                });
            }
            report.record(RegionOutcome {
                span: InputSpan {
                    start_frame: 300,
                    end_frame: 301,
                },
                status: RegionStatus::Failed(DecodeErrorCategory::BackendFailure),
            });
            assert!(!report.is_complete());
            apply_batch_report(&mut quality, track, report).unwrap();
        }
        assert_eq!(quality.overflow.outstanding_omitted_spans, [2, 0, 5]);
        assert_eq!(quality.spans.len(), 2);
        assert!(
            quality
                .spans
                .iter()
                .all(|span| span.class == QualityClass::ProcessingLoss)
        );
        assert!(quality.requires_batch_recovery());
    }

    #[test]
    fn batch_decode_loss_extends_the_capture_record_without_resolving_history() {
        let mut quality = QualityRecord::observed();
        quality
            .insert_epoch(CaptureEpoch {
                id: 0,
                source_start_ns: Some(0),
                source_rate_hz: 48_000,
                source_frame_base: 0,
                retained_start_frame: 0,
                retained_rate_hz: 48_000,
                mic_channels: 1,
                tap_channels: 1,
                reason: CaptureEpochReason::Start,
            })
            .unwrap();
        insert_retained_processing_loss(
            &mut quality,
            10,
            20,
            QualityTrack::Mic,
            QualityCause::TeeDrop,
            QualityStage::Live,
        )
        .unwrap();
        let historical = quality.spans.clone();
        let mut report = DecodeReport::default();
        report.record(RegionOutcome {
            span: InputSpan {
                start_frame: 48_000,
                end_frame: 96_000,
            },
            status: RegionStatus::Partial(DecodeErrorCategory::Aborted),
        });
        apply_batch_report(&mut quality, QualityTrack::Tap, report).unwrap();
        assert!(historical.iter().all(|span| quality.spans.contains(span)));
        assert!(quality.spans.iter().any(|span| span.start_frame == 48_000
            && span.end_frame == 96_000
            && span.stage == QualityStage::Batch
            && span.track == QualityTrack::Tap
            && span.cause == QualityCause::DecodeFailure
            && span.resolution == QualityResolution::Outstanding));
        let before = quality.clone();
        apply_batch_report(&mut quality, QualityTrack::Tap, DecodeReport::default()).unwrap();
        assert_eq!(
            quality, before,
            "successful backend decoding has no storage/recovery authority"
        );
    }

    #[test]
    fn batch_resampler_failure_without_capture_mapping_is_an_omitted_loss() {
        let mut quality = QualityRecord::default();
        apply_batch_report(&mut quality, QualityTrack::Tap, resampler_failure(44_100)).unwrap();
        assert!(quality.epochs.is_empty());
        assert!(quality.spans.is_empty());
        assert_eq!(
            quality.overflow.outstanding_omitted_spans[QualityClass::ProcessingLoss.index()],
            1
        );
    }
}

#[cfg(all(test, feature = "ggml"))]
mod tests {
    use super::{LocalConfig, LocalTranscriber, models};

    #[test]
    fn ggml_file_validation_does_not_require_onnx_parakeet() {
        let dir = std::env::temp_dir().join(format!(
            "corti-ggml-model-validation-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(models::VAD_FILE), []).unwrap();
        std::fs::write(dir.join(models::GGML_FILE), []).unwrap();

        let ggml = LocalTranscriber::new(LocalConfig {
            model_dir: Some(dir.clone()),
            asr_engine: models::GGML_ASR_ENGINE.into(),
            ..LocalConfig::default()
        });
        ggml.validate_models().unwrap();

        let sherpa = LocalTranscriber::new(LocalConfig {
            model_dir: Some(dir.clone()),
            asr_engine: models::SHERPA_ASR_ENGINE.into(),
            ..LocalConfig::default()
        });
        assert!(sherpa.validate_models().is_err());

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    #[ignore = "needs the real GGUF/VAD/diarization models; set CORTI_VERIFY_MODEL_DIR"]
    fn ggml_live_engine_coexists_with_sherpa_diarizer() {
        let dir = std::path::PathBuf::from(
            std::env::var("CORTI_VERIFY_MODEL_DIR")
                .expect("set CORTI_VERIFY_MODEL_DIR to the model cache dir"),
        );
        let engine = LocalTranscriber::new(LocalConfig {
            model_dir: Some(dir),
            asr_engine: models::GGML_ASR_ENGINE.into(),
            diarize_far_end: true,
            ..LocalConfig::default()
        })
        .live_engine()
        .expect("load GGML ASR + sherpa VAD/diarizer");
        assert!(engine.diarizes_far_end());
        engine.channel().expect("spawn channel sharing GGML ASR");
    }
}
