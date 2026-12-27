//! Backend selection: turn a recording into a [`corti_core::DiarizedTranscript`].
//!
//! Both backends (`aws`, `local`) can be compiled in; which one runs is chosen at **runtime** from config
//! ([`AppConfig::transcribe_backend`], env `CORTI_TRANSCRIBE_BACKEND`) behind the single
//! [`corti_transcribe::Transcriber`] trait, so the pipeline stays backend-agnostic and a future settings
//! screen can switch backends live.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use corti_core::RecordingMeta;
use tracing::{error, info, warn};

use crate::checkpoint::AwsStaging;
use corti_transcribe::segment::{CleanupConfig, SpanEvidence, TextRule, cleanup_with_decisions};

use crate::config::{AppConfig, BackendChoice};

/// The transcription backend, built once at worker startup.
pub struct Backend {
    #[cfg_attr(not(any(feature = "aws", feature = "local")), allow(dead_code))]
    cfg: AppConfig,
    kind: BackendKind,
}

/// The concrete backend resolved at runtime among the compiled-in features.
enum BackendKind {
    #[cfg(test)]
    Scripted(Box<ScriptedDecode>),
    /// AWS Transcribe. Holds the SDK config (credential chain resolved once); `None` if it failed.
    /// Boxed: `SdkConfig` is large and would bloat the whole enum otherwise.
    #[cfg(feature = "aws")]
    Aws(Option<Box<aws_config::SdkConfig>>),
    /// Local on-device Parakeet backend (selected sherpa/CPU or transcribe.cpp/Metal runtime).
    #[cfg(feature = "local")]
    Local,
    /// The requested backend isn't compiled into this build; carries the reason for a clear error.
    Unavailable(&'static str),
}

#[cfg(test)]
type ScriptedDecode = dyn Fn(
        &Path,
        &RecordingMeta,
        &corti_core::QualityRecord,
    ) -> Result<corti_transcribe::TranscriptionOutcome>
    + Send
    + Sync;

impl Backend {
    #[cfg(test)]
    pub(crate) fn scripted(cfg: AppConfig, decode: Box<ScriptedDecode>) -> Self {
        Self {
            cfg,
            kind: BackendKind::Scripted(decode),
        }
    }
    pub(crate) fn identity(&self) -> FirstAsrBackend {
        match self.cfg.transcribe_backend {
            BackendChoice::Local => FirstAsrBackend::Local,
            BackendChoice::Aws => FirstAsrBackend::Aws,
        }
    }

    pub fn init(cfg: AppConfig) -> Self {
        let kind = match cfg.transcribe_backend {
            #[cfg(feature = "aws")]
            BackendChoice::Aws => BackendKind::Aws(build_sdk_config(&cfg).map(Box::new)),
            #[cfg(feature = "local")]
            BackendChoice::Local => BackendKind::Local,
            #[allow(unreachable_patterns)]
            _ => BackendKind::Unavailable(
                "requested transcription backend is not compiled into this build \
                 (enable the `aws` or `local` feature)",
            ),
        };
        if let BackendKind::Unavailable(reason) = &kind {
            error!(target: "corti::transcribe", "{reason}");
        }
        Self { cfg, kind }
    }

    /// Whether this backend's transcript timestamps may be compared against a `-aec-stats.json` sidecar.
    ///
    /// Only the local backend. AWS stays text-only by decision (#149 phase 3b): its jobs are the path where
    /// corti is least certain the audio it timestamped is the audio corti's own canceller produced, and the
    /// upside is nil — the shipping default is local, and a wrong answer here silently deletes transcript
    /// rows. A build with neither backend compiled in answers `false` and never gets that far anyway.
    pub fn audio_evidence_supported(&self) -> bool {
        match &self.kind {
            #[cfg(test)]
            BackendKind::Scripted(_) => false,
            #[cfg(feature = "aws")]
            BackendKind::Aws(_) => false,
            #[cfg(feature = "local")]
            BackendKind::Local => true,
            BackendKind::Unavailable(_) => false,
        }
    }

    /// The deterministic segment-cleanup rules this backend's config snapshot selects. Taken from the
    /// same immutable `AppConfig` the backend was built with, so a Settings edit mid-job cannot change the
    /// rules half-way through a transcript.
    pub fn cleanup_config(&self) -> CleanupConfig {
        self.cfg.cleanup_config()
    }

    /// Provenance with the recording's durable AEC execution record rather than current Settings.
    /// `audio_evidence` is the runtime answer from [`transcribe_recording`]: whether the segment cleanup
    /// actually had per-block AEC statistics for this recording.
    pub fn provenance_with_aec(
        &self,
        mode: corti_vagus::provenance::GenerationMode,
        aec: crate::provenance::AecExecution<'_>,
        audio_evidence: bool,
    ) -> corti_vagus::provenance::TranscriptProvenance {
        crate::provenance::from_config_with_aec(&self.cfg, mode, aec, audio_evidence)
    }

    /// Transcribe a recording into a diarized transcript using the runtime-selected backend. The durable
    /// pipeline supplies the stable name persisted on the recording row so retries reattach; explicit CLI
    /// runs pass `None` so `--redo --aws` always creates a fresh AWS attempt.
    pub fn transcribe_with_quality(
        &self,
        aws_job_name: Option<&str>,
        audio: &Path,
        meta: &RecordingMeta,
        quality: &corti_core::QualityRecord,
    ) -> Result<corti_transcribe::TranscriptionOutcome> {
        // The job name is only used by the AWS arm; keep it referenced for builds without that feature.
        let _ = (aws_job_name, quality);
        match &self.kind {
            #[cfg(test)]
            BackendKind::Scripted(decode) => decode(audio, meta, quality),
            #[cfg(feature = "aws")]
            BackendKind::Aws(sdk) => {
                self.transcribe_aws(sdk.as_deref(), aws_job_name, audio, meta, quality)
            }
            #[cfg(feature = "local")]
            BackendKind::Local => self.transcribe_local(audio, meta, quality),
            BackendKind::Unavailable(reason) => anyhow::bail!("{reason}"),
        }
    }

    #[cfg(feature = "aws")]
    fn transcribe_aws(
        &self,
        sdk: Option<&aws_config::SdkConfig>,
        job_name: Option<&str>,
        audio: &Path,
        meta: &RecordingMeta,
        quality: &corti_core::QualityRecord,
    ) -> Result<corti_transcribe::TranscriptionOutcome> {
        use anyhow::Context;
        use corti_transcribe::Transcriber;
        use corti_transcribe_aws::{AwsOptions, AwsTranscriber};

        let bucket = self
            .cfg
            .aws_bucket
            .clone()
            .context("no S3 bucket configured — export CORTI_AWS_BUCKET")?;
        let sdk = sdk.context("AWS SDK config unavailable (credential chain failed at startup)")?;
        let opts = AwsOptions {
            job_name: job_name.map(str::to_string),
            // A durable stable job is cleaned only after the app checkpoint is persisted. One-shot CLI
            // attempts have no reattachment owner, so the backend attempts cleanup on every outcome.
            delete_after: job_name.is_none(),
            language: self.cfg.language.clone(),
            ..AwsOptions::new(bucket)
        };
        Ok(AwsTranscriber::new(sdk, opts).transcribe_with_quality(audio, meta, quality)?)
    }

