// Reads neither the environment nor credentials: the caller passes the `SdkConfig`.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_sdk_transcribe::types::{
    LanguageCode, Media, MediaFormat, Settings, TranscriptionJobStatus,
};
use corti_core::{DiarizedTranscript, ErrorChain, RecordingMeta};
use corti_transcribe::Transcriber;

mod error;
mod parse;
mod wav;

pub use error::{AwsError, Result};

#[derive(Debug, Clone)]
pub struct AwsOptions {
    pub bucket: String,
    pub key_prefix: String,
    pub language: String,
    // The app's pipeline sets this to `false` and cleans up only once its own checkpoint is
    // durable.
    pub delete_after: bool,
    pub poll_interval: Duration,
    pub max_wait: Duration,
    // A stable name makes a resumed job re-attach instead of paying for a new one; `None` mints a
    // unique name each time.
    pub job_name: Option<String>,
}

impl AwsOptions {
    pub fn new(bucket: impl Into<String>) -> Self {
        Self {
            bucket: bucket.into(),
            ..Default::default()
        }
    }
}

impl Default for AwsOptions {
    fn default() -> Self {
        Self {
            bucket: String::new(),
            key_prefix: "corti/".to_string(),
            language: "en-US".to_string(),
            delete_after: true,
            poll_interval: Duration::from_secs(5),
            max_wait: Duration::from_secs(30 * 60),
            job_name: None,
        }
    }
}

pub struct AwsTranscriber {
    s3: aws_sdk_s3::Client,
    transcribe: aws_sdk_transcribe::Client,
    opts: AwsOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StableJobState {
    Missing,
    Reusable,
    Failed,
}

fn classify_existing_job(status: Option<&TranscriptionJobStatus>) -> StableJobState {
    if status == Some(&TranscriptionJobStatus::Failed) {
        StableJobState::Failed
    } else {
        // Every other status, including ones AWS may add, still names a real job.
        StableJobState::Reusable
    }
}

impl AwsTranscriber {
    pub fn new(sdk_config: &aws_config::SdkConfig, opts: AwsOptions) -> Self {
        Self {
            s3: aws_sdk_s3::Client::new(sdk_config),
            transcribe: aws_sdk_transcribe::Client::new(sdk_config),
            opts,
        }
    }

    // Tries both deletes even when the first one fails.
    pub fn cleanup_staged(&self, job_name: &str) -> Result<()> {
        if self.opts.bucket.is_empty() {
            return Err(AwsError::MissingBucket {
                purpose: "clean staged audio",
            });
        }
        let job = sanitize(job_name);
        let (in_key, out_key) = object_keys(&self.opts.key_prefix, &job);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|source| AwsError::Runtime {
                purpose: "AWS cleanup",
                source,
            })?;
        rt.block_on(self.cleanup_objects(&in_key, &out_key))
    }

    async fn run(&self, audio: &Path) -> Result<DiarizedTranscript> {
        if self.opts.bucket.is_empty() {
            return Err(AwsError::MissingBucket {
                purpose: "stage audio in",
            });
        }

        // Resolved before reading the audio, so a retry can re-attach without encoding or uploading
        // again.
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let stem = audio.file_stem().map(|s| s.to_string_lossy().into_owned());
        let job = resolve_job_name(self.opts.job_name.as_deref(), stem.as_deref(), suffix);
        let (in_key, out_key) = object_keys(&self.opts.key_prefix, &job);

        let result = async {
            let mut state = if self.opts.job_name.is_some() {
                self.probe_stable_job(&job).await?
            } else {
                StableJobState::Missing
            };
            if state == StableJobState::Failed {
                // A failed name can never be reused, so free it now instead of spending a retry to
                // find that out.
                self.delete_terminal_job(&job).await?;
                state = StableJobState::Missing;
            }

            let multichannel = if state == StableJobState::Reusable {
                let (_, channels) = wav::layout(audio)?;
                tracing::info!(
                    target: "corti::transcribe::aws",
                    job,
                    "transcription job already exists — re-attaching without upload"
                );
                channels >= 2
            } else {
                // AWS accepts 16-bit PCM only, and only a missing job pays for the re-encode and
                // upload.
                let (pcm_path, sample_rate, channels) = wav::to_pcm16_temp(audio)?;
                let upload = self.upload(&pcm_path, &in_key).await;
                if let Err(error) = std::fs::remove_file(&pcm_path) {
                    tracing::warn!(
                        target: "corti::transcribe::aws",
                        job,
                        %error,
                        "failed to remove the re-encoded upload copy"
                    );
                }
                upload?;
                let multichannel = channels >= 2;
                self.start_job(&job, &in_key, &out_key, sample_rate, multichannel)
                    .await?;
                multichannel
            };

            self.await_result(&job, &out_key, multichannel).await
        }
        .await;

        // A one-shot job has no owner who could find its unique name again, so every outcome
        // attempts the cleanup.
        if should_cleanup_staged(
            self.opts.delete_after,
            self.opts.job_name.is_some(),
            result.is_ok(),
        ) && let Err(e) = self.cleanup_objects(&in_key, &out_key).await
        {
            tracing::warn!(
                target: "corti::transcribe::aws",
                job,
                error = %ErrorChain(&e),
                "failed to clean up staged S3 objects"
            );
        }

        result
    }

