//! Pillar 4: Reverse-Time Priority Materializer, 5-Level QoS Scheduler, and Multi-Transport
//! Adaptive Mirror Pool.
//!
//! Ensures live consensus (`LiveConsensus`) and interactive historical RPC witness lookups
//! (`InteractiveRpcWitness`) are NEVER starved by background history materialization, while
//! prioritizing newest-to-oldest forks (`HotRecentForks`), progressive 16-shard Temporal Merkle
//! Sweep promotion (`BackgroundHistoryShards`), and background verification/seeding
//! (`VerificationAndSeeding`).

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap, HashMap},
    time::{Duration, Instant},
};

use ethrex_common::{H256, types::BlockNumber};
use ethrex_storage::error::StoreError;
use serde::{Deserialize, Serialize};

use crate::{
    hypersync::ArchiveHistoryProfile,
    snapshot_sync::{
        SnapshotArchiveSegment, SnapshotBootstrapEntry, SnapshotFileEntry, SnapshotManifest,
    },
};

/// Five strict Quality-of-Service classes ordered from highest priority (`0`) to lowest (`4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum QosClass {
    /// Live CL Engine API, block import, and tip archiving — never starved.
    LiveConsensus = 0,
    /// Interactive historical RPC remote witness fetches (`eth_getProof`/`eth_call`).
    InteractiveRpcWitness = 1,
    /// Reverse-time recent fork materialization (Osaka -> Pectra -> Cancun -> Shanghai -> Merge).
    HotRecentForks = 2,
    /// Progressive 16-shard reverse-diff download + Temporal Merkle Sweep promotion.
    BackgroundHistoryShards = 3,
    /// Full cryptographic background audit & peer/HTTP seeding.
    VerificationAndSeeding = 4,
}

impl QosClass {
    pub const ALL: [Self; 5] = [
        Self::LiveConsensus,
        Self::InteractiveRpcWitness,
        Self::HotRecentForks,
        Self::BackgroundHistoryShards,
        Self::VerificationAndSeeding,
    ];
}

/// Per-class concurrency and bandwidth caps enforced by [`QosScheduler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QosConfig {
    pub max_total_inflight: usize,
    pub per_class_limit: [usize; 5],
}

impl Default for QosConfig {
    fn default() -> Self {
        Self {
            max_total_inflight: 16,
            per_class_limit: [
                8, // LiveConsensus
                6, // InteractiveRpcWitness
                4, // HotRecentForks
                4, // BackgroundHistoryShards
                2, // VerificationAndSeeding
            ],
        }
    }
}

/// Unit of work scheduled by the HyperSync materializer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MaterializationWork {
    /// Fetch and mount the minimal bootstrap sidecar (headers `0..=D` + tail + chain metadata).
    BootstrapSidecar { artifact: SnapshotBootstrapEntry },
    /// Fetch and install live durable state (`ethrexdb.dat` + code) at checkpoint `D`.
    DurableLiveState {
        checkpoint_block: BlockNumber,
        state: SnapshotFileEntry,
        code: SnapshotFileEntry,
    },
    /// Fetch and verify one immutable reverse-diff archive segment (newest forks first!).
    ArchiveSegment {
        fork_label: String,
        from_block: BlockNumber,
        to_block: BlockNumber,
        artifact: SnapshotArchiveSegment,
    },
    /// Download + run Temporal Merkle Sweep + promote one first-nibble shard (`0..16`).
    PromoteHistoryShard {
        shard: u8,
        from_block: BlockNumber,
        to_block: BlockNumber,
    },
    /// Download/import historical chain bodies + receipts for a fork window and rebuild the
    /// zero-wire compact local transaction locator.
    MaterializeChainHistory {
        fork_label: String,
        from_block: BlockNumber,
        to_block: BlockNumber,
    },
    /// Background cryptographic verification / seeding task.
    VerifyAndSeed {
        label: String,
        from_block: BlockNumber,
        to_block: BlockNumber,
    },
}

/// Scheduled work item carrying its QoS class, reverse-time priority key, and sequence number.
#[derive(Debug, Clone)]
pub struct ScheduledTask {
    pub id: u64,
    pub qos: QosClass,
    /// Higher `priority_block` runs first within the same QoS class (reverse-time order!).
    pub priority_block: BlockNumber,
    pub work: MaterializationWork,
}

impl PartialEq for ScheduledTask {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.qos == other.qos && self.priority_block == other.priority_block
    }
}

impl Eq for ScheduledTask {}