    /// Describe the exact cloud staging a durable attempt will own. The pipeline persists this before the
    /// backend can upload, then carries the same identity into its post-ASR checkpoint.
    pub fn aws_staging_for_attempt(&self, job_name: &str) -> Result<Option<AwsStaging>> {
        let _ = job_name;
        match &self.kind {
            #[cfg(test)]
            BackendKind::Scripted(_) => Ok(None),
            #[cfg(feature = "aws")]
            BackendKind::Aws(sdk) => {
                use anyhow::Context;
                use corti_transcribe_aws::AwsOptions;

                let bucket = self
                    .cfg
                    .aws_bucket
                    .clone()
                    .context("no S3 bucket configured for checkpoint cleanup")?;
                let sdk = sdk
                    .as_deref()
                    .context("AWS SDK config unavailable for checkpoint cleanup")?;
                let opts = AwsOptions::new(bucket.clone());
                Ok(Some(AwsStaging {
                    bucket,
                    key_prefix: opts.key_prefix,
                    job_name: job_name.to_string(),
                    region: sdk.region().map(|region| region.as_ref().to_string()),
                }))
            }
            #[cfg(feature = "local")]
            BackendKind::Local => Ok(None),
            BackendKind::Unavailable(_) => Ok(None),
        }
    }

    /// Remove the exact staged objects recorded by the durable checkpoint. This intentionally does not use
    /// the currently selected backend or bucket: users may switch to local transcription (or change buckets)
    /// while a filing retry is waiting. Cleanup completion is persisted by the caller before filing resumes.
    pub fn cleanup_after_checkpoint(&self, staging: &AwsStaging) -> Result<()> {
        let _ = staging;
        #[cfg(feature = "aws")]
        {
            use anyhow::Context;
            use corti_transcribe_aws::{AwsOptions, AwsTranscriber};

            let sdk = build_sdk_config_for_region(&self.cfg, staging.region.as_deref())
                .context("AWS SDK config unavailable for checkpoint cleanup")?;
            let opts = AwsOptions {
                key_prefix: staging.key_prefix.clone(),
                delete_after: false,
                ..AwsOptions::new(staging.bucket.clone())
            };
            Ok(AwsTranscriber::new(&sdk, opts).cleanup_staged(&staging.job_name)?)
        }
        #[cfg(not(feature = "aws"))]
        anyhow::bail!(
            "checkpoint requires AWS staged-object cleanup, but this build has no AWS backend"
        )
    }

    #[cfg(feature = "local")]
    fn transcribe_local(
        &self,
        audio: &Path,
        meta: &RecordingMeta,
        quality: &corti_core::QualityRecord,
    ) -> Result<corti_transcribe::TranscriptionOutcome> {
        use corti_transcribe::Transcriber;
        use corti_transcribe_local::{LocalConfig, LocalTranscriber};

        let cfg = LocalConfig {
            model_dir: self.cfg.local_model_dir.clone(),
            num_threads: self.cfg.local_threads,
            diarize_far_end: self.cfg.local_diarize_far_end,
            embedding_model: self.cfg.local_embedding_model.clone(),
            diarize_threshold: self.cfg.local_diarize_threshold,
            asr_engine: self.cfg.local_asr_engine.clone(),
            ggml_model: self.cfg.local_ggml_model.clone(),
            // VAD/diarizer fine-tuning knobs are exposed for the benchmark harness and default to the
            // shipping constants; the app keeps them at default until a tuned default is adopted.
            ..LocalConfig::default()
        };
        Ok(LocalTranscriber::new(cfg).transcribe_with_quality(audio, meta, quality)?)
    }
}

/// Identifies one transcription invocation for diagnostics and AWS idempotency.
pub struct TranscriptionAttempt<'a> {
    id: &'a str,
    aws_job_name: Option<&'a str>,
    quality: Option<&'a mut corti_core::QualityRecord>,
    capture_processing: Option<&'a corti_capture::CaptureProcessing>,
}

impl<'a> TranscriptionAttempt<'a> {
    /// Durable pipeline attempt: AWS retries reattach to the stable name persisted on the recording row.
    /// Ordinarily this is `id`; legacy `PendingNote` compatibility recovery uses a new name so it cannot
    /// reattach to an old completed job whose output predates checkpoint-safe cleanup.
    pub fn durable_named(id: &'a str, aws_job_name: &'a str) -> Self {
        Self {
            id,
            aws_job_name: Some(aws_job_name),
            quality: None,
            capture_processing: None,
        }
    }

    /// Explicit CLI attempt: keep the diagnostic id but mint a fresh AWS name.
    pub fn fresh(id: &'a str) -> Self {
        Self {
            id,
            aws_job_name: None,
            quality: None,
            capture_processing: None,
        }
    }

    pub fn with_quality(mut self, quality: &'a mut corti_core::QualityRecord) -> Self {
        self.quality = Some(quality);
        self
    }

    /// The selected recording's immutable processing marker, not a guess from its name or quality.
    pub fn with_capture_processing(
        mut self,
        processing: Option<&'a corti_capture::CaptureProcessing>,
    ) -> Self {
        self.capture_processing = processing;
        self
    }
}

/// One immutable whole-file fallback request. The lookahead is captured with the recording/config rather
/// than re-read when a durable retry eventually runs.
#[derive(Debug, Clone, PartialEq)]
pub struct OfflineAec {
    pub config: corti_aec::AecConfig,
    pub lookahead_seconds: f32,
}

