//! The sherpa-onnx (ONNX Runtime) pipeline: build the Parakeet recognizer, Silero VAD and pyannote
//! diarizer, then turn a mono 16 kHz channel into timestamped [`Word`]s (VAD-chunked ASR) or far-end
//! speaker turns (diarization).
//!
//! Sample-rate handling (verified against the crate): the **ASR** feature extractor resamples internally,
//! but **VAD and diarization do not** — so we resample each channel to 16 kHz once (via sherpa's
//! `LinearResampler`, a quality windowed-sinc) and feed 16 kHz everywhere. VAD-chunking also sidesteps
//! Parakeet's ~30 s offline clip limit and the empty-output bug on silence (#2258), since only speech
//! regions reach the recognizer.

use std::path::Path;
use std::sync::Arc;

use crate::error::{LocalError, Result};
use corti_transcribe::decode::{DecodeErrorCategory, RegionStatus};
use corti_transcribe::segment::{SpeakerTurn, Word};
use sherpa_onnx::{
    FastClusteringConfig, OfflineRecognizer, OfflineRecognizerConfig, OfflineSpeakerDiarization,
    OfflineSpeakerDiarizationConfig, OfflineSpeakerSegmentationModelConfig,
    OfflineSpeakerSegmentationPyannoteModelConfig, OfflineTransducerModelConfig,
    SileroVadModelConfig, SpeakerEmbeddingExtractorConfig, VadModelConfig, VoiceActivityDetector,
};

use crate::asr::DecodedRegion;
use crate::live::LiveTranscriber;
use crate::models::Models;
use crate::resample::Resampler;

/// All ONNX models run at 16 kHz mono.
pub(crate) const TARGET_RATE: i32 = 16_000;
/// ONNX Runtime execution provider. CPU is the only one corti ships — CoreML was measured slower and is
/// impossible with the static onnxruntime lib we link (design/adr/0003, 2026-08-21 addendum).
const PROVIDER: &str = "cpu";
/// Silero VAD window (samples at 16 kHz). 512 is the value Silero v4/v5 expect.
pub(crate) const VAD_WINDOW: usize = 512;
/// Cap a single speech segment so ASR stays under Parakeet's offline clip limit (~30 s).
const MAX_SPEECH_SECONDS: f32 = 20.0;

/// Sherpa may retain the maximum speech region plus the configured trailing silence and another pair of VAD
/// windows before it closes the region. Provision that complete lifecycle instead of the exact 320,000
/// speech samples, which forced sherpa's internal vector to grow at the normal 20-second boundary.
fn vad_buffer_seconds(min_silence: f32) -> f32 {
    let trailing = if min_silence.is_finite() {
        min_silence.max(0.0)
    } else {
        0.25
    };
    MAX_SPEECH_SECONDS + trailing + (2 * VAD_WINDOW) as f32 / TARGET_RATE as f32
}

/// Resample a mono channel to 16 kHz (no-op if already there), using the same fixed source packets and
/// final flush as live transcription. Native filter settings are unchanged; packet-edge rounding is
/// deliberately canonical rather than preserving the old one-shot call's low sample bits.
pub fn resample_to_16k(samples: &[f32], from_hz: i32) -> Result<Vec<f32>> {
    if from_hz == TARGET_RATE || samples.is_empty() {
        return Ok(samples.to_vec());
    }
    let mut resampler = Resampler::new(from_hz).ok_or(LocalError::Resampler {
        from_hz,
        to_hz: TARGET_RATE,
    })?;
    let mut output = resampler.push(samples);
    output.extend(resampler.finish());
    Ok(output)
}

/// Build the Parakeet-TDT offline recognizer.
///
/// Decoding overrides are optional: `decoding = None` (and the other `None`s) leaves sherpa-onnx's defaults
/// untouched (today's greedy path, byte-identical). `Some("modified_beam_search")` + `max_active_paths`
/// enables beam search; `blank_penalty` tunes the transducer's blank bias.
pub fn build_recognizer(
    m: &Models,
    num_threads: i32,
    decoding: Option<&str>,
    max_active_paths: Option<i32>,
    blank_penalty: Option<f32>,
) -> Result<OfflineRecognizer> {
    let mut config = OfflineRecognizerConfig::default();
    config.model_config.transducer = OfflineTransducerModelConfig {
        encoder: Some(path_str(&m.parakeet_encoder)),
        decoder: Some(path_str(&m.parakeet_decoder)),
        joiner: Some(path_str(&m.parakeet_joiner)),
    };
    config.model_config.tokens = Some(path_str(&m.parakeet_tokens));
    config.model_config.model_type = Some("nemo_transducer".to_string());
    config.model_config.provider = Some(PROVIDER.to_string());
    config.model_config.num_threads = num_threads;
    if let Some(d) = decoding {
        config.decoding_method = Some(d.to_string());
    }
    if let Some(p) = max_active_paths {
        config.max_active_paths = p;
    }
    if let Some(b) = blank_penalty {
        config.blank_penalty = b;
    }
    let started = std::time::Instant::now();
    let rec = OfflineRecognizer::create(&config).ok_or(LocalError::Create(
        "the Parakeet recognizer (check model files)",
    ))?;
    tracing::info!(
        target: "corti::transcribe::local",
        model = "parakeet",
        provider = PROVIDER,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "model loaded"
    );
    Ok(rec)
}

