use bytemuck::{Pod, Zeroable};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use memchr::memmem;
use memmap2::Mmap;
use rkyv::{Archive, Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub const MAGIC_CATALOG: &[u8; 8] = b"ABIDX\x04\x00\x00";
pub const MAGIC_DELTA: &[u8; 8] = b"ABDLT\x04\x00\x00";
pub const MAGIC_STORE: &[u8; 8] = b"ABSTR\x04\x00\x00";
pub const CATALOG_DICT: &[u8] = include_bytes!("../../tools/db/keys/catalog.dict");
pub const HEADER_LEN: usize = 128;
pub const DEFAULT_PUBLISHER_PUBKEY_HEX: &str =
    "f52da618bf33258de11332271c06097a1faf0cda1feb9dd8d1d354237692c971";

pub const NONE_PERSON: u32 = u32::MAX;
pub const MULTI_FLAG: u32 = 0x8000_0000;
pub const MAX_MULTI_COUNT: usize = 126;

#[inline]
pub fn pack_person_ref(ids: &[u32], links_buf: &mut Vec<u32>) -> u32 {
    match ids.len() {
        0 => NONE_PERSON,
        1 => ids[0] & !MULTI_FLAG,
        _ => {
            let count = ids.len().min(MAX_MULTI_COUNT);
            let offset = links_buf.len();
            debug_assert!(offset <= 0x00FF_FFFF);
            links_buf.extend_from_slice(&ids[..count]);
            MULTI_FLAG | ((count as u32) << 24) | ((offset as u32) & 0x00FF_FFFF)
        }
    }
}

#[inline]
pub fn unpack_person_ref<'a>(val: u32, links: &'a [u32], single_buf: &'a mut [u32; 1]) -> &'a [u32] {
    if val == NONE_PERSON {
        &[]
    } else if (val & MULTI_FLAG) == 0 {
        single_buf[0] = val;
        &single_buf[..]
    } else {
        let count = ((val >> 24) & 0x7F) as usize;
        let offset = (val & 0x00FF_FFFF) as usize;
        links.get(offset..offset + count).unwrap_or(&[])
    }
}

#[inline]
pub fn person_ref_contains(val: u32, links: &[u32], target_id: u32) -> bool {
    if val == NONE_PERSON {
        false
    } else if (val & MULTI_FLAG) == 0 {
        val == target_id
    } else {
        let count = ((val >> 24) & 0x7F) as usize;
        let offset = (val & 0x00FF_FFFF) as usize;
        links.get(offset..offset + count).map(|s| s.contains(&target_id)).unwrap_or(false)
    }
}

pub fn format_person_list(ids: &[u32], table: &[String], empty_fallback: &str) -> String {
    if ids.is_empty() {
        return empty_fallback.to_string();
    }
    let mut out = String::new();
    for &id in ids {
        if let Some(name) = table.get(id as usize) {
            if !name.is_empty() {
                if !out.is_empty() {
                    out.push_str(", ");
                }
                out.push_str(name);
            }
        }
    }
    if out.is_empty() {
        empty_fallback.to_string()
    } else {
        out
    }
}

#[derive(Error, Debug)]
pub enum CatalogError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid package header or magic")]
    InvalidFormat,
    #[error("CRC32 checksum mismatch")]
    ChecksumMismatch,
    #[error("Invalid Ed25519 public key or signature")]
    SignatureInvalid,
    #[error("Untrusted publisher key")]
    UntrustedPublisher,
    #[error("Archive validation failed: {0}")]
    ArchiveCorrupt(String),
    #[error("Delta sequence mismatch: expected {expected}, got {actual}")]
    SequenceMismatch { expected: u64, actual: u64 },
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct BookRecord {
    pub size_bytes: u64,
    pub id: u32,
    pub author_id: u32,
    pub reader_id: u32,
    pub duration_sec: u32,
    pub title_offset: u32,
    pub desc_offset: u32,
    pub info_hash: [u8; 20],
    pub forum_id: u16,
    pub bitrate_codec: u16,
    pub seeders: u16,
    pub title_len: u16,
    pub desc_len: u16,
    pub year_offset: u8,
    pub rating: u8,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct StoreMeta {
    pub magic: [u8; 8],
    pub last_seq: u64,
    pub updated_at: u64,
    pub book_count: u32,
    pub author_count: u32,
    pub reader_count: u32,
    pub forum_count: u32,
    pub titles_bytes: u64,
    pub search_bytes: u64,
    pub desc_bytes: u64,
    pub author_links_count: u32,
    pub reader_links_count: u32,
}

const _: () = assert!(std::mem::size_of::<BookRecord>() == 64);
const _: () = assert!(std::mem::size_of::<StoreMeta>() == 72);

impl BookRecord {
    #[inline]
    pub fn pack_bitrate_codec(bitrate_kbps: u16, codec: u8) -> u16 {
        (bitrate_kbps & 0x0FFF) | (((codec as u16) & 0x0F) << 12)
    }
    #[inline]
    pub fn bitrate_kbps(&self) -> u16 { self.bitrate_codec & 0x0FFF }
    #[inline]
    pub fn codec(&self) -> u8 { ((self.bitrate_codec >> 12) & 0x0F) as u8 }
    #[inline]
    pub fn year(&self) -> u16 { if self.year_offset == 0 { 0 } else { 1900 + self.year_offset as u16 } }
    #[inline]
    pub fn is_deleted(&self) -> bool { self.seeders == 0 }
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
#[rkyv(bytecheck())]
pub struct NetBookItem {
    pub id: u32,
    pub info_hash: [u8; 20],
    pub title: String,
    pub author_ids: Vec<u32>,
    pub reader_ids: Vec<u32>,
    pub forum_id: u16,
    pub year: u16,
    pub duration_sec: u32,
    pub size_bytes: u64,
    pub codec: u8,
    pub bitrate_kbps: u16,
    pub seeders: u16,
    pub rating: u8,
    pub description: Vec<u8>,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
#[rkyv(bytecheck())]
pub struct CatalogSnapshot {
    pub seq: u64,
    pub created_at: u64,
    pub authors: Vec<String>,
    pub readers: Vec<String>,
    pub forums: Vec<String>,
    pub books: Vec<NetBookItem>,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
#[rkyv(bytecheck())]
pub struct DeltaPackage {
    pub base_seq: u64,
    pub target_seq: u64,
    pub from_id: u32,
    pub to_id: u32,
    pub authors: Vec<String>,
    pub readers: Vec<String>,
    pub forums: Vec<String>,
    pub added_books: Vec<NetBookItem>,
    pub updated_stats: Vec<(u32, u16, u8)>,
    pub removed_ids: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct CatalogBookView {
    pub index: u32,
    pub id: u32,
    pub info_hash: [u8; 20],
    pub info_hash_hex: String,
    pub title: String,
    pub author: String,
    pub author_ids: Vec<u32>,
    pub reader: String,
    pub reader_ids: Vec<u32>,
    pub forum: String,
    pub forum_id: u16,
    pub year: u16,
    pub duration_sec: u32,
    pub size_bytes: u64,
    pub codec: u8,
    pub bitrate_kbps: u16,
    pub seeders: u16,
    pub rating: u8,
    pub description: String,
}

pub fn default_publisher_pubkey() -> Option<[u8; 32]> {
    hex::decode(DEFAULT_PUBLISHER_PUBKEY_HEX).ok()?.try_into().ok()
}

pub fn codec_label(code: u8) -> &'static str {
    match code {
        1 => "Opus",
        2 => "M4B/AAC",
        3 => "MP3",
        4 => "FLAC",
        _ => "Other",
    }
}

pub fn format_catalog_duration(sec: u32) -> String {
    if sec == 0 { return "—".to_string(); }
    let h = sec / 3600;
    let m = (sec % 3600) / 60;
    if h > 0 { format!("{}ч {:02}м", h, m) } else { format!("{}м", m) }
}

pub fn format_catalog_size(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} ГБ", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.0} МБ", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.0} КБ", bytes as f64 / 1024.0)
    }
}

pub fn normalize_search_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'Ё' | 'ё' => out.push('е'),
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

pub fn generate_magnet(info_hash: &[u8; 20], title: &str) -> String {
    let hex_hash = hex::encode(info_hash);
    let mut enc = String::with_capacity(title.len() * 2);
    for b in title.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { enc.push(b as char); }
        else if b == b' ' { enc.push('+'); }
        else { enc.push_str(&format!("%{:02X}", b)); }
    }
    const TRACKERS: &[&str] = &[
        "http://bt.t-ru.org/ann",
        "http://bt2.t-ru.org/ann",
        "http://bt3.t-ru.org/ann",
        "http://bt4.t-ru.org/ann",
        "http://retracker.local/announce",
        "udp://tracker.opentrackr.org:1337/announce",
        "udp://open.stealth.si:80/announce",
        "udp://tracker.torrent.eu.org:451/announce",
        "udp://tracker.openbittorrent.com:6969/announce",
        "udp://exodus.desync.com:6969/announce",
        "https://tracker.tamersunion.org:443/announce",
        "https://tracker.gbitt.info:443/announce",
    ];
    let mut url = format!("magnet:?xt=urn:btih:{}&dn={}", hex_hash, enc);
    for tr in TRACKERS {
        url.push_str("&tr=");
        for b in tr.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { url.push(b as char); }
            else { url.push_str(&format!("%{:02X}", b)); }
        }
    }
    url
}