impl OfflineAec {
    pub fn current(config: corti_aec::AecConfig) -> Self {
        Self {
            config,
            lookahead_seconds: corti_aec::configured_lookahead_seconds(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineAecOutcome {
    NotRequested,
    Applied,
    NotApplicable,
    Failed,
}

/// Recording-scoped ASR origin, carried in existing retry JSON and the filing checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FirstAsrBackend {
    Local,
    Aws,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryOrigin {
    Fresh,
    RecordedFirst(FirstAsrBackend),
    Retry(Option<FirstAsrBackend>),
}

impl RetryOrigin {
    pub(crate) fn first_backend(self, configured: FirstAsrBackend) -> Option<FirstAsrBackend> {
        match self {
            Self::Fresh => Some(configured),
            Self::RecordedFirst(origin) => Some(origin),
            Self::Retry(origin) => origin,
        }
    }

    /// An unknown automatic retry cannot authorize a backend transition, including a local decode.
    /// A changed configuration leaves a partial note with the explicit local redo path.
    pub(crate) fn selected_backend(self, configured: FirstAsrBackend) -> Result<FirstAsrBackend> {
        match (self, configured) {
            (Self::Fresh, backend) => Ok(backend),
            (Self::RecordedFirst(origin), backend) if origin == backend => Ok(backend),
            (Self::Retry(Some(FirstAsrBackend::Local)), FirstAsrBackend::Local) => {
                Ok(FirstAsrBackend::Local)
            }
            (Self::Retry(Some(FirstAsrBackend::Aws)), FirstAsrBackend::Aws) => {
                Ok(FirstAsrBackend::Aws)
            }
            _ => anyhow::bail!("retry_backend_not_authorized"),
        }
    }

    pub(crate) fn permits_hosted_final(self, selected: FirstAsrBackend) -> bool {
        matches!(self, Self::Fresh)
            || matches!(self, Self::RecordedFirst(origin) if origin == selected)
            || matches!(self, Self::Retry(Some(FirstAsrBackend::Aws)))
                && selected == FirstAsrBackend::Aws
    }

    /// One callable gate around the complete staging/ASR/hosted sequence. Synthetic callers can verify
    /// that refused origins never invoke any side effect without models or network access.
    pub(crate) fn dispatch<T>(
        self,
        configured: FirstAsrBackend,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.selected_backend(configured)?;
        operation()
    }
}

/// Storage status is separate from the frozen quality model: a finalized header alone is not a
/// successful capture publication, and batch decoding cannot repair that storage uncertainty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordingStorageStatus {
    LegacyUnknown,
    InProgress,
    Finalizing,
    AudioUnverified,
    FrameCountMismatch,
    InterruptedPublication,
    AudioDurable,
}

pub(crate) struct RecordingQuality {
    pub(crate) quality: corti_core::QualityRecord,
    pub(crate) storage_status: RecordingStorageStatus,
    /// Exact prior settled authority, compared under publication ownership after this attempt.
    pub(crate) settled_snapshot: Option<corti_core::QualityRecord>,
}

impl RecordingQuality {
    pub(crate) fn storage_complete(&self) -> bool {
        self.storage_status == RecordingStorageStatus::AudioDurable
    }

    /// Keep pre-AEC facts even if ASR fails. Print-only callers must not publish quality history.
    /// A second persistence failure is explicit without discarding the original backend error.
    pub(crate) fn retain_failed_attempt(
        &self,
        error: anyhow::Error,
        id: &str,
        audio: &Path,
        print_only: bool,
    ) -> anyhow::Error {
        if !print_only && persist_recording_quality(id, audio, self).is_err() {
            error.context("transcription failed; retaining offline observations also failed")
        } else {
            error.context("transcription failed")
        }
    }
}

/// Count validated PCM samples, rather than trusting the WAV header's declared duration. Memory use
/// stays constant even for a long recording; a truncated sample is a failed validation.
fn validated_wav_frames(audio: &Path) -> Result<u64> {
    let mut reader = hound::WavReader::open(audio).context("opening capture WAV for validation")?;
    let spec = reader.spec();
    anyhow::ensure!(
        spec.channels > 0 && spec.sample_rate > 0,
        "invalid capture WAV format"
    );
    let expected = u64::from(reader.len());
    anyhow::ensure!(
        expected % u64::from(spec.channels) == 0,
        "unaligned capture WAV"
    );
    let actual = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .try_fold(0u64, |count, sample| sample.map(|_| count + 1))?,
        hound::SampleFormat::Int => reader
            .samples::<i32>()
            .try_fold(0u64, |count, sample| sample.map(|_| count + 1))?,
    };
    anyhow::ensure!(actual == expected, "incomplete capture WAV data");
    Ok(actual / u64::from(spec.channels))
}

/// Read mandatory capture authority before every batch/retry/redo. The queue copy is immutable capture
/// provenance; settlement happens on this separate record and never overwrites that JSON column.
/// The mandatory envelope may also retain settled history after checkpoint/job cleanup.
pub(crate) fn load_recording_quality(
    id: &str,
    audio: &Path,
    capture: Option<&corti_capture::CaptureProcessing>,
) -> Result<RecordingQuality> {
    use corti_core::quality_store::{QualityReadStatus, load_quality};
    let frames = validated_wav_frames(audio).ok();
    // A retained clean derivative has the same frame timeline, but the mandatory authority is bound
    // to the original WAV name. Resolve only this recording's exact conventional derivative; never
    // discover siblings or borrow a similarly named recording's identity.
    let authority_audio = if audio.file_name().and_then(|name| name.to_str())
        == Some(format!("{id}-clean.wav").as_str())
    {
        audio.with_file_name(format!("{id}.wav"))
    } else {
        audio.to_path_buf()
    };
    let readout =
        load_quality(&authority_audio, id, frames).context("loading durable capture quality")?;
    let storage_status = match readout.status {
        QualityReadStatus::LegacyUnknown => RecordingStorageStatus::LegacyUnknown,
        QualityReadStatus::InProgress => RecordingStorageStatus::InProgress,
        QualityReadStatus::Finalizing => RecordingStorageStatus::Finalizing,
        QualityReadStatus::AudioUnverified => RecordingStorageStatus::AudioUnverified,
        QualityReadStatus::FrameCountMismatch => RecordingStorageStatus::FrameCountMismatch,
        QualityReadStatus::InterruptedPublication => RecordingStorageStatus::InterruptedPublication,
        QualityReadStatus::AudioDurable => RecordingStorageStatus::AudioDurable,
    };
    let mut quality = readout.quality().cloned().unwrap_or_default();
    if let Some(captured) = capture.and_then(|processing| processing.quality.as_ref()) {
        quality
            .merge_snapshot(captured)
            .context("conflicting capture quality histories")?;
    }
    if let Some(settled) = readout
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.settled_quality())
    {
        // Validate the immutable queue/capture union before selecting its newer settled history.
        // Normalization is only a containment comparison, never a new recovery decision.
        let mut captured_facts = quality.clone();
        let mut settled_facts = settled.clone();
        for facts in [&mut captured_facts, &mut settled_facts] {
            facts.resolve_processing_after_batch(
                corti_core::BatchRecoveryOutcome::SameBackendWholeFileSuccess,
            )?;
        }
        let expected = settled_facts.clone();
        settled_facts.merge_snapshot(&captured_facts)?;
        anyhow::ensure!(
            settled_facts == expected,
            "conflicting capture quality histories"
        );
        quality = settled.clone();
    }
    // Storage eligibility is independent of intrinsic source coverage. Projecting unfinished
    // storage into this record would persist temporary uncertainty after capture finalization.
    // Recovery checks storage_complete(); provenance/body project the separate storage status.
    Ok(RecordingQuality {
        quality,
        storage_status,
        settled_snapshot: readout
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.settled_quality())
            .cloned(),
    })
}

/// Retain known history before deleting transient carriers. Legacy audio with no quality facts keeps
/// its existing behavior; an absent authority can retain history only as explicitly legacy-unknown
/// storage. Neither that history nor a malformed existing envelope establishes capture authority.
pub(crate) fn persist_recording_quality(
    id: &str,
    audio: &Path,
    quality: &RecordingQuality,
) -> Result<()> {
    if quality.settled_snapshot.is_none() && quality.quality == corti_core::QualityRecord::default()
    {
        return Ok(());
    }
    let authority_audio = if audio.file_name().and_then(|name| name.to_str())
        == Some(format!("{id}-clean.wav").as_str())
    {
        audio.with_file_name(format!("{id}.wav"))
    } else {
        audio.to_path_buf()
    };
    corti_core::quality_store::persist_settled_quality(
        &authority_audio,
        id,
        quality.settled_snapshot.as_ref(),
        &quality.quality,
    )
    .context("retaining settled recording quality")
}

/// Parse and validate a queue row's versioned capture-processing record. `None` is a legacy pre-marker row.
pub fn decode_capture_processing(
    raw: Option<&str>,
) -> Result<Option<corti_capture::CaptureProcessing>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let processing: corti_capture::CaptureProcessing =
        serde_json::from_str(raw).map_err(|_| anyhow::anyhow!("invalid_capture_processing"))?;
    processing.validate()?;
    Ok(Some(processing))
}

