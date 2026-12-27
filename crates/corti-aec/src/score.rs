use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct AecScores {
    pub echo_suppression: f32,
    pub near_end_preservation: f32,
    pub combined: f32,
    pub erle_db: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct AecScore {
    pub echo_suppression: f32,
    pub near_end_preservation: f32,
    pub combined: f32,
}

pub fn score(mic: &[f32], far_end: &[f32], clean: &[f32], sample_rate: u32) -> AecScore {
    let suppression = echo_suppression(clean, far_end, sample_rate);
    let preservation = near_end_preservation(mic, far_end, clean, sample_rate);
    AecScore {
        echo_suppression: suppression,
        near_end_preservation: preservation,
        combined: 0.7 * suppression + 0.3 * preservation,
    }
}

fn echo_suppression(clean: &[f32], far_end: &[f32], sample_rate: u32) -> f32 {
    let win = (sample_rate as usize) / 2;
    let step = win / 2;
    let n = clean.len().min(far_end.len());
    if n < win {
        return 0.5;
    }

    let mut sum_corr = 0.0f64;
    let mut count = 0u32;
    let mut pos = 0;
    while pos + win <= n {
        let c = &clean[pos..pos + win];
        let f = &far_end[pos..pos + win];
        let f_energy: f64 = f.iter().map(|&v| v as f64 * v as f64).sum();
        if f_energy > 1e-10 {
            let corr = normalized_correlation(c, f);
            sum_corr += corr.abs() as f64;
            count += 1;
        }
        pos += step;
    }

    if count == 0 {
        return 0.5;
    }
    let mean_corr = (sum_corr / count as f64) as f32;
    (1.0 - mean_corr).clamp(0.0, 1.0)
}

fn near_end_preservation(mic: &[f32], far_end: &[f32], clean: &[f32], sample_rate: u32) -> f32 {
    let win = (sample_rate as usize) / 2;
    let step = win / 2;
    let n = mic.len().min(far_end.len()).min(clean.len());
    if n < win {
        return 1.0;
    }

    let mut sum_ratio = 0.0f64;
    let mut count = 0u32;
    let mut pos = 0;
    while pos + win <= n {
        let m = &mic[pos..pos + win];
        let f = &far_end[pos..pos + win];
        let c = &clean[pos..pos + win];

        let m_energy: f64 = m.iter().map(|&v| v as f64 * v as f64).sum();
        let f_energy: f64 = f.iter().map(|&v| v as f64 * v as f64).sum();

        if m_energy > 2.0 * f_energy && m_energy > 1e-10 {
            let corr = normalized_correlation(m, f).abs();
            if corr < 0.5 {
                let c_energy: f64 = c.iter().map(|&v| v as f64 * v as f64).sum();
                let ratio = (c_energy / m_energy).min(1.0);
                sum_ratio += ratio;
                count += 1;
            }
        }
        pos += step;
    }

    if count == 0 {
        // With nothing to measure, report no damage.
        return 1.0;
    }
    (sum_ratio / count as f64) as f32
}

pub fn erle_db(
    raw_mic: &[f32],
    cleaned: &[f32],
    far_end: &[f32],
    sample_rate: u32,
    near_ref: Option<&[f32]>,
) -> f32 {
    // Reserved for windowing by far-end activity.
    let _ = (far_end, sample_rate);
    let n = raw_mic.len().min(cleaned.len());
    if n == 0 {
        return 0.0;
    }

    let near_gate = near_ref.map(|r| {
        let m = r.len().min(n);
        let rms = (r[..m].iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / m.max(1) as f64)
            .sqrt() as f32;
        0.05 * rms
    });

    let mut echo_energy = 0.0f64;
    let mut residual_energy = 0.0f64;
    for i in 0..n {
        if let (Some(thresh), Some(r)) = (near_gate, near_ref)
            && r.get(i).is_some_and(|v| v.abs() > thresh)
        {
            continue;
        }
        echo_energy += (raw_mic[i] as f64) * (raw_mic[i] as f64);
        residual_energy += (cleaned[i] as f64) * (cleaned[i] as f64);
    }

    if echo_energy <= 1e-12 {
        return 0.0;
    }
    let residual_energy = residual_energy.max(1e-12);
    (10.0 * (echo_energy / residual_energy).log10()) as f32
}

fn normalized_correlation(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len() as f64;
    let ma: f64 = a.iter().map(|&v| v as f64).sum::<f64>() / n;
    let mb: f64 = b.iter().map(|&v| v as f64).sum::<f64>() / n;
    let (mut num, mut da, mut db) = (0.0f64, 0.0f64, 0.0f64);
    for i in 0..a.len() {
        let (xa, xb) = (a[i] as f64 - ma, b[i] as f64 - mb);
        num += xa * xb;
        da += xa * xa;
        db += xb * xb;
    }
    let denom = (da.sqrt() * db.sqrt()).max(1e-12);
    (num / denom) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, amp: f32, seed: u64) -> Vec<f32> {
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

    #[test]
    fn erle_db_high_when_canceller_works() {
        let sr = 48_000u32;
        let n = sr as usize;
        let far = noise(n, 0.5, 1);
        let raw_mic = far.clone();
        let cleaned: Vec<f32> = far.iter().map(|&v| v * 0.0316).collect();

        let erle = erle_db(&raw_mic, &cleaned, &far, sr, None);
        assert!(
            erle > 12.0,
            "erle_db {erle:.1} dB <= 12 dB for a working canceller"
        );
        assert!((erle - 30.0).abs() < 1.5, "erle_db {erle:.1} dB not ~30 dB");
    }

    #[test]
    fn erle_db_near_zero_for_passthrough() {
        let sr = 48_000u32;
        let far = noise(sr as usize, 0.5, 2);
        let raw_mic = far.clone();
        let erle = erle_db(&raw_mic, &raw_mic, &far, sr, None);
        assert!(erle.abs() < 0.01, "passthrough erle_db {erle:.3} dB not ~0");
    }

    #[test]
    fn erle_db_excludes_near_end_active_samples() {
        // Without the mask, the preserved near end would pull the ratio towards 0 dB.
        let sr = 48_000u32;
        let n = sr as usize;
        let half = n / 2;
        let far = noise(n, 0.5, 3);

        let mut raw_mic = vec![0.0f32; n];
        let mut cleaned = vec![0.0f32; n];
        let mut near_ref = vec![0.0f32; n];
        for i in 0..n {
            if i < half {
                raw_mic[i] = far[i];
                cleaned[i] = far[i] * 0.0316;
            } else {
                let v = 0.8 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin();
                raw_mic[i] = v;
                cleaned[i] = v;
                near_ref[i] = v;
            }
        }

        let with_mask = erle_db(&raw_mic, &cleaned, &far, sr, Some(&near_ref));
        assert!(
            with_mask > 12.0,
            "masked erle_db {with_mask:.1} dB <= 12 dB (near-end samples not excluded?)"
        );

        let no_mask = erle_db(&raw_mic, &cleaned, &far, sr, None);
        assert!(
            no_mask < with_mask - 6.0,
            "mask did not exclude near-end: masked {with_mask:.1} dB vs unmasked {no_mask:.1} dB"
        );
    }

    #[test]
    fn perfect_cancellation_scores_high() {
        let sr = 48_000u32;
        let n = sr as usize * 2;
        let far: Vec<f32> = (0..n).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        let mic = far.clone();
        let clean = vec![0.0f32; n];
        let s = score(&mic, &far, &clean, sr);
        assert!(
            s.echo_suppression > 0.95,
            "echo_suppression={}",
            s.echo_suppression
        );
    }

    #[test]
    fn no_cancellation_scores_low() {
        let sr = 48_000u32;
        let n = sr as usize * 2;
        let far: Vec<f32> = (0..n).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        let mic = far.clone();
        let s = score(&mic, &far, &mic, sr);
        assert!(
            s.echo_suppression < 0.15,
            "echo_suppression={}",
            s.echo_suppression
        );
    }

    #[test]
    fn near_end_preservation_detects_voice_loss() {
        let sr = 48_000u32;
        let n = sr as usize * 2;
        let mic: Vec<f32> = (0..n)
            .map(|i| 0.8 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin())
            .collect();
        let far: Vec<f32> = (0..n).map(|i| 0.1 * ((i as f32 * 0.37).sin())).collect();
        let s_good = score(&mic, &far, &mic, sr);
        let clean_bad = vec![0.0f32; n];
        let s_bad = score(&mic, &far, &clean_bad, sr);
        assert!(
            s_good.near_end_preservation > s_bad.near_end_preservation + 0.5,
            "good={} bad={}",
            s_good.near_end_preservation,
            s_bad.near_end_preservation
        );
    }
}
