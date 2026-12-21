#![forbid(unsafe_code)]

//! Chain History Snapshot Sync v2: `#6673`-compatible retention profiles, fail-closed v2
//! manifest resolution, full `0..=D` canonical header & payload cryptographic verification,
//! bounded-RAM `CompactTxLocatorV2` construction, crash-atomic generation publication, and
//! streaming `.ere`/`.erae`/`Store` history segment exporters for Cloudflare R2.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use ethrex_common::{
    H256,
    types::{BlockBody, BlockNumber, ChainConfig},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    Store,
    error::StoreError,
    history_file::{
        DEFAULT_HISTORY_CHUNK_BLOCKS, HistoryComponent, HistoryFileReader, HistoryFileWriter,
        compress_history_frame,
    },
    history_router::{
        HISTORY_GENERATION_SCHEMA_VERSION, HistoryGenerationManifest, HistorySegmentRouter,
        LOWEST_PRUNABLE_BLOCK, MountedHistorySegmentDescriptor, generation_dir, objects_dir,
        publish_history_generation,
    },
    packed_history::{decode_block_receipts, encode_block_receipts},
    tx_locator_v2::CompactTxLocatorV2Builder,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{
    erae::{EraEFile, discover_erae_files, verify_block_and_receipts},
    snapshot_sync::{SnapshotManifest, resolve_from_fork},
};

/// Minimum CL block-retention window (ACDE `ethereum/pm#2197` / `ethrex#6673`): 33,024 consensus epochs.
pub const CL_WINDOW_EPOCHS: u64 = 33_024;
/// Slots per Ethereum consensus epoch.
pub const SLOTS_PER_EPOCH: u64 = 32;
/// Safety buffer blocks retained below the epoch barrier (`ethrex#6673`).
pub const PRUNE_SAFETY_BUFFER_BLOCKS: u64 = 7_200;
/// Canonical wire/storage format tag for `HistoryFileV1` segments in Manifest v2.
pub const HISTORY_SEGMENT_FORMAT_V1: &str = "ethrex-history-v1";
/// Default Zstd level for published immutable `HistoryFileV1` segments (proven optimal in Phase 0:
/// `237.7 B/tx`, `0.666x` vs `.ere` Snappy, `4.16 GiB/s` client verification).
pub const DEFAULT_HISTORY_ZSTD_LEVEL: i32 = 9;

/// Chain history retention / download profile (`ethrex#6673` & Snapshot Sync v2 compatible).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryRetentionProfile {
    /// No historical chain payloads beyond the minimal bootstrap tail (explicit below-CL opt-in).
    None,
    /// ACDE / `ethrex#6673` default: `33,024` consensus epochs (~1.06M blocks / ~4.8 months).
    ClWindow,
    /// Exact epoch count (`<N>epochs`), converted purely by block-number barrier
    /// `head.saturating_sub(epochs * 32 + 7200)`.
    Epochs(u64),
    /// History from a named execution fork onward (e.g. `from-fork:pectra`, `from-fork:merge`).
    FromFork(String),
    /// Complete history from genesis `#0` through target head.
    All,
}

impl HistoryRetentionProfile {
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        let s = raw.trim().to_ascii_lowercase();
        match s.as_str() {
            "none" | "off" => Ok(Self::None),
            "cl-window" => Ok(Self::ClWindow),
            "all" | "full" => Ok(Self::All),
            _ if s.starts_with("from-fork:") => {
                let fork = s.trim_start_matches("from-fork:").trim();
                if fork.is_empty() {
                    return Err(StoreError::Custom(
                        "invalid --history value: `from-fork:<fork>` requires a fork name".into(),
                    ));
                }
                Ok(Self::FromFork(fork.to_string()))
            }
            _ if s.ends_with("epochs") => {
                let digits = s.trim_end_matches("epochs").trim();
                let n = digits.parse::<u64>().map_err(|_| {
                    StoreError::Custom(format!(
                        "invalid --history epoch count in `{raw}`: expected `<N>epochs`"
                    ))
                })?;
                if n == 0 {
                    return Err(StoreError::Custom(
                        "invalid --history `0epochs`: use `none` or a positive epoch count".into(),
                    ));
                }
                Ok(Self::Epochs(n))
            }
            _ => Err(StoreError::Custom(format!(
                "invalid --history profile `{raw}`: expected `none`, `cl-window`, `all`, `<N>epochs`, or `from-fork:<fork>`"
            ))),
        }
    }

    /// Computes the exact block-number barrier for `head` (pure block-number math, never host
    /// wall-clock time; never underflows).
    pub fn barrier_block_for_epochs(head: BlockNumber, epochs: u64) -> BlockNumber {
        let window_blocks = epochs
            .saturating_mul(SLOTS_PER_EPOCH)
            .saturating_add(PRUNE_SAFETY_BUFFER_BLOCKS);
        head.saturating_sub(window_blocks)
    }

    /// Resolves the lowest block height required by this profile at `target_block`.
    /// Returns `Ok(None)` for `HistoryRetentionProfile::None`.
    pub fn resolve_floor(
        &self,
        target_block: BlockNumber,
        chain_config: &ChainConfig,
        manifest_forks: &BTreeMap<String, BlockNumber>,
    ) -> Result<Option<BlockNumber>, StoreError> {
        match self {
            Self::None => Ok(None),
            Self::All => Ok(Some(0)),
            Self::ClWindow => Ok(Some(Self::barrier_block_for_epochs(
                target_block,
                CL_WINDOW_EPOCHS,
            ))),
            Self::Epochs(n) => Ok(Some(Self::barrier_block_for_epochs(target_block, *n))),
            Self::FromFork(fork) => {
                let floor = resolve_from_fork(fork, chain_config, manifest_forks)?;
                Ok(Some(floor.min(target_block)))
            }
        }
    }

    /// Returns `true` if this profile retains strictly less history than `cl-window` at
    /// `target_block` (requiring explicit `--below-cl-window` opt-in for pruning per `#6673`).
    pub fn is_below_cl_window(
        &self,
        target_block: BlockNumber,
        chain_config: &ChainConfig,
        manifest_forks: &BTreeMap<String, BlockNumber>,
    ) -> Result<bool, StoreError> {
        let cl_floor = Self::barrier_block_for_epochs(target_block, CL_WINDOW_EPOCHS);
        match self.resolve_floor(target_block, chain_config, manifest_forks)? {
            None => Ok(true),
            Some(floor) => Ok(floor > cl_floor),
        }
    }
}

