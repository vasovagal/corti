use std::path::Path;

use crate::error::{LocalError, Result};

pub struct TwoTrack {
    pub mic: Vec<f32>,
    pub them: Vec<f32>,
    pub sample_rate: i32,
}

// One channel means a tap-only recording, which is the far end.
pub fn read_two_track(path: &Path) -> Result<TwoTrack> {
    let mut reader = hound::WavReader::open(path).map_err(|source| LocalError::OpenWav {
        path: path.to_path_buf(),
        source,
    })?;
    let spec = reader.spec();
    let sample_rate = spec.sample_rate as i32;

    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<_, hound::Error>>()
            .map_err(|source| LocalError::DecodeWav {
                format: "float",
                source,
            })?,
        hound::SampleFormat::Int => {
            let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 / max))
                .collect::<Result<_, hound::Error>>()
                .map_err(|source| LocalError::DecodeWav {
                    format: "int",
                    source,
                })?
        }
    };

    match spec.channels {
        1 => Ok(TwoTrack {
            mic: Vec::new(),
            them: samples,
            sample_rate,
        }),
        2 => {
            let mut mic = Vec::with_capacity(samples.len() / 2);
            let mut them = Vec::with_capacity(samples.len() / 2);
            for frame in samples.as_chunks::<2>().0 {
                mic.push(frame[0]);
                them.push(frame[1]);
            }
            Ok(TwoTrack {
                mic,
                them,
                sample_rate,
            })
        }
        count => Err(LocalError::ChannelCount(count)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1.0 / 32_768.0
    }

    // The raw capture format.
    #[test]
    fn reads_two_channel_int16() {
        let path = std::env::temp_dir().join("corti-local-read-int16-2ch.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut w = hound::WavWriter::create(&path, spec).unwrap();
            for v in [16384i16, -16384, 32767, 0] {
                w.write_sample(v).unwrap();
            }
            w.finalize().unwrap();
        }

        let t = read_two_track(&path).unwrap();
        assert_eq!(t.sample_rate, 48_000);
        assert_eq!(t.mic.len(), 2);
        assert_eq!(t.them.len(), 2);
        assert!(close(t.mic[0], 0.5) && close(t.mic[1], 1.0), "mic = ch0");
        assert!(
            close(t.them[0], -0.5) && close(t.them[1], 0.0),
            "them = ch1"
        );

        std::fs::remove_file(&path).ok();
    }

    // A tap-only recording skips echo cancellation, so it arrives as int16.
    #[test]
    fn reads_mono_int16_webinar() {
        let path = std::env::temp_dir().join("corti-local-read-int16-mono.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut w = hound::WavWriter::create(&path, spec).unwrap();
            for v in [16384i16, -16384, 32767] {
                w.write_sample(v).unwrap();
            }
            w.finalize().unwrap();
        }

        let t = read_two_track(&path).unwrap();
        assert!(t.mic.is_empty(), "tap-only has no mic track");
        assert_eq!(t.them.len(), 3);
        assert!(close(t.them[0], 0.5) && close(t.them[1], -0.5) && close(t.them[2], 1.0));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn reads_two_channel_float() {
        let path = std::env::temp_dir().join("corti-local-read-f32-2ch.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        {
            let mut w = hound::WavWriter::create(&path, spec).unwrap();
            for v in [0.5f32, -0.5, 1.0, 0.0] {
                w.write_sample(v).unwrap();
            }
            w.finalize().unwrap();
        }

        let t = read_two_track(&path).unwrap();
        assert_eq!(t.mic, vec![0.5, 1.0]);
        assert_eq!(t.them, vec![-0.5, 0.0]);

        std::fs::remove_file(&path).ok();
    }
}