pub fn verify_signed_packet<'a>(
    raw: &'a [u8],
    expected_magic: &[u8; 8],
    expected_pubkey: Option<&[u8; 32]>,
) -> Result<(u64, u64, u32, [u8; 32], &'a [u8]), CatalogError> {
    if raw.len() < HEADER_LEN || &raw[0..8] != expected_magic {
        return Err(CatalogError::InvalidFormat);
    }
    let seq = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let created_at = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let record_count = u32::from_le_bytes(raw[24..28].try_into().unwrap());
    let expected_crc = u32::from_le_bytes(raw[28..32].try_into().unwrap());
    let pk_bytes: [u8; 32] = raw[32..64].try_into().unwrap();
    let sig_bytes: [u8; 64] = raw[64..128].try_into().unwrap();
    let payload = &raw[HEADER_LEN..];

    if crc32fast::hash(payload) != expected_crc {
        return Err(CatalogError::ChecksumMismatch);
    }
    let vk = VerifyingKey::from_bytes(&pk_bytes).map_err(|_| CatalogError::SignatureInvalid)?;
    if let Some(exp) = expected_pubkey {
        if exp != &pk_bytes {
            return Err(CatalogError::UntrustedPublisher);
        }
    }
    vk.verify(&raw[0..64], &Signature::from_bytes(&sig_bytes))
        .map_err(|_| CatalogError::SignatureInvalid)?;
    Ok((seq, created_at, record_count, pk_bytes, payload))
}

fn write_str_table(dir: &Path, name: &str, items: &[String]) -> Result<(), CatalogError> {
    let mut bin = Vec::new();
    let mut offsets: Vec<u32> = Vec::with_capacity(items.len() + 1);
    offsets.push(0);
    for s in items {
        bin.extend_from_slice(s.as_bytes());
        offsets.push(bin.len() as u32);
    }
    fs::write(dir.join(format!("{}.bin", name)), &bin)?;
    fs::write(dir.join(format!("{}.idx", name)), bytemuck::cast_slice(&offsets))?;
    Ok(())
}

fn read_str_table(dir: &Path, name: &str, count: usize) -> Result<Vec<String>, CatalogError> {
    if count == 0 { return Ok(Vec::new()); }
    let bin = fs::read(dir.join(format!("{}.bin", name)))?;
    let idx_bytes = fs::read(dir.join(format!("{}.idx", name)))?;
    let offsets: &[u32] = bytemuck::cast_slice(&idx_bytes);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let s = *offsets.get(i).ok_or(CatalogError::InvalidFormat)? as usize;
        let e = *offsets.get(i + 1).ok_or(CatalogError::InvalidFormat)? as usize;
        out.push(String::from_utf8_lossy(&bin[s..e]).into_owned());
    }
    Ok(out)
}