/// Build a fresh Silero VAD (stateful — one per channel). `threshold` is the speech-probability cutoff and
/// `min_silence` the trailing-silence (seconds) that closes a speech region; both default to Silero's
/// values (0.5 / 0.25) at the [`crate::LocalConfig`] level so behaviour is unchanged unless tuned.
pub fn build_vad(m: &Models, threshold: f32, min_silence: f32) -> Result<VoiceActivityDetector> {
    let silero = SileroVadModelConfig {
        model: Some(path_str(&m.vad)),
        threshold,
        min_silence_duration: min_silence,
        min_speech_duration: 0.25,
        window_size: VAD_WINDOW as i32,
        max_speech_duration: MAX_SPEECH_SECONDS,
    };
    let config = VadModelConfig {
        silero_vad: silero,
        ten_vad: Default::default(),
        sample_rate: TARGET_RATE,
        num_threads: 1,
        provider: Some(PROVIDER.to_string()),
        debug: false,
    };
    // Include closure slack so an ordinary maximum-length region never triggers sherpa's growth warning.
    let started = std::time::Instant::now();
    let vad = VoiceActivityDetector::create(&config, vad_buffer_seconds(min_silence))
        .ok_or(LocalError::Create("the Silero VAD (check model file)"))?;
    tracing::info!(
        target: "corti::transcribe::local",
        model = "silero_vad",
        provider = PROVIDER,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "model loaded"
    );
    Ok(vad)
}

/// Build the pyannote-segmentation + speaker-embedding diarizer (for splitting the far-end channel). The
/// embedding model is whichever English model `m.embedding` resolved to (see `models::EMBEDDING_IDS`).
/// `threshold` is the clustering cutoff that estimates the speaker count — higher merges more (fewer
/// speakers), lower splits more; tunable via `CORTI_LOCAL_DIARIZE_THRESHOLD` to address over-clustering (#18).
pub fn build_diarizer(
    m: &Models,
    num_threads: i32,
    threshold: f32,
    num_clusters: i32,
    min_duration_on: f32,
    min_duration_off: f32,
) -> Result<OfflineSpeakerDiarization> {
    let config = OfflineSpeakerDiarizationConfig {
        segmentation: OfflineSpeakerSegmentationModelConfig {
            pyannote: OfflineSpeakerSegmentationPyannoteModelConfig {
                model: Some(path_str(&m.segmentation)),
            },
            num_threads,
            debug: false,
            provider: Some(PROVIDER.to_string()),
        },
        embedding: SpeakerEmbeddingExtractorConfig {
            model: Some(path_str(&m.embedding)),
            num_threads,
            debug: false,
            provider: Some(PROVIDER.to_string()),
        },
        // `num_clusters < 0` (default) estimates the far-end speaker count via the clustering `threshold`;
        // a value `> 0` pins a known count.
        clustering: FastClusteringConfig {
            num_clusters,
            threshold,
        },
        min_duration_on,
        min_duration_off,
    };
    let started = std::time::Instant::now();
    let diar = OfflineSpeakerDiarization::create(&config).ok_or(LocalError::Create(
        "speaker diarization (check segmentation/embedding models)",
    ))?;
    tracing::info!(
        target: "corti::transcribe::local",
        model = "diarizer",
        provider = PROVIDER,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "model loaded"
    );
    Ok(diar)
}

