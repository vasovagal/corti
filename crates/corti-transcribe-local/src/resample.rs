// Native rounds differently depending on the caller's chunks, which can change recognition, so
// every caller gets the same fixed packets.

use sherpa_onnx::LinearResampler;

use crate::engine::TARGET_RATE;

pub(crate) const PACKET_FRAMES: usize = 512;

pub(crate) struct Resampler {
    native: LinearResampler,
    // Bounds the staging only: the returned audio still grows with the input.
    packet: [f32; PACKET_FRAMES],
    filled: usize,
}

impl Resampler {
    pub(crate) fn new(from_hz: i32) -> Option<Self> {
        Some(Self {
            native: LinearResampler::create(from_hz, TARGET_RATE)?,
            packet: [0.0; PACKET_FRAMES],
            filled: 0,
        })
    }

    pub(crate) fn push(&mut self, mut samples: &[f32]) -> Vec<f32> {
        let mut output = Vec::new();
        while !samples.is_empty() {
            let copied = samples.len().min(PACKET_FRAMES - self.filled);
            self.packet[self.filled..self.filled + copied].copy_from_slice(&samples[..copied]);
            self.filled += copied;
            samples = &samples[copied..];
            if self.filled == PACKET_FRAMES {
                output.extend(self.native.resample(&self.packet, false));
                self.filled = 0;
            }
        }
        output
    }

    // Only the empty call after the last packet flushes native, and it must happen before a new
    // epoch starts.
    pub(crate) fn finish(&mut self) -> Vec<f32> {
        let mut output = Vec::new();
        if self.filled != 0 {
            output.extend(self.native.resample(&self.packet[..self.filled], false));
            self.filled = 0;
        }
        output.extend(self.native.resample(&[], true));
        output
    }
}

#[cfg(test)]
#[path = "resample_comparison.rs"]
mod comparison;