/// One downloadable immutable `HistoryFileV1` object entry in Manifest v2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotHistoryObject {
    pub key: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub codec: String,
}

/// One immutable chain history segment descriptor in Manifest v2 (`chain_history_segments`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotHistorySegment {
    pub id: String,
    pub fork: String,
    pub from_block: BlockNumber,
    pub to_block: BlockNumber,
    pub parent_hash: H256,
    pub first_hash: H256,
    pub block_hash: H256,
    pub block_count: u64,
    pub transaction_count: u64,
    pub format: String,
    pub chunk_blocks: u32,
    pub bodies: SnapshotHistoryObject,
    pub receipts: SnapshotHistoryObject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bals: Option<SnapshotHistoryObject>,
}

/// Transaction locator specification in Manifest v2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotTxLocatorSpec {
    pub version: u32,
    pub strategy: String,
}

/// Resolved contiguous chain-history download & verification plan.
#[derive(Debug, Clone)]
pub struct ResolvedHistoryPlan {
    pub requested_floor: BlockNumber,
    pub actual_first_block: BlockNumber,
    pub target_block: BlockNumber,
    pub target_hash: H256,
    pub segments: Vec<SnapshotHistorySegment>,
    pub total_download_bytes: u64,
    pub total_transactions: u64,
}

fn validate_sha256_hex(hex_str: &str, label: &str) -> Result<String, StoreError> {
    let norm = hex_str.trim().to_ascii_lowercase();
    if norm.len() != 64 || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StoreError::Custom(format!(
            "invalid SHA-256 digest for {label}: {hex_str:?}"
        )));
    }
    Ok(norm)
}

fn validate_history_object(
    obj: &SnapshotHistoryObject,
    label: &str,
    seen_keys: &mut HashSet<String>,
) -> Result<(), StoreError> {
    if obj.key.is_empty() || obj.key.contains("..") || obj.key.contains('\0') {
        return Err(StoreError::Custom(format!(
            "unsafe object key {:?} for {label}",
            obj.key
        )));
    }
    if !seen_keys.insert(obj.key.clone()) {
        return Err(StoreError::Custom(format!(
            "duplicate history object key {:?} in manifest",
            obj.key
        )));
    }
    let _ = validate_sha256_hex(&obj.sha256, label)?;
    if obj.size_bytes == 0 {
        return Err(StoreError::Custom(format!(
            "zero-byte history object {:?} for {label}",
            obj.key
        )));
    }
    Ok(())
}

/// Resolves and fail-closed validates the exact disjoint contiguous chain-history segment suffix
/// covering `[requested_floor ..= target_block]` from a v2 [`SnapshotManifest`].
pub fn resolve_history_plan(
    manifest: &SnapshotManifest,
    target_block: BlockNumber,
    target_hash: H256,
    profile: &HistoryRetentionProfile,
    chain_config: &ChainConfig,
) -> Result<Option<ResolvedHistoryPlan>, StoreError> {
    let Some(requested_floor) =
        profile.resolve_floor(target_block, chain_config, &manifest.forks)?
    else {
        return Ok(None);
    };
    if manifest.chain_history_segments.is_empty() {
        return Err(StoreError::Custom(
            "history profile requested, but manifest contains no `chain_history_segments` (v1-only catalog)"
                .into(),
        ));
    }
    if let Some(cid) = manifest.chain_id
        && cid != chain_config.chain_id
    {
        return Err(StoreError::Custom(format!(
            "manifest chain_id {cid} != local chain_id {}",
            chain_config.chain_id
        )));
    }

    let mut all_segs: Vec<SnapshotHistorySegment> = manifest
        .chain_history_segments
        .iter()
        .filter(|s| s.to_block <= target_block)
        .cloned()
        .collect();
    all_segs.sort_by_key(|s| (s.from_block, s.to_block));

    // Walk backward from `target_block` using DISJOINT inclusive seams (`prev.to_block + 1 == next.from_block`
    // and `prev.block_hash == next.parent_hash`).
    let mut cursor = target_block;
    let mut suffix_rev: Vec<SnapshotHistorySegment> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    loop {
        let seg = all_segs
            .iter()
            .find(|s| s.to_block == cursor)
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "manifest chain_history_segments has a gap ending at block {cursor} (requested down to {requested_floor})"
                ))
            })?
            .clone();

        if seg.format != HISTORY_SEGMENT_FORMAT_V1 {
            return Err(StoreError::Custom(format!(
                "history segment {:?} has unsupported format {:?} (expected {HISTORY_SEGMENT_FORMAT_V1})",
                seg.id, seg.format
            )));
        }
        if seg.to_block < seg.from_block {
            return Err(StoreError::Custom(format!(
                "history segment {:?} has invalid range {}..={}",
                seg.id, seg.from_block, seg.to_block
            )));
        }
        let expected_count = seg
            .to_block
            .checked_sub(seg.from_block)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| StoreError::Custom("history segment block_count overflow".into()))?;
        if seg.block_count != expected_count {
            return Err(StoreError::Custom(format!(
                "history segment {:?} block_count {} != derived {expected_count}",
                seg.id, seg.block_count
            )));
        }
        validate_history_object(&seg.bodies, &format!("{}.bodies", seg.id), &mut seen_keys)?;
        validate_history_object(
            &seg.receipts,
            &format!("{}.receipts", seg.id),
            &mut seen_keys,
        )?;
        if let Some(ref bals) = seg.bals {
            validate_history_object(bals, &format!("{}.bals", seg.id), &mut seen_keys)?;
        }

        if let Some(newer) = suffix_rev.last() {
            let expected_next = seg
                .to_block
                .checked_add(1)
                .ok_or_else(|| StoreError::Custom("history seam overflow".into()))?;
            if newer.from_block != expected_next {
                return Err(StoreError::Custom(format!(
                    "history segment seam gap: {:?} ends at {}, {:?} starts at {}",
                    seg.id, seg.to_block, newer.id, newer.from_block
                )));
            }
            if newer.parent_hash != seg.block_hash {
                return Err(StoreError::Custom(format!(
                    "history segment seam hash mismatch between {:?} ({:#x}) and {:?} (parent {:#x})",
                    seg.id, seg.block_hash, newer.id, newer.parent_hash
                )));
            }
        } else if seg.block_hash != target_hash {
            return Err(StoreError::Custom(format!(
                "newest history segment {:?} block_hash {:#x} != target checkpoint {target_hash:#x}",
                seg.id, seg.block_hash
            )));
        }

        let seg_from = seg.from_block;
        suffix_rev.push(seg);
        if seg_from <= requested_floor || seg_from == 0 {
            break;
        }
        cursor = seg_from - 1;
    }

    suffix_rev.reverse();
    let actual_first_block = suffix_rev[0].from_block;
    let mut total_download_bytes = 0u64;
    let mut total_transactions = 0u64;
    for seg in &suffix_rev {
        let bal_sz = seg.bals.as_ref().map_or(0, |b| b.size_bytes);
        total_download_bytes = total_download_bytes
            .checked_add(seg.bodies.size_bytes)
            .and_then(|n| n.checked_add(seg.receipts.size_bytes))
            .and_then(|n| n.checked_add(bal_sz))
            .ok_or_else(|| StoreError::Custom("history download byte total overflow".into()))?;
        total_transactions = total_transactions
            .checked_add(seg.transaction_count)
            .ok_or_else(|| StoreError::Custom("history transaction_count overflow".into()))?;
    }

    Ok(Some(ResolvedHistoryPlan {
        requested_floor,
        actual_first_block,
        target_block,
        target_hash,
        segments: suffix_rev,
        total_download_bytes,
        total_transactions,
    }))
}

