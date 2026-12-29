use crate::loudnorm::SpeechLoudnorm;
use crate::timestretch::WsolaStretcher;
use opus_rs::OpusDecoder;
use ringbuf::{traits::*, HeapRb};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::units::{Time, TimeBase};
use symphonia::default::{get_codecs, get_probe};

use crate::storage::{book_rel_key, load_library_progress, now_unix_secs, save_library_progress, BookEntry, BookProgress, LibraryProgress};

#[cfg(target_os = "android")]
pub fn android_log(msg: &str) {
    use std::ffi::CString;
    extern "C" {
        fn __android_log_write(prio: i32, tag: *const std::os::raw::c_char, text: *const std::os::raw::c_char) -> i32;
    }
    if let (Ok(tag), Ok(text)) = (CString::new("AudioBookApp"), CString::new(msg)) {
        unsafe {
            __android_log_write(4, tag.as_ptr(), text.as_ptr());
        }
    }
}

#[cfg(not(target_os = "android"))]
pub fn android_log(msg: &str) {
    eprintln!("[AudioBookApp] {}", msg);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SleepTimerMode {
    Off = 0,
    Min15 = 1,
    Min30 = 2,
    Min45 = 3,
    EndOfChapter = 4,
}

impl SleepTimerMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Min15,
            2 => Self::Min30,
            3 => Self::Min45,
            4 => Self::EndOfChapter,
            _ => Self::Off,
        }
    }
}

pub enum AudioCmd {
    LoadBook { book: BookEntry, track_idx: usize, pos_ms: u64, auto_play: bool },
    SetLibraryDir(PathBuf),
    Play,
    Pause,
    TogglePlay,
    SeekMs(u64),
    SkipDeltaMs(i64),
    SetSpeed(f32),
    SetSleepTimer(u8),
    ResetSleepTimer,
}

pub struct PlayerSnapshot {
    pub book_id: u64,
    pub book_title: String,
    pub track_idx: usize,
    pub position_ms: u64,
    pub total_duration_ms: u64,
    pub is_playing: bool,
    pub speed: f32,
}

pub struct AudioEngine {
    tx: Sender<AudioCmd>,
    pub state: Arc<Mutex<PlayerSnapshot>>,
    pub is_playing: Arc<AtomicBool>,
    pub position_ms: Arc<AtomicU64>,
    pub sleep_mode: Arc<AtomicU8>,
    pub sleep_remaining_ms: Arc<AtomicU64>,
}

impl AudioEngine {
    pub fn new(books_dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        let is_playing = Arc::new(AtomicBool::new(false));
        let position_ms = Arc::new(AtomicU64::new(0));
        let sleep_mode = Arc::new(AtomicU8::new(0));
        let sleep_remaining_ms = Arc::new(AtomicU64::new(0));
        let state = Arc::new(Mutex::new(PlayerSnapshot {
            book_id: 0,
            book_title: "Выберите книгу".into(),
            track_idx: 0,
            position_ms: 0,
            total_duration_ms: 0,
            is_playing: false,
            speed: 1.0,
        }));
        crate::android_media::register_sender(tx.clone());
        let (st, pl, pos, sm, sr) = (
            state.clone(),
            is_playing.clone(),
            position_ms.clone(),
            sleep_mode.clone(),
            sleep_remaining_ms.clone(),
        );
        let _ = thread::Builder::new().name("audio-decoder".into()).spawn(move || {
            #[cfg(target_os = "android")]
            unsafe {
                extern "C" { fn setpriority(which: i32, who: u32, prio: i32) -> i32; }
                let _ = setpriority(0, 0, -8);
            }
            decoder_loop(rx, st, pl, pos, sm, sr, books_dir);
        });
        Self { tx, state, is_playing, position_ms, sleep_mode, sleep_remaining_ms }
    }

    pub fn send(&self, cmd: AudioCmd) {
        let _ = self.tx.send(cmd);
    }
}

pub enum AudioDecoder {
    Opus(OpusDecoder),
    Symphonia(Box<dyn Decoder>),
}

pub struct OpenTrack {
    pub reader: Box<dyn FormatReader>,
    pub decoder: AudioDecoder,
    pub track_id: u32,
    pub time_base: Option<TimeBase>,
    pub sample_rate: u32,
    pub channels: usize,
    pub sample_buf: Option<SampleBuffer<f32>>,
}

fn current_chapter_end_ms(book: &BookEntry, pos_ms: u64) -> u64 {
    if book.chapters.is_empty() {
        return book.total_duration_ms;
    }
    let idx = book.chapters.iter().rposition(|c| pos_ms >= c.start_ms).unwrap_or(0);
    book.chapters.get(idx + 1).map(|c| c.start_ms).unwrap_or(book.total_duration_ms)
}

