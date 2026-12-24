//! Real-time Voice DSP pipeline (pure Rust):
//! 1. **High-Pass Filter (80 Hz)**: removes DC offset, desk vibration, and AC hum.
//! 2. **Acoustic Echo Canceller (AEC)**: 512-tap Normalized LMS (NLMS) adaptive filter @ 24 kHz
//!    (~21ms acoustic tail) with energy double-talk detector + soft residual echo suppressor
//!    (inspired by SpeexDSP / WebRTC AEC3).
//! 3. **RNNoise Neural Noise Suppression** (`nnnoiseless`, Mozilla/Xiph RNNoise in pure Rust):
//!    processes 10ms frames @ 48 kHz, suppresses keyboard clicks / fan / background chatter,
//!    and outputs neural Voice Activity Detection (`vad_prob`).
//! 4. **Soft Limiter / AGC**: keeps voice punchy without harsh digital clipping.

use std::collections::VecDeque;

use nnnoiseless::DenoiseState;

/// 48 kHz 10ms frame required by `nnnoiseless` (RNNoise).
pub const RNNOISE_FRAME_48K: usize = 480;

/// Simple 1st-order 80 Hz high-pass filter @ 48 kHz.
pub struct HighPassFilter {
    prev_x: f32,
    prev_y: f32,
    alpha: f32,
}

impl Default for HighPassFilter {
    fn default() -> Self {
        // RC = 1 / (2*pi*80), dt = 1/48000 -> alpha ~= 0.9896
        Self {
            prev_x: 0.0,
            prev_y: 0.0,
            alpha: 0.9896,
        }
    }
}

impl HighPassFilter {
    pub fn process_in_place(&mut self, buf: &mut [f32]) {
        for s in buf.iter_mut() {
            let x = *s;
            let y = self.alpha * (self.prev_y + x - self.prev_x);
            self.prev_x = x;
            self.prev_y = y;
            *s = y;
        }
    }
}

/// Pure-Rust Normalized LMS (NLMS) Acoustic Echo Canceller @ 24 kHz (~21ms echo tail)
/// with Double-Talk Detection (DTD) and residual echo suppression.
pub struct AcousticEchoCanceller {
    weights: Vec<f32>,
    far_hist: Vec<f32>,
    far_energy_ewma: f32,
    near_energy_ewma: f32,
}

impl AcousticEchoCanceller {
    const TAPS: usize = 512; // 21.3ms @ 24 kHz

    pub fn new() -> Self {
        Self {
            weights: vec![0.0; Self::TAPS],
            far_hist: vec![0.0; Self::TAPS],
            far_energy_ewma: 0.0,
            near_energy_ewma: 0.0,
        }
    }

    /// Cancels echo from `near_24k` using the corresponding speaker reference `far_24k`.
    pub fn process(&mut self, near_24k: &mut [f32], far_24k: &[f32]) {
        let len = near_24k.len().min(far_24k.len());
        if len == 0 {
            return;
        }

        let mut far_pow = 0.0f32;
        let mut near_pow = 0.0f32;
        for i in 0..len {
            far_pow += far_24k[i] * far_24k[i];
            near_pow += near_24k[i] * near_24k[i];
        }
        far_pow /= len as f32;
        near_pow /= len as f32;

        self.far_energy_ewma = self.far_energy_ewma * 0.7 + far_pow * 0.3;
        self.near_energy_ewma = self.near_energy_ewma * 0.7 + near_pow * 0.3;

        // If speaker is silent, skip filter adaptation to avoid weight drift.
        if self.far_energy_ewma < 1e-6 {
            return;
        }

        // Double-talk detector: freeze/slow adaptation when local speaker is much louder than echo.
        let double_talk = self.near_energy_ewma > self.far_energy_ewma * 1.8;
        let mu = if double_talk { 0.02 } else { 0.25 };

        for i in 0..len {
            // Shift far-end delay line
            self.far_hist.rotate_right(1);
            self.far_hist[0] = far_24k[i];

            let mut est_echo = 0.0f32;
            let mut norm = 1e-5f32;
            for k in 0..Self::TAPS {
                let x = self.far_hist[k];
                est_echo += self.weights[k] * x;
                norm += x * x;
            }

            let err = near_24k[i] - est_echo;
            let step = (mu * err) / norm;
            for k in 0..Self::TAPS {
                self.weights[k] = (self.weights[k] + step * self.far_hist[k]).clamp(-2.0, 2.0);
            }

            // Soft residual echo suppression when far-end is active and no local double-talk
            near_24k[i] = if !double_talk && self.far_energy_ewma > 1e-4 {
                err * 0.45
            } else {
                err
            };
        }
    }
}

/// Complete capture-side DSP chain: HPF -> RNNoise (48kHz) -> 24kHz downsample -> AEC -> Gain/Limiter -> VAD.
pub struct CaptureDsp {
    hpf: HighPassFilter,
    rnnoise: Box<DenoiseState<'static>>,
    aec: AcousticEchoCanceller,
    vad_hangover_frames: u32,
    /// Temporary 48kHz scratch buffer (RNNoise expects +/-32768.0 scale).
    rn_in: [f32; RNNOISE_FRAME_48K],
    rn_out: [f32; RNNOISE_FRAME_48K],
}

impl CaptureDsp {
    pub fn new() -> Self {
        Self {
            hpf: HighPassFilter::default(),
            rnnoise: DenoiseState::new(),
            aec: AcousticEchoCanceller::new(),
            vad_hangover_frames: 0,
            rn_in: [0.0; RNNOISE_FRAME_48K],
            rn_out: [0.0; RNNOISE_FRAME_48K],
        }
    }