/// Cryptographically verifies the ENTIRE canonical header chain `0..=target_block` (`chain_from = 0`)
/// inside `store`:
/// - `canonical_hash[0] == expected_genesis_hash`
/// - `canonical_hash[target_block] == expected_target_hash`
/// - For every `N in 0..=target_block`:
///   - `header[N].number == N`
///   - `header[N].hash() == canonical_hash[N]`
///   - `block_numbers[canonical_hash[N]] == N`
///   - For `N > 0`: `header[N].parent_hash == canonical_hash[N - 1]`
pub fn verify_canonical_header_chain(
    store: &Store,
    expected_genesis_hash: H256,
    target_block: BlockNumber,
    expected_target_hash: H256,
) -> Result<(), StoreError> {
    let started = Instant::now();
    let gen_hash = store
        .get_canonical_block_hash_sync(0)?
        .ok_or_else(|| StoreError::Custom("missing canonical genesis hash at block 0".into()))?;
    if gen_hash != expected_genesis_hash {
        return Err(StoreError::Custom(format!(
            "genesis canonical hash {gen_hash:#x} != expected {expected_genesis_hash:#x}"
        )));
    }
    let tip_hash = store
        .get_canonical_block_hash_sync(target_block)?
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "missing canonical hash at target block {target_block}"
            ))
        })?;
    if tip_hash != expected_target_hash {
        return Err(StoreError::Custom(format!(
            "target block {target_block} canonical hash {tip_hash:#x} != expected {expected_target_hash:#x}"
        )));
    }

    // Verify in parallel windows of 16,384 blocks (checking parent linkage across every boundary).
    const WINDOW: u64 = 16_384;
    let total_blocks = target_block
        .checked_add(1)
        .ok_or_else(|| StoreError::Custom("target_block overflow".into()))?;
    let window_count = total_blocks.div_ceil(WINDOW);

    (0..window_count)
        .into_par_iter()
        .try_for_each(|w| -> Result<(), StoreError> {
            let start = w * WINDOW;
            let end = (start + WINDOW - 1).min(target_block);
            let mut prev_hash = if start == 0 {
                None
            } else {
                Some(
                    store
                        .get_canonical_block_hash_sync(start - 1)?
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "missing canonical hash at boundary block {}",
                                start - 1
                            ))
                        })?,
                )
            };
            for n in start..=end {
                let canon_hash = store
                    .get_canonical_block_hash_sync(n)?
                    .ok_or_else(|| {
                        StoreError::Custom(format!("missing canonical hash at block {n}"))
                    })?;
                let header = store
                    .get_block_header_by_hash(canon_hash)?
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "missing header for canonical block {n} ({canon_hash:#x})"
                        ))
                    })?;
                if header.number != n {
                    return Err(StoreError::Custom(format!(
                        "header at block {n} claims number {}",
                        header.number
                    )));
                }
                let actual_hash = header.hash();
                if actual_hash != canon_hash {
                    return Err(StoreError::Custom(format!(
                        "header hash mismatch at block {n}: computed {actual_hash:#x} != canonical {canon_hash:#x}"
                    )));
                }
                let num_lookup = store.get_block_number_sync(canon_hash)?;
                if num_lookup != Some(n) {
                    return Err(StoreError::Custom(format!(
                        "block_numbers[{canon_hash:#x}] = {num_lookup:?}, expected Some({n})"
                    )));
                }
                if let Some(expected_parent) = prev_hash
                    && header.parent_hash != expected_parent
                {
                    return Err(StoreError::Custom(format!(
                        "header parent_hash discontinuity at block {n}: parent {:#x} != block {} hash {expected_parent:#x}",
                        header.parent_hash,
                        n - 1
                    )));
                }
                prev_hash = Some(canon_hash);
            }
            Ok(())
        })?;

    info!(
        target_block,
        elapsed_secs = started.elapsed().as_secs_f64(),
        "Verified complete canonical header chain 0..=D"
    );
    Ok(())
}