fn decoder_loop(
    rx: Receiver<AudioCmd>,
    snapshot: Arc<Mutex<PlayerSnapshot>>,
    is_playing: Arc<AtomicBool>,
    pos_atomic: Arc<AtomicU64>,
    sleep_mode_atomic: Arc<AtomicU8>,
    sleep_rem_atomic: Arc<AtomicU64>,
    mut books_dir: PathBuf,
) {
    // Буфер на 10 секунд стерео-звука при 48 кГц (96 000 сэмплов/сек * 10 = 960 000 сэмплов)
    let rb = HeapRb::<f32>::new(960_000);
    let (mut prod, cons) = rb.split();
    let clear_rb = Arc::new(AtomicBool::new(false));
    let volume_bits = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    let output_stream = crate::drivers::start_default_output(cons, is_playing.clone(), clear_rb.clone(), volume_bits.clone());
    let dev_rate = output_stream.sample_rate;
    let _stream = output_stream;
    let mut cur_book: Option<BookEntry> = None;
    let mut track_idx: usize = 0;
    let mut open_track: Option<OpenTrack> = None;
    let mut track_offset_ms: u64 = 0;
    let mut current_pos_ms: u64 = 0;
    let mut speed: f32 = 1.0;
    let mut pcm_buf = vec![0.0f32; 5760 * 2];
    let mut last_save = Instant::now();
    let mut loudnorm = SpeechLoudnorm::new(true);
    let mut wsola = WsolaStretcher::new(dev_rate);
    let mut progress_cache: LibraryProgress = load_library_progress(&books_dir);
    let mut sleep_mode = SleepTimerMode::Off;
    let mut sleep_rem_ms: u64 = 0;
    let mut last_sleep_tick = Instant::now();
    let mut draining_eof = false;

    let handle_cmd = |cmd: AudioCmd,
                      cur_book: &mut Option<BookEntry>,
                      track_idx: &mut usize,
                      track_offset_ms: &mut u64,
                      current_pos_ms: &mut u64,
                      open_track: &mut Option<OpenTrack>,
                      speed: &mut f32,
                      loudnorm: &mut SpeechLoudnorm,
                      wsola: &mut WsolaStretcher,
                      books_dir: &mut PathBuf,
                      progress_cache: &mut LibraryProgress,
                      last_save: &mut Instant,
                      sleep_mode: &mut SleepTimerMode,
                      sleep_rem_ms: &mut u64,
                      last_sleep_tick: &mut Instant,
                      occupied_samples: usize| {
        let mut reported = audible_pos_ms(*current_pos_ms, occupied_samples, dev_rate, *speed);
        match cmd {
            AudioCmd::SetLibraryDir(new_dir) => {
                is_playing.store(false, Ordering::SeqCst);
                clear_rb.store(true, Ordering::SeqCst);
                wsola.reset();
                *cur_book = None;
                *open_track = None;
                *track_idx = 0;
                *track_offset_ms = 0;
                *current_pos_ms = 0;
                reported = 0;
                pos_atomic.store(0, Ordering::SeqCst);
                *books_dir = new_dir;
                *progress_cache = load_library_progress(books_dir);
            }
            AudioCmd::LoadBook { book, track_idx: idx, pos_ms, auto_play } => {
                is_playing.store(false, Ordering::SeqCst);
                clear_rb.store(true, Ordering::SeqCst);
                loudnorm.reset();
                wsola.reset();
                *open_track = None;
                *track_idx = idx.min(book.tracks.len().saturating_sub(1));
                *track_offset_ms = book.tracks.iter().take(*track_idx).map(|t| t.duration_ms).sum();
                let cover = crate::opus_meta::extract_book_cover_bytes(&book);
                crate::android_media::sync_metadata(&book, cover.as_deref());
                *cur_book = Some(book);
                *current_pos_ms = pos_ms;
                reported = pos_ms;
                pos_atomic.store(reported, Ordering::SeqCst);
                seek_in_book(open_track, cur_book, track_idx, track_offset_ms, pos_ms);
                clear_rb.store(true, Ordering::SeqCst);
                is_playing.store(auto_play, Ordering::SeqCst);
                if auto_play {
                    persist_state(books_dir, progress_cache, cur_book, *track_idx, reported, *speed, false);
                    *last_save = Instant::now();
                }
            }
            AudioCmd::Play => is_playing.store(true, Ordering::SeqCst),
            AudioCmd::Pause => {
                is_playing.store(false, Ordering::SeqCst);
                pos_atomic.store(reported, Ordering::SeqCst);
                persist_state(books_dir, progress_cache, cur_book, *track_idx, reported, *speed, false);
                *last_save = Instant::now();
            }
            AudioCmd::TogglePlay => {
                let next = !is_playing.load(Ordering::SeqCst);
                is_playing.store(next, Ordering::SeqCst);
                if !next {
                    pos_atomic.store(reported, Ordering::SeqCst);
                    persist_state(books_dir, progress_cache, cur_book, *track_idx, reported, *speed, false);
                    *last_save = Instant::now();
                }
            }
            AudioCmd::SeekMs(target_ms) => {
                loudnorm.reset();
                wsola.reset();
                clear_rb.store(true, Ordering::SeqCst);
                seek_in_book(open_track, cur_book, track_idx, track_offset_ms, target_ms);
                *current_pos_ms = target_ms;
                reported = target_ms;
                pos_atomic.store(reported, Ordering::SeqCst);
                persist_state(books_dir, progress_cache, cur_book, *track_idx, reported, *speed, false);
                *last_save = Instant::now();
            }
            AudioCmd::SkipDeltaMs(delta) => {
                loudnorm.reset();
                wsola.reset();
                let max_ms = cur_book.as_ref().map(|b| b.total_duration_ms).unwrap_or(0);
                let base_ms = pos_atomic.load(Ordering::Relaxed);
                let target = (base_ms as i64 + delta).clamp(0, max_ms as i64) as u64;
                clear_rb.store(true, Ordering::SeqCst);
                seek_in_book(open_track, cur_book, track_idx, track_offset_ms, target);
                *current_pos_ms = target;
                reported = target;
                pos_atomic.store(reported, Ordering::SeqCst);
                persist_state(books_dir, progress_cache, cur_book, *track_idx, reported, *speed, false);
                *last_save = Instant::now();
            }
            AudioCmd::SetSpeed(s) => {
                let clamped = s.clamp(0.75, 2.5);
                if (*speed - clamped).abs() >= 0.005 {
                    *speed = clamped;
                    wsola.reset();
                    if cur_book.is_some() {
                        clear_rb.store(true, Ordering::SeqCst);
                        seek_in_book(open_track, cur_book, track_idx, track_offset_ms, reported);
                        *current_pos_ms = reported;
                        pos_atomic.store(reported, Ordering::SeqCst);
                    }
                }
                persist_state(books_dir, progress_cache, cur_book, *track_idx, reported, *speed, false);
                *last_save = Instant::now();
            }
            AudioCmd::SetSleepTimer(mode_u8) => {
                let next_mode = SleepTimerMode::from_u8(mode_u8);
                *sleep_mode = next_mode;
                *last_sleep_tick = Instant::now();
                volume_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
                *sleep_rem_ms = match next_mode {
                    SleepTimerMode::Off => 0,
                    SleepTimerMode::Min15 => 15 * 60 * 1000,
                    SleepTimerMode::Min30 => 30 * 60 * 1000,
                    SleepTimerMode::Min45 => 45 * 60 * 1000,
                    SleepTimerMode::EndOfChapter => {
                        if let Some(b) = cur_book.as_ref() {
                            let ch_end = current_chapter_end_ms(b, reported);
                            (((ch_end.saturating_sub(reported)) as f64) / (*speed as f64).max(0.5)) as u64
                        } else {
                            0
                        }
                    }
                };
                sleep_mode_atomic.store(next_mode as u8, Ordering::Relaxed);
                sleep_rem_atomic.store(*sleep_rem_ms, Ordering::Relaxed);
                crate::android_media::set_sleep_timer_active(matches!(
                    next_mode,
                    SleepTimerMode::Min15 | SleepTimerMode::Min30 | SleepTimerMode::Min45
                ));
            }
            AudioCmd::ResetSleepTimer => {
                let reset_ms = match *sleep_mode {
                    SleepTimerMode::Min15 => Some(15 * 60 * 1000),
                    SleepTimerMode::Min30 => Some(30 * 60 * 1000),
                    SleepTimerMode::Min45 => Some(45 * 60 * 1000),
                    SleepTimerMode::Off | SleepTimerMode::EndOfChapter => None,
                };
                if let Some(ms) = reset_ms {
                    *sleep_rem_ms = ms;
                    *last_sleep_tick = Instant::now();
                    volume_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
                    sleep_rem_atomic.store(ms, Ordering::Relaxed);
                }
            }
        }
        let playing_now = is_playing.load(Ordering::SeqCst);
        update_snapshot(&snapshot, cur_book, *track_idx, reported, playing_now, *speed);
        if cur_book.is_some() {
            crate::android_media::sync_playback_state(playing_now, reported, *speed);
        }
    };

    loop {
        while let Ok(cmd) = rx.try_recv() {
            handle_cmd(cmd, &mut cur_book, &mut track_idx, &mut track_offset_ms, &mut current_pos_ms, &mut open_track, &mut speed, &mut loudnorm, &mut wsola, &mut books_dir, &mut progress_cache, &mut last_save, &mut sleep_mode, &mut sleep_rem_ms, &mut last_sleep_tick, prod.occupied_len());
        }

        let audible_now = audible_pos_ms(current_pos_ms, prod.occupied_len(), dev_rate, speed);
        let playing_flag = is_playing.load(Ordering::Relaxed);
        let dt_sleep = last_sleep_tick.elapsed().as_millis() as u64;
        last_sleep_tick = Instant::now();

        if cur_book.is_some() {
            pos_atomic.store(audible_now, Ordering::Relaxed);
            if playing_flag && last_save.elapsed() >= Duration::from_secs(5) {
                persist_state(&books_dir, &mut progress_cache, &cur_book, track_idx, audible_now, speed, false);
                last_save = Instant::now();
            }
        }

        if sleep_mode != SleepTimerMode::Off {
            let rem_now = match sleep_mode {
                SleepTimerMode::EndOfChapter => {
                    if let Some(b) = cur_book.as_ref() {
                        let ch_end = current_chapter_end_ms(b, audible_now);
                        (((ch_end.saturating_sub(audible_now)) as f64) / (speed as f64).max(0.5)) as u64
                    } else {
                        0
                    }
                }
                _ => {
                    if playing_flag {
                        sleep_rem_ms = sleep_rem_ms.saturating_sub(dt_sleep);
                    }
                    sleep_rem_ms
                }
            };
            sleep_rem_atomic.store(rem_now, Ordering::Relaxed);

            if playing_flag && rem_now == 0 {
                is_playing.store(false, Ordering::SeqCst);
                sleep_mode = SleepTimerMode::Off;
                sleep_rem_ms = 0;
                sleep_mode_atomic.store(0, Ordering::Relaxed);
                sleep_rem_atomic.store(0, Ordering::Relaxed);
                volume_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
                pos_atomic.store(audible_now, Ordering::SeqCst);
                persist_state(&books_dir, &mut progress_cache, &cur_book, track_idx, audible_now, speed, false);
                last_save = Instant::now();
                update_snapshot(&snapshot, &cur_book, track_idx, audible_now, false, speed);
                crate::android_media::set_sleep_timer_active(false);
                crate::android_media::sync_playback_state(false, audible_now, speed);
            } else if playing_flag && rem_now <= 5000 {
                let ratio = (rem_now as f32 / 5000.0).clamp(0.0, 1.0);
                volume_bits.store((ratio * ratio).to_bits(), Ordering::Relaxed);
            } else {
                volume_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
            }
        }

        if draining_eof {
            if cur_book.is_none() || open_track.is_some() {
                draining_eof = false;
            } else if prod.occupied_len() == 0 {
                draining_eof = false;
                is_playing.store(false, Ordering::SeqCst);
                track_idx = 0;
                track_offset_ms = 0;
                current_pos_ms = 0;
                pos_atomic.store(0, Ordering::SeqCst);
                persist_state(&books_dir, &mut progress_cache, &cur_book, 0, 0, speed, true);
                last_save = Instant::now();
                update_snapshot(&snapshot, &cur_book, 0, 0, false, speed);
                crate::android_media::sync_playback_state(false, 0, speed);
                continue;
            } else {
                if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(50)) {
                    handle_cmd(cmd, &mut cur_book, &mut track_idx, &mut track_offset_ms, &mut current_pos_ms, &mut open_track, &mut speed, &mut loudnorm, &mut wsola, &mut books_dir, &mut progress_cache, &mut last_save, &mut sleep_mode, &mut sleep_rem_ms, &mut last_sleep_tick, prod.occupied_len());
                }
                continue;
            }
        }

        if prod.occupied_len() >= 880_000 {
            let wait_ms = if sleep_mode != SleepTimerMode::Off && sleep_rem_atomic.load(Ordering::Relaxed) <= 6000 { 50 } else { 500 };
            if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(wait_ms)) {
                handle_cmd(cmd, &mut cur_book, &mut track_idx, &mut track_offset_ms, &mut current_pos_ms, &mut open_track, &mut speed, &mut loudnorm, &mut wsola, &mut books_dir, &mut progress_cache, &mut last_save, &mut sleep_mode, &mut sleep_rem_ms, &mut last_sleep_tick, prod.occupied_len());
            }
            continue;
        }

        if !is_playing.load(Ordering::SeqCst) || open_track.is_none() {
            if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(500)) {
                handle_cmd(cmd, &mut cur_book, &mut track_idx, &mut track_offset_ms, &mut current_pos_ms, &mut open_track, &mut speed, &mut loudnorm, &mut wsola, &mut books_dir, &mut progress_cache, &mut last_save, &mut sleep_mode, &mut sleep_rem_ms, &mut last_sleep_tick, prod.occupied_len());
            }
            continue;
        }

        // Пачечное декодирование порции до 30 пакетов за раз
        for _ in 0..30 {
            if prod.occupied_len() >= 880_000 {
                break;
            }

            let pkt_res = {
                let Some(tr) = open_track.as_mut() else { break };
                tr.reader.next_packet()
            };

            let pkt = match pkt_res {
                Ok(p) => p,
                Err(e) => {
                    let is_eof = matches!(&e, symphonia::core::errors::Error::IoError(ioe) if ioe.kind() == std::io::ErrorKind::UnexpectedEof);
                    if is_eof {
                        if let Some(book) = &cur_book {
                            if track_idx + 1 < book.tracks.len() {
                                track_offset_ms += book.tracks[track_idx].duration_ms;
                                track_idx += 1;
                                if let Some(next_tr) = open_track_at(book, track_idx, 0) {
                                    open_track = Some(next_tr);
                                    continue;
                                }
                                android_log(&format!("decoder_loop: failed to open next track {}", track_idx));
                                is_playing.store(false, Ordering::SeqCst);
                                let pos_now = audible_pos_ms(current_pos_ms, prod.occupied_len(), dev_rate, speed);
                                persist_state(&books_dir, &mut progress_cache, &cur_book, track_idx, pos_now, speed, false);
                                last_save = Instant::now();
                                update_snapshot(&snapshot, &cur_book, track_idx, pos_now, false, speed);
                                crate::android_media::sync_playback_state(false, pos_now, speed);
                                open_track = None;
                                break;
                            }
                        }
                        open_track = None;
                        draining_eof = true;
                        break;
                    } else {
                        android_log(&format!("decoder_loop: read error: {}", e));
                        is_playing.store(false, Ordering::SeqCst);
                        let pos_now = audible_pos_ms(current_pos_ms, prod.occupied_len(), dev_rate, speed);
                        persist_state(&books_dir, &mut progress_cache, &cur_book, track_idx, pos_now, speed, false);
                        last_save = Instant::now();
                        update_snapshot(&snapshot, &cur_book, track_idx, pos_now, false, speed);
                        crate::android_media::sync_playback_state(false, pos_now, speed);
                        open_track = None;
                        break;
                    }
                }
            };

            let Some(tr) = open_track.as_mut() else { break };
            if pkt.track_id() != tr.track_id {
                continue;
            }

            match &mut tr.decoder {
                AudioDecoder::Opus(dec) => {
                    if pkt.data.starts_with(b"OpusHead") || pkt.data.starts_with(b"OpusTags") {
                        continue;
                    }
                    if let Ok(decoded_samples) = dec.decode(&pkt.data, 5760, &mut pcm_buf) {
                        let ch = tr.channels;
                        loudnorm.process_48k(&mut pcm_buf, decoded_samples, ch);
                        let pkt_ms = (pkt.ts * 1000) / 48_000;
                        current_pos_ms = track_offset_ms + pkt_ms;

                        let use_wsola = (speed - 1.0).abs() >= 0.01;
                        if dev_rate == 48000 {
                            if !use_wsola {
                                for i in 0..decoded_samples {
                                    let l = pcm_buf[i * ch];
                                    let r = if ch > 1 { pcm_buf[i * ch + 1] } else { l };
                                    if prod.vacant_len() >= 2 { let _ = prod.push_slice(&[l, r]); }
                                }
                            } else {
                                for i in 0..decoded_samples {
                                    let l = pcm_buf[i * ch];
                                    let r = if ch > 1 { pcm_buf[i * ch + 1] } else { l };
                                    wsola.push_stereo_frame(l, r);
                                }
                                for pair in wsola.process(speed).chunks_exact(2) {
                                    if prod.vacant_len() >= 2 { let _ = prod.push_slice(pair); }
                                }
                            }
                        } else {
                            let out_len = ((decoded_samples as u64 * dev_rate as u64) / 48000) as usize;
                            let step = 48000.0f64 / (dev_rate as f64);
                            let last = decoded_samples.saturating_sub(1);
                            for j in 0..out_len {
                                let pos = (j as f64) * step;
                                let idx0 = (pos as usize).min(last);
                                let idx1 = (idx0 + 1).min(last);
                                let frac = (pos - idx0 as f64) as f32;
                                let l0 = pcm_buf[idx0 * ch];
                                let l1 = pcm_buf[idx1 * ch];
                                let l = l0 + (l1 - l0) * frac;
                                let r = if ch > 1 {
                                    let r0 = pcm_buf[idx0 * ch + 1];
                                    let r1 = pcm_buf[idx1 * ch + 1];
                                    r0 + (r1 - r0) * frac
                                } else {
                                    l
                                };
                                if !use_wsola {
                                    if prod.vacant_len() >= 2 { let _ = prod.push_slice(&[l, r]); }
                                } else {
                                    wsola.push_stereo_frame(l, r);
                                }
                            }
                            if use_wsola {
                                for pair in wsola.process(speed).chunks_exact(2) {
                                    if prod.vacant_len() >= 2 { let _ = prod.push_slice(pair); }
                                }
                            }
                        }
                    }
                }
                AudioDecoder::Symphonia(dec) => {
                    match dec.decode(&pkt) {
                        Ok(audio_buf_ref) => {
                            let spec = *audio_buf_ref.spec();
                            let dur = audio_buf_ref.capacity();
                            let sbuf = tr.sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(dur as u64, spec));
                            if sbuf.capacity() < dur {
                                *sbuf = SampleBuffer::<f32>::new(dur as u64, spec);
                            }
                            sbuf.copy_interleaved_ref(audio_buf_ref);
                            let samples = sbuf.samples();
                            let ch = spec.channels.count().max(1);
                            let num_frames = samples.len() / ch;
                            if num_frames > 0 {
                                if pcm_buf.len() < samples.len() {
                                    pcm_buf.resize(samples.len(), 0.0);
                                }
                                pcm_buf[..samples.len()].copy_from_slice(samples);
                                loudnorm.process_with_rate(&mut pcm_buf[..samples.len()], num_frames, ch, tr.sample_rate);

                                let pkt_ms = if let Some(tb) = tr.time_base {
                                    let time = tb.calc_time(pkt.ts);
                                    (time.seconds * 1000) + (time.frac * 1000.0) as u64
                                } else if tr.sample_rate > 0 {
                                    (pkt.ts * 1000) / tr.sample_rate as u64
                                } else {
                                    0
                                };
                                if pkt_ms > 0 {
                                    current_pos_ms = track_offset_ms + pkt_ms;
                                } else {
                                    current_pos_ms += (num_frames as u64 * 1000) / tr.sample_rate.max(1) as u64;
                                }
        
                                let in_rate = tr.sample_rate;
                                let use_wsola = (speed - 1.0).abs() >= 0.01;
                                if dev_rate == in_rate {
                                    if !use_wsola {
                                        for i in 0..num_frames {
                                            let l = pcm_buf[i * ch];
                                            let r = if ch > 1 { pcm_buf[i * ch + 1] } else { l };
                                            if prod.vacant_len() >= 2 { let _ = prod.push_slice(&[l, r]); }
                                        }
                                    } else {
                                        for i in 0..num_frames {
                                            let l = pcm_buf[i * ch];
                                            let r = if ch > 1 { pcm_buf[i * ch + 1] } else { l };
                                            wsola.push_stereo_frame(l, r);
                                        }
                                        for pair in wsola.process(speed).chunks_exact(2) {
                                            if prod.vacant_len() >= 2 { let _ = prod.push_slice(pair); }
                                        }
                                    }
                                } else {
                                    let out_len = ((num_frames as u64 * dev_rate as u64) / in_rate as u64) as usize;
                                    let step = (in_rate as f64) / (dev_rate as f64);
                                    let last = num_frames.saturating_sub(1);
                                    for j in 0..out_len {
                                        let pos = (j as f64) * step;
                                        let idx0 = (pos as usize).min(last);
                                        let idx1 = (idx0 + 1).min(last);
                                        let frac = (pos - idx0 as f64) as f32;
                                        let l0 = pcm_buf[idx0 * ch];
                                        let l1 = pcm_buf[idx1 * ch];
                                        let l = l0 + (l1 - l0) * frac;
                                        let r = if ch > 1 {
                                            let r0 = pcm_buf[idx0 * ch + 1];
                                            let r1 = pcm_buf[idx1 * ch + 1];
                                            r0 + (r1 - r0) * frac
                                        } else {
                                            l
                                        };
                                        if !use_wsola {
                                            if prod.vacant_len() >= 2 { let _ = prod.push_slice(&[l, r]); }
                                        } else {
                                            wsola.push_stereo_frame(l, r);
                                        }
                                    }
                                    if use_wsola {
                                        for pair in wsola.process(speed).chunks_exact(2) {
                                            if prod.vacant_len() >= 2 { let _ = prod.push_slice(pair); }
                                        }
                                    }
                                }
                            }
                        }
                        Err(symphonia::core::errors::Error::DecodeError(err)) => {
                            android_log(&format!("decoder_loop: decode error: {}", err));
                        }
                        Err(e) => {
                            android_log(&format!("decoder_loop: packet error: {}", e));
                        }
                    }
                }
            }
        }

        let audible_after = audible_pos_ms(current_pos_ms, prod.occupied_len(), dev_rate, speed);
        if cur_book.is_some() {
            pos_atomic.store(audible_after, Ordering::Relaxed);
        }
    }
}

