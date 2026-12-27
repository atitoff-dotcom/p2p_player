use crate::opus_meta::parse_opus_file;
use crate::storage::{AudioTrack, BookEntry, CachedChapter, CachedFileMeta, ChapterEntry, LibraryCache, SeekPoint};
use rayon::prelude::*;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

static AUDIO_EXTS: &[&str] = &["opus", "ogg", "mp3", "m4b", "m4a", "flac"];
static COVER_NAMES: &[&str] = &[
    "cover.jpg", "cover.jpeg", "cover.png", "folder.jpg", "folder.jpeg", "folder.png", "front.jpg",
];

static PART_DIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:cd|disc|disk|part|vol|volume|часть|том|диск|глава|ч\.?|т\.?)\s*[-_.]?\s*\d+$|^\d{1,3}$").unwrap()
});
static TRACK_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:\d{1,8}(?:$|[\s\.\-_]+)|(?:глава|chapter|part|часть|трек|track|диск|disc|cd)\s*\d+)").unwrap()
});
static TECH_DIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:mp3|opus|ogg|m4b|m4a|flac|audio|audiobook|audiobooks|sound)$").unwrap()
});
static JUNK_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:unknown(?:\s+(?:artist|album|title|author|narrator|genre))?|неизвестн\w*(?:\s+\w+)?|artist|album|title|track\s*\d*|audiobook|без\s+названия|no\s+title|default)$").unwrap()
});
static GENERIC_ROOT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:spektakl\w*|спектакл\w*|радиоспектакл\w*|аудиокниг\w*|audiobook\w*|книг\w*|books?|сборник\w*|разное|misc|other|new|новые|скачан\w*|downloads?)(?:\s*[-_.]?\s*\d+)?$").unwrap()
});
static ISSUE_DIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)\s*(?:-|—|–|#|№|выпуск|часть|том|vol\.?|part)?\s*(\d{1,3})$").unwrap()
});

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone)]
pub enum NaturalToken {
    Num(u64),
    Str(String),
}

pub fn natural_key(s: &str) -> Vec<NaturalToken> {
    let mut tokens = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            let mut num_str = String::new();
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() {
                    num_str.push(d);
                    chars.next();
                } else {
                    break;
                }
            }
            if let Ok(n) = num_str.parse::<u64>() {
                tokens.push(NaturalToken::Num(n));
            }
        } else {
            let mut text = String::new();
            while let Some(&t) = chars.peek() {
                if !t.is_ascii_digit() {
                    text.extend(t.to_lowercase());
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(NaturalToken::Str(text));
        }
    }
    tokens
}

fn clean_tag_val(val: Option<String>) -> Option<String> {
    let s = val?.trim().to_string();
    if s.is_empty() || JUNK_TAG_RE.is_match(&s) || s.to_lowercase().starts_with("unknown album") {
        None
    } else {
        Some(s)
    }
}

pub fn extract_dir_disc(rel_to_book: &str) -> u32 {
    let p = Path::new(rel_to_book);
    let mut parts: Vec<&str> = p.iter().filter_map(|s| s.to_str()).collect();
    if !parts.is_empty() {
        parts.pop(); // remove file name
    }
    static NUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)").unwrap());
    for part in parts {
        let trimmed = part.trim();
        if PART_DIR_RE.is_match(trimmed) {
            if let Some(caps) = NUM_RE.captures(trimmed) {
                if let Ok(n) = caps.get(1).unwrap().as_str().parse::<u32>() {
                    return n;
                }
            }
        }
    }
    0
}

pub fn detect_common_issue_prefix(subdirs: &[PathBuf]) -> Option<String> {
    if subdirs.len() < 3 {
        return None;
    }
    let mut prefixes = Vec::with_capacity(subdirs.len());
    for d in subdirs {
        let name = d.file_name()?.to_str()?.trim();
        let caps = ISSUE_DIR_RE.captures(name)?;
        let base = caps.get(1)?.as_str().trim_matches(|c: char| {
            c.is_whitespace() || c == '-' || c == '_' || c == '—' || c == '–' || c == '.'
        });
        if base.chars().count() < 4 || base.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        prefixes.push(base.to_string());
    }
    let first_low = prefixes[0].to_lowercase();
    if prefixes.iter().all(|p| p.to_lowercase() == first_low) {
        Some(prefixes[0].clone())
    } else {
        None
    }
}

pub fn prettify_story_name(name: &str) -> String {
    static NUM_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{1,4}[\s._-]+").unwrap());
    let s = NUM_PREFIX.replace(name, "").trim().to_string();
    if s.chars().all(|c| !c.is_alphabetic() || c.is_uppercase()) && s.chars().count() > 4 {
        let mut chars = s.chars();
        match chars.next() {
            None => String::new(),
            Some(f) => f.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        }
    } else if s.is_empty() {
        name.to_string()
    } else {
        s
    }
}

pub fn extract_brackets_meta(name: &str) -> (String, Option<String>, Option<String>) {
    static BRACKETS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\s*$").unwrap());
    if let Some(caps) = BRACKETS_RE.captures(name) {
        let inside = caps.get(1).unwrap().as_str();
        let m = caps.get(0).unwrap();
        let clean = name[..m.start()].trim().to_string();
        if inside.len() == 6 && inside.chars().all(|c| c.is_ascii_hexdigit()) {
            return (clean, None, None);
        }
        let mut narrator = None;
        let mut year = None;
        for p in inside.split(',') {
            let part = p.trim();
            if part.len() == 4
                && (part.starts_with("19") || part.starts_with("20"))
                && part.chars().all(|c| c.is_ascii_digit())
            {
                year = Some(part.to_string());
            } else if !part.chars().all(|c| c.is_ascii_digit()) && narrator.is_none() && !part.is_empty() {
                narrator = Some(part.to_string());
            }
        }
        (clean, narrator, year)
    } else {
        (name.trim().to_string(), None, None)
    }
}

pub fn parse_series_and_index(raw_series: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(raw) = raw_series else { return (None, None); };
    let raw = raw.trim();
    if raw.is_empty() {
        return (None, None);
    }
    static SER_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(.*?)\s*(?:#|№|книга|том|vol\.?|book)?\s*(\d+(?:\.\d+)?)\s*$").unwrap()
    });
    if let Some(caps) = SER_RE.captures(raw) {
        let base = caps.get(1).map_or("", |m| m.as_str()).trim_matches(|c: char| {
            c.is_whitespace() || c == '-' || c == '_' || c == '—' || c == '–' || c == '.'
        });
        if !base.is_empty() {
            let idx = caps.get(2).map(|m| m.as_str().to_string());
            return (Some(base.to_string()), idx);
        }
    }
    (Some(raw.to_string()), None)
}

pub fn parse_filename_parts(
    stem: &str,
) -> (Option<String>, Option<String>, Option<String>, String, Option<String>) {
    let (clean, _, _) = extract_brackets_meta(stem);
    let parts: Vec<String>;
    let mut used_double_space = false;

    if !clean.contains(" - ") && !clean.contains(" — ") && !clean.contains(" – ") {
        if clean.chars().filter(|&c| c == '_').count() >= 2 {
            parts = clean
                .split('_')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
        } else if clean.contains("  ") {
            static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}").unwrap());
            parts = WS_RE
                .split(&clean)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            used_double_space = parts.len() >= 2;
        } else {
            parts = vec![clean.clone()];
        }
    } else {
        static DASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+(?:-|—|–)\s+").unwrap());
        parts = DASH_RE
            .split(&clean)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
    }

    if parts.len() >= 3 {
        let a = parts[0].clone();
        let b = parts[1].clone();
        if a.chars().all(|c| c.is_ascii_digit()) {
            return (None, None, Some(a), parts[1..].join(" - "), None);
        }
        if used_double_space {
            return (Some(a), None, None, b, Some(parts[2..].join(", ")));
        }
        let (ser_name, ser_idx) = parse_series_and_index(Some(&b));
        (Some(a), ser_name, ser_idx, parts[2..].join(" - "), None)
    } else if parts.len() == 2 {
        let a = parts[0].clone();
        let b = parts[1].clone();
        if a.chars().all(|c| c.is_ascii_digit()) {
            return (None, None, Some(a), b, None);
        }
        (Some(a), None, None, b, None)
    } else {
        (None, None, None, clean, None)
    }
}

