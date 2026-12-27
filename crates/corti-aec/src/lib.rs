pub mod score;
pub mod streaming;

pub use streaming::{
    BlockStats, FinishOutput, MAX_BLOCK_STATS, SpanStats, StreamingAec,
    configured_lookahead_seconds, lookahead_samples_for, span_stats,
};

use rustfft::num_complex::Complex;

type Cf = Complex<f32>;

// Serialized into the capture record, so renaming a field breaks reading older recordings.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AecConfig {
    // Also the block size; past about 12288 taps real recordings get worse
    // (design/06-benchmark-harness.md).
    pub filter_len: usize,
    pub mu: f32,
    pub eps: f32,
    pub power_smoothing: f32,
    // Adapting while the near end dominates would make the filter diverge.
    pub double_talk_ratio: f32,
    #[deprecated(
        since = "0.0.0",
        note = "ADR 0007: streaming AEC ignores `passes`; the lookahead window replaces the 2-pass"
    )]
    pub passes: usize,
    pub suppress_residual: f32,
    // A wider window costs a larger FFT and admits more false peaks.
    pub max_lag_ms: f32,
}

impl Default for AecConfig {
    #[expect(
        deprecated,
        reason = "a struct literal has to set the deprecated `passes` field"
    )]
    fn default() -> Self {
        Self {
            filter_len: 8192,
            mu: 0.3,
            eps: 1e-6,
            power_smoothing: 0.9,
            double_talk_ratio: 2.0,
            passes: 2,
            suppress_residual: 2.5,
            max_lag_ms: 10.0,
        }
    }
}

// Comfortably longer than the largest delay searched, so correlation wrap-around stays negligible.
const DELAY_SEG_LEN: usize = 1 << 15;
// Bounds work and memory whatever the recording's length.
const DELAY_MAX_SEGMENTS: usize = 64;
// Quiet or near-end-only stretches would dilute the average.
const DELAY_ENERGY_GATE: f32 = 0.05;

// Must stay bounded by a constant: sizing it by the recording once allocated gigabytes.
fn delay_fft_len(n: usize, max_lag: usize) -> usize {
    (DELAY_SEG_LEN.min(n) + max_lag).next_power_of_two()
}

pub(crate) fn estimate_delay(mic: &[f32], far_end: &[f32], max_lag: usize) -> usize {
    let n = mic.len().min(far_end.len());
    if n == 0 || max_lag == 0 {
        return 0;
    }

    let seg_len = DELAY_SEG_LEN.min(n);
    // Zero-padded, so lags below `max_lag` are free of wrap-around.
    let fft_len = delay_fft_len(n, max_lag);

    let mut planner = rustfft::FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(fft_len);
    let ifft = planner.plan_fft_inverse(fft_len);

    let mut mic_spec = vec![Cf::new(0.0, 0.0); fft_len];
    let mut far_spec = vec![Cf::new(0.0, 0.0); fft_len];
    let mut xspec = vec![Cf::new(0.0, 0.0); fft_len];
    let mut xcorr = vec![Cf::new(0.0, 0.0); fft_len];
    let scratch_len = fft
        .get_inplace_scratch_len()
        .max(ifft.get_inplace_scratch_len());
    let mut scratch = vec![Cf::new(0.0, 0.0); scratch_len];

    let total_segments = (n / seg_len).max(1);
    let used = total_segments.min(DELAY_MAX_SEGMENTS);
    // At least 1, because `used` never exceeds `total_segments`.
    let stride = total_segments / used;

    let mut seg_energy = [0.0f32; DELAY_MAX_SEGMENTS];
    let mut max_far_energy = 0.0f32;
    for (s, slot) in seg_energy[..used].iter_mut().enumerate() {
        // `base + seg_len` stays within `n`, because `s * stride` is below `total_segments`.
        let base = (s * stride) * seg_len;
        let e: f32 = far_end[base..base + seg_len].iter().map(|&v| v * v).sum();
        *slot = e;
        if e > max_far_energy {
            max_far_energy = e;
        }
    }
    if max_far_energy <= 0.0 {
        return 0;
    }
    let gate = DELAY_ENERGY_GATE * max_far_energy;

    let mut folded = 0usize;
    for (s, &e) in seg_energy[..used].iter().enumerate() {
        if e < gate {
            continue;
        }
        let base = (s * stride) * seg_len;
        for v in mic_spec.iter_mut() {
            *v = Cf::new(0.0, 0.0);
        }
        for v in far_spec.iter_mut() {
            *v = Cf::new(0.0, 0.0);
        }
        for i in 0..seg_len {
            mic_spec[i] = Cf::new(mic[base + i], 0.0);
            far_spec[i] = Cf::new(far_end[base + i], 0.0);
        }
        fft.process_with_scratch(&mut mic_spec, &mut scratch);
        fft.process_with_scratch(&mut far_spec, &mut scratch);
        for j in 0..fft_len {
            xspec[j] += far_spec[j].conj() * mic_spec[j];
        }
        folded += 1;
    }
    if folded == 0 {
        return 0;
    }

    xcorr.copy_from_slice(&xspec);
    ifft.process_with_scratch(&mut xcorr, &mut scratch);

    let search = max_lag.min(fft_len);
    let (best_lag, _) = xcorr[..search]
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.re.total_cmp(&b.re))
        .unwrap_or((0, &Cf::new(0.0, 0.0)));
    best_lag
}