    async fn probe_stable_job(&self, job: &str) -> Result<StableJobState> {
        let response = self
            .transcribe
            .get_transcription_job()
            .transcription_job_name(job)
            .send()
            .await;
        match response {
            Ok(response) => Ok(classify_existing_job(
                response
                    .transcription_job()
                    .and_then(|job| job.transcription_job_status()),
            )),
            Err(err)
                if err
                    .as_service_error()
                    .is_some_and(|service| service.is_not_found_exception()) =>
            {
                Ok(StableJobState::Missing)
            }
            Err(err) => Err(AwsError::ProbeJob(Box::new(err))),
        }
    }

    async fn upload(&self, pcm_path: &Path, key: &str) -> Result<()> {
        let bytes = std::fs::metadata(pcm_path).map(|m| m.len()).unwrap_or(0);
        let body = aws_sdk_s3::primitives::ByteStream::from_path(pcm_path)
            .await
            .map_err(|source| AwsError::ReadUpload {
                path: pcm_path.to_path_buf(),
                source,
            })?;
        let started = std::time::Instant::now();
        self.s3
            .put_object()
            .bucket(&self.opts.bucket)
            .key(key)
            .body(body)
            .send()
            .await
            .map_err(|source| AwsError::Upload {
                bucket: self.opts.bucket.clone(),
                key: key.to_owned(),
                source: Box::new(source),
            })?;
        tracing::info!(
            target: "corti::transcribe::aws",
            bucket = %self.opts.bucket,
            key,
            bytes,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "uploaded audio to S3"
        );
        Ok(())
    }

    async fn start_job(
        &self,
        job: &str,
        in_key: &str,
        out_key: &str,
        sample_rate: u32,
        multichannel: bool,
    ) -> Result<()> {
        let media = Media::builder()
            .media_file_uri(format!("s3://{}/{in_key}", self.opts.bucket))
            .build();
        let mut req = self
            .transcribe
            .start_transcription_job()
            .transcription_job_name(job)
            .language_code(LanguageCode::from(self.opts.language.as_str()))
            .media_format(MediaFormat::Wav)
            .media_sample_rate_hertz(sample_rate as i32)
            .media(media)
            .output_bucket_name(&self.opts.bucket)
            .output_key(out_key);
        // AWS allows channel identification only with two or more channels.
        if multichannel {
            req = req.settings(Settings::builder().channel_identification(true).build());
        }
        let started = req.send().await;

        if let Err(err) = started {
            let is_conflict = err
                .as_service_error()
                .map(|e| e.is_conflict_exception())
                .unwrap_or(false);
            if !is_conflict {
                tracing::error!(
                    target: "corti::transcribe::aws",
                    job,
                    error = %err,
                    "StartTranscriptionJob failed"
                );
                return Err(AwsError::StartJob(Box::new(err)));
            }
            tracing::info!(
                target: "corti::transcribe::aws",
                job,
                "transcription job already exists — re-attaching"
            );
        } else {
            tracing::info!(
                target: "corti::transcribe::aws",
                job,
                in_key,
                out_key,
                multichannel,
                "submitted transcription job"
            );
        }
        Ok(())
    }

