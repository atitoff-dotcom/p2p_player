use crate::audio::android_log;
use crate::drivers::{AudioDriver, AudioOutputStream};
use ringbuf::{traits::*, HeapCons};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct AAudioDriver {
    stream: *mut ndk_sys::AAudioStream,
    sample_rate: u32,
    is_i16: bool,
    buf_i16: Vec<i16>,
}

unsafe impl Send for AAudioDriver {}

impl AAudioDriver {
    pub fn new() -> Self {
        Self {
            stream: std::ptr::null_mut(),
            sample_rate: 48000,
            is_i16: false,
            buf_i16: Vec::with_capacity(1920),
        }
    }

    pub fn is_open(&self) -> bool {
        !self.stream.is_null()
    }

    pub fn close(&mut self) {
        if !self.stream.is_null() {
            unsafe {
                let _ = ndk_sys::AAudioStream_requestStop(self.stream);
                let _ = ndk_sys::AAudioStream_close(self.stream);
            }
            self.stream = std::ptr::null_mut();
        }
    }

    fn write_checked(&mut self, samples: &[f32]) -> Result<usize, i32> {
        if self.stream.is_null() {
            return Err(-1);
        }
        if samples.is_empty() {
            return Ok(0);
        }
        let frames_to_write = (samples.len() / 2) as i32;
        if frames_to_write <= 0 {
            return Ok(0);
        }
        let timeout_nanos: i64 = 20_000_000;
        unsafe {
            let state = ndk_sys::AAudioStream_getState(self.stream);
            if state == ndk_sys::AAUDIO_STREAM_STATE_DISCONNECTED as i32
                || state == ndk_sys::AAUDIO_STREAM_STATE_CLOSING as i32
                || state == ndk_sys::AAUDIO_STREAM_STATE_CLOSED as i32
            {
                return Err(ndk_sys::AAUDIO_ERROR_DISCONNECTED);
            }
            let written = if self.is_i16 {
                self.buf_i16.clear();
                self.buf_i16.extend(samples.iter().map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16));
                ndk_sys::AAudioStream_write(
                    self.stream,
                    self.buf_i16.as_ptr() as *const std::ffi::c_void,
                    frames_to_write,
                    timeout_nanos,
                )
            } else {
                ndk_sys::AAudioStream_write(
                    self.stream,
                    samples.as_ptr() as *const std::ffi::c_void,
                    frames_to_write,
                    timeout_nanos,
                )
            };
            if written < 0 {
                Err(written)
            } else {
                Ok((written as usize) * 2)
            }
        }
    }
}

