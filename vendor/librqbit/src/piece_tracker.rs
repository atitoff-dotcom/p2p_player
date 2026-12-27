//! Coordinates piece and chunk download state by wrapping ChunkTracker with
//! per-chunk in-flight tracking and fast/slow speed-tier isolation.
//!
//! Each piece is in exactly one state at any time:
//! - HAVE (completed and flushed to disk)
//! - QUEUED (available to download)
//! - IN_FLIGHT (chunks currently being requested/downloaded across 1+ peers)
//! - VERIFYING (all chunks received, hashing and flushing to disk asynchronously)
//! - NOT_NEEDED (not selected for download)
//!
//! Speed-tier isolation (modeled after libtorrent's `whole_pieces_threshold`):
//! - Slow/unproven peers (< 256 KiB/s) share a small pool of `Slow` pieces so
//!   they never pollute fast pieces or hold the piece-buffer budget hostage.
//! - Fast peers (>= 256 KiB/s) work exclusively on `Fast` pieces (which complete
//!   in sub-second to few-second times and immediately free their RAM buffers).

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use buffers::ByteBuf;
use librqbit_core::lengths::{ChunkInfo, ValidPieceIndex};
use peer_binary_protocol::Piece;

use crate::{
    chunk_tracker::{ChunkMarkingResult, ChunkTracker},
    file_info::FileInfo,
    type_aliases::{FileInfos, FilePriorities, PeerHandle},
};

/// State of an individual 16 KiB chunk within an in-flight piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkAssign {
    Unrequested,
    Requested {
        peer: PeerHandle,
        since: Instant,
        peer_speed_bps: u64,
    },
    Downloaded,
}

/// Speed tier of an in-flight piece so slow peers don't block fast peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceTier {
    Slow,
    Fast,
}

/// Tracks a piece currently being downloaded.
#[derive(Debug, Clone)]
pub struct InflightPiece {
    pub started: Instant,
    pub tier: PieceTier,
    pub chunks: Vec<ChunkAssign>,
    pub downloaded_count: u32,
    pub requested_count: u32,
    pub contributors: HashSet<PeerHandle>,
}

impl InflightPiece {
    fn new(total_chunks: u32, tier: PieceTier) -> Self {
        Self {
            started: Instant::now(),
            tier,
            chunks: vec![ChunkAssign::Unrequested; total_chunks as usize],
            downloaded_count: 0,
            requested_count: 0,
            contributors: HashSet::new(),
        }
    }

    pub fn unrequested_count(&self) -> u32 {
        (self.chunks.len() as u32)
            .saturating_sub(self.downloaded_count)
            .saturating_sub(self.requested_count)
    }

    pub fn total_chunks(&self) -> u32 {
        self.chunks.len() as u32
    }
}

/// Result of attempting to acquire chunks for a peer.
#[derive(Debug, Default)]
pub struct AcquireChunksResult {
    /// Chunks newly assigned to this peer.
    pub chunks: Vec<ChunkInfo>,
    /// Any chunks that were stolen from a slower/stalled peer (for sending Cancel).
    pub stolen: Vec<(PeerHandle, ChunkInfo)>,
}

/// Parameters for acquiring chunks.
pub struct AcquireRequest<'a, I, P, S>
where
    I: Iterator<Item = ValidPieceIndex>,
    P: Fn(ValidPieceIndex) -> bool,
    S: Fn(ValidPieceIndex) -> bool,
{
    /// The peer requesting chunks.
    pub peer: PeerHandle,
    /// Estimated peer download rate in bytes/sec (0 if unproven yet).
    pub peer_speed_bps: u64,
    /// Maximum number of chunks to assign in this batch.
    pub max_chunks: usize,
    /// Maximum number of concurrent in-flight + verifying pieces (bounds RAM use).
    pub max_inflight_pieces: usize,
    /// Priority pieces to check first (e.g., for streaming).
    pub priority_pieces: I,
    /// File download priority ordering.
    pub file_priorities: &'a FilePriorities,
    /// File metadata for iterating pieces.
    pub file_infos: &'a FileInfos,
    /// Returns true if the peer has the given piece.
    pub peer_has_piece: P,
    /// Returns true if the piece can be stolen (e.g., not locked).
    pub can_steal: S,
}