fn append_str_table(dir: &Path, name: &str, new_items: &[String]) -> Result<(), CatalogError> {
    if new_items.is_empty() { return Ok(()); }
    let mut bin_file = OpenOptions::new().create(true).append(true).open(dir.join(format!("{}.bin", name)))?;
    let idx_path = dir.join(format!("{}.idx", name));
    let mut idx_bytes = if idx_path.exists() { fs::read(&idx_path)? } else { vec![0, 0, 0, 0] };
    let mut cur_len = bin_file.metadata()?.len() as u32;
    let mut new_offsets: Vec<u32> = Vec::with_capacity(new_items.len());
    for s in new_items {
        bin_file.write_all(s.as_bytes())?;
        cur_len += s.len() as u32;
        new_offsets.push(cur_len);
    }
    bin_file.sync_all()?;
    idx_bytes.extend_from_slice(bytemuck::cast_slice(&new_offsets));
    fs::write(&idx_path, &idx_bytes)?;
    Ok(())
}

pub fn rebuild_rank_file(dir: &Path, records: &[BookRecord]) -> Result<(), CatalogError> {
    let mut indices: Vec<u32> = (0..records.len() as u32)
        .filter(|&i| !records[i as usize].is_deleted())
        .collect();
    indices.sort_by(|&a, &b| {
        let ra = &records[a as usize];
        let rb = &records[b as usize];
        rb.rating.cmp(&ra.rating)
            .then_with(|| rb.seeders.cmp(&ra.seeders))
            .then_with(|| rb.id.cmp(&ra.id))
    });
    let tmp = dir.join("rank.tmp");
    fs::write(&tmp, bytemuck::cast_slice(&indices))?;
    fs::rename(&tmp, dir.join("rank.bin"))?;
    Ok(())
}

pub fn recover_store(dir: &Path) -> Result<Option<StoreMeta>, CatalogError> {
    let meta_path = dir.join("meta.bin");
    if !meta_path.exists() { return Ok(None); }
    let raw = fs::read(&meta_path)?;
    if raw.len() != std::mem::size_of::<StoreMeta>() || &raw[0..8] != MAGIC_STORE {
        return Err(CatalogError::InvalidFormat);
    }
    let meta: StoreMeta = *bytemuck::from_bytes(&raw);
    let trim = |name: &str, len: u64| -> Result<(), CatalogError> {
        let p = dir.join(name);
        if p.exists() {
            let f = OpenOptions::new().write(true).open(&p)?;
            if f.metadata()?.len() > len { f.set_len(len)?; }
        }
        Ok(())
    };
    trim("books.bin", meta.book_count as u64 * 64)?;
    trim("titles.bin", meta.titles_bytes)?;
    trim("search.bin", meta.search_bytes)?;
    trim("desc.bin", meta.desc_bytes)?;
    trim("search.idx", (meta.book_count as u64 + 1) * 4)?;
    trim("authors.idx", (meta.author_count as u64 + 1) * 4)?;
    trim("readers.idx", (meta.reader_count as u64 + 1) * 4)?;
    trim("forums.idx", (meta.forum_count as u64 + 1) * 4)?;
    trim("book_authors.bin", meta.author_links_count as u64 * 4)?;
    trim("book_readers.bin", meta.reader_links_count as u64 * 4)?;
    Ok(Some(meta))
}

pub fn import_snapshot_to_store(dir: &Path, snap: &CatalogSnapshot) -> Result<StoreMeta, CatalogError> {
    fs::create_dir_all(dir)?;
    write_str_table(dir, "authors", &snap.authors)?;
    write_str_table(dir, "readers", &snap.readers)?;
    write_str_table(dir, "forums", &snap.forums)?;

    let mut books_buf: Vec<BookRecord> = Vec::with_capacity(snap.books.len());
    let mut titles_buf: Vec<u8> = Vec::new();
    let mut desc_buf: Vec<u8> = Vec::new();
    let mut search_buf: Vec<u8> = Vec::new();
    let mut search_idx: Vec<u32> = Vec::with_capacity(snap.books.len() + 1);
    let mut author_links: Vec<u32> = Vec::new();
    let mut reader_links: Vec<u32> = Vec::new();
    search_idx.push(0);

    for item in &snap.books {
        let title_offset = titles_buf.len() as u32;
        let tbytes = item.title.as_bytes();
        let title_len = tbytes.len().min(u16::MAX as usize) as u16;
        titles_buf.extend_from_slice(&tbytes[..title_len as usize]);

        let desc_offset = desc_buf.len() as u32;
        let desc_len = item.description.len().min(u16::MAX as usize) as u16;
        desc_buf.extend_from_slice(&item.description[..desc_len as usize]);

        let astr = format_person_list(&item.author_ids, &snap.authors, "");
        let rstr = format_person_list(&item.reader_ids, &snap.readers, "");
        let sline = normalize_search_text(&format!("{}\t{}\t{}\0", astr, item.title, rstr));
        search_buf.extend_from_slice(sline.as_bytes());
        search_idx.push(search_buf.len() as u32);

        let author_ref = pack_person_ref(&item.author_ids, &mut author_links);
        let reader_ref = pack_person_ref(&item.reader_ids, &mut reader_links);

        books_buf.push(BookRecord {
            size_bytes: item.size_bytes,
            id: item.id,
            author_id: author_ref,
            reader_id: reader_ref,
            duration_sec: item.duration_sec,
            title_offset,
            desc_offset,
            info_hash: item.info_hash,
            forum_id: item.forum_id,
            bitrate_codec: BookRecord::pack_bitrate_codec(item.bitrate_kbps, item.codec),
            seeders: item.seeders,
            title_len,
            desc_len,
            year_offset: if item.year > 1900 { (item.year - 1900).min(255) as u8 } else { 0 },
            rating: item.rating,
        });
    }

    fs::write(dir.join("books.bin"), bytemuck::cast_slice(&books_buf))?;
    fs::write(dir.join("titles.bin"), &titles_buf)?;
    fs::write(dir.join("desc.bin"), &desc_buf)?;
    fs::write(dir.join("search.bin"), &search_buf)?;
    fs::write(dir.join("search.idx"), bytemuck::cast_slice(&search_idx))?;
    fs::write(dir.join("book_authors.bin"), bytemuck::cast_slice(&author_links))?;
    fs::write(dir.join("book_readers.bin"), bytemuck::cast_slice(&reader_links))?;
    rebuild_rank_file(dir, &books_buf)?;

    let meta = StoreMeta {
        magic: *MAGIC_STORE,
        last_seq: snap.seq,
        updated_at: snap.created_at,
        book_count: books_buf.len() as u32,
        author_count: snap.authors.len() as u32,
        reader_count: snap.readers.len() as u32,
        forum_count: snap.forums.len() as u32,
        titles_bytes: titles_buf.len() as u64,
        search_bytes: search_buf.len() as u64,
        desc_bytes: desc_buf.len() as u64,
        author_links_count: author_links.len() as u32,
        reader_links_count: reader_links.len() as u32,
    };
    let tmp = dir.join("meta.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytemuck::bytes_of(&meta))?;
        f.sync_all()?;
    }
    fs::rename(&tmp, dir.join("meta.bin"))?;
    Ok(meta)
}

