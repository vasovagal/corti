// Kept outside any vault.

use std::path::{Path, PathBuf};

use crate::error::{LocalError, Result};

// Recorded in transcripts, so keep them stable.
pub const PARAKEET_MODEL_ID: &str = "nvidia/parakeet-tdt-0.6b-v3";
pub const SEGMENTATION_MODEL_ID: &str = "pyannote/segmentation-3.0";
pub const VAD_MODEL_ID: &str = "silero-vad";
// The directory name inside the release archive.
pub const PARAKEET_DIR: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8";
// The directory name inside the release archive.
pub const SEGMENTATION_DIR: &str = "sherpa-onnx-pyannote-segmentation-3-0";
pub const VAD_FILE: &str = "silero_vad.onnx";
pub const SHERPA_ASR_ENGINE: &str = "sherpa";
pub const GGML_ASR_ENGINE: &str = "ggml";
pub const GGML_MODEL_ID: &str = "parakeet-ggml";
pub const GGML_FILE: &str = "parakeet-tdt-0.6b-v3-Q8_0.gguf";
pub const GGML_URL: &str = "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf/resolve/85ac09ea12fc4b1112fa76810059364bc6adc9de/parakeet-tdt-0.6b-v3-Q8_0.gguf";
pub const GGML_SHA256: &str = "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7";
pub const GGML_DOWNLOAD_BYTES: u64 = 739_508_576;

// Keep the official file names: the framework is detected from the file, so all of them load alike.
pub const EMBEDDING_IDS: [&str; 3] = ["titanet", "wespeaker-resnet34", "campplus-en"];
pub const DEFAULT_EMBEDDING_ID: &str = "titanet";

pub fn is_embedding(id: &str) -> bool {
    EMBEDDING_IDS.contains(&id)
}

// The only fallback, so a stray value can never become a path.
pub fn embedding_spec(id: &str) -> ModelSpec {
    model_catalog()
        .into_iter()
        .find(|spec| is_embedding(id) && spec.id == id)
        .unwrap_or(TITANET)
}

#[derive(Debug, Clone)]
pub struct Models {
    pub parakeet_encoder: PathBuf,
    pub parakeet_decoder: PathBuf,
    pub parakeet_joiner: PathBuf,
    pub parakeet_tokens: PathBuf,
    pub segmentation: PathBuf,
    pub embedding: PathBuf,
    pub vad: PathBuf,
}

pub fn resolve_dir(override_dir: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(d) = override_dir {
        return Ok(d);
    }
    let cache = dirs::cache_dir().ok_or(LocalError::NoCacheDirectory)?;
    Ok(cache.join("corti").join("models"))
}

// Diarization models are required only when `need_diarization` is set.
pub fn discover(dir: &Path, need_diarization: bool, embedding_id: &str) -> Result<Models> {
    discover_for(dir, true, need_diarization, embedding_id)
}

// The GGUF is resolved separately by `ggml::resolve_gguf`.
pub fn discover_for(
    dir: &Path,
    need_parakeet: bool,
    need_diarization: bool,
    embedding_id: &str,
) -> Result<Models> {
    let parakeet = dir.join(PARAKEET_DIR);
    let models = Models {
        parakeet_encoder: parakeet.join("encoder.int8.onnx"),
        parakeet_decoder: parakeet.join("decoder.int8.onnx"),
        parakeet_joiner: parakeet.join("joiner.int8.onnx"),
        parakeet_tokens: parakeet.join("tokens.txt"),
        segmentation: dir.join(SEGMENTATION_DIR).join("model.onnx"),
        embedding: dir.join(embedding_spec(embedding_id).install_rel),
        vad: dir.join(VAD_FILE),
    };

    let missing: Vec<PathBuf> = models
        .required(need_parakeet, need_diarization)
        .into_iter()
        .filter(|path| !path.exists())
        .map(Path::to_path_buf)
        .collect();
    if !missing.is_empty() {
        return Err(LocalError::MissingModels {
            dir: dir.to_path_buf(),
            missing,
        });
    }
    tracing::info!(
        target: "corti::transcribe::local",
        dir = %dir.display(),
        asr_engine = if need_parakeet { SHERPA_ASR_ENGINE } else { GGML_ASR_ENGINE },
        diarization = need_diarization,
        "local models discovered"
    );
    Ok(models)
}