/// Coordinates piece and chunk download state.
pub struct PieceTracker {
    chunks: ChunkTracker,
    inflight: HashMap<ValidPieceIndex, InflightPiece>,
    verifying: HashSet<ValidPieceIndex>,
}

/// Peers above this rate get isolated `Fast` pieces so slow/medium peers can't stall them.
const FAST_PEER_THRESHOLD_BPS: u64 = 1536 * 1024; // 1.5 MiB/s
/// Rescue a chunk during normal download if it has been genuinely stalled for >= 20s.
const STALLED_CHUNK_RESCUE_AGE: Duration = Duration::from_secs(20);
/// When buffer is full, a >=3x faster peer may rescue a much slower peer's chunk after 4s
/// (never steals from peers of comparable speed -> zero steal storm!).
const FULL_BUFFER_SLOWER_PEER_RESCUE_AGE: Duration = Duration::from_secs(4);
/// Chunk age in true endgame mode (no queued pieces remaining in the torrent).
const ENDGAME_STEAL_AGE: Duration = Duration::from_secs(1);

impl PieceTracker {
    // === CONSTRUCTION ===

    pub fn new(chunks: ChunkTracker) -> Self {
        Self {
            chunks,
            inflight: HashMap::new(),
            verifying: HashSet::new(),
        }
    }

    pub fn chunks(&self) -> &ChunkTracker {
        &self.chunks
    }

    /// Consume the PieceTracker, requeuing any in-flight or verifying pieces.
    pub fn into_chunks(mut self) -> ChunkTracker {
        for piece in self.inflight.into_keys() {
            self.chunks.mark_piece_broken_if_not_have(piece);
        }
        for piece in self.verifying.drain() {
            self.chunks.mark_piece_broken_if_not_have(piece);
        }
        self.chunks
    }

    // === CHUNK ACQUISITION ===

    fn chunk_info_for(&self, piece: ValidPieceIndex, chunk_index: u32) -> Option<ChunkInfo> {
        let lengths = self.chunks.get_lengths();
        let offset = chunk_index * librqbit_core::constants::CHUNK_SIZE;
        let piece_len = lengths.piece_length(piece);
        if offset >= piece_len {
            return None;
        }
        let size = (piece_len - offset).min(librqbit_core::constants::CHUNK_SIZE);
        lengths.chunk_info_from_received_data(piece, offset, size)
    }

    fn take_unrequested_from_inflight(
        &mut self,
        piece: ValidPieceIndex,
        peer: PeerHandle,
        peer_speed_bps: u64,
        max_chunks: usize,
        out: &mut Vec<ChunkInfo>,
    ) {
        let now = Instant::now();
        let total = self.chunks.get_lengths().chunks_per_piece(piece);
        let Some(info) = self.inflight.get_mut(&piece) else {
            return;
        };
        if info.unrequested_count() == 0 {
            return;
        }
        let mut taken = Vec::new();
        for (idx, slot) in info.chunks.iter_mut().enumerate() {
            if taken.len() >= max_chunks {
                break;
            }
            if matches!(slot, ChunkAssign::Unrequested) {
                *slot = ChunkAssign::Requested {
                    peer,
                    since: now,
                    peer_speed_bps,
                };
                info.requested_count += 1;
                taken.push(idx as u32);
            }
        }
        debug_assert!(taken.len() <= total as usize);
        for idx in taken {
            if let Some(ci) = self.chunk_info_for(piece, idx) {
                out.push(ci);
            }
        }
    }

    fn reserve_new_piece(
        &mut self,
        piece: ValidPieceIndex,
        peer: PeerHandle,
        peer_speed_bps: u64,
        tier: PieceTier,
        max_chunks: usize,
        out: &mut Vec<ChunkInfo>,
    ) {
        self.chunks.reserve_needed_piece(piece);
        let total_chunks = self.chunks.get_lengths().chunks_per_piece(piece);
        self.inflight
            .insert(piece, InflightPiece::new(total_chunks, tier));
        self.take_unrequested_from_inflight(piece, peer, peer_speed_bps, max_chunks, out);
    }