/// Cryptographically verifies every downloaded `HistoryFileV1` segment against the canonical
/// headers in `store` (`transactions_root`, `ommers_hash`, `withdrawals_root`, `receipts_root`,
/// `logs_bloom`), builds `CompactTxLocatorV2` in bounded RAM (`< 2 GiB`), atomically publishes
/// generation `generation`, mounts it into `store`, and persists exact coverage bounds.
pub async fn verify_index_and_publish_history(
    datadir: &Path,
    store: &Store,
    chain_id: u64,
    genesis_hash: H256,
    plan: &ResolvedHistoryPlan,
    generation: u64,
) -> Result<Arc<HistorySegmentRouter>, StoreError> {
    let started = Instant::now();
    // 1. Always verify full canonical header chain 0..=D first!
    verify_canonical_header_chain(store, genesis_hash, plan.target_block, plan.target_hash)?;

    let objs = objects_dir(datadir);
    let gen_dir = generation_dir(datadir, generation);
    let locator_dir = gen_dir.join("locator");
    let spill_dir = datadir.join(format!(
        ".tx_locator_v2_spill_gen{generation}_{}",
        std::process::id()
    ));

    let mut locator_builder = CompactTxLocatorV2Builder::new(&spill_dir)?;
    let mut mounted_descriptors = Vec::with_capacity(plan.segments.len());
    let mut total_verified_blocks = 0u64;
    let mut total_verified_txs = 0u64;

    for seg in &plan.segments {
        let bodies_obj = format!("{}.bodies", seg.bodies.sha256.to_ascii_lowercase());
        let receipts_obj = format!("{}.receipts", seg.receipts.sha256.to_ascii_lowercase());
        let bals_obj = seg
            .bals
            .as_ref()
            .map(|b| format!("{}.bals", b.sha256.to_ascii_lowercase()));

        let bodies_reader = HistoryFileReader::open(&objs.join(&bodies_obj))?;
        let receipts_reader = HistoryFileReader::open(&objs.join(&receipts_obj))?;
        let _ = bodies_reader.verify_all_frames()?;
        let _ = receipts_reader.verify_all_frames()?;
        if let Some(ref bname) = bals_obj {
            let bals_reader = HistoryFileReader::open(&objs.join(bname))?;
            let _ = bals_reader.verify_all_frames()?;
        }

        // Verify every block in this segment in parallel batches of 2,048 blocks, preserving
        // deterministic ascending order for `CompactTxLocatorV2Builder::push_block`.
        const VERIFY_BATCH: u64 = 2_048;
        let mut cursor = seg.from_block;
        while cursor <= seg.to_block {
            let batch_end = (cursor + VERIFY_BATCH - 1).min(seg.to_block);
            let batch_hashes: Vec<(BlockNumber, Vec<H256>)> = (cursor..=batch_end)
                .into_par_iter()
                .map(|blk| -> Result<(BlockNumber, Vec<H256>), StoreError> {
                    let canon_hash = store
                        .get_canonical_block_hash_sync(blk)?
                        .ok_or_else(|| {
                            StoreError::Custom(format!("missing canonical hash for block {blk}"))
                        })?;
                    let header = store
                        .get_block_header_by_hash(canon_hash)?
                        .ok_or_else(|| {
                            StoreError::Custom(format!("missing header for block {blk}"))
                        })?;
                    let body_rlp = bodies_reader
                        .get_payload(blk, canon_hash)?
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "history segment {:?} missing body for canonical block {blk} ({canon_hash:#x})",
                                seg.id
                            ))
                        })?;
                    let rcpt_bytes = receipts_reader
                        .get_payload(blk, canon_hash)?
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "history segment {:?} missing receipts for canonical block {blk} ({canon_hash:#x})",
                                seg.id
                            ))
                        })?;
                    let body = BlockBody::decode(&body_rlp).map_err(|e| {
                        StoreError::Custom(format!("decode body at block {blk}: {e}"))
                    })?;
                    let receipts = if rcpt_bytes.is_empty() {
                        Vec::new()
                    } else {
                        decode_block_receipts(&rcpt_bytes)?
                    };
                    verify_block_and_receipts(&header, &body, &receipts)?;
                    let tx_hashes: Vec<H256> = body
                        .transactions
                        .iter()
                        .map(|t| t.hash(&NativeCrypto))
                        .collect();
                    Ok((blk, tx_hashes))
                })
                .collect::<Result<Vec<_>, StoreError>>()?;

            for (blk, tx_hashes) in batch_hashes {
                total_verified_txs = total_verified_txs
                    .checked_add(tx_hashes.len() as u64)
                    .ok_or_else(|| StoreError::Custom("verified tx count overflow".into()))?;
                locator_builder.push_block(blk, &tx_hashes)?;
                total_verified_blocks += 1;
            }
            cursor = batch_end.saturating_add(1);
        }

        mounted_descriptors.push(MountedHistorySegmentDescriptor {
            id: seg.id.clone(),
            first_block: seg.from_block,
            last_block: seg.to_block,
            parent_hash: seg.parent_hash,
            first_hash: seg.first_hash,
            last_hash: seg.block_hash,
            bodies_object: bodies_obj,
            bodies_sha256: seg.bodies.sha256.to_ascii_lowercase(),
            receipts_object: receipts_obj,
            receipts_sha256: seg.receipts.sha256.to_ascii_lowercase(),
            bals_object: bals_obj,
            bals_sha256: seg.bals.as_ref().map(|b| b.sha256.to_ascii_lowercase()),
        });
    }

    let loc_manifest = locator_builder.finish(&locator_dir)?;
    let gen_manifest = HistoryGenerationManifest {
        schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
        generation,
        chain_id,
        genesis_hash,
        first_block: plan.actual_first_block,
        last_block: plan.target_block,
        body_floor: plan.actual_first_block,
        receipt_floor: plan.actual_first_block,
        tx_index_floor: Some(loc_manifest.first_block),
        verified_through: plan.target_block,
        segments: mounted_descriptors,
        locator_dir: Some("locator".to_string()),
    };

    let router = publish_history_generation(datadir, &gen_manifest, false)?;
    store.set_mounted_history(Some(router.clone()))?;
    store
        .publish_mounted_history_bounds(
            plan.actual_first_block,
            plan.actual_first_block,
            Some(loc_manifest.first_block),
            plan.target_block,
            generation,
        )
        .await?;

    info!(
        generation,
        blocks = total_verified_blocks,
        txs = total_verified_txs,
        first_block = plan.actual_first_block,
        last_block = plan.target_block,
        locator_bytes = loc_manifest.total_bytes_on_disk,
        elapsed_secs = started.elapsed().as_secs_f64(),
        "Verified, indexed, and atomically published Chain History generation"
    );
    Ok(router)
}