fn has_cyrillic(s: &str) -> bool {
    s.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

fn is_valid_chapter_tag(tag: &str, book_title: &str, stem: &str) -> bool {
    let t = tag.trim();
    if t.is_empty() || JUNK_TAG_RE.is_match(t) || t.eq_ignore_ascii_case(book_title.trim()) {
        return false;
    }
    if t.contains('\u{FFFD}') {
        return false;
    }
    let q_count = t.chars().filter(|&c| c == '?').count();
    if q_count >= 3 && q_count * 2 >= t.chars().count() {
        return false;
    }
    static GENERIC_TRACK_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(?:audio\s*)?track|трек|дорожка)\s*[-_#№.]?\s*\d+$|^\d{1,5}$").unwrap()
    });
    if GENERIC_TRACK_TAG_RE.is_match(t) && stem.chars().any(|c| c.is_alphabetic()) {
        return false;
    }
    if has_cyrillic(t) {
        return true;
    }
    if has_cyrillic(stem) && !has_cyrillic(t) {
        return false;
    }
    true
}

fn clean_chapter_titles(titles: &[String]) -> Vec<String> {
    if titles.len() <= 1 {
        return titles.to_vec();
    }
    let first = &titles[0];
    let mut prefix_len = 0;
    for (i, c) in first.char_indices() {
        if titles.iter().all(|t| t[i..].starts_with(c)) {
            prefix_len = i + c.len_utf8();
        } else {
            break;
        }
    }
    let common = &first[..prefix_len];
    static PREF_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*[\s\-_—–\.])").unwrap());
    static KEEP_CHAP_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:глава|часть|том|книга|раздел|эпизод|рассказ|выпуск|chapter|part|book|volume|episode|section)$").unwrap()
    });
    let sep_pref = if let Some(caps) = PREF_RE.captures(common) {
        let p = caps.get(1).map_or("", |m| m.as_str());
        if p.chars().count() >= 4 {
            p
        } else {
            ""
        }
    } else {
        ""
    };

    let pref_word = sep_pref.trim_matches(|c: char| {
        c.is_whitespace() || c == '/' || c == '-' || c == '_' || c == '—' || c == '–' || c == '.' || c == ':'
    });
    if sep_pref.is_empty()
        || PART_DIR_RE.is_match(pref_word)
        || KEEP_CHAP_PREFIX_RE.is_match(pref_word)
    {
        return titles.to_vec();
    }

    titles
        .iter()
        .map(|t| {
            let stripped = &t[sep_pref.len()..];
            let cleaned = stripped.trim_start_matches(|c: char| {
                c.is_whitespace() || c == '-' || c == '_' || c == '—' || c == '–' || c == '.'
            });
            if cleaned.is_empty() {
                t.clone()
            } else {
                cleaned.to_string()
            }
        })
        .collect()
}

pub fn clean_stem_junk(stem: &str) -> String {
    static JUNK_STEM_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(\d{1,4})[\s._-]+(?:(?:track|трек)[\s._-]*\d+)?(?:[\s._-]+)?(?:unknown(?:\s+(?:artist|album|title))?|неизвестн\w*).*$").unwrap()
    });
    static TRACK_JUNK_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(\d{1,4})[\s._-]+(?:track|трек)[\s._-]*\d+(?:[\s._-]+)?$").unwrap()
    });
    static ONLY_TRACK_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:track|трек)[\s._-]*(\d{1,4})(?:[\s._-]+(?:unknown|неизвестн).*|\s*\(.*?\))?$").unwrap()
    });

    let s = stem.trim();
    if let Some(caps) = JUNK_STEM_RE.captures(s) {
        return caps.get(1).unwrap().as_str().to_string();
    }
    if let Some(caps) = TRACK_JUNK_RE.captures(s) {
        return caps.get(1).unwrap().as_str().to_string();
    }
    if let Some(caps) = ONLY_TRACK_RE.captures(s) {
        return caps.get(1).unwrap().as_str().to_string();
    }
    s.to_string()
}

fn strip_series_prefix(title: &str, series: Option<&str>) -> String {
    let Some(s) = series else { return title.to_string(); };
    let pattern = format!(
        r"(?i)^{}\s*(?:[#№]?\s*\d+(?:\.\d+)?)?\s*[-—–:_]\s*",
        regex::escape(s)
    );
    if let Ok(re) = Regex::new(&pattern) {
        let cleaned = re.replace(title, "").trim().to_string();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    title.to_string()
}

// ---------------------------------------------------------------------------
// CP1251 decoding helper for Russian ID3v1/ID3v2 tags
// ---------------------------------------------------------------------------
pub fn decode_cp1251(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x00..=0x7F => b as char,
            0xA8 => 'Ё',
            0xB8 => 'ё',
            0xAA => 'Є',
            0xAF => 'Ї',
            0xBA => 'є',
            0xBF => 'ї',
            0xB2 => 'І',
            0xB3 => 'і',
            0xA5 => 'Ґ',
            0xB4 => 'ґ',
            0xB9 => '№',
            0xC0..=0xFF => char::from_u32(0x0410 + (b - 0xC0) as u32).unwrap_or('?'),
            _ => b as char,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn decode_id3_text(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let enc = raw[0];
    let data = &raw[1..];
    match enc {
        0 => {
            // Latin-1 or CP1251
            let nul_pos = data.iter().position(|&b| b == 0).unwrap_or(data.len());
            let slice = &data[..nul_pos];
            let cyr_count = slice.iter().filter(|&&b| b >= 0xC0).count();
            if cyr_count >= 1.max(slice.len() / 4) {
                decode_cp1251(slice)
            } else {
                slice.iter().map(|&b| b as char).collect::<String>().trim().to_string()
            }
        }
        1 => {
            // UTF-16 with BOM
            let mut u16s = Vec::new();
            let mut i = 0;
            let be = if data.len() >= 2 && data[0] == 0xFE && data[1] == 0xFF {
                i = 2;
                true
            } else if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xFE {
                i = 2;
                false
            } else {
                false
            };
            while i + 1 < data.len() {
                let code = if be {
                    u16::from_be_bytes([data[i], data[i + 1]])
                } else {
                    u16::from_le_bytes([data[i], data[i + 1]])
                };
                if code == 0 {
                    break;
                }
                u16s.push(code);
                i += 2;
            }
            String::from_utf16_lossy(&u16s).trim().to_string()
        }
        2 => {
            // UTF-16BE without BOM
            let mut u16s = Vec::new();
            let mut i = 0;
            while i + 1 < data.len() {
                let code = u16::from_be_bytes([data[i], data[i + 1]]);
                if code == 0 {
                    break;
                }
                u16s.push(code);
                i += 2;
            }
            String::from_utf16_lossy(&u16s).trim().to_string()
        }
        3 => {
            // UTF-8
            let nul_pos = data.iter().position(|&b| b == 0).unwrap_or(data.len());
            String::from_utf8_lossy(&data[..nul_pos]).trim().to_string()
        }
        _ => String::from_utf8_lossy(raw).replace('\0', "").trim().to_string(),
    }
}

fn synchsafe_to_int(b: &[u8]) -> usize {
    if b.len() < 4 {
        return 0;
    }
    ((b[0] as usize & 0x7F) << 21)
        | ((b[1] as usize & 0x7F) << 14)
        | ((b[2] as usize & 0x7F) << 7)
        | (b[3] as usize & 0x7F)
}

fn parse_int_pair(val: Option<&str>) -> Option<u32> {
    let s = val?.trim();
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\d+)").unwrap());
    let caps = RE.captures(s)?;
    caps.get(1)?.as_str().parse::<u32>().ok()
}

// ---------------------------------------------------------------------------
// Probed audio file container
// ---------------------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct ProbedFile {
    pub path: PathBuf,
    pub rel_to_book: String,
    pub file_name: String,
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
    pub chapters: Vec<(String, u64)>,
    pub pre_skip: u16,
    pub seek_index: Vec<SeekPoint>,
}

