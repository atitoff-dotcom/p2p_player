use crate::catalog::generate_magnet;
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::{Id20, PersistentDhtConfig};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, Session, SessionOptions,
    SessionPersistenceConfig, TorrentStatsState,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;

fn sanitize_book_folder(title: &str, info_hash: &[u8; 20]) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    let short_hex = hex::encode(&info_hash[..3]);
    if trimmed.is_empty() {
        format!("book_{}", short_hex)
    } else {
        let mut base: String = trimmed.chars().take(80).collect();
        base = base.trim().trim_matches('.').to_string();
        if base.is_empty() {
            format!("book_{}", short_hex)
        } else {
            format!("{} [{}]", base, short_hex)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pItemState {
    Queued,
    Downloading,
    Seeding,
    Paused,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct TorrentStatusInfo {
    pub info_hash: [u8; 20],
    pub state: P2pItemState,
    pub progress: f32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub peers_connected: usize,
    pub output_folder: Option<PathBuf>,
}

enum P2pCommand {
    StartOrResume { info_hash: [u8; 20], title: String },
    Pause { info_hash: [u8; 20] },
    Remove { info_hash: [u8; 20], delete_files: bool },
    PowerChanged { external_power: bool },
}

pub struct P2pManager {
    tx: mpsc::UnboundedSender<P2pCommand>,
    statuses: Arc<RwLock<HashMap<[u8; 20], TorrentStatusInfo>>>,
    engine_running: Arc<std::sync::atomic::AtomicBool>,
    external_power: Arc<std::sync::atomic::AtomicBool>,
    pub downloads_dir: PathBuf,
}

fn has_persisted_torrents(state_dir: &std::path::Path) -> bool {
    let Ok(rd) = std::fs::read_dir(state_dir) else { return false; };
    rd.flatten().any(|e| e.metadata().map(|m| m.is_file() && m.len() > 20).unwrap_or(false))
}

async fn run_p2p_session(
    dl_bg: PathBuf,
    sd_bg: PathBuf,
    st_bg: Arc<RwLock<HashMap<[u8; 20], TorrentStatusInfo>>>,
    pwr_bg: Arc<std::sync::atomic::AtomicBool>,
    rx: &mut mpsc::UnboundedReceiver<P2pCommand>,
    initial_cmds: &mut Vec<P2pCommand>,
) {
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let mut opts = SessionOptions::default();
    opts.disable_dht = false;
    opts.disable_dht_persistence = false;
    opts.dht_config = Some(PersistentDhtConfig {
        config_filename: Some(sd_bg.join("dht.json")),
        ..Default::default()
    });
    opts.listen_port_range = Some(6881..6899);
    opts.trackers = [
        "http://t-ru.org",
        "http://t-ru.org",
        "http://t-ru.org",
        "http://t-ru.org",
        "http://retracker.local",
        "udp://tracker.opentrackr.org:1337/announce",
        "udp://open.stealth.si:80/announce",
        "udp://tracker.torrent.eu.org:451/announce",
        "udp://://openbittorrent.com",
        "udp://://desync.com",
    ]
    .iter()
    .filter_map(|u| u.parse().ok())
    .collect();
    let fallback_trackers = opts.trackers.clone();
    opts.persistence = Some(SessionPersistenceConfig::Json { folder: Some(sd_bg) });

    let session = match Session::new_with_opts(dl_bg.clone(), opts).await {
        Ok(s) => s,
        Err(_) => {
            let mut fb = SessionOptions::default();
            fb.disable_dht = false;
            fb.disable_dht_persistence = true;
            fb.listen_port_range = Some(6881..6899);
            fb.trackers = fallback_trackers;
            let Ok(s) = Session::new_with_opts(dl_bg.clone(), fb).await else { return; };
            s
        }
    };

    let init_h = std::sync::Mutex::new(HashMap::<[u8; 20], Arc<ManagedTorrent>>::new());
    session.with_torrents(|it| {
        let mut g = init_h.lock().unwrap();
        for (_, h) in it { g.insert(h.info_hash().0, h.clone()); }
    });
    let mut handles = init_h.into_inner().unwrap();
    let mut idle_since: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(800));

    loop {
        while let Some(cmd) = initial_cmds.pop() {
            match cmd {
                P2pCommand::StartOrResume { info_hash, title } => {
                    if !pwr_bg.load(Ordering::Relaxed) {
                        st_bg.write().unwrap().insert(info_hash, TorrentStatusInfo {
                            info_hash, state: P2pItemState::Error("Подключите зарядное устройство".into()),
                            progress: 0.0, downloaded_bytes: 0, total_bytes: 0,
                            download_speed_bps: 0, upload_speed_bps: 0, peers_connected: 0, output_folder: None,
                        });
                        continue;
                    }
                    idle_since = None;
                    if let Some(h) = handles.get(&info_hash) {
                        let _ = session.unpause(h).await;
                    } else {
                        let book_dir = dl_bg.join(sanitize_book_folder(&title, &info_hash));
                        let _ = std::fs::create_dir_all(&book_dir);
                        st_bg.write().unwrap().insert(info_hash, TorrentStatusInfo {
                            info_hash, state: P2pItemState::Queued, progress: 0.0,
                            downloaded_bytes: 0, total_bytes: 0, download_speed_bps: 0,
                            upload_speed_bps: 0, peers_connected: 0, output_folder: Some(book_dir.clone()),
                        });
                        let magnet = generate_magnet(&info_hash, &title);
                        let add_opts = AddTorrentOptions {
                            overwrite: true, output_folder: Some(book_dir.to_string_lossy().to_string()), ..Default::default()
                        };
                        if let Ok(AddTorrentResponse::Added(_, h)) | Ok(AddTorrentResponse::AlreadyManaged(_, h)) =
                            session.add_torrent(AddTorrent::from_url(magnet), Some(add_opts)).await
                        {
                            handles.insert(info_hash, h);
                        }
                    }
                }
                P2pCommand::Pause { info_hash } => {
                    if let Some(h) = handles.get(&info_hash) { let _ = session.pause(h).await; }
                }
                P2pCommand::Remove { info_hash, delete_files } => {
                    handles.remove(&info_hash);
                    let _ = session.delete(TorrentIdOrHash::Hash(Id20::new(info_hash)), delete_files).await;
                    st_bg.write().unwrap().remove(&info_hash);
                }
                P2pCommand::PowerChanged { external_power: p } => {
                    pwr_bg.store(p, Ordering::Relaxed);
                    if !p {
                        for h in handles.values() { let _ = session.pause(h).await; }
                    }
                }
            }
        }

        tokio::select! {
            maybe_cmd = rx.recv() => {
                match maybe_cmd { Some(c) => initial_cmds.push(c), None => break }
            }
            _ = tick.tick() => {
                let on_ac = pwr_bg.load(Ordering::Relaxed);
                if !on_ac {
                    for h in handles.values() {
                        if !matches!(h.stats().state, TorrentStatsState::Paused) { let _ = session.pause(h).await; }
                    }
                }
                let mut any_active = false;
                {
                    let mut map = st_bg.write().unwrap();
                    for (ih, h) in &handles {
                        let stats = h.stats();
                        let (total, done) = (stats.total_bytes, stats.progress_bytes);
                        let progress = if total > 0 { (done as f64 / total as f64) as f32 } else { 0.0 };
                        let (dl_bps, ul_bps, peers) = if let Some(live) = &stats.live {
                            ((live.download_speed.mbps * 1_048_576.0) as u64, (live.upload_speed.mbps * 1_048_576.0) as u64, live.snapshot.peer_stats.live)
                        } else { (0, 0, 0) };
                        let state = match stats.state {
                            TorrentStatsState::Initializing => P2pItemState::Queued,
                            TorrentStatsState::Paused => P2pItemState::Paused,
                            TorrentStatsState::Error => P2pItemState::Error(stats.error.unwrap_or_else(|| "Ошибка".into())),
                            TorrentStatsState::Live => if stats.finished { P2pItemState::Seeding } else { P2pItemState::Downloading },
                        };
                        if matches!(state, P2pItemState::Queued | P2pItemState::Downloading | P2pItemState::Seeding) {
                            any_active = true;
                        }
                        let out_dir = map.get(ih).and_then(|s| s.output_folder.clone()).or_else(|| Some(dl_bg.clone()));
                        map.insert(*ih, TorrentStatusInfo {
                            info_hash: *ih, state, progress, downloaded_bytes: done, total_bytes: total,
                            download_speed_bps: dl_bps, upload_speed_bps: ul_bps, peers_connected: peers, output_folder: out_dir,
                        });
                    }
                }
                if !on_ac { break; }
                if !any_active {
                    let start_idle = *idle_since.get_or_insert_with(Instant::now);
                    if start_idle.elapsed() >= Duration::from_secs(15) { break; }
                } else {
                    idle_since = None;
                }
            }
        }
    }
    drop(handles);
    let _ = session.stop().await;
}

impl P2pManager {
    pub fn start(downloads_dir: PathBuf, state_dir: PathBuf) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let _ = std::fs::create_dir_all(&downloads_dir);
        let _ = std::fs::create_dir_all(&state_dir);

        let (tx, mut rx) = mpsc::unbounded_channel::<P2pCommand>();
        let statuses: Arc<RwLock<HashMap<[u8; 20], TorrentStatusInfo>>> = Arc::new(RwLock::new(HashMap::new()));
        let engine_running = Arc::new(AtomicBool::new(false));
        let external_power = Arc::new(AtomicBool::new(crate::android_media::is_external_power()));
        let (st_bg, dl_bg, sd_bg, run_bg, pwr_bg) = (
            Arc::clone(&statuses), downloads_dir.clone(), state_dir,
            Arc::clone(&engine_running), Arc::clone(&external_power),
        );

        std::thread::Builder::new().name("p2p-lazy-sup".into()).spawn(move || {
            #[cfg(unix)]
            unsafe {
                extern "C" { fn setpriority(which: i32, who: u32, prio: i32) -> i32; }
                let _ = setpriority(0, 0, 10);
            }
            let mut pending: Vec<P2pCommand> = Vec::new();
            let mut boot_checked = false;

            loop {
                if pending.is_empty() {
                    if !boot_checked {
                        boot_checked = true;
                        if !(pwr_bg.load(Ordering::Relaxed) && has_persisted_torrents(&sd_bg)) {
                            let Some(cmd) = rx.blocking_recv() else { break; };
                            pending.push(cmd);
                        }
                    } else {
                        let Some(cmd) = rx.blocking_recv() else { break; };
                        pending.push(cmd);
                    }
                }
                while let Ok(c) = rx.try_recv() { pending.push(c); }

                let mut need_engine = false;
                let mut cmds: Vec<P2pCommand> = Vec::new();
                for cmd in pending.drain(..) {
                    match cmd {
                        P2pCommand::PowerChanged { external_power: p } => {
                            pwr_bg.store(p, Ordering::Relaxed);
                            if p && has_persisted_torrents(&sd_bg) { need_engine = true; }
                        }
                        P2pCommand::StartOrResume { info_hash, title } => {
                            if !pwr_bg.load(Ordering::Relaxed) {
                                st_bg.write().unwrap().insert(info_hash, TorrentStatusInfo {
                                    info_hash, state: P2pItemState::Error("Подключите зарядное устройство".into()),
                                    progress: 0.0, downloaded_bytes: 0, total_bytes: 0,
                                    download_speed_bps: 0, upload_speed_bps: 0, peers_connected: 0, output_folder: None,
                                });
                            } else {
                                need_engine = true;
                                cmds.push(P2pCommand::StartOrResume { info_hash, title });
                            }
                        }
                        P2pCommand::Remove { info_hash, delete_files } => {
                            need_engine = true;
                            cmds.push(P2pCommand::Remove { info_hash, delete_files });
                        }
                        P2pCommand::Pause { info_hash } => {
                            if let Some(st) = st_bg.write().unwrap().get_mut(&info_hash) {
                                st.state = P2pItemState::Paused;
                                st.download_speed_bps = 0; st.upload_speed_bps = 0; st.peers_connected = 0;
                            }
                        }
                    }
                }
                if !need_engine { continue; }

                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .on_thread_start(|| {
                        #[cfg(unix)]
                        unsafe {
                            extern "C" { fn setpriority(which: i32, who: u32, prio: i32) -> i32; }
                            let _ = setpriority(0, 0, 10);
                        }
                    })
                    .enable_all().build() else { continue; };

                run_bg.store(true, Ordering::SeqCst);
                rt.block_on(run_p2p_session(dl_bg.clone(), sd_bg.clone(), Arc::clone(&st_bg), Arc::clone(&pwr_bg), &mut rx, &mut cmds));
                drop(rt);
                run_bg.store(false, Ordering::SeqCst);
            }
        }).expect("failed to spawn p2p supervisor thread");

        Self { tx, statuses, engine_running, external_power, downloads_dir }
    }

    pub fn set_external_power(&self, external_power: bool) {
        let prev = self.external_power.swap(external_power, std::sync::atomic::Ordering::SeqCst);
        if prev != external_power { let _ = self.tx.send(P2pCommand::PowerChanged { external_power }); }
    }
    pub fn is_external_power(&self) -> bool { self.external_power.load(std::sync::atomic::Ordering::Relaxed) }
    pub fn is_engine_running(&self) -> bool { self.engine_running.load(std::sync::atomic::Ordering::Relaxed) }

    pub fn download_or_resume(&self, info_hash: [u8; 20], title: String) {
        let _ = self.tx.send(P2pCommand::StartOrResume { info_hash, title });
    }

    pub fn pause(&self, info_hash: [u8; 20]) {
        let _ = self.tx.send(P2pCommand::Pause { info_hash });
    }

    pub fn remove(&self, info_hash: [u8; 20], delete_files: bool) {
        let _ = self.tx.send(P2pCommand::Remove { info_hash, delete_files });
    }

    pub fn get_status(&self, info_hash: &[u8; 20]) -> Option<TorrentStatusInfo> {
        self.statuses.read().ok()?.get(info_hash).cloned()
    }

    pub fn active_summary(&self) -> (usize, usize, u64, u64) {
        let Ok(map) = self.statuses.read() else { return (0, 0, 0, 0); };
        let (mut dl_cnt, mut seed_cnt, mut dl_bps, mut ul_bps) = (0, 0, 0, 0);
        for st in map.values() {
            match st.state {
                P2pItemState::Downloading | P2pItemState::Queued => {
                    dl_cnt += 1;
                    dl_bps += st.download_speed_bps;
                    ul_bps += st.upload_speed_bps;
                }
                P2pItemState::Seeding => {
                    seed_cnt += 1;
                    ul_bps += st.upload_speed_bps;
                }
                _ => {}
            }
        }
        (dl_cnt, seed_cnt, dl_bps, ul_bps)
    }
}