    /// Acquire a batch of chunks for `req.peer`.
    ///
    /// Speed-tier isolated strategy:
    /// - `Fast` peers (>= 256 KiB/s) join/reserve `Fast` pieces first; slow peers
    ///   NEVER pollute `Fast` pieces while non-endgame work exists.
    /// - `Slow`/unproven peers share a bounded pool of `Slow` pieces (at most 25% of
    ///   `max_inflight_pieces`, min 2, max 6) so fast peers always have dedicated piece
    ///   slots and buffer headroom.
    pub fn acquire_chunks<I, P, S>(&mut self, mut req: AcquireRequest<I, P, S>) -> AcquireChunksResult
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        let mut result = AcquireChunksResult::default();
        let is_fast = req.peer_speed_bps >= FAST_PEER_THRESHOLD_BPS;
        let my_tier = if is_fast {
            PieceTier::Fast
        } else {
            PieceTier::Slow
        };
        let target = if is_fast {
            req.max_chunks.max(1)
        } else {
            // Keep slow/unproven peer batches modest so they don't hog whole pieces.
            req.max_chunks.clamp(1, 32)
        };
        let max_active = req.max_inflight_pieces.max(4);
        let max_slow_pieces = (max_active / 6).clamp(2, 4);

        // 1. Priority pieces (streaming)
        for piece in &mut req.priority_pieces {
            if self.chunks.is_piece_have(piece)
                || self.verifying.contains(&piece)
                || !(req.peer_has_piece)(piece)
            {
                continue;
            }
            if self.inflight.contains_key(&piece) {
                self.take_unrequested_from_inflight(
                    piece,
                    req.peer,
                    req.peer_speed_bps,
                    target - result.chunks.len(),
                    &mut result.chunks,
                );
            } else {
                self.reserve_new_piece(
                    piece,
                    req.peer,
                    req.peer_speed_bps,
                    my_tier,
                    target - result.chunks.len(),
                    &mut result.chunks,
                );
            }
            if result.chunks.len() >= target {
                return result;
            }
        }

        // 2. Join existing in-flight pieces of our OWN tier (closest to completion first).
        while result.chunks.len() < target {
            let candidate = self
                .inflight
                .iter()
                .filter(|(p, info)| {
                    info.tier == my_tier
                        && info.unrequested_count() > 0
                        && (req.peer_has_piece)(**p)
                })
                .min_by_key(|(_, info)| (info.unrequested_count(), info.started))
                .map(|(p, _)| *p);

            let Some(piece) = candidate else {
                break;
            };
            self.take_unrequested_from_inflight(
                piece,
                req.peer,
                req.peer_speed_bps,
                target - result.chunks.len(),
                &mut result.chunks,
            );
        }

        if result.chunks.len() >= target {
            return result;
        }

        // 3. Reserve new piece(s) from the queue respecting tier quotas BEFORE any stealing.
        // Active fast peers should NEVER steal from each other while queued pieces exist!
        let active_pieces = self.inflight.len() + self.verifying.len();
        let slow_pieces = self
            .inflight
            .values()
            .filter(|i| i.tier == PieceTier::Slow)
            .count();

        let can_open_more = if is_fast {
            active_pieces < max_active
        } else {
            active_pieces < max_active && slow_pieces < max_slow_pieces
        };

        let mut has_any_queued_for_peer = false;
        if can_open_more {
            let slots = if is_fast {
                max_active.saturating_sub(active_pieces).max(1)
            } else {
                max_slow_pieces
                    .saturating_sub(slow_pieces)
                    .min(max_active.saturating_sub(active_pieces))
                    .max(1)
            };
            let queued: Vec<_> = self
                .chunks
                .iter_queued_pieces(req.file_priorities, req.file_infos)
                .filter(|p| (req.peer_has_piece)(*p))
                .take(slots)
                .collect();

            if !queued.is_empty() {
                has_any_queued_for_peer = true;
            }

            for piece in queued {
                if result.chunks.len() >= target {
                    break;
                }
                let cur_active = self.inflight.len() + self.verifying.len();
                if cur_active >= max_active {
                    break;
                }
                if !is_fast {
                    let cur_slow = self
                        .inflight
                        .values()
                        .filter(|i| i.tier == PieceTier::Slow)
                        .count();
                    if cur_slow >= max_slow_pieces {
                        break;
                    }
                }
                self.reserve_new_piece(
                    piece,
                    req.peer,
                    req.peer_speed_bps,
                    my_tier,
                    target - result.chunks.len(),
                    &mut result.chunks,
                );
            }
        } else {
            has_any_queued_for_peer = self
                .chunks
                .iter_queued_pieces(req.file_priorities, req.file_infos)
                .any(|p| (req.peer_has_piece)(p));
        }

