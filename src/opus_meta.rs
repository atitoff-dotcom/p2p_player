use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use thiserror::Error;

use crate::storage::{ChapterEntry, SeekPoint};

#[derive(Debug, Error)]
pub enum OpusParseError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid Ogg/Opus header")]
    InvalidHeader,
    #[error("No OggS page found")]
    NoOggPage,
}

#[derive(Debug, Default, Clone)]
pub struct ParsedAudioMeta {
    pub title: Option<String>,
    pub album: Option<String>,
    pub author: Option<String>,
    pub narrator: Option<String>,
    pub series: Option<String>,
    pub tags: Vec<String>,
    pub duration_ms: u64,
    pub pre_skip: u16,
    pub chapters: Vec<ChapterEntry>,
}

/// Быстрый разбор заголовка OpusHead, тегов OpusTags (включая CHAPTERxxx)
/// и вычисление точной длительности по последней Ogg-странице в конце файла.
/// Правильное чтение первых двух логических Ogg-пакетов (OpusHead и полный склеенный OpusTags)
/// с учётом разбиения больших тегов (с обложками METADATA_BLOCK_PICTURE) на несколько OggS-страниц.
fn read_first_two_ogg_packets(file: &mut File) -> Result<(Vec<u8>, Vec<u8>), OpusParseError> {
    file.seek(SeekFrom::Start(0))?;
    let mut raw = Vec::with_capacity(131072);
    let mut chunk = vec![0u8; 65536];
    let mut pos = 0usize;

    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(2);
    let mut cur_packet: Vec<u8> = Vec::new();

    while packets.len() < 2 && raw.len() < 16 * 1024 * 1024 {
        while pos + 27 > raw.len() {
            let n = file.read(&mut raw_chunk_helper(&mut chunk))?;
            if n == 0 {
                return Err(OpusParseError::InvalidHeader);
            }
            raw.extend_from_slice(&chunk[..n]);
        }

        if &raw[pos..pos + 4] != b"OggS" || raw[pos + 4] != 0 {
            pos += 1;
            continue;
        }

        let seg_count = raw[pos + 26] as usize;
        while pos + 27 + seg_count > raw.len() {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                return Err(OpusParseError::InvalidHeader);
            }
            raw.extend_from_slice(&chunk[..n]);
        }

        let lacing = raw[pos + 27..pos + 27 + seg_count].to_vec();
        let body_len: usize = lacing.iter().map(|&b| b as usize).sum();
        while pos + 27 + seg_count + body_len > raw.len() {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                return Err(OpusParseError::InvalidHeader);
            }
            raw.extend_from_slice(&chunk[..n]);
        }

        let mut body_cursor = pos + 27 + seg_count;
        for &seg_len in &lacing {
            let sl = seg_len as usize;
            cur_packet.extend_from_slice(&raw[body_cursor..body_cursor + sl]);
            body_cursor += sl;
            if seg_len < 255 {
                packets.push(std::mem::take(&mut cur_packet));
                if packets.len() == 2 {
                    break;
                }
            }
        }
        pos = pos + 27 + seg_count + body_len;
    }

    if packets.len() < 2 {
        return Err(OpusParseError::InvalidHeader);
    }
    let tags_pkt = packets.pop().unwrap();
    let head_pkt = packets.pop().unwrap();
    Ok((head_pkt, tags_pkt))
}

#[inline]
fn raw_chunk_helper(buf: &mut [u8]) -> &mut [u8] {
    buf
}

pub fn parse_opus_file(path: &Path) -> Result<ParsedAudioMeta, OpusParseError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < 47 {
        return Err(OpusParseError::InvalidHeader);
    }

    let (head_pkt, tags_pkt) = read_first_two_ogg_packets(&mut file)?;
    let pre_skip = parse_opus_head(&head_pkt)?;
    let mut meta = parse_opus_tags(&tags_pkt);
    meta.pre_skip = pre_skip;

    // Прыгаем в конец файла (последние 64 КБ) для поиска финального granule_position
    let tail_size = file_len.min(65536);
    file.seek(SeekFrom::End(-(tail_size as i64)))?;
    let mut tail_buf = vec![0u8; tail_size as usize];
    file.read_exact(&mut tail_buf)?;

    let last_granule = find_last_granule_position(&tail_buf)?;
    let total_samples = last_granule.saturating_sub(pre_skip as u64);
    meta.duration_ms = (total_samples * 1000) / 48_000;

    Ok(meta)
}

fn parse_opus_head(buf: &[u8]) -> Result<u16, OpusParseError> {
    if buf.len() < 12 || !buf.starts_with(b"OpusHead") {
        return Err(OpusParseError::InvalidHeader);
    }
    Ok(u16::from_le_bytes([buf[10], buf[11]]))
}