/// Decide whether a retained recording needs a safe whole-file pass. Marker-less rows preserve the old
/// behavior for upgrades; a factory failure is wholly raw and uses its original settings; fully applied,
/// intentionally disabled, tap-only, and mixed/degraded files must not be processed twice.
pub fn recording_aec_plan(
    processing: Option<&corti_capture::CaptureProcessing>,
    legacy_enabled: bool,
    legacy_config: &corti_aec::AecConfig,
    already_clean: bool,
) -> Option<OfflineAec> {
    if already_clean {
        return None;
    }
    match processing.map(|p| &p.aec) {
        Some(corti_capture::CaptureAecState::RawFallback {
            config,
            lookahead_seconds,
        }) => Some(OfflineAec {
            config: config.clone(),
            lookahead_seconds: *lookahead_seconds,
        }),
        Some(
            corti_capture::CaptureAecState::Disabled
            | corti_capture::CaptureAecState::NotApplicable
            | corti_capture::CaptureAecState::Applied { .. }
            | corti_capture::CaptureAecState::Degraded { .. },
        ) => None,
        None if legacy_enabled => Some(OfflineAec::current(legacy_config.clone())),
        None => None,
    }
}

/// Fold the AEC's per-block record over `[start, end]` into the four numbers the segment cleanup asks for
/// (#149 phase 3b). `corti-transcribe` deliberately does not depend on `corti-aec`, so the adaptation
/// happens here, in the one crate that already links both.
///
/// `blocks` must be sorted by `t_start_secs`, which every producer of them is: the ring drains in order and
/// the sidecar is written in drain order.
pub fn span_evidence(
    blocks: &[corti_aec::BlockStats],
    start: f64,
    end: f64,
) -> Option<SpanEvidence> {
    let s = corti_aec::span_stats(blocks, start, end)?;
    Some(SpanEvidence {
        mic_db: s.mean_mic_db,
        echo_estimate_db: s.mean_echo_estimate_db,
        double_talk_fraction: s.double_talk_fraction,
        blocks: s.blocks,
    })
}

/// Read the `-aec-stats.json` sidecar written beside a recording, if there is one.
///
/// Absent is the ordinary case, not an error: the AWS backend has no canceller, foreign audio never had
/// one, and a capture whose AEC was disabled wrote no sidecar. A *corrupt* or wrong-schema sidecar is
/// logged and treated as absent — suspected text duplicates are retained, rather than failing a
/// transcription over a diagnostic file or deleting speech without acoustic evidence.
fn load_aec_block_stats(path: &Path) -> Option<Vec<corti_aec::BlockStats>> {
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice::<corti_capture::AecStatsFile>(&bytes) {
        Ok(record) if record.schema_version == corti_capture::AEC_STATS_SCHEMA_VERSION => {
            info!(
                target: "corti::transcribe",
                path = %path.display(),
                blocks = record.blocks.len(),
                dropped = record.stats_dropped,
                delay_samples = record.delay_samples as u64,
                "AEC block statistics available as cleanup evidence"
            );
            Some(record.blocks)
        }
        Ok(record) => {
            warn!(
                target: "corti::transcribe",
                path = %path.display(),
                schema_version = record.schema_version,
                "ignoring an AEC statistics sidecar written by a different schema"
            );
            None
        }
        Err(e) => {
            warn!(
                target: "corti::transcribe",
                path = %path.display(),
                error = %e,
                "ignoring an unreadable AEC statistics sidecar"
            );
            None
        }
    }
}

/// Optionally run the file-to-file AEC pass, then transcribe with the runtime-selected `backend`. This is
/// the tray-free, queue-free transcription core shared by the pipeline worker
/// ([`crate::pipeline::transcribe_and_file`]) and the `--redo`/`--input` CLI ([`crate::cli`]). Returns the
/// transcript/decode quality outcome plus the audio path actually fed to the backend (the cleaned WAV when AEC ran, else the raw
/// input) for logging, and whether the cleanup had per-block AEC statistics to work from. Persisting any
/// transcript sidecar is a caller's concern, not this primitive's.
///
/// `aec` is `Some` for foreign audio, marker-less legacy rows, or a positively identified wholly-raw
/// writer fallback. Applied/degraded/disabled captures pass `None` to avoid changing their retained audio.
/// A tap-only input is handled as `NotApplicable`; an AEC error becomes `Failed` and falls back to raw,
/// while only a genuine backend transcription failure is returned as `Err`.
pub fn transcribe_recording(
    backend: &Backend,
    aec: Option<&OfflineAec>,
    attempt: TranscriptionAttempt<'_>,
    meta: &RecordingMeta,
    raw_audio: &Path,
) -> Result<(
    corti_transcribe::TranscriptionOutcome,
    PathBuf,
    OfflineAecOutcome,
    bool,
)> {
    transcribe_recording_with_evidence(backend, aec, attempt, meta, raw_audio, None)
}