pub struct MappedCatalog {
    books_mmap: Option<Mmap>,
    titles_mmap: Option<Mmap>,
    search_mmap: Option<Mmap>,
    search_idx_mmap: Option<Mmap>,
    rank_mmap: Option<Mmap>,
    author_links_mmap: Option<Mmap>,
    reader_links_mmap: Option<Mmap>,
    authors: Vec<String>,
    readers: Vec<String>,
    forums: Vec<String>,
    desc_path: PathBuf,
    pub store_dir: PathBuf,
    pub created_at: u64,
    pub book_count: u32,
    pub last_seq: u64,
    pub publisher_pubkey: [u8; 32],
    pub source_path: PathBuf,
}

fn map_if_nonempty(path: &Path) -> Result<Option<Mmap>, CatalogError> {
    if !path.exists() { return Ok(None); }
    let f = File::open(path)?;
    if f.metadata()?.len() == 0 { return Ok(None); }
    Ok(Some(unsafe { Mmap::map(&f)? }))
}

impl MappedCatalog {
    pub fn open_store(store_dir: &Path, source_path: PathBuf, publisher_pubkey: [u8; 32]) -> Result<Self, CatalogError> {
        let meta = recover_store(store_dir)?.ok_or(CatalogError::InvalidFormat)?;
        Ok(Self {
            books_mmap: map_if_nonempty(&store_dir.join("books.bin"))?,
            titles_mmap: map_if_nonempty(&store_dir.join("titles.bin"))?,
            search_mmap: map_if_nonempty(&store_dir.join("search.bin"))?,
            search_idx_mmap: map_if_nonempty(&store_dir.join("search.idx"))?,
            rank_mmap: map_if_nonempty(&store_dir.join("rank.bin"))?,
            author_links_mmap: map_if_nonempty(&store_dir.join("book_authors.bin"))?,
            reader_links_mmap: map_if_nonempty(&store_dir.join("book_readers.bin"))?,
            authors: read_str_table(store_dir, "authors", meta.author_count as usize)?,
            readers: read_str_table(store_dir, "readers", meta.reader_count as usize)?,
            forums: read_str_table(store_dir, "forums", meta.forum_count as usize)?,
            desc_path: store_dir.join("desc.bin"),
            store_dir: store_dir.to_path_buf(),
            created_at: meta.updated_at,
            book_count: meta.book_count,
            last_seq: meta.last_seq,
            publisher_pubkey,
            source_path,
        })
    }

    #[inline]
    fn books(&self) -> &[BookRecord] {
        self.books_mmap.as_deref().map(bytemuck::cast_slice).unwrap_or(&[])
    }
    #[inline]
    fn rank(&self) -> &[u32] {
        self.rank_mmap.as_deref().map(bytemuck::cast_slice).unwrap_or(&[])
    }
    #[inline]
    fn search_offsets(&self) -> &[u32] {
        self.search_idx_mmap.as_deref().map(bytemuck::cast_slice).unwrap_or(&[])
    }
    #[inline]
    fn author_links(&self) -> &[u32] {
        self.author_links_mmap.as_deref().map(bytemuck::cast_slice).unwrap_or(&[])
    }
    #[inline]
    fn reader_links(&self) -> &[u32] {
        self.reader_links_mmap.as_deref().map(bytemuck::cast_slice).unwrap_or(&[])
    }

    pub fn authors_list(&self) -> &[String] { &self.authors }
    pub fn readers_list(&self) -> &[String] { &self.readers }
    pub fn forums_list(&self) -> &[String] { &self.forums }

    pub fn len(&self) -> usize { self.rank().len() }
    pub fn is_empty(&self) -> bool { self.rank().is_empty() }

    pub fn get_book_description(&self, rank_pos: u32) -> String {
        let Some(&idx) = self.rank().get(rank_pos as usize) else { return String::new(); };
        let Some(rec) = self.books().get(idx as usize) else { return String::new(); };
        if rec.desc_len == 0 { return String::new(); }
        let Ok(mut f) = File::open(&self.desc_path) else { return String::new(); };
        let mut buf = vec![0u8; rec.desc_len as usize];
        if f.seek(SeekFrom::Start(rec.desc_offset as u64)).is_err() || f.read_exact(&mut buf).is_err() {
            return String::new();
        }
        zstd::bulk::Decompressor::with_dictionary(CATALOG_DICT)
            .and_then(|mut d| d.decompress(&buf, 4096))
            .ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
    }

    pub fn get_book(&self, rank_pos: u32) -> Option<CatalogBookView> {
        let &idx = self.rank().get(rank_pos as usize)?;
        let rec = self.books().get(idx as usize)?;
        let title = match &self.titles_mmap {
            Some(m) => {
                let s = rec.title_offset as usize;
                let e = s + rec.title_len as usize;
                std::str::from_utf8(m.get(s..e).unwrap_or(&[])).unwrap_or("").to_string()
            }
            None => String::new(),
        };
        let mut abuf = [0u32; 1];
        let aids = unpack_person_ref(rec.author_id, self.author_links(), &mut abuf);
        let author = format_person_list(aids, &self.authors, "Неизвестный автор");
        let mut rbuf = [0u32; 1];
        let rids = unpack_person_ref(rec.reader_id, self.reader_links(), &mut rbuf);
        let reader = format_person_list(rids, &self.readers, "");
        let forum = self.forums.get(rec.forum_id as usize).cloned().unwrap_or_default();
        Some(CatalogBookView {
            index: rank_pos, id: rec.id, info_hash: rec.info_hash, info_hash_hex: hex::encode(rec.info_hash),
            title, author, author_ids: aids.to_vec(), reader, reader_ids: rids.to_vec(), forum, forum_id: rec.forum_id,
            year: rec.year(), duration_sec: rec.duration_sec, size_bytes: rec.size_bytes,
            codec: rec.codec(), bitrate_kbps: rec.bitrate_kbps(), seeders: rec.seeders, rating: rec.rating,
            description: self.get_book_description(rank_pos),
        })
    }

