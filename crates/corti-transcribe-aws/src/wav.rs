use std::path::{Path, PathBuf};

use crate::error::{AwsError, Result};

pub fn layout(input: &Path) -> Result<(u32, u16)> {
    let reader = hound::WavReader::open(input).map_err(|source| AwsError::OpenWav {
        action: "opening",
        path: input.to_path_buf(),
        purpose: " for WAV layout",
        source,
    })?;
    let spec = reader.spec();
    Ok((spec.sample_rate, spec.channels))
}

// The caller deletes the file.
pub fn to_pcm16_temp(input: &Path) -> Result<(PathBuf, u32, u16)> {
    let mut reader = hound::WavReader::open(input).map_err(|source| AwsError::OpenWav {
        action: "opening",
        path: input.to_path_buf(),
        purpose: " for re-encode",
        source,
    })?;
    let spec = reader.spec();

    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<_, hound::Error>>()
            .map_err(|source| AwsError::Wav {
                step: "reading float samples",
                source,
            })?,
        hound::SampleFormat::Int => {
            let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 / max))
                .collect::<Result<_, hound::Error>>()
                .map_err(|source| AwsError::Wav {
                    step: "reading int samples",
                    source,
                })?
        }
    };

    let out_spec = hound::WavSpec {
        channels: spec.channels,
        sample_rate: spec.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "corti-audio".to_string());
    let out = std::env::temp_dir().join(format!("{stem}-pcm16.wav"));

    let mut writer =
        hound::WavWriter::create(&out, out_spec).map_err(|source| AwsError::OpenWav {
            action: "creating",
            path: out.to_path_buf(),
            purpose: "",
            source,
        })?;
    for s in samples {
        // Clamped first, so a sample above 1.0 can't wrap to a negative value.
        let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        writer.write_sample(v).map_err(|source| AwsError::Wav {
            step: "writing pcm16 sample",
            source,
        })?;
    }
    writer.finalize().map_err(|source| AwsError::Wav {
        step: "finalizing pcm16 WAV",
        source,
    })?;

    Ok((out, spec.sample_rate, spec.channels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reencodes_float_to_pcm16_preserving_layout() {
        let src = std::env::temp_dir().join("corti-wav-test-src.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        {
            let mut w = hound::WavWriter::create(&src, spec).unwrap();
            for v in [0.5f32, -0.5, 1.0, 0.0] {
                w.write_sample(v).unwrap();
            }
            w.finalize().unwrap();
        }

        assert_eq!(layout(&src).unwrap(), (48_000, 2));
        let (out, rate, channels) = to_pcm16_temp(&src).unwrap();
        assert_eq!(rate, 48_000);
        assert_eq!(channels, 2);

        let mut r = hound::WavReader::open(&out).unwrap();
        let got = r.spec();
        assert_eq!(got.channels, 2);
        assert_eq!(got.sample_rate, 48_000);
        assert_eq!(got.bits_per_sample, 16);
        assert_eq!(got.sample_format, hound::SampleFormat::Int);

        let samples: Vec<i16> = r
            .samples::<i16>()
            .collect::<Result<_, hound::Error>>()
            .unwrap();
        assert_eq!(samples.len(), 4);
        assert!((samples[0] - 16384).abs() <= 1);
        assert!((samples[1] + 16384).abs() <= 1);
        assert_eq!(samples[2], i16::MAX);
        assert_eq!(samples[3], 0);

        std::fs::remove_file(&src).ok();
        std::fs::remove_file(&out).ok();
    }
}