    /// Processes one 20ms frame (`960` samples @ 48 kHz mono) and returns:
    /// `(480 samples @ 24 kHz mono, is_speaking, rms_level_0_to_1)`.
    pub fn process_20ms_48k(
        &mut self,
        pcm_48k: &mut [f32; 960],
        far_ref_24k: &[f32; 480],
        mic_gain: f32,
        enable_denoise: bool,
        enable_aec: bool,
    ) -> ([f32; 480], bool, f32) {
        // 1. High-pass filter (80 Hz)
        self.hpf.process_in_place(pcm_48k);

        // 2. RNNoise neural noise suppression (two 10ms / 480-sample chunks @ 48 kHz)
        let mut max_vad = 0.0f32;
        if enable_denoise {
            for chunk in pcm_48k.chunks_exact_mut(RNNOISE_FRAME_48K) {
                for (dst, &src) in self.rn_in.iter_mut().zip(chunk.iter()) {
                    *dst = src * 32768.0;
                }
                let vad = self.rnnoise.process_frame(&mut self.rn_out, &self.rn_in);
                max_vad = max_vad.max(vad);
                for (dst, &src) in chunk.iter_mut().zip(self.rn_out.iter()) {
                    *dst = (src / 32768.0).clamp(-1.0, 1.0);
                }
            }
        }

        // 3. Clean 2:1 anti-aliased downsample 48 kHz -> 24 kHz (480 samples)
        let mut out_24k = [0.0f32; 480];
        for i in 0..480 {
            out_24k[i] = 0.5 * (pcm_48k[i * 2] + pcm_48k[i * 2 + 1]);
        }

        // 4. Acoustic Echo Cancellation against speaker playback reference
        if enable_aec {
            self.aec.process(&mut out_24k, far_ref_24k);
        }

        // 5. Apply user mic gain + soft tanh limiter (zero harsh clipping)
        let gain = mic_gain.clamp(0.0, 2.5);
        let mut sum_sq = 0.0f32;
        for s in out_24k.iter_mut() {
            let v = (*s * gain).tanh();
            *s = v;
            sum_sq += v * v;
        }
        let rms = (sum_sq / 480.0).sqrt();

        // 6. Voice Activity Detection (RNNoise neural VAD + RMS gate + 300ms hangover)
        let active_now = if enable_denoise {
            (max_vad >= 0.35 && rms > 0.004) || rms > 0.035
        } else {
            rms > 0.008
        };
        if active_now {
            self.vad_hangover_frames = 15; // 15 * 20ms = 300ms smooth tail
        } else if self.vad_hangover_frames > 0 {
            self.vad_hangover_frames -= 1;
        }
        let is_speaking = self.vad_hangover_frames > 0;

        (out_24k, is_speaking, rms.min(1.0))
    }
}

/// Simple adaptive jitter buffer per remote speaker (target 2-3 frames = 40-60ms, cap 8 frames).
pub struct PeerJitterBuffer {
    queue: VecDeque<Vec<f32>>,
    primed: bool,
    last_tail: f32,
}

impl Default for PeerJitterBuffer {
    fn default() -> Self {
        Self {
            queue: VecDeque::with_capacity(8),
            primed: false,
            last_tail: 0.0,
        }
    }
}

impl PeerJitterBuffer {
    pub fn push(&mut self, frame_24k: Vec<f32>) {
        // Anti-bufferbloat cap: never let voice lag grow past 140ms (7 frames)
        while self.queue.len() >= 7 {
            let _ = self.queue.pop_front();
        }
        self.queue.push_back(frame_24k);
        if self.queue.len() >= 2 {
            self.primed = true;
        }
    }

    /// Pops one 20ms frame (480 samples @ 24kHz) or performs smooth PLC fade-out on underrun.
    pub fn pop_into(&mut self, dst: &mut [f32; 480]) -> bool {
        if !self.primed {
            dst.fill(0.0);
            return false;
        }
        if let Some(frame) = self.queue.pop_front() {
            let n = frame.len().min(480);
            dst[..n].copy_from_slice(&frame[..n]);
            if n < 480 {
                dst[n..].fill(0.0);
            }
            self.last_tail = dst[479];
            true
        } else {
            // Packet Loss Concealment (PLC): rapid exponential decay to silence (zero click)
            let mut v = self.last_tail;
            for s in dst.iter_mut() {
                v *= 0.92;
                *s = v;
            }
            self.last_tail = v;
            if v.abs() < 1e-4 {
                self.primed = false;
            }
            false
        }
    }
}

/// Linear resampler helper for arbitrary OS audio device sample rates <-> 48 kHz / 24 kHz.
pub fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return input.to_vec();
    }
    let ratio = src_rate as f64 / dst_rate as f64;
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let s0 = input[idx.min(input.len() - 1)];
        let s1 = input[(idx + 1).min(input.len() - 1)];
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aec_suppresses_pure_far_end_echo() {
        let mut aec = AcousticEchoCanceller::new();
        let far: Vec<f32> = (0..480).map(|i| (i as f32 * 0.08).sin() * 0.4).collect();
        let mut near = vec![0.0f32; 480];
        // Feed 15 frames of delayed echo so NLMS converges
        let mut final_rms = 1.0f32;
        for _ in 0..15 {
            for i in 0..480 {
                near[i] = if i >= 5 { far[i - 5] * 0.5 } else { 0.0 };
            }
            aec.process(&mut near, &far);
            final_rms = (near.iter().map(|x| x * x).sum::<f32>() / 480.0).sqrt();
        }
        let orig_rms = (far.iter().map(|x| (x * 0.5).powi(2)).sum::<f32>() / 480.0).sqrt();
        assert!(
            final_rms < orig_rms * 0.35,
            "AEC did not attenuate echo enough: orig={orig_rms:.4} after={final_rms:.4}"
        );
    }
}