        if !result.chunks.is_empty() {
            return result;
        }

        // 4. If we are a Fast peer and buffer is full (or endgame), help drain any
        //    unrequested chunks from Slow pieces first (zero stealing).
        if is_fast {
            while result.chunks.len() < target {
                let candidate = self
                    .inflight
                    .iter()
                    .filter(|(p, info)| {
                        info.tier == PieceTier::Slow
                            && info.unrequested_count() > 0
                            && (req.peer_has_piece)(**p)
                    })
                    .min_by_key(|(_, info)| (info.unrequested_count(), info.started))
                    .map(|(p, _)| *p);
                let Some(piece) = candidate else {
                    break;
                };
                self.take_unrequested_from_inflight(
                    piece,
                    req.peer,
                    req.peer_speed_bps,
                    target - result.chunks.len(),
                    &mut result.chunks,
                );
            }
            if !result.chunks.is_empty() {
                return result;
            }
        }

        // 5. Only steal when genuinely stalled (>= 20s), when buffer is full and we are >=3x faster
        //    than the holding peer (after 4s), OR in true endgame mode (no queued pieces left).
        if !has_any_queued_for_peer {
            while result.chunks.len() < target {
                let candidate = self
                    .inflight
                    .iter()
                    .filter(|(p, info)| info.unrequested_count() > 0 && (req.peer_has_piece)(**p))
                    .min_by_key(|(_, info)| (info.unrequested_count(), info.started))
                    .map(|(p, _)| *p);
                let Some(piece) = candidate else {
                    break;
                };
                self.take_unrequested_from_inflight(
                    piece,
                    req.peer,
                    req.peer_speed_bps,
                    target - result.chunks.len(),
                    &mut result.chunks,
                );
            }
            if result.chunks.is_empty() {
                self.steal_chunks(&req, None, ENDGAME_STEAL_AGE, false, target, &mut result);
            }
        } else if is_fast {
            // Rescue chunks from >=3x slower peers after 4s so fast peers never idle at reqs=0!
            self.steal_chunks(
                &req,
                Some(PieceTier::Slow),
                FULL_BUFFER_SLOWER_PEER_RESCUE_AGE,
                true,
                target,
                &mut result,
            );
            if result.chunks.is_empty() {
                self.steal_chunks(
                    &req,
                    Some(PieceTier::Fast),
                    FULL_BUFFER_SLOWER_PEER_RESCUE_AGE,
                    true,
                    target,
                    &mut result,
                );
            }
            if result.chunks.is_empty() {
                self.steal_chunks(&req, None, STALLED_CHUNK_RESCUE_AGE, false, target, &mut result);
            }
        } else {
            self.steal_chunks(
                &req,
                Some(PieceTier::Slow),
                STALLED_CHUNK_RESCUE_AGE,
                false,
                target,
                &mut result,
            );
        }