impl Ord for ScheduledTask {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap: smaller QosClass enum discriminant = HIGHER priority,
        // higher priority_block = HIGHER priority (reverse-time), smaller id = FIFO tiebreak.
        other
            .qos
            .cmp(&self.qos)
            .then_with(|| self.priority_block.cmp(&other.priority_block))
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl PartialOrd for ScheduledTask {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Deterministic 5-level QoS scheduler with strict per-class concurrency isolation.
#[derive(Debug)]
pub struct QosScheduler {
    cfg: QosConfig,
    next_id: u64,
    queues: [BinaryHeap<ScheduledTask>; 5],
    inflight: [usize; 5],
    completed: [u64; 5],
}

impl QosScheduler {
    pub fn new(cfg: QosConfig) -> Self {
        Self {
            cfg,
            next_id: 1,
            queues: [
                BinaryHeap::new(),
                BinaryHeap::new(),
                BinaryHeap::new(),
                BinaryHeap::new(),
                BinaryHeap::new(),
            ],
            inflight: [0; 5],
            completed: [0; 5],
        }
    }

    pub fn enqueue(
        &mut self,
        qos: QosClass,
        priority_block: BlockNumber,
        work: MaterializationWork,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.queues[qos as usize].push(ScheduledTask {
            id,
            qos,
            priority_block,
            work,
        });
        id
    }

    pub fn total_inflight(&self) -> usize {
        self.inflight.iter().sum()
    }

    pub fn pending_count(&self) -> usize {
        self.queues.iter().map(BinaryHeap::len).sum()
    }

    /// Pops the highest-priority runnable task respecting both global and per-class concurrency
    /// limits. Always prefers higher QoS classes first so live consensus and interactive RPC
    /// witness fetches are never blocked behind bulk background history transfers.
    pub fn pop_next(&mut self) -> Option<ScheduledTask> {
        let total = self.total_inflight();
        for cls in QosClass::ALL {
            let idx = cls as usize;
            if self.queues[idx].is_empty() {
                continue;
            }
            // LiveConsensus is allowed to claim its reserved headroom even if background work
            // saturated the global pool.
            let allowed_global =
                cls == QosClass::LiveConsensus || total < self.cfg.max_total_inflight;
            if allowed_global && self.inflight[idx] < self.cfg.per_class_limit[idx] {
                let task = self.queues[idx].pop()?;
                self.inflight[idx] += 1;
                return Some(task);
            }
        }
        None
    }

    pub fn mark_completed(&mut self, qos: QosClass) {
        let idx = qos as usize;
        self.inflight[idx] = self.inflight[idx].saturating_sub(1);
        self.completed[idx] += 1;
    }

    pub fn completed_count(&self, qos: QosClass) -> u64 {
        self.completed[qos as usize]
    }
}

/// Builds a reverse-time prioritized HyperSync materialization plan from a [`SnapshotManifest`]
/// and [`ArchiveHistoryProfile`], skipping any first-nibble shards already promoted in
/// `verified_shards_mask`.
pub fn plan_reverse_time_materialization(
    manifest: &SnapshotManifest,
    profile: ArchiveHistoryProfile,
    verified_shards_mask: u16,
) -> Result<Vec<(QosClass, BlockNumber, MaterializationWork)>, StoreError> {
    let mut plan = Vec::new();

    let latest_dat = manifest
        .state_snapshots
        .iter()
        .filter(|s| s.key.contains("ethrexdb.dat"))
        .max_by_key(|s| s.to_block);
    let latest_boot = manifest.bootstraps.iter().max_by_key(|b| b.to_block);
    let max_seg_block = manifest
        .archive_segments
        .iter()
        .map(|s| s.to_block)
        .max()
        .unwrap_or(0);
    let tip_block = latest_dat
        .map(|s| s.to_block)
        .or_else(|| latest_boot.map(|b| b.to_block))
        .unwrap_or(max_seg_block);

    // 1. Minimal bootstrap sidecar (highest non-consensus priority so node enters instant
    //    verified RPC mode immediately).
    if let Some(boot) = latest_boot {
        plan.push((
            QosClass::InteractiveRpcWitness,
            tip_block,
            MaterializationWork::BootstrapSidecar {
                artifact: boot.clone(),
            },
        ));
    }

    if profile == ArchiveHistoryProfile::Remote {
        // Remote profile keeps local disk minimal: bootstrap headers + verified remote witnesses.
        return Ok(plan);
    }

    // 2. Durable live state (`ethrexdb.dat` + code) so tip execution & recent state are 100% local.
    let dat = latest_dat
        .ok_or_else(|| StoreError::Custom("manifest missing ethrexdb.dat state snapshot".into()))?;
    let code = manifest
        .state_snapshots
        .iter()
        .find(|s| s.to_block == dat.to_block && s.key.contains("code"))
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "manifest missing matching ethrexdb code snapshot for block {}",
                dat.to_block
            ))
        })?;
    plan.push((
        QosClass::HotRecentForks,
        tip_block,
        MaterializationWork::DurableLiveState {
            checkpoint_block: dat.to_block,
            state: dat.clone(),
            code: code.clone(),
        },
    ));

    // 3. Immutable archive segments sorted STRICTLY REVERSE-TIME (newest fork/segment first!).
    let mut segs = manifest.archive_segments.clone();
    segs.sort_by_key(|seg| std::cmp::Reverse(seg.to_block));
    let merge_cutoff = manifest.forks.get("merge").copied().unwrap_or(15_537_394);
    for seg in &segs {
        let fork_label = infer_fork_label(seg.to_block, &manifest.forks);
        let qos = if seg.to_block >= merge_cutoff {
            QosClass::HotRecentForks
        } else {
            QosClass::BackgroundHistoryShards
        };
        plan.push((
            qos,
            seg.to_block,
            MaterializationWork::ArchiveSegment {
                fork_label,
                from_block: seg.from_block,
                to_block: seg.to_block,
                artifact: seg.clone(),
            },
        ));
    }

    // 4. Progressive 16-shard Temporal Merkle Sweep promotion for any unverified shards.
    for shard in 0..16u8 {
        if (verified_shards_mask & (1u16 << shard)) == 0 {
            plan.push((
                QosClass::BackgroundHistoryShards,
                tip_block,
                MaterializationWork::PromoteHistoryShard {
                    shard,
                    from_block: 0,
                    to_block: tip_block,
                },
            ));
        }
    }

    // 5. For `FullLocal`, schedule reverse-time fork chain payloads + zero-wire tx locator build.
    if profile == ArchiveHistoryProfile::FullLocal {
        let mut fork_windows: Vec<(String, BlockNumber)> = manifest
            .forks
            .iter()
            .map(|(name, &blk)| (name.clone(), blk))
            .collect();
        // Sort deterministically by activation block then canonical label, deduplicating fork
        // aliases that share an activation block (e.g. `pectra`/`prague`, `osaka`/`fusaka`).
        fork_windows.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        fork_windows.dedup_by_key(|w| w.1);
        if fork_windows.is_empty() {
            plan.push((
                QosClass::BackgroundHistoryShards,
                tip_block,
                MaterializationWork::MaterializeChainHistory {
                    fork_label: "genesis".into(),
                    from_block: 0,
                    to_block: tip_block,
                },
            ));
        } else {
            let mut end = tip_block;
            let mut covered_genesis = false;
            for (name, start) in fork_windows.into_iter().rev() {
                if start <= end {
                    let qos = if end >= merge_cutoff {
                        QosClass::HotRecentForks
                    } else {
                        QosClass::BackgroundHistoryShards
                    };
                    plan.push((
                        qos,
                        end,
                        MaterializationWork::MaterializeChainHistory {
                            fork_label: name,
                            from_block: start,
                            to_block: end,
                        },
                    ));
                    if start == 0 {
                        covered_genesis = true;
                        break;
                    }
                    end = start.saturating_sub(1);
                }
            }
            if !covered_genesis {
                plan.push((
                    QosClass::BackgroundHistoryShards,
                    end,
                    MaterializationWork::MaterializeChainHistory {
                        fork_label: "pre-merge".into(),
                        from_block: 0,
                        to_block: end,
                    },
                ));
            }
        }
    }

    // 6. Final background cryptographic verification & seeding pass.
    plan.push((
        QosClass::VerificationAndSeeding,
        tip_block,
        MaterializationWork::VerifyAndSeed {
            label: format!("full-archive-0-{tip_block}"),
            from_block: 0,
            to_block: tip_block,
        },
    ));

    Ok(plan)
}

