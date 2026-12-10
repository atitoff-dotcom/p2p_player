use crate::catalog::generate_magnet;
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::{Id20, PersistentDhtConfig};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, PeerConnectionOptions,
    Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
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
    pub title: String,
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
    StartOrResume { info_hash: [u8; 20], title: String, allow_on_battery: bool },
    Pause { info_hash: [u8; 20] },
    Remove { info_hash: [u8; 20], delete_files: bool },
    PowerChanged { external_power: bool },
    SetDownloadsDir { dir: PathBuf },
}

pub struct P2pManager {
    tx: mpsc::UnboundedSender<P2pCommand>,
    statuses: Arc<RwLock<HashMap<[u8; 20], TorrentStatusInfo>>>,
    engine_running: Arc<std::sync::atomic::AtomicBool>,
    external_power: Arc<std::sync::atomic::AtomicBool>,
    allow_battery_downloads: Arc<std::sync::atomic::AtomicBool>,
    pub downloads_dir: PathBuf,
}

fn has_persisted_torrents(state_dir: &std::path::Path) -> bool {
    let Ok(rd) = std::fs::read_dir(state_dir) else { return false; };
    rd.flatten().any(|e| e.metadata().map(|m| m.is_file() && m.len() > 20).unwrap_or(false))
}

async fn run_p2p_session(
    mut dl_bg: PathBuf,
    sd_bg: PathBuf,
    st_bg: Arc<RwLock<HashMap<[u8; 20], TorrentStatusInfo>>>,
    pwr_bg: Arc<std::sync::atomic::AtomicBool>,
    bat_ok_bg: Arc<std::sync::atomic::AtomicBool>,
    rx: &mut mpsc::UnboundedReceiver<P2pCommand>,
    initial_cmds: &mut Vec<P2pCommand>,
) {
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let mut opts = SessionOptions::default();
    opts.disable_dht = false;
    opts.disable_dht_persistence = false;
    opts.enable_upnp_port_forwarding = false;
    opts.fastresume = true;
    opts.dht_config = Some(PersistentDhtConfig {
        config_filename: Some(sd_bg.join("dht.json")),
        ..Default::default()
    });
    opts.listen_port_range = Some(6881..6899);
    opts.peer_opts = Some(PeerConnectionOptions {
        connect_timeout: Some(Duration::from_secs(10)),
        read_write_timeout: Some(Duration::from_secs(15)),
        ..Default::default()
    });
    opts.trackers = [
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
    ]
    .iter()
    .filter_map(|u| u.parse().ok())
    .collect();
    let fallback_trackers = opts.trackers.clone();
    opts.persistence = Some(SessionPersistenceConfig::Json { folder: Some(sd_bg) });

    struct MulticastGuard;
    impl Drop for MulticastGuard {
        fn drop(&mut self) {
            crate::android_media::set_multicast_lock(false);
            crate::android_media::set_p2p_active(false);
        }
    }
    crate::android_media::set_multicast_lock(true);
    crate::android_media::set_p2p_active(true);
    let _mcast_guard = MulticastGuard;
    let session = match Session::new_with_opts(dl_bg.clone(), opts).await {
        Ok(s) => s,
        Err(e1) => {
            tracing::error!("[P2P] Session init failed (primary): {:?}", e1);
            let mut fb = SessionOptions::default();
            fb.disable_dht = false;
            fb.disable_dht_persistence = true;
            fb.enable_upnp_port_forwarding = false;
            fb.fastresume = true;
            fb.listen_port_range = None;
            fb.peer_opts = Some(PeerConnectionOptions {
                connect_timeout: Some(Duration::from_secs(10)),
                read_write_timeout: Some(Duration::from_secs(15)),
                ..Default::default()
            });
            fb.trackers = fallback_trackers;
            match Session::new_with_opts(dl_bg.clone(), fb).await {
                Ok(s) => s,
                Err(e2) => {
                    let msg = format!("P2P init: {}", e2);
                    tracing::error!("[P2P] Session init failed (fallback): {:?}", e2);
                    let mut map = st_bg.write().unwrap();
                    for cmd in initial_cmds.drain(..) {
                        if let P2pCommand::StartOrResume { info_hash, title, .. } = cmd {
                            map.insert(info_hash, TorrentStatusInfo {
                                info_hash, title, state: P2pItemState::Error(msg.clone()),
                                progress: 0.0, downloaded_bytes: 0, total_bytes: 0,
                                download_speed_bps: 0, upload_speed_bps: 0, peers_connected: 0, output_folder: None,
                            });
                        }
                    }
                    return;
                }
            }
        }
    };

    if let Some(listen_port) = session.tcp_listen_port() {
        tokio::spawn(spawn_custom_upnp_mapper(listen_port));
    }
    let init_h = std::sync::Mutex::new(HashMap::<[u8; 20], Arc<ManagedTorrent>>::new());
    session.with_torrents(|it| {
        let mut g = init_h.lock().unwrap();
        for (_, h) in it { g.insert(h.info_hash().0, h.clone()); }
    });
    let mut handles = init_h.into_inner().unwrap();
    let mut idle_since: Option<Instant> = None;
    tracing::info!("[P2P] Session ready (downloads={}, restored_torrents={})", dl_bg.display(), handles.len());
    let mut tick = tokio::time::interval(Duration::from_millis(800));
    let mut last_telemetry = Instant::now() - Duration::from_secs(10);

    loop {
        for cmd in initial_cmds.drain(..) {
            match cmd {
                P2pCommand::StartOrResume { info_hash, title, allow_on_battery } => {
                    if allow_on_battery { bat_ok_bg.store(true, Ordering::Relaxed); }
                    if !pwr_bg.load(Ordering::Relaxed) && !bat_ok_bg.load(Ordering::Relaxed) {
                        st_bg.write().unwrap().insert(info_hash, TorrentStatusInfo {
                            info_hash, title, state: P2pItemState::Error("Подключите зарядное устройство".into()),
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
                            info_hash, title: title.clone(), state: P2pItemState::Queued, progress: 0.0,
                            downloaded_bytes: 0, total_bytes: 0, download_speed_bps: 0,
                            upload_speed_bps: 0, peers_connected: 0, output_folder: Some(book_dir.clone()),
                        });
                        let magnet = generate_magnet(&info_hash, &title);
                        let add_opts = AddTorrentOptions {
                            overwrite: true, output_folder: Some(book_dir.to_string_lossy().to_string()), ..Default::default()
                        };
                        match session.add_torrent(AddTorrent::from_url(magnet), Some(add_opts)).await {
                            Ok(AddTorrentResponse::Added(_, h)) | Ok(AddTorrentResponse::AlreadyManaged(_, h)) => {
                                handles.insert(info_hash, h);
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::error!("[P2P] add_torrent failed: {:?}", e);
                                st_bg.write().unwrap().insert(info_hash, TorrentStatusInfo {
                                    info_hash, title, state: P2pItemState::Error(format!("Торрент: {}", e)),
                                    progress: 0.0, downloaded_bytes: 0, total_bytes: 0,
                                    download_speed_bps: 0, upload_speed_bps: 0, peers_connected: 0, output_folder: Some(book_dir),
                                });
                            }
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
                    if p {
                        bat_ok_bg.store(false, Ordering::Relaxed);
                    } else if !bat_ok_bg.load(Ordering::Relaxed) {
                        for h in handles.values() { let _ = session.pause(h).await; }
                    }
                }
                P2pCommand::SetDownloadsDir { dir } => {
                    let _ = std::fs::create_dir_all(&dir);
                    dl_bg = dir;
                }
            }
        }

        tokio::select! {
            maybe_cmd = rx.recv() => {
                match maybe_cmd { Some(c) => initial_cmds.push(c), None => break }
            }
            _ = tick.tick() => {
                let on_ac = pwr_bg.load(Ordering::Relaxed);
                let can_run = on_ac || bat_ok_bg.load(Ordering::Relaxed);
                if !can_run {
                    for h in handles.values() {
                        if !matches!(h.stats().state, TorrentStatsState::Paused) { let _ = session.pause(h).await; }
                    }
                }
                let mut any_active = false;
                let emit_telemetry = !handles.is_empty() && last_telemetry.elapsed() >= Duration::from_secs(5);
                if emit_telemetry { last_telemetry = Instant::now(); }
                {
                    let mut map = st_bg.write().unwrap();
                    for (ih, h) in &handles {
                        let stats = h.stats();
                        let (total, done) = (stats.total_bytes, stats.progress_bytes);
                        let progress = if total > 0 { (done as f64 / total as f64) as f32 } else { 0.0 };
                        let (dl_bps, ul_bps, peers) = if let Some(live) = &stats.live {
                            let ps = &live.snapshot.peer_stats;
                            if emit_telemetry {
                                tracing::info!(
                                    "[P2P] {} state={:?} {:.1}% ({}/{}) dl={:.2}MB/s ul={:.2}MB/s peers(live={}, conn={}, queued={}, seen={}, dead={})",
                                    hex::encode(&ih[..4]),
                                    stats.state,
                                    progress * 100.0,
                                    done,
                                    total,
                                    live.download_speed.mbps,
                                    live.upload_speed.mbps,
                                    ps.live,
                                    ps.connecting,
                                    ps.queued,
                                    ps.seen,
                                    ps.dead
                                );
                            }
                            ((live.download_speed.mbps * 1_048_576.0) as u64, (live.upload_speed.mbps * 1_048_576.0) as u64, ps.live)
                        } else {
                            if emit_telemetry {
                                tracing::info!("[P2P] {} state={:?} (initializing/no live stats)", hex::encode(&ih[..4]), stats.state);
                            }
                            (0, 0, 0)
                        };
                        let state = match stats.state {
                            TorrentStatsState::Initializing => P2pItemState::Queued,
                            TorrentStatsState::Paused => P2pItemState::Paused,
                            TorrentStatsState::Error => P2pItemState::Error(stats.error.unwrap_or_else(|| "Ошибка".into())),
                            TorrentStatsState::Live => if stats.finished { P2pItemState::Seeding } else { P2pItemState::Downloading },
                        };
                        if matches!(state, P2pItemState::Queued | P2pItemState::Downloading | P2pItemState::Seeding) {
                            any_active = true;
                        }
                        let prev_entry = map.get(ih);
                        let out_dir = prev_entry.and_then(|s| s.output_folder.clone()).or_else(|| Some(dl_bg.clone()));
                        let title = prev_entry
                            .map(|s| s.title.clone())
                            .filter(|t| !t.is_empty())
                            .or_else(|| h.name())
                            .unwrap_or_else(|| hex::encode(&ih[..4]));
                        map.insert(*ih, TorrentStatusInfo {
                            info_hash: *ih, title, state, progress, downloaded_bytes: done, total_bytes: total,
                            download_speed_bps: dl_bps, upload_speed_bps: ul_bps, peers_connected: peers, output_folder: out_dir,
                        });
                    }
                }
                if !can_run { break; }
                if !any_active {
                    let start_idle = *idle_since.get_or_insert_with(Instant::now);
                    if start_idle.elapsed() >= Duration::from_secs(15) {
                        if !on_ac { bat_ok_bg.store(false, Ordering::Relaxed); }
                        break;
                    }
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
        let allow_battery_downloads = Arc::new(AtomicBool::new(false));
        let (st_bg, mut dl_bg, sd_bg, run_bg, pwr_bg, bat_ok_bg) = (
            Arc::clone(&statuses), downloads_dir.clone(), state_dir,
            Arc::clone(&engine_running), Arc::clone(&external_power),
            Arc::clone(&allow_battery_downloads),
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
                            if p { bat_ok_bg.store(false, Ordering::Relaxed); }
                            if p && has_persisted_torrents(&sd_bg) { need_engine = true; }
                        }
                        P2pCommand::StartOrResume { info_hash, title, allow_on_battery } => {
                            if allow_on_battery { bat_ok_bg.store(true, Ordering::Relaxed); }
                            if !pwr_bg.load(Ordering::Relaxed) && !bat_ok_bg.load(Ordering::Relaxed) {
                                st_bg.write().unwrap().insert(info_hash, TorrentStatusInfo {
                                    info_hash, title, state: P2pItemState::Error("Подключите зарядное устройство".into()),
                                    progress: 0.0, downloaded_bytes: 0, total_bytes: 0,
                                    download_speed_bps: 0, upload_speed_bps: 0, peers_connected: 0, output_folder: None,
                                });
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
                                st.download_speed_bps = 0; st.upload_speed_bps = 0; st.peers_connected = 0;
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
                rt.block_on(run_p2p_session(dl_bg.clone(), sd_bg.clone(), Arc::clone(&st_bg), Arc::clone(&pwr_bg), Arc::clone(&bat_ok_bg), &mut rx, &mut cmds));
                drop(rt);
                run_bg.store(false, Ordering::SeqCst);
            }
        }).expect("failed to spawn p2p supervisor thread");

        Self { tx, statuses, engine_running, external_power, allow_battery_downloads, downloads_dir }
    }

    pub fn set_external_power(&self, external_power: bool) {
        let prev = self.external_power.swap(external_power, std::sync::atomic::Ordering::SeqCst);
        if prev != external_power { let _ = self.tx.send(P2pCommand::PowerChanged { external_power }); }
    }
    pub fn is_external_power(&self) -> bool { self.external_power.load(std::sync::atomic::Ordering::Relaxed) }
    pub fn is_engine_running(&self) -> bool { self.engine_running.load(std::sync::atomic::Ordering::Relaxed) }
    pub fn is_battery_download_allowed(&self) -> bool { self.allow_battery_downloads.load(std::sync::atomic::Ordering::Relaxed) }

    pub fn download_or_resume(&self, info_hash: [u8; 20], title: String, allow_on_battery: bool) {
        if allow_on_battery {
            self.allow_battery_downloads.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Ok(mut map) = self.statuses.write() {
            map.entry(info_hash).and_modify(|st| {
                st.state = P2pItemState::Queued;
                if st.title.is_empty() { st.title = title.clone(); }
            }).or_insert(TorrentStatusInfo {
                info_hash,
                title: title.clone(),
                state: P2pItemState::Queued,
                progress: 0.0,
                downloaded_bytes: 0,
                total_bytes: 0,
                download_speed_bps: 0,
                upload_speed_bps: 0,
                peers_connected: 0,
                output_folder: None,
            });
        }
        let _ = self.tx.send(P2pCommand::StartOrResume { info_hash, title, allow_on_battery });
    }

    pub fn has_any_status(&self) -> bool {
        self.statuses.read().map(|m| !m.is_empty()).unwrap_or(false)
    }

    pub fn pause(&self, info_hash: [u8; 20]) {
        let _ = self.tx.send(P2pCommand::Pause { info_hash });
    }

    pub fn remove(&self, info_hash: [u8; 20], delete_files: bool) {
        if let Ok(mut map) = self.statuses.write() {
            map.remove(&info_hash);
        }
        let _ = self.tx.send(P2pCommand::Remove { info_hash, delete_files });
    }

    pub fn set_downloads_dir(&self, dir: PathBuf) {
        let _ = self.tx.send(P2pCommand::SetDownloadsDir { dir });
    }

    pub fn get_status(&self, info_hash: &[u8; 20]) -> Option<TorrentStatusInfo> {
        self.statuses.read().ok()?.get(info_hash).cloned()
    }

    pub fn all_statuses(&self) -> Vec<TorrentStatusInfo> {
        self.statuses.read().map(|m| m.values().cloned().collect()).unwrap_or_default()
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


async fn spawn_custom_upnp_mapper(port: u16) {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("[UPnP] HTTP client init failed: {}", e);
            return;
        }
    };

    loop {
        let locations = tokio::task::spawn_blocking(ssdp_discover_locations)
            .await
            .unwrap_or_default();

        if locations.is_empty() {
            tracing::info!("[UPnP] SSDP discovered 0 rootdevice locations");
        } else {
            let mut mapped_any = false;
            for loc in locations {
                if try_map_igd(&client, &loc, port).await {
                    mapped_any = true;
                    break;
                }
            }
            if !mapped_any {
                tracing::warn!("[UPnP] No compatible WANIPConnection/WANPPPConnection service mapped");
            }
        }

        // Renew lease every 25 minutes (lease = 3600s)
        tokio::time::sleep(Duration::from_secs(25 * 60)).await;
    }
}

fn ssdp_discover_locations() -> Vec<String> {
    use std::collections::HashSet;
    use std::net::UdpSocket;

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("[UPnP] SSDP bind failed: {}", e);
            return out;
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(800)));

    let req = concat!(
        "M-SEARCH * HTTP/1.1\r\n",
        "HOST: 239.255.255.250:1900\r\n",
        "MAN: \"ssdp:discover\"\r\n",
        "MX: 2\r\n",
        "ST: upnp:rootdevice\r\n\r\n"
    );

    for _ in 0..2 {
        let _ = sock.send_to(req.as_bytes(), "239.255.255.250:1900");
        let mut buf = [0u8; 4096];
        let deadline = std::time::Instant::now() + Duration::from_millis(1600);
        while std::time::Instant::now() < deadline {
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    let txt = String::from_utf8_lossy(&buf[..n]);
                    for line in txt.lines() {
                        let trimmed = line.trim();
                        if trimmed.len() > 9 && trimmed[..9].eq_ignore_ascii_case("location:") {
                            let url = trimmed[9..].trim().to_string();
                            if !url.is_empty() && seen.insert(url.clone()) {
                                out.push(url);
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

async fn try_map_igd(client: &reqwest::Client, location: &str, port: u16) -> bool {
    let xml = match client.get(location).send().await {
        Ok(r) if r.status().is_success() => match r.text().await {
            Ok(t) => t,
            Err(_) => return false,
        },
        _ => return false,
    };

    let supported = [
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANIPConnection:2",
    ];

    let mut found: Option<(&str, String)> = None;
    let mut rest = xml.as_str();
    while let Some(s_idx) = rest.find("<service>") {
        rest = &rest[s_idx + 9..];
        let Some(e_idx) = rest.find("</service>") else { break; };
        let block = &rest[..e_idx];
        rest = &rest[e_idx + 10..];

        if let Some(st) = supported.iter().copied().find(|st| block.contains(st)) {
            if let Some(ctrl) = extract_xml_tag(block, "controlURL") {
                found = Some((st, ctrl));
                break;
            }
        }
    }

    let Some((service_type, control_path)) = found else {
        return false;
    };

    let Ok(base) = reqwest::Url::parse(location) else { return false; };
    let Ok(control_url) = base.join(&control_path) else { return false; };

    let gw_host = control_url.host_str().unwrap_or("192.168.1.1").to_string();
    let gw_port = control_url.port_or_known_default().unwrap_or(80);
    let local_ip = match std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| { s.connect((gw_host.as_str(), gw_port))?; s.local_addr() })
    {
        Ok(addr) => addr.ip().to_string(),
        Err(_) => return false,
    };

    let mut ok_any = false;
    for proto in ["TCP", "UDP"] {
        let body = format!(
            concat!(
                "<?xml version=\"1.0\"?>",
                "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" ",
                "s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">",
                "<s:Body>",
                "<u:AddPortMapping xmlns:u=\"{st}\">",
                "<NewRemoteHost></NewRemoteHost>",
                "<NewExternalPort>{port}</NewExternalPort>",
                "<NewProtocol>{proto}</NewProtocol>",
                "<NewInternalPort>{port}</NewInternalPort>",
                "<NewInternalClient>{ip}</NewInternalClient>",
                "<NewEnabled>1</NewEnabled>",
                "<NewPortMappingDescription>AudioBookP2P</NewPortMappingDescription>",
                "<NewLeaseDuration>3600</NewLeaseDuration>",
                "</u:AddPortMapping>",
                "</s:Body></s:Envelope>"
            ),
            st = service_type,
            port = port,
            proto = proto,
            ip = local_ip
        );
        let soap_action = format!("\"{}#AddPortMapping\"", service_type);
        match client
            .post(control_url.clone())
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPAction", soap_action)
            .body(body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                tracing::info!("[UPnP] Mapped {} {}:{} via {}", proto, local_ip, port, service_type);
                ok_any = true;
            }
            Ok(resp) => {
                let code = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                tracing::warn!("[UPnP] AddPortMapping {} failed ({}): {}", proto, code, &txt[..txt.len().min(200)]);
            }
            Err(e) => {
                tracing::warn!("[UPnP] AddPortMapping {} error: {}", proto, e);
            }
        }
    }
    ok_any
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    Some(xml[start..start + end].trim().to_string())
}