impl Models {
    fn required(&self, need_parakeet: bool, need_diarization: bool) -> Vec<&Path> {
        let mut req = vec![self.vad.as_path()];
        if need_parakeet {
            req.extend([
                self.parakeet_encoder.as_path(),
                self.parakeet_decoder.as_path(),
                self.parakeet_joiner.as_path(),
                self.parakeet_tokens.as_path(),
            ]);
        }
        if need_diarization {
            req.push(self.segmentation.as_path());
            req.push(self.embedding.as_path());
        }
        req
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactKind {
    Tarball,
    File,
}

// Shared by the status view and the downloader; keep every checksum in step with its URL.
#[derive(Debug, Clone)]
pub struct ModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    // Must point at an immutable release or revision.
    pub url: &'static str,
    // Of the downloaded file, archive or not, and checked before it is installed.
    pub sha256: &'static str,
    pub download_bytes: u64,
    pub kind: ArtifactKind,
    pub diarize_only: bool,
    // `None` means every engine needs it.
    pub asr_engine: Option<&'static str>,
    // Removed before another download, so a partial install can't stay.
    pub install_rel: &'static str,
    // Must exist for the model to count as present.
    pub present_rel: &'static str,
}

const TITANET: ModelSpec = ModelSpec {
    id: DEFAULT_EMBEDDING_ID,
    label: "NeMo TitaNet-Large embedding (English)",
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/nemo_en_titanet_large.onnx",
    sha256: "d51abcf31717ef28162f26acb9d44dd4127c3d44c9b8624f699f3425daca8e77",
    download_bytes: 101405493,
    kind: ArtifactKind::File,
    diarize_only: true,
    asr_engine: None,
    install_rel: "nemo_en_titanet_large.onnx",
    present_rel: "nemo_en_titanet_large.onnx",
};

pub fn model_catalog() -> Vec<ModelSpec> {
    vec![
        ModelSpec {
            id: "parakeet",
            label: "Parakeet-TDT 0.6B v3 (ASR)",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2",
            sha256: "5793d0fd397c5778d2cf2126994d58e9d56b1be7c04d13c7a15bb1b4eafb16bf",
            download_bytes: 487170055,
            kind: ArtifactKind::Tarball,
            diarize_only: false,
            asr_engine: Some(SHERPA_ASR_ENGINE),
            install_rel: PARAKEET_DIR,
            present_rel: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/encoder.int8.onnx",
        },
        ModelSpec {
            id: GGML_MODEL_ID,
            label: "Parakeet-TDT 0.6B v3 Q8 (transcribe.cpp / Metal)",
            url: GGML_URL,
            sha256: GGML_SHA256,
            download_bytes: GGML_DOWNLOAD_BYTES,
            kind: ArtifactKind::File,
            diarize_only: false,
            asr_engine: Some(GGML_ASR_ENGINE),
            install_rel: GGML_FILE,
            present_rel: GGML_FILE,
        },
        ModelSpec {
            id: "vad",
            label: "Silero VAD",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
            sha256: "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
            download_bytes: 643854,
            kind: ArtifactKind::File,
            diarize_only: false,
            asr_engine: None,
            install_rel: VAD_FILE,
            present_rel: VAD_FILE,
        },
        ModelSpec {
            id: "segmentation",
            label: "pyannote speaker segmentation 3.0",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2",
            sha256: "24615ee884c897d9d2ba09bb4d30da6bb1b15e685065962db5b02e76e4996488",
            download_bytes: 6958444,
            kind: ArtifactKind::Tarball,
            diarize_only: true,
            asr_engine: None,
            install_rel: SEGMENTATION_DIR,
            present_rel: "sherpa-onnx-pyannote-segmentation-3-0/model.onnx",
        },
        TITANET,
        ModelSpec {
            id: "wespeaker-resnet34",
            label: "WeSpeaker ResNet34-LM embedding (English)",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/wespeaker_en_voxceleb_resnet34_LM.onnx",
            sha256: "e9848563da86f263117134dfd7ad63c92355b37de492b55e325400c9d9c39012",
            download_bytes: 26530550,
            kind: ArtifactKind::File,
            diarize_only: true,
            asr_engine: None,
            install_rel: "wespeaker_en_voxceleb_resnet34_LM.onnx",
            present_rel: "wespeaker_en_voxceleb_resnet34_LM.onnx",
        },
        ModelSpec {
            id: "campplus-en",
            label: "3D-Speaker CAM++ embedding (English)",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
            sha256: "357a834f702b80161e5b981182c038e18553c1f2ca752ed6cec2052365d4129b",
            download_bytes: 29596978,
            kind: ArtifactKind::File,
            diarize_only: true,
            asr_engine: None,
            install_rel: "3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
            present_rel: "3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
        },
    ]
}

// Next to the catalog so the interface never asks for a model the chosen engine doesn't use.
pub fn model_catalog_for(asr_engine: &str, embedding_id: &str) -> Vec<ModelSpec> {
    let engine = if asr_engine.is_empty() {
        SHERPA_ASR_ENGINE
    } else {
        asr_engine
    };
    let selected_embedding = embedding_spec(embedding_id).id;
    model_catalog()
        .into_iter()
        .filter(|spec| {
            spec.asr_engine.is_none_or(|required| required == engine)
                && (!is_embedding(spec.id) || spec.id == selected_embedding)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn catalog_ids_and_install_paths_are_unique() {
        let catalog = model_catalog();
        assert_eq!(
            catalog
                .iter()
                .map(|spec| spec.id)
                .collect::<HashSet<_>>()
                .len(),
            catalog.len()
        );
        assert_eq!(
            catalog
                .iter()
                .map(|spec| spec.install_rel)
                .collect::<HashSet<_>>()
                .len(),
            catalog.len()
        );
    }

    #[test]
    fn selected_engine_catalog_never_requires_both_asr_artifacts() {
        let sherpa = model_catalog_for(SHERPA_ASR_ENGINE, "titanet");
        assert!(sherpa.iter().any(|spec| spec.id == "parakeet"));
        assert!(!sherpa.iter().any(|spec| spec.id == GGML_MODEL_ID));

        let ggml = model_catalog_for(GGML_ASR_ENGINE, "titanet");
        let model = ggml
            .iter()
            .find(|spec| spec.id == GGML_MODEL_ID)
            .expect("GGML artifact");
        assert!(!ggml.iter().any(|spec| spec.id == "parakeet"));
        assert_eq!(model.download_bytes, GGML_DOWNLOAD_BYTES);
        assert_eq!(model.sha256, GGML_SHA256);
        assert_eq!(model.url, GGML_URL);
        assert!(ggml.iter().any(|spec| spec.id == "vad"));
    }

    #[test]
    fn selected_catalog_keeps_only_the_requested_embedding() {
        let catalog = model_catalog_for(GGML_ASR_ENGINE, "wespeaker-resnet34");
        let embeddings: Vec<_> = catalog
            .iter()
            .filter(|spec| is_embedding(spec.id))
            .map(|spec| spec.id)
            .collect();
        assert_eq!(embeddings, ["wespeaker-resnet34"]);
    }
}