fn audible_pos_ms(decoded_pos_ms: u64, occupied_stereo_samples: usize, sample_rate: u32, speed: f32) -> u64 {
    if sample_rate == 0 {
        return decoded_pos_ms;
    }
    let spd = (speed as f64).clamp(0.75, 2.5);
    let buffered_ms = (((occupied_stereo_samples / 2) as f64 * 1000.0 * spd) / sample_rate as f64) as u64;
    decoded_pos_ms.saturating_sub(buffered_ms)
}

fn find_ogg_page_offset(file: &mut File, target_granule: u64) -> u64 {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(meta) = file.metadata() else { return 0 };
    let file_len = meta.len();
    if file_len < 65536 || target_granule == 0 {
        return 0;
    }

    let mut low: u64 = 0;
    let mut high: u64 = file_len;
    let mut best_offset: u64 = 0;
    let mut buf = vec![0u8; 65536];

    for _ in 0..22 {
        if high.saturating_sub(low) < 4096 {
            break;
        }
        let mid = low + (high - low) / 2;
        if file.seek(SeekFrom::Start(mid)).is_err() {
            break;
        }
        let Ok(n) = file.read(&mut buf) else { break };
        if n < 28 {
            break;
        }

        let mut first_page: Option<(u64, u64)> = None;
        let mut last_le_page: Option<(u64, u64)> = None;
        let mut i = 0;
        while i + 27 <= n {
            if &buf[i..i + 4] == b"OggS" && buf[i + 4] == 0 {
                let header_type = buf[i + 5];
                if (header_type & 0x02) == 0 {
                    let g = u64::from_le_bytes(buf[i + 6..i + 14].try_into().unwrap_or([0; 8]));
                    if g != u64::MAX && g > 0 {
                        let off = mid + i as u64;
                        if first_page.is_none() {
                            first_page = Some((off, g));
                        }
                        if g <= target_granule {
                            last_le_page = Some((off, g));
                        }
                    }
                }
                let segs = buf[i + 26] as usize;
                if i + 27 + segs <= n {
                    let body: usize = buf[i + 27..i + 27 + segs].iter().map(|&b| b as usize).sum();
                    i += 27 + segs + body;
                    continue;
                }
            }
            i += 1;
        }

        if let Some((off, _)) = last_le_page {
            best_offset = off;
            low = off + 27;
        } else if let Some((off, _)) = first_page {
            high = off;
        } else {
            high = mid;
        }
    }
    best_offset
}