/// Configuration for exporting immutable `HistoryFileV1` segments for R2 publication.
#[derive(Debug, Clone)]
pub struct HistoryExportConfig {
    pub chain_id: u64,
    pub genesis_hash: H256,
    pub network: String,
    pub key_prefix: String,
    pub fork_label: String,
    pub chunk_blocks: u32,
    pub zstd_level: i32,
}

impl Default for HistoryExportConfig {
    fn default() -> Self {
        Self {
            chain_id: 1,
            genesis_hash: H256::zero(),
            network: "mainnet".to_string(),
            key_prefix: "mainnet/v2/history/objects".to_string(),
            fork_label: "mainnet".to_string(),
            chunk_blocks: DEFAULT_HISTORY_CHUNK_BLOCKS,
            zstd_level: DEFAULT_HISTORY_ZSTD_LEVEL,
        }
    }
}

/// Exports one verified immutable `HistoryFileV1` segment (`<sha256>.bodies` + `<sha256>.receipts`)
/// for `[from_block..=to_block]` from an open `Store` (verifying every block against its canonical
/// header!).
pub fn export_history_segment_from_store(
    store: &Store,
    from_block: BlockNumber,
    to_block: BlockNumber,
    output_dir: &Path,
    cfg: &HistoryExportConfig,
) -> Result<SnapshotHistorySegment, StoreError> {
    if to_block < from_block {
        return Err(StoreError::Custom(format!(
            "invalid export range {from_block}..={to_block}"
        )));
    }
    fs::create_dir_all(output_dir)
        .map_err(|e| StoreError::Custom(format!("create {}: {e}", output_dir.display())))?;

    let tmp_bodies = output_dir.join(format!(".export_{from_block}_{to_block}.bodies"));
    let tmp_receipts = output_dir.join(format!(".export_{from_block}_{to_block}.receipts"));
    let mut bw = HistoryFileWriter::create(
        &tmp_bodies,
        HistoryComponent::Bodies,
        cfg.chain_id,
        cfg.genesis_hash,
        cfg.chunk_blocks,
        cfg.zstd_level,
    )?;
    let mut rw = HistoryFileWriter::create(
        &tmp_receipts,
        HistoryComponent::Receipts,
        cfg.chain_id,
        cfg.genesis_hash,
        cfg.chunk_blocks,
        cfg.zstd_level,
    )?;

    let mut first_hash = H256::zero();
    let mut parent_hash = H256::zero();
    let mut last_hash = H256::zero();
    let mut prev_hash: Option<H256> = None;
    let mut total_txs = 0u64;

    // Process in chunks of `chunk_blocks` * 16 (1024 blocks) so verification + Zstd compression
    // saturate all CPU cores while holding bounded memory.
    let batch_blocks = u64::from(cfg.chunk_blocks) * 16;
    let mut cursor = from_block;
    while cursor <= to_block {
        let batch_end = (cursor + batch_blocks - 1).min(to_block);
        let decoded: Vec<(BlockNumber, H256, H256, Vec<u8>, Vec<u8>, u64)> = (cursor..=batch_end)
            .into_par_iter()
            .map(|blk| -> Result<_, StoreError> {
                let canon_hash = store
                    .get_canonical_block_hash_sync(blk)?
                    .ok_or_else(|| StoreError::Custom(format!("missing canonical hash {blk}")))?;
                let header = store
                    .get_block_header_by_hash(canon_hash)?
                    .ok_or_else(|| StoreError::Custom(format!("missing header {blk}")))?;
                let body = store
                    .get_block_body_by_hash_sync(canon_hash)?
                    .ok_or_else(|| StoreError::Custom(format!("missing body {blk}")))?;
                let receipts = store.get_receipts_for_block_sync(&canon_hash)?;
                verify_block_and_receipts(&header, &body, &receipts)?;
                let tx_cnt = body.transactions.len() as u64;
                let body_rlp = body.encode_to_vec();
                let rcpt_bytes = encode_block_receipts(&receipts)?.unwrap_or_default();
                Ok((
                    blk,
                    canon_hash,
                    header.parent_hash,
                    body_rlp,
                    rcpt_bytes,
                    tx_cnt,
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;

        for &(blk, hash, parent, _, _, tx_cnt) in &decoded {
            if blk == from_block {
                first_hash = hash;
                parent_hash = parent;
            }
            if let Some(prev) = prev_hash
                && parent != prev
            {
                return Err(StoreError::Custom(format!(
                    "parent_hash discontinuity at block {blk}: {parent:#x} != {prev:#x}"
                )));
            }
            prev_hash = Some(hash);
            last_hash = hash;
            total_txs = total_txs
                .checked_add(tx_cnt)
                .ok_or_else(|| StoreError::Custom("export tx count overflow".into()))?;
        }

        let cb = cfg.chunk_blocks as usize;
        let body_frames: Vec<(u64, u32, u32, Vec<u8>)> = decoded
            .par_chunks(cb)
            .map(|ch| {
                let entries: Vec<(H256, &[u8])> = ch
                    .iter()
                    .map(|(_, h, _, b, _, _)| (*h, b.as_slice()))
                    .collect();
                let (raw_len, comp) =
                    compress_history_frame(&entries, cfg.chunk_blocks, cfg.zstd_level)?;
                Ok((ch[0].0, ch.len() as u32, raw_len, comp))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let rcpt_frames: Vec<(u64, u32, u32, Vec<u8>)> = decoded
            .par_chunks(cb)
            .map(|ch| {
                let entries: Vec<(H256, &[u8])> = ch
                    .iter()
                    .map(|(_, h, _, _, r, _)| (*h, r.as_slice()))
                    .collect();
                let (raw_len, comp) =
                    compress_history_frame(&entries, cfg.chunk_blocks, cfg.zstd_level)?;
                Ok((ch[0].0, ch.len() as u32, raw_len, comp))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;

        for (first, cnt, raw_len, comp) in body_frames {
            bw.push_precompressed_frame(first, cnt, raw_len, &comp)?;
        }
        for (first, cnt, raw_len, comp) in rcpt_frames {
            rw.push_precompressed_frame(first, cnt, raw_len, &comp)?;
        }
        cursor = batch_end.saturating_add(1);
    }

    let bsum = bw.finish()?;
    let rsum = rw.finish()?;
    let b_sha = hex::encode(bsum.file_sha256);
    let r_sha = hex::encode(rsum.file_sha256);
    let final_bodies = output_dir.join(format!("{b_sha}.bodies"));
    let final_receipts = output_dir.join(format!("{r_sha}.receipts"));
    fs::rename(&tmp_bodies, &final_bodies)
        .map_err(|e| StoreError::Custom(format!("rename {}: {e}", final_bodies.display())))?;
    fs::rename(&tmp_receipts, &final_receipts)
        .map_err(|e| StoreError::Custom(format!("rename {}: {e}", final_receipts.display())))?;

    let prefix = cfg.key_prefix.trim_end_matches('/');
    let id = format!("{}-{:08}-{:08}", cfg.fork_label, from_block, to_block);
    Ok(SnapshotHistorySegment {
        id,
        fork: cfg.fork_label.clone(),
        from_block,
        to_block,
        parent_hash,
        first_hash,
        block_hash: last_hash,
        block_count: to_block - from_block + 1,
        transaction_count: total_txs,
        format: HISTORY_SEGMENT_FORMAT_V1.to_string(),
        chunk_blocks: cfg.chunk_blocks,
        bodies: SnapshotHistoryObject {
            key: format!("{prefix}/{b_sha}.bodies"),
            sha256: b_sha,
            size_bytes: bsum.file_size_bytes,
            codec: "bodies_v2-zstd".to_string(),
        },
        receipts: SnapshotHistoryObject {
            key: format!("{prefix}/{r_sha}.receipts"),
            sha256: r_sha,
            size_bytes: rsum.file_size_bytes,
            codec: "receipts_v4-zstd".to_string(),
        },
        bals: None,
    })
}

/// Exports verified immutable `HistoryFileV1` segments from a directory of `.ere` / `.erae`
/// files covering `[from_epoch..=to_epoch]`, grouping `epochs_per_segment` consecutive epochs
/// into each ~2–4 GiB immutable object pair (`<sha256>.bodies` + `<sha256>.receipts`).
pub fn export_history_segments_from_ere_dir(
    ere_dir: &Path,
    from_epoch: u64,
    to_epoch: u64,
    epochs_per_segment: usize,
    output_dir: &Path,
    cfg: &HistoryExportConfig,
) -> Result<Vec<SnapshotHistorySegment>, StoreError> {
    if epochs_per_segment == 0 {
        return Err(StoreError::Custom("epochs_per_segment must be >= 1".into()));
    }
    let all_files = discover_erae_files(ere_dir, Some(&cfg.network))?;
    let selected: Vec<(PathBuf, u64)> = all_files
        .into_iter()
        .filter(|(_, name)| name.epoch >= from_epoch && name.epoch <= to_epoch)
        .map(|(p, n)| (p, n.epoch))
        .collect();
    if selected.is_empty() {
        return Err(StoreError::Custom(format!(
            "no .ere/.erae files for network {} in epoch range {from_epoch}..={to_epoch}",
            cfg.network
        )));
    }
    // Enforce strictly contiguous epochs with zero gaps.
    for pair in selected.windows(2) {
        if pair[1].1 != pair[0].1 + 1 {
            return Err(StoreError::Custom(format!(
                "missing epoch between {} and {} in {}",
                pair[0].1,
                pair[1].1,
                ere_dir.display()
            )));
        }
    }

    fs::create_dir_all(output_dir)
        .map_err(|e| StoreError::Custom(format!("create {}: {e}", output_dir.display())))?;

    let mut segments = Vec::new();
    let mut prev_seg_last_hash: Option<H256> = None;

    for group in selected.chunks(epochs_per_segment) {
        let mut first_block_opt: Option<BlockNumber> = None;
        let mut last_block = 0u64;
        let mut first_hash = H256::zero();
        let mut parent_hash = H256::zero();
        let mut last_hash = H256::zero();
        let mut prev_block_hash = prev_seg_last_hash;
        let mut total_txs = 0u64;

        let group_start_ep = group[0].1;
        let group_end_ep = group[group.len() - 1].1;
        let tmp_bodies = output_dir.join(format!(".ere_ep_{group_start_ep}_{group_end_ep}.bodies"));
        let tmp_receipts =
            output_dir.join(format!(".ere_ep_{group_start_ep}_{group_end_ep}.receipts"));
        let mut bw = HistoryFileWriter::create(
            &tmp_bodies,
            HistoryComponent::Bodies,
            cfg.chain_id,
            cfg.genesis_hash,
            cfg.chunk_blocks,
            cfg.zstd_level,
        )?;
        let mut rw = HistoryFileWriter::create(
            &tmp_receipts,
            HistoryComponent::Receipts,
            cfg.chain_id,
            cfg.genesis_hash,
            cfg.chunk_blocks,
            cfg.zstd_level,
        )?;

        for (path, _ep) in group {
            let mut file = EraEFile::open(path, None)?;
            let first = file.first_block();
            let last = file.last_block();
            let mut raws = Vec::with_capacity(file.block_count());
            for blk in first..=last {
                raws.push(file.read_raw_block_records(blk)?);
            }
            let verified: Vec<(BlockNumber, H256, H256, Vec<u8>, Vec<u8>, u64)> = raws
                .par_iter()
                .map(|raw| -> Result<_, StoreError> {
                    let (block, receipts) = raw.decode_and_verify()?;
                    let h = block.hash();
                    let p = block.header.parent_hash;
                    let tx_cnt = block.body.transactions.len() as u64;
                    let body_rlp = block.body.encode_to_vec();
                    let rcpt_bytes = encode_block_receipts(&receipts)?.unwrap_or_default();
                    Ok((block.header.number, h, p, body_rlp, rcpt_bytes, tx_cnt))
                })
                .collect::<Result<Vec<_>, StoreError>>()?;

            for &(blk, hash, parent, _, _, tx_cnt) in &verified {
                if first_block_opt.is_none() {
                    first_block_opt = Some(blk);
                    first_hash = hash;
                    parent_hash = parent;
                }
                if let Some(prev) = prev_block_hash
                    && parent != prev
                {
                    return Err(StoreError::Custom(format!(
                        "{}: parent_hash discontinuity at block {blk}: {parent:#x} != {prev:#x}",
                        path.display()
                    )));
                }
                prev_block_hash = Some(hash);
                last_block = blk;
                last_hash = hash;
                total_txs = total_txs
                    .checked_add(tx_cnt)
                    .ok_or_else(|| StoreError::Custom("ere export tx count overflow".into()))?;
            }

            let cb = cfg.chunk_blocks as usize;
            let body_frames: Vec<(u64, u32, u32, Vec<u8>)> = verified
                .par_chunks(cb)
                .map(|ch| {
                    let entries: Vec<(H256, &[u8])> = ch
                        .iter()
                        .map(|(_, h, _, b, _, _)| (*h, b.as_slice()))
                        .collect();
                    let (raw_len, comp) =
                        compress_history_frame(&entries, cfg.chunk_blocks, cfg.zstd_level)?;
                    Ok((ch[0].0, ch.len() as u32, raw_len, comp))
                })
                .collect::<Result<Vec<_>, StoreError>>()?;
            let rcpt_frames: Vec<(u64, u32, u32, Vec<u8>)> = verified
                .par_chunks(cb)
                .map(|ch| {
                    let entries: Vec<(H256, &[u8])> = ch
                        .iter()
                        .map(|(_, h, _, _, r, _)| (*h, r.as_slice()))
                        .collect();
                    let (raw_len, comp) =
                        compress_history_frame(&entries, cfg.chunk_blocks, cfg.zstd_level)?;
                    Ok((ch[0].0, ch.len() as u32, raw_len, comp))
                })
                .collect::<Result<Vec<_>, StoreError>>()?;

            for (f, cnt, raw_len, comp) in body_frames {
                bw.push_precompressed_frame(f, cnt, raw_len, &comp)?;
            }
            for (f, cnt, raw_len, comp) in rcpt_frames {
                rw.push_precompressed_frame(f, cnt, raw_len, &comp)?;
            }
        }

        let from_block = first_block_opt
            .ok_or_else(|| StoreError::Custom("empty epoch group during export".into()))?;
        let bsum = bw.finish()?;
        let rsum = rw.finish()?;
        let b_sha = hex::encode(bsum.file_sha256);
        let r_sha = hex::encode(rsum.file_sha256);
        let final_bodies = output_dir.join(format!("{b_sha}.bodies"));
        let final_receipts = output_dir.join(format!("{r_sha}.receipts"));
        fs::rename(&tmp_bodies, &final_bodies)
            .map_err(|e| StoreError::Custom(format!("rename {}: {e}", final_bodies.display())))?;
        fs::rename(&tmp_receipts, &final_receipts)
            .map_err(|e| StoreError::Custom(format!("rename {}: {e}", final_receipts.display())))?;

        prev_seg_last_hash = Some(last_hash);
        let prefix = cfg.key_prefix.trim_end_matches('/');
        let id = format!("{}-{:08}-{:08}", cfg.fork_label, from_block, last_block);
        segments.push(SnapshotHistorySegment {
            id,
            fork: cfg.fork_label.clone(),
            from_block,
            to_block: last_block,
            parent_hash,
            first_hash,
            block_hash: last_hash,
            block_count: last_block - from_block + 1,
            transaction_count: total_txs,
            format: HISTORY_SEGMENT_FORMAT_V1.to_string(),
            chunk_blocks: cfg.chunk_blocks,
            bodies: SnapshotHistoryObject {
                key: format!("{prefix}/{b_sha}.bodies"),
                sha256: b_sha,
                size_bytes: bsum.file_size_bytes,
                codec: "bodies_v2-zstd".to_string(),
            },
            receipts: SnapshotHistoryObject {
                key: format!("{prefix}/{r_sha}.receipts"),
                sha256: r_sha,
                size_bytes: rsum.file_size_bytes,
                codec: "receipts_v4-zstd".to_string(),
            },
            bals: None,
        });
    }

    Ok(segments)
}

/// Validates a requested retention barrier against EIP-4444 / CL block-retention rules (never
/// auto-pruning below `cl-window` unless `allow_below_cl_window` is set, and never pruning
/// genesis `#0`).
pub fn resolve_prune_barrier(
    profile: &HistoryRetentionProfile,
    head: BlockNumber,
    allow_below_cl_window: bool,
    chain_config: &ChainConfig,
    manifest_forks: &BTreeMap<String, BlockNumber>,
) -> Result<Option<BlockNumber>, StoreError> {
    if *profile == HistoryRetentionProfile::All {
        return Ok(None);
    }
    if !allow_below_cl_window && profile.is_below_cl_window(head, chain_config, manifest_forks)? {
        return Err(StoreError::Custom(format!(
            "requested retention {profile:?} is shorter than the CL block-retention window ({CL_WINDOW_EPOCHS} epochs); pass --below-cl-window to opt in explicitly"
        )));
    }
    let Some(floor) = profile.resolve_floor(head, chain_config, manifest_forks)? else {
        return Ok(Some(head.max(LOWEST_PRUNABLE_BLOCK)));
    };
    Ok(Some(floor.max(LOWEST_PRUNABLE_BLOCK)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_of(n: u64) -> H256 {
        let mut b = [0u8; 32];
        b[24..32].copy_from_slice(&n.to_be_bytes());
        H256::from(b)
    }

    #[test]
    fn retention_profile_parsing_and_cl_window_barrier_parity() {
        let cfg = ChainConfig {
            chain_id: 1,
            ..Default::default()
        };
        let forks = BTreeMap::new();
        let head = 26_675_588u64;

        let cl = HistoryRetentionProfile::parse("cl-window").expect("cl-window");
        assert_eq!(cl, HistoryRetentionProfile::ClWindow);
        // Exact block-number formula: 26,675,588 - (33,024 * 32 + 7,200) = 25,611,620
        assert_eq!(
            cl.resolve_floor(head, &cfg, &forks).expect("floor"),
            Some(head - (33_024 * 32 + 7_200))
        );
        assert!(!cl.is_below_cl_window(head, &cfg, &forks).expect("below"));

        let short = HistoryRetentionProfile::parse("100epochs").expect("100epochs");
        assert!(
            short
                .is_below_cl_window(head, &cfg, &forks)
                .expect("short below")
        );
        assert!(resolve_prune_barrier(&short, head, false, &cfg, &forks).is_err());
        assert!(resolve_prune_barrier(&short, head, true, &cfg, &forks).is_ok());

        let pectra = HistoryRetentionProfile::parse("from-fork:pectra").expect("pectra");
        assert_eq!(
            pectra
                .resolve_floor(head, &cfg, &forks)
                .expect("pectra floor"),
            Some(22_431_084)
        );
        assert!(
            !pectra
                .is_below_cl_window(head, &cfg, &forks)
                .expect("pectra ok")
        );

        let all = HistoryRetentionProfile::parse("all").expect("all");
        assert_eq!(
            all.resolve_floor(head, &cfg, &forks).expect("all floor"),
            Some(0)
        );
        assert_eq!(
            resolve_prune_barrier(&all, head, false, &cfg, &forks).expect("all prune"),
            None
        );
    }

    #[test]
    fn resolve_history_plan_enforces_disjoint_seams_and_rejects_v1_catalog() {
        let cfg = ChainConfig {
            chain_id: 1,
            ..Default::default()
        };
        let v1_manifest = SnapshotManifest {
            schema_version: 1,
            network: "mainnet".into(),
            chain_id: Some(1),
            genesis_hash: Some(hash_of(0)),
            updated_at: None,
            forks: BTreeMap::new(),
            archive_segments: vec![],
            state_snapshots: vec![],
            bootstraps: vec![],
            checkpoints: vec![],
            chain_history_segments: vec![],
            tx_locator: None,
        };
        // Requesting history from a v1-only manifest MUST fail closed!
        assert!(
            resolve_history_plan(
                &v1_manifest,
                100,
                hash_of(100),
                &HistoryRetentionProfile::All,
                &cfg
            )
            .is_err()
        );
        // Requesting `--history none` succeeds cleanly on v1.
        assert!(
            resolve_history_plan(
                &v1_manifest,
                100,
                hash_of(100),
                &HistoryRetentionProfile::None,
                &cfg
            )
            .expect("none ok")
            .is_none()
        );

        let make_seg =
            |id: &str, from: u64, to: u64, parent: H256, idx: u8| SnapshotHistorySegment {
                id: id.into(),
                fork: "osaka".into(),
                from_block: from,
                to_block: to,
                parent_hash: parent,
                first_hash: hash_of(from),
                block_hash: hash_of(to),
                block_count: to - from + 1,
                transaction_count: 100,
                format: HISTORY_SEGMENT_FORMAT_V1.into(),
                chunk_blocks: 64,
                bodies: SnapshotHistoryObject {
                    key: format!("mainnet/v2/history/objects/{idx:02x}.bodies"),
                    sha256: format!("{idx:02x}").repeat(32),
                    size_bytes: 1000,
                    codec: "bodies_v2-zstd".into(),
                },
                receipts: SnapshotHistoryObject {
                    key: format!("mainnet/v2/history/objects/{idx:02x}.receipts"),
                    sha256: format!("{:02x}", idx + 100).repeat(32),
                    size_bytes: 500,
                    codec: "receipts_v4-zstd".into(),
                },
                bals: None,
            };

        let mut v2 = v1_manifest.clone();
        v2.schema_version = 2;
        v2.chain_history_segments = vec![
            make_seg("s0", 0, 49, H256::zero(), 1),
            make_seg("s1", 50, 100, hash_of(49), 2),
        ];
        let plan =
            resolve_history_plan(&v2, 100, hash_of(100), &HistoryRetentionProfile::All, &cfg)
                .expect("plan")
                .expect("some");
        assert_eq!(plan.segments.len(), 2);
        assert_eq!(plan.actual_first_block, 0);
        assert_eq!(plan.total_download_bytes, 3000);

        // Corrupt seam parent_hash -> MUST fail closed!
        v2.chain_history_segments[1].parent_hash = hash_of(999);
        assert!(
            resolve_history_plan(&v2, 100, hash_of(100), &HistoryRetentionProfile::All, &cfg)
                .is_err()
        );
    }
}
