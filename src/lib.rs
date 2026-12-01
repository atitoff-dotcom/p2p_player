pub mod android_media;
pub mod audio;
pub mod catalog;
pub mod drivers;
pub mod loudnorm;
pub mod opus_meta;
pub mod p2p;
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
use crate::storage::{book_rel_key, load_config, load_library, load_library_progress, resolve_book_resume, save_config, save_library, AppConfig, BookEntry, BookProgress};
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
    u.set_elapsed_text(SharedString::from(format_hms(scaled_pos)));
    u.set_total_text(SharedString::from(format_hms(scaled_tot)));
    let pct = if tot > 0 { ((pos.min(tot) as f64 / tot as f64) * 100.0).round() as u32 } else { 0 };
    let rem = tot.saturating_sub(pos);
    let scaled_rem = scale_ms_by_speed(rem, spd);
    u.set_book_stats_text(SharedString::from(format!("{}% • Осталось {}", pct, format_hm(scaled_rem))));
    if tot > 0 { u.set_progress((pos as f32 / tot as f32).clamp(0.0, 1.0)); }
    let (_, cs, ce) = chapter_bounds(b, pos);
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

struct LazyBookModel {
    books: RefCell<Vec<BookEntry>>,
    books_dir: RefCell<PathBuf>,
    progress_map: RefCell<std::collections::HashMap<String, BookProgress>>,
    filtered_indices: RefCell<Vec<u32>>,
    last_query: RefCell<String>,
    subtab: RefCell<i32>,
    notify: ModelNotify,
}

impl LazyBookModel {
    fn new(books: Vec<BookEntry>, dir: PathBuf) -> Self {
        let prog = load_library_progress(&dir);
        let m = Self {
            books: RefCell::new(books),
            books_dir: RefCell::new(dir),
            progress_map: RefCell::new(prog.books.into_iter().collect()),
            filtered_indices: RefCell::new(Vec::new()),
            last_query: RefCell::new(String::new()),
            subtab: RefCell::new(0),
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
        let mut matched: Vec<(u32, u64)> = Vec::new();
        for (idx, b) in books.iter().enumerate() {
            let (kind, _, upd) = classify_book(b, pmap.get(&book_rel_key(&dir, b)));
            if kind != target_kind { continue; }
            if !terms.is_empty() {
                let hay = normalize_search_text(&format!("{} {} {} {}", b.title, b.author, b.narrator, b.series.as_deref().unwrap_or("")));
                if !terms.iter().all(|t| hay.contains(t)) { continue; }
            }
            matched.push((idx as u32, upd));
        }
        if target_kind != BookStatusKind::New { matched.sort_by(|a, b| b.1.cmp(&a.1)); }
        *self.filtered_indices.borrow_mut() = matched.into_iter().map(|(i, _)| i).collect();
        self.notify.reset();
        (c_new, c_lis, c_fin)
    }
}

impl Model for LazyBookModel {
    type Data = UiBookItem;
    fn row_count(&self) -> usize { self.filtered_indices.borrow().len() }
    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let idx = *self.filtered_indices.borrow().get(row)? as usize;
        let books = self.books.borrow();
        let dir = self.books_dir.borrow();
        let pmap = self.progress_map.borrow();
        let b = books.get(idx)?;
        let key = book_rel_key(&dir, b);
        let (kind, prog_ratio, _) = classify_book(b, pmap.get(&key));
        let (status_text, is_finished) = match kind {
            BookStatusKind::Finished => ("✓ Прослушано".to_string(), true),
            BookStatusKind::Listening => (format!("{}%", (prog_ratio * 100.0).round() as i32), false),
            BookStatusKind::New => (String::new(), false),
        };
        let size_mb = (b.tracks.iter().map(|t| t.size_bytes).sum::<u64>() / (1024 * 1024)).max(1);
        let card_spd = pmap.get(&key).map(|e| e.speed).filter(|&sp| sp > 0.1).unwrap_or(1.0);
        let meta = format!("{} • {} МБ • Гл: {}", format_hm(scale_ms_by_speed(b.total_duration_ms, card_spd)), size_mb, b.chapters.len());
        Some(UiBookItem {
            id: b.id as i32,
            title: SharedString::from(&b.title),
            author: SharedString::from(&b.author),
            narrator: SharedString::from(&b.narrator),
            meta_text: SharedString::from(meta),
            progress: prog_ratio,
            status_text: SharedString::from(status_text),
            is_finished,
        })
    }
    fn model_tracker(&self) -> &dyn ModelTracker { &self.notify }
    fn as_any(&self) -> &dyn Any { self }
}