    async fn await_result(
        &self,
        job: &str,
        out_key: &str,
        multichannel: bool,
    ) -> Result<DiarizedTranscript> {
        let deadline = Instant::now() + self.opts.max_wait;
        let poll_started = Instant::now();
        loop {
            let resp = self
                .transcribe
                .get_transcription_job()
                .transcription_job_name(job)
                .send()
                .await
                .map_err(|e| {
                    tracing::error!(target: "corti::transcribe::aws", job, error = %e, "GetTranscriptionJob failed");
                    AwsError::GetJob(Box::new(e))
                })?;
            let tjob = resp.transcription_job().ok_or(AwsError::NoJob)?;
            match tjob.transcription_job_status() {
                Some(TranscriptionJobStatus::Completed) => {
                    tracing::info!(
                        target: "corti::transcribe::aws",
                        job,
                        elapsed_ms = poll_started.elapsed().as_millis() as u64,
                        "transcription job completed"
                    );
                    break;
                }
                Some(TranscriptionJobStatus::Failed) => {
                    let reason = tjob.failure_reason().unwrap_or("unknown reason");
                    tracing::error!(target: "corti::transcribe::aws", job, reason, "transcription job failed");
                    // A one-shot run mints a new name anyway, so it must not need permission to
                    // delete jobs.
                    if should_reset_terminal_job(self.opts.job_name.as_deref()) {
                        self.delete_terminal_job(job).await.map_err(|source| {
                            AwsError::ResetFailedJob {
                                job: job.to_owned(),
                                reason: reason.to_owned(),
                                source: Box::new(source),
                            }
                        })?;
                    }
                    return Err(AwsError::JobFailed(reason.to_owned()));
                }
                // Queued, running, absent and future statuses all keep waiting.
                _ => {
                    if Instant::now() >= deadline {
                        tracing::error!(
                            target: "corti::transcribe::aws",
                            job,
                            max_wait_ms = self.opts.max_wait.as_millis() as u64,
                            "transcription job did not finish before deadline"
                        );
                        return Err(AwsError::DeadlineExceeded(self.opts.max_wait));
                    }
                    tokio::time::sleep(self.opts.poll_interval).await;
                }
            }
        }

        // A transient failure keeps the finished job for a cheap retry; a missing object frees its
        // name so the retry can start over.
        let fetched = self
            .s3
            .get_object()
            .bucket(&self.opts.bucket)
            .key(out_key)
            .send()
            .await;
        let obj = match fetched {
            Ok(obj) => obj,
            Err(err)
                if err
                    .as_service_error()
                    .is_some_and(|service| service.is_no_such_key()) =>
            {
                if should_reset_terminal_job(self.opts.job_name.as_deref()) {
                    self.delete_terminal_job(job).await.map_err(|source| {
                        AwsError::ResetOutputlessJob {
                            job: job.to_owned(),
                            source: Box::new(source),
                        }
                    })?;
                }
                return Err(AwsError::OutputMissing {
                    bucket: self.opts.bucket.clone(),
                    key: out_key.to_owned(),
                });
            }
            Err(err) => {
                tracing::error!(target: "corti::transcribe::aws", bucket = %self.opts.bucket, key = out_key, error = %err, "fetching transcript failed");
                return Err(AwsError::Fetch {
                    bucket: self.opts.bucket.clone(),
                    key: out_key.to_owned(),
                    source: Box::new(err),
                });
            }
        };
        let bytes = obj
            .body
            .collect()
            .await
            .map_err(AwsError::ReadTranscript)?
            .into_bytes();
        tracing::info!(
            target: "corti::transcribe::aws",
            bucket = %self.opts.bucket,
            key = out_key,
            bytes = bytes.len(),
            "fetched transcript JSON"
        );
        let text = String::from_utf8_lossy(&bytes);
        if multichannel {
            parse::parse_channel_transcript(&text)
        } else {
            parse::parse_single_channel_transcript(&text)
        }
    }

    async fn delete_terminal_job(&self, job: &str) -> Result<()> {
        self.transcribe
            .delete_transcription_job()
            .transcription_job_name(job)
            .send()
            .await
            .map_err(|source| AwsError::DeleteJob(Box::new(source)))?;
        tracing::info!(
            target: "corti::transcribe::aws",
            job,
            "deleted terminal transcription job so retry can start fresh"
        );
        Ok(())
    }

    async fn cleanup_objects(&self, in_key: &str, out_key: &str) -> Result<()> {
        let input = self.delete(in_key).await;
        let output = self.delete(out_key).await;
        match (input, output) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(a), Ok(())) => Err(a),
            (Ok(()), Err(b)) => Err(b),
            (Err(input), Err(output)) => Err(AwsError::CleanUp {
                input: Box::new(input),
                output: Box::new(output),
            }),
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.s3
            .delete_object()
            .bucket(&self.opts.bucket)
            .key(key)
            .send()
            .await
            .map_err(|source| AwsError::DeleteObject {
                bucket: self.opts.bucket.clone(),
                key: key.to_owned(),
                source: Box::new(source),
            })?;
        tracing::info!(
            target: "corti::transcribe::aws",
            bucket = %self.opts.bucket,
            key,
            "deleted staged S3 object"
        );
        Ok(())
    }
}

