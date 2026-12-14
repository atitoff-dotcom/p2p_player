use ringbuf::HeapCons;
use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Arc;

#[cfg(target_os = "android")]
pub mod android;

#[cfg(not(target_os = "android"))]
pub mod desktop;

pub trait AudioDriver: Send {
    fn open(&mut self) -> Option<u32>;
    fn write(&mut self, samples: &[f32]) -> usize;
    fn get_sample_rate(&self) -> u32;
}

pub struct AudioOutputStream {
    pub sample_rate: u32,
    _handle: Option<Box<dyn Any>>,
}

impl AudioOutputStream {
    pub fn new(sample_rate: u32, handle: Option<Box<dyn Any>>) -> Self {
        Self { sample_rate, _handle: handle }
    }
}

pub fn start_default_output(
    cons: HeapCons<f32>,
    is_playing: Arc<AtomicBool>,
    clear_rb: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
) -> AudioOutputStream {
    #[cfg(target_os = "android")]
    { android::aaudio::start_aaudio_output(cons, is_playing, clear_rb, volume_bits) }

    #[cfg(not(target_os = "android"))]
    { desktop::cpal::start_cpal_output(cons, is_playing, clear_rb, volume_bits) }
}