struct LazyCatalogModel {
    catalog: RefCell<Option<MappedCatalog>>,
    p2p: Arc<P2pManager>,
    filtered_indices: RefCell<Vec<u32>>,
    query: RefCell<String>,
    codec_filter: RefCell<u8>,
    only_seeds: RefCell<bool>,
    notify: ModelNotify,
}

impl LazyCatalogModel {
    fn new(catalog: Option<MappedCatalog>, p2p: Arc<P2pManager>) -> Self {
        let m = Self {
            catalog: RefCell::new(catalog),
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

    fn tick_refresh(&self) {
        self.notify.reset();
    }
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

        let meta = format!(
            "{} • {} • {} {}кбит • Сиды: {} • ★{}",
            format_catalog_duration(book.duration_sec),
            format_catalog_size(book.size_bytes),
            codec_label(book.codec),
            book.bitrate_kbps,
            book.seeders,
            book.rating
        );

        let (p2p_state, progress, status_text, action_label) = match self.p2p.get_status(&book.info_hash) {
            None => (0, 0.0, String::new(), "⬇ Скачать".to_string()),
            Some(st) => match st.state {
                P2pItemState::Queued => (1, 0.0, "Поиск пиров в DHT...".to_string(), "⏸ Пауза".to_string()),
                P2pItemState::Downloading => {
                    let pct = (st.progress * 100.0).round() as i32;
                    let spd_mb = st.download_speed_bps as f64 / 1_048_576.0;
                    (
                        1,
                        st.progress,
                        format!("Загрузка {}% • {:.1} МБ/с • Пиры: {}", pct, spd_mb, st.peers_connected),
                        "⏸ Пауза".to_string(),
                    )
                }
                P2pItemState::Paused => {
                    let pct = (st.progress * 100.0).round() as i32;
                    (2, st.progress, format!("Пауза ({}%)", pct), "▶ Продолжить".to_string())
                }
                P2pItemState::Seeding => {
                    let ul_mb = st.upload_speed_bps as f64 / 1_048_576.0;
                    (
                        3,
                        1.0,
                        format!("✓ Скачано • Раздача {:.1} МБ/с (пиры: {})", ul_mb, st.peers_connected),
                        "⏸ Стоп".to_string(),
                    )
                }
                P2pItemState::Error(ref err) => (4, st.progress, format!("Ошибка: {}", err), "↻ Повтор".to_string()),
            },
        };

        Some(UiCatalogItem {
            index: idx as i32,
            title: SharedString::from(&book.title),
            author: SharedString::from(&book.author),
            reader: SharedString::from(&book.reader),
            meta_text: SharedString::from(meta),
            description: SharedString::from(book.description),
            status_text: SharedString::from(status_text),
            action_label: SharedString::from(action_label),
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
    let Ok(rd) = std::fs::read_dir(dir) else { return (Vec::new(), true); };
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

#[cfg(target_os = "android")]
fn open_android_manage_storage_settings() {
    use jni::objects::{JObject, JValue};
    let ctx = ndk_context::android_context();
    let Ok(vm) = (unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }) else { return; };
    let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
    let Ok(mut env) = vm.attach_current_thread() else { return; };
    let pkg = env.call_method(&activity, "getPackageName", "()Ljava/lang/String;", &[])
        .ok().and_then(|v| v.l().ok()).and_then(|o| { let js = jni::objects::JString::from(o); env.get_string(&js).ok().map(|s| s.to_string_lossy().into_owned()) }).unwrap_or_else(|| "com.audiobook.p2pplayer".into());
    let Ok(action) = env.new_string("android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION") else { return; };
    let Ok(uri_s) = env.new_string(format!("package:{}", pkg)) else { return; };
    let Some(uri) = env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&uri_s)])
        .ok().and_then(|v| v.l().ok()) else { return; };
    if let Ok(intent) = env.new_object("android/content/Intent", "(Ljava/lang/String;Landroid/net/Uri;)V", &[JValue::Object(&action), JValue::Object(&uri)]) {
        let _ = env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x10000000)]);
        if env.call_method(&activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)]).is_err() {
            let _ = env.exception_clear();
            if let (Ok(fb_act), Ok(fb_int)) = (
                env.new_string("android.settings.MANAGE_ALL_FILES_ACCESS_PERMISSION"),
                env.new_object("android/content/Intent", "()V", &[]),
            ) {
                let _ = env.call_method(&fb_int, "setAction", "(Ljava/lang/String;)Landroid/content/Intent;", &[JValue::Object(&fb_act)]);
                let _ = env.call_method(&fb_int, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x10000000)]);
                let _ = env.call_method(&activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&fb_int)]);
            }
        }
    }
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
#[no_mangle]
fn android_main(app: slint::android::AndroidApp) {
    let data_dir = app.internal_data_path().unwrap_or_else(|| PathBuf::from("/data/user/0/com.audiobook.p2pplayer/files"));
    let _ = std::fs::create_dir_all(&data_dir);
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
        ui.set_library_access_denied(std::fs::read_dir(&d0).is_err());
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

    let p2p_downloads = active_dir.borrow().join("P2P_Downloads");
    let p2p_state_dir = data_dir.join("p2p_state");
    let p2p = Arc::new(P2pManager::start(p2p_downloads, p2p_state_dir));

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
    ui.set_catalog_books(ModelRc::from(cm.clone()));

    let eng = Rc::new(AudioEngine::new(active_dir.borrow().clone()));
    let ab: Rc<RefCell<Option<BookEntry>>> = Rc::new(RefCell::new(None));
    let lci = Rc::new(RefCell::new(usize::MAX));

    {
        let dir_now = active_dir.borrow().clone();
        let prog = load_library_progress(&dir_now);
        if let Some(last_key) = prog.last_book.as_deref() {
            let found = bm.books.borrow().iter().find(|b| book_rel_key(&dir_now, b) == last_key).cloned();
            if let Some(b) = found {
                let (tr_idx, pos_ms, spd) = prog.books.get(last_key).map(|e| resolve_book_resume(&b, e)).unwrap_or((0, 0, 1.0));
                ui.set_current_book_title(SharedString::from(&b.title));
                ui.set_current_book_author(SharedString::from(&b.author));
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
        let (uw, m, e, a, c, ad) = (ui.as_weak(), bm.clone(), eng.clone(), ab.clone(), lci.clone(), active_dir.clone());
        ui.on_select_book(move |id| {
            if let Some(b) = m.find_book(id) {
                let dir_now = ad.borrow().clone();
                let key = book_rel_key(&dir_now, &b);
                let prog = load_library_progress(&dir_now);
                let (tr_idx, pos_ms, spd) = prog.books.get(&key).map(|ent| resolve_book_resume(&b, ent)).unwrap_or((0, 0, 1.0));
                if let Some(u) = uw.upgrade() {
                    u.set_current_book_title(SharedString::from(&b.title));
                    u.set_current_book_author(SharedString::from(&b.author));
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
        let (uw, pd, ad, m, lp, e, a, c, lh, cfg_p) = (ui.as_weak(), pdir.clone(), active_dir.clone(), bm.clone(), lib_p.clone(), eng.clone(), ab.clone(), lci.clone(), left_handed_state.clone(), cfg_p.clone());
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
            let existing = load_library(&lp);
            let sc = scan_library_dir(&ch, existing.as_ref());
            let _ = save_library(&lp, &sc);
            let (cn, cl, cf) = m.reload(sc.books, &ch);
            let denied = std::fs::read_dir(&ch).is_err();
            if let Some(u) = uw.upgrade() { u.set_count_new(cn); u.set_count_listening(cl); u.set_count_finished(cf); u.set_library_access_denied(denied); }
            *a.borrow_mut() = None;
            *c.borrow_mut() = usize::MAX;
            let prog = load_library_progress(&ch);
            let mut restored = false;
            if let Some(last_key) = prog.last_book.as_deref() {
                let found = m.books.borrow().iter().find(|b| book_rel_key(&ch, b) == last_key).cloned();
                if let Some(b) = found {
                    let (tr_idx, pos_ms, spd) = prog.books.get(last_key).map(|ent| resolve_book_resume(&b, ent)).unwrap_or((0, 0, 1.0));
                    if let Some(u) = uw.upgrade() {
                        u.set_current_book_title(SharedString::from(&b.title));
                        u.set_current_book_author(SharedString::from(&b.author));
                        u.set_playback_speed(spd);
                        sync_progress_ui(&u, &b, pos_ms);
                        let (ch_idx, _, _) = chapter_bounds(&b, pos_ms);
                        if let Some(chap) = b.chapters.get(ch_idx) { u.set_current_chapter_title(SharedString::from(&chap.title)); }
                        u.set_chapters(to_ui_chapters(&b, pos_ms, spd));
                        u.set_library_dir(SharedString::from(&cs));
                        u.set_show_folder_picker(false);
                        u.set_active_tab(1);
                    }
                    *a.borrow_mut() = Some(b.clone());
                    e.send(AudioCmd::SetSpeed(spd));
                    e.send(AudioCmd::LoadBook { book: b, track_idx: tr_idx, pos_ms, auto_play: false });
                    restored = true;
                }
            }
            if !restored {
                if let Some(u) = uw.upgrade() { u.set_library_dir(SharedString::from(cs)); u.set_show_folder_picker(false); u.set_active_tab(0); }
            }
        });
    }
    {
        let (uw, ad, m, lp) = (ui.as_weak(), active_dir.clone(), bm.clone(), lib_p.clone());
        ui.on_rescan_library(move || {
            let ch = ad.borrow().clone();
            let existing = load_library(&lp);
            let sc = scan_library_dir(&ch, existing.as_ref());
            let _ = save_library(&lp, &sc);
            let (cn, cl, cf) = m.reload(sc.books, &ch);
            let denied = std::fs::read_dir(&ch).is_err();
            if let Some(u) = uw.upgrade() { u.set_count_new(cn); u.set_count_listening(cl); u.set_count_finished(cf); u.set_library_access_denied(denied); }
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
        let (cm_c, p2p_c) = (cm.clone(), p2p.clone());
        ui.on_catalog_action(move |idx| {
            let Some(book) = cm_c.get_book(idx) else { return; };
            p2p_c.set_external_power(crate::android_media::is_external_power());
            match p2p_c.get_status(&book.info_hash) {
                Some(st) if matches!(st.state, P2pItemState::Downloading | P2pItemState::Queued | P2pItemState::Seeding) => {
                    p2p_c.pause(book.info_hash);
                }
                _ => {
                    p2p_c.download_or_resume(book.info_hash, book.title.clone());
                }
            }
            cm_c.tick_refresh();
        });
    }
    {
        let (uw, ad, bm_c, lp, cm_c, e, a, c) = (ui.as_weak(), active_dir.clone(), bm.clone(), lib_p.clone(), cm.clone(), eng.clone(), ab.clone(), lci.clone());
        ui.on_catalog_play(move |idx| {
            let Some(cbook) = cm_c.get_book(idx) else { return; };
            let ch = ad.borrow().clone();
            let existing = load_library(&lp);
            let sc = scan_library_dir(&ch, existing.as_ref());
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

    let (uw, e, a, c, cm_t, p2p_t, ad_t, bm_t, lp_t) = (
        ui.as_weak(), eng.clone(), ab.clone(), lci.clone(),
        cm.clone(), p2p.clone(), active_dir.clone(), bm.clone(), lib_p.clone(),
    );
    let prev_seed_cnt = Rc::new(RefCell::new(0usize));
    let p2p_tick = Rc::new(RefCell::new(0u8));
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(u) = uw.upgrade() else { return; };
        let pos = e.position_ms.load(std::sync::atomic::Ordering::Relaxed);
        u.set_is_playing(e.is_playing.load(std::sync::atomic::Ordering::Relaxed));
        let sm = e.sleep_mode.load(std::sync::atomic::Ordering::Relaxed) as i32;
        let srem = e.sleep_remaining_ms.load(std::sync::atomic::Ordering::Relaxed);
        u.set_sleep_timer_mode(sm);
        let stxt = if sm == 0 {
            "🌙".to_string()
        } else {
            let total_s = (srem + 999) / 1000;
            let mins = total_s / 60;
            let secs = total_s % 60;
            if sm == 4 {
                format!("🌙 {:02}:{:02}", mins, secs)
            } else {
                format!("🌙 {:02}:{:02}", mins, secs)
            }
        };
        u.set_sleep_timer_text(SharedString::from(stxt));
        if let Some(b) = a.borrow().as_ref() {
            sync_progress_ui(&u, b, pos);
            let idx = b.chapters.iter().rposition(|ch| pos >= ch.start_ms).unwrap_or(0);
            if *c.borrow() != idx {
                *c.borrow_mut() = idx;
                if let Some(ch) = b.chapters.get(idx) { u.set_current_chapter_title(SharedString::from(&ch.title)); }
                u.set_chapters(to_ui_chapters(b, pos, u.get_playback_speed()));
            }
        } else {
            u.set_elapsed_text(SharedString::from(format_hms(pos)));
        }

        let mut tk = p2p_tick.borrow_mut();
        *tk = tk.wrapping_add(1);
        if *tk % 4 == 0 {
            let on_ac = crate::android_media::is_external_power();
            p2p_t.set_external_power(on_ac);
            let (dl_cnt, seed_cnt, dl_bps, ul_bps) = p2p_t.active_summary();
            if !on_ac {
                u.set_p2p_summary_text(SharedString::from("🔋 От аккумулятора: закачка и раздача остановлены"));
            } else if dl_cnt > 0 || seed_cnt > 0 {
                u.set_p2p_summary_text(SharedString::from(format!(
                    "⚡ ⬇ {} ({:.1} МБ/с) • ⬆ {} ({:.1} МБ/с)",
                    dl_cnt, dl_bps as f64 / 1_048_576.0,
                    seed_cnt, ul_bps as f64 / 1_048_576.0
                )));
            } else if p2p_t.is_engine_running() {
                u.set_p2p_summary_text(SharedString::from("⚡ Сеть P2P активна (ожидание...)"));
            } else {
                u.set_p2p_summary_text(SharedString::from("⚡ Зарядка подключена • DHT спит (0% CPU)"));
            }
            if u.get_active_tab() == 2 && (dl_cnt > 0 || seed_cnt > 0) {
                cm_t.tick_refresh();
            }
            if seed_cnt > *prev_seed_cnt.borrow() {
                let ch = ad_t.borrow().clone();
                let existing = load_library(&lp_t);
                let sc = scan_library_dir(&ch, existing.as_ref());
                let _ = save_library(&lp_t, &sc);
                let (cn, cl, cf) = bm_t.reload(sc.books, &ch);
                u.set_count_new(cn);
                u.set_count_listening(cl);
                u.set_count_finished(cf);
            }
            *prev_seed_cnt.borrow_mut() = seed_cnt;
        }
    });
    ui.run().unwrap();
}