/// The retained-recording caller alone owns the optional local evidence session. Read-only CLI
/// calls keep using the original wrapper above; the backend never sees evidence content or paths.
pub(crate) fn transcribe_recording_with_evidence(
    backend: &Backend,
    aec: Option<&OfflineAec>,
    attempt: TranscriptionAttempt<'_>,
    meta: &RecordingMeta,
    raw_audio: &Path,
    evidence_request: Option<crate::evidence::integration::BatchRequest<'_>>,
) -> Result<(
    corti_transcribe::TranscriptionOutcome,
    PathBuf,
    OfflineAecOutcome,
    bool,
)> {
    // The caller keeps observations even when AEC output or the backend fails. Its existing durable
    // quality owner decides whether to retain them; CLI print mode remains read-only.
    let mut unknown_quality = corti_core::QualityRecord::default();
    let observed_quality = attempt.quality.unwrap_or(&mut unknown_quality);
    // Clean speaker bleed on disk before transcription (backend-agnostic). The input file is never
    // touched. A tap-only ("webinar") recording has no mic track, so AEC is skipped deliberately (not an
    // error); a genuine AEC failure falls back to the raw recording so the pipeline never stalls.
    let (input, aec_outcome): (PathBuf, OfflineAecOutcome) = if let Some(aec) = aec {
        // Ask for the per-block record while we are running the filter anyway: it is the only chance this
        // path gets, and it is what lets the echo pass tell a residual-bleed row from a coincidence
        // (#149 phase 3b). The cleaned WAV is byte-identical either way.
        match corti_capture::write_clean_wav_with_quality(
            raw_audio,
            &aec.config,
            aec.lookahead_seconds,
            corti_capture::AecStatsSidecar::Write,
            Some(observed_quality),
            attempt.capture_processing,
        ) {
            Ok(Some(clean)) => {
                info!(
                    target: "corti::transcribe",
                    job_id = %attempt.id,
                    aec = true,
                    input = %raw_audio.display(),
                    output = %clean.display(),
                    "AEC ran — cleaned recording"
                );
                (clean, OfflineAecOutcome::Applied)
            }
            Ok(None) => {
                // Tap-only ("webinar"/listen-only) recording: no mic, nothing to cancel.
                info!(
                    target: "corti::transcribe",
                    job_id = %attempt.id,
                    aec = false,
                    input = %raw_audio.display(),
                    "tap-only recording — no mic track to clean; skipping AEC"
                );
                (raw_audio.to_path_buf(), OfflineAecOutcome::NotApplicable)
            }
            Err(e) => {
                warn!(
                    target: "corti::transcribe",
                    job_id = %attempt.id,
                    aec = false,
                    input = %raw_audio.display(),
                    error = %format!("{e:#}"),
                    "AEC failed; using the raw recording"
                );
                (raw_audio.to_path_buf(), OfflineAecOutcome::Failed)
            }
        }
    } else {
        (raw_audio.to_path_buf(), OfflineAecOutcome::NotRequested)
    };

    let mut outcome =
        backend.transcribe_with_quality(attempt.aws_job_name, &input, meta, observed_quality)?;
    let transcript = &mut outcome.transcript;

    // Deterministic segment cleanup (#149) on the merged timeline the backend returned — the one place
    // where the two channels can see each other. This covers local, AWS and `corti --input`, and runs
    // before the transcript reaches the checkpoint, the note, or the LLM tier.
    //
    // The `-aec-stats.json` sidecar always sits beside the **raw** recording (`write_clean_wav*` names it
    // from its input), whether it was written by the pass above or by the capture writer, so one lookup
    // covers both. Its block times are on the cleaned timeline, which is the timeline the backend just
    // timestamped — one emitted sample per input sample, lookahead already subtracted.
    let blocks = backend
        .audio_evidence_supported()
        .then(|| load_aec_block_stats(&corti_capture::aec_stats_path(raw_audio)))
        .flatten();
    let audio_evidence = blocks.is_some();
    let mut recording = evidence_request.as_ref().and_then(|request| {
        let execution = if let Some(aec) = aec {
            crate::provenance::AecExecution::Offline {
                config: &aec.config,
                lookahead_seconds: aec.lookahead_seconds,
                outcome: aec_outcome,
                capture_fallback: request.capture.is_some_and(|capture| {
                    matches!(
                        capture.aec,
                        corti_capture::CaptureAecState::RawFallback { .. }
                    )
                }),
            }
        } else if request.already_clean {
            match request.capture.map(|capture| &capture.aec) {
                Some(corti_capture::CaptureAecState::RawFallback {
                    config,
                    lookahead_seconds,
                }) => crate::provenance::AecExecution::Offline {
                    config,
                    lookahead_seconds: *lookahead_seconds,
                    outcome: OfflineAecOutcome::Applied,
                    capture_fallback: true,
                },
                _ => crate::provenance::AecExecution::PreprocessedUnknown,
            }
        } else if let Some(capture) = request.capture {
            crate::provenance::AecExecution::Capture(capture)
        } else {
            crate::provenance::AecExecution::Disabled
        };
        let provenance = backend.provenance_with_aec(
            corti_vagus::provenance::GenerationMode::Batch,
            execution,
            audio_evidence,
        );
        match crate::evidence::integration::Run::begin(attempt.id, meta, &provenance) {
            Ok(run) => Some(run),
            Err(_) => {
                crate::evidence::unavailable();
                None
            }
        }
    });
    let cleanup_cfg = backend.cleanup_config();
    // The learned lexicon is the last pass (`corti --review` grows it); it runs even when every
    // structural knob is off, so a hand-disabled cleanup still applies the owner's corrections.
    let lexicon = match &backend.kind {
        #[cfg(test)]
        BackendKind::Scripted(_) => None,
        _ => crate::lexicon::load_compiled(),
    };
    if !cleanup_cfg.is_noop() || lexicon.is_some() || recording.is_some() {
        let segments_in = transcript.segments.len();
        let segments_taken = std::mem::take(&mut transcript.segments);
        let rule = lexicon.as_ref().map(|lexicon| lexicon as &dyn TextRule);
        let get_audio = |start: f64, end: f64| {
            blocks
                .as_deref()
                .and_then(|blocks| span_evidence(blocks, start, end))
        };
        let audio = blocks.as_ref().map(|_| {
            &get_audio as &dyn Fn(f64, f64) -> Option<corti_transcribe::segment::SpanEvidence>
        });
        let (segments, stats, decisions, omitted) = if let Some(run) = recording.as_mut() {
            let request = evidence_request
                .as_ref()
                .expect("recording has its evidence request");
            let signal = crate::evidence::integration::batch_signal(
                request.capture,
                aec,
                aec_outcome,
                observed_quality,
                request.already_clean,
            );
            let (segments, stats) = run.cleanup(
                segments_taken,
                &cleanup_cfg,
                audio,
                rule,
                request.kind,
                signal,
                backend.identity() == FirstAsrBackend::Local,
            );
            let (decisions, omitted) = run.decision_counts();
            (segments, stats, decisions, omitted)
        } else {
            let result = cleanup_with_decisions(segments_taken, &cleanup_cfg, &[], audio, rule);
            let decisions = result.decisions.entries().len();
            let omitted = result.decisions.omitted as u64;
            (result.segments, result.stats, decisions, omitted)
        };
        transcript.segments = segments;
        info!(
            target: "corti::transcribe",
            job_id = %attempt.id,
            segments_in,
            segments_out = transcript.segments.len(),
            audio_evidence,
            echo_dropped_me = stats.echo_dropped_me,
            echo_dropped_them = stats.echo_dropped_them,
            echo_dropped_audio = stats.echo_dropped_audio,
            merged = stats.merged,
            backchannels_dropped = stats.backchannels_dropped,
            fillers_removed = stats.fillers_removed,
            stutters_collapsed = stats.stutters_collapsed,
            lexicon_applied = stats.lexicon_applied,
            cleanup_decisions = decisions,
            cleanup_decisions_omitted = omitted,
            "segment cleanup applied"
        );
    }

    if let Some(request) = evidence_request {
        *request.output = recording;
    }

    Ok((outcome, input, aec_outcome, audio_evidence))
}

/// Whether an env var is set and non-empty (after trim) — the conventional "this is configured" test, and
/// the signal that an AWS-native env var should take precedence over our saved config.
#[cfg(feature = "aws")]
pub(crate) fn env_present(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| !v.trim().is_empty())
}

/// Build a `ConfigLoader` that applies the app's saved profile/region as **fallbacks behind** the AWS
/// environment, matching standard CLI/SDK precedence. Sync + IO-free: the credential-resolving `.load()` is
/// driven by the caller on whatever runtime it has.
#[cfg(feature = "aws")]
pub(crate) fn configure_loader(cfg: &AppConfig) -> aws_config::ConfigLoader {
    use aws_config::{BehaviorVersion, Region};

    let mut loader = aws_config::defaults(BehaviorVersion::latest());

    // Region: our value only when the environment doesn't set one.
    if !(env_present("AWS_REGION") || env_present("AWS_DEFAULT_REGION"))
        && let Some(region) = cfg.aws_region.as_deref().filter(|s| !s.is_empty())
    {
        loader = loader.region(Region::new(region.to_string()));
    }

    // Profile: our value only when neither env static creds nor AWS_PROFILE are present (either would win in
    // the credential chain regardless).
    if !env_present("AWS_ACCESS_KEY_ID")
        && !env_present("AWS_PROFILE")
        && let Some(profile) = cfg.aws_profile.as_deref().filter(|s| !s.is_empty())
    {
        loader = loader.profile_name(profile.to_string());
    }

    loader
}