fn parse_opus_tags(buf: &[u8]) -> ParsedAudioMeta {
    let mut meta = ParsedAudioMeta::default();
    if buf.len() < 16 || !buf.starts_with(b"OpusTags") {
        return meta;
    }

    let mut cursor = 8;
    let vendor_len = u32::from_le_bytes(buf[cursor..cursor + 4].try_into().unwrap()) as usize;
    cursor += 4 + vendor_len;

    if cursor + 4 > buf.len() {
        return meta;
    }
    let count = u32::from_le_bytes(buf[cursor..cursor + 4].try_into().unwrap()) as usize;
    cursor += 4;

    let mut chap_times: Vec<(String, u64)> = Vec::new();
    let mut chap_names: Vec<(String, String)> = Vec::new();

    for _ in 0..count.min(8192) {
        if cursor + 4 > buf.len() {
            break;
        }
        let len = u32::from_le_bytes(buf[cursor..cursor + 4].try_into().unwrap()) as usize;
        cursor += 4;
        if cursor + len > buf.len() {
            break;
        }
        if let Ok(tag) = std::str::from_utf8(&buf[cursor..cursor + len]) {
            if let Some((k, v)) = tag.split_once('=') {
                let key_up = k.to_ascii_uppercase();
                let val = v.trim().to_string();
                if key_up == "TITLE" && !val.is_empty() {
                    meta.title = Some(val);
                } else if (key_up == "ARTIST" || key_up == "AUTHOR") && !val.is_empty() {
                    meta.author = Some(val);
                } else if key_up == "ALBUM" && !val.is_empty() {
                    meta.album = Some(val);
                } else if key_up == "SERIES" && !val.is_empty() {
                    meta.series = Some(val);
                } else if (key_up == "PERFORMER" || key_up == "NARRATOR" || key_up == "READER" || key_up == "COMPOSER") && !val.is_empty() {
                    meta.narrator = Some(val);
                } else if (key_up == "GENRE" || key_up == "TAG") && !val.is_empty() {
                    for t in val.split([';', ',']) {
                        let ts = t.trim();
                        if !ts.is_empty() && !meta.tags.iter().any(|x| x.eq_ignore_ascii_case(ts)) {
                            meta.tags.push(ts.to_string());
                        }
                    }
                } else if let Some(rest) = key_up.strip_prefix("CHAPTER") {
                    if let Some(num) = rest.strip_suffix("NAME") {
                        chap_names.push((num.to_string(), val));
                    } else if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                        if let Some(ms) = parse_chapter_timestamp(&val) {
                            chap_times.push((rest.to_string(), ms));
                        }
                    }
                }
            }
        }
        cursor += len;
    }

    chap_times.sort_by(|a, b| a.0.cmp(&b.0));
    for (num, start_ms) in chap_times {
        let title = chap_names
            .iter()
            .find(|(n, _)| n == &num)
            .map(|(_, name)| name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Глава {}", num.trim_start_matches('0')));
        meta.chapters.push(ChapterEntry {
            title,
            start_ms,
            file_index: 0,
        });
    }

    meta
}

fn parse_chapter_timestamp(s: &str) -> Option<u64> {
    let mut parts = s.trim().split(':');
    let h: u64 = parts.next()?.parse().ok()?;
    let m: u64 = parts.next()?.parse().ok()?;
    let sec_str = parts.next()?;
    let (sec_part, ms_part) = sec_str.split_once('.').unwrap_or((sec_str, "0"));
    let sec: u64 = sec_part.parse().ok()?;
    let ms_digits = &ms_part[..ms_part.len().min(3)];
    let mut ms: u64 = ms_digits.parse().unwrap_or(0);
    if ms_digits.len() == 1 { ms *= 100; }
    else if ms_digits.len() == 2 { ms *= 10; }
    Some((h * 3600 + m * 60 + sec) * 1000 + ms)
}

