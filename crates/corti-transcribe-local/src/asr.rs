// Only this decode differs between engines, so a benchmark compares nothing else.

use corti_transcribe::decode::RegionStatus;
use corti_transcribe::segment::Word;
use sherpa_onnx::OfflineRecognizer;

use crate::engine;

#[derive(Debug, PartialEq)]
pub(crate) struct DecodedRegion {
    pub(crate) words: Vec<Word>,
    pub(crate) status: RegionStatus,
}

pub(crate) trait RegionDecoder: Send + Sync {
    fn decode(&self, samples_16k: &[f32], offset_sec: f64) -> DecodedRegion;
}

pub enum Asr {
    Sherpa(OfflineRecognizer),
    #[cfg(feature = "ggml")]
    Ggml(crate::ggml::GgmlAsr),
}

impl RegionDecoder for Asr {
    // A failed region keeps the words of the others.
    fn decode(&self, samples_16k: &[f32], offset_sec: f64) -> DecodedRegion {
        match self {
            Asr::Sherpa(rec) => engine::asr_segment(rec, samples_16k, offset_sec),
            #[cfg(feature = "ggml")]
            Asr::Ggml(g) => g.asr_segment(samples_16k, offset_sec),
        }
    }
}

#[cfg(test)]
impl Asr {
    pub(crate) fn asr_segment(&self, samples_16k: &[f32], offset_sec: f64) -> Vec<Word> {
        self.decode(samples_16k, offset_sec).words
    }
}

// An unknown engine is an error, because a silent fallback would mislabel every benchmark result.
pub(crate) fn wants_ggml(engine: &str) -> crate::Result<bool> {
    match engine {
        "" | crate::models::SHERPA_ASR_ENGINE => Ok(false),
        crate::models::GGML_ASR_ENGINE => Ok(true),
        other => Err(crate::LocalError::UnknownEngine(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::wants_ggml;

    #[test]
    fn engine_tokens_parse() {
        assert!(!wants_ggml("").unwrap());
        assert!(!wants_ggml("sherpa").unwrap());
        assert!(wants_ggml("ggml").unwrap());
        assert!(wants_ggml("whisper").is_err());
    }
}
