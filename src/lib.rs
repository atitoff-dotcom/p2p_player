pub mod android_media;
pub mod audio;
pub mod catalog;
pub mod covers;
pub mod drivers;
pub mod loudnorm;
pub mod net_probe;
pub mod opus_meta;
pub mod p2p;
pub mod p2p_engine;
pub mod scanner;
pub mod storage;
pub mod timestretch;
use crate::audio::{AudioCmd, AudioEngine};
use crate::catalog::{
    codec_label, default_publisher_pubkey, find_default_catalog_file, format_catalog_duration,
    format_catalog_size, load_catalog_from_source, normalize_search_text, MappedCatalog,
};
use crate::p2p::{P2pItemState, P2pManager};
use std::sync::Arc;
use crate::scanner::scan_library_dir;
use crate::storage::{book_rel_key, load_config, load_library, load_library_progress, progress_file_path, resolve_book_resume, save_config, save_library, AppConfig, BookEntry, BookProgress};
use slint::{Model, ModelNotify, ModelRc, ModelTracker, SharedString, Timer, TimerMode, VecModel};
use std::any::Any;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

slint::include_modules!();

fn format_hms(ms: u64) -> String {
    let total_sec = ms / 1000;
    let h = total_sec / 3600;
    let m = (total_sec % 3600) / 60;
    let s = total_sec % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

fn format_hm(ms: u64) -> String {
    let total_min = ms / 60_000;
    let h = total_min / 60;
    let m = total_min % 60;
    format!("{}ч {:02}м", h, m)
}
fn format_hm_colon(ms: u64) -> String {
    let total_min = ms / 60_000;
    let h = total_min / 60;
    let m = total_min % 60;
    format!("{}:{:02}", h, m)
}
fn format_ms_short(ms: u64) -> String {
    let total_sec = ms / 1000;
    let h = total_sec / 3600;
    let m = (total_sec % 3600) / 60;
    let s = total_sec % 60;
    if h > 0 { format!("{}:{:02}:{:02}", h, m, s) } else { format!("{:02}:{:02}", m, s) }
}
fn chapter_bounds(b: &BookEntry, pos: u64) -> (usize, u64, u64) {
    if b.chapters.is_empty() { return (0, 0, b.total_duration_ms); }
    let idx = b.chapters.iter().rposition(|ch| pos >= ch.start_ms).unwrap_or(0);
    let start = b.chapters[idx].start_ms;
    let end = b.chapters.get(idx + 1).map(|c| c.start_ms).unwrap_or(b.total_duration_ms);
    (idx, start, end.max(start))
}
fn scale_ms_by_speed(ms: u64, speed: f32) -> u64 {
    let spd = if speed > 0.1 { speed as f64 } else { 1.0 };
    ((ms as f64) / spd).round() as u64
}

fn sync_progress_ui(u: &AppWindow, b: &BookEntry, pos: u64) {
    let spd = u.get_playback_speed();
    let tot = b.total_duration_ms;
    let scaled_pos = scale_ms_by_speed(pos, spd);
    let scaled_tot = scale_ms_by_speed(tot, spd);
    u.set_elapsed_text(SharedString::from(format_hm_colon(scaled_pos)));
    u.set_total_text(SharedString::from(format_hm_colon(scaled_tot)));
    let pct = if tot > 0 { ((pos.min(tot) as f64 / tot as f64) * 100.0).round() as u32 } else { 0 };
    let rem = tot.saturating_sub(pos);
    let scaled_rem = scale_ms_by_speed(rem, spd);
    u.set_book_stats_text(SharedString::from(format!("{}% · ост. {}", pct, format_hm(scaled_rem))));
    if tot > 0 { u.set_progress((pos as f32 / tot as f32).clamp(0.0, 1.0)); }
    let (ch_idx, cs, ce) = chapter_bounds(b, pos);
    u.set_active_chapter_index(ch_idx as i32);
    let cdur = ce.saturating_sub(cs);
    let cel = pos.saturating_sub(cs).min(cdur);
    u.set_chapter_elapsed_text(SharedString::from(format_ms_short(scale_ms_by_speed(cel, spd))));
    u.set_chapter_total_text(SharedString::from(format_ms_short(scale_ms_by_speed(cdur, spd))));
    u.set_chapter_progress(if cdur > 0 { (cel as f32 / cdur as f32).clamp(0.0, 1.0) } else { 0.0 });
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum BookStatusKind { New, Listening, Finished }

fn classify_book(b: &BookEntry, entry: Option<&BookProgress>) -> (BookStatusKind, f32, u64) {
    match entry {
        Some(e) if e.finished => (BookStatusKind::Finished, 1.0, e.updated_at),
        Some(e) if e.position_ms > 0 && b.total_duration_ms > 0 => {
            let ratio = (e.position_ms as f32 / b.total_duration_ms as f32).clamp(0.0, 0.99);
            (BookStatusKind::Listening, ratio, e.updated_at)
        }
        _ => (BookStatusKind::New, 0.0, 0),
    }
}

fn set_player_book_cover(ui: &AppWindow, book: Option<&BookEntry>) {
    if let Some(img) = book.and_then(|b| crate::covers::load_slint_cover(b, 280)) {
        ui.set_current_book_cover(img);
        ui.set_current_book_has_cover(true);
    } else {
        ui.set_current_book_cover(slint::Image::default());
        ui.set_current_book_has_cover(false);
    }
}

fn book_group_folder(root_dir: &Path, b: &BookEntry) -> Option<String> {
    let root_norm = root_dir.to_string_lossy().replace('\\', "/");
    let root_trimmed = root_norm.trim_end_matches('/');
    let dir_norm = b.dir_path.replace('\\', "/");
    let rel = dir_norm
        .strip_prefix(root_trimmed)
        .map(|s| s.trim_start_matches('/'))
        .unwrap_or("");
    let mut parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    if parts.first().map(|p| p.eq_ignore_ascii_case("P2P_Downloads")).unwrap_or(false) {
        parts.remove(0);
    }
    if parts.len() >= 2 {
        Some(parts[0].to_string())
    } else {
        None
    }
}

fn format_ru_books_count(n: usize) -> String {
    let m100 = n % 100;
    let m10 = n % 10;
    let word = if (11..=14).contains(&m100) {
        "книг"
    } else if m10 == 1 {
        "книга"
    } else if (2..=4).contains(&m10) {
        "книги"
    } else {
        "книг"
    };
    format!("{} {}", n, word)
}

enum LibraryRow {
    Book { book_idx: u32, indent: i32 },
    Group {
        key: String,
        title: String,
        author: String,
        meta_text: String,
        cover_book_idx: u32,
        expanded: bool,
    },
}

struct LazyBookModel {
    books: RefCell<Vec<BookEntry>>,
    books_dir: RefCell<PathBuf>,
    progress_map: RefCell<std::collections::HashMap<String, BookProgress>>,
    rows: RefCell<Vec<LibraryRow>>,
    expanded_groups: RefCell<std::collections::HashSet<String>>,
    last_query: RefCell<String>,
    subtab: RefCell<i32>,
    cover_cache: RefCell<crate::covers::CoverCache>,
    notify: ModelNotify,
}

impl LazyBookModel {
    fn new(books: Vec<BookEntry>, dir: PathBuf) -> Self {
        let prog = load_library_progress(&dir);
        let m = Self {
            books: RefCell::new(books),
            books_dir: RefCell::new(dir),
            progress_map: RefCell::new(prog.books.into_iter().collect()),
            rows: RefCell::new(Vec::new()),
            expanded_groups: RefCell::new(std::collections::HashSet::new()),
            last_query: RefCell::new(String::new()),
            subtab: RefCell::new(0),
            cover_cache: RefCell::new(crate::covers::CoverCache::new()),
            notify: ModelNotify::default(),
        };
        m.rebuild_filtered();
        m
    }
    fn reload_progress(&self, dir: &Path) -> (i32, i32, i32) {
        *self.books_dir.borrow_mut() = dir.to_path_buf();
        *self.progress_map.borrow_mut() = load_library_progress(dir).books.into_iter().collect();
        self.rebuild_filtered()
    }
    fn reload(&self, books: Vec<BookEntry>, dir: &Path) -> (i32, i32, i32) {
        self.cover_cache.borrow_mut().clear();
        *self.books.borrow_mut() = books;
        self.reload_progress(dir)
    }
    fn find_book(&self, book_id: i32) -> Option<BookEntry> {
        self.books.borrow().iter().find(|b| b.id as i32 == book_id).cloned()
    }
    fn apply_filter(&self, query: &str) -> (i32, i32, i32) {
        *self.last_query.borrow_mut() = query.to_string();
        self.rebuild_filtered()
    }
    fn set_subtab(&self, tab: i32) -> (i32, i32, i32) {
        *self.subtab.borrow_mut() = tab;
        self.rebuild_filtered()
    }
    fn toggle_group(&self, key: &str) {
        {
            let mut exp = self.expanded_groups.borrow_mut();
            if !exp.remove(key) {
                exp.insert(key.to_string());
            }
        }
        let _ = self.rebuild_filtered();
    }
    fn rebuild_filtered(&self) -> (i32, i32, i32) {
        let books = self.books.borrow();
        let dir = self.books_dir.borrow();
        let pmap = self.progress_map.borrow();
        let norm_q = normalize_search_text(&self.last_query.borrow());
        let terms: Vec<&str> = norm_q.split_whitespace().filter(|t| !t.is_empty()).collect();
        let tab = *self.subtab.borrow();
        let (mut c_new, mut c_lis, mut c_fin) = (0i32, 0i32, 0i32);
        for b in books.iter() {
            match classify_book(b, pmap.get(&book_rel_key(&dir, b))).0 {
                BookStatusKind::New => c_new += 1,
                BookStatusKind::Listening => c_lis += 1,
                BookStatusKind::Finished => c_fin += 1,
            }
        }
        let target_kind = match tab { 1 => BookStatusKind::Listening, 2 => BookStatusKind::Finished, _ => BookStatusKind::New };
        let mut matched: Vec<(u32, u64, Option<String>)> = Vec::new();
        for (idx, b) in books.iter().enumerate() {
            let (kind, _, upd) = classify_book(b, pmap.get(&book_rel_key(&dir, b)));
            if kind != target_kind { continue; }
            let grp = book_group_folder(&dir, b);
            if !terms.is_empty() {
                let hay = normalize_search_text(&format!(
                    "{} {} {} {} {}",
                    b.title,
                    b.author,
                    b.narrator,
                    b.series.as_deref().unwrap_or(""),
                    grp.as_deref().unwrap_or("")
                ));
                if !terms.iter().all(|t| hay.contains(t)) { continue; }
            }
            matched.push((idx as u32, upd, grp));
        }
        if target_kind != BookStatusKind::New { matched.sort_by(|a, b| b.1.cmp(&a.1)); }

        let mut group_members: std::collections::HashMap<String, Vec<u32>> = std::collections::HashMap::new();
        for (idx, _, grp) in &matched {
            if let Some(ref gk) = grp {
                group_members.entry(gk.clone()).or_default().push(*idx);
            }
        }

        let expanded_set = self.expanded_groups.borrow();
        let mut emitted_groups: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out_rows: Vec<LibraryRow> = Vec::with_capacity(matched.len());

        for (idx, _, grp) in matched {
            if let Some(gk) = grp {
                if let Some(members) = group_members.get(&gk) {
                    if members.len() >= 2 {
                        if emitted_groups.insert(gk.clone()) {
                            let is_expanded = !terms.is_empty() || expanded_set.contains(&gk);
                            let mut total_dur_ms = 0u64;
                            let mut total_bytes = 0u64;
                            let mut first_author: Option<&str> = None;
                            let mut same_author = true;
                            let mut cover_idx = members[0];
                            let mut found_cover = false;
                            for &mi in members {
                                if let Some(mb) = books.get(mi as usize) {
                                    let mkey = book_rel_key(&dir, mb);
                                    let mspd = pmap.get(&mkey).map(|e| e.speed).filter(|&sp| sp > 0.1).unwrap_or(1.0);
                                    total_dur_ms += scale_ms_by_speed(mb.total_duration_ms, mspd);
                                    total_bytes += mb.tracks.iter().map(|t| t.size_bytes).sum::<u64>();
                                    if !found_cover && mb.cover_path.is_some() {
                                        cover_idx = mi;
                                        found_cover = true;
                                    }
                                    if !mb.author.is_empty() && mb.author != "Неизвестный автор" {
                                        match first_author {
                                            None => first_author = Some(mb.author.as_str()),
                                            Some(fa) if fa != mb.author => same_author = false,
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            let group_author = if same_author {
                                first_author.unwrap_or("Сборник").to_string()
                            } else {
                                "Сборник (несколько авторов)".to_string()
                            };
                            let total_mb = (total_bytes / (1024 * 1024)).max(1);
                            let meta_text = format!(
                                "{} • {} • {} МБ",
                                format_ru_books_count(members.len()),
                                format_hm(total_dur_ms),
                                total_mb
                            );
                            out_rows.push(LibraryRow::Group {
                                key: gk.clone(),
                                title: gk,
                                author: group_author,
                                meta_text,
                                cover_book_idx: cover_idx,
                                expanded: is_expanded,
                            });
                            if is_expanded {
                                for &mi in members {
                                    out_rows.push(LibraryRow::Book { book_idx: mi, indent: 1 });
                                }
                            }
                        }
                        continue;
                    }
                }
            }
            out_rows.push(LibraryRow::Book { book_idx: idx, indent: 0 });
        }

        *self.rows.borrow_mut() = out_rows;
        self.notify.reset();
        (c_new, c_lis, c_fin)
    }
}

impl Model for LazyBookModel {
    type Data = UiBookItem;
    fn row_count(&self) -> usize { self.rows.borrow().len() }
    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let rows = self.rows.borrow();
        let item = rows.get(row)?;
        let books = self.books.borrow();
        match item {
            LibraryRow::Group { key, title, author, meta_text, cover_book_idx, expanded } => {
                let thumb = books.get(*cover_book_idx as usize).and_then(|b| self.cover_cache.borrow_mut().get_thumb(b));
                let has_cover = thumb.is_some();
                let cover = thumb.unwrap_or_default();
                Some(UiBookItem {
                    id: -1,
                    title: SharedString::from(title.as_str()),
                    author: SharedString::from(author.as_str()),
                    narrator: SharedString::default(),
                    meta_text: SharedString::from(meta_text.as_str()),
                    progress: 0.0,
                    status_text: SharedString::default(),
                    is_finished: false,
                    cover,
                    has_cover,
                    is_group: true,
                    group_key: SharedString::from(key.as_str()),
                    is_expanded: *expanded,
                    indent_level: 0,
                })
            }
            LibraryRow::Book { book_idx, indent } => {
                let dir = self.books_dir.borrow();
                let pmap = self.progress_map.borrow();
                let b = books.get(*book_idx as usize)?;
                let key = book_rel_key(&dir, b);
                let (kind, prog_ratio, _) = classify_book(b, pmap.get(&key));
                let (status_text, is_finished) = match kind {
                    BookStatusKind::Finished => ("Прослушано".to_string(), true),
                    BookStatusKind::Listening => (format!("{}%", (prog_ratio * 100.0).round() as i32), false),
                    BookStatusKind::New => (String::new(), false),
                };
                let size_mb = (b.tracks.iter().map(|t| t.size_bytes).sum::<u64>() / (1024 * 1024)).max(1);
                let card_spd = pmap.get(&key).map(|e| e.speed).filter(|&sp| sp > 0.1).unwrap_or(1.0);
                let meta = format!("{} • {} МБ • Гл: {}", format_hm(scale_ms_by_speed(b.total_duration_ms, card_spd)), size_mb, b.chapters.len());
                let thumb = self.cover_cache.borrow_mut().get_thumb(b);
                let has_cover = thumb.is_some();
                let cover = thumb.unwrap_or_default();
                Some(UiBookItem {
                    id: b.id as i32,
                    title: SharedString::from(&b.title),
                    author: SharedString::from(&b.author),
                    narrator: SharedString::from(&b.narrator),
                    meta_text: SharedString::from(meta),
                    progress: prog_ratio,
                    status_text: SharedString::from(status_text),
                    is_finished,
                    cover,
                    has_cover,
                    is_group: false,
                    group_key: SharedString::default(),
                    is_expanded: false,
                    indent_level: *indent,
                })
            }
        }
    }
    fn model_tracker(&self) -> &dyn ModelTracker { &self.notify }
    fn as_any(&self) -> &dyn Any { self }
}

fn format_p2p_ui_state(st: Option<&crate::p2p::TorrentStatusInfo>) -> (i32, f32, String, &'static str) {
    match st {
        None => (0, 0.0, String::new(), "Скачать"),
        Some(st) => match st.state {
            P2pItemState::Queued => (1, 0.0, "В очереди...".to_string(), "Пауза"),
            P2pItemState::ResolvingMetadata => (1, 0.0, "Получение метаданных...".to_string(), "Пауза"),
            P2pItemState::Checking => (1, st.progress, "Проверка файлов...".to_string(), "Пауза"),
            P2pItemState::Downloading => {
                if st.peers_connected == 0 && st.download_speed_bps == 0 {
                    let msg = if st.peers_connecting > 0 {
                        format!("Подключение к пирам ({})...", st.peers_connecting)
                    } else if st.peers_seen > 0 {
                        format!("Поиск рабочих пиров (найдено {})...", st.peers_seen)
                    } else {
                        "Поиск пиров...".to_string()
                    };
                    return (1, st.progress, msg, "Пауза");
                }
                let pct = (st.progress * 100.0).round() as i32;
                let spd_str = if st.download_speed_bps >= 1_048_576 {
                    format!("{:.1} МБ/с", st.download_speed_bps as f64 / 1_048_576.0)
                } else {
                    format!("{} КБ/с", st.download_speed_bps / 1024)
                };
                (
                    1,
                    st.progress,
                    format!("Загрузка {}% • {} • Пиры: {}", pct, spd_str, st.peers_connected),
                    "Пауза",
                )
            }
            P2pItemState::Paused => {
                let pct = (st.progress * 100.0).round() as i32;
                (2, st.progress, format!("Пауза ({}%)", pct), "Продолжить")
            }
            P2pItemState::Seeding => {
                let ul_mb = st.upload_speed_bps as f64 / 1_048_576.0;
                (
                    3,
                    1.0,
                    format!("Скачано • Раздача {:.1} МБ/с (пиры: {})", ul_mb, st.peers_connected),
                    "Стоп",
                )
            }
            P2pItemState::Error(ref err) => (4, st.progress, format!("Ошибка: {}", err), "Повтор"),
        },
    }
}

fn format_catalog_meta(book: &crate::catalog::CatalogBookView) -> String {
    format!(
        "{} • {} • {} {}кбит • Сиды: {} • Рейтинг {}",
        format_catalog_duration(book.duration_sec),
        format_catalog_size(book.size_bytes),
        codec_label(book.codec),
        book.bitrate_kbps,
        book.seeders,
        book.rating
    )
}

fn build_hash_index(catalog: Option<&MappedCatalog>) -> std::collections::HashMap<[u8; 20], u32> {
    let mut map = std::collections::HashMap::new();
    if let Some(cat) = catalog {
        for i in 0..cat.book_count {
            if let Some(b) = cat.get_book(i) {
                map.insert(b.info_hash, i);
            }
        }
    }
    map
}

struct LazyCatalogModel {
    catalog: RefCell<Option<MappedCatalog>>,
    hash_to_index: RefCell<std::collections::HashMap<[u8; 20], u32>>,
    p2p: Arc<P2pManager>,
    filtered_indices: RefCell<Vec<u32>>,
    query: RefCell<String>,
    codec_filter: RefCell<u8>,
    only_seeds: RefCell<bool>,
    notify: ModelNotify,
}

impl LazyCatalogModel {
    fn new(catalog: Option<MappedCatalog>, p2p: Arc<P2pManager>) -> Self {
        let hash_map = build_hash_index(catalog.as_ref());
        let m = Self {
            catalog: RefCell::new(catalog),
            hash_to_index: RefCell::new(hash_map),
            p2p,
            filtered_indices: RefCell::new(Vec::new()),
            query: RefCell::new(String::new()),
            codec_filter: RefCell::new(0),
            only_seeds: RefCell::new(true),
            notify: ModelNotify::default(),
        };
        m.rebuild();
        m
    }

    fn set_catalog(&self, catalog: Option<MappedCatalog>) {
        *self.hash_to_index.borrow_mut() = build_hash_index(catalog.as_ref());
        *self.catalog.borrow_mut() = catalog;
        self.rebuild();
    }

    fn set_query(&self, q: &str) {
        *self.query.borrow_mut() = q.to_string();
        self.rebuild();
    }

    fn set_filters(&self, codec: i32, only_seeds: bool) {
        *self.codec_filter.borrow_mut() = codec.clamp(0, 255) as u8;
        *self.only_seeds.borrow_mut() = only_seeds;
        self.rebuild();
    }

    fn rebuild(&self) {
        let guard = self.catalog.borrow();
        let Some(cat) = guard.as_ref() else {
            self.filtered_indices.borrow_mut().clear();
            self.notify.reset();
            return;
        };
        let q = self.query.borrow().clone();
        let codec = *self.codec_filter.borrow();
        let min_seeds = if *self.only_seeds.borrow() { 1 } else { 0 };
        let mut hits = cat.search(&q, codec, min_seeds);
        hits.truncate(5000);
        *self.filtered_indices.borrow_mut() = hits;
        self.notify.reset();
    }

    fn get_book(&self, catalog_idx: i32) -> Option<crate::catalog::CatalogBookView> {
        if catalog_idx < 0 { return None; }
        self.catalog.borrow().as_ref()?.get_book(catalog_idx as u32)
    }

    fn get_book_by_hash(&self, info_hash: &[u8; 20]) -> Option<crate::catalog::CatalogBookView> {
        let idx = *self.hash_to_index.borrow().get(info_hash)?;
        self.catalog.borrow().as_ref()?.get_book(idx)
    }

    fn find_book_by_prefix3(&self, prefix: [u8; 3], folder_base: &str) -> Option<crate::catalog::CatalogBookView> {
        let cat_guard = self.catalog.borrow();
        let cat = cat_guard.as_ref()?;
        let norm_folder = normalize_search_text(folder_base);
        let mut fallback: Option<crate::catalog::CatalogBookView> = None;
        for (h, &idx) in self.hash_to_index.borrow().iter() {
            if h[0..3] == prefix {
                if let Some(view) = cat.get_book(idx) {
                    if !norm_folder.is_empty() && normalize_search_text(&view.title) == norm_folder {
                        return Some(view);
                    }
                    if fallback.is_none() {
                        fallback = Some(view);
                    }
                }
            }
        }
        fallback
    }

    fn tick_refresh(&self) {
        self.notify.reset();
    }
}

fn extract_p2p_folder_prefix(dir_path: &str) -> Option<([u8; 3], String)> {
    let norm = dir_path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    let p2p_pos = parts.iter().position(|p| p.eq_ignore_ascii_case("P2P_Downloads"))?;
    let folder_name = *parts.get(p2p_pos + 1)?;
    if let Some(hex_part) = folder_name.strip_prefix("book_") {
        if hex_part.len() == 6 && hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
            let bytes = hex::decode(hex_part).ok()?;
            let mut p = [0u8; 3];
            p.copy_from_slice(&bytes[..3]);
            return Some((p, String::new()));
        }
    }
    let open = folder_name.rfind('[')?;
    let close = folder_name.rfind(']')?;
    if close > open + 1 && close + 1 == folder_name.len() {
        let hex_part = &folder_name[open + 1..close];
        if hex_part.len() == 6 && hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
            let bytes = hex::decode(hex_part).ok()?;
            let mut p = [0u8; 3];
            p.copy_from_slice(&bytes[..3]);
            let base = folder_name[..open].trim().to_string();
            return Some((p, base));
        }
    }
    None
}

fn enrich_books_from_catalog(books: &mut [BookEntry], cm: &LazyCatalogModel) -> bool {
    let mut changed = false;
    for b in books.iter_mut() {
        let matched = b.infohash
            .and_then(|ih| cm.get_book_by_hash(&ih))
            .or_else(|| {
                extract_p2p_folder_prefix(&b.dir_path)
                    .and_then(|(pref, base)| cm.find_book_by_prefix3(pref, &base))
            });
        if let Some(cbook) = matched {
            if b.infohash != Some(cbook.info_hash) {
                b.infohash = Some(cbook.info_hash);
                changed = true;
            }
            if !cbook.author.trim().is_empty() && b.author != cbook.author {
                b.author = cbook.author;
                changed = true;
            }
            if !cbook.title.trim().is_empty() && b.title != cbook.title {
                b.title = cbook.title;
                changed = true;
            }
            if !cbook.reader.trim().is_empty() && b.narrator != cbook.reader {
                b.narrator = cbook.reader;
                changed = true;
            }
        }
    }
    changed
}

impl Model for LazyCatalogModel {
    type Data = UiCatalogItem;

    fn row_count(&self) -> usize {
        self.filtered_indices.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let idx = *self.filtered_indices.borrow().get(row)?;
        let guard = self.catalog.borrow();
        let cat = guard.as_ref()?;
        let book = cat.get_book(idx)?;

        let meta = format_catalog_meta(&book);
        let st = self.p2p.get_status(&book.info_hash);
        let (p2p_state, progress, status_text, _) = format_p2p_ui_state(st.as_ref());

        Some(UiCatalogItem {
            index: idx as i32,
            title: SharedString::from(&book.title),
            author: SharedString::from(&book.author),
            reader: SharedString::from(&book.reader),
            meta_text: SharedString::from(meta),
            status_text: SharedString::from(status_text),
            progress,
            p2p_state,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct LazyDownloadsModel {
    p2p: Arc<P2pManager>,
    catalog: Rc<LazyCatalogModel>,
    items: RefCell<Vec<crate::p2p::TorrentStatusInfo>>,
    notify: ModelNotify,
}

impl LazyDownloadsModel {
    fn new(p2p: Arc<P2pManager>, catalog: Rc<LazyCatalogModel>) -> Self {
        let m = Self {
            p2p,
            catalog,
            items: RefCell::new(Vec::new()),
            notify: ModelNotify::default(),
        };
        m.refresh();
        m
    }

    fn refresh(&self) -> i32 {
        let mut list = self.p2p.all_statuses();
        list.sort_by(|a, b| {
            let rank = |s: &P2pItemState| match s {
                P2pItemState::Downloading
                | P2pItemState::ResolvingMetadata
                | P2pItemState::Checking
                | P2pItemState::Queued => 0u8,
                P2pItemState::Paused | P2pItemState::Error(_) => 1u8,
                P2pItemState::Seeding => 2u8,
            };
            rank(&a.state).cmp(&rank(&b.state)).then_with(|| a.title.cmp(&b.title))
        });
        let count = list.len() as i32;
        *self.items.borrow_mut() = list;
        self.notify.reset();
        count
    }
}

impl Model for LazyDownloadsModel {
    type Data = UiDownloadItem;

    fn row_count(&self) -> usize {
        self.items.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let items = self.items.borrow();
        let st = items.get(row)?;
        let cbook = self.catalog.get_book_by_hash(&st.info_hash);
        let (title, author, reader, meta_text, catalog_index) = if let Some(ref b) = cbook {
            (
                b.title.clone(),
                b.author.clone(),
                b.reader.clone(),
                format_catalog_meta(b),
                b.index as i32,
            )
        } else {
            let t = if !st.title.is_empty() { st.title.clone() } else { hex::encode(&st.info_hash[..4]) };
            let m = if st.total_bytes > 0 {
                format!("{} / {}", format_catalog_size(st.downloaded_bytes), format_catalog_size(st.total_bytes))
            } else {
                String::new()
            };
            (t, String::new(), String::new(), m, -1)
        };
        let (p2p_state, progress, status_text, _) = format_p2p_ui_state(Some(st));
        Some(UiDownloadItem {
            info_hash: SharedString::from(hex::encode(st.info_hash)),
            catalog_index,
            title: SharedString::from(title),
            author: SharedString::from(author),
            reader: SharedString::from(reader),
            meta_text: SharedString::from(meta_text),
            status_text: SharedString::from(status_text),
            progress,
            p2p_state,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn to_ui_chapters(book: &BookEntry, pos_ms: u64, speed: f32) -> ModelRc<UiChapterItem> {
    let active_idx = book.chapters.iter().rposition(|c| pos_ms >= c.start_ms).unwrap_or(0);
    let items: Vec<UiChapterItem> = book.chapters.iter().enumerate().map(|(i, c)| UiChapterItem {
        title: SharedString::from(&c.title),
        time_text: SharedString::from(format_hms(scale_ms_by_speed(c.start_ms, speed))),
        start_ms: c.start_ms as i32,
        active: i == active_idx,
    }).collect();
    ModelRc::new(VecModel::from(items))
}

fn list_subfolders(dir: &Path) -> (Vec<UiFolderItem>, bool) {
    if dir.as_os_str().is_empty() {
        #[cfg(windows)]
        {
            let mut drives = Vec::new();
            for letter in b'C'..=b'Z' {
                let root = format!("{}:\\", letter as char);
                if Path::new(&root).exists() {
                    drives.push(UiFolderItem { name: SharedString::from(&root), full_path: SharedString::from(&root) });
                }
            }
            return (drives, false);
        }
        #[cfg(not(windows))]
        { return list_subfolders(Path::new("/storage/emulated/0")); }
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return (Vec::new(), is_storage_access_denied(dir)),
    };
    let mut items: Vec<(String, String)> = rd.filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') { return None; }
            Some((name, e.path().to_string_lossy().into_owned()))
        }).collect();
    items.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let out = items.into_iter().map(|(name, full_path)| UiFolderItem {
        name: SharedString::from(name),
        full_path: SharedString::from(full_path),
    }).collect();
    (out, false)
}

fn refresh_picker_ui(ui: &AppWindow, dir: &Path) {
    let disp = if dir.as_os_str().is_empty() { "Выбор диска".to_string() } else { dir.to_string_lossy().into_owned() };
    ui.set_picker_current_dir(SharedString::from(disp));
    let (folders, denied) = list_subfolders(dir);
    ui.set_picker_access_denied(denied);
    ui.set_picker_folders(ModelRc::new(VecModel::from(folders)));
}

fn resolve_quick_dir(kind: &str) -> PathBuf {
    let lower = kind.to_ascii_lowercase();
    #[cfg(target_os = "android")]
    {
        match lower.as_str() {
            "audiobooks" => PathBuf::from("/storage/emulated/0/Audiobooks"),
            "download" => PathBuf::from("/storage/emulated/0/Download"),
            _ => PathBuf::from("/storage/emulated/0"),
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
        let base = PathBuf::from(&home);
        match lower.as_str() {
            "audiobooks" => {
                let p = base.join("Audiobooks");
                if p.exists() { p } else { base.join("Music") }
            }
            "download" => base.join("Downloads"),
            _ => base,
        }
    }
}

fn is_storage_access_denied(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(_) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(target_os = "android")]
            if dir.starts_with("/storage/emulated/0") {
                if std::fs::read_dir("/storage/emulated/0").is_ok() {
                    let _ = std::fs::create_dir_all(dir);
                    return false;
                }
                return true;
            }
            let mut cur = dir.parent();
            while let Some(p) = cur {
                if p.as_os_str().is_empty() { break; }
                if p.exists() { return std::fs::read_dir(p).is_err(); }
                cur = p.parent();
            }
            false
        }
        Err(_) => true,
    }
}

#[cfg(target_os = "android")]
fn open_android_manage_storage_settings() {
    use jni::objects::{JObject, JValue};
    let ctx = ndk_context::android_context();
    if ctx.vm().is_null() || ctx.context().is_null() {
        tracing::error!("[PERM] ndk_context is null");
        return;
    }
    let Ok(vm) = (unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }) else { return; };
    let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
    let Ok(mut env) = vm.attach_current_thread() else {
        std::mem::forget(activity);
        return;
    };
    let sdk_int = env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I").ok().and_then(|v| v.i().ok()).unwrap_or(30);
    if sdk_int < 30 {
        if let (Ok(cls), Ok(r), Ok(w)) = (env.find_class("java/lang/String"), env.new_string("android.permission.READ_EXTERNAL_STORAGE"), env.new_string("android.permission.WRITE_EXTERNAL_STORAGE")) {
            if let Ok(arr) = env.new_object_array(2, cls, JObject::null()) {
                let _ = env.set_object_array_element(&arr, 0, r);
                let _ = env.set_object_array_element(&arr, 1, w);
                let ao = JObject::from(arr);
                let _ = env.call_method(&activity, "requestPermissions", "([Ljava/lang/String;I)V", &[JValue::Object(&ao), JValue::Int(101)]);
                let _ = env.exception_clear();
            }
        }
    }
    let pkg = env.call_method(&activity, "getPackageName", "()Ljava/lang/String;", &[])
        .ok().and_then(|v| v.l().ok()).and_then(|o| { let js = jni::objects::JString::from(o); env.get_string(&js).ok().map(|s| s.to_string_lossy().into_owned()) }).unwrap_or_else(|| "com.audiobook.p2pplayer".into());
    let uri = env.new_string(format!("package:{}", pkg)).ok().and_then(|uri_s| {
        env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&uri_s)])
            .ok().and_then(|v| v.l().ok())
    });

    let try_start = |env: &mut jni::JNIEnv, act_name: &str, with_uri: bool| -> bool {
        let Ok(act_str) = env.new_string(act_name) else { return false; };
        let intent_res = if with_uri {
            if let Some(ref u) = uri {
                env.new_object("android/content/Intent", "(Ljava/lang/String;Landroid/net/Uri;)V", &[JValue::Object(&act_str), JValue::Object(u)])
            } else {
                return false;
            }
        } else {
            env.new_object("android/content/Intent", "(Ljava/lang/String;)V", &[JValue::Object(&act_str)])
        };
        let Ok(intent) = intent_res else {
            let _ = env.exception_clear();
            return false;
        };
        let _ = env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x10000000)]);
        if env.call_method(&activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)]).is_ok() {
            crate::audio::android_log(&format!("[PERM] Opened settings: {}", act_name));
            true
        } else {
            let _ = env.exception_clear();
            crate::audio::android_log(&format!("[PERM] Failed settings: {}", act_name));
            false
        }
    };

    if !try_start(&mut env, "android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION", true)
        && !try_start(&mut env, "android.settings.MANAGE_ALL_FILES_ACCESS_PERMISSION", false)
        && !try_start(&mut env, "android.settings.APPLICATION_DETAILS_SETTINGS", true)
    {
        crate::audio::android_log("[PERM] Failed to open any storage/app settings activity");
    }
    std::mem::forget(activity);
}