        result
    }

    fn steal_chunks<I, P, S>(
        &mut self,
        req: &AcquireRequest<I, P, S>,
        tier_filter: Option<PieceTier>,
        min_age: Duration,
        require_3x_faster: bool,
        target: usize,
        result: &mut AcquireChunksResult,
    ) where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        if result.chunks.len() >= target {
            return;
        }

        let now = Instant::now();

        let mut candidates: Vec<(ValidPieceIndex, u32, PeerHandle, Duration, u32)> = Vec::new();
        for (&piece, info) in &self.inflight {
            if let Some(tf) = tier_filter
                && info.tier != tf
            {
                continue;
            }
            if info.unrequested_count() > 0 {
                continue;
            }
            if !(req.peer_has_piece)(piece) || !(req.can_steal)(piece) {
                continue;
            }
            let remaining = info.total_chunks().saturating_sub(info.downloaded_count);
            for (idx, slot) in info.chunks.iter().enumerate() {
                if let ChunkAssign::Requested {
                    peer: old_peer,
                    since,
                    peer_speed_bps: old_speed,
                } = *slot
                    && old_peer != req.peer
                {
                    if require_3x_faster && req.peer_speed_bps < old_speed.saturating_mul(3) {
                        continue;
                    }
                    let age = now.saturating_duration_since(since);
                    if age >= min_age {
                        candidates.push((piece, idx as u32, old_peer, age, remaining));
                    }
                }
            }
        }

        candidates.sort_unstable_by(|a, b| a.4.cmp(&b.4).then_with(|| b.3.cmp(&a.3)));

        let needed = target - result.chunks.len();
        for (piece, chunk_idx, old_peer, _, _) in candidates.into_iter().take(needed) {
            if let Some(info) = self.inflight.get_mut(&piece)
                && let Some(slot) = info.chunks.get_mut(chunk_idx as usize)
                && matches!(slot, ChunkAssign::Requested { peer, .. } if *peer == old_peer)
            {
                *slot = ChunkAssign::Requested {
                    peer: req.peer,
                    since: now,
                    peer_speed_bps: req.peer_speed_bps,
                };
                if let Some(ci) = self.chunk_info_for(piece, chunk_idx) {
                    result.chunks.push(ci);
                    result.stolen.push((old_peer, ci));
                }
            }
        }
    }

    // === PIECE COMPLETION ===

    pub fn mark_chunk_downloaded(
        &mut self,
        piece: &Piece<ByteBuf<'_>>,
        from_peer: PeerHandle,
    ) -> Option<ChunkMarkingResult> {
        let piece_index = self.chunks.get_lengths().validate_piece_index(piece.index)?;
        let chunk_info = self.chunks.get_lengths().chunk_info_from_received_data(
            piece_index,
            piece.begin,
            piece.len().try_into().ok()?,
        )?;

        if let Some(info) = self.inflight.get_mut(&piece_index) {
            info.contributors.insert(from_peer);
            if let Some(slot) = info.chunks.get_mut(chunk_info.chunk_index as usize) {
                match *slot {
                    ChunkAssign::Requested { .. } => {
                        info.requested_count = info.requested_count.saturating_sub(1);
                        info.downloaded_count += 1;
                        *slot = ChunkAssign::Downloaded;
                    }
                    ChunkAssign::Unrequested => {
                        info.downloaded_count += 1;
                        *slot = ChunkAssign::Downloaded;
                    }
                    ChunkAssign::Downloaded => {}
                }
            }
        }

        self.chunks.mark_chunk_downloaded(piece)
    }

    pub fn take_inflight(
        &mut self,
        piece: ValidPieceIndex,
    ) -> Option<(Duration, HashSet<PeerHandle>)> {
        let inflight = self.inflight.remove(&piece)?;
        self.verifying.insert(piece);
        Some((inflight.started.elapsed(), inflight.contributors))
    }

    pub fn mark_piece_hash_ok(&mut self, piece: ValidPieceIndex) {
        self.verifying.remove(&piece);
        self.chunks.mark_piece_downloaded(piece);
    }

    pub fn mark_piece_hash_failed(&mut self, piece: ValidPieceIndex) {
        self.verifying.remove(&piece);
        self.inflight.remove(&piece);
        self.chunks.mark_piece_broken_if_not_have(piece);
    }

    pub fn release_chunks_owned_by(&mut self, peer: PeerHandle) -> (usize, Vec<ValidPieceIndex>) {
        let mut released_chunks = 0usize;
        let mut empty_pieces = Vec::new();

        for (&piece, info) in self.inflight.iter_mut() {
            for slot in info.chunks.iter_mut() {
                if matches!(*slot, ChunkAssign::Requested { peer: p, .. } if p == peer) {
                    *slot = ChunkAssign::Unrequested;
                    info.requested_count = info.requested_count.saturating_sub(1);
                    released_chunks += 1;
                }
            }
            if info.downloaded_count == 0 && info.requested_count == 0 {
                empty_pieces.push(piece);
            }
        }

        for &piece in &empty_pieces {
            self.inflight.remove(&piece);
            self.chunks.mark_piece_broken_if_not_have(piece);
        }

        (released_chunks, empty_pieces)
    }

    // === QUERIES ===

    pub fn get_inflight(&self, piece: ValidPieceIndex) -> Option<&InflightPiece> {
        self.inflight.get(&piece)
    }

    #[allow(dead_code)]
    pub fn is_inflight(&self, piece: ValidPieceIndex) -> bool {
        self.inflight.contains_key(&piece)
    }

    pub fn inflight_count(&self) -> usize {
        self.inflight.len()
    }

    pub fn inflight_tier_counts(&self) -> (usize, usize) {
        let mut fast = 0;
        let mut slow = 0;
        for info in self.inflight.values() {
            match info.tier {
                PieceTier::Fast => fast += 1,
                PieceTier::Slow => slow += 1,
            }
        }
        (fast, slow)
    }

    pub fn verifying_count(&self) -> usize {
        self.verifying.len()
    }

    // === PASS-THROUGH METHODS ===

    pub fn update_only_files(
        &mut self,
        file_infos: &FileInfos,
        new_only_files: &HashSet<usize>,
    ) -> anyhow::Result<crate::chunk_tracker::HaveNeededSelected> {
        self.chunks.update_only_files(file_infos, new_only_files)
    }

    pub fn update_file_have_on_piece_completed(
        &mut self,
        piece_id: ValidPieceIndex,
        file_id: usize,
        file_info: &FileInfo,
    ) -> u64 {
        self.chunks
            .update_file_have_on_piece_completed(piece_id, file_id, file_info)
    }

    pub fn flush_have_pieces(&mut self, flush_async: bool) -> anyhow::Result<()> {
        self.chunks.get_have_pieces_mut().flush(flush_async)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bitv::BitV as BitVTrait, type_aliases::BF};
    use librqbit_core::lengths::Lengths;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn peer(id: u8) -> PeerHandle {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, id)), 6881)
    }

    fn make_test_chunk_tracker(num_pieces: u32, piece_length: u32) -> ChunkTracker {
        let total_length = piece_length as u64 * num_pieces as u64;
        let lengths = Lengths::new(total_length, piece_length).unwrap();
        let bf_len = lengths.piece_bitfield_bytes();
        let have = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());
        let mut selected = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());
        for i in 0..num_pieces as usize {
            selected.set(i, true);
        }
        let file_infos = vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: total_length,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }];
        ChunkTracker::new(have.into_dyn(), selected, lengths, &file_infos).unwrap()
    }

    fn make_test_file_infos(num_pieces: u32, piece_length: u64) -> FileInfos {
        vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: piece_length * num_pieces as u64,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }]
    }

    fn make_default_file_priorities(file_infos: &FileInfos) -> FilePriorities {
        (0..file_infos.len()).collect()
    }

    #[test]
    fn test_fast_and_slow_tiers_are_isolated() {
        let chunks = make_test_chunk_tracker(8, 65536); // 4 chunks per piece
        let mut tracker = PieceTracker::new(chunks);
        let file_infos = make_test_file_infos(8, 65536);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Slow peer opens a Slow piece
        let rs = tracker.acquire_chunks(AcquireRequest {
            peer: peer(1),
            peer_speed_bps: 30_000,
            max_chunks: 2,
            max_inflight_pieces: 16,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        assert_eq!(rs.chunks.len(), 2);
        let slow_piece = rs.chunks[0].piece_index;

        // Fast peer opens its own dedicated Fast piece, NOT joining the Slow piece!
        let rf = tracker.acquire_chunks(AcquireRequest {
            peer: peer(2),
            peer_speed_bps: 5_000_000,
            max_chunks: 2,
            max_inflight_pieces: 16,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        assert_eq!(rf.chunks.len(), 2);
        let fast_piece = rf.chunks[0].piece_index;
        assert_ne!(fast_piece, slow_piece);
        assert_eq!(tracker.inflight_tier_counts(), (1, 1));

        // Another slow peer joins the Slow piece, NEVER touching the Fast piece!
        let rs2 = tracker.acquire_chunks(AcquireRequest {
            peer: peer(3),
            peer_speed_bps: 20_000,
            max_chunks: 2,
            max_inflight_pieces: 16,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        assert_eq!(rs2.chunks.len(), 2);
        assert_eq!(rs2.chunks[0].piece_index, slow_piece);
    }

    #[test]
    fn test_multi_peer_sharing_preserves_other_peer_work_on_disconnect() {
        let chunks = make_test_chunk_tracker(2, 65536);
        let mut tracker = PieceTracker::new(chunks);
        let file_infos = make_test_file_infos(2, 65536);
        let file_priorities = make_default_file_priorities(&file_infos);

        let r1 = tracker.acquire_chunks(AcquireRequest {
            peer: peer(1),
            peer_speed_bps: 5_000_000,
            max_chunks: 2,
            max_inflight_pieces: 8,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        assert_eq!(r1.chunks.len(), 2);
        let piece0 = r1.chunks[0].piece_index;

        let r2 = tracker.acquire_chunks(AcquireRequest {
            peer: peer(2),
            peer_speed_bps: 5_000_000,
            max_chunks: 2,
            max_inflight_pieces: 8,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        assert_eq!(r2.chunks.len(), 2);
        assert_eq!(r2.chunks[0].piece_index, piece0);
        assert_eq!(tracker.inflight_count(), 1);

        let payload = vec![0u8; 16384];
        let pmsg = Piece::from_data(piece0.get(), 0, &payload);
        assert!(matches!(
            tracker.mark_chunk_downloaded(&pmsg, peer(1)),
            Some(ChunkMarkingResult::NotCompleted)
        ));

        let (released, emptied) = tracker.release_chunks_owned_by(peer(2));
        assert_eq!(released, 2);
        assert!(emptied.is_empty());
        assert!(tracker.is_inflight(piece0));
        assert_eq!(tracker.get_inflight(piece0).unwrap().downloaded_count, 1);
        assert_eq!(tracker.get_inflight(piece0).unwrap().unrequested_count(), 2);

        let r3 = tracker.acquire_chunks(AcquireRequest {
            peer: peer(3),
            peer_speed_bps: 5_000_000,
            max_chunks: 4,
            max_inflight_pieces: 8,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        assert_eq!(
            r3.chunks.iter().filter(|c| c.piece_index == piece0).count(),
            2
        );
    }

    #[test]
    fn test_release_empty_piece_requeues() {
        let chunks = make_test_chunk_tracker(4, 16384);
        let mut tracker = PieceTracker::new(chunks);
        let file_infos = make_test_file_infos(4, 16384);
        let file_priorities = make_default_file_priorities(&file_infos);

        let r1 = tracker.acquire_chunks(AcquireRequest {
            peer: peer(1),
            peer_speed_bps: 5_000_000,
            max_chunks: 2,
            max_inflight_pieces: 8,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        assert_eq!(r1.chunks.len(), 2);
        assert_eq!(tracker.inflight_count(), 2);

        let (released, emptied) = tracker.release_chunks_owned_by(peer(1));
        assert_eq!(released, 2);
        assert_eq!(emptied.len(), 2);
        assert_eq!(tracker.inflight_count(), 0);
    }

    #[test]
    fn test_verifying_requeued_on_into_chunks() {
        let chunks = make_test_chunk_tracker(2, 16384);
        let mut tracker = PieceTracker::new(chunks);
        let file_infos = make_test_file_infos(2, 16384);
        let file_priorities = make_default_file_priorities(&file_infos);

        let r1 = tracker.acquire_chunks(AcquireRequest {
            peer: peer(1),
            peer_speed_bps: 5_000_000,
            max_chunks: 1,
            max_inflight_pieces: 8,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        let p = r1.chunks[0].piece_index;
        assert!(tracker.take_inflight(p).is_some());
        assert_eq!(tracker.verifying_count(), 1);

        let ct = tracker.into_chunks();
        let mut new_tracker = PieceTracker::new(ct);
        let r2 = new_tracker.acquire_chunks(AcquireRequest {
            peer: peer(2),
            peer_speed_bps: 5_000_000,
            max_chunks: 1,
            max_inflight_pieces: 8,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |x| x == p,
            can_steal: |_| true,
        });
        assert_eq!(r2.chunks.len(), 1);
        assert_eq!(r2.chunks[0].piece_index, p);
    }
}
