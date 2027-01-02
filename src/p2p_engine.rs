use crate::net_probe::{self, NatStatus, NetworkReport};
use anyhow::{Context, Result};
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::DhtPersistenceConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, DhtSessionConfig,
    ListenerMode, ListenerOptions, Magnet, ManagedTorrent, PeerConnectionOptions, Session,
    SessionOptions, SessionPersistenceConfig,
};
use std::cmp::Ordering;
use std::collections::{HashSet, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Public trackers that work without a personal passkey (UDP, HTTPS, and local retracker).
pub const PUBLIC_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.openbittorrent.com:6969/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker.bittorrent.pw:1337/announce",
    "udp://opentracker.io:6969/announce",
    "https://tracker.tamersunion.org:443/announce",
    "https://tracker.gbitt.info:443/announce",
    "http://retracker.local/announce",
];

#[derive(Clone, Debug)]
pub struct P2pConfig {
    pub download_dir: PathBuf,
    pub state_dir: PathBuf,
    /// Force IPv4-only sockets (avoids `os error 97` on mobile/Wi-Fi without global IPv6).
    pub ipv4_only: bool,
    /// Enable uTP alongside TCP for better NAT traversal.
    pub enable_utp: bool,
    /// Enable UPnP IGD port forwarding on Wi-Fi/LAN routers (auto-skipped on cellular).
    pub enable_upnp: bool,
    /// Enable Local Service Discovery (BEP-14) on local Wi-Fi.
    pub enable_lsd: bool,
    /// Max concurrent peers per torrent (keeps FD & battery usage sane on Android).
    pub peer_limit: usize,
    /// Timeout per magnet metadata resolution attempt.
    pub resolve_timeout: Duration,
    /// Max metadata resolution attempts before marking a torrent dead / no-peers.
    pub resolve_max_attempts: u32,
    /// Number of chapters/files to download ahead sequentially (0 = all files at once).
    pub sequential_window: usize,
    /// Public trackers to attach to magnets and session.
    pub trackers: Vec<String>,
}

impl P2pConfig {
    pub fn for_android_data_dir(base_dir: &Path) -> Self {
        Self {
            download_dir: base_dir.join("downloads"),
            state_dir: base_dir.join("state"),
            ipv4_only: true,
            enable_utp: true,
            enable_upnp: true,
            enable_lsd: true,
            peer_limit: 60,
            resolve_timeout: Duration::from_secs(35),
            resolve_max_attempts: 3,
            sequential_window: 3,
            trackers: PUBLIC_TRACKERS.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

pub struct LogSink {
    lines: Mutex<VecDeque<String>>,
    start: Instant,
    capacity: usize,
}

impl LogSink {
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            lines: Mutex::new(VecDeque::with_capacity(capacity + 8)),
            start: Instant::now(),
            capacity,
        })
    }

