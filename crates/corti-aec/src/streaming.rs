use std::collections::VecDeque;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::{AecConfig, estimate_delay};

type Cf = Complex<f32>;

// Long on purpose: a stable delay lock is worth the memory, and only the opening waits for it.
const DEFAULT_LOOKAHEAD_SECS: f32 = 5.0;
// Zero is legal and means no warm-up; the top of the range caps the buffered audio.
const LOOKAHEAD_SECS_MIN: f32 = 0.0;
const LOOKAHEAD_SECS_MAX: f32 = 30.0;

// Must match the offline pass, which this reproduces.
const LEAK: f32 = 1e-5;
// Must match the offline pass, which this reproduces.
const SUPPRESS_FLOOR: f32 = 0.01;

// Read once and stored beside the settings, so a later change to the environment can't alter a
// retry.
pub fn configured_lookahead_seconds() -> f32 {
    std::env::var("CORTI_AEC_LOOKAHEAD_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_LOOKAHEAD_SECS)
        .clamp(LOOKAHEAD_SECS_MIN, LOOKAHEAD_SECS_MAX)
}

pub fn lookahead_samples_for(sample_rate: u32, filter_len: usize, seconds: f32) -> usize {
    let b = filter_len.max(1);
    let seconds = if seconds.is_finite() {
        seconds.clamp(LOOKAHEAD_SECS_MIN, LOOKAHEAD_SECS_MAX)
    } else {
        DEFAULT_LOOKAHEAD_SECS
    };
    let raw = (seconds * sample_rate as f32).round() as usize;
    round_up_to_block(raw, b)
}

fn round_up_to_block(n: usize, b: usize) -> usize {
    n.div_ceil(b) * b
}

// About 12 minutes of default blocks, so a caller draining once per push never loses one.
pub const MAX_BLOCK_STATS: usize = 4096;

// Keeps the level of digital silence finite.
const ENERGY_FLOOR: f32 = 1e-20;

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BlockStats {
    // The filter emits one sample per mic sample and skips the warm-up pass, so this is also the
    // time of the block's first mic sample, with no lookahead to subtract.
    pub t_start_secs: f64,
    pub mic_energy: f32,
    // Measured on the delay-aligned reference, not on the caller's chunk.
    pub far_energy: f32,
    pub echo_estimate_energy: f32,
    pub error_energy: f32,
    // Kept apart from `suppressed`: the two share one gate today, but that may change.
    pub double_talk: bool,
    pub suppressed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SpanStats {
    pub blocks: usize,
    // Averaged as energy and converted once, so one silent block can't dominate.
    pub mean_mic_db: f32,
    pub mean_echo_estimate_db: f32,
    pub mean_error_db: f32,
    pub double_talk_fraction: f32,
    pub suppressed_fraction: f32,
}

// `blocks` must be sorted by start time, which appending drained statistics already gives.
pub fn span_stats(blocks: &[BlockStats], start: f64, end: f64) -> Option<SpanStats> {
    let (start, end) = if end < start {
        (end, start)
    } else {
        (start, end)
    };

    let first_after_start = blocks.partition_point(|b| b.t_start_secs <= start);
    let lo = first_after_start.saturating_sub(1);
    let hi = blocks.partition_point(|b| b.t_start_secs <= end);
    if hi <= lo {
        return None;
    }
    let sel = &blocks[lo..hi];
    let n = sel.len() as f32;
    let mut mic = 0.0f64;
    let mut echo = 0.0f64;
    let mut err = 0.0f64;
    let mut dt = 0usize;
    let mut sup = 0usize;
    for b in sel {
        mic += b.mic_energy as f64;
        echo += b.echo_estimate_energy as f64;
        err += b.error_energy as f64;
        dt += usize::from(b.double_talk);
        sup += usize::from(b.suppressed);
    }
    let db = |total: f64| -> f32 {
        let mean = (total / sel.len() as f64) as f32;
        10.0 * mean.max(ENERGY_FLOOR).log10()
    };
    Some(SpanStats {
        blocks: sel.len(),
        mean_mic_db: db(mic),
        mean_echo_estimate_db: db(echo),
        mean_error_db: db(err),
        double_talk_fraction: dt as f32 / n,
        suppressed_fraction: sup as f32 / n,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct FinishOutput {
    pub audio: Vec<f32>,
    pub stats: Vec<BlockStats>,
    pub stats_dropped: u64,
    pub delay_samples: usize,
}

#[derive(Clone, Copy)]
struct BlockObservation {
    mic_energy: f32,
    far_energy: f32,
    echo_estimate_energy: f32,
    error_energy: f32,
    double_talk: bool,
    suppressed: bool,
}

// Output lengths don't match input lengths per push: nothing while warming up, then a burst, then
// steady; only the totals are equal.
pub struct StreamingAec {
    cfg: AecConfig,
    sample_rate: u32,
    b: usize,
    m: usize,
    fft: Arc<dyn Fft<f32>>,
    ifft: Arc<dyn Fft<f32>>,
    inv_m: f32,

    w: Vec<Cf>,
    p: Vec<f32>,
    prev_far: Vec<f32>,

    delay: usize,
    far_delay: VecDeque<f32>,

    warming: bool,
    lookahead_samples: usize,
    warm_mic: Vec<f32>,
    warm_far: Vec<f32>,
    w_frozen: Option<Vec<Cf>>,

    pend_mic: Vec<f32>,
    pend_far: Vec<f32>,

    pushed: usize,
    emitted: usize,

    // Pre-allocated, so a push never allocates here.
    stats: VecDeque<BlockStats>,
    stats_dropped: u64,
    // Advances only for recorded blocks, which keeps these times equal to the cleaned audio's.
    stats_clock: usize,

    // Reused between pushes, so none of these grows with the call.
    xspec: Vec<Cf>,
    yspec: Vec<Cf>,
    espec: Vec<Cf>,
    grad: Vec<Cf>,
}

impl StreamingAec {
    pub fn new(sample_rate: u32, cfg: AecConfig) -> Self {
        let seconds = configured_lookahead_seconds();
        Self::new_with_lookahead_seconds(sample_rate, cfg, seconds)
    }

    // Never re-reads the environment, so the durable record of these settings stays exact.
    pub fn new_with_lookahead_seconds(sample_rate: u32, cfg: AecConfig, seconds: f32) -> Self {
        let lookahead = lookahead_samples_for(sample_rate, cfg.filter_len, seconds);
        Self::build(sample_rate, cfg, lookahead)
    }

    pub fn new_with_lookahead(sample_rate: u32, cfg: AecConfig, lookahead_samples: usize) -> Self {
        let b = cfg.filter_len.max(1);
        let lookahead = round_up_to_block(lookahead_samples, b);
        Self::build(sample_rate, cfg, lookahead)
    }

    pub fn max_output_lag_samples(&self) -> usize {
        self.lookahead_samples.saturating_add(self.b)
    }

    pub fn block_stats(&mut self) -> Vec<BlockStats> {
        self.stats.drain(..).collect()
    }

    // A hole is always at the oldest end.
    pub fn stats_dropped(&self) -> u64 {
        self.stats_dropped
    }

    // Never re-estimated, so it holds for the rest of the call.
    pub fn locked_delay_samples(&self) -> Option<usize> {
        (!self.warming).then_some(self.delay)
    }

    fn record_block(&mut self, obs: BlockObservation) {
        let t_start_secs = self.stats_clock as f64 / self.sample_rate.max(1) as f64;
        self.stats_clock += self.b;
        if self.stats.len() >= MAX_BLOCK_STATS {
            self.stats.pop_front();
            self.stats_dropped += 1;
        }
        self.stats.push_back(BlockStats {
            t_start_secs,
            mic_energy: obs.mic_energy,
            far_energy: obs.far_energy,
            echo_estimate_energy: obs.echo_estimate_energy,
            error_energy: obs.error_energy,
            double_talk: obs.double_talk,
            suppressed: obs.suppressed,
        });
    }

    fn build(sample_rate: u32, cfg: AecConfig, lookahead_samples: usize) -> Self {
        let b = cfg.filter_len.max(1);
        let m = 2 * b;
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(m);
        let ifft = planner.plan_fft_inverse(m);
        Self {
            cfg,
            sample_rate,
            b,
            m,
            fft,
            ifft,
            inv_m: 1.0 / m as f32,
            w: vec![Cf::new(0.0, 0.0); m],
            p: vec![0.0f32; m],
            prev_far: vec![0.0f32; b],
            delay: 0,
            far_delay: VecDeque::new(),
            warming: true,
            lookahead_samples,
            warm_mic: Vec::new(),
            warm_far: Vec::new(),
            w_frozen: None,
            pend_mic: Vec::new(),
            pend_far: Vec::new(),
            pushed: 0,
            emitted: 0,
            stats: VecDeque::with_capacity(MAX_BLOCK_STATS),
            stats_dropped: 0,
            stats_clock: 0,
            xspec: vec![Cf::new(0.0, 0.0); m],
            yspec: vec![Cf::new(0.0, 0.0); m],
            espec: vec![Cf::new(0.0, 0.0); m],
            grad: vec![Cf::new(0.0, 0.0); m],
        }
    }

    pub fn push(&mut self, mic: &[f32], far: &[f32]) -> Vec<f32> {
        assert_eq!(mic.len(), far.len(), "mic/far chunk lengths must match");
        self.pushed += mic.len();
        let mut out = Vec::new();

        if self.warming {
            // Take only the opening's share: treating a whole-call push as the opening would make
            // the output depend on chunk size.
            let needed = self.lookahead_samples.saturating_sub(self.warm_mic.len());
            let opening = needed.min(mic.len());
            self.warm_mic.extend_from_slice(&mic[..opening]);
            self.warm_far.extend_from_slice(&far[..opening]);
            debug_assert!(self.warm_mic.len() <= self.lookahead_samples);
            if self.warm_mic.len() >= self.lookahead_samples {
                self.lock_and_emit_opening(&mut out);
            }
            if self.warming {
                self.emitted += out.len();
                return out;
            }
            // The rest of the same push is steady-state audio.
            self.stream_steady(&mic[opening..], &far[opening..], &mut out);
        } else {
            self.stream_steady(mic, far, &mut out);
        }
        self.emitted += out.len();
        out
    }

    pub fn finish(self) -> Vec<f32> {
        self.finish_with_stats().audio
    }

    pub fn finish_with_stats(mut self) -> FinishOutput {
        let mut out = Vec::new();

        if self.warming {
            self.lock_and_emit_opening(&mut out);
        }

        if !self.pend_mic.is_empty() {
            let pad = self.b - self.pend_mic.len();
            let mut mic_blk = std::mem::take(&mut self.pend_mic);
            let mut far_blk = std::mem::take(&mut self.pend_far);
            mic_blk.resize(self.b, 0.0);
            far_blk.resize(self.b, 0.0);
            let suppress = self.cfg.suppress_residual > 0.0;
            let (block, obs) =
                self.process_block(&mic_blk, &far_blk, true, suppress, SuppressW::Live);
            self.record_block(obs);
            out.extend_from_slice(&block);
            let _ = pad;
        }

        self.emitted += out.len();

        // Only the zero-padded last block can emit too much, so cutting the tail restores the
        // length.
        if self.emitted > self.pushed {
            let overshoot = self.emitted - self.pushed;
            let keep = out.len().saturating_sub(overshoot);
            out.truncate(keep);
        }

        FinishOutput {
            audio: out,
            stats: self.stats.drain(..).collect(),
            stats_dropped: self.stats_dropped,
            delay_samples: self.delay,
        }
    }

    fn lock_and_emit_opening(&mut self, out: &mut Vec<f32>) {
        // The offline path is this same kernel with a lookahead of the whole input.
        let max_lag = (self.sample_rate as f32 * self.cfg.max_lag_ms / 1000.0) as usize;
        self.delay = estimate_delay(&self.warm_mic, &self.warm_far, max_lag);

        // The delay is locked once per call, so a value at the edge of the search window explains a
        // bad cancellation.
        let sr = self.sample_rate.max(1) as f32;
        tracing::info!(
            target: "corti::aec",
            delay_samples = self.delay as u64,
            delay_ms = (self.delay as f32 * 1000.0 / sr) as f64,
            max_lag_samples = max_lag as u64,
            max_lag_ms = self.cfg.max_lag_ms as f64,
            warmup_samples = self.warm_mic.len() as u64,
            warmup_secs = (self.warm_mic.len() as f32 / sr) as f64,
            filter_len = self.b as u64,
            sample_rate = self.sample_rate,
            "locked AEC mic-to-far delay"
        );

        self.far_delay.clear();
        for _ in 0..self.delay {
            self.far_delay.push_back(0.0);
        }

        let warm_len = self.warm_mic.len();
        let whole = warm_len / self.b;
        let span = whole * self.b;

        let suppress = self.cfg.suppress_residual > 0.0;
        let warm_mic = std::mem::take(&mut self.warm_mic);
        let warm_far = std::mem::take(&mut self.warm_far);

        // Nothing is recorded here: this output is discarded, and recording it would put the
        // opening on the timeline twice.
        for k in 0..whole {
            let lo = k * self.b;
            let mic_blk = &warm_mic[lo..lo + self.b];
            let far_blk = &warm_far[lo..lo + self.b];
            let _ = self.process_block(mic_blk, far_blk, true, false, SuppressW::Live);
        }

        self.w_frozen = Some(self.w.clone());

        // The re-emit starts over from the first sample, so the filter history does too.
        self.prev_far.iter_mut().for_each(|v| *v = 0.0);
        self.far_delay.clear();
        for _ in 0..self.delay {
            self.far_delay.push_back(0.0);
        }

        for k in 0..whole {
            let lo = k * self.b;
            let mic_blk = &warm_mic[lo..lo + self.b];
            let far_blk = &warm_far[lo..lo + self.b];
            let (block, obs) =
                self.process_block(mic_blk, far_blk, true, suppress, SuppressW::Frozen);
            self.record_block(obs);
            out.extend_from_slice(&block);
        }

        self.w_frozen = None;

        // Not emitted yet, so they carry over to the next block.
        if span < warm_len {
            self.pend_mic.extend_from_slice(&warm_mic[span..]);
            self.pend_far.extend_from_slice(&warm_far[span..]);
        }

        self.warming = false;
    }

    // Never stages the caller's whole slice, so a one-shot push still uses bounded memory.
    fn stream_steady(&mut self, mic: &[f32], far: &[f32], out: &mut Vec<f32>) {
        debug_assert_eq!(mic.len(), far.len());
        let suppress = self.cfg.suppress_residual > 0.0;
        let mut pos = 0usize;

        if !self.pend_mic.is_empty() {
            let take = (self.b - self.pend_mic.len()).min(mic.len());
            self.pend_mic.extend_from_slice(&mic[..take]);
            self.pend_far.extend_from_slice(&far[..take]);
            pos = take;
            if self.pend_mic.len() == self.b {
                let mic_blk = std::mem::take(&mut self.pend_mic);
                let far_blk = std::mem::take(&mut self.pend_far);
                let (block, obs) =
                    self.process_block(&mic_blk, &far_blk, true, suppress, SuppressW::Live);
                self.record_block(obs);
                out.extend_from_slice(&block);
            }
        }

        while mic.len() - pos >= self.b {
            let (block, obs) = self.process_block(
                &mic[pos..pos + self.b],
                &far[pos..pos + self.b],
                true,
                suppress,
                SuppressW::Live,
            );
            self.record_block(obs);
            out.extend_from_slice(&block);
            pos += self.b;
        }

        self.pend_mic.extend_from_slice(&mic[pos..]);
        self.pend_far.extend_from_slice(&far[pos..]);
        debug_assert!(self.pend_mic.len() < self.b);
    }

    fn process_block(
        &mut self,
        mic_blk: &[f32],
        far_blk: &[f32],
        adapt: bool,
        suppress: bool,
        suppress_w: SuppressW,
    ) -> (Vec<f32>, BlockObservation) {
        debug_assert_eq!(mic_blk.len(), self.b);
        debug_assert_eq!(far_blk.len(), self.b);
        let b = self.b;
        let m = self.m;
        let inv_m = self.inv_m;

        // Primed with `delay` zeros, so popping one block here delays the far end by exactly that
        // much.
        let mut cur = [0.0f32; 0].to_vec();
        cur.reserve(b);
        for &v in far_blk {
            self.far_delay.push_back(v);
        }
        for _ in 0..b {
            cur.push(self.far_delay.pop_front().unwrap_or(0.0));
        }

        for s in self.xspec.iter_mut() {
            *s = Cf::new(0.0, 0.0);
        }
        for i in 0..b {
            self.xspec[i] = Cf::new(self.prev_far[i], 0.0);
        }
        for i in 0..b {
            self.xspec[b + i] = Cf::new(cur[i], 0.0);
        }
        self.fft.process(&mut self.xspec);

        // Overlap-save: only the last `b` samples are a valid linear convolution.
        for j in 0..m {
            self.yspec[j] = self.xspec[j] * self.w[j];
        }
        self.ifft.process(&mut self.yspec);

        let mut clean = vec![0.0f32; b];
        let mut d_energy = 0.0f32;
        let mut x_energy = 0.0f32;
        let mut y_energy = 0.0f32;
        let mut e_energy = 0.0f32;
        for i in 0..b {
            let y_i = self.yspec[b + i].re * inv_m;
            let e_i = mic_blk[i] - y_i;
            clean[i] = e_i;
            self.espec[i] = Cf::new(0.0, 0.0);
            self.espec[b + i] = Cf::new(e_i, 0.0);
            d_energy += mic_blk[i] * mic_blk[i];
            x_energy += cur[i] * cur[i];
            y_energy += y_i * y_i;
            e_energy += e_i * e_i;
        }

        let double_talk = d_energy > self.cfg.double_talk_ratio * x_energy;

        if adapt && !double_talk {
            for j in 0..m {
                let inst = self.xspec[j].norm_sqr();
                if inst > self.p[j] {
                    self.p[j] = inst.max(self.cfg.eps);
                } else {
                    self.p[j] = self.cfg.power_smoothing * self.p[j]
                        + (1.0 - self.cfg.power_smoothing) * inst;
                    self.p[j] = self.p[j].max(self.cfg.eps);
                }
            }
            self.fft.process(&mut self.espec);
            for j in 0..m {
                self.grad[j] =
                    (self.xspec[j].conj() * self.espec[j]).unscale(self.p[j] + self.cfg.eps);
            }
            // Keeping only the first `b` taps removes the circular wrap-around.
            self.ifft.process(&mut self.grad);
            for g in self.grad[..b].iter_mut() {
                *g = g.scale(inv_m);
            }
            for g in self.grad[b..].iter_mut() {
                *g = Cf::new(0.0, 0.0);
            }
            self.fft.process(&mut self.grad);
            for j in 0..m {
                self.w[j] = self.w[j].scale(1.0 - LEAK) + self.grad[j].scale(self.cfg.mu);
            }
        }

        // After `prev_far` has served as the first half of this block's FFT.
        self.prev_far.copy_from_slice(&cur);

        if !suppress {
            let obs = BlockObservation {
                mic_energy: d_energy,
                far_energy: x_energy,
                echo_estimate_energy: y_energy,
                error_energy: e_energy,
                double_talk,
                suppressed: false,
            };
            return (clean, obs);
        }

        // While the user is speaking the gain would eat their voice, so the block passes through.
        let alpha = self.cfg.suppress_residual;
        let eps = self.cfg.eps;
        let w_sup: &[Cf] = match suppress_w {
            SuppressW::Live => &self.w,
            SuppressW::Frozen => self.w_frozen.as_deref().unwrap_or(&self.w),
        };

        for j in 0..m {
            self.yspec[j] = self.xspec[j] * w_sup[j];
        }
        let mut yspec_td = self.yspec.clone();
        self.ifft.process(&mut yspec_td);

        let mut sd_energy = 0.0f32;
        let mut sx_energy = 0.0f32;
        // Suppression uses its own weights, so its energies replace the adaptation path's.
        let mut sy_energy = 0.0f32;
        let mut se_energy = 0.0f32;
        for i in 0..b {
            let y_i = yspec_td[b + i].re * inv_m;
            let e_i = mic_blk[i] - y_i;
            self.espec[i] = Cf::new(0.0, 0.0);
            self.espec[b + i] = Cf::new(e_i, 0.0);
            sd_energy += mic_blk[i] * mic_blk[i];
            sx_energy += cur[i] * cur[i];
            sy_energy += y_i * y_i;
            se_energy += e_i * e_i;
        }

        if sd_energy > self.cfg.double_talk_ratio * sx_energy {
            for i in 0..b {
                clean[i] = self.espec[b + i].re;
            }
            let obs = BlockObservation {
                mic_energy: sd_energy,
                far_energy: sx_energy,
                echo_estimate_energy: sy_energy,
                error_energy: se_energy,
                double_talk,
                suppressed: false,
            };
            return (clean, obs);
        }

        self.fft.process(&mut self.espec);
        for j in 0..m {
            let echo_pow = self.yspec[j].norm_sqr();
            let error_pow = self.espec[j].norm_sqr();
            let gain = (1.0 - alpha * echo_pow / (error_pow + eps)).max(SUPPRESS_FLOOR);
            self.espec[j] = self.espec[j].scale(gain);
        }
        self.ifft.process(&mut self.espec);
        let mut out_energy = 0.0f32;
        for i in 0..b {
            clean[i] = self.espec[b + i].re * inv_m;
            out_energy += clean[i] * clean[i];
        }
        let obs = BlockObservation {
            mic_energy: sd_energy,
            far_energy: sx_energy,
            echo_estimate_energy: sy_energy,
            // What the block emits is the suppressed signal.
            error_energy: out_energy,
            double_talk,
            suppressed: true,
        };
        (clean, obs)
    }
}

#[derive(Clone, Copy)]
enum SuppressW {
    Live,
    Frozen,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AecConfig;
    use crate::tests::{convolve, noise, synthetic_echo_fixture};

    fn stat(t: f64, mic: f32, echo: f32, err: f32, dt: bool, sup: bool) -> BlockStats {
        BlockStats {
            t_start_secs: t,
            mic_energy: mic,
            far_energy: 1.0,
            echo_estimate_energy: echo,
            error_energy: err,
            double_talk: dt,
            suppressed: sup,
        }
    }

    fn drive_with_stats(
        sr: u32,
        cfg: &AecConfig,
        lookahead: usize,
        mic: &[f32],
        far: &[f32],
    ) -> (Vec<f32>, Vec<BlockStats>) {
        let mut s = StreamingAec::new_with_lookahead(sr, cfg.clone(), lookahead);
        let mut out = s.push(mic, far);
        let mut stats = s.block_stats();
        let fin = s.finish_with_stats();
        out.extend(fin.audio);
        stats.extend(fin.stats);
        (out, stats)
    }

    #[test]
    fn stats_ring_is_bounded_and_counts_drops() {
        let sr = 8_000u32;
        let b = 32usize;
        let blocks = MAX_BLOCK_STATS + 137;
        let n = blocks * b;
        let cfg = AecConfig {
            filter_len: b,
            ..AecConfig::default()
        };
        let mic = noise(n, 0.3, 11);
        let far = noise(n, 0.3, 22);

        let mut s = StreamingAec::new_with_lookahead(sr, cfg, 0);
        let _ = s.push(&mic, &far);
        assert_eq!(
            s.stats_dropped(),
            (blocks - MAX_BLOCK_STATS) as u64,
            "every evicted block must be counted"
        );
        let drained = s.block_stats();
        assert_eq!(drained.len(), MAX_BLOCK_STATS, "ring must stay bounded");
        assert!(
            s.block_stats().is_empty(),
            "block_stats() drains: a second call must be empty"
        );

        let hop = b as f64 / sr as f64;
        let first_kept = (blocks - MAX_BLOCK_STATS) as f64 * hop;
        assert!(
            (drained[0].t_start_secs - first_kept).abs() < 1e-9,
            "oldest retained block starts at {} s, expected {first_kept} s",
            drained[0].t_start_secs
        );
        assert!(
            (drained[MAX_BLOCK_STATS - 1].t_start_secs - (blocks - 1) as f64 * hop).abs() < 1e-9
        );

        assert_eq!(s.stats_dropped(), (blocks - MAX_BLOCK_STATS) as u64);
    }

    #[test]
    fn stats_timeline_matches_the_emitted_audio() {
        let sr = 8_000u32;
        let b = 512usize;
        let hop = b as f64 / sr as f64;
        let secs = 4usize;
        let n = sr as usize * secs;
        let burst_start = 2 * sr as usize;
        let burst_end = burst_start + sr as usize / 2;

        let quiet = noise(n, 0.02, 5);
        let loud = noise(n, 0.6, 6);
        let far: Vec<f32> = (0..n)
            .map(|i| {
                if (burst_start..burst_end).contains(&i) {
                    loud[i]
                } else {
                    quiet[i]
                }
            })
            .collect();
        let mut h = vec![0.0f32; 64];
        for (k, slot) in h.iter_mut().enumerate().skip(8) {
            *slot = 0.3 * (-((k - 8) as f32) / 10.0).exp();
        }
        let mic = convolve(&far, &h);

        let cfg = AecConfig {
            filter_len: b,
            ..AecConfig::default()
        };
        let lookahead = round_up_to_block(sr as usize, b);
        assert_eq!(lookahead, 16 * b);
        let (audio, stats) = drive_with_stats(sr, &cfg, lookahead, &mic, &far);

        assert_eq!(audio.len(), n, "length invariant");
        assert_eq!(stats.len(), n.div_ceil(b), "one record per emitted block");
        assert_eq!(stats[0].t_start_secs, 0.0, "the clock starts at the call");
        for (k, st) in stats.iter().enumerate() {
            assert!(
                (st.t_start_secs - k as f64 * hop).abs() < 1e-9,
                "block {k} starts at {} s, expected {} s",
                st.t_start_secs,
                k as f64 * hop
            );
        }

        let median = |mut v: Vec<f32>| -> f32 {
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            v[v.len() / 2]
        };
        let onset = |pick: fn(&BlockStats) -> f32| -> f64 {
            let floor = 10.0 * median(stats.iter().map(pick).collect());
            stats
                .iter()
                .find(|s| pick(s) > floor)
                .expect("no block exceeded the quiet floor")
                .t_start_secs
        };
        for (what, t) in [
            ("far_energy", onset(|s| s.far_energy)),
            ("mic_energy", onset(|s| s.mic_energy)),
            ("echo_estimate_energy", onset(|s| s.echo_estimate_energy)),
        ] {
            assert!(
                t > 2.0 - hop && t <= 2.0,
                "{what} rose at {t:.3} s; the burst is at 2.000 s (block hop {hop:.3} s)"
            );
        }
    }

    #[test]
    fn gate_flags_agree_with_the_double_talk_regions() {
        let (mic, far, _near, sr, n) = synthetic_echo_fixture();
        let cfg = AecConfig::default();
        assert!(
            cfg.suppress_residual > 0.0,
            "fixture assumes suppression on"
        );
        let lookahead = round_up_to_block(sr as usize, cfg.filter_len);
        let (audio, stats) = drive_with_stats(sr, &cfg, lookahead, &mic, &far);
        assert_eq!(audio.len(), n);

        let hop = cfg.filter_len as f64 / sr as f64;
        let inside = |st: &BlockStats, lo: f64, hi: f64| {
            st.t_start_secs >= lo && st.t_start_secs + hop <= hi
        };

        let mut near_end_blocks = 0;
        let mut echo_only_blocks = 0;
        for st in &stats {
            // Both flags come from the same gate today; when the gates diverge this assertion
            // should fail.
            assert_eq!(
                st.suppressed, !st.double_talk,
                "at {:.3} s the suppressor and the adaptation gate disagreed",
                st.t_start_secs
            );

            if inside(st, 1.0, 2.0) {
                near_end_blocks += 1;
                assert!(
                    st.double_talk,
                    "block at {:.3} s is inside the near-end tone but the gate did not fire",
                    st.t_start_secs
                );
                assert!(
                    st.mic_energy > 4.0 * st.echo_estimate_energy,
                    "near-end block at {:.3} s: mic {:.3} vs echo estimate {:.3}",
                    st.t_start_secs,
                    st.mic_energy,
                    st.echo_estimate_energy
                );
            } else if inside(st, 2.0, 3.0) {
                echo_only_blocks += 1;
                assert!(
                    !st.double_talk,
                    "block at {:.3} s is echo-only but the gate fired",
                    st.t_start_secs
                );
                assert!(
                    st.error_energy < st.mic_energy,
                    "echo-only block at {:.3} s was not cancelled",
                    st.t_start_secs
                );
            }
        }
        assert!(near_end_blocks >= 4, "fixture should span several blocks");
        assert!(echo_only_blocks >= 4, "fixture should span several blocks");
    }

    #[test]
    fn recording_stats_does_not_change_the_audio() {
        let sr = 8_000u32;
        let b = 128usize;
        let n = 40_000usize;
        let cfg = AecConfig {
            filter_len: b,
            ..AecConfig::default()
        };
        let far = noise(n, 0.4, 31);
        let mut h = vec![0.0f32; 32];
        for (k, slot) in h.iter_mut().enumerate().skip(4) {
            *slot = 0.25 * (-((k - 4) as f32) / 8.0).exp();
        }
        let mic = convolve(&far, &h);

        let mut drained = StreamingAec::new_with_lookahead(sr, cfg.clone(), 4 * b);
        let mut a = Vec::new();
        for start in (0..n).step_by(1000) {
            let end = (start + 1000).min(n);
            a.extend(drained.push(&mic[start..end], &far[start..end]));
            let _ = drained.block_stats();
        }
        a.extend(drained.finish());

        let mut ignored = StreamingAec::new_with_lookahead(sr, cfg, 4 * b);
        let mut c = Vec::new();
        for start in (0..n).step_by(1000) {
            let end = (start + 1000).min(n);
            c.extend(ignored.push(&mic[start..end], &far[start..end]));
        }
        c.extend(ignored.finish());

        assert_eq!(a, c, "draining the stats ring changed the emitted audio");
    }

    #[test]
    fn locked_delay_is_none_until_warm_then_reported() {
        let sr = 8_000u32;
        let cfg = AecConfig {
            filter_len: 128,
            ..AecConfig::default()
        };
        let n = 8_000usize;
        let far = noise(n, 0.4, 77);
        let mic: Vec<f32> = (0..n)
            .map(|i| if i >= 40 { far[i - 40] * 0.5 } else { 0.0 })
            .collect();

        let mut s = StreamingAec::new_with_lookahead(sr, cfg, 4_000);
        assert_eq!(s.locked_delay_samples(), None, "not locked while warming");
        let _ = s.push(&mic[..1_000], &far[..1_000]);
        assert_eq!(s.locked_delay_samples(), None, "still warming");
        let _ = s.push(&mic[1_000..], &far[1_000..]);
        let locked = s.locked_delay_samples().expect("locked after warm-up");
        assert_eq!(locked, 40, "delay lock missed the synthetic 40-sample lag");
        assert_eq!(s.finish_with_stats().delay_samples, 40);
    }

    #[test]
    fn span_stats_covers_the_blocks_that_overlap_the_span() {
        let blocks: Vec<BlockStats> = (0..10)
            .map(|k| stat(k as f64 * 0.1, 1.0, 1.0, 1.0, false, true))
            .collect();

        let s = span_stats(&blocks, 0.25, 0.55).unwrap();
        assert_eq!(s.blocks, 4);

        assert_eq!(span_stats(&blocks, 0.25, 0.27).unwrap().blocks, 1);
        assert_eq!(span_stats(&blocks, 0.3, 0.3).unwrap().blocks, 1);
        assert_eq!(span_stats(&blocks, 0.55, 0.25).unwrap().blocks, 4);
        assert_eq!(span_stats(&blocks, -1.0, 99.0).unwrap().blocks, 10);
        assert!(span_stats(&blocks, -5.0, -1.0).is_none());
        assert!(span_stats(&[], 0.0, 1.0).is_none());
    }

    #[test]
    fn span_stats_averages_energy_then_converts_to_db() {
        // The mean is over energy: averaging decibels would give 2.39.
        let blocks = vec![
            stat(0.0, 1.0, 10.0, 0.5, true, false),
            stat(0.1, 3.0, 30.0, 1.5, false, true),
            stat(0.2, 1.0, 10.0, 0.5, false, true),
            stat(0.3, 3.0, 30.0, 1.5, false, true),
        ];
        let s = span_stats(&blocks, 0.0, 0.3).unwrap();
        assert_eq!(s.blocks, 4);
        assert!((s.mean_mic_db - 10.0 * 2.0f32.log10()).abs() < 1e-4);
        assert!((s.mean_echo_estimate_db - 10.0 * 20.0f32.log10()).abs() < 1e-4);
        assert!((s.mean_error_db - 10.0 * 1.0f32.log10()).abs() < 1e-4);
        assert!((s.double_talk_fraction - 0.25).abs() < 1e-6);
        assert!((s.suppressed_fraction - 0.75).abs() < 1e-6);

        let echo = vec![stat(0.0, 4.0, 3.0, 0.2, false, true)];
        let e = span_stats(&echo, 0.0, 0.0).unwrap();
        assert!(e.mean_mic_db - e.mean_echo_estimate_db < 3.0);

        let silent = vec![stat(0.0, 0.0, 0.0, 0.0, false, false)];
        let z = span_stats(&silent, 0.0, 0.0).unwrap();
        assert_eq!(z.mean_mic_db, -200.0);
        assert!(z.mean_error_db.is_finite());
    }
}
