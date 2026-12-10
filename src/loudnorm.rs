/// Adaptive Speech Loudnorm (ITU-R BS.1770 K-weighting @ 48 kHz + Noise Gate + Peak Limiter)
pub struct SpeechLoudnorm {
    enabled: bool,
    // f64 biquad states prevent precision loss on 38 Hz HPF at 48 kHz
    s1_z1: f64,
    s1_z2: f64,
    s2_z1: f64,
    s2_z2: f64,
    win_buf: [f32; 125],
    win_idx: usize,
    win_count: usize,
    win_sum: f64,
    noise_floor: f32,
    current_gain: f32,
}

impl Default for SpeechLoudnorm {
    fn default() -> Self {
        Self::new(true)
    }
}

impl SpeechLoudnorm {
    const TARGET_LUFS: f32 = -16.0;
    const MAX_GAIN_DB: f32 = 14.0;
    const MIN_GAIN_DB: f32 = -12.0;
    const SILENCE_LUFS: f32 = -52.0;
    const CEILING: f32 = 0.92;

    // ITU-R BS.1770-4 K-weighting biquad coefficients for 48000 Hz
    const S1_B0: f64 = 1.53512485958697;
    const S1_B1: f64 = -2.69169618940638;
    const S1_B2: f64 = 1.19839281085285;
    const S1_A1: f64 = -1.69065929318241;
    const S1_A2: f64 = 0.73248077421585;