    pub fn search(&self, query: &str, codec_filter: u8, min_seeders: u16) -> Vec<u32> {
        let norm = normalize_search_text(query);
        let terms: Vec<&str> = norm.split_whitespace().filter(|t| !t.is_empty()).collect();
        let finders: Vec<memmem::Finder<'_>> = terms.iter().map(|t| memmem::Finder::new(t.as_bytes())).collect();
        let blob: &[u8] = self.search_mmap.as_deref().unwrap_or(&[]);
        let offsets = self.search_offsets();
        let books = self.books();
        let mut results = Vec::new();
        for (rank_pos, &idx) in self.rank().iter().enumerate() {
            let Some(rec) = books.get(idx as usize) else { continue };
            if rec.is_deleted() { continue; }
            if codec_filter != 0 && rec.codec() != codec_filter { continue; }
            if min_seeders > 0 && rec.seeders < min_seeders { continue; }
            if !finders.is_empty() {
                let i = idx as usize;
                let start = offsets.get(i).copied().unwrap_or(0) as usize;
                let end = offsets.get(i + 1).copied().unwrap_or(0) as usize;
                if start >= end || end > blob.len() { continue; }
                let hay = &blob[start..end];
                if !finders.iter().all(|f| f.find(hay).is_some()) { continue; }
            }
            results.push(rank_pos as u32);
        }
        results
    }

    pub fn search_by_author_id(&self, author_id: u32, codec_filter: u8, min_seeders: u16) -> Vec<u32> {
        let books = self.books();
        let alinks = self.author_links();
        let mut results = Vec::new();
        for (rank_pos, &idx) in self.rank().iter().enumerate() {
            let Some(rec) = books.get(idx as usize) else { continue };
            if rec.is_deleted() { continue; }
            if codec_filter != 0 && rec.codec() != codec_filter { continue; }
            if min_seeders > 0 && rec.seeders < min_seeders { continue; }
            if person_ref_contains(rec.author_id, alinks, author_id) {
                results.push(rank_pos as u32);
            }
        }
        results
    }

    pub fn search_by_reader_id(&self, reader_id: u32, codec_filter: u8, min_seeders: u16) -> Vec<u32> {
        let books = self.books();
        let rlinks = self.reader_links();
        let mut results = Vec::new();
        for (rank_pos, &idx) in self.rank().iter().enumerate() {
            let Some(rec) = books.get(idx as usize) else { continue };
            if rec.is_deleted() { continue; }
            if codec_filter != 0 && rec.codec() != codec_filter { continue; }
            if min_seeders > 0 && rec.seeders < min_seeders { continue; }
            if person_ref_contains(rec.reader_id, rlinks, reader_id) {
                results.push(rank_pos as u32);
            }
        }
        results
    }

    pub fn search_by_forum_id(&self, forum_id: u16, codec_filter: u8, min_seeders: u16) -> Vec<u32> {
        let books = self.books();
        let mut results = Vec::new();
        for (rank_pos, &idx) in self.rank().iter().enumerate() {
            let Some(rec) = books.get(idx as usize) else { continue };
            if rec.is_deleted() { continue; }
            if codec_filter != 0 && rec.codec() != codec_filter { continue; }
            if min_seeders > 0 && rec.seeders < min_seeders { continue; }
            if rec.forum_id == forum_id {
                results.push(rank_pos as u32);
            }
        }
        results
    }
}

fn file_stamp(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    Some(format!("{}:{}", meta.len(), mtime))
}

pub fn load_catalog_from_source(source_path: &Path, cache_dir: &Path, expected_pubkey: Option<&[u8; 32]>) -> Result<MappedCatalog, CatalogError> {
    fs::create_dir_all(cache_dir)?;
    let store_dir = cache_dir.join("catalog_store");
    let stamp_file = cache_dir.join("catalog_store.stamp");
    let pk_default = expected_pubkey.copied().or_else(default_publisher_pubkey).unwrap_or([0u8; 32]);
    if source_path.is_dir() && source_path.join("meta.bin").exists() {
        return MappedCatalog::open_store(source_path, source_path.to_path_buf(), pk_default);
    }
    let cur_stamp = file_stamp(source_path).unwrap_or_default();
    if store_dir.join("meta.bin").exists() {
        if let Ok(saved) = fs::read_to_string(&stamp_file) {
            if saved.trim() == cur_stamp {
                if let Ok(mapped) = MappedCatalog::open_store(&store_dir, source_path.to_path_buf(), pk_default) {
                    return Ok(mapped);
                }
            }
        }
    }
    let raw = fs::read(source_path)?;
    let unpacked = if raw.len() >= 4 && raw[0..4] == [0x28, 0xB5, 0x2F, 0xFD] { zstd::stream::decode_all(&raw[..])? } else { raw };
    let (_, _, _, pk_bytes, payload) = verify_signed_packet(&unpacked, MAGIC_CATALOG, expected_pubkey)?;
    let snap: CatalogSnapshot = rkyv::from_bytes::<CatalogSnapshot, rkyv::rancor::Error>(payload).map_err(|e| CatalogError::ArchiveCorrupt(e.to_string()))?;
    import_snapshot_to_store(&store_dir, &snap)?;
    let _ = fs::write(&stamp_file, &cur_stamp);
    MappedCatalog::open_store(&store_dir, source_path.to_path_buf(), pk_bytes)
}