fn read_ogg_header_pages(file: &mut File) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let _ = file.seek(SeekFrom::Start(0));
    let mut hdr = Vec::with_capacity(262144);
    let mut chunk = vec![0u8; 65536];
    let mut pos = 0usize;

    // Читаем все страницы заголовка (OpusHead + многостраничный OpusTags с обложкой)
    // вплоть до первой аудио-страницы (у которой granule_pos > 0 и != u64::MAX)
    while hdr.len() < 8 * 1024 * 1024 {
        if pos + 27 > hdr.len() {
            let Ok(n) = file.read(&mut chunk) else { break };
            if n == 0 {
                break;
            }
            hdr.extend_from_slice(&chunk[..n]);
        }
        if pos + 27 > hdr.len() {
            break;
        }
        if &hdr[pos..pos + 4] == b"OggS" && hdr[pos + 4] == 0 {
            let header_type = hdr[pos + 5];
            let g = u64::from_le_bytes(hdr[pos + 6..pos + 14].try_into().unwrap_or([0; 8]));
            if (header_type & 0x02) == 0 && g != u64::MAX && g > 0 {
                hdr.truncate(pos);
                return hdr;
            }
            let segs = hdr[pos + 26] as usize;
            while pos + 27 + segs > hdr.len() {
                let Ok(n) = file.read(&mut chunk) else { break };
                if n == 0 { break; }
                hdr.extend_from_slice(&chunk[..n]);
            }
            if pos + 27 + segs > hdr.len() {
                break;
            }
            let body_len: usize = hdr[pos + 27..pos + 27 + segs].iter().map(|&b| b as usize).sum();
            while pos + 27 + segs + body_len > hdr.len() {
                let Ok(n) = file.read(&mut chunk) else { break };
                if n == 0 { break; }
                hdr.extend_from_slice(&chunk[..n]);
            }
            pos += 27 + segs + body_len;
        } else {
            pos += 1;
        }
    }
    Vec::new()
}