impl Default for AAudioDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDriver for AAudioDriver {
    fn open(&mut self) -> Option<u32> {
        self.close();
        android_log("AAudioDriver::open: starting AAudio initialization...");
        unsafe {
            let mut builder: *mut ndk_sys::AAudioStreamBuilder = std::ptr::null_mut();
            let b_res = ndk_sys::AAudio_createStreamBuilder(&mut builder);
            if b_res != 0 || builder.is_null() {
                android_log(&format!("AAudio_createStreamBuilder failed code {}", b_res));
                return None;
            }
            ndk_sys::AAudioStreamBuilder_setDirection(builder, ndk_sys::AAUDIO_DIRECTION_OUTPUT as i32);
            ndk_sys::AAudioStreamBuilder_setUsage(builder, ndk_sys::AAUDIO_USAGE_MEDIA as i32);
            ndk_sys::AAudioStreamBuilder_setContentType(builder, ndk_sys::AAUDIO_CONTENT_TYPE_SPEECH as i32);
            ndk_sys::AAudioStreamBuilder_setChannelCount(builder, 2);
            ndk_sys::AAudioStreamBuilder_setPerformanceMode(builder, ndk_sys::AAUDIO_PERFORMANCE_MODE_NONE as i32);
            ndk_sys::AAudioStreamBuilder_setBufferCapacityInFrames(builder, 16384);
            ndk_sys::AAudioStreamBuilder_setFormat(builder, ndk_sys::AAUDIO_FORMAT_PCM_FLOAT);
            ndk_sys::AAudioStreamBuilder_setSampleRate(builder, 48000);
            let mut stream: *mut ndk_sys::AAudioStream = std::ptr::null_mut();
            let mut res = ndk_sys::AAudioStreamBuilder_openStream(builder, &mut stream);
            if res != 0 || stream.is_null() {
                android_log(&format!("AAudio open FLOAT failed ({}), trying I16 @ 48000...", res));
                ndk_sys::AAudioStreamBuilder_setFormat(builder, ndk_sys::AAUDIO_FORMAT_PCM_I16);
                res = ndk_sys::AAudioStreamBuilder_openStream(builder, &mut stream);
            }
            if res != 0 || stream.is_null() {
                android_log(&format!("AAudio open I16 @ 48000 failed ({}), trying I16 @ auto-rate...", res));
                ndk_sys::AAudioStreamBuilder_setSampleRate(builder, 0);
                res = ndk_sys::AAudioStreamBuilder_openStream(builder, &mut stream);
            }
            if res != 0 || stream.is_null() {
                android_log(&format!("AAudio open I16 auto failed ({}), trying completely UNSPECIFIED...", res));
                ndk_sys::AAudioStreamBuilder_setFormat(builder, ndk_sys::AAUDIO_FORMAT_UNSPECIFIED as i32);
                res = ndk_sys::AAudioStreamBuilder_openStream(builder, &mut stream);
            }
            ndk_sys::AAudioStreamBuilder_delete(builder);
            if res != 0 || stream.is_null() {
                android_log(&format!("AAudio openStream completely failed with error {}", res));
                return None;
            }
            let fmt = ndk_sys::AAudioStream_getFormat(stream);
            if fmt != ndk_sys::AAUDIO_FORMAT_PCM_FLOAT && fmt != ndk_sys::AAUDIO_FORMAT_PCM_I16 {
                android_log(&format!("AAudio unsupported format: {}", fmt));
                ndk_sys::AAudioStream_close(stream);
                return None;
            }
            self.is_i16 = fmt == ndk_sys::AAUDIO_FORMAT_PCM_I16;
            let burst = ndk_sys::AAudioStream_getFramesPerBurst(stream);
            let cap = ndk_sys::AAudioStream_getBufferCapacityInFrames(stream);
            if burst > 0 || cap > 0 {
                let desired = if burst > 0 { (burst * 32).max(16384) } else { 16384 };
                let target_buf = if cap > 0 { cap } else { desired };
                let actual_buf = ndk_sys::AAudioStream_setBufferSizeInFrames(stream, target_buf);
                android_log(&format!("AAudio buffer configured: burst={}, cap={}, target={}, actual={}", burst, cap, target_buf, actual_buf));
            }
            let req = ndk_sys::AAudioStream_requestStart(stream);
            if req != 0 {
                android_log(&format!("AAudioStream_requestStart failed code {}", req));
                ndk_sys::AAudioStream_close(stream);
                return None;
            }
            let actual_rate = ndk_sys::AAudioStream_getSampleRate(stream) as u32;
            self.sample_rate = if actual_rate > 0 { actual_rate } else { 48000 };
            self.stream = stream;
            android_log(&format!("AAudio stream started! Rate: {}, is_i16: {}, burst: {}", self.sample_rate, self.is_i16, burst));
            Some(self.sample_rate)
        }
    }

    fn write(&mut self, samples: &[f32]) -> usize {
        match self.write_checked(samples) {
            Ok(n) => n,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(20));
                0
            }
        }
    }

    fn get_sample_rate(&self) -> u32 { self.sample_rate }
}

impl Drop for AAudioDriver {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn start_aaudio_output(mut cons: HeapCons<f32>, is_playing: Arc<AtomicBool>, clear_rb: Arc<AtomicBool>, volume_bits: Arc<AtomicU32>) -> AudioOutputStream {
    let mut driver = AAudioDriver::new();
    let rate = match driver.open() {
        Some(r) => r,
        None => {
            android_log("WARN: AAudio initial open failed; will retry on Play");
            48000
        }
    };
    let handle = std::thread::Builder::new().name("aaudio-out".into()).spawn(move || {
        unsafe {
            extern "C" { fn setpriority(which: i32, who: u32, prio: i32) -> i32; }
            let _ = setpriority(0, 0, -16);
        }
        let mut buf_f32 = [0.0f32; 3840];
        loop {
            if clear_rb.swap(false, Ordering::SeqCst) { while cons.try_pop().is_some() {} }
            if !is_playing.load(Ordering::Relaxed) {
                if driver.is_open() {
                    buf_f32.fill(0.0);
                    if let Err(err) = driver.write_checked(&buf_f32) {
                        android_log(&format!("AAudio disconnected while paused (err={}), closing stream", err));
                        driver.close();
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            if !driver.is_open() {
                android_log("AAudio stream closed, reopening on Play...");
                if driver.open().is_none() {
                    is_playing.store(false, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
            let avail = (cons.occupied_len() & !1).min(buf_f32.len());
            if avail == 0 {
                std::thread::sleep(Duration::from_millis(3));
                continue;
            }
            let popped = cons.pop_slice(&mut buf_f32[..avail]);
            let valid = popped & !1;
            if valid == 0 {
                continue;
            }
            let vol = f32::from_bits(volume_bits.load(Ordering::Relaxed));
            if (vol - 1.0).abs() > 1e-4 {
                for s in &mut buf_f32[..valid] {
                    *s *= vol;
                }
            }
            if let Err(err) = driver.write_checked(&buf_f32[..valid]) {
                android_log(&format!("AAudio stream interrupted (err={}), auto-pausing and closing stream", err));
                driver.close();
                is_playing.store(false, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }).ok();
    AudioOutputStream::new(rate, handle.map(|h| Box::new(h) as Box<dyn std::any::Any>))
}