    const S2_B0: f64 = 1.0;
    const S2_B1: f64 = -2.0;
    const S2_B2: f64 = 1.0;
    const S2_A1: f64 = -1.99004745483398;
    const S2_A2: f64 = 0.99007225036621;

    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            s1_z1: 0.0,
            s1_z2: 0.0,
            s2_z1: 0.0,
            s2_z2: 0.0,
            win_buf: [0.0; 125],
            win_idx: 0,
            win_count: 0,
            win_sum: 0.0,
            noise_floor: 1e-7,
            current_gain: 1.0,
        }
    }

    pub fn reset(&mut self) {
        self.s1_z1 = 0.0;
        self.s1_z2 = 0.0;
        self.s2_z1 = 0.0;
        self.s2_z2 = 0.0;
        self.win_buf.fill(0.0);
        self.win_idx = 0;
        self.win_count = 0;
        self.win_sum = 0.0;
        self.noise_floor = 1e-7;
        self.current_gain = 1.0;
    }

    #[inline]
    fn k_weight_sample(&mut self, x: f32) -> f32 {
        let xd = x as f64;
        let y1 = Self::S1_B0 * xd + self.s1_z1;
        self.s1_z1 = Self::S1_B1 * xd - Self::S1_A1 * y1 + self.s1_z2;
        self.s1_z2 = Self::S1_B2 * xd - Self::S1_A2 * y1;

        let y2 = Self::S2_B0 * y1 + self.s2_z1;
        self.s2_z1 = Self::S2_B1 * y1 - Self::S2_A1 * y2 + self.s2_z2;
        self.s2_z2 = Self::S2_B2 * y1 - Self::S2_A2 * y2;
        y2 as f32
    }

    #[inline]
    fn soft_clip(x: f32) -> f32 {
        let ax = x.abs();
        if ax <= Self::CEILING {
            return x;
        }
        let excess = ax - Self::CEILING;
        let head = 1.0 - Self::CEILING;
        let compressed = Self::CEILING + head * (excess / (excess + head));
        compressed.copysign(x)
    }

    pub fn process_48k(&mut self, pcm: &mut [f32], frames: usize, channels: usize) {
        self.process_with_rate(pcm, frames, channels, 48_000);
    }

    pub fn process_with_rate(&mut self, pcm: &mut [f32], frames: usize, channels: usize, sample_rate: u32) {
        if !self.enabled || frames == 0 || channels == 0 {
            return;
        }
        let total = frames * channels;
        if pcm.len() < total {
            return;
        }

        let mut energy_sum = 0.0f32;
        let mut packet_peak = 0.0f32;
        for f in 0..frames {
            let base = f * channels;
            let mono = if channels == 1 {
                let s = pcm[base];
                packet_peak = packet_peak.max(s.abs());
                s
            } else {
                let l = pcm[base];
                let r = pcm[base + 1];
                packet_peak = packet_peak.max(l.abs()).max(r.abs());
                0.5 * (l + r)
            };
            let kw = self.k_weight_sample(mono);
            energy_sum += kw * kw;
        }

        let sr = sample_rate.max(8_000) as f32;
        let frame_ms = (frames as f32) * (1000.0 / sr);
        let frame_energy = (energy_sum / (frames as f32)).max(1e-12);
        let frame_lufs = -0.691 + 10.0 * frame_energy.log10();

        if frame_lufs > -75.0 && frame_lufs < -40.0 {
            if frame_energy < self.noise_floor {
                self.noise_floor = 0.85 * self.noise_floor + 0.15 * frame_energy;
            } else {
                self.noise_floor = 0.995 * self.noise_floor + 0.005 * frame_energy;
            }
        }

        let snr_db = 10.0 * (frame_energy / self.noise_floor.max(1e-12)).log10();
        let is_speech = frame_lufs > Self::SILENCE_LUFS && snr_db > 8.0;

        if is_speech {
            if self.win_count == self.win_buf.len() {
                self.win_sum -= self.win_buf[self.win_idx] as f64;
            } else {
                self.win_count += 1;
            }
            self.win_buf[self.win_idx] = frame_energy;
            self.win_sum += frame_energy as f64;
            self.win_idx = (self.win_idx + 1) % self.win_buf.len();
            if self.win_idx == 0 {
                self.win_sum = self.win_buf[..self.win_count].iter().map(|&v| v as f64).sum();
            }
        }

        let desired_gain = if self.win_count > 0 {
            let mean_energy = ((self.win_sum / (self.win_count as f64)) as f32).max(1e-12);
            let integrated_lufs = -0.691 + 10.0 * mean_energy.log10();
            let diff_db = (Self::TARGET_LUFS - integrated_lufs).clamp(Self::MIN_GAIN_DB, Self::MAX_GAIN_DB);
            let raw_gain = 10.0f32.powf(diff_db * 0.05);
            if is_speech {
                raw_gain
            } else {
                self.current_gain * 0.98 + 1.0 * 0.02
            }
        } else {
            1.0
        };

        let safe_gain = if packet_peak * desired_gain > Self::CEILING && packet_peak > 1e-6 {
            (Self::CEILING / packet_peak).min(desired_gain)
        } else {
            desired_gain
        };

        let alpha = if safe_gain < self.current_gain {
            1.0 - (-frame_ms / 8.0).exp()
        } else {
            1.0 - (-frame_ms / 320.0).exp()
        };
        let target_gain = self.current_gain + alpha * (safe_gain - self.current_gain);

        let inv_frames = 1.0 / (frames as f32);
        let start_gain = self.current_gain;
        for f in 0..frames {
            let g = start_gain + (target_gain - start_gain) * ((f as f32) * inv_frames);
            let base = f * channels;
            for ch in 0..channels {
                pcm[base + ch] = Self::soft_clip(pcm[base + ch] * g);
            }
        }
        self.current_gain = target_gain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boosts_quiet_speech_and_prevents_clipping() {
        let mut ln = SpeechLoudnorm::new(true);
        let mut input = vec![0.0f32; 960];
        for (i, s) in input.iter_mut().enumerate() {
            let t = (i as f32) / 48_000.0;
            *s = 0.03 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        }
        let mut out = Vec::new();
        for _ in 0..40 {
            let mut buf = input.clone();
            ln.process_48k(&mut buf, 960, 1);
            out = buf;
        }
        let peak = out.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!(peak > 0.08, "expected quiet signal to be boosted, got peak={}", peak);
        assert!(peak <= 1.0, "expected no clipping above 1.0, got peak={}", peak);
    }
}
