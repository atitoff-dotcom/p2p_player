use crate::drivers::{AudioDriver, AudioOutputStream};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::{traits::*, HeapCons};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

pub struct CpalDriver {
    sample_rate: u32,
}

impl CpalDriver {
    pub fn new() -> Self {
        Self { sample_rate: 48000 }
    }
}

impl Default for CpalDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDriver for CpalDriver {
    fn open(&mut self) -> Option<u32> {
        let host = cpal::default_host();
        let device = host.default_output_device()?;
        let def_cfg = device.default_output_config().ok()?;
        self.sample_rate = def_cfg.sample_rate().0;
        Some(self.sample_rate)
    }

    fn write(&mut self, samples: &[f32]) -> usize {
        samples.len()
    }

    fn get_sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

pub fn start_cpal_output(
    mut cons: HeapCons<f32>,
    is_playing: Arc<AtomicBool>,
    clear_rb: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
) -> AudioOutputStream {
    let init = || -> Option<AudioOutputStream> {
        let host = cpal::default_host();
        let device = host.default_output_device()?;
        let def_cfg = device.default_output_config().ok()?;
        let sample_rate = def_cfg.sample_rate().0;
        let out_channels = def_cfg.channels() as usize;
        let config = cpal::StreamConfig {
            channels: def_cfg.channels(),
            sample_rate: def_cfg.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };
        let stream = device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                if clear_rb.swap(false, Ordering::SeqCst) {
                    while cons.try_pop().is_some() {}
                }
                if !is_playing.load(Ordering::Relaxed) {
                    data.fill(0.0);
                    return;
                }
                let vol = f32::from_bits(volume_bits.load(Ordering::Relaxed));
                let apply_vol = (vol - 1.0).abs() > 1e-4;
                let mut pair = [0.0f32; 2];
                for frame in data.chunks_mut(out_channels) {
                    let (mut l, mut r) = if cons.occupied_len() >= 2 {
                        cons.pop_slice(&mut pair);
                        (pair[0], pair[1])
                    } else {
                        (0.0, 0.0)
                    };
                    if apply_vol {
                        l *= vol;
                        r *= vol;
                    }
                    if let Some(s) = frame.get_mut(0) { *s = l; }
                    if let Some(s) = frame.get_mut(1) { *s = r; }
                    for ch in frame.iter_mut().skip(2) { *ch = 0.0; }
                }
            },
            |_| {},
            None,
        ).ok()?;
        stream.play().ok()?;
        Some(AudioOutputStream::new(sample_rate, Some(Box::new(stream))))
    };
    init().unwrap_or_else(|| AudioOutputStream::new(48000, None))
}