fn find_last_granule_position(buf: &[u8]) -> Result<u64, OpusParseError> {
    if buf.len() < 27 {
        return Err(OpusParseError::NoOggPage);
    }
    let mut i = buf.len() - 27;
    loop {
        if &buf[i..i + 4] == b"OggS" && buf[i + 4] == 0 {
            let granule = u64::from_le_bytes(buf[i + 6..i + 14].try_into().unwrap());
            // u64::MAX (-1) означает страницу без завершенного пакета
            if granule != u64::MAX && granule > 0 {
                return Ok(granule);
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    Err(OpusParseError::NoOggPage)
}

/// Строит разреженный индекс (например, 64 опорные точки на файл) для мгновенной перемотки
/// в гигантских Opus-файлах через точечные seek + чтение 8 КБ без сканирования всего файла.
pub fn build_sparse_seek_index(path: &Path, points: usize) -> Result<Vec<SeekPoint>, OpusParseError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < 65536 || points == 0 {
        return Ok(Vec::new());
    }

    let mut index = Vec::with_capacity(points);
    let step = file_len / (points as u64 + 1);
    let mut probe = vec![0u8; 8192];

    for k in 1..=points {
        let approx_offset = step * (k as u64);
        if file.seek(SeekFrom::Start(approx_offset)).is_err() {
            break;
        }
        let n = file.read(&mut probe)?;
        if n < 27 {
            break;
        }
        if let Some(rel) = find_subslice(&probe[..n], b"OggS") {
            if rel + 14 <= n && probe[rel + 4] == 0 {
                let granule = u64::from_le_bytes(probe[rel + 6..rel + 14].try_into().unwrap());
                if granule != u64::MAX && granule > 0 {
                    index.push(SeekPoint {
                        granule_pos: granule,
                        byte_offset: approx_offset + rel as u64,
                    });
                }
            }
        }
    }

    index.dedup_by_key(|p| p.granule_pos);
    Ok(index)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Извлекает обложку книги: сначала из тегов первого аудиофайла (OpusTags / ID3 / MP4),
/// а если в тегах нет — из корня папки книги (cover/folder/front или любое изображение).
pub fn extract_book_cover_bytes(book: &crate::storage::BookEntry) -> Option<Vec<u8>> {
    let dir = Path::new(&book.dir_path);
    let is_single_file = dir.is_file();
    if let Some(first_track) = book.tracks.first() {
        let track_path = if is_single_file {
            dir.to_path_buf()
        } else {
            dir.join(&first_track.file_name)
        };
        if let Some(bytes) = extract_embedded_cover(&track_path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    if let Some(cp) = &book.cover_path {
        if let Ok(bytes) = std::fs::read(cp) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    if is_single_file {
        dir.parent().and_then(find_root_cover_bytes)
    } else {
        find_root_cover_bytes(dir)
    }
}

fn extract_embedded_cover(track_path: &Path) -> Option<Vec<u8>> {
    let ext = track_path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext == "opus" || ext == "ogg" {
        if let Some(bytes) = extract_opus_cover(track_path) {
            return Some(bytes);
        }
    }
    extract_symphonia_cover(track_path)
}

fn extract_opus_cover(path: &Path) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let (_head, tags) = read_first_two_ogg_packets(&mut file).ok()?;
    if tags.len() < 16 || !tags.starts_with(b"OpusTags") {
        return None;
    }
    let mut cursor = 8;
    let vendor_len = u32::from_le_bytes(tags.get(cursor..cursor + 4)?.try_into().ok()?) as usize;
    cursor += 4 + vendor_len;
    let count = u32::from_le_bytes(tags.get(cursor..cursor + 4)?.try_into().ok()?) as usize;
    cursor += 4;

    for _ in 0..count.min(8192) {
        let len = u32::from_le_bytes(tags.get(cursor..cursor + 4)?.try_into().ok()?) as usize;
        cursor += 4;
        let field = tags.get(cursor..cursor + len)?;
        cursor += len;
        if let Some(eq) = field.iter().position(|&b| b == b'=') {
            if field[..eq].eq_ignore_ascii_case(b"METADATA_BLOCK_PICTURE") {
                let raw = decode_base64(&field[eq + 1..])?;
                return parse_flac_picture_block(&raw);
            }
        }
    }
    None
}

fn parse_flac_picture_block(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 32 {
        return None;
    }
    let mut c = 4; // pic_type
    let mime_len = u32::from_be_bytes(raw.get(c..c + 4)?.try_into().ok()?) as usize;
    c += 4 + mime_len;
    let desc_len = u32::from_be_bytes(raw.get(c..c + 4)?.try_into().ok()?) as usize;
    c += 4 + desc_len + 16; // width, height, depth, colors
    let data_len = u32::from_be_bytes(raw.get(c..c + 4)?.try_into().ok()?) as usize;
    c += 4;
    raw.get(c..c + data_len).map(|s| s.to_vec())
}

fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn extract_symphonia_cover(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mss = symphonia::core::io::MediaSourceStream::new(Box::new(file), Default::default());
    let mut probed = symphonia::default::get_probe()
        .format(&Default::default(), mss, &Default::default(), &Default::default())
        .ok()?;
    if let Some(rev) = probed.format.metadata().current() {
        if let Some(vis) = rev.visuals().first() {
            if !vis.data.is_empty() {
                return Some(vis.data.to_vec());
            }
        }
    }
    if let Some(meta) = probed.metadata.get() {
        if let Some(rev) = meta.current() {
            if let Some(vis) = rev.visuals().first() {
                if !vis.data.is_empty() {
                    return Some(vis.data.to_vec());
                }
            }
        }
    }
    None
}

fn find_root_cover_bytes(dir: &Path) -> Option<Vec<u8>> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut candidates: Vec<(u8, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        let prio = if matches!(stem.as_str(), "cover" | "folder" | "front" | "album" | "poster") {
            0
        } else if stem.contains("cover") || stem.contains("front") || stem.contains("облож") {
            1
        } else {
            2
        };
        candidates.push((prio, path));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path) in candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}