impl From<&ProbedFile> for CachedFileMeta {
    fn from(p: &ProbedFile) -> Self {
        CachedFileMeta {
            path: p.path.to_string_lossy().replace('\\', "/"),
            size_bytes: p.size_bytes,
            mtime_secs: p.mtime_secs,
            duration_ms: p.duration_ms,
            fmt: p.fmt.clone(),
            title: p.title.clone(),
            album: p.album.clone(),
            artist: p.artist.clone(),
            narrator: p.narrator.clone(),
            series: p.series.clone(),
            genre: p.genre.clone(),
            year: p.year.clone(),
            track_num: p.track_num,
            disc_num: p.disc_num,
            chapters: p
                .chapters
                .iter()
                .map(|(t, ms)| CachedChapter {
                    title: t.clone(),
                    start_ms: *ms,
                })
                .collect(),
            pre_skip: p.pre_skip,
            seek_index: p.seek_index.clone(),
        }
    }
}

impl CachedFileMeta {
    pub fn to_probed(&self) -> ProbedFile {
        ProbedFile {
            path: PathBuf::from(&self.path),
            rel_to_book: String::new(),
            file_name: Path::new(&self.path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&self.path)
                .to_string(),
            size_bytes: self.size_bytes,
            mtime_secs: self.mtime_secs,
            duration_ms: self.duration_ms,
            fmt: self.fmt.clone(),
            title: self.title.clone(),
            album: self.album.clone(),
            artist: self.artist.clone(),
            narrator: self.narrator.clone(),
            series: self.series.clone(),
            genre: self.genre.clone(),
            year: self.year.clone(),
            track_num: self.track_num,
            disc_num: self.disc_num,
            chapters: self.chapters.iter().map(|c| (c.title.clone(), c.start_ms)).collect(),
            pre_skip: self.pre_skip,
            seek_index: self.seek_index.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// MP3 Prober (ID3v2, ID3v1, CHAP chapters, Xing/VBRI/CBR duration)
// ---------------------------------------------------------------------------
static MP3_BITRATES_V1_L3: &[u32] = &[0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0];
static MP3_BITRATES_V2_L3: &[u32] = &[0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];

fn parse_mp3(path: &Path, file_size: u64) -> Option<(u64, HashMap<String, String>, Vec<(String, u64)>)> {
    let mut file = File::open(path).ok()?;
    let mut tags: HashMap<String, String> = HashMap::new();
    let mut chapters: Vec<(String, u64)> = Vec::new();
    let mut audio_start = 0u64;

    let mut hdr = [0u8; 10];
    if file.read_exact(&mut hdr).is_ok() && &hdr[0..3] == b"ID3" {
        let ver_major = hdr[3];
        let flags = hdr[5];
        let tag_size = synchsafe_to_int(&hdr[6..10]);
        let tag_end = 10 + tag_size as u64;
        audio_start = tag_end + if (flags & 0x10) != 0 { 10 } else { 0 };
        let mut pos = 10u64;

        if (flags & 0x40) != 0 {
            let mut ext = [0u8; 4];
            if file.read_exact(&mut ext).is_ok() {
                let ext_sz = if ver_major == 4 {
                    synchsafe_to_int(&ext)
                } else {
                    u32::from_be_bytes(ext) as usize
                };
                pos += ext_sz as u64;
                let _ = file.seek(SeekFrom::Start(pos));
            }
        }

        let mut buf = vec![0u8; (tag_end.saturating_sub(pos)).min(32768) as usize];
        let mut buf_len = file.read(&mut buf).unwrap_or(0);
        let mut bpos = 0usize;

        while pos + 10 <= tag_end && (ver_major == 3 || ver_major == 4) {
            if bpos + 10 > buf_len {
                let _ = file.seek(SeekFrom::Start(pos));
                buf.resize((tag_end - pos).min(32768) as usize, 0);
                buf_len = file.read(&mut buf).unwrap_or(0);
                bpos = 0;
                if buf_len < 10 {
                    break;
                }
            }
            let fid_bytes = &buf[bpos..bpos + 4];
            if fid_bytes == b"\0\0\0\0" || !fid_bytes.iter().all(|&c| (32..=90).contains(&c)) {
                break;
            }
            let fsize = if ver_major == 4 {
                synchsafe_to_int(&buf[bpos + 4..bpos + 8])
            } else {
                u32::from_be_bytes(buf[bpos + 4..bpos + 8].try_into().unwrap_or_default()) as usize
            };
            if fsize == 0 || pos + 10 + fsize as u64 > tag_end {
                break;
            }

            if fid_bytes == b"APIC" || fsize > 262144 {
                pos += 10 + fsize as u64;
                bpos += 10 + fsize;
                continue;
            }

            let fdata = if bpos + 10 + fsize > buf_len {
                let _ = file.seek(SeekFrom::Start(pos + 10));
                let mut data = vec![0u8; fsize];
                let _ = file.read_exact(&mut data);
                pos += 10 + fsize as u64;
                buf_len = 0;
                bpos = 0;
                data
            } else {
                let data = buf[bpos + 10..bpos + 10 + fsize].to_vec();
                pos += 10 + fsize as u64;
                bpos += 10 + fsize;
                data
            };

            if fid_bytes.starts_with(b"T") && fid_bytes != b"TXXX" {
                let val = decode_id3_text(&fdata);
                if !val.is_empty() {
                    let key = String::from_utf8_lossy(fid_bytes).to_string();
                    tags.entry(key).or_insert(val);
                }
            } else if fid_bytes == b"CHAP" && fdata.len() > 17 {
                if let Some(end_nul) = fdata.iter().position(|&b| b == 0) {
                    if end_nul + 17 <= fdata.len() {
                        let start_ms = u32::from_be_bytes(
                            fdata[end_nul + 1..end_nul + 5].try_into().unwrap_or_default(),
                        ) as u64;
                        let sub = &fdata[end_nul + 17..];
                        let mut ch_title = String::new();
                        if sub.starts_with(b"TIT2") && sub.len() > 10 {
                            let tsz = u32::from_be_bytes(sub[4..8].try_into().unwrap_or_default()) as usize;
                            if 10 + tsz <= sub.len() {
                                ch_title = decode_id3_text(&sub[10..10 + tsz]);
                            }
                        }
                        if ch_title.is_empty() {
                            ch_title = format!("Глава {}", chapters.len() + 1);
                        }
                        chapters.push((ch_title, start_ms));
                    }
                }
            }
        }
    }

    if tags.is_empty() && file_size >= 128 {
        let _ = file.seek(SeekFrom::Start(file_size - 128));
        let mut v1 = [0u8; 128];
        if file.read_exact(&mut v1).is_ok() && &v1[0..3] == b"TAG" {
            let parse_v1_field = |sl: &[u8]| -> String {
                let r = sl.split(|&b| b == 0).next().unwrap_or(sl);
                let trimmed = r.trim_ascii();
                if trimmed.iter().any(|&b| b >= 0xC0) {
                    decode_cp1251(trimmed)
                } else {
                    trimmed.iter().map(|&b| b as char).collect::<String>().trim().to_string()
                }
            };
            let tit = parse_v1_field(&v1[3..33]);
            if !tit.is_empty() {
                tags.insert("TIT2".into(), tit);
            }
            let art = parse_v1_field(&v1[33..63]);
            if !art.is_empty() {
                tags.insert("TPE1".into(), art);
            }
            let alb = parse_v1_field(&v1[63..93]);
            if !alb.is_empty() {
                tags.insert("TALB".into(), alb);
            }
            let yr = parse_v1_field(&v1[93..97]);
            if !yr.is_empty() {
                tags.insert("TYER".into(), yr);
            }
        }
    }

    let _ = file.seek(SeekFrom::Start(audio_start));
    let mut buf = vec![0u8; 16384];
    let n = file.read(&mut buf).unwrap_or(0);
    buf.truncate(n);

    let mut duration_ms = 0u64;
    for i in 0..buf.len().saturating_sub(4) {
        if buf[i] == 0xFF && (buf[i + 1] & 0xE0) == 0xE0 {
            let b1 = buf[i + 1];
            let b2 = buf[i + 2];
            let b3 = buf[i + 3];
            let ver = (b1 >> 3) & 3;
            let layer = (b1 >> 1) & 3;
            let br_idx = ((b2 >> 4) & 0xF) as usize;
            let sr_idx = ((b2 >> 2) & 3) as usize;

            if ver == 1 || layer != 1 || br_idx == 0 || br_idx == 15 || sr_idx == 3 {
                continue;
            }

            let srate = match ver {
                3 => [44100, 48000, 32000][sr_idx],
                2 => [22050, 24000, 16000][sr_idx],
                0 => [11025, 12000, 8000][sr_idx],
                _ => 44100,
            };
            let bitrate = if ver == 3 {
                MP3_BITRATES_V1_L3[br_idx] * 1000
            } else {
                MP3_BITRATES_V2_L3[br_idx] * 1000
            };
            let samples_per_frame = if ver == 3 { 1152u64 } else { 576u64 };
            let ch_mode = (b3 >> 6) & 3;
            let xing_off = i
                + 4
                + if (ver == 3 && ch_mode != 3) || (ver != 3 && ch_mode == 3) {
                    32
                } else {
                    17
                };

            if xing_off + 12 <= buf.len() && (&buf[xing_off..xing_off + 4] == b"Xing" || &buf[xing_off..xing_off + 4] == b"Info") {
                let xflags = u32::from_be_bytes(buf[xing_off + 4..xing_off + 8].try_into().unwrap_or_default());
                if (xflags & 1) != 0 {
                    let total_frames = u32::from_be_bytes(buf[xing_off + 8..xing_off + 12].try_into().unwrap_or_default()) as u64;
                    duration_ms = (total_frames * samples_per_frame * 1000) / srate as u64;
                    break;
                }
            }

            let vbri_off = i + 36;
            if vbri_off + 18 <= buf.len() && &buf[vbri_off..vbri_off + 4] == b"VBRI" {
                let total_frames = u32::from_be_bytes(buf[vbri_off + 14..vbri_off + 18].try_into().unwrap_or_default()) as u64;
                duration_ms = (total_frames * samples_per_frame * 1000) / srate as u64;
                break;
            }

            if bitrate > 0 {
                let audio_bytes = file_size.saturating_sub(audio_start + i as u64);
                duration_ms = (audio_bytes * 8 * 1000) / bitrate as u64;
            }
            break;
        }
    }

    if duration_ms == 0 {
        return None;
    }
    Some((duration_ms, tags, chapters))
}

// ---------------------------------------------------------------------------
// MP4 / M4B Prober (moov, mvhd, ilst, chpl)
// ---------------------------------------------------------------------------
fn walk_mp4_mem(
    slice: &[u8],
    tags: &mut HashMap<String, String>,
    chapters: &mut Vec<(String, u64)>,
    duration_ms: &mut u64,
) {
    let mut pos = 0usize;
    let end = slice.len();
    while pos + 8 <= end {
        let mut sz = u32::from_be_bytes(slice[pos..pos + 4].try_into().unwrap_or_default()) as usize;
        let atype = &slice[pos + 4..pos + 8];
        let mut hdr_len = 8usize;

        if sz == 1 {
            if pos + 16 > end {
                break;
            }
            sz = u64::from_be_bytes(slice[pos + 8..pos + 16].try_into().unwrap_or_default()) as usize;
            hdr_len = 16;
        } else if sz == 0 {
            sz = end - pos;
        }

        if sz < hdr_len || pos + sz > end {
            break;
        }
        let body = &slice[pos + hdr_len..pos + sz];

        match atype {
            b"moov" | b"udta" | b"ilst" | b"trak" | b"mdia" => {
                walk_mp4_mem(body, tags, chapters, duration_ms);
            }
            b"meta" => {
                if body.len() > 4 {
                    walk_mp4_mem(&body[4..], tags, chapters, duration_ms);
                }
            }
            b"mvhd" => {
                if !body.is_empty() {
                    let ver = body[0];
                    if ver == 0 && body.len() >= 20 {
                        let scale = u32::from_be_bytes(body[12..16].try_into().unwrap_or_default()) as u64;
                        let dur = u32::from_be_bytes(body[16..20].try_into().unwrap_or_default()) as u64;
                        if scale > 0 {
                            *duration_ms = (dur * 1000) / scale;
                        }
                    } else if ver == 1 && body.len() >= 32 {
                        let scale = u32::from_be_bytes(body[20..24].try_into().unwrap_or_default()) as u64;
                        let dur = u64::from_be_bytes(body[24..32].try_into().unwrap_or_default());
                        if scale > 0 {
                            *duration_ms = (dur * 1000) / scale;
                        }
                    }
                }
            }
            b"chpl" => {
                if body.len() > 9 {
                    let cnt = body[8] as usize;
                    let mut cpos = 9usize;
                    for _ in 0..cnt {
                        if cpos + 9 > body.len() {
                            break;
                        }
                        let ts_100ns = u64::from_be_bytes(body[cpos..cpos + 8].try_into().unwrap_or_default());
                        let tlen = body[cpos + 8] as usize;
                        cpos += 9;
                        if cpos + tlen > body.len() {
                            break;
                        }
                        let tname = String::from_utf8_lossy(&body[cpos..cpos + tlen]).trim().to_string();
                        cpos += tlen;
                        let title = if tname.is_empty() {
                            format!("Глава {}", chapters.len() + 1)
                        } else {
                            tname
                        };
                        chapters.push((title, ts_100ns / 10000));
                    }
                }
            }
            _ => {
                if atype != b"covr" && body.len() > 16 && &body[4..8] == b"data" {
                    let dsz = u32::from_be_bytes(body[0..4].try_into().unwrap_or_default()) as usize;
                    let dtype = u32::from_be_bytes(body[8..12].try_into().unwrap_or_default());
                    let payload_end = dsz.min(body.len());
                    if 16 <= payload_end {
                        let payload = &body[16..payload_end];
                        let key = String::from_utf8_lossy(atype).to_string();
                        if dtype == 1 {
                            let text = String::from_utf8_lossy(payload).trim().to_string();
                            tags.insert(key, text);
                        } else if (key == "trkn" || key == "disk") && payload.len() >= 4 {
                            let num = u16::from_be_bytes(payload[2..4].try_into().unwrap_or_default());
                            if num > 0 {
                                tags.insert(key, num.to_string());
                            }
                        }
                    }
                }
            }
        }
        pos += sz;
    }
}

fn parse_mp4(path: &Path, file_size: u64) -> Option<(u64, HashMap<String, String>, Vec<(String, u64)>)> {
    let mut file = File::open(path).ok()?;
    let mut pos = 0u64;
    let mut moov_buf = Vec::new();

    while pos + 8 <= file_size {
        let _ = file.seek(SeekFrom::Start(pos));
        let mut hdr = [0u8; 16];
        if file.read_exact(&mut hdr).is_err() {
            break;
        }
        let mut sz = u32::from_be_bytes(hdr[0..4].try_into().unwrap_or_default()) as u64;
        let atype = &hdr[4..8];
        let mut hdr_len = 8u64;

        if sz == 1 {
            sz = u64::from_be_bytes(hdr[8..16].try_into().unwrap_or_default());
            hdr_len = 16;
        } else if sz == 0 {
            sz = file_size - pos;
        }

        if sz < hdr_len || pos + sz > file_size {
            break;
        }

        if atype == b"moov" {
            let body_len = (sz - hdr_len) as usize;
            if body_len <= 32 * 1024 * 1024 {
                let _ = file.seek(SeekFrom::Start(pos + hdr_len));
                moov_buf.resize(body_len, 0);
                let _ = file.read_exact(&mut moov_buf);
            }
            break;
        }
        pos += sz;
    }

    if moov_buf.is_empty() {
        return None;
    }

    let mut tags: HashMap<String, String> = HashMap::new();
    let mut chapters: Vec<(String, u64)> = Vec::new();
    let mut duration_ms = 0u64;

    walk_mp4_mem(&moov_buf, &mut tags, &mut chapters, &mut duration_ms);

    if duration_ms == 0 {
        return None;
    }
    Some((duration_ms, tags, chapters))
}

// ---------------------------------------------------------------------------
// FLAC Prober
// ---------------------------------------------------------------------------
fn parse_flac(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let mut hdr = [0u8; 4];
    file.read_exact(&mut hdr).ok()?;
    if &hdr != b"fLaC" {
        return None;
    }

    let mut blk_hdr = [0u8; 4];
    file.read_exact(&mut blk_hdr).ok()?;
    let blk_type = blk_hdr[0] & 0x7F;
    let blk_len = u32::from_be_bytes([0, blk_hdr[1], blk_hdr[2], blk_hdr[3]]) as usize;

    if blk_type == 0 && blk_len >= 34 {
        let mut streaminfo = [0u8; 34];
        file.read_exact(&mut streaminfo).ok()?;
        let sample_rate = ((streaminfo[10] as u32) << 12)
            | ((streaminfo[11] as u32) << 4)
            | ((streaminfo[12] as u32) >> 4);
        let total_samples = (((streaminfo[13] as u64) & 0x0F) << 32)
            | ((streaminfo[14] as u64) << 24)
            | ((streaminfo[15] as u64) << 16)
            | ((streaminfo[16] as u64) << 8)
            | (streaminfo[17] as u64);
        if sample_rate > 0 {
            return Some((total_samples * 1000) / sample_rate as u64);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Unified File Probe
// ---------------------------------------------------------------------------
pub fn probe_raw_meta(path: &Path, size_bytes: u64, mtime_secs: u64) -> Option<ProbedFile> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let file_name = path.file_name()?.to_str()?.to_string();

    match ext.as_str() {
        "opus" | "ogg" => {
            let parsed = parse_opus_file(path).ok()?;
            if parsed.duration_ms == 0 {
                return None;
            }
            let seek_index = Vec::new();
            let chapters = parsed.chapters.into_iter().map(|c| (c.title, c.start_ms)).collect();
            Some(ProbedFile {
                path: path.to_path_buf(),
                rel_to_book: file_name.clone(),
                file_name,
                size_bytes,
                mtime_secs,
                duration_ms: parsed.duration_ms,
                fmt: ext,
                title: parsed.title,
                album: parsed.album,
                artist: parsed.author,
                narrator: parsed.narrator,
                series: parsed.series,
                genre: parsed.tags.first().cloned(),
                year: None,
                track_num: None,
                disc_num: None,
                chapters,
                pre_skip: parsed.pre_skip,
                seek_index,
            })
        }
        "mp3" => {
            let (dur_ms, tags, chaps) = parse_mp3(path, size_bytes)?;
            let (artist, narrator) = match (tags.get("TPE1"), tags.get("TPE2")) {
                (Some(a), Some(n)) if a != n => (Some(a.clone()), Some(n.clone())),
                (Some(a), _) => (Some(a.clone()), tags.get("TCOM").or_else(|| tags.get("TPE3")).cloned()),
                (None, Some(b)) => (Some(b.clone()), tags.get("TCOM").or_else(|| tags.get("TPE3")).cloned()),
                (None, None) => (None, tags.get("TCOM").or_else(|| tags.get("TPE3")).cloned()),
            };
            let year = tags
                .get("TDRC")
                .or_else(|| tags.get("TYER"))
                .and_then(|s| if s.len() >= 4 { Some(s[..4].to_string()) } else { None });
            let track_num = parse_int_pair(tags.get("TRCK").map(|s| s.as_str()));
            let disc_num = parse_int_pair(tags.get("TPOS").map(|s| s.as_str()));

            Some(ProbedFile {
                path: path.to_path_buf(),
                rel_to_book: file_name.clone(),
                file_name,
                size_bytes,
                mtime_secs,
                duration_ms: dur_ms,
                fmt: "mp3".into(),
                title: tags.get("TIT2").cloned(),
                album: tags.get("TALB").cloned(),
                artist,
                narrator,
                series: tags.get("TIT1").cloned(),
                genre: tags.get("TCON").cloned(),
                year,
                track_num,
                disc_num,
                chapters: chaps,
                pre_skip: 0,
                seek_index: Vec::new(),
            })
        }
        "m4b" | "m4a" => {
            let (dur_ms, tags, chaps) = parse_mp4(path, size_bytes)?;
            let artist = tags.get("aART").or_else(|| tags.get("©ART")).cloned();
            let narrator = tags.get("©wrt").cloned();
            let year = tags.get("©day").and_then(|s| if s.len() >= 4 { Some(s[..4].to_string()) } else { None });
            let track_num = parse_int_pair(tags.get("trkn").map(|s| s.as_str()));
            let disc_num = parse_int_pair(tags.get("disk").map(|s| s.as_str()));

            Some(ProbedFile {
                path: path.to_path_buf(),
                rel_to_book: file_name.clone(),
                file_name,
                size_bytes,
                mtime_secs,
                duration_ms: dur_ms,
                fmt: ext,
                title: tags.get("©nam").cloned(),
                album: tags.get("©alb").cloned(),
                artist,
                narrator,
                series: tags.get("©grp").cloned(),
                genre: tags.get("©gen").cloned(),
                year,
                track_num,
                disc_num,
                chapters: chaps,
                pre_skip: 0,
                seek_index: Vec::new(),
            })
        }
        "flac" => {
            let dur_ms = parse_flac(path)?;
            Some(ProbedFile {
                path: path.to_path_buf(),
                rel_to_book: file_name.clone(),
                file_name,
                size_bytes,
                mtime_secs,
                duration_ms: dur_ms,
                fmt: "flac".into(),
                title: None,
                album: None,
                artist: None,
                narrator: None,
                series: None,
                genre: None,
                year: None,
                track_num: None,
                disc_num: None,
                chapters: Vec::new(),
                pre_skip: 0,
                seek_index: Vec::new(),
            })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Book Builder
// ---------------------------------------------------------------------------
pub fn build_book(
    book_dir: &Path,
    root_dir: &Path,
    mut files: Vec<ProbedFile>,
    single: bool,
    override_title: Option<String>,
    group_by_leaf_dir: bool,
) -> Option<BookEntry> {
    if files.is_empty() {
        return None;
    }

    if files.iter().all(|f| f.track_num.is_some()) {
        files.sort_by(|a, b| {
            let disc_a = a.disc_num.unwrap_or_else(|| extract_dir_disc(&a.rel_to_book));
            let disc_b = b.disc_num.unwrap_or_else(|| extract_dir_disc(&b.rel_to_book));
            disc_a
                .cmp(&disc_b)
                .then_with(|| a.track_num.cmp(&b.track_num))
                .then_with(|| natural_key(&a.rel_to_book).cmp(&natural_key(&b.rel_to_book)))
        });
    } else {
        files.sort_by(|a, b| natural_key(&a.rel_to_book).cmp(&natural_key(&b.rel_to_book)));
    }

    let first = files.first()?;
    let common_stem_title: Option<String> = if !single && files.len() >= 2 {
        static COMMON_STEM_RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(?:глава|chapter|part|часть|трек|track)?\s*\d{1,4}[\s._\-–—]+(.+)$").unwrap()
        });
        let mut bases: Vec<String> = Vec::with_capacity(files.len());
        for f in &files {
            let st = Path::new(&f.file_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let (clean_s, _, _) = extract_brackets_meta(st);
            if let Some(caps) = COMMON_STEM_RE.captures(clean_s.trim()) {
                let b = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
                if b.chars().count() >= 3 && !JUNK_TAG_RE.is_match(b) {
                    bases.push(b.to_string());
                    continue;
                }
            }
            bases.clear();
            break;
        }
        if bases.len() == files.len() {
            let first_base = bases.first().cloned().unwrap_or_default();
            let first_low = first_base.to_lowercase();
            if bases.iter().all(|b| b.to_lowercase() == first_low) {
                Some(first_base)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let raw_name = if single {
        first.path.file_stem()?.to_str()?.to_string()
    } else if book_dir == root_dir {
        common_stem_title.clone().unwrap_or_else(|| {
            first.path.file_stem().and_then(|s| s.to_str()).unwrap_or("Audiobook").to_string()
        })
    } else {
        book_dir.file_name()?.to_str()?.to_string()
    };

    let (_, mut f_narr, f_year) = extract_brackets_meta(&raw_name);
    let (f_auth, f_ser, f_ser_idx, f_title, f_narr2) = parse_filename_parts(&raw_name);
    if f_narr.is_none() && f_narr2.is_some() {
        f_narr = f_narr2;
    }

    let mut p_ser: Option<String> = None;
    let mut p_auth: Option<String> = None;
    let mut ancestors = Vec::new();
    let mut cur = if single {
        first.path.parent().unwrap_or(book_dir)
    } else {
        book_dir.parent().unwrap_or(root_dir)
    };

    while cur != root_dir && cur.starts_with(root_dir) {
        if let Some(name) = cur.file_name().and_then(|s| s.to_str()) {
            if !TECH_DIR_RE.is_match(name) && !GENERIC_ROOT_RE.is_match(name) {
                ancestors.push(name.to_string());
            }
        }
        cur = match cur.parent() {
            Some(p) => p,
            None => break,
        };
    }

    let t_album = files.iter().find_map(|f| clean_tag_val(f.album.clone()));
    let mut t_title = if single {
        clean_tag_val(first.title.clone())
    } else {
        None
    };
    let t_artist = files.iter().find_map(|f| clean_tag_val(f.artist.clone()));
    let t_narr = files.iter().find_map(|f| clean_tag_val(f.narrator.clone()));
    let t_ser_raw = files.iter().find_map(|f| clean_tag_val(f.series.clone()));
    let (t_ser, t_ser_idx) = parse_series_and_index(t_ser_raw.as_deref());
    let t_genre = files.iter().find_map(|f| clean_tag_val(f.genre.clone()));
    let t_year = files.iter().find_map(|f| f.year.clone());

    let known_author = t_artist.as_ref().or(f_auth.as_ref());
    if ancestors.len() >= 2 {
        let (a_ser, a_auth) = (&ancestors[0], &ancestors[1]);
        let (clean_ser, _, _) = extract_brackets_meta(a_ser);
        let (clean_auth, _, _) = extract_brackets_meta(a_auth);
        p_ser = Some(clean_ser);
        p_auth = Some(clean_auth);
    } else if ancestors.len() == 1 {
        let (a_clean, _, _) = extract_brackets_meta(&ancestors[0]);
        if let Some(ka) = known_author {
            if !a_clean.eq_ignore_ascii_case(ka) {
                p_ser = Some(a_clean);
            } else {
                p_auth = Some(a_clean);
            }
        } else {
            p_auth = Some(a_clean);
        }
    }

    let series = t_ser.or(f_ser).or(p_ser);
    let mut series_index = t_ser_idx.or(f_ser_idx);

    // Author resolution with Backlog rule: if ID3 artist matches narrator, prefer folder author!
    let mut prelim_author = t_artist.clone().or_else(|| f_auth.clone()).or_else(|| p_auth.clone()).unwrap_or_default();
    let narrator_candidate = t_narr.as_ref().or(f_narr.as_ref());
    if let (Some(narr), Some(art), Some(f_a)) = (narrator_candidate, &t_artist, &f_auth) {
        if art.eq_ignore_ascii_case(narr) && !f_a.eq_ignore_ascii_case(narr) {
            prelim_author = f_a.clone();
        }
    }

    if let Some(tit) = &t_title {
        if !prelim_author.is_empty() && tit.trim().eq_ignore_ascii_case(prelim_author.trim()) {
            t_title = None;
        }
    }
    let mut alb_clean = t_album;
    if let Some(alb) = &alb_clean {
        if !prelim_author.is_empty() && alb.trim().eq_ignore_ascii_case(prelim_author.trim()) {
            alb_clean = None;
        }
    }

    let mut raw_title = alb_clean.or(t_title).or(common_stem_title).unwrap_or(f_title);
    if series.is_some() && series_index.is_none() {
        static M_IDX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d{1,3})[\.\s\-_]+(.+)$").unwrap());
        if let Some(caps) = M_IDX.captures(&raw_title) {
            series_index = caps.get(1).map(|m| m.as_str().to_string());
            raw_title = caps.get(2).map_or("", |m| m.as_str()).trim().to_string();
        }
    }

    let title = if let Some(ot) = override_title {
        ot
    } else {
        strip_series_prefix(&raw_title, series.as_deref())
    };

    let author = if !prelim_author.is_empty() {
        prelim_author
    } else {
        "Неизвестный автор".to_string()
    };
    let narrator = t_narr.or(f_narr).unwrap_or_else(|| "Неизвестный чтец".to_string());
    let year = t_year.or(f_year);

    let mut tracks = Vec::with_capacity(files.len());
    let mut chaps = Vec::new();
    let mut total_ms = 0u64;
    let mut seen_leaf_dirs: HashSet<(String, String)> = HashSet::new();
    let mut seen_single_leaf: HashSet<String> = HashSet::new();

    // If every track in a multi-track book has the exact same TIT2 tag, it's a book/album title, not a chapter title.
    let all_same_title_tag = files.len() > 1 && {
        let first_t = files.first().and_then(|f| clean_tag_val(f.title.clone()));
        match first_t {
            Some(ref ft) => files.iter().all(|f| {
                clean_tag_val(f.title.clone())
                    .map(|t| t.eq_ignore_ascii_case(ft))
                    .unwrap_or(false)
            }),
            None => false,
        }
    };

    for (idx, f) in files.iter().enumerate() {
        if !f.chapters.is_empty() {
            for (ct, cms) in &f.chapters {
                let clean_ct = clean_stem_junk(ct);
                chaps.push(ChapterEntry {
                    title: clean_ct,
                    start_ms: total_ms + cms,
                    file_index: idx as u32,
                });
            }
        } else if group_by_leaf_dir {
            let rel_p = Path::new(&f.rel_to_book);
            let parts: Vec<&str> = rel_p.iter().filter_map(|s| s.to_str()).collect();
            if parts.len() >= 3 {
                let issue_part = parts[parts.len() - 3].to_string();
                let story_part = parts[parts.len() - 2].to_string();
                let leaf_key = (issue_part.clone(), story_part.clone());
                if !seen_leaf_dirs.contains(&leaf_key) {
                    seen_leaf_dirs.insert(leaf_key);
                    static ISS_NUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)").unwrap());
                    let iss_num = if let Some(caps) = ISS_NUM_RE.captures(&issue_part) {
                        caps.get(1).unwrap().as_str().to_string()
                    } else {
                        issue_part
                    };
                    chaps.push(ChapterEntry {
                        title: format!("Выпуск {}. {}", iss_num, prettify_story_name(&story_part)),
                        start_ms: total_ms,
                        file_index: idx as u32,
                    });
                }
            } else if parts.len() == 2 {
                let story_part = parts[0].to_string();
                if !seen_single_leaf.contains(&story_part) {
                    seen_single_leaf.insert(story_part.clone());
                    chaps.push(ChapterEntry {
                        title: prettify_story_name(&story_part),
                        start_ms: total_ms,
                        file_index: idx as u32,
                    });
                }
            } else {
                let stem = Path::new(&f.file_name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&f.file_name)
                    .to_string();
                chaps.push(ChapterEntry {
                    title: stem,
                    start_ms: total_ms,
                    file_index: idx as u32,
                });
            }
        } else {
            let sub = Path::new(&f.rel_to_book)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let raw_stem = Path::new(&f.file_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&f.file_name);
            let stem = clean_stem_junk(raw_stem);
            let track_tag_title = if all_same_title_tag {
                None
            } else {
                clean_tag_val(f.title.clone()).filter(|tt| is_valid_chapter_tag(tt, &title, &stem))
            };
            let chap_label = track_tag_title.unwrap_or(stem);
            let title = if !sub.is_empty() && sub != "." {
                format!("{} / {}", sub, chap_label)
            } else {
                chap_label
            };
            chaps.push(ChapterEntry {
                title,
                start_ms: total_ms,
                file_index: idx as u32,
            });
        }

        tracks.push(AudioTrack {
            file_name: f.rel_to_book.clone(),
            size_bytes: f.size_bytes,
            mtime_secs: f.mtime_secs,
            duration_ms: f.duration_ms,
            format: f.fmt.clone(),
            pre_skip: f.pre_skip,
            seek_index: f.seek_index.clone(),
        });
        total_ms += f.duration_ms;
    }

    if !group_by_leaf_dir && !chaps.is_empty() {
        let raw_titles: Vec<String> = chaps.iter().map(|c| c.title.clone()).collect();
        let cleaned = clean_chapter_titles(&raw_titles);
        for (c, nt) in chaps.iter_mut().zip(cleaned.into_iter()) {
            c.title = nt;
        }
    }

    let dir_path = if single {
        first.path.to_string_lossy().replace('\\', "/")
    } else {
        book_dir.to_string_lossy().replace('\\', "/")
    };

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(dir_path.as_bytes());
    if !single {
        if let Some(first_trk) = tracks.first() {
            hasher.update(b"\0");
            hasher.update(first_trk.file_name.as_bytes());
        }
    }
    let id = hasher.finalize() as u64;

    let mut tags = Vec::new();
    if let Some(g) = t_genre {
        tags.push(g);
    }

    Some(BookEntry {
        id,
        dir_path,
        title,
        author,
        narrator,
        series,
        series_index,
        year,
        cover_path: None,
        tags,
        infohash: None,
        total_duration_ms: total_ms,
        tracks,
        chapters: chaps,
    })
}

pub fn is_multi_track_book_folder(probed: &[ProbedFile], has_subdirs: bool) -> bool {
    if probed.len() <= 1 || has_subdirs {
        return false;
    }
    let albums: HashSet<String> = probed
        .iter()
        .filter_map(|p| p.album.as_ref().map(|s| s.trim().to_lowercase()))
        .filter(|s| !s.is_empty())
        .collect();
    if albums.len() > 1 {
        return false;
    }
    if albums.len() == 1 {
        return true;
    }

    let tag_tracks = probed.iter().filter(|p| p.track_num.is_some()).count();
    if tag_tracks >= (probed.len() * 7 + 9) / 10 {
        return true;
    }

    static TRACK_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:[\s._\-\(\[\{]|^)(?:глава|chapter|part|часть|трек|track|диск|disc|cd)?\s*\d{1,4}\s*[\)\]\}]?$").unwrap()
    });

    let stems: Vec<&str> = probed
        .iter()
        .map(|p| {
            Path::new(&p.file_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&p.file_name)
        })
        .collect();

    let track_like = stems
        .iter()
        .filter(|s| TRACK_PREFIX_RE.is_match(s) || TRACK_SUFFIX_RE.is_match(s))
        .count();
    if track_like >= (probed.len() * 7 + 9) / 10 {
        return true;
    }

    if stems.len() >= 2 {
        let first = stems[0];
        let mut prefix_len = 0;
        for (i, c) in first.char_indices() {
            if stems.iter().all(|s| s[i..].starts_with(c)) {
                prefix_len = i + c.len_utf8();
            } else {
                break;
            }
        }
        if prefix_len > 0 {
            let numeric_suffixes = stems
                .iter()
                .filter(|s| {
                    let rem = s[prefix_len..].trim_matches(|c: char| {
                        c.is_whitespace() || c == '-' || c == '_' || c == '.' || c == '—' || c == '–'
                    });
                    !rem.is_empty() && rem.chars().all(|c| c.is_ascii_digit())
                })
                .count();
            if numeric_suffixes >= (stems.len() * 7 + 9) / 10 {
                return true;
            }
        }
    }

    let titles: Vec<&str> = probed.iter().filter_map(|p| p.title.as_deref()).collect();
    if titles.len() == probed.len() && titles.len() >= 2 {
        let first = titles[0];
        let mut prefix_len = 0;
        for (i, c) in first.char_indices() {
            if titles.iter().all(|t| t[i..].starts_with(c)) {
                prefix_len = i + c.len_utf8();
            } else {
                break;
            }
        }
        if prefix_len > 0 {
            let numeric_suffixes = titles
                .iter()
                .filter(|t| {
                    let rem = t[prefix_len..].trim_matches(|c: char| {
                        c.is_whitespace() || c == '-' || c == '_' || c == '.' || c == '—' || c == '–'
                    });
                    !rem.is_empty() && rem.chars().all(|c| c.is_ascii_digit())
                })
                .count();
            if numeric_suffixes >= (titles.len() * 7 + 9) / 10 {
                return true;
            }
        }
    }

    false
}

// ---------------------------------------------------------------------------
// Main Scan Library Function
// ---------------------------------------------------------------------------
const LIBRARY_CACHE_VERSION: u32 = 2;

pub fn scan_library_dir(root_dir: &Path, existing: Option<&LibraryCache>) -> LibraryCache {
    let mut cached_books: HashMap<String, BookEntry> = HashMap::new();
    let mut cached_files: HashMap<String, CachedFileMeta> = HashMap::new();
    if let Some(cache) = existing {
        if cache.version == LIBRARY_CACHE_VERSION {
            for book in &cache.books {
                cached_books.insert(book.dir_path.clone(), book.clone());
            }
        }
        for file in &cache.files {
            cached_files.insert(file.path.clone(), file.clone());
        }
    }

    // Fast scandir tree
    let mut all_dirs: Vec<PathBuf> = Vec::new();
    let mut dir_subdirs: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let mut dir_audio: HashMap<PathBuf, Vec<(PathBuf, u64, u64)>> = HashMap::new();
    let mut dir_covers: HashMap<PathBuf, String> = HashMap::new();

    let mut stack = vec![root_dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        all_dirs.push(cur.clone());
        let mut subs = Vec::new();
        let mut auds = Vec::new();
        let mut imgs = Vec::new();

        if let Ok(entries) = fs::read_dir(&cur) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        subs.push(path.clone());
                        stack.push(path);
                    } else if ft.is_file() {
                        if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                            let ext_low = ext.to_ascii_lowercase();
                            if AUDIO_EXTS.contains(&ext_low.as_str()) {
                                if let Ok(m) = entry.metadata() {
                                    let size = m.len();
                                    let mtime = m
                                        .modified()
                                        .ok()
                                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                        .map(|d| d.as_secs())
                                        .unwrap_or(0);
                                    auds.push((path, size, mtime));
                                }
                            } else if matches!(ext_low.as_str(), "jpg" | "jpeg" | "png" | "webp") {
                                imgs.push(name);
                            }
                        }
                    }
                }
            }
        }

        dir_subdirs.insert(cur.clone(), subs);
        if !auds.is_empty() {
            dir_audio.insert(cur.clone(), auds);
        }
        if !imgs.is_empty() {
            let cov = imgs
                .iter()
                .find(|n| COVER_NAMES.contains(&n.to_ascii_lowercase().as_str()))
                .or_else(|| imgs.first())
                .unwrap();
            let full_cov = cur.join(cov).to_string_lossy().replace('\\', "/");
            dir_covers.insert(cur, full_cov);
        }
    }