/// Transcribe one 16 kHz mono channel by driving the shared live engine over the whole buffer: push it in a
/// single shot, then flush. Batch and live share exactly one decode path ([`LiveTranscriber`]) — the only
/// difference is that batch feeds the entire already-resampled channel at once. Both callers use the same
/// source-packet resampler and VAD window sequence. `vad` is consumed
/// (one stateful VAD per channel); `rec` is shared across both channels via the `Arc`.
///
/// [`LiveTranscriber`]: crate::LiveTranscriber
#[cfg(test)]
pub fn transcribe_channel(
    rec: Arc<crate::Asr>,
    vad: VoiceActivityDetector,
    samples_16k: &[f32],
) -> Vec<Word> {
    let mut live = LiveTranscriber::from_pinned_vad(rec, vad);
    // The channel is already at 16 kHz (the caller resampled), so `push` does no resampling.
    live.push(samples_16k, TARGET_RATE as u32);
    live.finish()
}

pub(crate) fn transcribe_resampled_channel(
    rec: Arc<crate::Asr>,
    vad: VoiceActivityDetector,
    samples_16k: &[f32],
    source_frames: usize,
    source_rate: u32,
) -> (Vec<Word>, corti_transcribe::decode::DecodeReport, bool) {
    let mut live = LiveTranscriber::from_pinned_vad(rec, vad);
    live.push_resampled(samples_16k, source_frames, source_rate);
    let words = live.finish();
    let complete = live.decode_complete();
    (words, live.take_decode_report(), complete)
}

/// Run far-end diarization on a 16 kHz mono channel → time-ordered speaker turns labelled `Them N`.
pub fn diarize_channel(diar: &OfflineSpeakerDiarization, samples_16k: &[f32]) -> Vec<SpeakerTurn> {
    let Some(result) = diar.process(samples_16k) else {
        return Vec::new();
    };
    result
        .sort_by_start_time()
        .into_iter()
        .map(|s| SpeakerTurn {
            start: s.start as f64,
            end: s.end as f64,
            label: format!("Them {}", s.speaker + 1),
        })
        .collect()
}

/// Decode one VAD speech region and lift its token timestamps to absolute time.
pub(crate) fn asr_segment(
    rec: &OfflineRecognizer,
    samples_16k: &[f32],
    offset_sec: f64,
) -> DecodedRegion {
    let stream = rec.create_stream();
    stream.accept_waveform(TARGET_RATE, samples_16k);
    rec.decode(&stream);
    sherpa_result(stream.get_result(), offset_sec)
}

fn sherpa_result(
    result: Option<sherpa_onnx::OfflineRecognizerResult>,
    offset_sec: f64,
) -> DecodedRegion {
    match result {
        Some(r) => {
            let mut words = tokens_to_words(
                &r.tokens,
                r.timestamps.as_deref(),
                r.durations.as_deref(),
                offset_sec,
            );
            let count = words.len();
            words.retain(|word| {
                word.start.is_finite()
                    && word.end.is_finite()
                    && word.start >= offset_sec
                    && word.end >= word.start
            });
            let has_text = !r.text.trim().is_empty()
                || r.tokens
                    .iter()
                    .any(|token| !token.replace('\u{2581}', " ").trim().is_empty());
            let status = if words.len() != count || (has_text && words.is_empty()) {
                RegionStatus::Partial(DecodeErrorCategory::UnmappableResult)
            } else if words.is_empty() {
                RegionStatus::RecognizedEmpty
            } else {
                RegionStatus::Complete
            };
            DecodedRegion { words, status }
        }
        None => DecodedRegion {
            words: Vec::new(),
            status: RegionStatus::Failed(DecodeErrorCategory::NoResult),
        },
    }
}

/// Reassemble Parakeet sentencepiece tokens into whole [`Word`]s. A new word starts at a token prefixed
/// with the sentencepiece word-boundary marker `▁` (U+2581), or the leading ASCII space sherpa uses after
/// normalizing that marker. Token timestamps
/// (relative to the segment) are shifted by `offset_sec`; a word's end is the last token's start + its
/// duration. Pure (no sherpa types) so it is unit-tested directly.
pub fn tokens_to_words(
    tokens: &[String],
    timestamps: Option<&[f32]>,
    durations: Option<&[f32]>,
    offset_sec: f64,
) -> Vec<Word> {
    const WORD_BOUNDARY: char = '\u{2581}';
    let ts = timestamps.unwrap_or(&[]);
    let dur = durations.unwrap_or(&[]);

    let mut words: Vec<Word> = Vec::new();
    let mut cur: Option<Word> = None;
    for (i, tok) in tokens.iter().enumerate() {
        let start = ts.get(i).copied().unwrap_or(0.0) as f64 + offset_sec;
        let end = start + dur.get(i).copied().unwrap_or(0.0) as f64;
        let piece = tok.replace(WORD_BOUNDARY, " ");

        if tok.starts_with(WORD_BOUNDARY) || tok.starts_with(' ') {
            if let Some(w) = cur.take() {
                push_word(&mut words, w);
            }
            cur = Some(Word {
                start,
                end,
                text: piece.trim_start().to_string(),
            });
        } else if let Some(w) = cur.as_mut() {
            w.text.push_str(&piece);
            w.end = end;
        } else {
            // First token has no boundary marker — start a word anyway.
            cur = Some(Word {
                start,
                end,
                text: piece,
            });
        }
    }
    if let Some(w) = cur.take() {
        push_word(&mut words, w);
    }
    words
}