pub fn apply_delta_from_source(delta_path: &Path, cache_dir: &Path, expected_pubkey: Option<&[u8; 32]>) -> Result<MappedCatalog, CatalogError> {
    let store_dir = cache_dir.join("catalog_store");
    let raw = fs::read(delta_path)?;
    let unpacked = if raw.len() >= 4 && raw[0..4] == [0x28, 0xB5, 0x2F, 0xFD] { zstd::stream::decode_all(&raw[..])? } else { raw };
    let (_, _, _, pk_bytes, payload) = verify_signed_packet(&unpacked, MAGIC_DELTA, expected_pubkey)?;
    let delta: DeltaPackage = rkyv::from_bytes::<DeltaPackage, rkyv::rancor::Error>(payload).map_err(|e| CatalogError::ArchiveCorrupt(e.to_string()))?;
    apply_delta_to_store(&store_dir, &delta)?;
    MappedCatalog::open_store(&store_dir, delta_path.to_path_buf(), pk_bytes)
}

pub fn find_default_catalog_file(extra_dirs: &[PathBuf]) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(env_path) = std::env::var("AUDIOBOOK_CATALOG") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    for dir in extra_dirs {
        candidates.push(dir.join("catalog.abidx.zst"));
        candidates.push(dir.join("catalog.abidx"));
        candidates.push(dir.join("catalog_store"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("catalog.abidx.zst"));
            candidates.push(parent.join("catalog.abidx"));
            candidates.push(parent.join("catalog_store"));
        }
    }
    candidates.extend([
        PathBuf::from("catalog.abidx.zst"),
        PathBuf::from("catalog.abidx"),
        PathBuf::from("catalog_store"),
        PathBuf::from("/storage/emulated/0/Audiobooks/catalog.abidx.zst"),
        PathBuf::from("/storage/emulated/0/Download/catalog.abidx.zst"),
        PathBuf::from("tools/db/catalog.abidx.zst"),
        PathBuf::from("tools/db/catalog_store"),
    ]);
    candidates.into_iter().find(|p| p.is_file() || (p.is_dir() && p.join("meta.bin").exists()))
}