fn open_track_at(book: &BookEntry, idx: usize, target_ms: u64) -> Option<OpenTrack> {
    use std::io::{Cursor, Read, Seek, SeekFrom};
    let track = book.tracks.get(idx)?;
    let base = Path::new(&book.dir_path);
    let path = if base.is_file() {
        base.to_path_buf()
    } else {
        base.join(&track.file_name)
    };
    android_log(&format!("open_track_at: idx={}, path={}, target_ms={}", idx, path.display(), target_ms));
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            android_log(&format!("open_track_at: File::open failed: {}", e));
            return None;
        }
    };

    let is_ogg_opus = path.extension()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("opus") || s.eq_ignore_ascii_case("ogg"))
        .unwrap_or(false);

    let target_granule = (target_ms * 48_000) / 1000;

    let mss = if is_ogg_opus {
        let hdr = if target_granule > 0 {
            read_ogg_header_pages(&mut file)
        } else {
            Vec::new()
        };
        let byte_offset = if target_granule > 0 && !hdr.is_empty() {
            find_ogg_page_offset(&mut file, target_granule).max(hdr.len() as u64)
        } else {
            0
        };

        if byte_offset > 0 {
            if file.seek(SeekFrom::Start(byte_offset)).is_err() {
                android_log("open_track_at: seek to byte_offset failed");
                return None;
            }
            let chained = Cursor::new(hdr).chain(file);
            MediaSourceStream::new(Box::new(symphonia::core::io::ReadOnlySource::new(chained)), Default::default())
        } else {
            let _ = file.seek(SeekFrom::Start(0));
            MediaSourceStream::new(Box::new(file), Default::default())
        }
    } else {
        let _ = file.seek(SeekFrom::Start(0));
        MediaSourceStream::new(Box::new(file), Default::default())
    };

    let mut hint = symphonia::core::probe::Hint::new();
    hint.with_extension("ogg");
    hint.with_extension("opus");
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let mut probed = match get_probe().format(&hint, mss, &FormatOptions::default(), &Default::default()) {
        Ok(p) => p,
        Err(e) => {
            android_log(&format!("open_track_at: probe failed: {}", e));
            return None;
        }
    };

    let selected_track = match probed.format.default_track().or_else(|| probed.format.tracks().first()) {
        Some(t) => t.clone(),
        None => {
            android_log("open_track_at: no audio tracks found");
            return None;
        }
    };

    let track_id = selected_track.id;
    let time_base = selected_track.codec_params.time_base;
    let sample_rate = selected_track.codec_params.sample_rate.unwrap_or(48000);
    let channels = selected_track.codec_params.channels.map(|c| c.count()).unwrap_or(2);

    let decoder = if is_ogg_opus || selected_track.codec_params.codec == symphonia::core::codecs::CODEC_TYPE_OPUS {
        match OpusDecoder::new(48000, 2) {
            Ok(d) => AudioDecoder::Opus(d),
            Err(e) => {
                android_log(&format!("open_track_at: OpusDecoder::new failed: {}", e));
                return None;
            }
        }
    } else {
        match get_codecs().make(&selected_track.codec_params, &DecoderOptions::default()) {
            Ok(d) => AudioDecoder::Symphonia(d),
            Err(e) => {
                android_log(&format!("open_track_at: get_codecs().make failed: {}", e));
                return None;
            }
        }
    };

    if !is_ogg_opus && target_ms > 0 {
        let seek_time = Time::from((target_ms as f64) / 1000.0);
        if probed.format.seek(SeekMode::Accurate, SeekTo::Time { time: seek_time, track_id: Some(track_id) }).is_err() {
            let _ = probed.format.seek(SeekMode::Coarse, SeekTo::Time { time: seek_time, track_id: Some(track_id) });
        }
    }

    android_log(&format!("open_track_at: opened track_id={}, sample_rate={}, channels={}", track_id, sample_rate, channels));

    Some(OpenTrack {
        reader: probed.format,
        decoder,
        track_id,
        time_base,
        sample_rate,
        channels: if is_ogg_opus { 2 } else { channels },
        sample_buf: None,
    })
}