impl Transcriber for AwsTranscriber {
    type Error = AwsError;

    fn transcribe(&self, audio: &Path, _meta: &RecordingMeta) -> Result<DiarizedTranscript> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|source| AwsError::Runtime {
                purpose: "AWS Transcribe",
                source,
            })?;
        rt.block_on(self.run(audio))
    }
}

// Also names the staged objects, so a resumed job finds the same output key.
fn resolve_job_name(
    job_name: Option<&str>,
    audio_stem: Option<&str>,
    unique_suffix: u128,
) -> String {
    match job_name {
        Some(name) => sanitize(name),
        None => {
            let stem = audio_stem
                .map(sanitize)
                .unwrap_or_else(|| "corti-job".to_string());
            format!("{stem}-{unique_suffix:x}")
        }
    }
}

fn object_keys(prefix: &str, job: &str) -> (String, String) {
    (format!("{prefix}{job}.wav"), format!("{prefix}{job}.json"))
}

fn should_cleanup_staged(
    delete_after: bool,
    stable_job_name: bool,
    result_succeeded: bool,
) -> bool {
    delete_after && (result_succeeded || !stable_job_name)
}

fn should_reset_terminal_job(stable_job_name: Option<&str>) -> bool {
    stable_job_name.is_some()
}

// AWS allows only `0-9a-zA-Z._-` in a job name.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_replaces_disallowed_chars() {
        assert_eq!(sanitize("20260530-135756-slack"), "20260530-135756-slack");
        assert_eq!(sanitize("a b/c:d"), "a-b-c-d");
    }

    #[test]
    fn options_new_sets_bucket_and_defaults() {
        let o = AwsOptions::new("my-bucket");
        assert_eq!(o.bucket, "my-bucket");
        assert_eq!(o.key_prefix, "corti/");
        assert_eq!(o.language, "en-US");
        assert!(o.delete_after);
        assert!(o.job_name.is_none());
    }

    #[test]
    fn resolve_job_name_prefers_supplied_stable_name() {
        assert_eq!(
            resolve_job_name(Some("20260530-135756-slack"), Some("ignored"), 0xdead_beef),
            "20260530-135756-slack"
        );
        assert_eq!(resolve_job_name(Some("a b/c:d"), None, 1), "a-b-c-d");
    }

    #[test]
    fn resolve_job_name_falls_back_to_unique_per_attempt() {
        assert_eq!(resolve_job_name(None, Some("rec"), 0x1f), "rec-1f");
        assert_eq!(resolve_job_name(None, Some("a b"), 0x10), "a-b-10");
        assert_eq!(resolve_job_name(None, None, 0xab), "corti-job-ab");
    }

    #[test]
    fn stable_job_probe_skips_staging_unless_missing_or_failed() {
        assert_eq!(
            classify_existing_job(Some(&TranscriptionJobStatus::Completed)),
            StableJobState::Reusable
        );
        assert_eq!(
            classify_existing_job(Some(&TranscriptionJobStatus::InProgress)),
            StableJobState::Reusable
        );
        assert_eq!(
            classify_existing_job(Some(&TranscriptionJobStatus::Failed)),
            StableJobState::Failed
        );
        assert_eq!(classify_existing_job(None), StableJobState::Reusable);
    }

    #[test]
    fn cleanup_policy_retains_only_failed_stable_attempts() {
        assert!(!should_cleanup_staged(true, true, false));
        assert!(should_cleanup_staged(true, false, false));
        assert!(!should_cleanup_staged(false, false, false));
        assert!(!should_cleanup_staged(false, false, true));
        assert!(should_cleanup_staged(true, true, true));
        assert!(should_cleanup_staged(true, false, true));
    }

    #[test]
    fn only_stable_attempts_delete_terminal_jobs_for_reuse() {
        assert!(should_reset_terminal_job(Some("recording")));
        assert!(!should_reset_terminal_job(None));
    }

    #[test]
    fn stable_job_names_address_stable_cleanup_objects() {
        assert_eq!(
            object_keys("corti/", "recording-1"),
            (
                "corti/recording-1.wav".to_string(),
                "corti/recording-1.json".to_string()
            )
        );
    }
}