pub fn cancel(mic: &[f32], far_end: &[f32], sample_rate: u32, cfg: &AecConfig) -> Vec<f32> {
    let n = mic.len();
    if n == 0 {
        return Vec::new();
    }
    let far = if far_end.len() == n {
        std::borrow::Cow::Borrowed(far_end)
    } else {
        // `StreamingAec::push` needs equal lengths, but offline callers may not have them.
        let mut f = vec![0.0f32; n];
        let copy = far_end.len().min(n);
        f[..copy].copy_from_slice(&far_end[..copy]);
        std::borrow::Cow::Owned(f)
    };

    let mut s = StreamingAec::new_with_lookahead(sample_rate, cfg.clone(), n);
    let mut out = s.push(mic, &far);
    out.extend(s.finish());
    out.truncate(n);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn noise(n: usize, amp: f32, seed: u64) -> Vec<f32> {
        let mut s = seed | 1;
        (0..n)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let u = (s >> 32) as f32 / u32::MAX as f32;
                (u * 2.0 - 1.0) * amp
            })
            .collect()
    }

    pub(crate) fn convolve(x: &[f32], h: &[f32]) -> Vec<f32> {
        let mut y = vec![0.0f32; x.len()];
        for n in 0..x.len() {
            let mut acc = 0.0f32;
            for (k, &hk) in h.iter().enumerate() {
                if n >= k {
                    acc += hk * x[n - k];
                }
            }
            y[n] = acc;
        }
        y
    }

    fn energy(s: &[f32]) -> f32 {
        s.iter().map(|v| v * v).sum()
    }

    fn correlation(a: &[f32], b: &[f32]) -> f32 {
        let n = a.len() as f32;
        let ma = a.iter().sum::<f32>() / n;
        let mb = b.iter().sum::<f32>() / n;
        let (mut num, mut da, mut db) = (0.0f32, 0.0f32, 0.0f32);
        for i in 0..a.len() {
            let (xa, xb) = (a[i] - ma, b[i] - mb);
            num += xa * xb;
            da += xa * xa;
            db += xb * xb;
        }
        num / (da.sqrt() * db.sqrt()).max(1e-12)
    }

    #[test]
    fn cancels_synthetic_echo() {
        let sr = 48_000u32;
        let secs = 3usize;
        let n = sr as usize * secs;

        let far = noise(n, 0.5, 1);

        let mut h = vec![0.0f32; 256];
        for (k, slot) in h.iter_mut().enumerate().skip(50) {
            *slot = 0.15 * (-((k - 50) as f32) / 40.0).exp();
        }
        let echo = convolve(&far, &h);

        let mut near = vec![0.0f32; n];
        for (i, slot) in near.iter_mut().enumerate() {
            if i >= sr as usize && i < 2 * sr as usize {
                *slot = 0.7 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin();
            }
        }

        let mic: Vec<f32> = (0..n).map(|i| echo[i] + near[i]).collect();

        let started = std::time::Instant::now();
        let clean = cancel(&mic, &far, sr, &AecConfig::default());
        let elapsed = started.elapsed();

        assert_eq!(clean.len(), mic.len(), "output length must match mic");

        let lo = 2 * sr as usize;
        let raw_e = energy(&mic[lo..]);
        let res_e = energy(&clean[lo..]).max(1e-12);
        let erle_db = 10.0 * (raw_e / res_e).log10();
        assert!(erle_db >= 12.0, "ERLE {erle_db:.1} dB < 12 dB target");

        let dt = sr as usize..2 * sr as usize;
        let raw_corr = correlation(&mic[dt.clone()], &near[dt.clone()]);
        let clean_corr = correlation(&clean[dt.clone()], &near[dt]);
        assert!(
            clean_corr > 0.99,
            "near-end correlation {clean_corr:.4} ≤ 0.99 (raw baseline {raw_corr:.4})"
        );
        assert!(
            clean_corr > raw_corr + 0.03,
            "AEC did not improve near-end isolation: clean {clean_corr:.4} vs raw {raw_corr:.4}"
        );

        let budget = if cfg!(debug_assertions) {
            secs as f32
        } else {
            secs as f32 / 2.0
        };
        assert!(
            elapsed.as_secs_f32() < budget,
            "AEC took {:.3}s for {secs}s of audio (expected < {budget:.1}s)",
            elapsed.as_secs_f32()
        );
    }

    #[test]
    fn silent_far_end_is_passthrough() {
        let mic = noise(10_000, 0.4, 7);
        let far = vec![0.0f32; mic.len()];
        let clean = cancel(&mic, &far, 48_000, &AecConfig::default());
        assert_eq!(clean, mic);
    }

    #[test]
    fn dominant_near_end_is_preserved_exactly() {
        // The filter runs on every recording, so a headphone call with no echo must come back
        // untouched.
        let sr = 48_000u32;
        let n = sr as usize * 2;
        let mic: Vec<f32> = (0..n)
            .map(|i| 0.8 * (2.0 * std::f32::consts::PI * 330.0 * i as f32 / sr as f32).sin())
            .collect();
        let far = noise(n, 0.3, 4242);

        let clean = cancel(&mic, &far, sr, &AecConfig::default());
        assert_eq!(
            clean, mic,
            "dominant near-end must be preserved bit-for-bit"
        );
    }

    fn delayed_echo(
        n: usize,
        delay: usize,
        lead_silence: usize,
        seed: u64,
    ) -> (Vec<f32>, Vec<f32>) {
        let far = {
            let mut f = vec![0.0f32; lead_silence];
            f.extend(noise(n.saturating_sub(lead_silence), 0.5, seed));
            f.truncate(n);
            f.resize(n, 0.0);
            f
        };
        let mut mic = vec![0.0f32; n];
        if delay < n {
            mic[delay..n].copy_from_slice(&far[..(n - delay)]);
        }
        (mic, far)
    }

    #[test]
    fn estimate_delay_recovers_known_lag() {
        let max_lag = 480;
        for &delay in &[0usize, 1, 37, 200, 479] {
            let (mic, far) = delayed_echo(200_000, delay, 0, 11);
            assert_eq!(
                estimate_delay(&mic, &far, max_lag),
                delay,
                "planted delay {delay} not recovered"
            );
        }
    }

    #[test]
    fn estimate_delay_matches_full_fft_reference() {
        fn full_xcorr_argmax(mic: &[f32], far: &[f32], max_lag: usize) -> usize {
            let n = mic.len().min(far.len());
            let mut best = (0usize, f32::NEG_INFINITY);
            for lag in 0..max_lag.min(n) {
                let mut acc = 0.0f32;
                for i in lag..n {
                    acc += mic[i] * far[i - lag];
                }
                if acc > best.1 {
                    best = (lag, acc);
                }
            }
            best.0
        }
        let max_lag = 480;
        let n = DELAY_SEG_LEN - 4_000;
        for &delay in &[0usize, 240, 479] {
            let (mic, far) = delayed_echo(n, delay, 0, 99 + delay as u64);
            assert_eq!(
                estimate_delay(&mic, &far, max_lag),
                full_xcorr_argmax(&mic, &far, max_lag),
                "windowed estimate disagrees with full cross-correlation reference at delay {delay}"
            );
        }
    }

    #[test]
    fn estimate_delay_skips_leading_silence() {
        let max_lag = 480;
        let lead = DELAY_SEG_LEN * 4 + 50_000;
        let (mic, far) = delayed_echo(lead + 300_000, 88, lead, 7);
        assert_eq!(estimate_delay(&mic, &far, max_lag), 88);
    }

    #[test]
    fn estimate_delay_memory_bound_is_constant_in_n() {
        // Checked by arithmetic, because allocating hours of samples here would defeat the point.
        let max_lag = 480usize;
        let bound = delay_fft_len(DELAY_SEG_LEN, max_lag);
        assert_eq!(bound, 65536, "fft_len bound for max_lag=480 must be 65536");
        for &n in &[
            DELAY_SEG_LEN,
            10 * DELAY_SEG_LEN,
            142_700_000,
            48_000usize * 60 * 200,
        ] {
            assert_eq!(
                delay_fft_len(n, max_lag),
                bound,
                "fft_len must be constant for n={n}"
            );
            if n > DELAY_SEG_LEN {
                assert!(
                    delay_fft_len(n, max_lag) < (2 * n).next_power_of_two(),
                    "fft_len not bounded below the O(n) size for n={n}"
                );
            }
        }
        let largest_alloc_bytes = bound * std::mem::size_of::<Cf>();
        assert_eq!(
            largest_alloc_bytes,
            512 * 1024,
            "largest alloc must be exactly 512 KiB"
        );
        assert!(
            largest_alloc_bytes <= 1024 * 1024,
            "largest single allocation {largest_alloc_bytes} bytes exceeds 1 MiB"
        );
    }

    #[test]
    fn estimate_delay_invariant_to_recording_length() {
        let max_lag = 480;
        let delay = 53;
        let base_n = 120_000;
        let (mic_base, far_base) = delayed_echo(base_n, delay, 0, 2024);
        let short = estimate_delay(&mic_base, &far_base, max_lag);
        assert_eq!(short, delay, "base estimate must recover the planted delay");

        let mut mic_long = Vec::with_capacity(base_n * 5);
        let mut far_long = Vec::with_capacity(base_n * 5);
        for _ in 0..5 {
            mic_long.extend_from_slice(&mic_base);
            far_long.extend_from_slice(&far_base);
        }
        let long = estimate_delay(&mic_long, &far_long, max_lag);
        assert_eq!(
            long, delay,
            "delay estimate changed with recording length: {long} vs {delay}"
        );
    }

    #[test]
    fn estimate_delay_robust_to_localized_double_talk() {
        let max_lag = 480;
        let delay = 23;
        let n = DELAY_SEG_LEN * 8;
        let (mut mic, far) = delayed_echo(n, delay, 0, 555);
        let burst = noise(DELAY_SEG_LEN, 3.0, 9090);
        for i in 0..DELAY_SEG_LEN {
            mic[i] += burst[i];
        }
        assert_eq!(
            estimate_delay(&mic, &far, max_lag),
            delay,
            "localized double-talk fooled the delay estimate"
        );
    }

    #[test]
    fn estimate_delay_zero_on_empty_and_zero_maxlag() {
        let mic = noise(10_000, 0.4, 1);
        let far = noise(10_000, 0.4, 2);
        assert_eq!(estimate_delay(&[], &far, 480), 0, "empty mic → 0");
        assert_eq!(estimate_delay(&mic, &[], 480), 0, "empty far → 0");
        assert_eq!(estimate_delay(&mic, &far, 0), 0, "zero max_lag → 0");
    }

    #[test]
    fn estimate_delay_robust_to_strong_near_end() {
        let max_lag = 480;
        let delay = 71;
        let n = 250_000;
        let (mut mic, far) = delayed_echo(n, delay, 0, 313);
        let near = noise(n, 0.5, 4747);
        for i in 0..n {
            mic[i] += near[i];
        }
        assert_eq!(
            estimate_delay(&mic, &far, max_lag),
            delay,
            "strong uncorrelated near-end weakened the delay peak"
        );
    }

    #[test]
    fn estimate_delay_degenerate_inputs_never_panic() {
        let max_lag = 480;

        let short = noise(1_000, 0.4, 1);
        let long = noise(200_000, 0.4, 2);
        assert!(estimate_delay(&short, &long, max_lag) < max_lag);
        assert!(estimate_delay(&long, &short, max_lag) < max_lag);

        let tiny = noise(10, 0.4, 3);
        assert!(estimate_delay(&tiny, &tiny, max_lag) < max_lag);
        assert!(estimate_delay(&tiny, &tiny, 100_000) < 100_000);

        let mut bad = noise(100_000, 0.5, 4);
        bad[5_000] = f32::INFINITY;
        bad[60_000] = f32::NAN;
        let clean = noise(100_000, 0.5, 5);
        assert!(estimate_delay(&bad, &clean, max_lag) < max_lag);
        assert!(estimate_delay(&clean, &bad, max_lag) < max_lag);

        assert_eq!(estimate_delay(&[0.25f32], &[0.0f32], max_lag), 0);
        assert_eq!(
            estimate_delay(&noise(50_000, 0.4, 6), &vec![0.0f32; 50_000], max_lag),
            0
        );
    }

    #[test]
    fn length_matches_mic_for_non_block_multiples() {
        let cfg = AecConfig {
            filter_len: 64,
            ..AecConfig::default()
        };
        for &n in &[0usize, 1, 63, 64, 65, 200] {
            let mic = noise(n, 0.3, n as u64 + 1);
            let far = noise(n, 0.3, n as u64 + 99);
            assert_eq!(cancel(&mic, &far, 48_000, &cfg).len(), n);
        }
    }

    pub(crate) fn synthetic_echo_fixture() -> (Vec<f32>, Vec<f32>, Vec<f32>, u32, usize) {
        let sr = 48_000u32;
        let secs = 3usize;
        let n = sr as usize * secs;
        let far = noise(n, 0.5, 1);
        let mut h = vec![0.0f32; 256];
        for (k, slot) in h.iter_mut().enumerate().skip(50) {
            *slot = 0.15 * (-((k - 50) as f32) / 40.0).exp();
        }
        let echo = convolve(&far, &h);
        let mut near = vec![0.0f32; n];
        for (i, slot) in near.iter_mut().enumerate() {
            if i >= sr as usize && i < 2 * sr as usize {
                *slot = 0.7 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin();
            }
        }
        let mic: Vec<f32> = (0..n).map(|i| echo[i] + near[i]).collect();
        (mic, far, near, sr, n)
    }

    fn tail_erle_db(mic: &[f32], clean: &[f32], sr: u32) -> f32 {
        let lo = 2 * sr as usize;
        let raw_e = energy(&mic[lo..]);
        let res_e = energy(&clean[lo..]).max(1e-12);
        10.0 * (raw_e / res_e).log10()
    }

    fn drive_streaming(
        sr: u32,
        cfg: &AecConfig,
        lookahead: usize,
        mic: &[f32],
        far: &[f32],
        chunks: &[usize],
    ) -> Vec<f32> {
        let mut s = StreamingAec::new_with_lookahead(sr, cfg.clone(), lookahead);
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut ci = 0usize;
        while pos < mic.len() {
            let want = chunks[ci % chunks.len()].max(1);
            let end = (pos + want).min(mic.len());
            out.extend(s.push(&mic[pos..end], &far[pos..end]));
            pos = end;
            ci += 1;
        }
        out.extend(s.finish());
        out
    }

    #[test]
    fn streaming_matches_offline_erle() {
        let (mic, far, _near, sr, n) = synthetic_echo_fixture();
        let cfg = AecConfig::default();
        let lookahead = sr as usize / 2;
        let clean = drive_streaming(
            sr,
            &cfg,
            lookahead,
            &mic,
            &far,
            &[100, 4096, 1, 9000, 4095, 4097],
        );
        assert_eq!(clean.len(), n, "streaming total output length must equal n");

        let erle = tail_erle_db(&mic, &clean, sr);
        assert!(erle >= 12.0, "streaming tail ERLE {erle:.1} dB < 12 dB");
    }

    #[test]
    fn one_large_push_matches_irregular_chunks_at_fixed_lookahead() {
        let sr = 48_000u32;
        let n = 10_123usize;
        let cfg = AecConfig {
            filter_len: 64,
            ..AecConfig::default()
        };
        let lookahead = 512usize;
        let far = noise(n, 0.4, 97);
        let mut room = vec![0.0f32; 24];
        for (i, tap) in room.iter_mut().enumerate().skip(5) {
            *tap = 0.12 * (-((i - 5) as f32) / 8.0).exp();
        }
        let echo = convolve(&far, &room);
        let mic: Vec<f32> = echo
            .iter()
            .enumerate()
            .map(|(i, &v)| v + 0.15 * (i as f32 * 0.013).sin())
            .collect();

        let one = drive_streaming(sr, &cfg, lookahead, &mic, &far, &[n]);
        let irregular = drive_streaming(
            sr,
            &cfg,
            lookahead,
            &mic,
            &far,
            &[1, 17, 63, 64, 65, 511, 7, 1024],
        );
        assert_eq!(one.len(), n);
        assert_eq!(irregular.len(), n);
        assert_eq!(
            one.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            irregular.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            "fixed-lookahead output must be byte-identical across caller chunking"
        );
    }

    #[test]
    fn streaming_equals_shim() {
        let (mic, far, _near, sr, _n) = synthetic_echo_fixture();
        let cfg = AecConfig::default();
        let shim = cancel(&mic, &far, sr, &cfg);
        let direct = {
            let mut s = StreamingAec::new_with_lookahead(sr, cfg.clone(), mic.len());
            let mut out = s.push(&mic, &far);
            out.extend(s.finish());
            out.truncate(mic.len());
            out
        };
        assert_eq!(
            shim, direct,
            "one-chunk streaming must equal the cancel() shim bit-for-bit"
        );
    }

    #[test]
    fn lookahead_warmup_improves_opening() {
        let (mic, far, _near, sr, _n) = synthetic_echo_fixture();
        let cfg = AecConfig::default();

        let opening_erle = |clean: &[f32]| -> f32 {
            let hi = sr as usize;
            let raw_e = energy(&mic[..hi]);
            let res_e = energy(&clean[..hi]).max(1e-12);
            10.0 * (raw_e / res_e).log10()
        };

        let cold = drive_streaming(sr, &cfg, 0, &mic, &far, &[4096]);
        let warm = drive_streaming(sr, &cfg, sr as usize, &mic, &far, &[4096]);

        let cold_erle = opening_erle(&cold);
        let warm_erle = opening_erle(&warm);
        assert!(
            warm_erle > cold_erle + 1.0,
            "warm-up did not improve the opening: warm {warm_erle:.1} dB vs cold {cold_erle:.1} dB"
        );
    }

    #[test]
    fn streaming_silent_far_is_passthrough() {
        let mic = noise(20_000, 0.4, 7);
        let far = vec![0.0f32; mic.len()];
        let cfg = AecConfig::default();
        let clean = drive_streaming(48_000, &cfg, 8192, &mic, &far, &[333, 1, 5000, 4096]);
        assert_eq!(clean, mic, "silent far-end must pass through bit-for-bit");
    }

    #[test]
    fn streaming_dominant_near_preserved() {
        let sr = 48_000u32;
        let n = sr as usize * 2;
        let mic: Vec<f32> = (0..n)
            .map(|i| 0.8 * (2.0 * std::f32::consts::PI * 330.0 * i as f32 / sr as f32).sin())
            .collect();
        let far = noise(n, 0.3, 4242);
        let cfg = AecConfig::default();
        let clean = drive_streaming(sr, &cfg, 12_288, &mic, &far, &[7, 4096, 100, 9000]);
        assert_eq!(
            clean, mic,
            "dominant near-end must be preserved bit-for-bit"
        );
    }

    #[test]
    fn partial_final_block_via_push() {
        let cfg = AecConfig {
            filter_len: 64,
            ..AecConfig::default()
        };
        for &n in &[0usize, 1, 63, 64, 65, 200, 4097] {
            let mic = noise(n, 0.3, n as u64 + 1);
            let far = noise(n, 0.3, n as u64 + 99);
            let clean = drive_streaming(48_000, &cfg, 128, &mic, &far, &[37, 64, 1, 100]);
            assert_eq!(
                clean.len(),
                n,
                "streaming output length must equal n for n={n}"
            );
        }
    }
}