fn push_word(words: &mut Vec<Word>, mut w: Word) {
    w.text = w.text.trim().to_string();
    if !w.text.is_empty() {
        words.push(w);
    }
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sherpa_missing_result_is_failure_but_valid_blank_is_complete() {
        assert_eq!(
            sherpa_result(None, 0.0).status,
            RegionStatus::Failed(DecodeErrorCategory::NoResult)
        );
        let blank = sherpa_result(
            Some(sherpa_onnx::OfflineRecognizerResult {
                text: " ".into(),
                tokens: vec![],
                timestamps: None,
                durations: None,
            }),
            0.0,
        );
        assert_eq!(blank.status, RegionStatus::RecognizedEmpty);
        assert!(blank.words.is_empty());
        let unmapped = sherpa_result(
            Some(sherpa_onnx::OfflineRecognizerResult {
                text: "synthetic speech".into(),
                tokens: vec![],
                timestamps: None,
                durations: None,
            }),
            0.0,
        );
        assert_eq!(
            unmapped.status,
            RegionStatus::Partial(DecodeErrorCategory::UnmappableResult)
        );
    }

    #[test]
    fn vad_capacity_covers_maximum_speech_trailing_silence_and_window_slack() {
        let min_silence = 0.25;
        let seconds = vad_buffer_seconds(min_silence);
        let samples = (seconds * TARGET_RATE as f32).floor() as usize;
        let maximum_speech_samples = (MAX_SPEECH_SECONDS * TARGET_RATE as f32) as usize;
        assert!(samples > maximum_speech_samples);
        assert!(
            samples
                >= maximum_speech_samples
                    + (min_silence * TARGET_RATE as f32) as usize
                    + 2 * VAD_WINDOW
        );
    }

    /// Proves sherpa-onnx loads **every** selectable English embedding model through the same diarizer —
    /// i.e. the framework (NeMo / WeSpeaker / 3D-Speaker) is auto-detected from the `.onnx`, with no
    /// per-model wiring. Ignored: needs the real segmentation + embedding files on disk. Run it with a model
    /// dir that holds `sherpa-onnx-pyannote-segmentation-3-0/model.onnx` + the embedding `.onnx` files:
    ///   CORTI_VERIFY_MODEL_DIR=/path/to/models \
    ///     cargo test -p corti-transcribe-local build_diarizer_loads_every_embedding -- --ignored --nocapture
    #[test]
    #[ignore = "needs the real ONNX model files; set CORTI_VERIFY_MODEL_DIR"]
    fn build_diarizer_loads_every_embedding() {
        use crate::models::{self, Models};
        use std::path::PathBuf;

        let dir =
            PathBuf::from(std::env::var("CORTI_VERIFY_MODEL_DIR").expect(
                "set CORTI_VERIFY_MODEL_DIR to a dir with the segmentation + embedding files",
            ));
        let segmentation = dir.join(models::SEGMENTATION_DIR).join("model.onnx");
        assert!(
            segmentation.exists(),
            "missing segmentation model at {}",
            segmentation.display()
        );

        for id in models::EMBEDDING_IDS {
            let spec = models::embedding_spec(id);
            let embedding = dir.join(spec.install_rel);
            assert!(
                embedding.exists(),
                "missing {id} embedding at {}",
                embedding.display()
            );
            // build_diarizer only reads `segmentation` + `embedding`; the rest can be empty.
            let m = Models {
                parakeet_encoder: PathBuf::new(),
                parakeet_decoder: PathBuf::new(),
                parakeet_joiner: PathBuf::new(),
                parakeet_tokens: PathBuf::new(),
                segmentation: segmentation.clone(),
                embedding,
                vad: PathBuf::new(),
            };
            let diar = build_diarizer(&m, 1, 0.5, -1, 0.3, 0.5);
            assert!(
                diar.is_ok(),
                "embedding {id} ({}) failed to load: {:?}",
                spec.install_rel,
                diar.err()
            );
            eprintln!("✓ {id} ({}) loaded OK", spec.install_rel);
        }
    }

    #[test]
    fn reassembles_sentencepiece_subwords_into_words() {
        // "▁Hello ▁world" split into subwords: ▁Hel, lo, ▁wor, ld
        let tokens = toks(&["\u{2581}Hel", "lo", "\u{2581}wor", "ld"]);
        let timestamps = [0.0f32, 0.1, 0.5, 0.6];
        let durations = [0.1f32, 0.1, 0.1, 0.2];
        let words = tokens_to_words(&tokens, Some(&timestamps), Some(&durations), 0.0);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "Hello");
        assert_eq!(words[0].start, 0.0);
        assert!((words[0].end - 0.2).abs() < 1e-6); // 0.1 + 0.1
        assert_eq!(words[1].text, "world");
        assert!((words[1].start - 0.5).abs() < 1e-6);
        assert!((words[1].end - 0.8).abs() < 1e-6); // 0.6 + 0.2
    }

    #[test]
    fn normalized_ascii_boundaries_preserve_words_punctuation_and_times() {
        let normalized = toks(&[" Hel", "lo", ",", " wor", "ld", "!"]);
        let original = toks(&["▁Hel", "lo", ",", "▁wor", "ld", "!"]);
        let timestamps = [0.0, 0.125, 0.25, 0.5, 0.625, 0.75];
        let durations = [0.125; 6];
        let expected = vec![
            Word {
                start: 10.0,
                end: 10.375,
                text: "Hello,".into(),
            },
            Word {
                start: 10.5,
                end: 10.875,
                text: "world!".into(),
            },
        ];
        for tokens in [&normalized, &original] {
            assert_eq!(
                tokens_to_words(tokens, Some(&timestamps), Some(&durations), 10.0),
                expected
            );
        }
    }

    #[test]
    fn mixed_boundaries_preserve_separator_only_timing_and_content() {
        let tokens = toks(&["Hi", " ", " ", "there", "!", "▁again", " "]);
        let timestamps = [0.0, 0.125, 0.25, 0.375, 0.5, 0.75, 0.875];
        let durations = [0.125; 7];
        assert_eq!(
            tokens_to_words(&tokens, Some(&timestamps), Some(&durations), 5.0),
            vec![
                Word {
                    start: 5.0,
                    end: 5.125,
                    text: "Hi".into(),
                },
                Word {
                    // Preserve the existing standalone-marker rule: the last empty boundary supplies
                    // the start, and subsequent subwords/punctuation supply the end.
                    start: 5.25,
                    end: 5.625,
                    text: "there!".into(),
                },
                Word {
                    start: 5.75,
                    end: 5.875,
                    text: "again".into(),
                },
            ]
        );
        assert!(tokens_to_words(&toks(&[" ", " ", "▁"]), None, None, 5.0).is_empty());
    }

    #[test]
    fn normalized_boundaries_keep_legacy_missing_timestamp_and_duration_rules() {
        let normalized = toks(&[" Hel", "lo", " world"]);
        let original = toks(&["▁Hel", "lo", "▁world"]);
        let timestamps = [0.25];
        let durations = [0.125, 0.25];
        for (ts, dur) in [
            (None, None),
            (Some(timestamps.as_slice()), None),
            (None, Some(durations.as_slice())),
            (Some(timestamps.as_slice()), Some(durations.as_slice())),
        ] {
            let words = tokens_to_words(&normalized, ts, dur, 10.0);
            assert_eq!(words, tokens_to_words(&original, ts, dur, 10.0));
            assert_eq!(words.len(), 2);
            assert_eq!(words[0].text, "Hello");
            assert_eq!(words[1].text, "world");
            assert_eq!(words[0].start, if ts.is_some() { 10.25 } else { 10.0 });
            assert_eq!(words[0].end, if dur.is_some() { 10.25 } else { 10.0 });
            assert_eq!(words[1].start, 10.0);
            assert_eq!(words[1].end, 10.0);
        }
    }

    #[test]
    fn applies_offset_and_handles_leading_nonboundary_token() {
        let tokens = toks(&["Hi", "\u{2581}there"]);
        let timestamps = [0.0f32, 0.3];
        let durations = [0.2f32, 0.2];
        let words = tokens_to_words(&tokens, Some(&timestamps), Some(&durations), 10.0);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "Hi");
        assert!((words[0].start - 10.0).abs() < 1e-6);
        assert_eq!(words[1].text, "there");
        assert!((words[1].start - 10.3).abs() < 1e-6);
    }

    #[test]
    fn missing_timestamps_do_not_panic() {
        let tokens = toks(&["\u{2581}ok"]);
        let words = tokens_to_words(&tokens, None, None, 0.0);
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "ok");
    }
}
