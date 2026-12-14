/// Fast pure-Rust WSOLA (Waveform Similarity Overlap-Add) speech time-stretcher.
/// Uses precomputed mono buffer and contiguous slice dot-products for ARM64 NEON auto-vectorization.
pub struct WsolaStretcher {
    sample_rate: usize,
    half_win: usize,   // 12 ms hop (576 samples @ 48 kHz)
    win_len: usize,    // 24 ms full window (1152 samples @ 48 kHz)
    search_rad: usize, // 10 ms search radius (480 samples @ 48 kHz)
    hann: Vec<f32>,
    in_buf: Vec<f32>,   // interleaved stereo [L, R, ...]
    mono_buf: Vec<f32>, // contiguous mono [M, ...] for SIMD dot products
    out_buf: Vec<f32>,  // interleaved stereo [L, R, ...]
    ola_tail: Vec<f32>, // stereo overlap-add tail of length half_win * 2
    in_pos: f64,
    prev_next_frame: usize,
    initialized: bool,
}

impl WsolaStretcher {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8000) as usize;
        let half_win = ((sr * 12) / 1000).max(64); // 12 ms
        let win_len = half_win * 2;                // 24 ms
        let search_rad = ((sr * 10) / 1000).max(32); // 10 ms
        let mut hann = Vec::with_capacity(win_len);
        for i in 0..win_len {
            let phase = (std::f32::consts::PI * (i as f32)) / (win_len as f32);
            let s = phase.sin();
            hann.push(s * s);
        }
        Self {
            sample_rate: sr,
            half_win,
            win_len,
            search_rad,
            hann,
            in_buf: Vec::with_capacity(sr * 2),
            mono_buf: Vec::with_capacity(sr),
            out_buf: Vec::with_capacity(sr * 2),
            ola_tail: vec![0.0; half_win * 2],
            in_pos: 0.0,
            prev_next_frame: 0,
            initialized: false,
        }
    }

    pub fn reset(&mut self) {
        self.in_buf.clear();
        self.mono_buf.clear();
        self.out_buf.clear();
        self.ola_tail.fill(0.0);
        self.in_pos = 0.0;
        self.prev_next_frame = 0;
        self.initialized = false;
    }

    #[inline]
    pub fn push_stereo_frame(&mut self, l: f32, r: f32) {
        self.in_buf.push(l);
        self.in_buf.push(r);
        self.mono_buf.push(0.5 * (l + r));
    }

    #[inline]
    fn dot_and_energy(a: &[f32], b: &[f32]) -> (f32, f32) {
        let mut dot0 = 0.0f32;
        let mut dot1 = 0.0f32;
        let mut dot2 = 0.0f32;
        let mut dot3 = 0.0f32;
        let mut e0 = 0.0f32;
        let mut e1 = 0.0f32;
        let mut e2 = 0.0f32;
        let mut e3 = 0.0f32;

        let ca = a.chunks_exact(4);
        let cb = b.chunks_exact(4);
        for (xa, xb) in ca.zip(cb) {
            dot0 += xa[0] * xb[0];
            dot1 += xa[1] * xb[1];
            dot2 += xa[2] * xb[2];
            dot3 += xa[3] * xb[3];
            e0 += xb[0] * xb[0];
            e1 += xb[1] * xb[1];
            e2 += xb[2] * xb[2];
            e3 += xb[3] * xb[3];
        }
        ((dot0 + dot1) + (dot2 + dot3), (e0 + e1) + (e2 + e3) + 1e-12)
    }

    fn find_best_offset(&self, ref_frame: usize, nom_frame: usize, min_f: usize, max_f: usize) -> usize {
        if min_f >= max_f {
            return min_f;
        }
        let len = self.half_win;
        let ref_slice = &self.mono_buf[ref_frame..ref_frame + len];
        let mut best_off = nom_frame.clamp(min_f, max_f);
        let mut best_score = f32::NEG_INFINITY;

        // Coarse SIMD pass (step 3)
        let mut cand = min_f;
        while cand <= max_f {
            let cand_slice = &self.mono_buf[cand..cand + len];
            let (dot, energy) = Self::dot_and_energy(ref_slice, cand_slice);
            let score = dot * energy.sqrt().recip();
            if score > best_score {
                best_score = score;
                best_off = cand;
            }
            cand += 3;
        }

        // Fine SIMD pass +-2 frames
        let fine_min = best_off.saturating_sub(2).max(min_f);
        let fine_max = (best_off + 2).min(max_f);
        for cand in fine_min..=fine_max {
            let cand_slice = &self.mono_buf[cand..cand + len];
            let (dot, energy) = Self::dot_and_energy(ref_slice, cand_slice);
            let score = dot * energy.sqrt().recip();
            if score > best_score {
                best_score = score;
                best_off = cand;
            }
        }

        best_off
    }

    pub fn process(&mut self, speed: f32) -> &[f32] {
        self.out_buf.clear();
        let spd = (speed as f64).clamp(0.75, 2.5);
        let avail_frames = self.mono_buf.len();
        let needed_margin = self.win_len + self.search_rad + 4;
        if avail_frames < needed_margin {
            return &self.out_buf;
        }

        if !self.initialized {
            for i in 0..self.half_win {
                let w = self.hann[self.half_win + i];
                self.ola_tail[i * 2] = self.in_buf[i * 2] * w;
                self.ola_tail[i * 2 + 1] = self.in_buf[i * 2 + 1] * w;
            }
            self.prev_next_frame = self.half_win;
            self.in_pos = (self.half_win as f64) * spd;
            self.initialized = true;
        }

        let hop_in = (self.half_win as f64) * spd;
        let max_start = avail_frames.saturating_sub(self.win_len + 1);

        while (self.in_pos as usize) + self.search_rad <= max_start {
            let nom = self.in_pos.round() as usize;
            let min_f = nom.saturating_sub(self.search_rad);
            let max_f = (nom + self.search_rad).min(max_start);
            let ref_frame = self.prev_next_frame.min(max_start);
            let best = self.find_best_offset(ref_frame, nom, min_f, max_f);

            for i in 0..self.half_win {
                let w_in = self.hann[i];
                let src_idx = (best + i) * 2;
                let tail_idx = i * 2;
                self.out_buf.push(self.ola_tail[tail_idx] + self.in_buf[src_idx] * w_in);
                self.out_buf.push(self.ola_tail[tail_idx + 1] + self.in_buf[src_idx + 1] * w_in);
            }

            for i in 0..self.half_win {
                let w_out = self.hann[self.half_win + i];
                let src_idx = (best + self.half_win + i) * 2;
                let tail_idx = i * 2;
                self.ola_tail[tail_idx] = self.in_buf[src_idx] * w_out;
                self.ola_tail[tail_idx + 1] = self.in_buf[src_idx + 1] * w_out;
            }

            self.prev_next_frame = best + self.half_win;
            self.in_pos += hop_in;
        }

        let earliest = (self.in_pos as usize).min(self.prev_next_frame);
        let safe_keep_from = earliest.saturating_sub(self.half_win + self.search_rad + 4);
        if safe_keep_from > self.sample_rate / 4 {
            self.in_buf.drain(0..(safe_keep_from * 2));
            self.mono_buf.drain(0..safe_keep_from);
            self.in_pos -= safe_keep_from as f64;
            self.prev_next_frame = self.prev_next_frame.saturating_sub(safe_keep_from);
        }

        &self.out_buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wsola_duration_scaling_and_pitch_preservation() {
        let sr = 48_000u32;
        let mut wsola = WsolaStretcher::new(sr);
        let freq = 440.0f32;
        for n in 0..(sr as usize * 2) {
            let t = (n as f32) / (sr as f32);
            let s = 0.5 * (2.0 * std::f32::consts::PI * freq * t).sin();
            wsola.push_stereo_frame(s, s);
        }
        let out = wsola.process(1.5);
        let out_frames = out.len() / 2;
        assert!(out_frames > 58_000 && out_frames < 66_000, "unexpected out_frames={}", out_frames);

        let mid_start = out_frames / 4;
        let mid_end = (out_frames * 3) / 4;
        let mut crossings = 0usize;
        for f in mid_start..mid_end {
            let a = out[f * 2];
            let b = out[(f + 1) * 2];
            if (a < 0.0 && b >= 0.0) || (a >= 0.0 && b < 0.0) {
                crossings += 1;
            }
        }
        let dur_sec = (mid_end - mid_start) as f32 / (sr as f32);
        let est_freq = (crossings as f32) / (2.0 * dur_sec);
        assert!((est_freq - freq).abs() < 3.0, "pitch shifted: est_freq={}", est_freq);
    }
}