    // Incremental cold/hot metadata probing:
    let all_audio: Vec<(PathBuf, u64, u64)> = dir_audio.values().flat_map(|v| v.clone()).collect();
    let mut meta_map: HashMap<PathBuf, ProbedFile> = HashMap::with_capacity(all_audio.len());
    let mut to_probe: Vec<(PathBuf, u64, u64)> = Vec::new();

    for (ap, sz, mt) in all_audio {
        let key = ap.to_string_lossy().replace('\\', "/");
        if let Some(cached) = cached_files.get(&key) {
            if cached.size_bytes == sz && cached.mtime_secs == mt {
                meta_map.insert(ap, cached.to_probed());
                continue;
            }
        }
        to_probe.push((ap, sz, mt));
    }

    if !to_probe.is_empty() {
        let newly_probed: Vec<(PathBuf, ProbedFile)> = to_probe
            .into_par_iter()
            .filter_map(|(ap, sz, mt)| {
                let pf = probe_raw_meta(&ap, sz, mt)?;
                Some((ap, pf))
            })
            .collect();
        for (ap, pf) in newly_probed {
            meta_map.insert(ap, pf);
        }
    }

    // Helper: make probed file relative to base_dir
    let make_probed = |ap: &Path, base_dir: &Path| -> Option<ProbedFile> {
        let mut pf = meta_map.get(ap)?.clone();
        if let Ok(rel) = ap.strip_prefix(base_dir) {
            pf.rel_to_book = rel.to_string_lossy().replace('\\', "/");
        }
        Some(pf)
    };