#[cfg(target_os = "android")]
#[no_mangle]
pub unsafe extern "C" fn getauxval(type_: usize) -> usize {
    extern "C" {
        fn dlopen(filename: *const u8, flags: i32) -> *mut core::ffi::c_void;
        fn dlsym(handle: *mut core::ffi::c_void, symbol: *const u8) -> *mut core::ffi::c_void;
    }
    let handle = dlopen(b"libc.so\0".as_ptr(), 6);
    if !handle.is_null() {
        let sym = dlsym(handle, b"getauxval\0".as_ptr());
        if !sym.is_null() {
            let real_getauxval: unsafe extern "C" fn(usize) -> usize = core::mem::transmute(sym);
            return real_getauxval(type_);
        }
    }
    0
}

#[cfg(target_os = "android")]
#[export_name = "_ZNSt6__ndk113__hash_memoryEPKvm"]
pub unsafe extern "C" fn ndk_hash_memory(ptr: *const u8, len: usize) -> usize {
    if ptr.is_null() || len == 0 {
        return 0xcbf29ce484222325;
    }
    let bytes = core::slice::from_raw_parts(ptr, len);
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as usize
}

#[cfg(target_os = "android")]
fn extract_bundled_catalog_asset(app: &slint::android::AndroidApp, data_dir: &Path) {
    let Ok(cname) = std::ffi::CString::new("catalog.abidx.zst") else { return; };
    let Some(mut asset) = app.asset_manager().open(&cname) else {
        tracing::info!("[APP] bundled asset catalog.abidx.zst not present in APK");
        return;
    };
    let asset_len = asset.length() as u64;
    let dst_path = data_dir.join("catalog.abidx.zst");
    let already_same = std::fs::metadata(&dst_path)
        .map(|m| m.is_file() && m.len() == asset_len && asset_len > 0)
        .unwrap_or(false);
    if already_same {
        return;
    }
    let tmp_path = data_dir.join("catalog.abidx.zst.tmp");
    match std::fs::File::create(&tmp_path) {
        Ok(mut out) => {
            if let Err(e) = std::io::copy(&mut asset, &mut out) {
                tracing::warn!("[APP] failed to extract catalog asset: {e}");
                let _ = std::fs::remove_file(&tmp_path);
                return;
            }
            let _ = std::fs::rename(&tmp_path, &dst_path);
            tracing::info!("[APP] extracted bundled catalog.abidx.zst ({} bytes)", asset_len);
        }
        Err(e) => {
            tracing::warn!("[APP] failed to create catalog destination file: {e}");
        }
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: slint::android::AndroidApp) {
    {
        use tracing_subscriber::prelude::*;
        let filter = tracing_subscriber::EnvFilter::new(
            "info,audiobook_player=debug,librqbit=debug,librqbit_dht=debug,librqbit_tracker_comms=debug,librqbit_upnp=debug",
        );
        if let Ok(android_layer) = tracing_android::layer("AudioBookP2P") {
            let _ = tracing_subscriber::registry().with(filter).with(android_layer).try_init();
        }
    }
    tracing::info!("[APP] android_main started");
    let data_dir = app.internal_data_path().unwrap_or_else(|| PathBuf::from("/data/user/0/com.audiobook.p2pplayer/files"));
    let _ = std::fs::create_dir_all(&data_dir);
    extract_bundled_catalog_asset(&app, &data_dir);
    slint::android::init(app).unwrap();
    let ui = AppWindow::new().unwrap();
    setup_ui_and_run(ui, PathBuf::from("/storage/emulated/0/Audiobooks"), data_dir);
}

#[cfg(not(target_os = "android"))]
pub fn run_desktop_gui(default_books_dir: PathBuf, data_dir: PathBuf) {
    let _ = std::fs::create_dir_all(&data_dir);
    setup_ui_and_run(AppWindow::new().unwrap(), default_books_dir, data_dir);
}

fn setup_ui_and_run(ui: AppWindow, default_books_dir: PathBuf, data_dir: PathBuf) {
    let (cfg_p, lib_p) = (data_dir.join("config.bin"), data_dir.join("library.bin"));
    let loaded_cfg = load_config(&cfg_p);
    let hand_chosen_init = loaded_cfg.as_ref().map(|c| c.hand_chosen).unwrap_or(false);
    let left_handed_state = Rc::new(RefCell::new(loaded_cfg.as_ref().map(|c| c.left_handed).unwrap_or(false)));
    let active_dir = Rc::new(RefCell::new(
        loaded_cfg
            .filter(|c| !c.books_dir.is_empty())
            .map(|c| PathBuf::from(c.books_dir))
            .unwrap_or(default_books_dir),
    ));
    ui.set_show_hand_picker(!hand_chosen_init);
    ui.set_is_left_handed(*left_handed_state.borrow());
    {
        let d0 = active_dir.borrow().clone();
        ui.set_library_dir(SharedString::from(d0.to_string_lossy().as_ref()));
        ui.set_library_access_denied(is_storage_access_denied(&d0));
    }

    let init_books = load_library(&lib_p).and_then(|lib| {
        if lib.books.is_empty() { None } else { Some(lib) }
    }).unwrap_or_else(|| {
        let existing = load_library(&lib_p);
        let s = scan_library_dir(&active_dir.borrow(), existing.as_ref());
        let _ = save_library(&lib_p, &s);
        s
    });
    let bm = Rc::new(LazyBookModel::new(init_books.books, active_dir.borrow().clone()));
    {
        let (cn, cl, cf) = bm.rebuild_filtered();
        ui.set_count_new(cn);
        ui.set_count_listening(cl);
        ui.set_count_finished(cf);
    }
    ui.set_books(ModelRc::from(bm.clone()));

    static GLOBAL_P2P: std::sync::OnceLock<Arc<P2pManager>> = std::sync::OnceLock::new();
    let p2p = GLOBAL_P2P
        .get_or_init(|| {
            let p2p_downloads = active_dir.borrow().join("P2P_Downloads");
            let p2p_state_dir = data_dir.join("p2p_state");
            Arc::new(P2pManager::start(p2p_downloads, p2p_state_dir))
        })
        .clone();

    let init_cat_source = find_default_catalog_file(&[active_dir.borrow().clone(), data_dir.clone()]);
    let expected_pk = default_publisher_pubkey();
    let init_cat = init_cat_source.as_ref().and_then(|p| {
        load_catalog_from_source(p, &data_dir, expected_pk.as_ref())
            .or_else(|_| load_catalog_from_source(p, &data_dir, None))
            .ok()
    });
    if let Some(ref c) = init_cat {
        ui.set_catalog_status_text(SharedString::from(format!(
            "Каталог: {} книг ({})",
            c.book_count,
            c.source_path.file_name().and_then(|n| n.to_str()).unwrap_or("abidx")
        )));
    } else {
        ui.set_catalog_status_text(SharedString::from("Каталог catalog.abidx.zst не найден"));
    }
    let cm = Rc::new(LazyCatalogModel::new(init_cat, p2p.clone()));
    {
        let mut b_vec = bm.books.borrow().clone();
        if enrich_books_from_catalog(&mut b_vec, &cm) {
            let dir_now = active_dir.borrow().clone();
            let mut cache = load_library(&lib_p).unwrap_or_default();
            cache.books = b_vec.clone();
            let _ = save_library(&lib_p, &cache);
            let (cn, cl, cf) = bm.reload(b_vec, &dir_now);
            ui.set_count_new(cn);
            ui.set_count_listening(cl);
            ui.set_count_finished(cf);
        }
    }
    ui.set_catalog_books(ModelRc::from(cm.clone()));
    let dm = Rc::new(LazyDownloadsModel::new(p2p.clone(), cm.clone()));
    ui.set_downloads_count(dm.refresh());
    ui.set_download_books(ModelRc::from(dm.clone()));

    static GLOBAL_ENG: std::sync::OnceLock<Arc<AudioEngine>> = std::sync::OnceLock::new();
    let eng = GLOBAL_ENG
        .get_or_init(|| Arc::new(AudioEngine::new(active_dir.borrow().clone())))
        .clone();
    let ab: Rc<RefCell<Option<BookEntry>>> = Rc::new(RefCell::new(None));
    let lci = Rc::new(RefCell::new(usize::MAX));
    let (scan_tx, scan_rx) = std::sync::mpsc::channel::<(PathBuf, crate::storage::LibraryCache, bool)>();
    let spawn_bg_scan = |dir: PathBuf, lp: PathBuf, tx: std::sync::mpsc::Sender<(PathBuf, crate::storage::LibraryCache, bool)>, restore: bool| {
        let _ = std::thread::Builder::new().name("lib-scan".into()).spawn(move || {
            let existing = load_library(&lp);
            let sc = scan_library_dir(&dir, existing.as_ref());
            let _ = save_library(&lp, &sc);
            let _ = tx.send((dir, sc, restore));
        });
    };

    {
        let dir_now = active_dir.borrow().clone();
        let (active_book_id, active_pos_ms, active_speed, already_playing) = {
            let snap = eng.state.lock().unwrap();
            (
                snap.book_id,
                eng.position_ms.load(std::sync::atomic::Ordering::Relaxed),
                snap.speed,
                eng.is_playing.load(std::sync::atomic::Ordering::Relaxed),
            )
        };
        if active_book_id != 0 {
            if let Some(b) = bm.books.borrow().iter().find(|b| b.id == active_book_id).cloned() {
                ui.set_current_book_title(SharedString::from(&b.title));
                ui.set_current_book_author(SharedString::from(&b.author));
                set_player_book_cover(&ui, Some(&b));
                ui.set_playback_speed(active_speed);
                ui.set_is_playing(already_playing);
                sync_progress_ui(&ui, &b, active_pos_ms);
                let (idx, _, _) = chapter_bounds(&b, active_pos_ms);
                if let Some(ch) = b.chapters.get(idx) { ui.set_current_chapter_title(SharedString::from(&ch.title)); }
                ui.set_chapters(to_ui_chapters(&b, active_pos_ms, active_speed));
                ui.set_active_tab(1);
                *ab.borrow_mut() = Some(b);
            }
        } else {
            let prog = load_library_progress(&dir_now);
            if let Some(last_key) = prog.last_book.as_deref() {
                let found = bm.books.borrow().iter().find(|b| book_rel_key(&dir_now, b) == last_key).cloned();
                if let Some(b) = found {
                    let (tr_idx, pos_ms, spd) = prog.books.get(last_key).map(|e| resolve_book_resume(&b, e)).unwrap_or((0, 0, 1.0));
                    ui.set_current_book_title(SharedString::from(&b.title));
                    ui.set_current_book_author(SharedString::from(&b.author));
                    set_player_book_cover(&ui, Some(&b));
                    ui.set_playback_speed(spd);
                    sync_progress_ui(&ui, &b, pos_ms);
                    let (idx, _, _) = chapter_bounds(&b, pos_ms);
                    if let Some(ch) = b.chapters.get(idx) { ui.set_current_chapter_title(SharedString::from(&ch.title)); }
                    ui.set_chapters(to_ui_chapters(&b, pos_ms, spd));
                    ui.set_active_tab(1);
                    *ab.borrow_mut() = Some(b.clone());
                    eng.send(AudioCmd::SetSpeed(spd));
                    eng.send(AudioCmd::LoadBook { book: b, track_idx: tr_idx, pos_ms, auto_play: false });
                }
            }
        }
    }
    let pdir = Rc::new(RefCell::new(active_dir.borrow().clone()));
    {
        let (uw, m) = (ui.as_weak(), bm.clone());
        ui.on_search_changed(move |q| {
            let (cn, cl, cf) = m.apply_filter(q.as_str());
            if let Some(u) = uw.upgrade() { u.set_count_new(cn); u.set_count_listening(cl); u.set_count_finished(cf); }
        });
    }
    {
        let (uw, m, ad) = (ui.as_weak(), bm.clone(), active_dir.clone());
        ui.on_library_subtab_changed(move |tab| {
            let dir_now = ad.borrow().clone();
            let _ = m.reload_progress(&dir_now);
            let (cn, cl, cf) = m.set_subtab(tab);
            if let Some(u) = uw.upgrade() { u.set_count_new(cn); u.set_count_listening(cl); u.set_count_finished(cf); }
        });
    }
    {
        let (uw, m, ad) = (ui.as_weak(), bm.clone(), active_dir.clone());
        ui.on_refresh_library_status(move || {
            let dir_now = ad.borrow().clone();
            let (cn, cl, cf) = m.reload_progress(&dir_now);
            if let Some(u) = uw.upgrade() { u.set_count_new(cn); u.set_count_listening(cl); u.set_count_finished(cf); }
        });
    }
    {
        let m = bm.clone();
        ui.on_toggle_book_group(move |group_key| {
            m.toggle_group(group_key.as_str());
        });
    }
    {
        let (uw, m, e, a, c, ad) = (ui.as_weak(), bm.clone(), eng.clone(), ab.clone(), lci.clone(), active_dir.clone());
        ui.on_select_book(move |id| {
            if let Some(b) = m.find_book(id) {
                let dir_now = ad.borrow().clone();
                let key = book_rel_key(&dir_now, &b);
                let prog = load_library_progress(&dir_now);
                let (tr_idx, pos_ms, spd) = prog.books.get(&key).map(|ent| resolve_book_resume(&b, ent)).unwrap_or((0, 0, 1.0));
                if let Some(u) = uw.upgrade() {
                    u.set_show_chapters_dropdown(false);
                    u.set_current_book_title(SharedString::from(&b.title));
                    set_player_book_cover(&u, Some(&b));
                    u.set_playback_speed(spd);
                    sync_progress_ui(&u, &b, pos_ms);
                    let (ch_idx, _, _) = chapter_bounds(&b, pos_ms);
                    if let Some(ch) = b.chapters.get(ch_idx) { u.set_current_chapter_title(SharedString::from(&ch.title)); }
                    u.set_chapters(to_ui_chapters(&b, pos_ms, spd));
                    u.set_active_tab(1);
                }
                *c.borrow_mut() = usize::MAX;
                *a.borrow_mut() = Some(b.clone());
                e.send(AudioCmd::SetSpeed(spd));
                e.send(AudioCmd::LoadBook { book: b, track_idx: tr_idx, pos_ms, auto_play: true });
            }
        });
    }
    { let e = eng.clone(); ui.on_toggle_play(move || e.send(AudioCmd::TogglePlay)); }
    { let e = eng.clone(); ui.on_skip_delta(move |ms| e.send(AudioCmd::SkipDeltaMs(ms as i64))); }
    {
        let (uw, a) = (ui.as_weak(), ab.clone());
        ui.on_preview_seek_ratio(move |r| {
            if let Some(b) = a.borrow().as_ref() {
                let pos = ((b.total_duration_ms as f64) * (r.clamp(0.0, 1.0) as f64)) as u64;
                if let Some(u) = uw.upgrade() { sync_progress_ui(&u, b, pos); }
            }
        });
    }
    {
        let (uw, e, a) = (ui.as_weak(), eng.clone(), ab.clone());
        ui.on_preview_chapter_ratio(move |r| {
            if let Some(b) = a.borrow().as_ref() {
                let cur = e.position_ms.load(std::sync::atomic::Ordering::Relaxed);
                let (_, cs, ce) = chapter_bounds(b, cur);
                let pos = cs + (((ce.saturating_sub(cs)) as f64) * (r.clamp(0.0, 1.0) as f64)) as u64;
                if let Some(u) = uw.upgrade() { sync_progress_ui(&u, b, pos); }
            }
        });
    }
    { let (e, a) = (eng.clone(), ab.clone()); ui.on_seek_ratio(move |r| if let Some(b) = a.borrow().as_ref() { e.send(AudioCmd::SeekMs(((b.total_duration_ms as f64) * (r.clamp(0.0, 1.0) as f64)) as u64)); }); }
    { let (e, a) = (eng.clone(), ab.clone()); ui.on_seek_chapter_ratio(move |r| if let Some(b) = a.borrow().as_ref() { let pos = e.position_ms.load(std::sync::atomic::Ordering::Relaxed); let (_, cs, ce) = chapter_bounds(b, pos); e.send(AudioCmd::SeekMs(cs + (((ce.saturating_sub(cs)) as f64) * (r.clamp(0.0, 1.0) as f64)) as u64)); }); }
    { let (e, a) = (eng.clone(), ab.clone()); ui.on_prev_chapter(move || if let Some(b) = a.borrow().as_ref() { let pos = e.position_ms.load(std::sync::atomic::Ordering::Relaxed); let (idx, cs, _) = chapter_bounds(b, pos); e.send(AudioCmd::SeekMs(if pos.saturating_sub(cs) > 4000 || idx == 0 { cs } else { b.chapters[idx - 1].start_ms })); }); }
    { let (e, a) = (eng.clone(), ab.clone()); ui.on_next_chapter(move || if let Some(b) = a.borrow().as_ref() { let pos = e.position_ms.load(std::sync::atomic::Ordering::Relaxed); let (idx, _, _) = chapter_bounds(b, pos); if let Some(next) = b.chapters.get(idx + 1) { e.send(AudioCmd::SeekMs(next.start_ms)); } }); }
    { let e = eng.clone(); ui.on_select_chapter(move |ms| if ms >= 0 { e.send(AudioCmd::SeekMs(ms as u64)); }); }
    {
        let (uw, e, a) = (ui.as_weak(), eng.clone(), ab.clone());
        ui.on_set_speed(move |spd| {
            e.send(AudioCmd::SetSpeed(spd));
            let pos = e.position_ms.load(std::sync::atomic::Ordering::Relaxed);
            if let (Some(u), Some(b)) = (uw.upgrade(), a.borrow().as_ref()) {
                u.set_playback_speed(spd);
                sync_progress_ui(&u, b, pos);
                u.set_chapters(to_ui_chapters(b, pos, spd));
            }
        });
    }
    {
        let e = eng.clone();
        ui.on_set_sleep_timer(move |m| {
            let mode = m.clamp(0, 4) as u8;
            let init_ms = match mode {
                1 => 15 * 60 * 1000,
                2 => 30 * 60 * 1000,
                3 => 45 * 60 * 1000,
                _ => 0,
            };
            e.sleep_mode.store(mode, std::sync::atomic::Ordering::SeqCst);
            if mode != 4 {
                e.sleep_remaining_ms.store(init_ms, std::sync::atomic::Ordering::SeqCst);
            }
            e.send(AudioCmd::SetSleepTimer(mode));
        });
    }
    {
        let (uw, pd, ad) = (ui.as_weak(), pdir.clone(), active_dir.clone());
        ui.on_open_folder_picker(move || { let c = ad.borrow().clone(); *pd.borrow_mut() = c.clone(); if let Some(u) = uw.upgrade() { refresh_picker_ui(&u, &c); u.set_show_folder_picker(true); } });
    }
    {
        let (uw, pd) = (ui.as_weak(), pdir.clone());
        ui.on_picker_navigate(move |s| { let n = PathBuf::from(s.as_str()); *pd.borrow_mut() = n.clone(); if let Some(u) = uw.upgrade() { refresh_picker_ui(&u, &n); } });
    }
    {
        let (uw, pd) = (ui.as_weak(), pdir.clone());
        ui.on_picker_up(move || { let n = pd.borrow().parent().map(|p| p.to_path_buf()).unwrap_or_default(); *pd.borrow_mut() = n.clone(); if let Some(u) = uw.upgrade() { refresh_picker_ui(&u, &n); } });
    }
    {
        let (uw, pd) = (ui.as_weak(), pdir.clone());
        ui.on_picker_quick_dir(move |k| { let n = resolve_quick_dir(k.as_str()); *pd.borrow_mut() = n.clone(); if let Some(u) = uw.upgrade() { refresh_picker_ui(&u, &n); } });
    }
    {
        let (uw, pd, ad, lp, e, a, c, lh, cfg_p, p2p_c, stx) = (ui.as_weak(), pdir.clone(), active_dir.clone(), lib_p.clone(), eng.clone(), ab.clone(), lci.clone(), left_handed_state.clone(), cfg_p.clone(), p2p.clone(), scan_tx.clone());
        ui.on_picker_confirm(move || {
            let ch = pd.borrow().clone();
            if ch.as_os_str().is_empty() { return; }
            *ad.borrow_mut() = ch.clone();
            let cs = ch.to_string_lossy().into_owned();
            let _ = save_config(&cfg_p, &AppConfig {
                books_dir: cs.clone(),
                hand_chosen: true,
                left_handed: *lh.borrow(),
            });
            e.send(AudioCmd::SetLibraryDir(ch.clone()));
            p2p_c.set_downloads_dir(ch.join("P2P_Downloads"));
            *a.borrow_mut() = None;
            *c.borrow_mut() = usize::MAX;
            let denied = is_storage_access_denied(&ch);
            if let Some(u) = uw.upgrade() {
                u.set_library_dir(SharedString::from(cs));
                u.set_library_access_denied(denied);
                u.set_show_folder_picker(false);
                u.set_active_tab(0);
            }
            spawn_bg_scan(ch, lp.clone(), stx.clone(), true);
        });
    }
    {
        let (ad, lp, stx) = (active_dir.clone(), lib_p.clone(), scan_tx.clone());
        ui.on_rescan_library(move || {
            let ch = ad.borrow().clone();
            spawn_bg_scan(ch, lp.clone(), stx.clone(), false);
        });
    }
    {
        let (uw, ad, lh, cp) = (ui.as_weak(), active_dir.clone(), left_handed_state.clone(), cfg_p.clone());
        ui.on_choose_handedness(move |is_left| {
            *lh.borrow_mut() = is_left;
            let cs = ad.borrow().to_string_lossy().into_owned();
            let _ = save_config(&cp, &AppConfig {
                books_dir: cs,
                hand_chosen: true,
                left_handed: is_left,
            });
            if let Some(u) = uw.upgrade() {
                u.set_is_left_handed(is_left);
                u.set_show_hand_picker(false);
            }
        });
    }
    ui.on_request_storage_permission(move || { #[cfg(target_os = "android")] open_android_manage_storage_settings(); });

    {
        let cm_c = cm.clone();
        ui.on_catalog_search_changed(move |q| { cm_c.set_query(q.as_str()); });
    }
    {
        let cm_c = cm.clone();
        ui.on_catalog_filter_changed(move |codec, only_seeds| { cm_c.set_filters(codec, only_seeds); });
    }
    {
        let (uw, cm_c, p2p_c) = (ui.as_weak(), cm.clone(), p2p.clone());
        ui.on_open_catalog_book_dialog(move |idx| {
            let Some(book) = cm_c.get_book(idx) else { return; };
            let st = p2p_c.get_status(&book.info_hash);
            let (p2p_state, _, status_text, action_label) = format_p2p_ui_state(st.as_ref());
            if let Some(u) = uw.upgrade() {
                u.set_dialog_confirm_delete(false);
                u.set_dialog_source(0);
                u.set_dialog_catalog_index(idx);
                u.set_dialog_book_id(-1);
                u.set_dialog_info_hash(SharedString::from(hex::encode(book.info_hash)));
                u.set_dialog_title(SharedString::from(&book.title));
                u.set_dialog_author(SharedString::from(&book.author));
                u.set_dialog_reader(SharedString::from(&book.reader));
                u.set_dialog_meta(SharedString::from(format_catalog_meta(&book)));
                u.set_dialog_description(SharedString::from(&book.description));
                u.set_dialog_status(SharedString::from(status_text));
                u.set_dialog_action_label(SharedString::from(action_label));
                u.set_dialog_p2p_state(p2p_state);
                u.set_dialog_is_finished(false);
                u.set_show_book_dialog(true);
            }
        });
    }
    {
        let (uw, cm_c, p2p_c) = (ui.as_weak(), cm.clone(), p2p.clone());
        ui.on_open_download_book_dialog(move |hash_hex| {
            let Ok(bytes) = hex::decode(hash_hex.as_str()) else { return; };
            let Ok(ih) = <[u8; 20]>::try_from(bytes.as_slice()) else { return; };
            let st = p2p_c.get_status(&ih);
            let cbook = cm_c.get_book_by_hash(&ih);
            let (p2p_state, _, status_text, action_label) = format_p2p_ui_state(st.as_ref());
            let (cat_idx, title, author, reader, meta, desc) = if let Some(ref b) = cbook {
                (
                    b.index as i32,
                    b.title.clone(),
                    b.author.clone(),
                    b.reader.clone(),
                    format_catalog_meta(b),
                    b.description.clone(),
                )
            } else {
                let t = st.as_ref().map(|s| s.title.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| hash_hex.to_string());
                let m = st.as_ref().filter(|s| s.total_bytes > 0).map(|s| {
                    format!("{} / {}", format_catalog_size(s.downloaded_bytes), format_catalog_size(s.total_bytes))
                }).unwrap_or_default();
                (-1, t, String::new(), String::new(), m, String::new())
            };
            if let Some(u) = uw.upgrade() {
                u.set_dialog_confirm_delete(false);
                u.set_dialog_source(1);
                u.set_dialog_catalog_index(cat_idx);
                u.set_dialog_book_id(-1);
                u.set_dialog_info_hash(hash_hex);
                u.set_dialog_title(SharedString::from(title));
                u.set_dialog_author(SharedString::from(author));
                u.set_dialog_reader(SharedString::from(reader));
                u.set_dialog_meta(SharedString::from(meta));
                u.set_dialog_description(SharedString::from(desc));
                u.set_dialog_status(SharedString::from(status_text));
                u.set_dialog_action_label(SharedString::from(action_label));
                u.set_dialog_p2p_state(p2p_state);
                u.set_dialog_is_finished(false);
                u.set_show_book_dialog(true);
            }
        });
    }
    {
        let (uw, bm_c, cm_c, ad) = (ui.as_weak(), bm.clone(), cm.clone(), active_dir.clone());
        ui.on_open_library_book_dialog(move |book_id| {
            let Some(b) = bm_c.find_book(book_id) else { return; };
            let dir_now = ad.borrow().clone();
            let key = book_rel_key(&dir_now, &b);
            let prog = load_library_progress(&dir_now);
            let (kind, prog_ratio, _) = classify_book(&b, prog.books.get(&key));
            let is_finished = kind == BookStatusKind::Finished;
            let status_text = match kind {
                BookStatusKind::Finished => "Прослушано".to_string(),
                BookStatusKind::Listening => format!("Прослушано {}%", (prog_ratio * 100.0).round() as i32),
                BookStatusKind::New => "Не начата".to_string(),
            };
            let size_mb = (b.tracks.iter().map(|t| t.size_bytes).sum::<u64>() / (1024 * 1024)).max(1);
            let mut meta = format!("{} • {} МБ • Гл: {}", format_hm(b.total_duration_ms), size_mb, b.chapters.len());
            if let Some(ref ser) = b.series {
                if !ser.is_empty() {
                    meta.push_str(&format!(" • Серия: {}", ser));
                }
            }
            let desc = b.infohash
                .and_then(|ih| cm_c.get_book_by_hash(&ih))
                .map(|cb| cb.description)
                .unwrap_or_default();
            if let Some(u) = uw.upgrade() {
                u.set_dialog_confirm_delete(false);
                u.set_dialog_source(2);
                u.set_dialog_catalog_index(-1);
                u.set_dialog_book_id(book_id);
                u.set_dialog_info_hash(SharedString::from(""));
                u.set_dialog_title(SharedString::from(&b.title));
                u.set_dialog_author(SharedString::from(&b.author));
                u.set_dialog_reader(SharedString::from(&b.narrator));
                u.set_dialog_meta(SharedString::from(meta));
                u.set_dialog_description(SharedString::from(desc));
                u.set_dialog_status(SharedString::from(status_text));
                u.set_dialog_action_label(SharedString::from("Слушать"));
                u.set_dialog_p2p_state(0);
                u.set_dialog_is_finished(is_finished);
                u.set_show_book_dialog(true);
            }
        });
    }
    {
        let (uw, bm_c, ad) = (ui.as_weak(), bm.clone(), active_dir.clone());
        ui.on_toggle_book_finished(move |book_id| {
            let Some(b) = bm_c.find_book(book_id) else { return; };
            let dir_now = ad.borrow().clone();
            let key = book_rel_key(&dir_now, &b);
            let mut prog = load_library_progress(&dir_now);
            let was_finished = prog.books.get(&key).map(|e| e.finished).unwrap_or(false);
            if was_finished {
                prog.books.remove(&key);
            } else {
                let entry = prog.books.entry(key).or_insert(BookProgress {
                    track_index: 0,
                    track_file: String::new(),
                    position_ms: b.total_duration_ms,
                    speed: 1.0,
                    finished: true,
                    updated_at: crate::storage::now_unix_secs(),
                });
                entry.finished = true;
                entry.updated_at = crate::storage::now_unix_secs();
            }
            if let Ok(json) = serde_json::to_string_pretty(&prog) {
                let _ = std::fs::write(progress_file_path(&dir_now), json);
            }
            let (cn, cl, cf) = bm_c.reload_progress(&dir_now);
            if let Some(u) = uw.upgrade() {
                u.set_count_new(cn);
                u.set_count_listening(cl);
                u.set_count_finished(cf);
            }
        });
    }
    {
        let (uw, bm_c, ad, lp, stx, e, a, c) = (
            ui.as_weak(), bm.clone(), active_dir.clone(), lib_p.clone(), scan_tx.clone(), eng.clone(), ab.clone(), lci.clone(),
        );
        ui.on_delete_library_book(move |book_id| {
            let Some(b) = bm_c.find_book(book_id) else { return; };
            let is_current = a.borrow().as_ref().map(|cur| cur.id == b.id).unwrap_or(false);
            if is_current {
                if e.is_playing.load(std::sync::atomic::Ordering::Relaxed) {
                    e.send(AudioCmd::TogglePlay);
                }
                *a.borrow_mut() = None;
                *c.borrow_mut() = usize::MAX;
                if let Some(u) = uw.upgrade() {
                    u.set_current_book_title(SharedString::from("Выберите книгу"));
                    u.set_current_book_author(SharedString::from(""));
                    u.set_current_chapter_title(SharedString::from(""));
                    u.set_active_chapter_index(0);
                    u.set_show_chapters_dropdown(false);
                    set_player_book_cover(&u, None);
                    u.set_progress(0.0);
                    u.set_chapter_progress(0.0);
                    u.set_elapsed_text(SharedString::from("0:00"));
                    u.set_total_text(SharedString::from("0:00"));
                    u.set_book_stats_text(SharedString::from("0%"));
                    u.set_chapters(ModelRc::new(VecModel::default()));
                }
            }
            let dir_now = ad.borrow().clone();
            let book_dir = PathBuf::from(&b.dir_path);
            for tr in &b.tracks {
                let _ = std::fs::remove_file(book_dir.join(&tr.file_name));
            }
            if let Some(ref cp) = b.cover_path {
                let _ = std::fs::remove_file(cp);
            }
            if book_dir != dir_now && book_dir.starts_with(&dir_now) {
                let _ = std::fs::remove_dir(&book_dir);
            }
            let key = book_rel_key(&dir_now, &b);
            let mut prog = load_library_progress(&dir_now);
            prog.books.remove(&key);
            if prog.last_book.as_deref() == Some(key.as_str()) {
                prog.last_book = None;
            }
            if let Ok(json) = serde_json::to_string_pretty(&prog) {
                let _ = std::fs::write(progress_file_path(&dir_now), json);
            }
            bm_c.books.borrow_mut().retain(|item| item.id != b.id);
            let (cn, cl, cf) = bm_c.reload_progress(&dir_now);
            if let Some(u) = uw.upgrade() {
                u.set_count_new(cn);
                u.set_count_listening(cl);
                u.set_count_finished(cf);
            }
            spawn_bg_scan(dir_now, lp.clone(), stx.clone(), false);
        });
    }
    {
        let (uw, cm_c, dm_c, p2p_c) = (ui.as_weak(), cm.clone(), dm.clone(), p2p.clone());
        ui.on_catalog_action(move |idx| {
            let Some(book) = cm_c.get_book(idx) else { return; };
            let on_ac = crate::android_media::is_external_power();
            p2p_c.set_external_power(on_ac);
            match p2p_c.get_status(&book.info_hash) {
                Some(st) if matches!(st.state, P2pItemState::Downloading | P2pItemState::Queued | P2pItemState::Seeding) => {
                    p2p_c.pause(book.info_hash);
                }
                _ => {
                    if !on_ac && !p2p_c.is_battery_download_allowed() {
                        if let Some(u) = uw.upgrade() {
                            u.set_pending_dl_index(idx);
                            u.set_pending_dl_hash(SharedString::from(hex::encode(book.info_hash)));
                            u.set_pending_dl_title(SharedString::from(book.title.clone()));
                            u.set_show_battery_dl_dialog(true);
                        }
                        return;
                    }
                    p2p_c.download_or_resume(book.info_hash, book.title.clone(), false);
                }
            }
            cm_c.tick_refresh();
            let dc = dm_c.refresh();
            if let Some(u) = uw.upgrade() { u.set_downloads_count(dc); }
        });
    }
    {
        let (uw, cm_c, dm_c, p2p_c) = (ui.as_weak(), cm.clone(), dm.clone(), p2p.clone());
        ui.on_download_toggle_pause(move |hash_hex| {
            let Ok(bytes) = hex::decode(hash_hex.as_str()) else { return; };
            let Ok(ih) = <[u8; 20]>::try_from(bytes.as_slice()) else { return; };
            let on_ac = crate::android_media::is_external_power();
            p2p_c.set_external_power(on_ac);
            let title = cm_c.get_book_by_hash(&ih)
                .map(|b| b.title)
                .or_else(|| p2p_c.get_status(&ih).map(|s| s.title))
                .unwrap_or_else(|| hash_hex.to_string());
            match p2p_c.get_status(&ih) {
                Some(st) if matches!(st.state, P2pItemState::Downloading | P2pItemState::Queued | P2pItemState::Seeding) => {
                    p2p_c.pause(ih);
                }
                _ => {
                    if !on_ac && !p2p_c.is_battery_download_allowed() {
                        if let Some(u) = uw.upgrade() {
                            u.set_pending_dl_index(-1);
                            u.set_pending_dl_hash(hash_hex);
                            u.set_pending_dl_title(SharedString::from(title));
                            u.set_show_battery_dl_dialog(true);
                        }
                        return;
                    }
                    p2p_c.download_or_resume(ih, title, false);
                }
            }
            cm_c.tick_refresh();
            let dc = dm_c.refresh();
            if let Some(u) = uw.upgrade() { u.set_downloads_count(dc); }
        });
    }
    {
        let (uw, cm_c, dm_c, p2p_c) = (ui.as_weak(), cm.clone(), dm.clone(), p2p.clone());
        ui.on_download_remove(move |hash_hex| {
            let Ok(bytes) = hex::decode(hash_hex.as_str()) else { return; };
            let Ok(ih) = <[u8; 20]>::try_from(bytes.as_slice()) else { return; };
            p2p_c.remove(ih, true);
            cm_c.tick_refresh();
            let dc = dm_c.refresh();
            if let Some(u) = uw.upgrade() { u.set_downloads_count(dc); }
        });
    }
    {
        let (uw, cm_c, dm_c, p2p_c) = (ui.as_weak(), cm.clone(), dm.clone(), p2p.clone());
        ui.on_catalog_confirm_battery_download(move |idx, hash_hex| {
            if let Some(book) = cm_c.get_book(idx) {
                p2p_c.download_or_resume(book.info_hash, book.title.clone(), true);
            } else if let Ok(bytes) = hex::decode(hash_hex.as_str()) {
                if let Ok(ih) = <[u8; 20]>::try_from(bytes.as_slice()) {
                    let title = cm_c.get_book_by_hash(&ih)
                        .map(|b| b.title)
                        .or_else(|| p2p_c.get_status(&ih).map(|s| s.title))
                        .unwrap_or_else(|| hash_hex.to_string());
                    p2p_c.download_or_resume(ih, title, true);
                }
            }
            cm_c.tick_refresh();
            let dc = dm_c.refresh();
            if let Some(u) = uw.upgrade() { u.set_downloads_count(dc); }
        });
    }
    {
        let (uw, ad, bm_c, lp, cm_c, e, a, c) = (ui.as_weak(), active_dir.clone(), bm.clone(), lib_p.clone(), cm.clone(), eng.clone(), ab.clone(), lci.clone());
        ui.on_catalog_play(move |idx| {
            let Some(cbook) = cm_c.get_book(idx) else { return; };
            let ch = ad.borrow().clone();
            let existing = load_library(&lp);
            let mut sc = scan_library_dir(&ch, existing.as_ref());
            enrich_books_from_catalog(&mut sc.books, &cm_c);
            let _ = save_library(&lp, &sc);
            let (cn, cl, cf) = bm_c.reload(sc.books, &ch);
            if let Some(u) = uw.upgrade() {
                u.set_count_new(cn);
                u.set_count_listening(cl);
                u.set_count_finished(cf);
            }
            let norm_t = normalize_search_text(&cbook.title);
            let found = bm_c.books.borrow().iter().find(|b| {
                b.infohash == Some(cbook.info_hash)
                    || normalize_search_text(&b.title).contains(&norm_t)
                    || norm_t.contains(&normalize_search_text(&b.title))
            }).cloned();
            if let Some(b) = found {
                *c.borrow_mut() = usize::MAX;
                if let Some(u) = uw.upgrade() {
                    u.set_current_book_title(SharedString::from(&b.title));
                    u.set_current_book_author(SharedString::from(&b.author));
                    set_player_book_cover(&u, Some(&b));
                    sync_progress_ui(&u, &b, 0);
                    u.set_chapters(to_ui_chapters(&b, 0, u.get_playback_speed()));
                    u.set_active_tab(1);
                }
                *a.borrow_mut() = Some(b.clone());
                e.send(AudioCmd::LoadBook { book: b, track_idx: 0, pos_ms: 0, auto_play: true });
            } else if let Some(u) = uw.upgrade() {
                u.set_active_tab(0);
            }
        });
    }
    {
        let (uw, ad, bm_c, lp, cm_c, p2p_c, e, a, c) = (ui.as_weak(), active_dir.clone(), bm.clone(), lib_p.clone(), cm.clone(), p2p.clone(), eng.clone(), ab.clone(), lci.clone());
        ui.on_download_play(move |hash_hex| {
            let Ok(bytes) = hex::decode(hash_hex.as_str()) else { return; };
            let Ok(ih) = <[u8; 20]>::try_from(bytes.as_slice()) else { return; };
            let title_hint = cm_c.get_book_by_hash(&ih)
                .map(|b| b.title)
                .or_else(|| p2p_c.get_status(&ih).map(|s| s.title))
                .unwrap_or_default();
            let ch = ad.borrow().clone();
            let existing = load_library(&lp);
            let mut sc = scan_library_dir(&ch, existing.as_ref());
            enrich_books_from_catalog(&mut sc.books, &cm_c);
            let _ = save_library(&lp, &sc);
            let (cn, cl, cf) = bm_c.reload(sc.books, &ch);
            if let Some(u) = uw.upgrade() {
                u.set_count_new(cn);
                u.set_count_listening(cl);
                u.set_count_finished(cf);
            }
            let norm_t = normalize_search_text(&title_hint);
            let found = bm_c.books.borrow().iter().find(|b| {
                b.infohash == Some(ih)
                    || (!norm_t.is_empty() && (normalize_search_text(&b.title).contains(&norm_t) || norm_t.contains(&normalize_search_text(&b.title))))
            }).cloned();
            if let Some(b) = found {
                *c.borrow_mut() = usize::MAX;
                if let Some(u) = uw.upgrade() {
                    u.set_current_book_title(SharedString::from(&b.title));
                    u.set_current_book_author(SharedString::from(&b.author));
                    set_player_book_cover(&u, Some(&b));
                    sync_progress_ui(&u, &b, 0);
                    u.set_chapters(to_ui_chapters(&b, 0, u.get_playback_speed()));
                    u.set_active_tab(1);
                }
                *a.borrow_mut() = Some(b.clone());
                e.send(AudioCmd::LoadBook { book: b, track_idx: 0, pos_ms: 0, auto_play: true });
            } else if let Some(u) = uw.upgrade() {
                u.set_active_tab(0);
            }
        });
    }
    {
        let (uw, ad, dd, cm_c) = (ui.as_weak(), active_dir.clone(), data_dir.clone(), cm.clone());
        ui.on_catalog_reload(move || {
            let src_p = find_default_catalog_file(&[ad.borrow().clone(), dd.clone()]);
            let exp = default_publisher_pubkey();
            let loaded = src_p.as_ref().and_then(|p| {
                load_catalog_from_source(p, &dd, exp.as_ref())
                    .or_else(|_| load_catalog_from_source(p, &dd, None))
                    .ok()
            });
            if let Some(u) = uw.upgrade() {
                if let Some(ref cat) = loaded {
                    u.set_catalog_status_text(SharedString::from(format!(
                        "Каталог: {} книг ({})",
                        cat.book_count,
                        cat.source_path.file_name().and_then(|n| n.to_str()).unwrap_or("abidx")
                    )));
                } else {
                    u.set_catalog_status_text(SharedString::from("Каталог catalog.abidx.zst не найден"));
                }
            }
            cm_c.set_catalog(loaded);
        });
    }

    let (uw, e, a, c, cm_t, dm_t, p2p_t, ad_t, bm_t, lp_t, stx_t) = (
        ui.as_weak(), eng.clone(), ab.clone(), lci.clone(),
        cm.clone(), dm.clone(), p2p.clone(), active_dir.clone(), bm.clone(), lib_p.clone(), scan_tx.clone(),
    );
    let prev_seed_cnt = Rc::new(RefCell::new(0usize));
    let p2p_tick = Rc::new(RefCell::new(0u8));
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(u) = uw.upgrade() else { return; };
        while let Ok((ch, mut sc, restore)) = scan_rx.try_recv() {
            if *ad_t.borrow() != ch { continue; }
            if enrich_books_from_catalog(&mut sc.books, &cm_t) {
                let _ = save_library(&lp_t, &sc);
            }
            if let Some(cur_b) = a.borrow_mut().as_mut() {
                if let Some(updated) = sc.books.iter().find(|b| b.dir_path == cur_b.dir_path) {
                    *cur_b = updated.clone();
                    u.set_current_book_title(SharedString::from(&cur_b.title));
                    u.set_current_book_author(SharedString::from(&cur_b.author));
                }
            }
            let (cn, cl, cf) = bm_t.reload(sc.books, &ch);
            let denied = is_storage_access_denied(&ch);
            u.set_count_new(cn);
            u.set_count_listening(cl);
            u.set_count_finished(cf);
            u.set_library_access_denied(denied);
            if restore {
                let prog = load_library_progress(&ch);
                if let Some(last_key) = prog.last_book.as_deref() {
                    let found = bm_t.books.borrow().iter().find(|b| book_rel_key(&ch, b) == last_key).cloned();
                    if let Some(b) = found {
                        let (tr_idx, pos_ms, spd) = prog.books.get(last_key).map(|ent| resolve_book_resume(&b, ent)).unwrap_or((0, 0, 1.0));
                        u.set_current_book_title(SharedString::from(&b.title));
                        u.set_current_book_author(SharedString::from(&b.author));
                        set_player_book_cover(&u, Some(&b));
                        u.set_playback_speed(spd);
                        sync_progress_ui(&u, &b, pos_ms);
                        let (ch_idx, _, _) = chapter_bounds(&b, pos_ms);
                        if let Some(chap) = b.chapters.get(ch_idx) { u.set_current_chapter_title(SharedString::from(&chap.title)); }
                        u.set_chapters(to_ui_chapters(&b, pos_ms, spd));
                        u.set_active_tab(1);
                        *a.borrow_mut() = Some(b.clone());
                        e.send(AudioCmd::SetSpeed(spd));
                        e.send(AudioCmd::LoadBook { book: b, track_idx: tr_idx, pos_ms, auto_play: false });
                    }
                }
            }
        }
        let pos = e.position_ms.load(std::sync::atomic::Ordering::Relaxed);
        u.set_is_playing(e.is_playing.load(std::sync::atomic::Ordering::Relaxed));
        let sm = e.sleep_mode.load(std::sync::atomic::Ordering::Relaxed) as i32;
        let srem = e.sleep_remaining_ms.load(std::sync::atomic::Ordering::Relaxed);
        u.set_sleep_timer_mode(sm);
        let stxt = if sm == 0 {
            String::new()
        } else {
            let total_s = (srem + 999) / 1000;
            let mins = total_s / 60;
            let secs = total_s % 60;
            format!("{:02}:{:02}", mins, secs)
        };
        u.set_sleep_timer_text(SharedString::from(stxt));
        if let Some(b) = a.borrow().as_ref() {
            if !u.get_is_seeking() {
                sync_progress_ui(&u, b, pos);
            }
            let idx = b.chapters.iter().rposition(|ch| pos >= ch.start_ms).unwrap_or(0);
            if *c.borrow() != idx {
                *c.borrow_mut() = idx;
                if let Some(ch) = b.chapters.get(idx) { u.set_current_chapter_title(SharedString::from(&ch.title)); }
                u.set_chapters(to_ui_chapters(b, pos, u.get_playback_speed()));
            }
        } else {
            u.set_elapsed_text(SharedString::from(format_hm_colon(pos)));
        }

        let mut tk = p2p_tick.borrow_mut();
        *tk = tk.wrapping_add(1);
        if *tk % 4 == 0 {
            if u.get_library_access_denied() {
                let ch = ad_t.borrow().clone();
                if !is_storage_access_denied(&ch) {
                    u.set_library_access_denied(false);
                    spawn_bg_scan(ch, lp_t.clone(), stx_t.clone(), true);
                }
            }
            if u.get_picker_access_denied() {
                let pdir = PathBuf::from(u.get_picker_current_dir().as_str());
                if !pdir.as_os_str().is_empty() && !is_storage_access_denied(&pdir) {
                    refresh_picker_ui(&u, &pdir);
                }
            }
            let on_ac = crate::android_media::is_external_power();
            p2p_t.set_external_power(on_ac);
            u.set_p2p_on_ac(on_ac);
            let (dl_cnt, seed_cnt, dl_bps, ul_bps) = p2p_t.active_summary();
            let keep_p2p_fg = dl_cnt > 0 || (on_ac && p2p_t.is_engine_running());
            crate::android_media::set_p2p_active(keep_p2p_fg);
            let dht = p2p_t.dht_stats();
            let dht_label = if dht.good_nodes > 0 {
                format!("DHT: {}/{} узлов", dht.good_nodes, dht.total_nodes)
            } else if dht.total_nodes > 0 && dht.outstanding_requests > 0 {
                format!("DHT: 0/{} (поиск...)", dht.total_nodes)
            } else if dht.total_nodes > 0 {
                format!("DHT: 0/{} узлов", dht.total_nodes)
            } else if dht.outstanding_requests > 0 {
                format!("DHT: поиск узлов ({})...", dht.outstanding_requests)
            } else {
                "DHT: подключение...".to_string()
            };
            let bat_ok = p2p_t.is_battery_download_allowed();
            if !on_ac && !bat_ok {
                u.set_p2p_summary_text(SharedString::from("От аккумулятора: закачка и раздача остановлены"));
            } else if dl_cnt > 0 || seed_cnt > 0 {
                u.set_p2p_summary_text(SharedString::from(format!(
                    "{} • Загрузка: {} ({:.1} МБ/с) • Раздача: {} ({:.1} МБ/с)",
                    dht_label,
                    dl_cnt, dl_bps as f64 / 1_048_576.0,
                    seed_cnt, ul_bps as f64 / 1_048_576.0
                )));
            } else if p2p_t.is_engine_running() {
                u.set_p2p_summary_text(SharedString::from(format!("Сеть P2P активна • {}", dht_label)));
            } else {
                u.set_p2p_summary_text(SharedString::from("Зарядка подключена • DHT спит (0% CPU)"));
            }
            if p2p_t.has_any_status() || u.get_downloads_count() > 0 {
                let dc = dm_t.refresh();
                u.set_downloads_count(dc);
                if u.get_active_tab() == 2 {
                    cm_t.tick_refresh();
                }
            }
            if seed_cnt > *prev_seed_cnt.borrow() {
                let ch = ad_t.borrow().clone();
                spawn_bg_scan(ch, lp_t.clone(), stx_t.clone(), false);
            }
            *prev_seed_cnt.borrow_mut() = seed_cnt;
        }
    });
    ui.run().unwrap();
}
