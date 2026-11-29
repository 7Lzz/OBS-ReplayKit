// mic dsp chain: rnnoise suppressor, obs noise gate and ramped volume fader
use crate::audio::mic_test::SENSITIVITY_MIN;
use crate::audio::rnnoise::{FRAME_SIZE, Rnnoise};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub struct MicChainParams {
    noise_suppression: AtomicBool,
    sensitivity_db: AtomicI32,
}

impl MicChainParams {
    pub fn new(noise_suppression: bool, sensitivity_db: i32) -> Self {
        Self {
            noise_suppression: AtomicBool::new(noise_suppression),
            sensitivity_db: AtomicI32::new(sensitivity_db),
        }
    }

    pub fn noise_suppression(&self) -> bool {
        self.noise_suppression.load(Ordering::Relaxed)
    }

    pub fn sensitivity_db(&self) -> i32 {
        self.sensitivity_db.load(Ordering::Relaxed)
    }

    pub fn set_noise_suppression(&self, on: bool) {
        self.noise_suppression.store(on, Ordering::Relaxed);
    }

    pub fn set_sensitivity(&self, db: i32) {
        self.sensitivity_db.store(db, Ordering::Relaxed);
    }
}

// slice of the obs mic chain reproduced in obs order: noise suppression, noise gate, volume fader
pub struct MicChain {
    channels: usize,
    suppressor: MicNoiseSuppressor,
    gate: MicNoiseGate,
    params: Arc<MicChainParams>,
}

impl MicChain {
    pub fn new(sample_rate: u32, channels: usize, params: Arc<MicChainParams>) -> Self {
        Self {
            channels,
            suppressor: MicNoiseSuppressor::new(channels),
            gate: MicNoiseGate::new(sample_rate, channels),
            params,
        }
    }

    // returns (gate_peak, peak, sum_squares)
    pub fn process(
        &mut self,
        samples: &mut [f32],
        frames: usize,
        from_gain: f64,
        to_gain: f64,
    ) -> (f32, f32, f64) {
        let count = frames * self.channels;
        self.suppressor.process(samples, frames, self.params.noise_suppression());

        let mut gate_peak = 0.0f32;
        for &s in samples.iter().take(count) {
            let abs = s.abs();
            if abs > gate_peak {
                gate_peak = abs;
            }
        }

        self.gate.process(samples, frames, self.params.sensitivity_db());

        let mut peak = 0.0f32;
        let mut sum_squares = 0.0f64;
        if frames > 0 {
            for (i, slot) in samples.iter_mut().take(count).enumerate() {
                let frame_pos = (i / self.channels) + 1;
                let gain = from_gain + (to_gain - from_gain) * frame_pos as f64 / frames as f64;
                let value = (*slot as f64 * gain) as f32;
                *slot = value;
                let abs = value.abs();
                if abs > peak {
                    peak = abs;
                }
                sum_squares += (value as f64) * (value as f64);
            }
        }
        (gate_peak, peak, sum_squares)
    }
}

// obs noise gate with 25 ms attack, 200 ms hold, 150 ms release, 5 db close hysteresis and cubic attenuation
pub struct MicNoiseGate {
    channels: usize,
    sample_inv: f32,
    attack_rate: f32,
    release_rate: f32,
    hold_seconds: f32,
    mix_step: f32,
    level: f32,
    attenuation: f32,
    held: f32,
    mix: f32,
    open: bool,
}

impl MicNoiseGate {
    pub const CLOSE_GAP_DB: i32 = 5;
    const ATTACK_MS: f64 = 25.0;
    const HOLD_MS: f64 = 200.0;
    const RELEASE_MS: f64 = 150.0;
    const MIX_RAMP_MS: f64 = 10.0;

    pub fn new(sample_rate: u32, channels: usize) -> Self {
        let sr = sample_rate as f64;
        Self {
            channels,
            sample_inv: 1.0 / sample_rate as f32,
            attack_rate: (1.0 / (Self::ATTACK_MS / 1000.0 * sr)) as f32,
            release_rate: (1.0 / (Self::RELEASE_MS / 1000.0 * sr)) as f32,
            hold_seconds: (Self::HOLD_MS / 1000.0) as f32,
            mix_step: (1.0 / (Self::MIX_RAMP_MS / 1000.0 * sr)) as f32,
            level: 0.0,
            attenuation: 0.0,
            held: 0.0,
            mix: 0.0,
            open: false,
        }
    }

    pub fn process(&mut self, samples: &mut [f32], frames: usize, sensitivity_db: i32) {
        let mix_target = if sensitivity_db > SENSITIVITY_MIN { 1.0f32 } else { 0.0f32 };
        let open_threshold = 10.0f64.powf(sensitivity_db as f64 / 20.0) as f32;
        let close_db = (sensitivity_db - Self::CLOSE_GAP_DB).max(SENSITIVITY_MIN);
        let close_threshold = 10.0f64.powf(close_db as f64 / 20.0) as f32;

        for f in 0..frames {
            let at = f * self.channels;
            let mut current = samples[at].abs();
            for c in 1..self.channels {
                current = current.max(samples[at + c].abs());
            }

            if current > open_threshold && !self.open {
                self.open = true;
            }
            if self.level < close_threshold && self.open {
                self.held += self.sample_inv;
                if self.held > self.hold_seconds {
                    self.open = false;
                }
            } else {
                self.held = 0.0;
            }

            self.level = self.level.max(current) - self.release_rate;
            self.attenuation = if self.open {
                (self.attenuation + self.attack_rate).min(1.0)
            } else {
                (self.attenuation - self.release_rate).max(0.0)
            };

            if self.mix < mix_target {
                self.mix = (self.mix + self.mix_step).min(mix_target);
            } else if self.mix > mix_target {
                self.mix = (self.mix - self.mix_step).max(mix_target);
            }
            let gain = 1.0 + self.mix * (self.attenuation * self.attenuation * self.attenuation - 1.0);
            for c in 0..self.channels {
                samples[at + c] *= gain;
            }
        }
    }
}

