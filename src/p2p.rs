use crate::p2p_engine::{DhtLiveStats, LogSink, P2pConfig, P2pEngine, PUBLIC_TRACKERS};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;

pub fn sanitize_book_folder(title: &str, info_hash: &[u8; 20]) -> String {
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
        return format!("book_{}", short_hex);
    }
    let base: String = trimmed.chars().take(80).collect::<String>().trim().trim_matches('.').to_string();
    if base.is_empty() { format!("book_{}", short_hex) } else { format!("{} [{}]", base, short_hex) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pItemState {
    Queued,
    ResolvingMetadata,
    Checking,
    Downloading,
    Seeding,
    Paused,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct TorrentStatusInfo {
    pub info_hash: [u8; 20],
    pub title: String,
    pub state: P2pItemState,
    pub progress: f32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub peers_connected: usize,
    pub peers_connecting: usize,
    pub peers_seen: usize,
    pub chapters_ready: usize,
    pub chapters_total: usize,
    pub output_folder: Option<PathBuf>,
}

enum P2pCommand {
    StartOrResume { info_hash: [u8; 20], title: String, allow_on_battery: bool },
    Pause { info_hash: [u8; 20] },
    Remove { info_hash: [u8; 20], delete_files: bool },
    PowerChanged { external_power: bool },
    SetDownloadsDir { dir: PathBuf },
}

pub struct P2pManager {
    tx: mpsc::UnboundedSender<P2pCommand>,
    statuses: Arc<RwLock<HashMap<[u8; 20], TorrentStatusInfo>>>,
    engine_running: Arc<AtomicBool>,
    external_power: Arc<AtomicBool>,
    allow_battery_downloads: Arc<AtomicBool>,
    dht_good_nodes: Arc<AtomicUsize>,
    dht_total_nodes: Arc<AtomicUsize>,
    dht_requests: Arc<AtomicUsize>,
    pub downloads_dir: PathBuf,
}

fn parse_hash20(hex_str: &str) -> Option<[u8; 20]> {
    let bytes = hex::decode(hex_str.trim()).ok()?;
    if bytes.len() != 20 { return None; }
    let mut out = [0u8; 20];
    out.copy_from_slice(&bytes);
    Some(out)
}

fn blank_status(info_hash: [u8; 20], title: String, state: P2pItemState) -> TorrentStatusInfo {
    TorrentStatusInfo {
        info_hash, title, state, progress: 0.0, downloaded_bytes: 0, total_bytes: 0,
        download_speed_bps: 0, upload_speed_bps: 0, peers_connected: 0, peers_connecting: 0,
        peers_seen: 0, chapters_ready: 0, chapters_total: 0, output_folder: None,
    }
}
async fn run_p2p_session(
    dl_bg: PathBuf,
    sd_bg: PathBuf,
    st_bg: Arc<RwLock<HashMap<[u8; 20], TorrentStatusInfo>>>,
    pwr_bg: Arc<AtomicBool>,
    bat_ok_bg: Arc<AtomicBool>,
    dht_good_nodes_bg: Arc<AtomicUsize>,
    dht_total_nodes_bg: Arc<AtomicUsize>,
    dht_requests_bg: Arc<AtomicUsize>,
    rx: &mut mpsc::UnboundedReceiver<P2pCommand>,
    initial_cmds: &mut Vec<P2pCommand>,
) {
    let cfg = P2pConfig {
        download_dir: dl_bg.clone(),
        state_dir: sd_bg.clone(),
        ipv4_only: true,
        enable_utp: true,
        enable_upnp: true,
        enable_lsd: true,
        peer_limit: 60,
        resolve_timeout: Duration::from_secs(35),
        resolve_max_attempts: 3,
        sequential_window: 3,
        trackers: PUBLIC_TRACKERS.iter().map(|s| (*s).to_string()).collect(),
    };
    let engine = match P2pEngine::start(cfg, LogSink::new(256)).await {
        Ok(e) => e,
        Err(err) => {
            let msg = format!("Ошибка запуска P2P: {:#}", err);
            crate::audio::android_log(&format!("[P2P] {}", msg));
            let mut map = st_bg.write().unwrap();
            for st in map.values_mut() {
                st.state = P2pItemState::Error(msg.clone());
            }
            return;
        }
    };

    let mut next_index: usize = 1000;
    let mut index_by_hash: HashMap<[u8; 20], usize> = HashMap::new();
    let mut paused_by_user: HashSet<[u8; 20]> = HashSet::new();
    let mut battery_allowed_hashes: HashSet<[u8; 20]> = HashSet::new();
    let mut pending = std::mem::take(initial_cmds);
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    if pwr_bg.load(Ordering::Relaxed) {
        engine.resume_all().await;
    }

    loop {
        for cmd in pending.drain(..) {
            match cmd {
                P2pCommand::PowerChanged { external_power } => {
                    pwr_bg.store(external_power, Ordering::SeqCst);
                    if external_power {
                        bat_ok_bg.store(false, Ordering::SeqCst);
                        battery_allowed_hashes.clear();
                        engine.resume_all().await;
                        for h in &paused_by_user {
                            engine.pause_by_hash(&hex::encode_upper(h)).await;
                        }
                    } else {
                        for snap in engine.snapshots() {
                            let Some(h20) = parse_hash20(&snap.hash) else { continue; };
                            let done = snap.total_bytes > 0 && snap.progress_bytes >= snap.total_bytes;
                            if done || !battery_allowed_hashes.contains(&h20) {
                                battery_allowed_hashes.remove(&h20);
                                engine.pause_by_hash(&snap.hash).await;
                            }
                        }
                    }
                }
                P2pCommand::StartOrResume { info_hash, title, allow_on_battery } => {
                    if allow_on_battery {
                        bat_ok_bg.store(true, Ordering::SeqCst);
                        battery_allowed_hashes.insert(info_hash);
                    }
                    let on_ac = pwr_bg.load(Ordering::Relaxed);
                    if !on_ac && !battery_allowed_hashes.contains(&info_hash) {
                        st_bg.write().unwrap().insert(
                            info_hash,
                            blank_status(info_hash, title, P2pItemState::Error("Подключите зарядное устройство".into())),
                        );
                        continue;
                    }
                    crate::android_media::request_battery_optimization_exemption();
                    paused_by_user.remove(&info_hash);
                    let hash_hex = hex::encode_upper(info_hash);
                    let folder = sanitize_book_folder(&title, &info_hash);
                    if !engine.resume_by_hash(&hash_hex).await {
                        let idx = *index_by_hash.entry(info_hash).or_insert_with(|| { let i = next_index; next_index += 1; i });
                        engine.spawn_add_magnet_in_folder(idx, &hash_hex, folder);
                    }
                }
                P2pCommand::Pause { info_hash } => {
                    paused_by_user.insert(info_hash);
                    battery_allowed_hashes.remove(&info_hash);
                    engine.pause_by_hash(&hex::encode_upper(info_hash)).await;
                    if let Some(st) = st_bg.write().unwrap().get_mut(&info_hash) {
                        st.state = P2pItemState::Paused;
                        st.download_speed_bps = 0; st.upload_speed_bps = 0;
                        st.peers_connected = 0; st.peers_connecting = 0;
                    }
                }
                P2pCommand::Remove { info_hash, delete_files } => {
                    paused_by_user.remove(&info_hash);
                    battery_allowed_hashes.remove(&info_hash);
                    index_by_hash.remove(&info_hash);
                    engine.remove_by_hash(&hex::encode_upper(info_hash), delete_files).await;
                    st_bg.write().unwrap().remove(&info_hash);
                }
                P2pCommand::SetDownloadsDir { dir } => { engine.set_download_dir(dir).await; }
            }
        }

        let on_ac_now = pwr_bg.load(Ordering::Relaxed);
        if !on_ac_now && battery_allowed_hashes.is_empty() && pending.is_empty() {
            bat_ok_bg.store(false, Ordering::SeqCst);
            let mut map = st_bg.write().unwrap();
            for st in map.values_mut() {
                if !matches!(st.state, P2pItemState::Error(_)) {
                    st.state = P2pItemState::Paused;
                    st.download_speed_bps = 0;
                    st.upload_speed_bps = 0;
                    st.peers_connected = 0;
                    st.peers_connecting = 0;
                }
            }
            break;
        }

        tokio::select! {
            maybe_cmd = rx.recv() => match maybe_cmd {
                Some(cmd) => {
                    pending.push(cmd);
                    while let Ok(more) = rx.try_recv() { pending.push(more); }
                }
                None => break,
            },
            _ = tick.tick() => {
                engine.tick_maintenance().await;
                let dht = engine.dht_stats_raw().await;
                dht_good_nodes_bg.store(dht.good_nodes, Ordering::Relaxed);
                dht_total_nodes_bg.store(dht.total_nodes, Ordering::Relaxed);
                dht_requests_bg.store(dht.outstanding_requests, Ordering::Relaxed);
                let on_ac = pwr_bg.load(Ordering::Relaxed);
                let snaps = engine.snapshots();
                let mut to_pause_on_battery: Vec<String> = Vec::new();
                {
                    let mut map = st_bg.write().unwrap();
                    for snap in snaps {
                        let Some(h20) = parse_hash20(&snap.hash) else { continue; };
                        let existing_title = map.get(&h20).map(|s| s.title.clone()).unwrap_or_default();
                        let title = if !matches!(snap.name.as_str(), "resolving magnet..." | "<no metadata>" | "<unnamed>") {
                            snap.name.clone()
                        } else if !existing_title.is_empty() {
                            existing_title
                        } else {
                            snap.name.clone()
                        };
                        let is_complete = snap.total_bytes > 0 && snap.progress_bytes >= snap.total_bytes;
                        let forbid_on_battery = !on_ac && (is_complete || !battery_allowed_hashes.contains(&h20));
                        if forbid_on_battery {
                            battery_allowed_hashes.remove(&h20);
                            if !snap.state.contains("Paused") {
                                to_pause_on_battery.push(snap.hash.clone());
                            }
                        }
                        let state = if paused_by_user.contains(&h20) || forbid_on_battery {
                            P2pItemState::Paused
                        } else if let Some(err) = &snap.error {
                            P2pItemState::Error(err.clone())
                        } else if snap.state.starts_with("Resolving") {
                            P2pItemState::ResolvingMetadata
                        } else if snap.state.starts_with("Dead") {
                            P2pItemState::Error("Пиры не найдены".into())
                        } else if snap.state.contains("Initializing") || snap.state.contains("Checking") {
                            P2pItemState::Checking
                        } else if snap.state.contains("Paused") {
                            P2pItemState::Paused
                        } else if is_complete {
                            P2pItemState::Seeding
                        } else {
                            P2pItemState::Downloading
                        };
                        map.insert(h20, TorrentStatusInfo {
                            info_hash: h20, title, state,
                            progress: (snap.progress_pct / 100.0) as f32,
                            downloaded_bytes: snap.progress_bytes,
                            total_bytes: snap.total_bytes,
                            download_speed_bps: if forbid_on_battery { 0 } else { ((snap.download_mbps * 1_000_000.0) / 8.0) as u64 },
                            upload_speed_bps: if forbid_on_battery { 0 } else { ((snap.upload_mbps * 1_000_000.0) / 8.0) as u64 },
                            peers_connected: if forbid_on_battery { 0 } else { snap.peers_live as usize },
                            peers_connecting: if forbid_on_battery { 0 } else { snap.peers_connecting as usize },
                            peers_seen: if forbid_on_battery { 0 } else { snap.peers_seen as usize },
                            chapters_ready: snap.chapters_ready,
                            chapters_total: snap.chapters_total,
                            output_folder: Some(snap.output_folder),
                        });
                    }
                }
                for h_str in to_pause_on_battery {
                    engine.pause_by_hash(&h_str).await;
                }
                if !on_ac && battery_allowed_hashes.is_empty() {
                    bat_ok_bg.store(false, Ordering::SeqCst);
                    break;
                }
            }
        }
    }
    engine.shutdown().await;
}
impl P2pManager {
    pub fn start(downloads_dir: PathBuf, state_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&downloads_dir);
        let _ = std::fs::create_dir_all(&state_dir);

        let (tx, mut rx) = mpsc::unbounded_channel::<P2pCommand>();
        let statuses = Arc::new(RwLock::new(HashMap::new()));
        let engine_running = Arc::new(AtomicBool::new(false));
        let external_power = Arc::new(AtomicBool::new(crate::android_media::is_external_power()));
        let allow_battery_downloads = Arc::new(AtomicBool::new(false));
        let dht_good_nodes = Arc::new(AtomicUsize::new(0));
        let dht_total_nodes = Arc::new(AtomicUsize::new(0));
        let dht_requests = Arc::new(AtomicUsize::new(0));

        let (st_bg, mut dl_bg, sd_bg, run_bg, pwr_bg, bat_ok_bg, dn_good_bg, dn_total_bg, dr_bg) = (
            Arc::clone(&statuses), downloads_dir.clone(), state_dir,
            Arc::clone(&engine_running), Arc::clone(&external_power),
            Arc::clone(&allow_battery_downloads), Arc::clone(&dht_good_nodes),
            Arc::clone(&dht_total_nodes), Arc::clone(&dht_requests),
        );
        std::thread::Builder::new().name("p2p-lazy-sup".into()).spawn(move || {
            #[cfg(unix)]
            unsafe {
                extern "C" { fn setpriority(which: i32, who: u32, prio: i32) -> i32; }
                let _ = setpriority(0, 0, 10);
            }
            let mut pending: Vec<P2pCommand> = Vec::new();
            let has_saved_torrents = || {
                sd_bg.join("session.json").exists()
                    || !st_bg.read().map(|m| m.is_empty()).unwrap_or(true)
            };
            if pwr_bg.load(Ordering::Relaxed) && has_saved_torrents() {
                pending.push(P2pCommand::PowerChanged { external_power: true });
            }
            loop {
                if pending.is_empty() {
                    let Some(cmd) = rx.blocking_recv() else { break; };
                    pending.push(cmd);
                }
                while let Ok(c) = rx.try_recv() { pending.push(c); }

                let mut need_engine = false;
                let mut cmds = Vec::new();
                for cmd in pending.drain(..) {
                    match cmd {
                        P2pCommand::PowerChanged { external_power: p } => {
                            pwr_bg.store(p, Ordering::Relaxed);
                            if p {
                                bat_ok_bg.store(false, Ordering::Relaxed);
                                if has_saved_torrents() {
                                    need_engine = true;
                                }
                            }
                        }
                        P2pCommand::StartOrResume { info_hash, title, allow_on_battery } => {
                            if allow_on_battery { bat_ok_bg.store(true, Ordering::Relaxed); }
                            if !pwr_bg.load(Ordering::Relaxed) && !bat_ok_bg.load(Ordering::Relaxed) {
                                st_bg.write().unwrap().insert(
                                    info_hash,
                                    blank_status(info_hash, title, P2pItemState::Error("Подключите зарядное устройство".into())),
                                );
                            } else {
                                need_engine = true;
                                cmds.push(P2pCommand::StartOrResume { info_hash, title, allow_on_battery });
                            }
                        }
                        P2pCommand::Remove { info_hash, delete_files } => {
                            need_engine = true;
                            cmds.push(P2pCommand::Remove { info_hash, delete_files });
                        }
                        P2pCommand::Pause { info_hash } => {
                            if let Some(st) = st_bg.write().unwrap().get_mut(&info_hash) {
                                st.state = P2pItemState::Paused;
                                st.download_speed_bps = 0; st.upload_speed_bps = 0;
                                st.peers_connected = 0; st.peers_connecting = 0; st.peers_seen = 0;
                            }
                        }
                        P2pCommand::SetDownloadsDir { dir } => {
                            let _ = std::fs::create_dir_all(&dir);
                            dl_bg = dir;
                        }
                    }
                }
                if !need_engine { continue; }

                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build() else { continue; };

                run_bg.store(true, Ordering::SeqCst);
                rt.block_on(run_p2p_session(
                    dl_bg.clone(), sd_bg.clone(), Arc::clone(&st_bg),
                    Arc::clone(&pwr_bg), Arc::clone(&bat_ok_bg),
                    Arc::clone(&dn_good_bg), Arc::clone(&dn_total_bg), Arc::clone(&dr_bg),
                    &mut rx, &mut cmds,
                ));
                drop(rt);
                run_bg.store(false, Ordering::SeqCst);
                dn_good_bg.store(0, Ordering::Relaxed);
                dn_total_bg.store(0, Ordering::Relaxed);
                dr_bg.store(0, Ordering::Relaxed);
            }
        }).expect("failed to spawn p2p supervisor thread");

        Self {
            tx,
            statuses,
            engine_running,
            external_power,
            allow_battery_downloads,
            dht_good_nodes,
            dht_total_nodes,
            dht_requests,
            downloads_dir,
        }
    }

    pub fn set_external_power(&self, external_power: bool) {
        if self.external_power.swap(external_power, Ordering::SeqCst) != external_power {
            let _ = self.tx.send(P2pCommand::PowerChanged { external_power });
        }
    }
    pub fn is_external_power(&self) -> bool { self.external_power.load(Ordering::Relaxed) }
    pub fn is_engine_running(&self) -> bool { self.engine_running.load(Ordering::Relaxed) }
    pub fn is_battery_download_allowed(&self) -> bool { self.allow_battery_downloads.load(Ordering::Relaxed) }
    pub fn dht_stats(&self) -> DhtLiveStats {
        DhtLiveStats {
            good_nodes: self.dht_good_nodes.load(Ordering::Relaxed),
            total_nodes: self.dht_total_nodes.load(Ordering::Relaxed),
            outstanding_requests: self.dht_requests.load(Ordering::Relaxed),
        }
    }
    pub fn download_or_resume(&self, info_hash: [u8; 20], title: String, allow_on_battery: bool) {
        if allow_on_battery { self.allow_battery_downloads.store(true, Ordering::SeqCst); }
        if let Ok(mut map) = self.statuses.write() {
            map.entry(info_hash)
                .and_modify(|st| { st.state = P2pItemState::Queued; if st.title.is_empty() { st.title = title.clone(); } })
                .or_insert_with(|| blank_status(info_hash, title.clone(), P2pItemState::Queued));
        }
        let _ = self.tx.send(P2pCommand::StartOrResume { info_hash, title, allow_on_battery });
    }

    pub fn has_any_status(&self) -> bool { self.statuses.read().map(|m| !m.is_empty()).unwrap_or(false) }
    pub fn pause(&self, info_hash: [u8; 20]) { let _ = self.tx.send(P2pCommand::Pause { info_hash }); }
    pub fn remove(&self, info_hash: [u8; 20], delete_files: bool) {
        if let Ok(mut map) = self.statuses.write() { map.remove(&info_hash); }
        let _ = self.tx.send(P2pCommand::Remove { info_hash, delete_files });
    }
    pub fn set_downloads_dir(&self, dir: PathBuf) { let _ = self.tx.send(P2pCommand::SetDownloadsDir { dir }); }
    pub fn get_status(&self, info_hash: &[u8; 20]) -> Option<TorrentStatusInfo> { self.statuses.read().ok()?.get(info_hash).cloned() }
    pub fn all_statuses(&self) -> Vec<TorrentStatusInfo> { self.statuses.read().map(|m| m.values().cloned().collect()).unwrap_or_default() }

    pub fn active_summary(&self) -> (usize, usize, u64, u64) {
        let Ok(map) = self.statuses.read() else { return (0, 0, 0, 0); };
        let (mut dl_cnt, mut seed_cnt, mut dl_bps, mut ul_bps) = (0, 0, 0, 0);
        for st in map.values() {
            match st.state {
                P2pItemState::Downloading | P2pItemState::ResolvingMetadata | P2pItemState::Checking => {
                    dl_cnt += 1; dl_bps += st.download_speed_bps; ul_bps += st.upload_speed_bps;
                }
                P2pItemState::Seeding => { seed_cnt += 1; ul_bps += st.upload_speed_bps; }
                _ => {}
            }
        }
        (dl_cnt, seed_cnt, dl_bps, ul_bps)
    }
}