    pub fn push(&self, msg: impl Into<String>) {
        let line = format!("[{:05.1}s] {}", self.start.elapsed().as_secs_f32(), msg.into());
        tracing::info!(target: "P2PTest", "{}", line);
        if let Ok(mut g) = self.lines.lock() {
            while g.len() >= self.capacity {
                g.pop_front();
            }
            g.push_back(line);
        }
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.lines
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Persists a chosen dynamic port in 49152..65535 so UPnP/NAT mappings stay stable across restarts.
fn load_or_pick_port(state_dir: &Path) -> u16 {
    let port_file = state_dir.join("listen_port.txt");
    if let Ok(raw) = std::fs::read_to_string(&port_file) {
        if let Ok(p) = raw.trim().parse::<u16>() {
            if p >= 49152 {
                return p;
            }
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(12345);
    let port = 49152 + (nanos % (65535 - 49152)) as u16;
    let _ = std::fs::write(&port_file, port.to_string());
    port
}

fn save_port(state_dir: &Path, port: u16) {
    if port >= 1024 {
        let _ = std::fs::write(state_dir.join("listen_port.txt"), port.to_string());
    }
}

pub fn build_magnet_uri(info_hash: &str, trackers: &[String]) -> String {
    let mut uri = format!("magnet:?xt=urn:btih:{}", info_hash.trim());
    for tr in trackers {
        uri.push_str("&tr=");
        uri.push_str(&encode_tracker_param(tr));
    }
    uri
}

fn encode_tracker_param(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{:02X}", b));
            }
        }
    }
    out
}

/// Natural filename comparison so "2.mp3" sorts before "10.mp3".
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ac), Some(&bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an: u64 = 0;
                while let Some(&c) = ai.peek() {
                    if let Some(d) = c.to_digit(10) {
                        an = an.saturating_mul(10).saturating_add(d as u64);
                        ai.next();
                    } else {
                        break;
                    }
                }
                let mut bn: u64 = 0;
                while let Some(&c) = bi.peek() {
                    if let Some(d) = c.to_digit(10) {
                        bn = bn.saturating_mul(10).saturating_add(d as u64);
                        bi.next();
                    } else {
                        break;
                    }
                }
                match an.cmp(&bn) {
                    Ordering::Equal => continue,
                    ord => return ord,
                }
            }
            (Some(&ac), Some(&bc)) => {
                let ord = ac.to_ascii_lowercase().cmp(&bc.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

#[derive(Clone, Debug)]
struct OrderedFile {
    file_idx: usize,
    len: u64,
}

#[derive(Clone, Debug)]
struct SequentialPlan {
    ordered: Vec<OrderedFile>,
    selected_count: usize,
    window_size: usize,
}

impl SequentialPlan {
    fn from_handle(handle: &ManagedTorrent, window_size: usize) -> Option<Self> {
        if window_size == 0 {
            return None;
        }
        let mut files: Vec<(usize, String, u64)> = handle
            .with_metadata(|m| {
                m.file_infos
                    .iter()
                    .enumerate()
                    .filter(|(_, fi)| !fi.attrs.padding && fi.len > 0)
                    .map(|(idx, fi)| (idx, fi.relative_filename.to_string_lossy().to_string(), fi.len))
                    .collect()
            })
            .ok()?;

        if files.len() <= window_size {
            return None;
        }

        files.sort_by(|a, b| natural_cmp(&a.1, &b.1));
        let ordered: Vec<OrderedFile> = files
            .into_iter()
            .map(|(file_idx, _, len)| OrderedFile { file_idx, len })
            .collect();

        Some(Self {
            selected_count: window_size.min(ordered.len()),
            ordered,
            window_size,
        })
    }

    fn selected_set(&self) -> HashSet<usize> {
        self.ordered
            .iter()
            .take(self.selected_count)
            .map(|f| f.file_idx)
            .collect()
    }

    /// Returns `(ready_count, total_count, newly_expanded_set)`.
    fn evaluate_progress(&mut self, file_progress: &[u64]) -> (usize, usize, Option<HashSet<usize>>) {
        let total = self.ordered.len();
        let mut ready = 0usize;
        let mut nearly_done = 0usize;

        for f in &self.ordered {
            let done = file_progress.get(f.file_idx).copied().unwrap_or(0);
            if done >= f.len {
                ready += 1;
                nearly_done += 1;
            } else if f.len > 0 && done.saturating_mul(100) / f.len >= 90 {
                nearly_done += 1;
            }
        }

        let desired = (nearly_done + self.window_size).min(total);
        if desired > self.selected_count {
            self.selected_count = desired;
            (ready, total, Some(self.selected_set()))
        } else {
            (ready, total, None)
        }
    }
}

enum TorrentPhase {
    Resolving {
        attempt: u32,
        max_attempts: u32,
        started_at: Instant,
    },
    Active {
        handle: Arc<ManagedTorrent>,
        sequential: Option<SequentialPlan>,
    },
    Dead {
        attempts: u32,
        reason: String,
    },
}

struct TrackedTorrent {
    index: usize,
    hash: String,
    folder_name: String,
    phase: TorrentPhase,
}

#[derive(Clone, Debug)]
pub struct TorrentSnapshot {
    pub index: usize,
    pub hash: String,
    pub hash_short: String,
    pub name: String,
    pub state: String,
    pub progress_pct: f64,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub download_mbps: f64,
    pub upload_mbps: f64,
    pub peers_live: u32,
    pub peers_connecting: u32,
    pub peers_queued: u32,
    pub peers_seen: u32,
    pub chapters_ready: usize,
    pub chapters_total: usize,
    pub chapters_selected: usize,
    pub output_folder: PathBuf,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DhtLiveStats {
    pub good_nodes: usize,
    pub total_nodes: usize,
    pub outstanding_requests: usize,
}

pub struct P2pEngine {
    session: RwLock<Arc<Session>>,
    config: RwLock<P2pConfig>,
    log: Arc<LogSink>,
    torrents: Mutex<Vec<TrackedTorrent>>,
    net_report: Mutex<NetworkReport>,
    last_local_ip: Mutex<Option<Ipv4Addr>>,
    generation: Mutex<u64>,
}

impl P2pEngine {
    pub async fn start(config: P2pConfig, log: Arc<LogSink>) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&config.download_dir)
            .with_context(|| format!("create download_dir {:?}", config.download_dir))?;
        std::fs::create_dir_all(&config.state_dir)
            .with_context(|| format!("create state_dir {:?}", config.state_dir))?;

        let report = net_probe::probe_network().await;
        log.push(report.summary_line());

        let session = Self::start_session_for_network(&config, &report, &log).await?;
        let seq_win = config.sequential_window;
        let restored: Vec<TrackedTorrent> = session.with_torrents(|iter| {
            iter.map(|(id, handle)| {
                let hash = handle.info_hash().as_string().trim().to_uppercase();
                let seq = SequentialPlan::from_handle(handle, seq_win);
                TrackedTorrent {
                    index: id + 1,
                    hash,
                    folder_name: String::new(),
                    phase: TorrentPhase::Active { handle: Arc::clone(handle), sequential: seq },
                }
            })
            .collect()
        });

        Ok(Arc::new(Self {
            session: RwLock::new(session),
            config: RwLock::new(config),
            log,
            torrents: Mutex::new(restored),
            net_report: Mutex::new(report.clone()),
            last_local_ip: Mutex::new(report.local_ip),
            generation: Mutex::new(1),
        }))
    }

    async fn start_session_for_network(
        config: &P2pConfig,
        report: &NetworkReport,
        log: &LogSink,
    ) -> Result<Arc<Session>> {
        let preferred_port = load_or_pick_port(&config.state_dir);
        // Only enable UPnP if our 1.5s SSDP probe actually found an IGD gateway (skips cellular/CGNAT)
        let use_upnp = config.enable_upnp && report.upnp_gateway.is_some();
        let use_lsd = config.enable_lsd && report.upnp_gateway.is_some();

        log.push(format!(
            "engine init: v4_only={} utp={} upnp={} lsd={} seq_win={} port={}",
            config.ipv4_only,
            config.enable_utp,
            use_upnp,
            use_lsd,
            config.sequential_window,
            preferred_port
        ));

        let session = match Self::create_session(config, preferred_port, use_upnp, use_lsd).await {
            Ok(s) => s,
            Err(e) => {
                log.push(format!(
                    "port {} busy ({}), retrying with OS port 0...",
                    preferred_port, e
                ));
                Self::create_session(config, 0, use_upnp, use_lsd).await?
            }
        };

        if let Some(actual_port) = session.announce_port() {
            save_port(&config.state_dir, actual_port);
            log.push(format!(
                "Session OK! listen_port={} dht={} nat={}",
                actual_port,
                session.get_dht().is_some(),
                report.nat_status.short_label()
            ));
        } else {
            log.push(format!(
                "Session OK! listen_port=None dht={} nat={}",
                session.get_dht().is_some(),
                report.nat_status.short_label()
            ));
        }
        Ok(session)
    }

    async fn create_session(
        config: &P2pConfig,
        listen_port: u16,
        use_upnp: bool,
        use_lsd: bool,
    ) -> Result<Arc<Session>> {
        let mut opts = SessionOptions::default();
        opts.ipv4_only = config.ipv4_only;
        opts.disable_local_service_discovery = !use_lsd;
        opts.fastresume = true;
        opts.peer_limit = Some(config.peer_limit);
        opts.concurrent_init_limit = Some(2);
        opts.client_name_and_version = Some("AudioBookP2P 0.3".to_string());

        opts.dht = Some(DhtSessionConfig {
            bootstrap_addrs: Some(vec![
                "router.bittorrent.com:6881".to_string(),
                "router.utorrent.com:6881".to_string(),
                "dht.libtorrent.org:25401".to_string(),
                "dht.transmissionbt.com:6881".to_string(),
                "router.silotis.us:6881".to_string(),
                "87.98.162.88:6881".to_string(),
                "67.215.246.10:6881".to_string(),
                "82.221.103.244:6881".to_string(),
            ]),
            port: None,
            persistence: Some(DhtPersistenceConfig {
                config_filename: Some(config.state_dir.join("dht.json")),
                dump_interval: Some(Duration::from_secs(30)),
            }),
        });

        let listen_addr: SocketAddr = if config.ipv4_only {
            SocketAddr::from(([0, 0, 0, 0], listen_port))
        } else {
            SocketAddr::from(([0u16; 8], listen_port))
        };

        opts.listen = Some(ListenerOptions {
            mode: if config.enable_utp {
                ListenerMode::TcpAndUtp
            } else {
                ListenerMode::TcpOnly
            },
            listen_addr,
            enable_upnp_port_forwarding: use_upnp,
            ipv4_only: config.ipv4_only,
            ..Default::default()
        });

        opts.connect = Some(ConnectionOptions {
            enable_tcp: true,
            proxy_url: None,
            peer_opts: Some(PeerConnectionOptions {
                connect_timeout: Some(Duration::from_secs(10)),
                read_write_timeout: Some(Duration::from_secs(60)),
                keep_alive_interval: Some(Duration::from_secs(45)),
                ..Default::default()
            }),
            ..Default::default()
        });

        opts.trackers = config
            .trackers
            .iter()
            .filter_map(|u| url::Url::parse(u).ok())
            .collect();

        opts.persistence = Some(SessionPersistenceConfig::Json {
            folder: Some(config.state_dir.clone()),
        });

        Session::new_with_opts(config.download_dir.clone(), opts).await
    }

    pub async fn set_download_dir(&self, dir: PathBuf) {
        let _ = std::fs::create_dir_all(&dir);
        self.config.write().await.download_dir = dir;
    }

    pub fn spawn_add_magnet(self: &Arc<Self>, index: usize, info_hash: &str) {
        let h = info_hash.trim();
        let folder = format!("item_{}_{}", index, &h[..h.len().min(8)]);
        self.spawn_add_magnet_in_folder(index, info_hash, folder);
    }

    pub fn spawn_add_magnet_in_folder(self: &Arc<Self>, index: usize, info_hash: &str, folder_name: String) {
        let hash = info_hash.trim().to_uppercase();
        let max_attempts = self.config.try_read().map(|c| c.resolve_max_attempts.max(1)).unwrap_or(3);
        if let Ok(mut list) = self.torrents.lock() {
            if let Some(existing) = list.iter_mut().find(|t| t.hash == hash || t.index == index) {
                existing.hash = hash.clone();
                if !folder_name.is_empty() { existing.folder_name = folder_name.clone(); }
                existing.phase = TorrentPhase::Resolving { attempt: 1, max_attempts, started_at: Instant::now() };
            } else {
                list.push(TrackedTorrent {
                    index,
                    hash: hash.clone(),
                    folder_name: folder_name.clone(),
                    phase: TorrentPhase::Resolving { attempt: 1, max_attempts, started_at: Instant::now() },
                });
            }
        }
        let current_gen = self.generation.lock().map(|g| *g).unwrap_or(1);
        self.spawn_resolver_task(index, hash, folder_name, current_gen);
    }

    fn spawn_resolver_task(self: &Arc<Self>, index: usize, hash: String, folder_name: String, expected_gen: u64) {
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let cfg = engine.config.read().await.clone();
            let max_attempts = cfg.resolve_max_attempts.max(1);
            let timeout = cfg.resolve_timeout;
            let short = &hash[..hash.len().min(10)];
            let sub_dir = cfg.download_dir.join(&folder_name);
            let _ = std::fs::create_dir_all(&sub_dir);
            let magnet = build_magnet_uri(&hash, &cfg.trackers);

            // Fast path: if the torrent was already restored from session.json, attach immediately (0ms)!
            if let Some(id20) = Magnet::parse(&magnet).ok().and_then(|m| m.as_id20()) {
                let session = engine.session.read().await.clone();
                if let Some(existing) = session.get(TorrentIdOrHash::Hash(id20)) {
                    let id = existing.id();
                    engine
                        .on_torrent_resolved(&session, index, id, existing, true)
                        .await;
                    return;
                }
            }

            let mut last_err = String::from("metadata timeout");

            for attempt in 1..=max_attempts {
                if engine.generation.lock().map(|g| *g).unwrap_or(0) != expected_gen {
                    return; // superseded by network handover restart
                }

                if let Ok(mut list) = engine.torrents.lock() {
                    if let Some(t) = list.iter_mut().find(|t| t.index == index) {
                        t.phase = TorrentPhase::Resolving {
                            attempt,
                            max_attempts,
                            started_at: Instant::now(),
                        };
                    }
                }

                engine.log.push(format!(
                    "[T{}] resolving {} (attempt {}/{}, timeout {}s)...",
                    index,
                    short,
                    attempt,
                    max_attempts,
                    timeout.as_secs()
                ));

                let session = engine.session.read().await.clone();
                let add_opts = AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(sub_dir.to_string_lossy().to_string()),
                    ..Default::default()
                };

                let res = tokio::time::timeout(
                    timeout,
                    session.add_torrent(AddTorrent::from_url(magnet.clone()), Some(add_opts)),
                )
                .await;

                match res {
                    Ok(Ok(AddTorrentResponse::Added(id, h))) => {
                        engine.on_torrent_resolved(&session, index, id, h, false).await;
                        return;
                    }
                    Ok(Ok(AddTorrentResponse::AlreadyManaged(id, h))) => {
                        engine.on_torrent_resolved(&session, index, id, h, true).await;
                        return;
                    }
                    Ok(Ok(AddTorrentResponse::ListOnly(_))) => {
                        last_err = "unexpected ListOnly".to_string();
                    }
                    Ok(Err(e)) => {
                        last_err = format!("{:#}", e);
                        engine.log.push(format!(
                            "[T{}] attempt {}/{} error: {}",
                            index, attempt, max_attempts, last_err
                        ));
                    }
                    Err(_) => {
                        last_err = format!("timeout {}s (0 metadata peers)", timeout.as_secs());
                        engine.log.push(format!(
                            "[T{}] attempt {}/{} TIMEOUT ({}s)",
                            index,
                            attempt,
                            max_attempts,
                            timeout.as_secs()
                        ));
                    }
                }

                if attempt < max_attempts {
                    let backoff = Duration::from_secs(5 * u64::from(attempt));
                    tokio::time::sleep(backoff).await;
                }
            }

            if engine.generation.lock().map(|g| *g).unwrap_or(0) != expected_gen {
                return;
            }

            let reason = format!(
                "NO PEERS / DEAD after {} attempts ({})",
                max_attempts, last_err
            );
            engine.log.push(format!("[T{}] {}", index, reason));
            if let Ok(mut list) = engine.torrents.lock() {
                if let Some(t) = list.iter_mut().find(|t| t.index == index) {
                    t.phase = TorrentPhase::Dead {
                        attempts: max_attempts,
                        reason,
                    };
                }
            }
        });
    }

    async fn on_torrent_resolved(
        &self,
        session: &Arc<Session>,
        index: usize,
        id: usize,
        handle: Arc<ManagedTorrent>,
        resumed: bool,
    ) {
        let name = handle.name().unwrap_or_else(|| "<unnamed>".to_string());
        let tag = if resumed { "RESUMED" } else { "ADDED" };

        let seq_win = self.config.try_read().map(|c| c.sequential_window).unwrap_or(3);
        let sequential = SequentialPlan::from_handle(&handle, seq_win);
        if let Some(ref plan) = sequential {
            let initial_set = plan.selected_set();
            if let Err(e) = session.update_only_files(&handle, &initial_set).await {
                self.log
                    .push(format!("[T{}] sequential init warn: {:#}", index, e));
            } else {
                self.log.push(format!(
                    "[T{}] {} id={} name={} | SEQ {}/{} files",
                    index,
                    tag,
                    id,
                    name,
                    plan.selected_count,
                    plan.ordered.len()
                ));
            }
        } else {
            self.log
                .push(format!("[T{}] {} id={} name={}", index, tag, id, name));
        }

        if let Ok(mut list) = self.torrents.lock() {
            if let Some(t) = list.iter_mut().find(|t| t.index == index) {
                t.phase = TorrentPhase::Active { handle, sequential };
            }
        }
    }

    /// Periodic maintenance (called every 2s):
    /// 1. Advances sequential audiobook chapter windows as chapters complete.
    /// 2. Checks for local IP changes (Wi-Fi <-> LTE handover) and recovers the session.
    pub async fn tick_maintenance(self: &Arc<Self>) {
        self.advance_sequential_windows().await;
        self.check_network_handover().await;
    }

    async fn advance_sequential_windows(&self) {
        let mut updates: Vec<(usize, Arc<ManagedTorrent>, HashSet<usize>, usize, usize)> = Vec::new();

        if let Ok(mut list) = self.torrents.lock() {
            for t in list.iter_mut() {
                if let TorrentPhase::Active {
                    handle,
                    sequential: Some(plan),
                } = &mut t.phase
                {
                    let st = handle.stats();
                    let (_ready, total, maybe_new_set) = plan.evaluate_progress(&st.file_progress);
                    if let Some(new_set) = maybe_new_set {
                        updates.push((
                            t.index,
                            Arc::clone(handle),
                            new_set,
                            plan.selected_count,
                            total,
                        ));
                    }
                }
            }
        }

        if !updates.is_empty() {
            let session = self.session.read().await.clone();
            for (index, handle, new_set, selected, total) in updates {
                match session.update_only_files(&handle, &new_set).await {
                    Ok(()) => {
                        self.log.push(format!(
                            "[T{}] SEQ window expanded -> {}/{} files",
                            index, selected, total
                        ));
                    }
                    Err(e) => {
                        self.log
                            .push(format!("[T{}] SEQ expand error: {:#}", index, e));
                    }
                }
            }
        }
    }

    async fn check_network_handover(self: &Arc<Self>) {
        let current_ip = net_probe::detect_local_ipv4();
        let prev_ip = self.last_local_ip.lock().map(|g| *g).unwrap_or(None);

        if current_ip == prev_ip {
            return;
        }

        if let Ok(mut g) = self.last_local_ip.lock() {
            *g = current_ip;
        }

        let old_s = prev_ip.map(|i| i.to_string()).unwrap_or_else(|| "offline".into());
        let new_s = current_ip.map(|i| i.to_string()).unwrap_or_else(|| "offline".into());
        self.log
            .push(format!("NET HANDOVER: {} -> {}", old_s, new_s));

        if current_ip.is_none() {
            if let Ok(mut r) = self.net_report.lock() {
                r.local_ip = None;
                r.nat_status = NatStatus::Offline;
            }
            self.log.push("NET OFFLINE: waiting for connectivity...");
            return;
        }

        // Network changed (e.g. Wi-Fi <-> LTE or new Wi-Fi AP): re-probe NAT and restart session
        let report = net_probe::probe_network().await;
        self.log.push(report.summary_line());
        if let Ok(mut r) = self.net_report.lock() {
            *r = report.clone();
        }

        let new_gen = {
            let mut g = self.generation.lock().unwrap();
            *g += 1;
            *g
        };

        // Stop old session cleanly to flush DHT & session.json before rebinding sockets
        let old_session = self.session.read().await.clone();
        old_session.stop().await;

        let cfg = self.config.read().await.clone();
        match Self::start_session_for_network(&cfg, &report, &self.log).await {
            Ok(new_session) => {
                *self.session.write().await = new_session;
                let hashes: Vec<(usize, String, String)> = self
                    .torrents
                    .lock()
                    .map(|list| list.iter().map(|t| (t.index, t.hash.clone(), t.folder_name.clone())).collect())
                    .unwrap_or_default();
                for (index, hash, folder_name) in hashes {
                    self.spawn_resolver_task(index, hash, folder_name, new_gen);
                }
            }
            Err(e) => {
                self.log
                    .push(format!("NET HANDOVER restart FAILED: {:#}", e));
            }
        }
    }

    pub async fn pause_all(&self) {
        let session = self.session.read().await.clone();
        let active: Vec<(usize, Arc<ManagedTorrent>)> = self
            .torrents
            .lock()
            .map(|list| {
                list.iter()
                    .filter_map(|t| match &t.phase {
                        TorrentPhase::Active { handle, .. } => Some((t.index, Arc::clone(handle))),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (idx, h) in active {
            if let Err(e) = session.pause(&h).await {
                self.log.push(format!("[T{}] pause err: {:#}", idx, e));
            }
        }
        self.log.push("lifecycle: paused active torrents");
    }

    pub async fn resume_all(&self) {
        let session = self.session.read().await.clone();
        let active: Vec<(usize, Arc<ManagedTorrent>)> = self
            .torrents
            .lock()
            .map(|list| {
                list.iter()
                    .filter_map(|t| match &t.phase {
                        TorrentPhase::Active { handle, .. } => Some((t.index, Arc::clone(handle))),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (idx, h) in active {
            if let Err(e) = session.unpause(&h).await {
                self.log.push(format!("[T{}] resume err: {:#}", idx, e));
            }
        }
        self.log.push("lifecycle: resumed active torrents");
    }

    pub async fn pause_by_hash(&self, info_hash: &str) {
        let target = info_hash.trim().to_uppercase();
        let session = self.session.read().await.clone();
        let found = self.torrents.lock().ok().and_then(|list| {
            list.iter().find(|t| t.hash == target).and_then(|t| match &t.phase {
                TorrentPhase::Active { handle, .. } => Some((t.index, Arc::clone(handle))),
                _ => None,
            })
        });
        if let Some((idx, h)) = found {
            if let Err(e) = session.pause(&h).await {
                self.log.push(format!("[T{}] pause err: {:#}", idx, e));
            }
        }
    }

    pub async fn resume_by_hash(&self, info_hash: &str) -> bool {
        let target = info_hash.trim().to_uppercase();
        let session = self.session.read().await.clone();
        let found = self.torrents.lock().ok().and_then(|list| {
            list.iter().find(|t| t.hash == target).and_then(|t| match &t.phase {
                TorrentPhase::Active { handle, .. } => Some((t.index, Arc::clone(handle))),
                _ => None,
            })
        });
        if let Some((idx, h)) = found {
            match session.unpause(&h).await {
                Ok(_) => return true,
                Err(e) => self.log.push(format!("[T{}] resume err: {:#}", idx, e)),
            }
        }
        false
    }

    pub async fn remove_by_hash(&self, info_hash: &str, delete_files: bool) {
        let target = info_hash.trim().to_uppercase();
        let session = self.session.read().await.clone();
        let removed = self.torrents.lock().ok().and_then(|mut list| {
            let pos = list.iter().position(|t| t.hash == target)?;
            Some(list.remove(pos))
        });
        if let Some(t) = removed {
            if let TorrentPhase::Active { handle, .. } = &t.phase {
                let _ = session.delete(TorrentIdOrHash::Id(handle.id()), delete_files).await;
            } else if delete_files && !t.folder_name.is_empty() {
                let dir = self.config.read().await.download_dir.join(&t.folder_name);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    pub async fn dht_stats_raw(&self) -> DhtLiveStats {
        let session = self.session.read().await.clone();
        if let Some(dht) = session.get_dht() {
            let st = dht.stats();
            let now = Instant::now();
            struct IsGood(bool);
            impl std::fmt::Write for IsGood {
                fn write_str(&mut self, s: &str) -> std::fmt::Result {
                    if s == "Good" {
                        self.0 = true;
                    }
                    Ok(())
                }
            }
            let (good_nodes, total_nodes) = dht.with_routing_tables(|v4, v6| {
                let mut good = 0usize;
                let mut total = 0usize;
                for node in v4.iter().chain(v6.iter()) {
                    total += 1;
                    let mut check = IsGood(false);
                    let _ = std::fmt::Write::write_fmt(&mut check, format_args!("{:?}", node.status(now)));
                    if check.0 {
                        good += 1;
                    }
                }
                (good, total)
            });
            DhtLiveStats {
                good_nodes,
                total_nodes,
                outstanding_requests: st.outstanding_requests,
            }
        } else {
            DhtLiveStats::default()
        }
    }

    pub async fn dht_summary(&self) -> String {
        let session = self.session.read().await.clone();
        if session.get_dht().is_some() {
            let st = self.dht_stats_raw().await;
            format!(
                "dht(good={},rt={},req={})",
                st.good_nodes, st.total_nodes, st.outstanding_requests
            )
        } else {
            "dht=OFF".to_string()
        }
    }

    pub async fn announce_port(&self) -> Option<u16> {
        self.session.read().await.announce_port()
    }

    pub fn network_report(&self) -> NetworkReport {
        self.net_report.lock().unwrap().clone()
    }

    pub fn snapshots(&self) -> Vec<TorrentSnapshot> {
        let base_dl = self.config.try_read().map(|c| c.download_dir.clone()).unwrap_or_default();
        let list = self.torrents.lock().unwrap();
        list.iter()
            .map(|t| {
                let hash_short: String = t.hash.chars().take(8).collect();
                let output_folder = base_dl.join(&t.folder_name);
                match &t.phase {
                    TorrentPhase::Resolving {
                        attempt,
                        max_attempts,
                        started_at,
                    } => TorrentSnapshot {
                        index: t.index,
                        hash: t.hash.clone(),
                        hash_short,
                        name: "resolving magnet...".to_string(),
                        state: format!(
                            "Resolving({}/{},{}s)",
                            attempt,
                            max_attempts,
                            started_at.elapsed().as_secs()
                        ),
                        progress_pct: 0.0,
                        progress_bytes: 0,
                        total_bytes: 0,
                        download_mbps: 0.0,
                        upload_mbps: 0.0,
                        peers_live: 0,
                        peers_connecting: 0,
                        peers_queued: 0,
                        peers_seen: 0,
                        chapters_ready: 0,
                        chapters_total: 0,
                        chapters_selected: 0,
                        output_folder,
                        error: None,
                    },
                    TorrentPhase::Dead { attempts, reason } => TorrentSnapshot {
                        index: t.index,
                        hash: t.hash.clone(),
                        hash_short,
                        name: "<no metadata>".to_string(),
                        state: format!("Dead({}x)", attempts),
                        progress_pct: 0.0,
                        progress_bytes: 0,
                        total_bytes: 0,
                        download_mbps: 0.0,
                        upload_mbps: 0.0,
                        peers_live: 0,
                        peers_connecting: 0,
                        peers_queued: 0,
                        peers_seen: 0,
                        chapters_ready: 0,
                        chapters_total: 0,
                        chapters_selected: 0,
                        output_folder,
                        error: Some(reason.clone()),
                    },
                    TorrentPhase::Active { handle, sequential } => {
                        let st = handle.stats();
                        let (dl, ul, live, conn, queued, seen) =
                            if let Some(l) = st.live.as_ref() {
                                (
                                    l.download_speed.mbps,
                                    l.upload_speed.mbps,
                                    l.snapshot.peer_stats.live,
                                    l.snapshot.peer_stats.connecting,
                                    l.snapshot.peer_stats.queued,
                                    l.snapshot.peer_stats.seen,
                                )
                            } else {
                                (0.0, 0.0, 0, 0, 0, 0)
                            };
                        let (prog_bytes, tot_bytes, ch_ready, ch_total, ch_sel) =
                            if let Some(plan) = sequential {
                                let mut done_sum = 0u64;
                                let mut total_sum = 0u64;
                                let mut ready = 0usize;
                                for f in &plan.ordered {
                                    let done = st
                                        .file_progress
                                        .get(f.file_idx)
                                        .copied()
                                        .unwrap_or(0)
                                        .min(f.len);
                                    done_sum = done_sum.saturating_add(done);
                                    total_sum = total_sum.saturating_add(f.len);
                                    if done >= f.len {
                                        ready += 1;
                                    }
                                }
                                (
                                    done_sum,
                                    total_sum,
                                    ready,
                                    plan.ordered.len(),
                                    plan.selected_count,
                                )
                            } else {
                                (st.progress_bytes, st.total_bytes, 0, 0, 0)
                            };
                        let pct = if tot_bytes > 0 {
                            (prog_bytes as f64 / tot_bytes as f64) * 100.0
                        } else {
                            0.0
                        };
                        TorrentSnapshot {
                            index: t.index,
                            hash: t.hash.clone(),
                            hash_short,
                            name: handle.name().unwrap_or_else(|| "<unnamed>".to_string()),
                            state: format!("{:?}", st.state),
                            progress_pct: pct,
                            progress_bytes: prog_bytes,
                            total_bytes: tot_bytes,
                            download_mbps: dl,
                            upload_mbps: ul,
                            peers_live: live,
                            peers_connecting: conn,
                            peers_queued: queued,
                            peers_seen: seen,
                            chapters_ready: ch_ready,
                            chapters_total: ch_total,
                            chapters_selected: ch_sel,
                            output_folder,
                            error: st.error,
                        }
                    }
                }
            })
            .collect()
    }

    pub async fn shutdown(&self) {
        self.log.push("engine shutting down...");
        let session = self.session.read().await.clone();
        session.stop().await;
        self.log.push("engine stopped cleanly");
    }
}
