use rkyv::{Archive, Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

#[derive(Archive, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct ChapterEntry {
    pub title: String,
    pub start_ms: u64,
    pub file_index: u32,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct SeekPoint {
    pub granule_pos: u64,
    pub byte_offset: u64,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct AudioTrack {
    pub file_name: String,
    pub size_bytes: u64,
    pub mtime_secs: u64,
    pub duration_ms: u64,
    pub format: String,
    pub pre_skip: u16,
    pub seek_index: Vec<SeekPoint>,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct BookEntry {
    pub id: u64,
    pub dir_path: String,
    pub title: String,
    pub author: String,
    pub narrator: String,
    pub series: Option<String>,
    pub series_index: Option<String>,
    pub year: Option<String>,
    pub cover_path: Option<String>,
    pub tags: Vec<String>,
    pub infohash: Option<[u8; 20]>,
    pub total_duration_ms: u64,
    pub tracks: Vec<AudioTrack>,
    pub chapters: Vec<ChapterEntry>,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct CachedChapter {
    pub title: String,
    pub start_ms: u64,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct CachedFileMeta {
    pub path: String,
    pub size_bytes: u64,
    pub mtime_secs: u64,
    pub duration_ms: u64,
    pub fmt: String,
    pub title: Option<String>,
    pub album: Option<String>,
    pub artist: Option<String>,
    pub narrator: Option<String>,
    pub series: Option<String>,
    pub genre: Option<String>,
    pub year: Option<String>,
    pub track_num: Option<u32>,
    pub disc_num: Option<u32>,
    pub chapters: Vec<CachedChapter>,
    pub pre_skip: u16,
    pub seek_index: Vec<SeekPoint>,
}

#[derive(Archive, Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct LibraryCache {
    pub version: u32,
    pub books: Vec<BookEntry>,
    pub files: Vec<CachedFileMeta>,
}

#[derive(Archive, Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct PlaybackState {
    pub book_id: u64,
    pub track_index: u32,
    pub position_ms: u64,
    pub speed: f32,
}

#[derive(Archive, Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
#[rkyv(compare(PartialEq), derive(Debug))]
pub struct AppConfig {
    pub books_dir: String,
    pub hand_chosen: bool,
    pub left_handed: bool,
}

const MAGIC_LIB: &[u8; 4] = b"ABLB";
const MAGIC_POS: &[u8; 4] = b"ABPS";
const MAGIC_CFG: &[u8; 4] = b"ABCF";

pub fn save_binary<T>(path: &Path, magic: &[u8; 4], data: &T) -> std::io::Result<()>
where
    T: for<'a> Serialize<rkyv::api::high::HighSerializer<rkyv::util::AlignedVec, rkyv::ser::allocator::ArenaHandle<'a>, rkyv::rancor::Error>>,
{
    let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(data)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&bytes);
    let crc = hasher.finalize();

    let tmp_path = path.with_extension("tmp");
    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(magic)?;
        file.write_all(&crc.to_le_bytes())?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

pub fn load_library(path: &Path) -> Option<LibraryCache> {
    load_binary(path, MAGIC_LIB)
}

pub fn save_library(path: &Path, cache: &LibraryCache) -> std::io::Result<()> {
    save_binary(path, MAGIC_LIB, cache)
}

pub fn load_playback_state(path: &Path) -> Option<PlaybackState> {
    load_binary(path, MAGIC_POS)
}

pub fn save_playback_state(path: &Path, state: &PlaybackState) -> std::io::Result<()> {
    save_binary(path, MAGIC_POS, state)
}

pub fn load_config(path: &Path) -> Option<AppConfig> {
    load_binary(path, MAGIC_CFG)
}

pub fn save_config(path: &Path, cfg: &AppConfig) -> std::io::Result<()> {
    save_binary(path, MAGIC_CFG, cfg)
}

fn load_binary<T>(path: &Path, expected_magic: &[u8; 4]) -> Option<T>
where
    T: Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    if buf.len() < 8 || &buf[0..4] != expected_magic {
        return None;
    }
    let expected_crc = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    let payload = &buf[8..];

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(payload);
    if hasher.finalize() != expected_crc {
        return None;
    }

    let mut aligned = rkyv::util::AlignedVec::<16>::new();
    aligned.extend_from_slice(payload);
    rkyv::from_bytes::<T, rkyv::rancor::Error>(&aligned).ok()
}

use serde::{Deserialize as SerdeDeserialize, Serialize as SerdeSerialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROGRESS_FILE_NAME: &str = ".audiobook_progress.json";

#[derive(SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq)]
pub struct BookProgress {
    pub track_index: usize,
    #[serde(default)]
    pub track_file: String,
    pub position_ms: u64,
    #[serde(default = "default_speed")]
    pub speed: f32,
    #[serde(default)]
    pub finished: bool,
    #[serde(default)]
    pub updated_at: u64,
}

fn default_speed() -> f32 {
    1.0
}

#[derive(SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq)]
pub struct LibraryProgress {
    #[serde(default = "default_progress_version")]
    pub version: u32,
    #[serde(default)]
    pub last_book: Option<String>,
    #[serde(default)]
    pub books: BTreeMap<String, BookProgress>,
}

fn default_progress_version() -> u32 {
    1
}

impl Default for LibraryProgress {
    fn default() -> Self {
        Self {
            version: 1,
            last_book: None,
            books: BTreeMap::new(),
        }
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn progress_file_path(books_dir: &Path) -> std::path::PathBuf {
    books_dir.join(PROGRESS_FILE_NAME)
}

pub fn book_rel_key(books_dir: &Path, book: &BookEntry) -> String {
    let book_path = Path::new(&book.dir_path);
    let rel = book_path.strip_prefix(books_dir).unwrap_or(book_path);
    let s = rel.to_string_lossy().replace('\\', "/");
    let trimmed = s.trim_matches('/');
    if trimmed.is_empty() {
        book.title.clone()
    } else {
        trimmed.to_string()
    }
}

pub fn resolve_book_resume(book: &BookEntry, entry: &BookProgress) -> (usize, u64, f32) {
    let spd = if (0.5..=3.0).contains(&entry.speed) { entry.speed } else { 1.0 };
    if entry.finished || book.tracks.is_empty() {
        return (0, 0, spd);
    }
    let idx = if !entry.track_file.is_empty() {
        book.tracks
            .iter()
            .position(|t| t.file_name == entry.track_file)
            .unwrap_or_else(|| entry.track_index.min(book.tracks.len() - 1))
    } else {
        entry.track_index.min(book.tracks.len() - 1)
    };
    let pos = entry.position_ms.min(book.total_duration_ms);
    (idx, pos, spd)
}

pub fn load_library_progress(books_dir: &Path) -> LibraryProgress {
    let path = progress_file_path(books_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return LibraryProgress::default();
    };
    match serde_json::from_str::<LibraryProgress>(&raw) {
        Ok(mut p) => {
            if p.version == 0 {
                p.version = 1;
            }
            p
        }
        Err(_) => {
            let backup = books_dir.join(".audiobook_progress.json.corrupted");
            let _ = fs::copy(&path, backup);
            LibraryProgress::default()
        }
    }
}

#[cfg(windows)]
fn set_hidden_attr(path: &Path, hidden: bool) {
    use std::os::windows::ffi::OsStrExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
    extern "system" {
        fn GetFileAttributesW(lpFileName: *const u16) -> u32;
        fn SetFileAttributesW(lpFileName: *const u16, dwFileAttributes: u32) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let cur = GetFileAttributesW(wide.as_ptr());
        if cur != INVALID_FILE_ATTRIBUTES {
            let next = if hidden {
                cur | FILE_ATTRIBUTE_HIDDEN
            } else {
                let cleared = cur & !FILE_ATTRIBUTE_HIDDEN;
                if cleared == 0 { FILE_ATTRIBUTE_NORMAL } else { cleared }
            };
            let _ = SetFileAttributesW(wide.as_ptr(), next);
        }
    }
}

#[cfg(not(windows))]
fn set_hidden_attr(_path: &Path, _hidden: bool) {}

pub fn save_library_progress(books_dir: &Path, progress: &LibraryProgress) -> std::io::Result<()> {
    if books_dir.as_os_str().is_empty() || !books_dir.exists() {
        return Ok(());
    }
    let target = progress_file_path(books_dir);
    let tmp = books_dir.join(".audiobook_progress.json.tmp");
    let json = serde_json::to_string_pretty(progress)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    {
        let mut f = File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
    }
    set_hidden_attr(&target, false);
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp, &target) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
    }
    if let Some(e) = last_err {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    set_hidden_attr(&target, true);
    Ok(())
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    fn sample_book(dir: &str) -> BookEntry {
        BookEntry {
            id: 1,
            dir_path: dir.to_string(),
            title: "Test Book".to_string(),
            author: "Author".to_string(),
            narrator: String::new(),
            series: None,
            series_index: None,
            year: None,
            cover_path: None,
            tags: Vec::new(),
            infohash: None,
            total_duration_ms: 600_000,
            tracks: vec![
                AudioTrack {
                    file_name: "01.opus".to_string(),
                    size_bytes: 100,
                    mtime_secs: 0,
                    duration_ms: 300_000,
                    format: "opus".to_string(),
                    pre_skip: 0,
                    seek_index: Vec::new(),
                },
                AudioTrack {
                    file_name: "02.opus".to_string(),
                    size_bytes: 100,
                    mtime_secs: 0,
                    duration_ms: 300_000,
                    format: "opus".to_string(),
                    pre_skip: 0,
                    seek_index: Vec::new(),
                },
            ],
            chapters: Vec::new(),
        }
    }

    #[test]
    fn test_progress_save_load_and_resume() {
        let tmp_dir = std::env::temp_dir().join(format!("ab_prog_test_{}", now_unix_secs()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let book_dir = tmp_dir.join("Author").join("Book One");
        let book = sample_book(book_dir.to_string_lossy().as_ref());
        let key = book_rel_key(&tmp_dir, &book);
        assert_eq!(key, "Author/Book One");

        let mut prog = LibraryProgress::default();
        prog.last_book = Some(key.clone());
        prog.books.insert(
            key.clone(),
            BookProgress {
                track_index: 0,
                track_file: "02.opus".to_string(),
                position_ms: 425_000,
                speed: 1.5,
                finished: false,
                updated_at: 12345,
            },
        );

        save_library_progress(&tmp_dir, &prog).unwrap();
        let loaded = load_library_progress(&tmp_dir);
        assert_eq!(loaded.last_book.as_deref(), Some("Author/Book One"));
        let entry = loaded.books.get(&key).unwrap();
        let (idx, pos, spd) = resolve_book_resume(&book, entry);
        assert_eq!(idx, 1);
        assert_eq!(pos, 425_000);
        assert!((spd - 1.5).abs() < 1e-6);

        let mut finished_entry = entry.clone();
        finished_entry.finished = true;
        finished_entry.position_ms = 0;
        let (f_idx, f_pos, _) = resolve_book_resume(&book, &finished_entry);
        assert_eq!(f_idx, 0);
        assert_eq!(f_pos, 0);

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