pub fn apply_delta_to_store(dir: &Path, delta: &DeltaPackage) -> Result<StoreMeta, CatalogError> {
    let mut meta = recover_store(dir)?.ok_or(CatalogError::InvalidFormat)?;
    if delta.base_seq != meta.last_seq {
        return Err(CatalogError::SequenceMismatch { expected: meta.last_seq, actual: delta.base_seq });
    }
    let mut authors = read_str_table(dir, "authors", meta.author_count as usize)?;
    let mut readers = read_str_table(dir, "readers", meta.reader_count as usize)?;
    let mut forums = read_str_table(dir, "forums", meta.forum_count as usize)?;
    let mut author_map: HashMap<String, u32> = authors.iter().enumerate().map(|(i, s)| (s.clone(), i as u32)).collect();
    let mut reader_map: HashMap<String, u32> = readers.iter().enumerate().map(|(i, s)| (s.clone(), i as u32)).collect();
    let mut forum_map: HashMap<String, u16> = forums.iter().enumerate().map(|(i, s)| (s.clone(), i as u16)).collect();

    let mut new_authors = Vec::new();
    let author_remap: Vec<u32> = delta.authors.iter().map(|s| {
        if let Some(&id) = author_map.get(s) { id } else {
            let id = authors.len() as u32; authors.push(s.clone()); new_authors.push(s.clone()); author_map.insert(s.clone(), id); id
        }
    }).collect();
    let mut new_readers = Vec::new();
    let reader_remap: Vec<u32> = delta.readers.iter().map(|s| {
        if let Some(&id) = reader_map.get(s) { id } else {
            let id = readers.len() as u32; readers.push(s.clone()); new_readers.push(s.clone()); reader_map.insert(s.clone(), id); id
        }
    }).collect();
    let mut new_forums = Vec::new();
    let forum_remap: Vec<u16> = delta.forums.iter().map(|s| {
        if let Some(&id) = forum_map.get(s) { id } else {
            let id = forums.len() as u16; forums.push(s.clone()); new_forums.push(s.clone()); forum_map.insert(s.clone(), id); id
        }
    }).collect();

    append_str_table(dir, "authors", &new_authors)?;
    append_str_table(dir, "readers", &new_readers)?;
    append_str_table(dir, "forums", &new_forums)?;

    let mut books_file = OpenOptions::new().read(true).write(true).open(dir.join("books.bin"))?;
    let mut books_raw = Vec::new();
    books_file.read_to_end(&mut books_raw)?;
    let mut records: Vec<BookRecord> = bytemuck::cast_slice(&books_raw).to_vec();
    let id_to_idx: HashMap<u32, usize> = records.iter().enumerate().map(|(i, r)| (r.id, i)).collect();

    for &(book_id, new_seeders, new_rating) in &delta.updated_stats {
        if let Some(&idx) = id_to_idx.get(&book_id) {
            records[idx].seeders = new_seeders;
            records[idx].rating = new_rating;
            books_file.seek(SeekFrom::Start((idx as u64) * 64))?;
            books_file.write_all(bytemuck::bytes_of(&records[idx]))?;
        }
    }
    for &rem_id in &delta.removed_ids {
        if let Some(&idx) = id_to_idx.get(&rem_id) {
            records[idx].seeders = 0; records[idx].rating = 0;
            books_file.seek(SeekFrom::Start((idx as u64) * 64))?;
            books_file.write_all(bytemuck::bytes_of(&records[idx]))?;
        }
    }

    let mut titles_file = OpenOptions::new().append(true).open(dir.join("titles.bin"))?;
    let mut desc_file = OpenOptions::new().append(true).open(dir.join("desc.bin"))?;
    let mut search_file = OpenOptions::new().append(true).open(dir.join("search.bin"))?;
    let mut author_links_file = OpenOptions::new().create(true).append(true).open(dir.join("book_authors.bin"))?;
    let mut reader_links_file = OpenOptions::new().create(true).append(true).open(dir.join("book_readers.bin"))?;
    let mut search_idx_bytes = fs::read(dir.join("search.idx"))?;
    let mut new_search_offsets: Vec<u32> = Vec::with_capacity(delta.added_books.len());
    let mut new_records: Vec<BookRecord> = Vec::with_capacity(delta.added_books.len());
    let mut new_author_links: Vec<u32> = Vec::new();
    let mut new_reader_links: Vec<u32> = Vec::new();
    let base_al = meta.author_links_count as usize;
    let base_rl = meta.reader_links_count as usize;
    let (mut cur_t, mut cur_d, mut cur_s) = (meta.titles_bytes as u32, meta.desc_bytes as u32, meta.search_bytes as u32);

    for item in &delta.added_books {
        let mapped_a: Vec<u32> = item.author_ids.iter()
            .filter_map(|&id| author_remap.get(id as usize).copied())
            .collect();
        let mapped_r: Vec<u32> = item.reader_ids.iter()
            .filter_map(|&id| reader_remap.get(id as usize).copied())
            .collect();
        let fid = if item.forum_id == u16::MAX { u16::MAX } else { *forum_remap.get(item.forum_id as usize).unwrap_or(&u16::MAX) };

        let author_ref = match mapped_a.len() {
            0 => NONE_PERSON,
            1 => mapped_a[0] & !MULTI_FLAG,
            _ => {
                let count = mapped_a.len().min(MAX_MULTI_COUNT);
                let offset = base_al + new_author_links.len();
                new_author_links.extend_from_slice(&mapped_a[..count]);
                MULTI_FLAG | ((count as u32) << 24) | ((offset as u32) & 0x00FF_FFFF)
            }
        };
        let reader_ref = match mapped_r.len() {
            0 => NONE_PERSON,
            1 => mapped_r[0] & !MULTI_FLAG,
            _ => {
                let count = mapped_r.len().min(MAX_MULTI_COUNT);
                let offset = base_rl + new_reader_links.len();
                new_reader_links.extend_from_slice(&mapped_r[..count]);
                MULTI_FLAG | ((count as u32) << 24) | ((offset as u32) & 0x00FF_FFFF)
            }
        };

        let tb = item.title.as_bytes();
        let tl = tb.len().min(u16::MAX as usize) as u16;
        titles_file.write_all(&tb[..tl as usize])?;
        let toff = cur_t; cur_t += tl as u32;
        let dl = item.description.len().min(u16::MAX as usize) as u16;
        desc_file.write_all(&item.description[..dl as usize])?;
        let doff = cur_d; cur_d += dl as u32;
        let astr = format_person_list(&mapped_a, &authors, "");
        let rstr = format_person_list(&mapped_r, &readers, "");
        let sline = normalize_search_text(&format!("{}\t{}\t{}\0", astr, item.title, rstr));
        search_file.write_all(sline.as_bytes())?;
        cur_s += sline.len() as u32;
        new_search_offsets.push(cur_s);
        let rec = BookRecord {
            size_bytes: item.size_bytes, id: item.id, author_id: author_ref, reader_id: reader_ref, duration_sec: item.duration_sec,
            title_offset: toff, desc_offset: doff, info_hash: item.info_hash, forum_id: fid, year_offset: if item.year > 1900 { (item.year - 1900).min(255) as u8 } else { 0 },
            bitrate_codec: BookRecord::pack_bitrate_codec(item.bitrate_kbps, item.codec), seeders: item.seeders,
            title_len: tl, desc_len: dl, rating: item.rating,
        };
        new_records.push(rec); records.push(rec);
    }
    if !new_records.is_empty() {
        books_file.seek(SeekFrom::End(0))?;
        books_file.write_all(bytemuck::cast_slice(&new_records))?;
    }
    if !new_author_links.is_empty() {
        author_links_file.write_all(bytemuck::cast_slice(&new_author_links))?;
    }
    if !new_reader_links.is_empty() {
        reader_links_file.write_all(bytemuck::cast_slice(&new_reader_links))?;
    }
    books_file.sync_all()?; titles_file.sync_all()?; desc_file.sync_all()?; search_file.sync_all()?;
    author_links_file.sync_all()?; reader_links_file.sync_all()?;
    if !new_search_offsets.is_empty() {
        search_idx_bytes.extend_from_slice(bytemuck::cast_slice(&new_search_offsets));
        fs::write(dir.join("search.idx"), &search_idx_bytes)?;
    }
    rebuild_rank_file(dir, &records)?;
    meta.last_seq = delta.target_seq;
    meta.updated_at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    meta.book_count = records.len() as u32;
    meta.author_count = authors.len() as u32;
    meta.reader_count = readers.len() as u32;
    meta.forum_count = forums.len() as u32;
    meta.titles_bytes = cur_t as u64;
    meta.search_bytes = cur_s as u64;
    meta.desc_bytes = cur_d as u64;
    meta.author_links_count = (base_al + new_author_links.len()) as u32;
    meta.reader_links_count = (base_rl + new_reader_links.len()) as u32;
    let tmp = dir.join("meta.tmp");
    { let mut f = File::create(&tmp)?; f.write_all(bytemuck::bytes_of(&meta))?; f.sync_all()?; }
    fs::rename(&tmp, dir.join("meta.bin"))?;
    Ok(meta)
}


pub struct AbidxBuilder {
    authors: Vec<String>,
    author_map: HashMap<String, u32>,
    readers: Vec<String>,
    reader_map: HashMap<String, u32>,
    forums: Vec<String>,
    forum_map: HashMap<String, u16>,
    books: Vec<NetBookItem>,
}

impl Default for AbidxBuilder { fn default() -> Self { Self::new() } }