fn seek_in_book(
    open_track: &mut Option<OpenTrack>,
    book_opt: &Option<BookEntry>,
    track_idx: &mut usize,
    track_offset_ms: &mut u64,
    target_ms: u64,
) {
    let Some(book) = book_opt else { return };
    let mut acc = 0u64;
    let mut target_track = 0usize;
    for (i, t) in book.tracks.iter().enumerate() {
        if target_ms < acc + t.duration_ms || i + 1 == book.tracks.len() {
            target_track = i;
            break;
        }
        acc += t.duration_ms;
    }

    let local_ms = target_ms.saturating_sub(acc);

    if let Some(new_tr) = open_track_at(book, target_track, local_ms) {
        *open_track = Some(new_tr);
        *track_idx = target_track;
        *track_offset_ms = acc;
    }
}

fn update_snapshot(snap: &Arc<Mutex<PlayerSnapshot>>, book: &Option<BookEntry>, idx: usize, pos: u64, playing: bool, speed: f32) {
    if let Ok(mut s) = snap.lock() {
        if let Some(b) = book {
            s.book_id = b.id;
            s.book_title = b.title.clone();
            s.total_duration_ms = b.total_duration_ms;
        }
        s.track_idx = idx;
        s.position_ms = pos;
        s.is_playing = playing;
        s.speed = speed;
    }
}

fn persist_state(
    books_dir: &Path,
    progress: &mut LibraryProgress,
    book: &Option<BookEntry>,
    idx: usize,
    pos: u64,
    speed: f32,
    finished: bool,
) {
    if let Some(b) = book {
        let key = book_rel_key(books_dir, b);
        let track_file = if finished {
            b.tracks.first().map(|t| t.file_name.clone()).unwrap_or_default()
        } else {
            b.tracks.get(idx).map(|t| t.file_name.clone()).unwrap_or_default()
        };
        progress.last_book = Some(key.clone());
        progress.books.insert(key, BookProgress {
            track_index: if finished { 0 } else { idx },
            track_file,
            position_ms: if finished { 0 } else { pos },
            speed,
            finished,
            updated_at: now_unix_secs(),
        });
        let _ = save_library_progress(books_dir, progress);
    }
}

// Платформенные аудиодрайверы вынесены в модуль crate::drivers.