// per-channel rnnoise suppressor with constant 2-frame latency and click-free 30 ms wet/dry ramp
pub struct MicNoiseSuppressor {
    channels: usize,
    state: Vec<SuppressedChannel>,
    step: f32,
    wet: f32,
}

impl MicNoiseSuppressor {
    pub const LATENCY: usize = 2 * FRAME_SIZE;
    const RAMP_SECONDS: f32 = 0.03;
    const SAMPLE_RATE: f32 = 48_000.0;
    const INT16_SCALE: f32 = 32_768.0;

    pub fn new(channels: usize) -> Self {
        let mut state = Vec::with_capacity(channels);
        for _ in 0..channels {
            state.push(SuppressedChannel::new());
        }
        Self {
            channels,
            state,
            step: 1.0 / (Self::RAMP_SECONDS * Self::SAMPLE_RATE),
            wet: 0.0,
        }
    }

    pub fn process(&mut self, samples: &mut [f32], frames: usize, enabled: bool) {
        let target = if enabled { 1.0f32 } else { 0.0f32 };
        for f in 0..frames {
            if self.wet < target {
                self.wet = (self.wet + self.step).min(target);
            } else if self.wet > target {
                self.wet = (self.wet - self.step).max(target);
            }
            for c in 0..self.channels {
                let at = f * self.channels + c;
                let (suppressed, dry) = self.state[c].process(samples[at]);
                samples[at] = dry + self.wet * (suppressed - dry);
            }
        }
    }
}

struct SuppressedChannel {
    denoiser: Rnnoise,
    collected: [f32; FRAME_SIZE],
    processed: [f32; FRAME_SIZE],
    delay: [f32; MicNoiseSuppressor::LATENCY],
    fill: usize,
    delay_pos: usize,
}

impl SuppressedChannel {
    fn new() -> Self {
        Self {
            denoiser: Rnnoise::new(),
            collected: [0.0; FRAME_SIZE],
            processed: [0.0; FRAME_SIZE],
            delay: [0.0; MicNoiseSuppressor::LATENCY],
            fill: 0,
            delay_pos: 0,
        }
    }

    fn process(&mut self, x: f32) -> (f32, f32) {
        let dry = self.delay[self.delay_pos];
        self.delay[self.delay_pos] = x;
        self.delay_pos += 1;
        if self.delay_pos == MicNoiseSuppressor::LATENCY {
            self.delay_pos = 0;
        }

        let wet = self.processed[self.fill] / MicNoiseSuppressor::INT16_SCALE;
        self.collected[self.fill] = x * MicNoiseSuppressor::INT16_SCALE;
        self.fill += 1;
        if self.fill == FRAME_SIZE {
            self.processed.copy_from_slice(&self.collected);
            self.denoiser.process_frame(&mut self.processed);
            self.fill = 0;
        }
        (wet, dry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_gate_attenuates_quiet_and_opens_for_loud_signal() {
        let mut gate = MicNoiseGate::new(48_000, 1);
        // quiet signal below -30 db should stay closed after mix ramps up
        let mut quiet = vec![0.001f32; 2000];
        gate.process(&mut quiet, 2000, -30);
        assert!(quiet[1999].abs() < 1e-5, "expected closed gate, got {}", quiet[1999]);

        // loud signal above -30 db should open gate and ramp up over 25 ms (1200 samples)
        let mut loud = vec![0.5f32; 2000];
        gate.process(&mut loud, 2000, -30);
        assert!(loud[1999] > 0.49, "expected open gate, got {}", loud[1999]);
    }

    #[test]
    fn noise_gate_floor_bypasses_effect() {
        let mut gate = MicNoiseGate::new(48_000, 1);
        let mut samples = vec![0.0001f32; 1000];
        gate.process(&mut samples, 1000, SENSITIVITY_MIN);
        assert!((samples[999] - 0.0001).abs() < 1e-6);
    }

    #[test]
    fn suppressor_dry_path_preserves_latency_aligned_signal() {
        let mut sup = MicNoiseSuppressor::new(1);
        let total = MicNoiseSuppressor::LATENCY + 100;
        let mut buf = vec![0.0f32; total];
        buf[0] = 0.75;
        sup.process(&mut buf, total, false);
        assert!((buf[MicNoiseSuppressor::LATENCY] - 0.75).abs() < 1e-6);
    }

    #[test]
    fn mic_chain_applies_gain_and_reports_peaks() {
        let params = Arc::new(MicChainParams::new(false, SENSITIVITY_MIN));
        let mut chain = MicChain::new(48_000, 2, params);
        // prime past 2-frame suppressor delay
        let mut prime = vec![0.25f32; MicNoiseSuppressor::LATENCY * 2];
        let _ = chain.process(&mut prime, MicNoiseSuppressor::LATENCY, 1.0, 1.0);

        let frames = 480;
        let mut buf = vec![0.25f32; frames * 2];
        let (gate_peak, peak, sum_sq) = chain.process(&mut buf, frames, 1.0, 2.0);
        assert!((gate_peak - 0.25).abs() < 1e-4, "gate_peak={gate_peak}");
        assert!((peak - 0.50).abs() < 1e-3, "peak={peak}");
        assert!(sum_sq > 0.0 && sum_sq.is_finite());
    }
}