impl AbidxBuilder {
    pub fn new() -> Self {
        Self {
            authors: Vec::new(), author_map: HashMap::new(),
            readers: Vec::new(), reader_map: HashMap::new(),
            forums: Vec::new(), forum_map: HashMap::new(),
            books: Vec::new(),
        }
    }
    fn intern_u32(map: &mut HashMap<String, u32>, vec: &mut Vec<String>, val: &str) -> u32 {
        let t = val.trim();
        if t.is_empty() { return u32::MAX; }
        if let Some(&id) = map.get(t) { return id; }
        let id = vec.len() as u32; vec.push(t.to_string()); map.insert(t.to_string(), id); id
    }
    fn intern_u16(map: &mut HashMap<String, u16>, vec: &mut Vec<String>, val: &str) -> u16 {
        let t = val.trim();
        if t.is_empty() { return u16::MAX; }
        if let Some(&id) = map.get(t) { return id; }
        let id = vec.len() as u16; vec.push(t.to_string()); map.insert(t.to_string(), id); id
    }
    #[allow(clippy::too_many_arguments)]
    pub fn add_book(&mut self, id: u32, info_hash: [u8; 20], title: &str, author: &str, reader: &str, forum: &str, year: u16, duration_sec: u32, size_bytes: u64, codec: u8, bitrate_kbps: u16, seeders: u16, rating: u8) {
        let a = if author.trim().is_empty() { Vec::new() } else { vec![author] };
        let r = if reader.trim().is_empty() { Vec::new() } else { vec![reader] };
        self.add_book_multi(id, info_hash, title, &a, &r, forum, year, duration_sec, size_bytes, codec, bitrate_kbps, seeders, rating);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn add_book_multi(&mut self, id: u32, info_hash: [u8; 20], title: &str, authors: &[&str], readers: &[&str], forum: &str, year: u16, duration_sec: u32, size_bytes: u64, codec: u8, bitrate_kbps: u16, seeders: u16, rating: u8) {
        let author_ids: Vec<u32> = authors.iter()
            .map(|a| Self::intern_u32(&mut self.author_map, &mut self.authors, a))
            .filter(|&id| id != u32::MAX)
            .collect();
        let reader_ids: Vec<u32> = readers.iter()
            .map(|r| Self::intern_u32(&mut self.reader_map, &mut self.readers, r))
            .filter(|&id| id != u32::MAX)
            .collect();
        let forum_id = Self::intern_u16(&mut self.forum_map, &mut self.forums, forum);
        self.books.push(NetBookItem {
            id, info_hash, title: title.trim().to_string(), author_ids, reader_ids, forum_id, year,
            duration_sec, size_bytes, codec, bitrate_kbps, seeders, rating, description: Vec::new(),
        });
    }
    pub fn build(self) -> CatalogSnapshot {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        CatalogSnapshot { seq: now / 21600, created_at: now, authors: self.authors, readers: self.readers, forums: self.forums, books: self.books }
    }
}

pub fn pack_and_sign_abidx(snap: &CatalogSnapshot, signing_key: &ed25519_dalek::SigningKey, zstd_level: i32) -> Result<Vec<u8>, CatalogError> {
    use ed25519_dalek::Signer;
    let payload = rkyv::to_bytes::<rkyv::rancor::Error>(snap).map_err(|e| CatalogError::ArchiveCorrupt(e.to_string()))?;
    let crc = crc32fast::hash(&payload);
    let pk = signing_key.verifying_key().to_bytes();
    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(MAGIC_CATALOG);
    header[8..16].copy_from_slice(&snap.seq.to_le_bytes());
    header[16..24].copy_from_slice(&snap.created_at.to_le_bytes());
    header[24..28].copy_from_slice(&(snap.books.len() as u32).to_le_bytes());
    header[28..32].copy_from_slice(&crc.to_le_bytes());
    header[32..64].copy_from_slice(&pk);
    let sig = signing_key.sign(&header[0..64]);
    header[64..128].copy_from_slice(&sig.to_bytes());
    let mut raw = Vec::with_capacity(HEADER_LEN + payload.len());
    raw.extend_from_slice(&header);
    raw.extend_from_slice(&payload);
    Ok(zstd::bulk::compress(&raw, zstd_level)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use rand::rngs::OsRng;

    #[test]
    fn test_v4_multi_author_reader_and_id_search() {
        let mut b = AbidxBuilder::new();
        b.add_book_multi(
            1, [1u8; 20], "Понедельник начинается в субботу",
            &["Стругацкий Аркадий", "Стругацкий Борис"],
            &["Чонишвили Сергей", "Клюквин Александр"],
            "Фантастика", 1965, 36000, 100_000_000, 1, 64, 15, 90,
        );
        b.add_book(
            2, [2u8; 20], "Трудно быть богом",
            "Стругацкий Аркадий", "Клюквин Александр",
            "Фантастика", 1964, 30000, 90_000_000, 3, 128, 10, 85,
        );
        b.add_book_multi(
            3, [3u8; 20], "Без автора",
            &[], &[], "Разное", 2020, 1000, 10_000_000, 1, 48, 5, 50,
        );

        let snap = b.build();
        let sk = SigningKey::generate(&mut OsRng);
        let pk = sk.verifying_key().to_bytes();
        let pkt = pack_and_sign_abidx(&snap, &sk, 3).unwrap();

        let dir = std::env::temp_dir().join(format!("abidx_v4_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zst = dir.join("test.abidx.zst");
        fs::write(&zst, &pkt).unwrap();

        let cat = load_catalog_from_source(&zst, &dir, Some(&pk)).unwrap();
        assert_eq!(cat.len(), 3);

        // Highest rated book is id=1 (rating 90)
        let b1 = cat.get_book(0).unwrap();
        assert_eq!(b1.id, 1);
        assert_eq!(b1.author, "Стругацкий Аркадий, Стругацкий Борис");
        assert_eq!(b1.author_ids.len(), 2);
        assert_eq!(b1.reader, "Чонишвили Сергей, Клюквин Александр");
        assert_eq!(b1.reader_ids.len(), 2);

        // Book without author/reader
        let b3 = cat.get_book(2).unwrap();
        assert_eq!(b3.id, 3);
        assert_eq!(b3.author, "Неизвестный автор");
        assert!(b3.author_ids.is_empty());
        assert_eq!(b3.reader, "");
        assert!(b3.reader_ids.is_empty());

        // Search by second co-author (Борис) finds only book 1
        let boris_id = b1.author_ids[1];
        assert_eq!(cat.search_by_author_id(boris_id, 0, 1).len(), 1);
        // Search by first co-author (Аркадий) finds both book 1 and book 2
        let arkady_id = b1.author_ids[0];
        assert_eq!(cat.search_by_author_id(arkady_id, 0, 1).len(), 2);
        // Search by co-reader (Клюквин) finds both book 1 and book 2
        let kl_id = b1.reader_ids[1];
        assert_eq!(cat.search_by_reader_id(kl_id, 0, 1).len(), 2);
        // SIMD text search finds co-author
        assert_eq!(cat.search("борис понедельник", 0, 1).len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}