fn infer_fork_label(block: BlockNumber, forks: &BTreeMap<String, BlockNumber>) -> String {
    let mut best: Option<(&str, BlockNumber)> = None;
    for (name, &act) in forks {
        if act <= block && best.is_none_or(|(_, b)| act > b) {
            best = Some((name.as_str(), act));
        }
    }
    best.map(|(n, _)| n.to_string())
        .unwrap_or_else(|| "genesis".to_string())
}

/// Supported bulk distribution transports for HyperSync snapshot & shard artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TransportEndpoint {
    /// Direct HTTP/HTTPS Range endpoint (Cloudflare R2, S3, Nginx/Caddy CDN).
    HttpRange { base_url: String },
    /// BitTorrent v2 (BEP-52) swarm with Merkle piece-hash verification and HTTP WebSeeds.
    BitTorrentV2WebSeed {
        infohash_v2: H256,
        piece_length: u32,
        web_seeds: Vec<String>,
        trackers: Vec<String>,
    },
    /// Iroh content-addressed BLAKE3 verified blob transfer over QUIC/P2P.
    IrohBlob {
        blake3_hash: H256,
        relay_urls: Vec<String>,
        peer_ids: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct MirrorHealth {
    endpoint: TransportEndpoint,
    ewma_mbps: f64,
    ewma_latency_ms: f64,
    consecutive_failures: u32,
    backoff_until: Option<Instant>,
    quarantined_byzantine: bool,
}

/// Adaptive multi-mirror / multi-transport pool that scores mirrors by throughput and latency,
/// backs off transient failures exponentially, and **permanently quarantines** any mirror that
/// ever serves a mismatched cryptographic digest.
#[derive(Debug)]
pub struct AdaptiveMirrorPool {
    mirrors: HashMap<String, MirrorHealth>,
}

impl AdaptiveMirrorPool {
    pub fn new() -> Self {
        Self {
            mirrors: HashMap::new(),
        }
    }

    pub fn add_mirror(&mut self, id: impl Into<String>, endpoint: TransportEndpoint) {
        self.mirrors.insert(
            id.into(),
            MirrorHealth {
                endpoint,
                ewma_mbps: 100.0,
                ewma_latency_ms: 50.0,
                consecutive_failures: 0,
                backoff_until: None,
                quarantined_byzantine: false,
            },
        );
    }

    /// Records a successful verified chunk transfer and updates EWMA speed & latency.
    pub fn record_success(&mut self, id: &str, bytes: u64, elapsed: Duration) {
        if let Some(m) = self.mirrors.get_mut(id) {
            let secs = elapsed.as_secs_f64().max(0.000_1);
            let mbps = (bytes as f64 * 8.0) / 1_000_000.0 / secs;
            let lat_ms = elapsed.as_secs_f64() * 1000.0;
            m.ewma_mbps = 0.7 * m.ewma_mbps + 0.3 * mbps;
            m.ewma_latency_ms = 0.7 * m.ewma_latency_ms + 0.3 * lat_ms;
            m.consecutive_failures = 0;
            m.backoff_until = None;
        }
    }

    /// Records a transient network failure and applies bounded exponential backoff.
    pub fn record_transient_failure(&mut self, id: &str, now: Instant) {
        if let Some(m) = self.mirrors.get_mut(id) {
            m.consecutive_failures = m.consecutive_failures.saturating_add(1);
            let shift = m.consecutive_failures.min(6);
            let backoff = Duration::from_secs(1u64 << shift);
            m.backoff_until = Some(now + backoff);
        }
    }

    /// Permanently quarantines a mirror that served corrupt or tampered data failing SHA-256 /
    /// BLAKE3 / MPT verification.
    pub fn quarantine_byzantine(&mut self, id: &str) {
        if let Some(m) = self.mirrors.get_mut(id) {
            m.quarantined_byzantine = true;
        }
    }

    pub fn is_quarantined(&self, id: &str) -> bool {
        self.mirrors
            .get(id)
            .is_some_and(|m| m.quarantined_byzantine)
    }

    /// Selects the highest-scoring non-quarantined, non-backed-off mirror at `now`.
    pub fn select_best(&self, now: Instant) -> Option<(&str, &TransportEndpoint)> {
        let mut best: Option<(&str, &TransportEndpoint, f64)> = None;
        for (id, m) in &self.mirrors {
            if m.quarantined_byzantine {
                continue;
            }
            if let Some(until) = m.backoff_until
                && now < until
            {
                continue;
            }
            let score = m.ewma_mbps / (1.0 + m.ewma_latency_ms / 100.0);
            let better = match best {
                None => true,
                Some((best_id, _, best_score)) => {
                    score > best_score
                        || ((score - best_score).abs() < f64::EPSILON && id.as_str() < best_id)
                }
            };
            if better {
                best = Some((id.as_str(), &m.endpoint, score));
            }
        }
        best.map(|(id, ep, _)| (id, ep))
    }

    pub fn healthy_count(&self, now: Instant) -> usize {
        self.mirrors
            .values()
            .filter(|m| {
                !m.quarantined_byzantine && m.backoff_until.is_none_or(|until| now >= until)
            })
            .count()
    }
}

impl Default for AdaptiveMirrorPool {
    fn default() -> Self {
        Self::new()
    }
}