    let mut claimed: HashSet<PathBuf> = HashSet::new();
    let mut books: Vec<BookEntry> = Vec::new();

    // Sort dirs by path length
    all_dirs.sort_by_key(|p| p.components().count());

    for dp in all_dirs {
        if claimed.contains(&dp) {
            continue;
        }

        let subdirs = dir_subdirs.get(&dp).cloned().unwrap_or_default();
        let part_subs: Vec<PathBuf> = subdirs
            .iter()
            .filter(|d| {
                d.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| PART_DIR_RE.is_match(n.trim()))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();

        let common_issue_title = if dp != root_dir && part_subs.is_empty() {
            detect_common_issue_prefix(&subdirs)
        } else {
            None
        };

        // Case A: Multi-disc or common issue prefix book
        if dp != root_dir && ((!part_subs.is_empty() && part_subs.len() == subdirs.len()) || common_issue_title.is_some()) {
            let target_subs = if !part_subs.is_empty() {
                part_subs
            } else {
                subdirs.clone()
            };
            let mut collected = Vec::new();

            let mut sorted_subs = target_subs.clone();
            sorted_subs.sort_by(|a, b| {
                let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
                let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
                natural_key(na).cmp(&natural_key(nb))
            });

            for sub in sorted_subs {
                claimed.insert(sub.clone());
                let mut sub_stack = vec![sub.clone()];
                while let Some(cur_s) = sub_stack.pop() {
                    claimed.insert(cur_s.clone());
                    if let Some(ch) = dir_subdirs.get(&cur_s) {
                        for d_child in ch {
                            sub_stack.push(d_child.clone());
                        }
                    }
                    if let Some(auds) = dir_audio.get(&cur_s) {
                        for (af, _sz, _mt) in auds {
                            if let Some(pf) = make_probed(af, &dp) {
                                collected.push(pf);
                            }
                        }
                    }
                }
            }

            if let Some(auds) = dir_audio.get(&dp) {
                for (af, _sz, _mt) in auds {
                    if let Some(pf) = make_probed(af, &dp) {
                        collected.push(pf);
                    }
                }
            }

            if !collected.is_empty() {
                let dp_str = dp.to_string_lossy().replace('\\', "/");
                if let Some(old) = cached_books.get(&dp_str) {
                    if old.tracks.len() == collected.len()
                        && old.tracks.iter().zip(collected.iter()).all(|(t, p)| {
                            t.file_name == p.rel_to_book && t.size_bytes == p.size_bytes && t.mtime_secs == p.mtime_secs
                        })
                    {
                        claimed.insert(dp.clone());
                        books.push(old.clone());
                        continue;
                    }
                }

                let override_t = common_issue_title.clone();
                let group_leaf = common_issue_title.is_some();
                if let Some(mut b) = build_book(&dp, root_dir, collected, false, override_t, group_leaf) {
                    b.cover_path = dir_covers.get(&dp).cloned().or_else(|| {
                        target_subs.iter().find_map(|s| dir_covers.get(s).cloned())
                    });
                    claimed.insert(dp.clone());
                    books.push(b);
                }
            }
            continue;
        }

        // Direct audio files in dp
        let direct = match dir_audio.get(&dp) {
            Some(a) if !a.is_empty() => a.clone(),
            _ => continue,
        };

        let mut direct_sorted = direct;
        direct_sorted.sort_by(|(a, _, _), (b, _, _)| {
            let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
            natural_key(na).cmp(&natural_key(nb))
        });

        let probed: Vec<ProbedFile> = direct_sorted
            .into_iter()
            .filter_map(|(af, _sz, _mt)| make_probed(&af, &dp))
            .collect();
        if probed.is_empty() {
            continue;
        }

        let dp_str = dp.to_string_lossy().replace('\\', "/");
        // Fast incremental check: if folder is an existing multi-track book and files didn't change
        if is_multi_track_book_folder(&probed, !subdirs.is_empty()) {
            if let Some(old) = cached_books.get(&dp_str) {
                if old.tracks.len() == probed.len()
                    && old.tracks.iter().zip(probed.iter()).all(|(t, p)| {
                        t.file_name == p.rel_to_book && t.size_bytes == p.size_bytes && t.mtime_secs == p.mtime_secs
                    })
                {
                    books.push(old.clone());
                    claimed.insert(dp);
                    continue;
                }
            }
            if let Some(mut b) = build_book(&dp, root_dir, probed, false, None, false) {
                b.cover_path = dir_covers.get(&dp).cloned();
                books.push(b);
            }
            claimed.insert(dp);
        } else {
            // Group by album tag if multiple tracks share it (even in root_dir or dirs with subdirs)
            let mut by_album: HashMap<String, Vec<ProbedFile>> = HashMap::new();
            let mut no_album: Vec<ProbedFile> = Vec::new();
            for pf in probed {
                if let Some(alb) = clean_tag_val(pf.album.clone()) {
                    by_album.entry(alb.trim().to_lowercase()).or_default().push(pf);
                } else {
                    no_album.push(pf);
                }
            }

            let shared_dir = (dp == root_dir) || !subdirs.is_empty();
            for (_alb, grp) in by_album {
                if grp.len() >= 2 {
                    if let Some(mut b) = build_book(&dp, root_dir, grp, false, None, false) {
                        if !shared_dir {
                            b.cover_path = dir_covers.get(&dp).cloned();
                        }
                        books.push(b);
                    }
                } else {
                    no_album.extend(grp);
                }
            }

            // Group tracks without album tag when filenames share a common title after leading track number
            static LEAD_NUM_RE: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?i)^(?:глава|chapter|part|часть|трек|track)?\s*(\d{1,4})[\s._\-–—]+(.+)$").unwrap()
            });
            let mut by_stem_base: HashMap<String, Vec<ProbedFile>> = HashMap::new();
            let mut leftovers: Vec<ProbedFile> = Vec::new();
            for pf in no_album {
                let stem = Path::new(&pf.file_name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                let (clean_s, _, _) = extract_brackets_meta(stem);
                if let Some(caps) = LEAD_NUM_RE.captures(clean_s.trim()) {
                    let num_val: u32 = caps.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
                    let base = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
                    if !(1900..=2099).contains(&num_val) && base.chars().count() >= 3 && !JUNK_TAG_RE.is_match(base) {
                        by_stem_base.entry(base.to_lowercase()).or_default().push(pf);
                        continue;
                    }
                }
                leftovers.push(pf);
            }

            for (_base, grp) in by_stem_base {
                if grp.len() >= 2 {
                    if let Some(mut b) = build_book(&dp, root_dir, grp, false, None, false) {
                        if !shared_dir {
                            b.cover_path = dir_covers.get(&dp).cloned();
                        }
                        books.push(b);
                    }
                } else {
                    leftovers.extend(grp);
                }
            }

            for pf in leftovers {
                let single_flag = shared_dir;
                let f_path_str = pf.path.to_string_lossy().replace('\\', "/");
                if let Some(old) = cached_books.get(&f_path_str) {
                    if old.tracks.len() == 1
                        && old.tracks.first().map(|t| (t.size_bytes, t.mtime_secs)) == Some((pf.size_bytes, pf.mtime_secs))
                    {
                        books.push(old.clone());
                        continue;
                    }
                }
                if let Some(mut b) = build_book(&dp, root_dir, vec![pf], single_flag, None, false) {
                    if !single_flag {
                        b.cover_path = dir_covers.get(&dp).cloned();
                    }
                    books.push(b);
                }
            }

            if subdirs.is_empty() {
                claimed.insert(dp);
            }
        }
    }

    books.sort_by(|a, b| {
        natural_key(&a.author)
            .cmp(&natural_key(&b.author))
            .then_with(|| natural_key(a.series.as_deref().unwrap_or("")).cmp(&natural_key(b.series.as_deref().unwrap_or(""))))
            .then_with(|| natural_key(a.series_index.as_deref().unwrap_or("")).cmp(&natural_key(b.series_index.as_deref().unwrap_or(""))))
            .then_with(|| natural_key(&a.title).cmp(&natural_key(&b.title)))
    });

    let out_files: Vec<CachedFileMeta> = meta_map.values().map(CachedFileMeta::from).collect();

    LibraryCache {
        version: LIBRARY_CACHE_VERSION,
        books,
        files: out_files,
    }
}