/// Resolve the AWS credential chain once at startup, on a throwaway current-thread runtime. The backend
/// itself spins its own runtime for the actual S3/Transcribe calls; this only builds the shared `SdkConfig`.
///
/// Do NOT call this from inside an existing tokio runtime (e.g. the async `verify_aws` command) — the inner
/// `block_on` panics there. Async callers await `configure_loader(cfg).load()` directly instead.
#[cfg(feature = "aws")]
fn build_sdk_config(cfg: &AppConfig) -> Option<aws_config::SdkConfig> {
    build_sdk_config_for_region(cfg, None)
}

/// Build an SDK config for cleanup, pinning the checkpoint's original region after applying the normal
/// credential/profile chain. This keeps a later region-setting change from addressing the old bucket with
/// the wrong regional client.
#[cfg(feature = "aws")]
fn build_sdk_config_for_region(
    cfg: &AppConfig,
    region: Option<&str>,
) -> Option<aws_config::SdkConfig> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| error!(target: "corti::transcribe", error = %e, "could not build tokio runtime for AWS config"))
        .ok()?;
    let mut loader = configure_loader(cfg);
    if let Some(region) = region.filter(|region| !region.is_empty()) {
        loader = loader.region(aws_config::Region::new(region.to_string()));
    }
    Some(rt.block_on(loader.load()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_recording_path_invokes_scripted_backend_once_and_keeps_partial_output() {
        use corti_core::{
            DiarizedTranscript, OwningApp, QualityCause, QualityClass, QualityResolution,
            QualityStage, QualityTrack, Speaker, TranscriptSegment,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let expected = DiarizedTranscript::new(vec![TranscriptSegment {
            speaker: Speaker::Me,
            start: 1.25,
            end: 1.75,
            text: "Synthetic surviving batch region.".into(),
        }]);
        let returned = expected.clone();
        let backend = Backend::scripted(
            AppConfig {
                transcribe_backend: BackendChoice::Local,
                aec_enabled: false,
                ..Default::default()
            },
            Box::new(move |_, _, quality| {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut quality = quality.clone();
                corti_core::insert_retained_processing_loss(
                    &mut quality,
                    16,
                    32,
                    QualityTrack::Mic,
                    QualityCause::DecodeFailure,
                    QualityStage::Batch,
                )?;
                Ok(corti_transcribe::TranscriptionOutcome {
                    transcript: returned.clone(),
                    quality,
                    decode_complete: false,
                })
            }),
        );
        let mut quality = corti_core::QualityRecord::observed();
        quality
            .insert_epoch(corti_core::CaptureEpoch {
                id: 0,
                source_start_ns: Some(0),
                source_rate_hz: 16_000,
                source_frame_base: 0,
                retained_start_frame: 0,
                retained_rate_hz: 16_000,
                mic_channels: 1,
                tap_channels: 1,
                reason: corti_core::CaptureEpochReason::Start,
            })
            .unwrap();
        let audio = PathBuf::from("/synthetic-quality-test/recording.wav");
        let meta = RecordingMeta {
            started_at: chrono::Local::now(),
            ended_at: None,
            owning_app: OwningApp::unknown(),
            audio_path: audio.clone(),
        };
        let (outcome, used, aec, evidence) = transcribe_recording(
            &backend,
            None,
            TranscriptionAttempt::fresh("synthetic").with_quality(&mut quality),
            &meta,
            &audio,
        )
        .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "production recording and backend dispatch must invoke ASR once"
        );
        assert_eq!(outcome.transcript, expected);
        assert!(!outcome.decode_complete);
        assert_eq!(used, audio);
        assert_eq!(aec, OfflineAecOutcome::NotRequested);
        assert!(!evidence);
        assert!(
            quality.spans.is_empty(),
            "immutable capture input stays unchanged"
        );
        let span = outcome.quality.spans[0];
        assert_eq!((span.start_frame, span.end_frame), (16, 32));
        assert_eq!(span.stage, QualityStage::Batch);
        assert_eq!(span.class, QualityClass::ProcessingLoss);
        assert_eq!(span.resolution, QualityResolution::Outstanding);
    }

    #[test]
    fn retry_backend_guard_precedes_audio_and_text_egress() {
        use FirstAsrBackend::{Aws, Local};
        for backend in [Aws, Local] {
            assert_eq!(
                RetryOrigin::Fresh.selected_backend(backend).unwrap(),
                backend
            );
            assert_eq!(
                RetryOrigin::Retry(Some(backend))
                    .selected_backend(backend)
                    .unwrap(),
                backend
            );
        }
        assert!(
            RetryOrigin::Retry(Some(Local))
                .selected_backend(Aws)
                .is_err()
        );
        assert!(
            RetryOrigin::Retry(Some(Aws))
                .selected_backend(Local)
                .is_err()
        );
        assert!(RetryOrigin::Retry(None).selected_backend(Aws).is_err());
        assert!(RetryOrigin::Retry(None).selected_backend(Local).is_err());
        assert!(!RetryOrigin::Retry(None).permits_hosted_final(Local));
        assert!(!RetryOrigin::Retry(Some(Local)).permits_hosted_final(Local));
    }

    #[test]
    fn malformed_capture_carriers_never_echo_untrusted_values_in_error_chains() {
        for raw in [
            r#"{"schema_version":1,"aec":{"state":"SYNTHETIC_PRIVATE_SENTINEL"}}"#,
            r#"{"schema_version":1,"aec":{"state":"disabled"},"quality":{"coverage":"SYNTHETIC_PRIVATE_SENTINEL"}}"#,
            r#"{"schema_version":"SYNTHETIC_PRIVATE_SENTINEL","aec":{"state":"disabled"}}"#,
        ] {
            let error = decode_capture_processing(Some(raw)).unwrap_err();
            assert_eq!(format!("{error:#}"), "invalid_capture_processing");
        }
    }

    fn quality_fixture() -> corti_core::QualityRecord {
        use corti_core::{
            CaptureEpoch, CaptureEpochReason, QualityCause, QualityClass, QualityRecord,
            QualityResolution, QualitySpan, QualityStage, QualityTrack,
        };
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
            .insert_span(QualitySpan {
                epoch: 0,
                start_frame: 2,
                end_frame: 4,
                track: QualityTrack::Both,
                cause: QualityCause::RingOverflow,
                class: QualityClass::SourceLoss,
                stage: QualityStage::Capture,
                resolution: QualityResolution::Outstanding,
            })
            .unwrap();
        quality
            .insert_epoch(CaptureEpoch {
                id: 1,
                source_start_ns: Some(90_000_000_000),
                source_rate_hz: 16_000,
                source_frame_base: 0,
                retained_start_frame: 8,
                retained_rate_hz: 16_000,
                mic_channels: 1,
                tap_channels: 1,
                reason: CaptureEpochReason::HostDiscontinuity,
            })
            .unwrap();
        quality
    }

    fn synthetic_wav(audio: &Path, frames: u32) {
        let mut writer = hound::WavWriter::create(
            audio,
            hound::WavSpec {
                channels: 2,
                sample_rate: 16_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            },
        )
        .unwrap();
        for frame in 0..frames {
            writer.write_sample(frame as f32 / 100.0).unwrap();
            writer.write_sample(-(frame as f32) / 100.0).unwrap();
        }
        writer.finalize().unwrap();
    }

    #[test]
    fn offline_observations_survive_backend_error_and_print_retention_is_read_only() {
        use corti_core::quality_store::{QualityStore, quality_sidecar_path};
        use corti_core::{
            ActivityBlock, ActivityInput, ActivityScope, ChannelActivity, FarReference,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for (succeeds, print_only) in [(false, false), (false, true), (true, false)] {
            let dir = std::env::temp_dir().join(format!(
                "corti-offline-backend-{succeeds}-{print_only}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let audio = dir.join("recording.wav");
            let mut captured = quality_fixture();
            captured.spans.clear();
            captured.epochs.truncate(1);
            let mic: Vec<_> = (0..16).map(|index| index as f32 / 100.0).collect();
            let tap: Vec<_> = mic.iter().map(|sample| -sample).collect();
            let mut tracker = ChannelActivity::new(
                ActivityScope::Capture,
                ActivityInput::new([8; 32], 16_000).unwrap(),
            )
            .unwrap();
            tracker
                .push(
                    ActivityBlock {
                        epoch: captured.epochs[0],
                        retained_start: 0,
                        mic: &mic,
                        tap: &tap,
                        unavailable: Some(&[]),
                    },
                    &mut captured,
                )
                .unwrap();
            tracker.finish(Some(16), &mut captured).unwrap();
            let mut store = QualityStore::begin(&audio, "recording", &captured).unwrap();
            synthetic_wav(&audio, 16);
            store.prepare_finalization(&captured, 16).unwrap();
            store.complete_after_audio_sync(16).unwrap();
            drop(store);
            let sidecar = quality_sidecar_path(&audio).unwrap();
            let before = std::fs::read(&sidecar).unwrap();
            let mut quality = load_recording_quality("recording", &audio, None).unwrap();
            let aec = OfflineAec {
                config: corti_aec::AecConfig {
                    filter_len: 256,
                    ..Default::default()
                },
                lookahead_seconds: 0.1,
            };
            let processing = corti_capture::CaptureProcessing {
                schema_version: corti_capture::CAPTURE_PROCESSING_SCHEMA_VERSION,
                aec: corti_capture::CaptureAecState::RawFallback {
                    config: aec.config.clone(),
                    lookahead_seconds: aec.lookahead_seconds,
                },
                quality: Some(captured),
            };
            let clean = corti_capture::write_clean_wav_with_lookahead(
                &audio,
                &aec.config,
                aec.lookahead_seconds,
            )
            .unwrap()
            .unwrap();
            let expected_pcm = std::fs::read(&clean).unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let backend = Backend::scripted(
                AppConfig {
                    transcribe_backend: BackendChoice::Local,
                    ..Default::default()
                },
                Box::new(move |input, _, quality| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(input, clean);
                    assert_eq!(std::fs::read(input).unwrap(), expected_pcm);
                    assert_eq!(
                        quality.activity.get(ActivityScope::Offline).far_reference(),
                        FarReference::Present
                    );
                    assert!(!quality.requires_batch_recovery());
                    if !succeeds {
                        anyhow::bail!("synthetic backend failure");
                    }
                    Ok(corti_transcribe::TranscriptionOutcome {
                        transcript: corti_core::DiarizedTranscript::new(Vec::new()),
                        quality: quality.clone(),
                        decode_complete: true,
                    })
                }),
            );
            let meta = RecordingMeta {
                started_at: chrono::Local::now(),
                ended_at: None,
                owning_app: corti_core::OwningApp::unknown(),
                audio_path: audio.clone(),
            };
            let result = transcribe_recording(
                &backend,
                Some(&aec),
                TranscriptionAttempt::fresh("recording")
                    .with_capture_processing(Some(&processing))
                    .with_quality(&mut quality.quality),
                &meta,
                &audio,
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(backend.identity(), FirstAsrBackend::Local);
            assert_eq!(
                quality
                    .quality
                    .activity
                    .get(ActivityScope::Offline)
                    .far_reference(),
                FarReference::Present
            );
            if let Err(error) = result {
                let error = quality.retain_failed_attempt(error, "recording", &audio, print_only);
                assert_eq!(
                    format!("{error:#}"),
                    "transcription failed: synthetic backend failure"
                );
                if print_only {
                    assert_eq!(std::fs::read(&sidecar).unwrap(), before);
                    assert!(
                        load_recording_quality("recording", &audio, None)
                            .unwrap()
                            .settled_snapshot
                            .is_none()
                    );
                } else {
                    let restored = load_recording_quality("recording", &audio, None).unwrap();
                    assert_eq!(restored.quality, quality.quality);
                    assert!(restored.storage_complete());
                    // A stale compare-and-swap failure is explicit, while the backend cause survives.
                    let error = quality.retain_failed_attempt(
                        anyhow::anyhow!("synthetic original"),
                        "recording",
                        &audio,
                        false,
                    );
                    assert_eq!(
                        format!("{error:#}"),
                        "transcription failed; retaining offline observations also failed: synthetic original"
                    );
                }
            } else {
                let (decoded, _, outcome, _) = result.unwrap();
                assert_eq!(outcome, OfflineAecOutcome::Applied);
                assert_eq!(decoded.quality, quality.quality);
                assert!(decoded.decode_complete);
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn recovery_loads_exact_source_history_before_and_after_durable_publication() {
        use corti_core::quality_store::QualityStore;
        use corti_core::{BatchRecoveryOutcome, SourceCompleteness};
        let dir =
            std::env::temp_dir().join(format!("corti-quality-recovery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("recording.wav");
        let captured = quality_fixture();
        let mut store = QualityStore::begin(&audio, "recording", &captured).unwrap();
        synthetic_wav(&audio, 16);
        store.prepare_finalization(&captured, 16).unwrap();
        let before = load_recording_quality("recording", &audio, None).unwrap();
        assert_eq!(before.storage_status, RecordingStorageStatus::Finalizing);
        assert!(!before.storage_complete());
        assert_eq!(before.quality.epochs, captured.epochs);
        assert_eq!(before.quality.spans, captured.spans);
        store.complete_after_audio_sync(16).unwrap();
        let mut recovered = load_recording_quality("recording", &audio, None).unwrap();
        assert!(recovered.storage_complete());
        assert_eq!(recovered.quality, captured);
        recovered
            .quality
            .resolve_processing_after_batch(BatchRecoveryOutcome::SameBackendWholeFileSuccess)
            .unwrap();
        assert_eq!(
            recovered.quality.source_completeness(),
            SourceCompleteness::Incomplete
        );
        assert_eq!(
            recovered.quality.epochs[1].source_start_ns,
            Some(90_000_000_000)
        );
        assert!(load_recording_quality("another-recording", &audio, None).is_err());
        synthetic_wav(&audio, 15);
        let mismatch = load_recording_quality("recording", &audio, None).unwrap();
        assert_eq!(
            mismatch.storage_status,
            RecordingStorageStatus::FrameCountMismatch
        );
        assert!(!mismatch.storage_complete());
        assert_eq!(mismatch.quality.spans, captured.spans);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wav_validation_detects_physical_truncation_and_missing_authority_stays_unknown() {
        let dir =
            std::env::temp_dir().join(format!("corti-quality-truncated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("recording.wav");
        synthetic_wav(&audio, 16);
        assert_eq!(validated_wav_frames(&audio).unwrap(), 16);
        let missing = load_recording_quality("recording", &audio, None).unwrap();
        assert_eq!(
            missing.quality.source_completeness(),
            corti_core::SourceCompleteness::Unknown
        );
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&audio)
            .unwrap();
        file.set_len(file.metadata().unwrap().len() - 4).unwrap();
        assert!(validated_wav_frames(&audio).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn known_clean_derivative_validates_against_original_quality_binding_after_raw_expiry() {
        let dir = std::env::temp_dir().join(format!("corti-quality-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("recording.wav");
        let clean = corti_capture::clean_wav_path(&raw);
        let quality = quality_fixture();
        let mut store =
            corti_core::quality_store::QualityStore::begin(&raw, "recording", &quality).unwrap();
        synthetic_wav(&raw, 16);
        store.prepare_finalization(&quality, 16).unwrap();
        store.complete_after_audio_sync(16).unwrap();
        synthetic_wav(&clean, 16);
        std::fs::remove_file(&raw).unwrap();
        let recovered = load_recording_quality("recording", &clean, None).unwrap();
        assert!(recovered.storage_complete());
        assert_eq!(recovered.quality, quality);
        synthetic_wav(&clean, 15);
        assert_eq!(
            load_recording_quality("recording", &clean, None)
                .unwrap()
                .storage_status,
            RecordingStorageStatus::FrameCountMismatch
        );
        assert!(
            !load_recording_quality("another", &clean, None)
                .unwrap()
                .storage_complete()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn applied(config: corti_aec::AecConfig) -> corti_capture::CaptureProcessing {
        corti_capture::CaptureProcessing {
            schema_version: corti_capture::CAPTURE_PROCESSING_SCHEMA_VERSION,
            quality: None,
            aec: corti_capture::CaptureAecState::Applied {
                config,
                lookahead_seconds: 7.0,
            },
        }
    }

    #[test]
    fn legacy_rows_keep_the_offline_upgrade_path_but_marked_clean_rows_do_not() {
        let cfg = corti_aec::AecConfig::default();
        let legacy = recording_aec_plan(None, true, &cfg, false).unwrap();
        assert_eq!(legacy.config, cfg);
        assert!(recording_aec_plan(None, true, &cfg, true).is_none());
        assert!(recording_aec_plan(Some(&applied(cfg.clone())), true, &cfg, false).is_none());
        for aec in [
            corti_capture::CaptureAecState::Disabled,
            corti_capture::CaptureAecState::NotApplicable,
            corti_capture::CaptureAecState::Degraded {
                config: cfg.clone(),
                lookahead_seconds: 5.0,
            },
        ] {
            let processing = corti_capture::CaptureProcessing {
                schema_version: corti_capture::CAPTURE_PROCESSING_SCHEMA_VERSION,
                quality: None,
                aec,
            };
            assert!(recording_aec_plan(Some(&processing), true, &cfg, false).is_none());
        }
    }

    #[test]
    fn raw_factory_fallback_reuses_capture_time_settings() {
        let current = corti_aec::AecConfig::default();
        let mut captured = current.clone();
        captured.filter_len = 4_096;
        let processing = corti_capture::CaptureProcessing {
            schema_version: corti_capture::CAPTURE_PROCESSING_SCHEMA_VERSION,
            quality: None,
            aec: corti_capture::CaptureAecState::RawFallback {
                config: captured.clone(),
                lookahead_seconds: 9.0,
            },
        };
        let plan = recording_aec_plan(Some(&processing), false, &current, false).unwrap();
        assert_eq!(plan.config, captured);
        assert_eq!(plan.lookahead_seconds, 9.0);
    }

    #[test]
    fn capture_processing_json_round_trips_and_rejects_unknown_versions() {
        let processing = applied(corti_aec::AecConfig::default());
        let json = serde_json::to_string(&processing).unwrap();
        assert_eq!(
            decode_capture_processing(Some(&json)).unwrap(),
            Some(processing.clone())
        );
        let newer = json.replace("\"schema_version\":1", "\"schema_version\":999");
        assert!(decode_capture_processing(Some(&newer)).is_err());
    }

    fn block(
        t_start_secs: f64,
        mic_energy: f32,
        echo_estimate_energy: f32,
    ) -> corti_aec::BlockStats {
        corti_aec::BlockStats {
            t_start_secs,
            mic_energy,
            far_energy: 1.0,
            echo_estimate_energy,
            error_energy: mic_energy,
            double_talk: false,
            suppressed: true,
        }
    }

    fn stats_file(blocks: Vec<corti_aec::BlockStats>) -> corti_capture::AecStatsFile {
        corti_capture::AecStatsFile {
            schema_version: corti_capture::AEC_STATS_SCHEMA_VERSION,
            source: "recording.wav".into(),
            sample_rate: 48_000,
            frames: 48_000,
            lookahead_seconds: 7.0,
            config: corti_aec::AecConfig::default(),
            delay_samples: 128,
            delay_ms: 2.67,
            block_hop_samples: 8_192,
            block_hop_secs: 8_192.0 / 48_000.0,
            stats_dropped: 0,
            blocks,
        }
    }

    /// The sidecar is read when it is there, ignored when it is not, and never fails a transcription:
    /// missing, corrupt and future-schema files all mean "text rules only".
    #[test]
    fn aec_statistics_sidecar_loads_when_present_and_is_skipped_otherwise() {
        let dir = std::env::temp_dir().join(format!("corti-aec-stats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("recording.wav");
        let path = corti_capture::aec_stats_path(&raw);
        assert_eq!(path, dir.join("recording-aec-stats.json"));

        let _ = std::fs::remove_file(&path);
        assert!(load_aec_block_stats(&path).is_none(), "absent ⇒ text-only");

        let record = stats_file(vec![block(0.0, 4.0, 1.0), block(0.2, 1.0, 1.0)]);
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let blocks = load_aec_block_stats(&path).expect("a well-formed sidecar loads");
        assert_eq!(blocks.len(), 2);

        // The dB math the cleanup sees: 4:1 in energy is ~6 dB above the estimate, 1:1 is 0 dB.
        let loud = span_evidence(&blocks, 0.0, 0.1).unwrap();
        assert_eq!(loud.blocks, 1);
        assert!((loud.mic_db - loud.echo_estimate_db - 6.02).abs() < 0.05);
        assert_eq!(loud.double_talk_fraction, 0.0);
        let quiet = span_evidence(&blocks, 0.2, 0.3).unwrap();
        assert!((quiet.mic_db - quiet.echo_estimate_db).abs() < 1e-3);
        // Before the first block there is nothing to say.
        assert!(span_evidence(&blocks, -5.0, -1.0).is_none());

        let mut future = record.clone();
        future.schema_version = corti_capture::AEC_STATS_SCHEMA_VERSION + 1;
        std::fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
        assert!(
            load_aec_block_stats(&path).is_none(),
            "a schema this build does not know is not evidence"
        );

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(load_aec_block_stats(&path).is_none(), "corrupt ⇒ text-only");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
