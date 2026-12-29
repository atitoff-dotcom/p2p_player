use crate::storage::BookEntry;
use image::imageops::FilterType;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

const MAX_COVER_FILE_BYTES: u64 = 16 * 1024 * 1024;
const THUMB_MAX_DIM: u32 = 168;
const PLAYER_MAX_DIM: u32 = 512;
const MAX_CACHED_THUMBS: usize = 256;

/// Extracts embedded cover art bytes from an audio file (MP3 ID3v2 APIC, MP4/M4B covr, Ogg/Vorbis/FLAC).
fn extract_embedded_cover(audio_path: &Path) -> Option<Vec<u8>> {
    let file = fs::File::open(audio_path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = audio_path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;

    if let Some(meta_rev) = probed.metadata.get().and_then(|m| m.current().cloned()) {
        if let Some(vis) = meta_rev.visuals().first() {
            if !vis.data.is_empty() {
                return Some(vis.data.to_vec());
            }
        }
    }
    if let Some(meta_rev) = probed.format.metadata().current() {
        if let Some(vis) = meta_rev.visuals().first() {
            if !vis.data.is_empty() {
                return Some(vis.data.to_vec());
            }
        }
    }
    None
}

/// Loads raw cover image bytes from the book's folder cover file or embedded audio metadata.
pub fn extract_cover_bytes(book: &BookEntry) -> Option<Vec<u8>> {
    if let Some(ref cp) = book.cover_path {
        let p = Path::new(cp);
        if let Ok(meta) = fs::metadata(p) {
            if meta.is_file() && meta.len() > 0 && meta.len() <= MAX_COVER_FILE_BYTES {
                if let Ok(bytes) = fs::read(p) {
                    return Some(bytes);
                }
            }
        }
    }
    if let Some(first_track) = book.tracks.first() {
        let base = Path::new(&book.dir_path);
        let track_path = if base.is_file() {
            base.to_path_buf()
        } else {
            base.join(&first_track.file_name)
        };
        if track_path.is_file() {
            if let Some(bytes) = extract_embedded_cover(&track_path) {
                return Some(bytes);
            }
        }
    }
    None
}

/// Decodes image bytes into RGBA8 pixels, downscaling so neither dimension exceeds `max_dim`.
pub fn decode_cover_rgba(bytes: &[u8], max_dim: u32) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return None;
    }
    let resized = if w > max_dim || h > max_dim {
        img.resize(max_dim, max_dim, FilterType::Triangle)
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    let (rw, rh) = rgba.dimensions();
    Some((rw, rh, rgba.into_raw()))
}

pub fn load_slint_cover(book: &BookEntry, max_dim: u32) -> Option<Image> {
    let bytes = extract_cover_bytes(book)?;
    let (w, h, rgba) = decode_cover_rgba(&bytes, max_dim)?;
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
    Some(Image::from_rgba8(buf))
}

#[derive(Default)]
pub struct CoverCache {
    thumbs: HashMap<u64, Option<Image>>,
}

impl CoverCache {
    pub fn new() -> Self {
        Self {
            thumbs: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.thumbs.clear();
    }

    pub fn get_thumb(&mut self, book: &BookEntry) -> Option<Image> {
        if let Some(cached) = self.thumbs.get(&book.id) {
            return cached.clone();
        }
        if self.thumbs.len() >= MAX_CACHED_THUMBS {
            self.thumbs.clear();
        }
        let img = load_slint_cover(book, THUMB_MAX_DIM);
        self.thumbs.insert(book.id, img.clone());
        img
    }

    pub fn load_player_cover(&self, book: &BookEntry) -> Option<Image> {
        load_slint_cover(book, PLAYER_MAX_DIM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    #[test]
    fn test_decode_and_downscale_cover() {
        let mut src = RgbaImage::new(400, 200);
        for p in src.pixels_mut() {
            *p = Rgba([30, 120, 200, 255]);
        }
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(src)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();

        let (w, h, raw) = decode_cover_rgba(&png_bytes, 144).expect("decode failed");
        assert_eq!(w, 144);
        assert_eq!(h, 72);
        assert_eq!(raw.len(), (w * h * 4) as usize);
    }

    #[test]
    fn test_extract_cover_from_folder() {
        let tmp = std::env::temp_dir().join("ab_cover_test");
        let _ = fs::create_dir_all(&tmp);
        let cov_file = tmp.join("cover.png");

        let img = RgbaImage::from_pixel(32, 32, Rgba([255, 0, 0, 255]));
        img.save(&cov_file).unwrap();

        let book = BookEntry {
            id: 42,
            dir_path: tmp.to_string_lossy().into_owned(),
            title: "Test".into(),
            author: "Author".into(),
            narrator: String::new(),
            series: None,
            series_index: None,
            year: None,
            cover_path: Some(cov_file.to_string_lossy().into_owned()),
            tags: vec![],
            infohash: None,
            total_duration_ms: 1000,
            tracks: vec![],
            chapters: vec![],
        };

        let bytes = extract_cover_bytes(&book).expect("cover bytes missing");
        let (w, h, _) = decode_cover_rgba(&bytes, 144).expect("decode failed");
        assert_eq!((w, h), (32, 32));
        let _ = fs::remove_dir_all(&tmp);
    }
}
