//! Snap sync implementation
//!
//! This module contains the logic for snap synchronization mode where state is
//! fetched via snap p2p requests while blocks and receipts are fetched in parallel.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
#[cfg(feature = "rocksdb")]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use ethrex_blockchain::Blockchain;
use ethrex_common::types::{AccountState, Block, BlockBody, BlockHeader, Code};
use ethrex_common::{
    H256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::Store;
#[cfg(feature = "rocksdb")]
use ethrex_trie::Trie;
use rayon::iter::{ParallelBridge, ParallelIterator};
use tracing::{debug, error, info, warn};

use crate::metrics::{CurrentStepValue, METRICS};
use crate::peer_handler::{BlockRequestOrder, HeaderFetchOutcome, PeerHandler};
use crate::peer_table::PeerTableServerProtocol as _;
use crate::rlpx::p2p::{Capability, SUPPORTED_ETH_CAPABILITIES};
use crate::snap::{
    async_fs,
    constants::{
        ACCOUNT_RANGE_CHUNK_COUNT, BYTECODE_CHUNK_SIZE, MAX_HEADER_FETCH_ATTEMPTS,
        MAX_PENDING_ACCOUNTS_FOR_HEALING_FALLBACK, MAX_STORAGE_RANGE_REQUEST_ATTEMPTS,
        MIN_FULL_BLOCKS, MISSING_SLOTS_PERCENTAGE, PIVOT_DISTANCE, SECONDS_PER_BLOCK, SNAP_LIMIT,
    },
    request_account_range, request_bytecodes, request_storage_ranges,
};
use crate::sync::backfill::reconcile_frontier;
use crate::sync::bal_healing::advance_state_via_bals;
use crate::sync::code_collector::CodeHashCollector;
use crate::sync::healing::{heal_state_trie_wrap, heal_storage_trie};
use crate::sync::snap2::{DownloadCursor, FlatState, download_state, reconstruct_and_verify};
use crate::utils::{
    current_unix_time, get_account_state_snapshots_dir, get_account_storages_snapshots_dir,
    get_code_hashes_snapshots_dir,
};

use super::{AccountStorageRoots, SyncError};

#[cfg(not(feature = "rocksdb"))]
use ethrex_common::U256;

/// Outcome of validating and splicing a refreshed pivot header range into [`SnapBlockSyncState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PivotAppendOutcome {
    Accepted,
    /// Peer returned a demonstrably malformed or non-contiguous range (peer fault).
    InvalidRange,
    /// Bridge ancestry could not be resolved (missing headers, exhausted lookup budget,
    /// or failed bridge requests to other peers) — do not penalize the pivot peer.
    InconclusiveAncestry,
    /// Refreshed pivot is no longer eligible for the active sync target or exceeds configured
    /// `--max-reorg-depth` (local supersession / policy rejection — never penalize the peer).
    PolicyOrTargetRejected,
}

/// Persisted State during the Block Sync phase for SnapSync
#[derive(Clone)]
pub struct SnapBlockSyncState {
    pub block_hashes: Vec<H256>,
    /// `(number - 1, parent_hash)` immediately below `block_hashes[0]`, tracked incrementally
    /// during header ingestion so publication can validate continuity in O(1) without reloading
    /// millions of headers from the database.
    verified_base_parent: Option<(u64, H256)>,
    /// `(number, hash)` of `block_hashes.last()`, updated incrementally during ingestion.
    verified_tip: Option<(u64, H256)>,
    /// Highest canonical `(number, hash)` already verified below `block_hashes[0]` (seeded from
    /// preflight `ensure_contiguous_pivot_chain` on resumed checkpoints so pivot refreshes
    /// rejoining the retained suffix preserve the exact canonical ancestor for `max_reorg_depth`).
    verified_canonical_anchor: Option<(u64, H256)>,
    /// True iff every header currently in `block_hashes` was verified parent-hash- and
    /// height-contiguous as it was ingested.
    verified_contiguous: bool,
    /// Configured operator `--max-reorg-depth`, enforced whenever `update_pivot` switches
    /// onto a refreshed pivot branch.
    max_reorg_depth: Option<u64>,
    /// Active sync target guard used to revalidate refreshed pivots against the current target
    /// and authoritative FCU epoch independently of `max_reorg_depth`.
    target: Option<super::full::SyncTargetGuard>,
    /// Handles transitioned inside the cancellation-safe pivot publication commit callback
    /// `(snap_enabled, snap_recovery_in_progress, blockchain)` so in-memory recovery flags are
    /// cleared in lockstep with durable pivot publication and never drift on post-publication
    /// maintenance errors.
    publication_cleanup: Option<(
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<Blockchain>,
    )>,
    /// Whether `process_incoming_headers` should persist headers and `HeaderDownloadCheckpoint`
    /// to storage immediately. Disabled during uncommitted Full->Snap escalation preflight so an
    /// aborted escalation stages headers in `FULLSYNC_HEADERS` (never leaking unexecuted headers
    /// or a stray checkpoint into `HEADERS` / `SNAP_STATE`).
    persist_checkpoint: bool,
    /// Tip header of the most recent forward batch staged into `FULLSYNC_HEADERS` while
    /// `persist_checkpoint == false`.
    staged_tip_header: Option<BlockHeader>,
    store: Store,
}

impl SnapBlockSyncState {
    pub fn new(store: Store) -> Self {
        Self::with_max_reorg_depth(store, None)
    }

    pub(crate) fn with_max_reorg_depth(store: Store, max_reorg_depth: Option<u64>) -> Self {
        Self {
            block_hashes: Vec::new(),
            verified_base_parent: None,
            verified_tip: None,
            verified_canonical_anchor: None,
            verified_contiguous: true,
            max_reorg_depth,
            target: None,
            publication_cleanup: None,
            persist_checkpoint: true,
            staged_tip_header: None,
            store,
        }
    }

    pub(crate) fn with_persist_checkpoint(mut self, persist: bool) -> Self {
        self.persist_checkpoint = persist;
        self
    }

    pub(crate) fn enable_checkpoint_persistence(&mut self) {
        self.persist_checkpoint = true;
    }

    pub(crate) fn with_target(mut self, target: super::full::SyncTargetGuard) -> Self {
        self.target = Some(target);
        self
    }

    pub(crate) fn with_publication_cleanup(
        mut self,
        snap_enabled: Arc<std::sync::atomic::AtomicBool>,
        snap_recovery_in_progress: Arc<std::sync::atomic::AtomicBool>,
        blockchain: Arc<Blockchain>,
    ) -> Self {
        self.publication_cleanup = Some((snap_enabled, snap_recovery_in_progress, blockchain));
        self
    }

    pub(crate) fn set_verified_canonical_anchor(&mut self, anchor: Option<(u64, H256)>) {
        self.verified_canonical_anchor = anchor;
    }

    /// Seeds a single verified pivot header when recovery targets the current head or retained
    /// checkpoint with no forward header suffix.
    pub(crate) fn seed_single_pivot(&mut self, header: &BlockHeader) {
        let hash = header.hash();
        self.block_hashes.clear();
        self.block_hashes.push(hash);
        self.verified_base_parent = header
            .number
            .checked_sub(1)
            .map(|n| (n, header.parent_hash));
        self.verified_tip = Some((header.number, hash));
        self.verified_contiguous = true;
    }

    #[allow(clippy::as_conversions)]
    fn numbers_and_hashes_for_pivot(&self, pivot_header: &BlockHeader) -> Vec<(u64, H256)> {
        self.block_hashes
            .iter()
            .rev()
            .enumerate()
            .filter_map(|(i, hash)| {
                pivot_header
                    .number
                    .checked_sub(i as u64)
                    .map(|num| (num, *hash))
            })
            .collect()
    }

    /// Obtain the current head from where to start or resume block sync, along with whether it
    /// came from a retained header-download checkpoint (`true`) vs the canonical head (`false`).
    async fn get_current_head_with_source(&self) -> Result<(H256, bool), SyncError> {
        if let Some(head) = self.store.get_header_download_checkpoint().await? {
            // A checkpoint pointing at a header we never stored (a crash
            // between the checkpoint write and the header write) would make
            // every resume fail with the same recoverable error, retrying
            // forever. Restart header download from the canonical head
            // instead; the checkpoint is overwritten by the first stored
            // batch.
            if self.store.get_block_number(head).await?.is_some() {
                return Ok((head, true));
            }
            warn!(
                checkpoint = %head,
                "Header download checkpoint has no stored header; restarting header download from the canonical head"
            );
        }
        let head = self
            .store
            .get_latest_canonical_block_hash()
            .await?
            .ok_or(SyncError::NoLatestCanonical)?;
        Ok((head, false))
    }

    /// Obtain the current head from where to start or resume block sync
    pub async fn get_current_head(&self) -> Result<H256, SyncError> {
        self.get_current_head_with_source()
            .await
            .map(|(head, _)| head)
    }

    /// Stores incoming headers to the Store and saves their hashes, updating incremental
    /// parent-hash and height continuity metadata in memory (zero DB reads).
    pub async fn process_incoming_headers(
        &mut self,
        block_headers: impl Iterator<Item = BlockHeader>,
    ) -> Result<(), SyncError> {
        self.process_incoming_headers_for_rev(block_headers, None)
            .await
    }

    async fn process_incoming_headers_for_rev(
        &mut self,
        block_headers: impl Iterator<Item = BlockHeader>,
        expected_rev: Option<u64>,
    ) -> Result<(), SyncError> {
        let mut block_headers_vec = Vec::with_capacity(block_headers.size_hint().1.unwrap_or(0));
        let mut block_hashes = Vec::with_capacity(block_headers.size_hint().1.unwrap_or(0));
        let mut batch_contiguous = self.verified_contiguous;
        let mut prev_tip = self.verified_tip;
        let mut first_base_parent = self.verified_base_parent;
        for header in block_headers {
            let hash = header.hash();
            if let Some((prev_num, prev_hash)) = prev_tip {
                if header.number != prev_num.saturating_add(1) || header.parent_hash != prev_hash {
                    batch_contiguous = false;
                }
            } else if self.block_hashes.is_empty() {
                first_base_parent = header
                    .number
                    .checked_sub(1)
                    .map(|n| (n, header.parent_hash));
            } else {
                batch_contiguous = false;
            }
            prev_tip = Some((header.number, hash));
            block_hashes.push(hash);
            block_headers_vec.push(header);
        }
        let checkpoint = *block_hashes.last().ok_or(SyncError::InvalidRangeReceived)?;
        if self.persist_checkpoint {
            // Store the headers before the checkpoint that references them: a
            // crash after the headers commit only re-downloads a suffix, while a
            // crash after a checkpoint-first write leaves a dangling checkpoint.
            // Keep the expensive header write outside `fcu_lock`, then revalidate
            // authorization under `fcu_lock` before committing the checkpoint so a
            // concurrent superseding FCU can never have a stale checkpoint written over it.
            self.store.add_block_headers(block_headers_vec).await?;
            let fcu_guard = self.store.lock_fcu().await;
            if let Some(target) = self.target.as_ref() {
                let authorized = !target.is_cancelled()
                    && self.store.is_snap_sync_active()
                    && target.is_explicit_fcu_under_fcu_lock(&fcu_guard)
                    && match expected_rev {
                        Some(rev) => target.revalidate_under_fcu_lock(&self.store, &fcu_guard, rev),
                        None => self.store.fcu_epoch() == target.target_fcu_epoch,
                    };
                if !authorized {
                    return Err(SyncError::TargetSuperseded);
                }
            }
            self.store
                .set_header_download_checkpoint_locked(fcu_guard, checkpoint)
                .await?;
        } else {
            // Uncommitted Full->Snap escalation preflight: stage forward headers in
            // `FULLSYNC_HEADERS` (never read by Engine API FCU) rather than `HEADERS`,
            // preserving bounded RAM and cross-retry progress while leaving Full mode untouched
            // if preflight aborts before invalidation commits.
            self.staged_tip_header = block_headers_vec.last().cloned();
            self.store.add_fullsync_batch(block_headers_vec).await?;
        }
        self.block_hashes.extend_from_slice(&block_hashes);
        self.verified_base_parent = first_base_parent;
        self.verified_tip = prev_tip;
        self.verified_contiguous = batch_contiguous;
        Ok(())
    }

    /// Validates that `block_headers` is strictly ascending in height, parent-hash linked,
    /// ends at `pivot`, satisfies active target eligibility and `max_reorg_depth`, and connects
    /// cleanly to `self.block_hashes` (rebuilding the diverged suffix when a replacement target
    /// forked below the previous pivot).
    ///
    /// Distinguishes peer range faults ([`PivotAppendOutcome::InvalidRange`]) from target
    /// supersession / reorg-depth policy rejection ([`PivotAppendOutcome::PolicyOrTargetRejected`])
    /// so `update_pivot` never penalizes honest peers for local policy/supersession aborts.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    async fn validate_and_append_pivot_headers(
        &mut self,
        peers: &mut PeerHandler,
        pivot: &BlockHeader,
        block_headers: Vec<BlockHeader>,
    ) -> Result<PivotAppendOutcome, SyncError> {
        let Some(first) = block_headers.first() else {
            return Ok(PivotAppendOutcome::InvalidRange);
        };
        let Some(last) = block_headers.last() else {
            return Ok(PivotAppendOutcome::InvalidRange);
        };
        if last.number != pivot.number || last.hash() != pivot.hash() {
            return Ok(PivotAppendOutcome::InvalidRange);
        }
        for pair in block_headers.windows(2) {
            if pair[1].number != pair[0].number.saturating_add(1)
                || pair[1].parent_hash != pair[0].hash()
            {
                return Ok(PivotAppendOutcome::InvalidRange);
            }
        }

        // Revalidate active target eligibility independently of `max_reorg_depth` BEFORE
        // accepting any refreshed pivot (extending or diverging), so a superseded Snap cycle
        // never continues reconstructing state for a stale target branch.
        let mut approved_rev: Option<u64> = None;
        if let Some(ref target) = self.target {
            if target.is_cancelled() || self.store.fcu_epoch() != target.target_fcu_epoch {
                return Ok(PivotAppendOutcome::PolicyOrTargetRejected);
            }
            match target
                .resolve_eligibility_outside_lock_detailed(
                    &self.store,
                    Some(peers),
                    pivot.hash(),
                    pivot.number,
                    false,
                )
                .await?
            {
                super::full::TargetAncestryOutcome::Approved(rev)
                    if target.current_rev() == rev
                        && self.store.fcu_epoch() == target.target_fcu_epoch =>
                {
                    approved_rev = Some(rev);
                }
                super::full::TargetAncestryOutcome::Approved(_)
                | super::full::TargetAncestryOutcome::CompetingBranch(_) => {
                    warn!(
                        pivot_number = pivot.number,
                        pivot_hash = %format!("{:#x}", pivot.hash()),
                        "Aborting Snap pivot refresh: refreshed pivot is not eligible for current target"
                    );
                    return Ok(PivotAppendOutcome::PolicyOrTargetRejected);
                }
                super::full::TargetAncestryOutcome::Inconclusive => {
                    warn!(
                        pivot_number = pivot.number,
                        pivot_hash = %format!("{:#x}", pivot.hash()),
                        "Deferring Snap pivot refresh: target ancestry lookup was inconclusive"
                    );
                    return Ok(PivotAppendOutcome::InconclusiveAncestry);
                }
            }
        }

        // Fast path: replacement pivot extends our existing prefix cleanly.
        let connects_to_prefix = match self.block_hashes.last() {
            Some(&prev_tip) => first.parent_hash == prev_tip,
            None => first
                .number
                .checked_sub(1)
                .map(|prev_num| {
                    self.store
                        .get_canonical_block_hash_sync(prev_num)
                        .map(|h| h == Some(first.parent_hash))
                })
                .transpose()?
                .unwrap_or(false),
        };
        if connects_to_prefix {
            self.process_incoming_headers_for_rev(block_headers.into_iter(), approved_rev)
                .await?;
            return Ok(PivotAppendOutcome::Accepted);
        }

        // Replacement target forked below the previous pivot: walk backwards from
        // `first.parent_hash` to find where the new branch rejoins `self.block_hashes` or the
        // canonical chain, then splice in the contiguous replacement suffix.
        let mut cursor = first.parent_hash;
        let Some(mut expected_num) = first.number.checked_sub(1) else {
            return Ok(PivotAppendOutcome::InvalidRange);
        };
        // Use O(1) height-based indexing for verified contiguous prefixes (never O(N) `rposition`
        // scans across millions of headers), and a one-time hash index if unverified.
        let contiguous_base_num = if self.verified_contiguous
            && let Some((tip_num, _)) = self.verified_tip
            && let Some(len_minus_one) = self.block_hashes.len().checked_sub(1)
        {
            tip_num.checked_sub(len_minus_one as u64)
        } else {
            None
        };
        let fallback_index: Option<HashMap<H256, usize>> = if contiguous_base_num.is_none() {
            let mut map = HashMap::with_capacity(self.block_hashes.len());
            for (idx, &hash) in self.block_hashes.iter().enumerate() {
                map.insert(hash, idx);
            }
            Some(map)
        } else {
            None
        };

        let mut bridge_desc: Vec<BlockHeader> = Vec::new();
        let mut p2p_cache: std::collections::HashMap<H256, BlockHeader> =
            std::collections::HashMap::new();
        let mut p2p_batches: usize = 0;
        const MAX_BRIDGE_STEPS: usize = 65_536;
        const MAX_BRIDGE_P2P_BATCHES: usize = 32;

        let mut step: usize = 0;
        let truncate_len = loop {
            if step > 0 && step & 255 == 0 {
                tokio::task::yield_now().await;
            }
            step += 1;
            if let Some(base_num) = contiguous_base_num {
                if expected_num >= base_num
                    && let Some(offset) = usize::try_from(expected_num - base_num).ok()
                    && self.block_hashes.get(offset).copied() == Some(cursor)
                {
                    break Some((offset + 1, expected_num, cursor));
                }
            } else if let Some(ref map) = fallback_index
                && let Some(&pos) = map.get(&cursor)
            {
                break Some((pos + 1, expected_num, cursor));
            }
            if self
                .store
                .get_canonical_block_hash_sync(expected_num)?
                .is_some_and(|h| h == cursor)
            {
                break Some((0, expected_num, cursor));
            }
            if bridge_desc.len() >= MAX_BRIDGE_STEPS || expected_num == 0 {
                break None;
            }
            let header_opt = if let Some(h) = p2p_cache.remove(&cursor) {
                Some(h)
            } else if let Some(h) = self.store.get_block_header_by_hash(cursor)? {
                Some(h)
            } else if let Some(b) = self.store.get_pending_block(cursor).await? {
                Some(b.header)
            } else if p2p_batches < MAX_BRIDGE_P2P_BATCHES {
                p2p_batches += 1;
                match peers
                    .request_block_headers_from_hash(cursor, BlockRequestOrder::NewToOld)
                    .await
                {
                    Ok(HeaderFetchOutcome::Headers(headers)) if !headers.is_empty() => {
                        for h in headers {
                            p2p_cache.insert(h.hash(), h);
                        }
                        p2p_cache.remove(&cursor)
                    }
                    _ => None,
                }
            } else {
                None
            };
            let Some(header) = header_opt else {
                break None;
            };
            if header.number != expected_num {
                break None;
            }
            let Some(prev_num) = header.number.checked_sub(1) else {
                break None;
            };
            cursor = header.parent_hash;
            expected_num = prev_num;
            bridge_desc.push(header);
        };

        let Some((keep_len, rejoin_height, rejoin_hash)) = truncate_len else {
            return Ok(PivotAppendOutcome::InconclusiveAncestry);
        };

        // Re-check configured `--max-reorg-depth` whenever a pivot refresh diverges onto a
        // different branch before mutating `self.block_hashes` or proceeding with reconstruction.
        if let Some(limit) = self.max_reorg_depth {
            let (_, current_head) = self.store.canonical_head_snapshot();
            let mut common_ancestor: Option<u64> = None;
            for hdr in block_headers.iter().rev().chain(bridge_desc.iter()) {
                if hdr.number <= current_head.number
                    && self
                        .store
                        .get_canonical_block_hash_sync(hdr.number)?
                        .is_some_and(|ch| ch == hdr.hash())
                {
                    common_ancestor = Some(hdr.number);
                    break;
                }
            }
            if common_ancestor.is_none() {
                if keep_len == 0 {
                    common_ancestor = Some(rejoin_height.min(current_head.number));
                } else if let Some(base_num) = contiguous_base_num {
                    for idx in (0..keep_len).rev() {
                        let num = base_num + idx as u64;
                        if num > current_head.number {
                            continue;
                        }
                        if self
                            .store
                            .get_canonical_block_hash_sync(num)?
                            .is_some_and(|ch| ch == self.block_hashes[idx])
                        {
                            common_ancestor = Some(num);
                            break;
                        }
                    }
                    if common_ancestor.is_none()
                        && let Some((bp_num, bp_hash)) = self.verified_base_parent
                        && bp_num <= current_head.number
                        && self
                            .store
                            .get_canonical_block_hash_sync(bp_num)?
                            .is_some_and(|ch| ch == bp_hash)
                    {
                        common_ancestor = Some(bp_num);
                    }
                    // On resumed checkpoints where `block_hashes` holds only a post-checkpoint
                    // suffix above `current_head`, use the verified canonical anchor captured at
                    // preflight (and fall back to walking locally from `verified_base_parent`
                    // down to `current_head - limit` if unseeded).
                    if common_ancestor.is_none()
                        && let Some((ca_num, ca_hash)) = self.verified_canonical_anchor
                        && ca_num <= current_head.number
                        && self
                            .store
                            .get_canonical_block_hash_sync(ca_num)?
                            .is_some_and(|ch| ch == ca_hash)
                    {
                        common_ancestor = Some(ca_num);
                    }
                    if common_ancestor.is_none()
                        && let Some((mut walk_num, mut walk_hash)) = self.verified_base_parent
                    {
                        let min_allowed = current_head.number.saturating_sub(limit);
                        let mut walk_steps = 0usize;
                        while walk_num >= min_allowed && walk_steps < MAX_BRIDGE_STEPS {
                            walk_steps += 1;
                            if walk_num <= current_head.number
                                && self
                                    .store
                                    .get_canonical_block_hash_sync(walk_num)?
                                    .is_some_and(|ch| ch == walk_hash)
                            {
                                common_ancestor = Some(walk_num);
                                break;
                            }
                            if walk_num == 0 {
                                break;
                            }
                            let Some(hdr) = self.store.get_block_header_by_hash(walk_hash)? else {
                                break;
                            };
                            if hdr.number != walk_num {
                                break;
                            }
                            walk_num -= 1;
                            walk_hash = hdr.parent_hash;
                        }
                    }
                } else {
                    for &h in self.block_hashes[..keep_len].iter().rev() {
                        if let Some(hdr) = self.store.get_block_header_by_hash(h)?
                            && hdr.number <= current_head.number
                            && self
                                .store
                                .get_canonical_block_hash_sync(hdr.number)?
                                .is_some_and(|ch| ch == h)
                        {
                            common_ancestor = Some(hdr.number);
                            break;
                        }
                    }
                    if common_ancestor.is_none()
                        && let Some((ca_num, ca_hash)) = self.verified_canonical_anchor
                        && ca_num <= current_head.number
                        && self
                            .store
                            .get_canonical_block_hash_sync(ca_num)?
                            .is_some_and(|ch| ch == ca_hash)
                    {
                        common_ancestor = Some(ca_num);
                    }
                }
            }
            let exceeds = match common_ancestor {
                Some(ca) => current_head.number.saturating_sub(ca) > limit,
                None => current_head.number > limit,
            };
            if exceeds {
                warn!(
                    pivot_number = pivot.number,
                    current_head = current_head.number,
                    common_ancestor = ?common_ancestor,
                    limit,
                    "Rejecting refreshed Snap pivot: branch exceeds configured max_reorg_depth"
                );
                if let (Some(target), Some(rev)) = (&self.target, approved_rev) {
                    let rej_guard = self.store.lock_fcu().await;
                    if target.revalidate_exact_target_under_fcu_lock(
                        &self.store,
                        &rej_guard,
                        rev,
                        pivot.hash(),
                    ) {
                        target.mark_reorg_rejected(rev);
                    }
                }
                return Ok(PivotAppendOutcome::PolicyOrTargetRejected);
            }
        }

        bridge_desc.reverse();
        bridge_desc.extend(block_headers);
        self.block_hashes.truncate(keep_len);
        if keep_len == 0 {
            self.verified_base_parent = None;
            self.verified_tip = None;
            self.verified_canonical_anchor = Some((rejoin_height, rejoin_hash));
            self.verified_contiguous = true;
        } else if let Some(&retained_tip_hash) = self.block_hashes.last()
            && let Some(first_new) = bridge_desc.first()
            && first_new.parent_hash == retained_tip_hash
            && let Some(retained_num) = first_new.number.checked_sub(1)
        {
            self.verified_tip = Some((retained_num, retained_tip_hash));
        } else {
            self.verified_tip = None;
            self.verified_contiguous = false;
        }
        self.process_incoming_headers_for_rev(bridge_desc.into_iter(), approved_rev)
            .await?;
        Ok(PivotAppendOutcome::Accepted)
    }
}

/// Decides whether an in-progress Snap header loop should switch down to FullSync.
/// During state-recovery Snap (`is_state_recovery == true`), keeps recovery active until Snap
/// publication succeeds so a competing branch diverging below retained state never bounces back
/// into the same unrecoverable FullSync even if the old canonical tip is still extendable.
fn should_fallback_to_full_sync(
    store: &Store,
    sync_head_found: bool,
    last_block_number: u64,
    is_state_recovery: bool,
) -> Result<bool, SyncError> {
    if is_state_recovery || !sync_head_found {
        return Ok(false);
    }
    let head_found = store.get_latest_block_number()? > 0;
    let head_close_to_0 = last_block_number < *MIN_FULL_BLOCKS;
    Ok(head_found || head_close_to_0)
}

/// Performs snap sync cycle - fetches state via snap protocol while downloading blocks in parallel
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]
pub(crate) async fn sync_cycle_snap_with_target(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    snap_enabled: Arc<std::sync::atomic::AtomicBool>,
    snap_recovery_in_progress: Arc<std::sync::atomic::AtomicBool>,
    is_escalation_attempt: bool,
    cancel_token: tokio_util::sync::CancellationToken,
    sync_head: H256,
    store: Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: super::full::SyncTargetGuard,
) -> Result<(), SyncError> {
    // Require an explicit Engine API FCU matching THIS cycle's target before downloading or
    // checkpointing Snap headers: neither a non-explicit `newPayload` download hint nor a racing
    // explicit FCU for an unrelated competing branch is authorized to drive this cycle's writes.
    let mut sync_head = sync_head;
    let mut target = target;
    let uncommitted_escalation =
        is_escalation_attempt && !snap_recovery_in_progress.load(Ordering::Acquire);
    {
        let auth_guard = store.lock_fcu().await;
        // On ordinary Snap sync (`!uncommitted_escalation`), adopt any compatible advancing
        // explicit FCU revision that arrived at the SAME `fcu_epoch` right before Snap entry
        // (e.g. during the pre-entry probe) while still rejecting non-explicit hints, cancelled
        // targets, and stale `fcu_epoch`s. NEVER adopt a replacement target during an
        // `uncommitted_escalation`: a replacement FCU may point to a healthy executable branch
        // that must be reassessed through FullSync rather than triggering destructive Snap
        // invalidation.
        if !uncommitted_escalation
            && !target.is_cancelled()
            && store.fcu_epoch() == target.target_fcu_epoch
            && target.is_explicit_fcu_under_fcu_lock(&auth_guard)
        {
            let (cur_rev, cur_head) = target.current_rev_and_head();
            if cur_rev != target.target_rev && !cur_head.is_zero() {
                target.rebind_target(cur_rev, cur_head);
                sync_head = cur_head;
            }
        }
        if !target.is_target_explicit_fcu_under_fcu_lock(&store, &auth_guard) {
            debug!(
                %sync_head,
                "Deferring Snap cycle: active sync target is not an explicit FCU for this target, waiting for explicit FCU"
            );
            drop(auth_guard);
            if uncommitted_escalation {
                let _ = store.clear_fullsync_headers().await;
            }
            return Ok(());
        }
    }

    // For non-escalation Snap cycles (or already-committed recovery), refresh
    // `state_sync_needs_trie_nodes` immediately. For uncommitted Full->Snap escalation preflight,
    // defer updating it until destructive invalidation actually commits so an aborted preflight
    // never leaves warm-start slices suppressed on pre-Amsterdam chains.
    let desired_needs_trie_nodes = crate::sync_manager::state_sync_needs_trie_nodes(
        true,
        &store.get_chain_config(),
        crate::utils::current_unix_time(),
    );
    if !uncommitted_escalation {
        blockchain.set_state_sync_needs_trie_nodes(desired_needs_trie_nodes);
    }

    // Request all block headers between the current head and the sync head
    // We will begin from the current head so that we download the earliest state first
    // This step is not parallelized
    let mut target = target.with_cancel_token(cancel_token.clone());
    let mut block_sync_state =
        SnapBlockSyncState::with_max_reorg_depth(store.clone(), blockchain.options.max_reorg_depth)
            .with_target(target.clone())
            .with_persist_checkpoint(!uncommitted_escalation)
            .with_publication_cleanup(
                snap_enabled.clone(),
                snap_recovery_in_progress.clone(),
                blockchain.clone(),
            );
    // Check if we have some blocks downloaded from a previous sync attempt
    // This applies only to snap sync—full sync always starts fetching headers
    // from the canonical block, which updates as new block headers are fetched.
    let (mut current_head, from_checkpoint) =
        block_sync_state.get_current_head_with_source().await?;
    let mut current_head_number = store
        .get_block_number(current_head)
        .await?
        .ok_or(SyncError::BlockNumber(current_head))?;
    {
        let mut diag = diagnostics.write().await;
        diag.current_phase = "headers".to_string();
        diag.sync_mode = "snap".to_string();
    }
    debug!(
        "Syncing from current head {:?} to sync_head {:?}",
        current_head, sync_head
    );
    let pending_block = match store.get_pending_block(sync_head).await {
        Ok(res) => res,
        Err(e) => return Err(e.into()),
    };

    // Handle checkpoints at or above the requested target before entering the forward header loop:
    // 1. Resolve `sync_head`'s header (from the in-memory Full->Snap escalation context, local
    //    `HEADERS`, `PENDING_BLOCKS`, or via a single P2P hash lookup when `current_head_number > 0`)
    //    so lower targets are detected without ever leaking unexecuted headers into `HEADERS`.
    // 2. If a retained checkpoint is strictly above `sync_head`, acquire `Store::lock_fcu` and
    //    require the exact original target revision (`target.current_rev() == target.target_rev`)
    //    and `fcu_epoch` to remain unchanged BEFORE clearing the checkpoint — if a racing FCU
    //    restored a higher target on the same branch, abort without clearing its compatible checkpoint.
    // 3. If `current_head == sync_head` (e.g. restoring missing state at an unchanged head or
    //    retained checkpoint height), seed the pivot directly so `snap_sync` does not fail with
    //    `NoBlockHeaders` when there is no forward suffix.
    let local_sync_head_header = match target
        .unrecoverable_fcu_head_header()
        .filter(|hdr| hdr.hash() == sync_head)
    {
        Some(hdr) => Some(hdr),
        None => match store.get_block_header_by_hash(sync_head)? {
            Some(hdr) => Some(hdr),
            None => match pending_block.as_ref() {
                Some(b) => Some(b.header.clone()),
                None if current_head_number > 0 => match peers
                    .request_block_headers_from_hash(sync_head, BlockRequestOrder::NewToOld)
                    .await
                {
                    Ok(HeaderFetchOutcome::Headers(headers)) => {
                        headers.into_iter().find(|hdr| hdr.hash() == sync_head)
                    }
                    _ => None,
                },
                None => None,
            },
        },
    };
    if let Some(ref target_hdr) = local_sync_head_header
        && (target_hdr.number < current_head_number
            || (target_hdr.number == current_head_number && sync_head != current_head))
    {
        if from_checkpoint {
            let _fcu_guard = store.lock_fcu().await;
            if cancel_token.is_cancelled()
                || store.fcu_epoch() != target.target_fcu_epoch
                || target.current_rev() != target.target_rev
                || !store.is_snap_sync_active()
            {
                info!(
                    checkpoint_number = current_head_number,
                    target_number = target_hdr.number,
                    %sync_head,
                    "Lower or competing-same-height Snap target revision or epoch changed before checkpoint clear; aborting to preserve compatible checkpoint"
                );
                drop(_fcu_guard);
                if uncommitted_escalation {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            }
            warn!(
                checkpoint_number = current_head_number,
                target_number = target_hdr.number,
                %sync_head,
                "Snap header checkpoint is above or conflicts at equal height with sync target; clearing incompatible checkpoint"
            );
            store.clear_snap_state_locked(_fcu_guard).await?;
            let canonical_head = store
                .get_latest_canonical_block_hash()
                .await?
                .ok_or(SyncError::NoLatestCanonical)?;
            let canonical_num = store
                .get_block_number(canonical_head)
                .await?
                .ok_or(SyncError::BlockNumber(canonical_head))?;
            if target_hdr.number < current_head_number && canonical_num < target_hdr.number {
                current_head = canonical_head;
                current_head_number = canonical_num;
            } else {
                current_head = sync_head;
                current_head_number = target_hdr.number;
            }
        } else {
            // No retained checkpoint exists (`current_head` is the canonical head at or above the
            // competing fork target), so seed directly at `sync_head` without clearing any
            // checkpoint or rejecting advancing descendant FCU revisions.
            current_head = sync_head;
            current_head_number = target_hdr.number;
        }
    }

    let mut need_forward_headers = true;
    let mut deferred_single_pivot_header: Option<BlockHeader> = None;
    if (current_head == sync_head || uncommitted_escalation)
        && let Some(target_hdr) = local_sync_head_header
    {
        // Apply the same recovery-aware short-chain fallback check before taking the local
        // single-pivot shortcut so a fresh node targeting genesis (or a short chain when the
        // pre-probe failed) switches to FullSync instead of entering destructive Snap recovery.
        let recovery_active = is_escalation_attempt
            || snap_recovery_in_progress.load(Ordering::Acquire)
            || store.is_snap_recovery_in_progress()?;
        if should_fallback_to_full_sync(&store, true, target_hdr.number, recovery_active)? {
            {
                let _fcu_guard = store.lock_fcu().await;
                if cancel_token.is_cancelled()
                    || is_escalation_attempt
                    || snap_recovery_in_progress.load(Ordering::Acquire)
                    || store.is_snap_recovery_in_progress()?
                    || store.fcu_epoch() != target.target_fcu_epoch
                    || target.current_rev() != target.target_rev
                {
                    info!(
                        %sync_head,
                        "Local single-pivot Snap->Full fallback superseded; preserving Snap state"
                    );
                    return Ok(());
                }
                info!("Local sync head qualifies for FullSync; switching to FullSync");
                snap_enabled.store(false, Ordering::Release);
                store.set_snap_sync_active(false);
                blockchain.set_state_sync_needs_trie_nodes(false);
                if let Err(e) = store.clear_snap_state_locked(_fcu_guard).await {
                    warn!(
                        "Failed to clear stale snap state during local-head FullSync fallback: {e}"
                    );
                }
            }
            return super::full::sync_cycle_full_with_target(
                peers,
                blockchain,
                cancel_token,
                sync_head,
                store.clone(),
                diagnostics,
                target,
                false,
            )
            .await;
        }
        block_sync_state.seed_single_pivot(&target_hdr);
        deferred_single_pivot_header = Some(target_hdr);
        need_forward_headers = false;
    }

    let mut attempts = 0;
    let mut fcu_epoch_sub = store.subscribe_fcu_epoch();
    let mut active_sync_head = sync_head;
    let mut active_rev = target.target_rev;

    loop {
        if !need_forward_headers {
            break;
        }
        if cancel_token.is_cancelled()
            || store.fcu_epoch() != target.target_fcu_epoch
            || !store.is_snap_sync_active()
        {
            info!(
                sync_head = %active_sync_head,
                "Aborting superseded or cancelled Snap forward header download"
            );
            if uncommitted_escalation {
                let _ = store.clear_fullsync_headers().await;
            }
            return Ok(());
        }
        // On ordinary Snap sync (`!uncommitted_escalation`), track compatible advancing explicit
        // FCU heads without discarding Snap progress: if a newer target arrived at the same
        // `fcu_epoch`, retarget `active_sync_head` seamlessly rather than aborting the cycle.
        // Never retarget an uncommitted escalation to an unproven replacement branch.
        if !uncommitted_escalation {
            let (latest_target_rev, latest_target_head) = target.current_rev_and_head();
            if !latest_target_head.is_zero() && latest_target_head != active_sync_head {
                active_sync_head = latest_target_head;
                active_rev = latest_target_rev;
                attempts = 0;
            }
        }
        // Prune dead/unresponsive peers periodically to allow replacements to be promoted
        let _ = peers.peer_table.prune_table();

        debug!("Requesting Block Headers from {current_head}");

        let fetched_headers = {
            let header_download =
                peers.request_block_headers(current_head_number, active_sync_head);
            tokio::pin!(header_download);
            let mut target_watch = tokio::time::interval(Duration::from_millis(250));
            target_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    res = &mut header_download => break res?,
                    _ = cancel_token.cancelled() => {
                        info!(sync_head = %active_sync_head, "Cancelled Snap forward header download");
                        if uncommitted_escalation {
                            let _ = store.clear_fullsync_headers().await;
                        }
                        return Ok(());
                    }
                    _ = fcu_epoch_sub.changed() => {
                        if store.fcu_epoch() != target.target_fcu_epoch {
                            info!(sync_head = %active_sync_head, "Snap forward header download superseded by newer FCU epoch");
                            if uncommitted_escalation {
                                let _ = store.clear_fullsync_headers().await;
                            }
                            return Ok(());
                        }
                    }
                    _ = target_watch.tick() => {
                        if store.fcu_epoch() != target.target_fcu_epoch
                            || !store.is_snap_sync_active()
                        {
                            info!(sync_head = %active_sync_head, "Snap forward header download superseded by newer FCU epoch or inactive snap");
                            if uncommitted_escalation {
                                let _ = store.clear_fullsync_headers().await;
                            }
                            return Ok(());
                        }
                    }
                }
            }
        };

        let Some(mut block_headers) = fetched_headers else {
            if !uncommitted_escalation {
                let (next_rev, next_head) = target.current_rev_and_head();
                if !next_head.is_zero() && next_head != active_sync_head {
                    active_sync_head = next_head;
                    active_rev = next_rev;
                    attempts = 0;
                    continue;
                }
            }
            if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                warn!(
                    "Sync failed to find target block header after {attempts} attempts, aborting to wait for a newer sync head"
                );
                return Ok(());
            }
            attempts += 1;
            debug!(
                "Failed to fetch headers for sync head (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}), retrying in 2s"
            );
            let mut retargeted = false;
            let retry_sleep = tokio::time::sleep(Duration::from_secs(2));
            tokio::pin!(retry_sleep);
            let mut retry_watch = tokio::time::interval(Duration::from_millis(250));
            retry_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = &mut retry_sleep => break,
                    _ = cancel_token.cancelled() => {
                        if uncommitted_escalation {
                            let _ = store.clear_fullsync_headers().await;
                        }
                        return Ok(());
                    }
                    _ = fcu_epoch_sub.changed() => {
                        if store.fcu_epoch() != target.target_fcu_epoch {
                            if uncommitted_escalation {
                                let _ = store.clear_fullsync_headers().await;
                            }
                            return Ok(());
                        }
                    }
                    _ = retry_watch.tick() => {
                        if store.fcu_epoch() != target.target_fcu_epoch
                            || !store.is_snap_sync_active()
                        {
                            if uncommitted_escalation {
                                let _ = store.clear_fullsync_headers().await;
                            }
                            return Ok(());
                        }
                        if !uncommitted_escalation {
                            let (next_rev, next_head) = target.current_rev_and_head();
                            if !next_head.is_zero() && next_head != active_sync_head {
                                active_sync_head = next_head;
                                active_rev = next_rev;
                                retargeted = true;
                                break;
                            }
                        }
                    }
                }
            }
            if retargeted {
                attempts = 0;
            }
            continue;
        };
        // Reset failure counter on success so it tracks consecutive failures
        attempts = 0;

        debug!("Sync Log 1: In snap sync");
        debug!(
            "Sync Log 2: State block hashes len {}",
            block_sync_state.block_hashes.len()
        );

        let (first_block_hash, first_block_number, first_block_parent_hash) =
            match block_headers.first() {
                Some(header) => (header.hash(), header.number, header.parent_hash),
                None => continue,
            };
        let (last_block_hash, last_block_number) = match block_headers.last() {
            Some(header) => (header.hash(), header.number),
            None => continue,
        };
        // TODO(#2126): This is just a temporary solution to avoid a bug where the sync would get stuck
        // on a loop when the target head is not found, i.e. on a reorg with a side-chain.
        if first_block_hash == last_block_hash
            && first_block_hash == current_head
            && current_head != active_sync_head
        {
            // There is no path to the sync head this goes back until it find a common ancerstor
            warn!("Sync failed to find target block header, going back to the previous parent");
            current_head = first_block_parent_hash;
            continue;
        }

        debug!(
            "Received {} block headers| First Number: {} Last Number: {}",
            block_headers.len(),
            first_block_number,
            last_block_number
        );

        // If we have a pending block from new_payload request
        // attach it to the end if it matches the parent_hash of the latest received header
        if let Some(ref block) = pending_block
            && block.header.parent_hash == last_block_hash
        {
            block_headers.push(block.header.clone());
        }

        // Filter out everything after the sync_head
        let mut sync_head_found = false;
        if let Some(index) = block_headers
            .iter()
            .position(|header| header.hash() == active_sync_head)
        {
            sync_head_found = true;
            block_headers.drain(index + 1..);
        }

        // Update current fetch head
        current_head = last_block_hash;
        current_head_number = last_block_number;

        // Switch to FullSync when the chain is short or already past genesis, EXCEPT during
        // state-recovery Snap (scoped escalation attempt or active durable/in-memory recovery).
        // Use the confirmed height of `active_sync_head` (the last header after draining past
        // `active_sync_head`) rather than an unconfirmed prefix length.
        let recovery_active = is_escalation_attempt
            || snap_recovery_in_progress.load(Ordering::Acquire)
            || store.is_snap_recovery_in_progress()?;
        let fallback_height = block_headers
            .last()
            .map(|h| h.number)
            .unwrap_or(last_block_number);
        if should_fallback_to_full_sync(&store, sync_head_found, fallback_height, recovery_active)?
        {
            // Revalidate authoritative epoch, recovery state, and short-chain eligibility under
            // `Store::lock_fcu` before flipping sync mode so a higher target restored during
            // header fetch never loses Snap mode or its checkpoint, while a compatible advancing
            // short-chain target can still switch to FullSync without restarting from scratch.
            let mut switch_to_full = false;
            {
                let _fcu_guard = store.lock_fcu().await;
                if cancel_token.is_cancelled()
                    || is_escalation_attempt
                    || snap_recovery_in_progress.load(Ordering::Acquire)
                    || store.is_snap_recovery_in_progress()?
                    || store.fcu_epoch() != target.target_fcu_epoch
                {
                    info!(
                        sync_head = %active_sync_head,
                        "Short-chain Snap->Full fallback superseded during header fetch; preserving Snap state"
                    );
                    return Ok(());
                }
                let (cur_rev, cur_head) = target.current_rev_and_head();
                let rev_ok = target.is_explicit_fcu_under_fcu_lock(&_fcu_guard)
                    && (cur_rev == active_rev
                        || (!cur_head.is_zero()
                            && store
                                .get_block_header_by_hash(cur_head)?
                                .is_some_and(|hdr| hdr.number < *MIN_FULL_BLOCKS)));
                if rev_ok {
                    if cur_rev != active_rev && !cur_head.is_zero() {
                        active_sync_head = cur_head;
                        active_rev = cur_rev;
                    }
                    target.rebind_target(active_rev, active_sync_head);
                    // Too few blocks for a snap sync, switching to full sync
                    info!("Sync head is found, switching to FullSync");
                    snap_enabled.store(false, Ordering::Release);
                    store.set_snap_sync_active(false);
                    blockchain.set_state_sync_needs_trie_nodes(false);
                    if let Err(e) = store.clear_snap_state_locked(_fcu_guard).await {
                        warn!(
                            "Failed to clear stale snap state during short-chain FullSync fallback: {e}"
                        );
                    }
                    switch_to_full = true;
                }
            }
            if switch_to_full {
                return super::full::sync_cycle_full_with_target(
                    peers,
                    blockchain,
                    cancel_token,
                    active_sync_head,
                    store.clone(),
                    diagnostics,
                    target,
                    false,
                )
                .await;
            }
            // `should_fallback_to_full_sync` fired for `active_sync_head`, but a newer target
            // revision arrived whose height is not locally confirmed short (or is not an explicit
            // FCU). Do NOT fall through with `sync_head_found == true` into Snap preflight; return
            // so the outer `Syncer` loop probes and re-evaluates the replacement target cleanly.
            info!(
                sync_head = %active_sync_head,
                "Short-chain Snap->Full fallback superseded by unverified replacement target; restarting cycle to re-evaluate"
            );
            return Ok(());
        }

        // Capture the verified `sync_head` header before `block_headers` is consumed so a
        // single-header response (when target equals current head or retained checkpoint) still
        // initializes the pivot instead of leaving `block_hashes` empty — without persisting an
        // unexecuted header into `HEADERS` before preflight and locked invalidation succeed.
        let found_sync_header = if sync_head_found {
            block_headers.last().cloned()
        } else {
            None
        };

        // Revalidate authorization before persisting any downloaded headers or checkpoint.
        // If `fcu_epoch` changed or snap sync stopped / cancelled, abort immediately.
        // If only the target revision advanced at the SAME `fcu_epoch` (e.g. a continuously
        // advancing CL head during a slow header fetch), preserve the downloaded headers and
        // retarget `(active_rev, active_sync_head)` WITHOUT writing an unverified checkpoint yet
        // so advancing FCUs never starve forward progress and competing branches never persist an
        // incompatible checkpoint.
        if cancel_token.is_cancelled()
            || store.fcu_epoch() != target.target_fcu_epoch
            || !store.is_snap_sync_active()
        {
            info!(
                sync_head = %active_sync_head,
                "Discarding Snap forward headers from superseded or cancelled download"
            );
            if uncommitted_escalation {
                let _ = store.clear_fullsync_headers().await;
            }
            return Ok(());
        }

        let (cur_rev, cur_head) = target.current_rev_and_head();
        let rev_changed = cur_rev != active_rev;
        if rev_changed {
            if cur_head.is_zero() {
                if uncommitted_escalation {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            }
            active_rev = cur_rev;
            // Only retarget `active_sync_head` while still catching up (`!sync_head_found`).
            // Once a batch has already reached `active_sync_head`, exit into preflight so
            // continuously advancing FCUs cannot starve state reconstruction; preflight checks
            // ancestry against the latest target and `update_pivot` tracks further advances.
            if !uncommitted_escalation && !sync_head_found && cur_head != active_sync_head {
                active_sync_head = cur_head;
            }
        }

        // Discard the first header as we already have it
        if block_headers.len() > 1 {
            let headers_vec: Vec<BlockHeader> = block_headers.into_iter().skip(1).collect();
            let prev_persist_checkpoint = block_sync_state.persist_checkpoint;
            if rev_changed && prev_persist_checkpoint {
                // Target revision moved mid-fetch: keep downloaded headers in `HEADERS` and
                // memory without advancing `HeaderDownloadCheckpoint` until the new revision is
                // stable or preflight-verified.
                let batch_hashes: Vec<H256> = headers_vec.iter().map(BlockHeader::hash).collect();
                store.add_block_headers(headers_vec).await?;
                block_sync_state
                    .block_hashes
                    .extend_from_slice(&batch_hashes);
                block_sync_state.verified_contiguous = false;
            } else {
                let batch_hashes: Vec<H256> = headers_vec.iter().map(BlockHeader::hash).collect();
                match block_sync_state
                    .process_incoming_headers_for_rev(headers_vec.into_iter(), Some(active_rev))
                    .await
                {
                    Ok(()) => {}
                    Err(SyncError::TargetSuperseded) => {
                        let (next_rev, next_head) = target.current_rev_and_head();
                        if cancel_token.is_cancelled()
                            || store.fcu_epoch() != target.target_fcu_epoch
                            || !store.is_snap_sync_active()
                            || next_head.is_zero()
                        {
                            info!(
                                sync_head = %active_sync_head,
                                "Snap forward header checkpoint write superseded by newer epoch or inactive snap"
                            );
                            if uncommitted_escalation {
                                let _ = store.clear_fullsync_headers().await;
                            }
                            return Ok(());
                        }
                        // Target rev advanced right at checkpoint write at the same epoch:
                        // `add_block_headers` already persisted the headers; retain their hashes
                        // in memory without advancing `HeaderDownloadCheckpoint`, and if
                        // `sync_head_found` is already true, exit into preflight instead of
                        // chasing advancing FCUs forever.
                        block_sync_state
                            .block_hashes
                            .extend_from_slice(&batch_hashes);
                        block_sync_state.verified_contiguous = false;
                        active_rev = next_rev;
                        if !uncommitted_escalation
                            && !sync_head_found
                            && next_head != active_sync_head
                        {
                            active_sync_head = next_head;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        } else if let Some(target_hdr) = found_sync_header
            && block_sync_state.block_hashes.is_empty()
        {
            block_sync_state.seed_single_pivot(&target_hdr);
            deferred_single_pivot_header = Some(target_hdr);
        }

        // Update diagnostics with header progress
        {
            let mut diag = diagnostics.write().await;
            diag.phase_progress.insert(
                "headers_downloaded".to_string(),
                block_sync_state.block_hashes.len() as u64,
            );
        }

        if sync_head_found {
            break;
        };
    }

    // Unconditionally verify contiguous ancestry AND active target ownership/revision BEFORE
    // invalidating flat-KV / journal metadata or writing reconstructed state trie nodes,
    // independent of whether `--max-reorg-depth` is configured. Also cache the verified
    // canonical anchor on `block_sync_state` so subsequent pivot refreshes on resumed checkpoints
    // retain the exact common ancestor.
    let (approved_rev, verified_chain_for_promotion, fresh_viability_header) = {
        let Some(&pivot_hash) = block_sync_state.block_hashes.last() else {
            return Ok(());
        };
        let Some(pivot_header) = store
            .get_block_header_by_hash(pivot_hash)?
            .or_else(|| {
                deferred_single_pivot_header
                    .as_ref()
                    .filter(|h| h.hash() == pivot_hash)
                    .cloned()
            })
            .or_else(|| {
                block_sync_state
                    .staged_tip_header
                    .as_ref()
                    .filter(|h| h.hash() == pivot_hash)
                    .cloned()
            })
        else {
            return Ok(());
        };
        let initial_chain = block_sync_state.numbers_and_hashes_for_pivot(&pivot_header);
        let Some((verified_chain, anchor_height)) = ensure_contiguous_pivot_chain(
            &store,
            Some(peers),
            &target,
            &pivot_header,
            initial_chain,
            block_sync_state.verified_contiguous,
            block_sync_state.verified_tip,
            block_sync_state.verified_base_parent,
            uncommitted_escalation,
        )
        .await?
        else {
            warn!(
                pivot_number = pivot_header.number,
                "Deferring Snap reconstruction: could not positively verify contiguous canonical ancestry"
            );
            if uncommitted_escalation
                && (cancel_token.is_cancelled()
                    || store.fcu_epoch() != target.target_fcu_epoch
                    || target.current_head().is_zero())
            {
                let _ = store.clear_fullsync_headers().await;
            }
            return Ok(());
        };
        let approved_rev = match target
            .resolve_eligibility_outside_lock_detailed(
                &store,
                Some(peers),
                pivot_header.hash(),
                pivot_header.number,
                false,
            )
            .await?
        {
            super::full::TargetAncestryOutcome::Approved(rev)
                if target.current_rev() == rev && store.fcu_epoch() == target.target_fcu_epoch =>
            {
                rev
            }
            super::full::TargetAncestryOutcome::Approved(_)
            | super::full::TargetAncestryOutcome::CompetingBranch(_) => {
                warn!(
                    pivot_number = pivot_header.number,
                    "Aborting Snap reconstruction: target superseded by competing branch"
                );
                if uncommitted_escalation {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            }
            super::full::TargetAncestryOutcome::Inconclusive => {
                warn!(
                    pivot_number = pivot_header.number,
                    "Aborting Snap reconstruction: pivot ancestry not verified"
                );
                if uncommitted_escalation
                    && (cancel_token.is_cancelled()
                        || store.fcu_epoch() != target.target_fcu_epoch
                        || target.current_head().is_zero())
                {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            }
        };
        // Seed `verified_canonical_anchor` with the highest canonical `(height, hash)` along
        // `verified_chain` (or `anchor_height`) so pivot refreshes after checkpoint recovery do
        // not falsely reject valid reorgs when `block_hashes` only holds a post-checkpoint suffix.
        let (_, current_canonical_head) = store.canonical_head_snapshot();
        let mut canonical_anchor: Option<(u64, H256)> = None;
        for &(num, hash) in &verified_chain {
            if num <= current_canonical_head.number
                && store
                    .get_canonical_block_hash_sync(num)?
                    .is_some_and(|ch| ch == hash)
            {
                canonical_anchor = Some((num, hash));
                break;
            }
        }
        if canonical_anchor.is_none()
            && anchor_height <= current_canonical_head.number
            && let Some(anchor_hash) = store.get_canonical_block_hash_sync(anchor_height)?
        {
            canonical_anchor = Some((anchor_height, anchor_hash));
        }
        block_sync_state.set_verified_canonical_anchor(canonical_anchor);

        // Before destructive invalidation on uncommitted Full->Snap escalation, verify that
        // either `pivot_header` itself is fresh OR the actual prospective pivot that
        // `update_pivot` will select (`cur_head - pivot_distance`, strictly above `pivot_header`)
        // is verified fresh — so we never commit destructive invalidation when no usable fresh
        // pivot exists.
        let mut viability_header = pivot_header.clone();
        if uncommitted_escalation && block_is_stale(&pivot_header) {
            let pivot_distance = PIVOT_DISTANCE.min(*SNAP_LIMIT as u64 / 2);
            let cur_head = target.current_head();
            let prospective_pivot = if cur_head != pivot_header.hash() && !cur_head.is_zero() {
                // Require a live peer response serving `cur_head` and its `pivot_distance`
                // ancestors (never local-only headers/pending blocks that peers do not have),
                // proving `update_pivot` can actually fetch the fresh prospective pivot over P2P.
                let peer_batch: std::collections::HashMap<H256, BlockHeader> = match peers
                    .request_block_headers_from_hash(cur_head, BlockRequestOrder::NewToOld)
                    .await
                {
                    Ok(HeaderFetchOutcome::Headers(headers)) => {
                        headers.into_iter().map(|h| (h.hash(), h)).collect()
                    }
                    _ => std::collections::HashMap::new(),
                };
                let mut cursor = cur_head;
                let mut steps = 0u64;
                let mut resolved: Option<BlockHeader> = None;
                while let Some(hdr) = peer_batch.get(&cursor) {
                    if steps == pivot_distance {
                        resolved = Some(hdr.clone());
                        break;
                    }
                    if hdr.number == 0 {
                        break;
                    }
                    cursor = hdr.parent_hash;
                    steps += 1;
                }
                resolved.filter(|hdr| hdr.number > pivot_header.number && !block_is_stale(hdr))
            } else {
                None
            };
            let Some(prospective_hdr) = prospective_pivot else {
                warn!(
                    pivot_number = pivot_header.number,
                    pivot_timestamp = pivot_header.timestamp,
                    %sync_head,
                    "Deferring destructive Full->Snap escalation: target pivot header is stale \
                     and prospective updated pivot (cur_head - pivot_distance) is not fresh"
                );
                if uncommitted_escalation
                    && (cancel_token.is_cancelled()
                        || store.fcu_epoch() != target.target_fcu_epoch
                        || target.current_head().is_zero())
                {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            };
            viability_header = prospective_hdr;
        }
        if let Some(max_reorg_depth) = blockchain.options.max_reorg_depth
            && exceeds_max_reorg_depth(
                &store,
                &verified_chain,
                anchor_height,
                Some(max_reorg_depth),
            )?
        {
            warn!(
                pivot_number = pivot_header.number,
                anchor_height,
                max_reorg_depth,
                "Aborting Snap recovery before destructive reconstruction: branch exceeds configured max_reorg_depth"
            );
            let rej_guard = store.lock_fcu().await;
            if target.revalidate_exact_target_under_fcu_lock(
                &store,
                &rej_guard,
                approved_rev,
                pivot_header.hash(),
            ) {
                target.mark_reorg_rejected(approved_rev);
            }
            drop(rej_guard);
            if uncommitted_escalation {
                let _ = store.clear_fullsync_headers().await;
            }
            return Ok(());
        }
        (
            approved_rev,
            if uncommitted_escalation {
                Some(verified_chain)
            } else {
                None
            },
            viability_header,
        )
    };

    // Drain persistence FIRST, then acquire `Store::lock_fcu` and revalidate `(approved_rev,
    // fcu_epoch, cancel, snap_sync_active, prospective pivot freshness)` immediately before
    // destructive invalidation (holding `fcu_guard` through the blocking invalidation transaction)
    // so a competing explicit FCU or staleness expiry during draining can never cause stale invalidation.
    store.wait_for_persistence_idle().await?;
    let invalidation_guard = store.lock_fcu().await;
    let superseded_or_cancelled = cancel_token.is_cancelled()
        || !store.is_snap_sync_active()
        || !target.is_explicit_fcu_under_fcu_lock(&invalidation_guard)
        || !target.revalidate_under_fcu_lock(&store, &invalidation_guard, approved_rev);
    let stale_before_invalidation =
        uncommitted_escalation && block_is_stale(&fresh_viability_header);
    if superseded_or_cancelled || stale_before_invalidation {
        info!(
            %sync_head,
            approved_rev,
            superseded_or_cancelled,
            stale_before_invalidation,
            "Aborting Snap reconstruction before destructive invalidation: target superseded, cancelled, stale, or not an explicit FCU"
        );
        drop(invalidation_guard);
        if uncommitted_escalation && superseded_or_cancelled {
            let _ = store.clear_fullsync_headers().await;
        }
        return Ok(());
    }

    // Quiesce flat-KV generation, commit `SNAP_RECOVERY_IN_PROGRESS_KEY` + clear stale journal/
    // markers FIRST, and transition in-memory recovery flags + `state_sync_needs_trie_nodes` +
    // `clear_flat_state_cache()` inside the cancellation-safe blocking callback BEFORE dropping
    // `invalidation_guard`, so neither DB commit failure nor future cancellation can ever leave
    // durable and in-memory recovery states out of sync.
    let snap_recovery_for_inv = snap_recovery_in_progress.clone();
    let snap_enabled_for_inv = snap_enabled.clone();
    let blockchain_for_inv = blockchain.clone();
    let on_invalidated: Box<dyn FnOnce(bool) + Send + 'static> = Box::new(move |committed| {
        if committed {
            snap_recovery_for_inv.store(true, Ordering::Release);
            snap_enabled_for_inv.store(true, Ordering::SeqCst);
            blockchain_for_inv.set_state_sync_needs_trie_nodes(desired_needs_trie_nodes);
            blockchain_for_inv.clear_flat_state_cache();
        }
    });
    store
        .invalidate_flatkeyvalue_for_snap_recovery_locked_with_callback(
            invalidation_guard,
            Some(on_invalidated),
        )
        .await?;

    let single_pivot_hash = deferred_single_pivot_header.as_ref().map(|h| h.hash());
    if let Some(pivot_hdr) = deferred_single_pivot_header {
        store.add_block_headers(vec![pivot_hdr]).await?;
    }
    if uncommitted_escalation {
        if let Some(verified_chain) = verified_chain_for_promotion {
            promote_staged_fullsync_headers(&store, &verified_chain).await?;
        }
        store.clear_fullsync_headers().await?;
        block_sync_state.staged_tip_header = None;
        block_sync_state.enable_checkpoint_persistence();
        if let Some(&tip_hash) = block_sync_state.block_hashes.last() {
            let fcu_guard = store.lock_fcu().await;
            if cancel_token.is_cancelled()
                || !store.is_snap_sync_active()
                || !target.is_explicit_fcu_under_fcu_lock(&fcu_guard)
                || !target.revalidate_under_fcu_lock(&store, &fcu_guard, approved_rev)
            {
                info!("Skipping post-invalidation Snap checkpoint write: target superseded");
                return Ok(());
            }
            store
                .set_header_download_checkpoint_locked(fcu_guard, tip_hash)
                .await?;
        }
    } else if let Some(pivot_hash) = single_pivot_hash {
        // Single-pivot seeding bypassed `process_incoming_headers`, so persist the replacement
        // checkpoint after storing `pivot_hdr` (including when a lower target cleared an
        // incompatible prior checkpoint above) so recoverable failures continue retrying.
        let fcu_guard = store.lock_fcu().await;
        if cancel_token.is_cancelled()
            || !store.is_snap_sync_active()
            || !target.is_explicit_fcu_under_fcu_lock(&fcu_guard)
            || !target.revalidate_under_fcu_lock(&store, &fcu_guard, approved_rev)
        {
            info!("Skipping single-pivot Snap checkpoint write: target superseded");
            return Ok(());
        }
        store
            .set_header_download_checkpoint_locked(fcu_guard, pivot_hash)
            .await?;
    }

    let published = match snap_sync(
        peers,
        &store,
        &mut block_sync_state,
        blockchain.clone(),
        datadir,
        diagnostics,
        &target,
    )
    .await
    {
        Ok(published) => published,
        Err(SyncError::TargetSuperseded) => {
            info!("Snap sync aborted: target superseded or rejected by reorg policy");
            return Ok(());
        }
        Err(err) => return Err(err),
    };

    if !published {
        return Ok(());
    }

    // `HeaderDownloadCheckpoint` and `SNAP_RECOVERY_IN_PROGRESS_KEY` were already atomically
    // retired inside `forkchoice_update_from_snap_locked_with_callback`, and in-memory recovery
    // flags were cleared in its cancellation-safe commit callback. Clean up any remaining
    // auxiliary `SNAP_STATE` rows on a best-effort basis without failing publication.
    if let Err(err) = store.clear_snap_state().await {
        warn!("Post-snap clear_snap_state maintenance failed (pivot already published): {err}");
    }
    snap_recovery_in_progress.store(false, Ordering::Release);
    snap_enabled.store(false, Ordering::Release);
    store.set_snap_sync_active(false);
    blockchain.set_state_sync_needs_trie_nodes(false);

    Ok(())
}

/// Main snap sync logic - downloads state via snap protocol
#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)]
pub(crate) async fn snap_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    blockchain: Arc<Blockchain>,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
) -> Result<bool, SyncError> {
    // snap-sync: launch tasks to fetch blocks and state in parallel
    // - Fetch each block's body and its receipt via eth p2p requests
    // - Fetch the pivot block's state via snap p2p requests
    // - Execute blocks after the pivot (like in full-sync)
    let pivot_hash = block_sync_state
        .block_hashes
        .last()
        .ok_or(SyncError::NoBlockHeaders)?;
    let mut pivot_header = store
        .get_block_header_by_hash(*pivot_hash)?
        .ok_or(SyncError::CorruptDB)?;

    while block_is_stale(&pivot_header) {
        pivot_header = update_pivot(
            pivot_header.number,
            pivot_header.timestamp,
            peers,
            block_sync_state,
            diagnostics,
        )
        .await?;
    }
    debug!(
        "Selected block {} as pivot for snap sync",
        pivot_header.number
    );
    {
        let mut diag = diagnostics.write().await;
        diag.pivot_block_number = Some(pivot_header.number);
        diag.pivot_timestamp = Some(pivot_header.timestamp);
        let pivot_age = current_unix_time().saturating_sub(pivot_header.timestamp);
        diag.pivot_age_seconds = Some(pivot_age);
        diag.staleness_threshold_seconds = staleness_window();
        diag.sync_mode = "snap".to_string();
        METRICS
            .pivot_timestamp
            .store(pivot_header.timestamp, std::sync::atomic::Ordering::Relaxed);
    }

    let state_root = pivot_header.state_root;
    let account_state_snapshots_dir = get_account_state_snapshots_dir(datadir);
    let account_storages_snapshots_dir = get_account_storages_snapshots_dir(datadir);

    let code_hashes_snapshot_dir = get_code_hashes_snapshots_dir(datadir);
    async_fs::ensure_dir_exists(&code_hashes_snapshot_dir).await?;

    // Create collector to store code hashes in files
    let mut code_hash_collector: CodeHashCollector =
        CodeHashCollector::new(code_hashes_snapshot_dir.clone());

    // EIP-8189: "if both snap/1 and snap/2 are supported, it should use either
    // snap/1 or snap/2 for state sync; running both simultaneously is not
    // recommended". snap/2 needs access lists, so it needs a post-Amsterdam
    // pivot and a peer that speaks it.
    if pivot_header.block_access_list_hash.is_some() && wait_for_snap2_peer(peers).await {
        return snap2_sync(
            peers,
            store,
            block_sync_state,
            blockchain,
            pivot_header,
            code_hash_collector,
            datadir,
            diagnostics,
            target,
        )
        .await;
    }

    let mut storage_accounts = AccountStorageRoots::default();
    if !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|var| !var.is_empty()) {
        // We start by downloading all of the leafs of the trie of accounts
        // The function request_account_range writes the leafs into files in
        // account_state_snapshots_dir

        diagnostics.write().await.current_phase = "account_ranges".to_string();
        request_account_range(
            peers,
            H256::zero(),
            H256::repeat_byte(0xff),
            account_state_snapshots_dir.as_ref(),
            &mut pivot_header,
            block_sync_state,
            diagnostics,
        )
        .await
        .map_err(|err| match err {
            crate::snap::SnapError::TargetSuperseded => SyncError::TargetSuperseded,
            crate::snap::SnapError::PivotUpdate(sync_err) => *sync_err,
            other => SyncError::Snap(other),
        })?;
        debug!("Finished downloading account ranges from peers");

        {
            let mut diag = diagnostics.write().await;
            diag.current_phase = "account_insertion".to_string();
            diag.phase_progress.insert(
                "account_ranges_downloaded".to_string(),
                METRICS
                    .downloaded_account_tries
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        *METRICS.account_tries_insert_start_time.lock().await = Some(SystemTime::now());
        METRICS
            .current_step
            .set(CurrentStepValue::InsertingAccountRanges);
        // Read the account leafs from the files in account_state_snapshots_dir to
        // learn which accounts hold storage and which code hashes to fetch. The
        // account trie is built after the storage tries, so its leaves can carry
        // reconstructed storage roots.
        let accounts_with_storage = scan_accounts(
            &mut storage_accounts,
            &account_state_snapshots_dir,
            datadir,
            &mut code_hash_collector,
        )
        .await?;
        debug!(
            "Finished scanning account ranges, total storage accounts: {}",
            storage_accounts.accounts_with_storage_root.len()
        );
        // snap/1 builds the account trie from the served storage roots and relies
        // on `heal_state_trie_wrap` below to refresh the stale ones before the
        // storage download can verify against them. Reconstructed roots are a
        // snap/2 concern: there, healing is gone and the roots come from the
        // storage tries themselves.
        let computed_state_root = insert_accounts(
            store.clone(),
            &BTreeMap::new(),
            &account_state_snapshots_dir,
            datadir,
        )
        .await?;
        *METRICS.account_tries_insert_end_time.lock().await = Some(SystemTime::now());

        debug!("Original state root: {state_root:?}");
        debug!("Computed state root after request_account_ranges: {computed_state_root:?}");

        diagnostics.write().await.current_phase = "storage_ranges".to_string();
        *METRICS.storage_tries_download_start_time.lock().await = Some(SystemTime::now());
        // We start downloading the storage leafs. To do so, we need to be sure that the storage root
        // is correct. To do so, we always heal the state trie before requesting storage rates
        let mut chunk_index = 0_u64;
        let mut state_leafs_healed = 0_u64;
        let mut storage_range_request_attempts = 0_u64;
        loop {
            while block_is_stale(&pivot_header) {
                pivot_header = update_pivot(
                    pivot_header.number,
                    pivot_header.timestamp,
                    peers,
                    block_sync_state,
                    diagnostics,
                )
                .await?;
            }
            // heal_state_trie_wrap returns false if we ran out of time before fully healing the trie
            // We just need to update the pivot and start again
            if !heal_state_trie_wrap(
                pivot_header.state_root,
                store.clone(),
                peers,
                calculate_staleness_timestamp(pivot_header.timestamp),
                &mut state_leafs_healed,
                &mut storage_accounts,
                &mut code_hash_collector,
            )
            .await?
            {
                continue;
            };

            let pending_accounts = storage_accounts.accounts_with_storage_root.len();
            debug!(
                "Started request_storage_ranges with {pending_accounts} accounts with storage root unchanged"
            );
            storage_range_request_attempts += 1;
            // The attempt limit exists for accounts whose storage root reverted to a
            // value we already downloaded: no peer can serve those ranges, so only
            // healing gets them done. Healing is much slower per account than a range
            // download, so the limit is ignored while the pending set is large: sending
            // that many accounts to healing costs more sync time than another round does.
            if storage_range_request_attempts < MAX_STORAGE_RANGE_REQUEST_ATTEMPTS
                || pending_accounts > MAX_PENDING_ACCOUNTS_FOR_HEALING_FALLBACK
            {
                if storage_range_request_attempts >= MAX_STORAGE_RANGE_REQUEST_ATTEMPTS {
                    warn!(
                        pending_accounts,
                        attempts = storage_range_request_attempts,
                        "Storage ranges are past the attempt limit, but too many accounts are still pending to fall back to healing. Downloading again."
                    );
                }
                chunk_index = request_storage_ranges(
                    peers,
                    &mut storage_accounts,
                    account_storages_snapshots_dir.as_ref(),
                    chunk_index,
                    &mut pivot_header,
                    store.clone(),
                )
                .await?;
            } else {
                for (acc_hash, (maybe_root, old_intervals)) in
                    storage_accounts.accounts_with_storage_root.iter()
                {
                    // When we fall into this case what happened is there are certain accounts for which
                    // the storage root went back to a previous value we already had, and thus could not download
                    // their storage leaves because we were using an old value for their storage root.
                    // The fallback is to ensure we mark it for storage healing.
                    storage_accounts.healed_accounts.insert(*acc_hash);
                    debug!(
                        "We couldn't download these accounts on request_storage_ranges. Falling back to storage healing for it.
                        Account hash: {:x?}, {:x?}. Number of intervals {}",
                        acc_hash,
                        maybe_root,
                        old_intervals.len()
                    );
                }

                warn!(
                    pending_accounts,
                    "Storage could not be downloaded after multiple attempts. Marking for healing. This could impact snap sync time (healing may take a while)."
                );

                storage_accounts.accounts_with_storage_root.clear();
            }

            debug!(
                "Ended request_storage_ranges with {} accounts with storage root unchanged and not downloaded yet and with {} big/healed accounts",
                storage_accounts.accounts_with_storage_root.len(),
                // These accounts are marked as heals if they're a big account. This is
                // because we don't know if the storage root is still valid
                storage_accounts.healed_accounts.len(),
            );
            if !block_is_stale(&pivot_header) {
                break;
            }
            debug!("Pivot became stale during storage download, restarting loop");
        }
        debug!("Finished request_storage_ranges");
        *METRICS.storage_tries_download_end_time.lock().await = Some(SystemTime::now());

        diagnostics.write().await.current_phase = "storage_insertion".to_string();
        *METRICS.storage_tries_insert_start_time.lock().await = Some(SystemTime::now());
        METRICS
            .current_step
            .set(CurrentStepValue::InsertingStorageRanges);
        let account_storages_snapshots_dir = get_account_storages_snapshots_dir(datadir);

        insert_storages(
            store.clone(),
            accounts_with_storage,
            &account_storages_snapshots_dir,
            datadir,
        )
        .await?;

        *METRICS.storage_tries_insert_end_time.lock().await = Some(SystemTime::now());

        debug!("Finished storing storage tries");
    }

    diagnostics.write().await.current_phase = "healing".to_string();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
    debug!("Starting healing process");
    let mut global_state_leafs_healed: u64 = 0;
    let mut global_storage_leafs_healed: u64 = 0;
    let mut healing_done = false;
    // The pivot the local state is known to match in full. `None` until a healing pass
    // completes, since BAL replay can only build on a state whose root was verified.
    let mut completed_pivot: Option<BlockHeader> = None;
    while !healing_done {
        // This if is an edge case for the skip snap sync scenario
        if block_is_stale(&pivot_header) {
            pivot_header = update_pivot(
                pivot_header.number,
                pivot_header.timestamp,
                peers,
                block_sync_state,
                diagnostics,
            )
            .await?;
        }

        // EIP-8189 steps 5 and 7: once the state at a pivot is complete, a later pivot
        // is reached by replaying that span's block access lists rather than by healing
        // the trie again. `completed_pivot` is the pivot the local state actually
        // corresponds to, and is the only valid starting point: the diffs are applied on
        // top of it, not on top of whatever pivot happens to be current now.
        let catchup_base = completed_pivot
            .as_ref()
            .filter(|base| base.number < pivot_header.number)
            .filter(|base| base.block_access_list_hash.is_some())
            .cloned();
        let catchup_base = match catchup_base {
            Some(base) if snap2_peer_available(peers).await => Some(base),
            _ => None,
        };

        if let Some(base) = catchup_base {
            match advance_state_via_bals(store, peers, base, pivot_header.hash(), diagnostics).await
            {
                // Step 7: the replayed span must reproduce the pivot's state root.
                Ok(new_root) if new_root == pivot_header.state_root => {
                    completed_pivot = Some(pivot_header.clone());
                    healing_done = true;
                    continue;
                }
                Ok(new_root) => {
                    warn!(
                        "snap/2 BAL replay reached {new_root:?}, want {:?}; healing the remainder",
                        pivot_header.state_root
                    );
                }
                Err(SyncError::ChainReorgDetected {
                    expected_parent,
                    actual_parent,
                }) => {
                    // A reorg past the pivot invalidates the anchor: the state it names
                    // belongs to an abandoned fork, so replaying onto it would compound
                    // the error. Drop it and let this pass heal against the new pivot.
                    warn!(
                        "snap/2 BAL replay hit a reorg (expected parent {expected_parent:?}, got {actual_parent:?}); healing against the new pivot"
                    );
                    completed_pivot = None;
                }
                Err(e) => {
                    warn!("snap/2 BAL replay failed ({e}); healing the remainder");
                }
            }
        }

        healing_done = heal_state_trie_wrap(
            pivot_header.state_root,
            store.clone(),
            peers,
            calculate_staleness_timestamp(pivot_header.timestamp),
            &mut global_state_leafs_healed,
            &mut storage_accounts,
            &mut code_hash_collector,
        )
        .await?;
        if !healing_done {
            continue;
        }
        healing_done = heal_storage_trie(
            pivot_header.state_root,
            &storage_accounts,
            peers,
            store.clone(),
            HashMap::new(),
            calculate_staleness_timestamp(pivot_header.timestamp),
            &mut global_storage_leafs_healed,
        )
        .await?;
        if healing_done {
            // The state now matches this pivot in full, so it can anchor the next replay.
            completed_pivot = Some(pivot_header.clone());
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());

    debug_assert!(validate_state_root(store.clone(), pivot_header.state_root).await);
    debug_assert!(validate_storage_root(store.clone(), pivot_header.state_root).await);

    debug!("Finished healing");

    finish_snap_sync(
        peers,
        store,
        block_sync_state,
        &pivot_header,
        code_hash_collector,
        datadir,
        diagnostics,
        target,
        blockchain.options.max_reorg_depth,
    )
    .await
}

/// Synchronize state with snap/2 (EIP-8189).
///
/// The shape is devp2p `caps/snap.md`, "Synchronization algorithm": download
/// the flat state while patching it with each block's access list as the pivot
/// advances, then reconstruct the tries and verify the root once. There is no
/// healing phase — snap/2 removes `GetTrieNodes`, so the root check at the end
/// is the only thing standing between a bad download and a bad chain.
#[allow(clippy::too_many_arguments)]
async fn snap2_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    blockchain: Arc<Blockchain>,
    pivot_header: BlockHeader,
    mut code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
) -> Result<bool, SyncError> {
    info!(
        pivot = pivot_header.number,
        "Starting snap/2 state sync (BAL-based, no trie healing)"
    );
    diagnostics.write().await.current_phase = "snap2_download".to_string();
    // From here the sync never asks for trie nodes, so snap/2 can be offered to
    // peers again. Until this point a snap sync might still have fallen back to
    // snap/1, which cannot reconcile without them.
    blockchain.set_state_sync_needs_trie_nodes(false);

    let flat = FlatState::open(datadir)?;
    let mut cursor = DownloadCursor::new(ACCOUNT_RANGE_CHUNK_COUNT);

    let pivot_header = match download_state(
        peers,
        store,
        &flat,
        &mut cursor,
        pivot_header,
        block_sync_state,
        &mut code_hash_collector,
        datadir,
        diagnostics,
    )
    .await
    {
        Ok(pivot_header) => pivot_header,
        Err(err) => return Err(discard_partial_state(flat, datadir, err).await),
    };

    diagnostics.write().await.current_phase = "snap2_reconstruction".to_string();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
    if let Err(err) = reconstruct_and_verify(store, &flat, &pivot_header).await {
        return Err(discard_partial_state(flat, datadir, err).await);
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
    diagnostics.write().await.snap2_reconstructed_block = Some(pivot_header.number);

    flat.destroy().await?;

    finish_snap_sync(
        peers,
        store,
        block_sync_state,
        &pivot_header,
        code_hash_collector,
        datadir,
        diagnostics,
        target,
        blockchain.options.max_reorg_depth,
    )
    .await
}

/// Throw away everything a failed snap/2 attempt downloaded, and return the
/// error that caused it.
///
/// caps/snap.md leaves one remedy for a sync that cannot be made consistent —
/// "discard partial state and restart synchronization" — and the discard has to
/// be real. Leaving the flat state behind would let the next attempt reuse
/// leaves for accounts that no longer exist, which no later check would catch:
/// the frontier would have moved past them, so the access lists that deleted
/// them are never applied again.
async fn discard_partial_state(flat: FlatState, datadir: &Path, err: SyncError) -> SyncError {
    warn!("snap/2 sync failed ({err}); discarding partial state and restarting");
    if let Err(cleanup) = flat.destroy().await {
        error!("failed to discard the snap/2 flat state: {cleanup}");
    }
    for dir in [
        get_account_state_snapshots_dir(datadir),
        get_account_storages_snapshots_dir(datadir),
    ] {
        if dir.exists()
            && let Err(cleanup) = async_fs::remove_dir_all(&dir).await
        {
            error!("failed to discard {dir:?}: {cleanup}");
        }
    }
    err
}

/// Download the bytecodes the state references, store the pivot block, and make
/// it the canonical head.
///
/// Shared by snap/1 and snap/2: both arrive here with the state at `pivot_header`
/// on disk, however they reconciled it.
#[allow(clippy::too_many_arguments)]
async fn finish_snap_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &SnapBlockSyncState,
    pivot_header: &BlockHeader,
    code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
    max_reorg_depth: Option<u64>,
) -> Result<bool, SyncError> {
    // Finish code hash collection
    code_hash_collector.finish().await?;

    *METRICS.bytecode_download_start_time.lock().await = Some(SystemTime::now());

    let code_hashes_dir = get_code_hashes_snapshots_dir(datadir);
    let mut seen_code_hashes = HashSet::new();
    let mut code_hashes_to_download = Vec::new();

    diagnostics.write().await.current_phase = "bytecodes".to_string();
    debug!("Starting download code hashes from peers");
    let code_hash_files = async_fs::read_dir_paths(&code_hashes_dir).await?;
    for file_path in code_hash_files {
        let snapshot_contents = async_fs::read_file(&file_path).await?;
        let code_hashes: Vec<H256> = RLPDecode::decode(&snapshot_contents)
            .map_err(|_| SyncError::CodeHashesSnapshotDecodeError(file_path))?;

        for hash in code_hashes {
            // If we haven't seen the code hash yet, add it to the list of hashes to download
            if seen_code_hashes.insert(hash) {
                code_hashes_to_download.push(hash);

                if code_hashes_to_download.len() >= BYTECODE_CHUNK_SIZE {
                    debug!(
                        "Starting bytecode download of {} hashes",
                        code_hashes_to_download.len()
                    );
                    let bytecodes = request_bytecodes(peers, &code_hashes_to_download)
                        .await?
                        .ok_or(SyncError::BytecodesNotFound)?;

                    store
                        .write_account_code_batch(
                            code_hashes_to_download
                                .drain(..)
                                .zip(bytecodes)
                                // SAFETY: hash already checked by the download worker
                                .map(|(hash, code)| {
                                    (hash, Code::from_bytecode_unchecked(code, hash))
                                })
                                .collect(),
                        )
                        .await?;
                }
            }
        }
    }

    // Download remaining bytecodes if any
    if !code_hashes_to_download.is_empty() {
        let bytecodes = request_bytecodes(peers, &code_hashes_to_download)
            .await?
            .ok_or(SyncError::BytecodesNotFound)?;
        store
            .write_account_code_batch(
                code_hashes_to_download
                    .drain(..)
                    .zip(bytecodes)
                    // SAFETY: hash already checked by the download worker
                    .map(|(hash, code)| (hash, Code::from_bytecode_unchecked(code, hash)))
                    .collect(),
            )
            .await?;
    }

    async_fs::remove_dir_all(&code_hashes_dir).await?;

    *METRICS.bytecode_download_end_time.lock().await = Some(SystemTime::now());

    debug_assert!(validate_bytecodes(store.clone(), pivot_header.state_root));

    // Fetch the pivot body into memory WITHOUT writing it to `BODIES` before
    // `publish_snap_pivot_if_current_with_callback` acquires `fcu_lock` and validates
    // authorization: an abandoned/superseded pivot must never leave an unexecuted body
    // in `BODIES` that a later shallow FCU could mistake for an executed block.
    let pivot_body =
        fetch_single_block_body(pivot_header, peers.clone(), store, Some(target)).await?;
    let block = Block::new(pivot_header.clone(), pivot_body);

    let numbers_and_hashes = block_sync_state.numbers_and_hashes_for_pivot(pivot_header);

    let on_commit_finished: Option<Box<dyn FnOnce(bool) + Send + 'static>> = block_sync_state
        .publication_cleanup
        .as_ref()
        .map(|(snap_enabled, snap_recovery, blockchain)| {
            let snap_enabled = snap_enabled.clone();
            let snap_recovery = snap_recovery.clone();
            let blockchain = blockchain.clone();
            let store_for_cb = store.clone();
            let cb: Box<dyn FnOnce(bool) + Send + 'static> = Box::new(move |succeeded| {
                if succeeded {
                    snap_recovery.store(false, Ordering::Release);
                    snap_enabled.store(false, Ordering::Release);
                    store_for_cb.set_snap_sync_active(false);
                    blockchain.set_state_sync_needs_trie_nodes(false);
                }
            });
            cb
        });

    let Some(published_anchor_height) = publish_snap_pivot_if_current_with_callback(
        store,
        Some(peers),
        target,
        pivot_header,
        block,
        numbers_and_hashes,
        block_sync_state.verified_contiguous,
        block_sync_state.verified_tip,
        block_sync_state.verified_base_parent,
        max_reorg_depth,
        on_commit_finished,
    )
    .await?
    else {
        return Ok(false);
    };

    // Pivot publication is already durably committed, in-memory recovery flags have been
    // transitioned inside the commit callback, and flat-KV generation has already been woken
    // inside `forkchoice_update_from_snap_locked_with_callback` (cancellation-safely). Run
    // remaining best-effort post-publication maintenance (history frontier reconciliation)
    // independently so a transient maintenance error never re-enters destructive Snap recovery.

    // Snap sync stores bodies only from the pivot onward; every block below the pivot in the
    // newly-published suffix is headers-only. Compute the true contiguous body frontier ending at
    // `pivot_header.number` so Snap recovery from a nonzero canonical head (where block 1 still
    // has a body) accurately records any header-only gap above `published_anchor_height` rather
    // than misreporting complete history from genesis.
    match compute_recovered_body_frontier(store, pivot_header.number, published_anchor_height).await
    {
        Ok(frontier) => {
            if let Err(err) = store.update_earliest_block_number(frontier).await {
                warn!(
                    "Post-snap earliest block number update failed (pivot already published): {err}"
                );
            }
        }
        Err(err) => {
            warn!("Post-snap frontier reconciliation failed (pivot already published): {err}");
        }
    }
    Ok(true)
}

/// Computes the lowest block height whose stored canonical bodies form a contiguous run ending at
/// `pivot_number`, accurately reflecting header-only suffixes created by Snap recovery from a
/// nonzero canonical anchor (even when block 1 still has a body on the shared ancestor chain).
#[allow(clippy::arithmetic_side_effects)]
async fn compute_recovered_body_frontier(
    store: &Store,
    pivot_number: u64,
    anchor_height: u64,
) -> Result<u64, SyncError> {
    if pivot_number == 0 {
        return Ok(0);
    }
    let stop_at = anchor_height.saturating_add(1).min(pivot_number);
    let mut num = pivot_number;
    loop {
        let has_body = store
            .get_canonical_block_hash_sync(num)?
            .map(|h| store.has_block_body_sync(h))
            .transpose()?
            .unwrap_or(false);
        if !has_body {
            return Ok(num.saturating_add(1).min(pivot_number));
        }
        if num <= stop_at {
            break;
        }
        num -= 1;
    }
    if anchor_height == 0 {
        return Ok(0);
    }
    let anchor_has_body = store
        .get_canonical_block_hash_sync(anchor_height)?
        .map(|h| store.has_block_body_sync(h))
        .transpose()?
        .unwrap_or(false);
    if !anchor_has_body {
        return Ok(anchor_height.saturating_add(1).min(pivot_number));
    }
    let prev_earliest = store.get_earliest_block_number().await?;
    if prev_earliest > 0 && prev_earliest <= anchor_height {
        return Ok(prev_earliest);
    }
    reconcile_frontier(store).await
}

/// Promotes verified preflight headers staged in `FULLSYNC_HEADERS` into canonical `HEADERS`
/// in bounded batches after destructive Snap invalidation commits.
async fn promote_staged_fullsync_headers(
    store: &Store,
    verified_chain: &[(u64, H256)],
) -> Result<(), SyncError> {
    const PROMOTE_BATCH: usize = 4_096;
    for chunk in verified_chain.chunks(PROMOTE_BATCH) {
        let store_clone = store.clone();
        let entries = chunk.to_vec();
        let to_insert =
            tokio::task::spawn_blocking(move || -> Result<Vec<BlockHeader>, SyncError> {
                let mut batch = Vec::new();
                for (num, hash) in entries {
                    if store_clone.get_block_header_by_hash(hash)?.is_none()
                        && let Some(hdr) = store_clone.get_fullsync_header_sync(num)?
                        && hdr.hash() == hash
                    {
                        batch.push(hdr);
                    }
                }
                Ok(batch)
            })
            .await
            .map_err(|e| {
                SyncError::Store(ethrex_storage::error::StoreError::Custom(e.to_string()))
            })??;
        if !to_insert.is_empty() {
            store.add_block_headers(to_insert).await?;
        }
    }
    Ok(())
}

/// Validates or reconstructs the contiguous parent-hash-linked chain `(newest -> oldest)` from
/// `(pivot_header.number, pivot_header.hash())` down to a verified canonical anchor in `store`,
/// returning `Ok(Some((chain_desc, anchor_height)))`.
///
/// - **O(1) fast path:** When `prefix_verified` is true (verified incrementally during ingestion),
///   `prefix_tip` matches `pivot_header`, and `prefix_base_parent` is already canonical in `store`,
///   returns `numbers_and_hashes` immediately with ZERO database header reloads (even for millions
///   of headers).
/// - **Resumed checkpoint / rehydration path:** Walks locally stored headers in bounded
///   `spawn_blocking` batches of 4,096 (checking cancellation and `fcu_epoch` between batches,
///   with NO arbitrary 65,536 ceiling on locally stored headers so restarts at checkpoint 500,000+
///   succeed cleanly). Network P2P fetches are bounded separately (`MAX_REBUILD_P2P_BATCHES = 32`)
///   and persisted immediately via `store.add_block_headers` so progress is retained across
///   retries.
///
/// Returns `Ok(None)` if cancelled, superseded, or unable to connect to a canonical anchor so a
/// mixed-branch canonical mapping is never published.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]
async fn ensure_contiguous_pivot_chain(
    store: &Store,
    mut peers: Option<&mut PeerHandler>,
    target: &super::full::SyncTargetGuard,
    pivot_header: &BlockHeader,
    numbers_and_hashes: Vec<(u64, H256)>,
    prefix_verified: bool,
    prefix_tip: Option<(u64, H256)>,
    prefix_base_parent: Option<(u64, H256)>,
    stage_in_fullsync: bool,
) -> Result<Option<(Vec<(u64, H256)>, u64)>, SyncError> {
    let pivot_hash = pivot_header.hash();
    let pivot_num = pivot_header.number;

    // 1. O(1) fast path for incrementally verified fresh prefixes (zero DB header reloads).
    let verified_suffix_usable = prefix_verified
        && prefix_tip == Some((pivot_num, pivot_hash))
        && numbers_and_hashes.first() == Some(&(pivot_num, pivot_hash));
    if verified_suffix_usable {
        match prefix_base_parent {
            None if pivot_num == 0
                && store.get_canonical_block_hash_sync(0)? == Some(pivot_hash) =>
            {
                return Ok(Some((numbers_and_hashes, 0)));
            }
            Some((base_num, base_hash))
                if store
                    .get_canonical_block_hash_sync(base_num)?
                    .is_some_and(|h| h == base_hash) =>
            {
                return Ok(Some((numbers_and_hashes, base_num)));
            }
            _ => {}
        }
    }

    // 2. Rehydrate the missing historical prefix back to a verified canonical anchor.
    //    If the in-memory suffix is already verified contiguous (e.g. resumed checkpoint), keep
    //    it and rehydrate only from `prefix_base_parent` downward; otherwise rebuild from
    //    `pivot_header` downward.
    let (mut rebuilt, mut cursor, mut expected_num) =
        if verified_suffix_usable && let Some((base_num, base_hash)) = prefix_base_parent {
            (numbers_and_hashes, base_hash, base_num)
        } else {
            let Some(prev_num) = pivot_num.checked_sub(1) else {
                if store.get_canonical_block_hash_sync(0)? == Some(pivot_hash) {
                    return Ok(Some((vec![(0, pivot_hash)], 0)));
                }
                return Ok(None);
            };
            (
                vec![(pivot_num, pivot_hash)],
                pivot_header.parent_hash,
                prev_num,
            )
        };

    enum LocalBatchOutcome {
        Anchored {
            chunk: Vec<(u64, H256)>,
            anchor_height: u64,
        },
        Continue {
            chunk: Vec<(u64, H256)>,
            next_cursor: H256,
            next_num: u64,
        },
        MissingLocal {
            chunk: Vec<(u64, H256)>,
            missing_cursor: H256,
            missing_num: u64,
        },
        Invalid,
    }

    let mut p2p_cache: std::collections::HashMap<H256, BlockHeader> =
        std::collections::HashMap::new();
    let mut p2p_batches: usize = 0;
    const LOCAL_REHYDRATE_BATCH: usize = 4_096;
    const MAX_REBUILD_P2P_BATCHES: usize = 32;

    loop {
        if target.is_cancelled() || store.fcu_epoch() != target.target_fcu_epoch {
            return Ok(None);
        }

        // First drain any already-fetched P2P headers in memory before running a blocking DB batch.
        let mut p2p_hit = false;
        while let Some(header) = p2p_cache.remove(&cursor) {
            if header.number != expected_num {
                return Ok(None);
            }
            rebuilt.push((expected_num, cursor));
            cursor = header.parent_hash;
            p2p_hit = true;
            if expected_num == 0 {
                return Ok(None);
            }
            expected_num -= 1;
            if store
                .get_canonical_block_hash_sync(expected_num)?
                .is_some_and(|h| h == cursor)
            {
                return Ok(Some((rebuilt, expected_num)));
            }
        }
        if p2p_hit {
            continue;
        }

        // Walk up to `LOCAL_REHYDRATE_BATCH` locally stored headers on a blocking worker thread
        // (no Tokio worker starvation and no 65,536 cap on locally stored checkpoint headers).
        let store_clone = store.clone();
        let batch_cursor = cursor;
        let batch_num = expected_num;
        let outcome =
            tokio::task::spawn_blocking(move || -> Result<LocalBatchOutcome, SyncError> {
                let mut cur = batch_cursor;
                let mut num = batch_num;
                let mut chunk = Vec::with_capacity(LOCAL_REHYDRATE_BATCH.min(num as usize + 1));
                for _ in 0..LOCAL_REHYDRATE_BATCH {
                    if store_clone
                        .get_canonical_block_hash_sync(num)?
                        .is_some_and(|h| h == cur)
                    {
                        return Ok(LocalBatchOutcome::Anchored {
                            chunk,
                            anchor_height: num,
                        });
                    }
                    if num == 0 {
                        return Ok(LocalBatchOutcome::Invalid);
                    }
                    let header_opt = match store_clone.get_block_header_by_hash(cur)? {
                        Some(hdr) => Some(hdr),
                        None if stage_in_fullsync => store_clone
                            .get_fullsync_header_sync(num)?
                            .filter(|hdr| hdr.hash() == cur),
                        None => None,
                    };
                    let Some(header) = header_opt else {
                        return Ok(LocalBatchOutcome::MissingLocal {
                            chunk,
                            missing_cursor: cur,
                            missing_num: num,
                        });
                    };
                    if header.number != num {
                        return Ok(LocalBatchOutcome::Invalid);
                    }
                    chunk.push((num, cur));
                    cur = header.parent_hash;
                    num -= 1;
                }
                Ok(LocalBatchOutcome::Continue {
                    chunk,
                    next_cursor: cur,
                    next_num: num,
                })
            })
            .await
            .map_err(|e| {
                SyncError::Store(ethrex_storage::error::StoreError::Custom(e.to_string()))
            })??;

        match outcome {
            LocalBatchOutcome::Anchored {
                chunk,
                anchor_height,
            } => {
                rebuilt.extend(chunk);
                return Ok(Some((rebuilt, anchor_height)));
            }
            LocalBatchOutcome::Continue {
                chunk,
                next_cursor,
                next_num,
            } => {
                rebuilt.extend(chunk);
                cursor = next_cursor;
                expected_num = next_num;
            }
            LocalBatchOutcome::MissingLocal {
                chunk,
                missing_cursor,
                missing_num,
            } => {
                rebuilt.extend(chunk);
                cursor = missing_cursor;
                expected_num = missing_num;
                if let Some(pending) = store.get_pending_block(cursor).await? {
                    if pending.header.number != expected_num {
                        return Ok(None);
                    }
                    if stage_in_fullsync {
                        store
                            .add_fullsync_batch(vec![pending.header.clone()])
                            .await?;
                    } else {
                        store
                            .add_block_headers(vec![pending.header.clone()])
                            .await?;
                    }
                    rebuilt.push((expected_num, cursor));
                    cursor = pending.header.parent_hash;
                    if expected_num == 0 {
                        return Ok(None);
                    }
                    expected_num -= 1;
                    continue;
                }
                if p2p_batches >= MAX_REBUILD_P2P_BATCHES {
                    return Ok(None);
                }
                let Some(peer_handler) = peers.as_deref_mut() else {
                    return Ok(None);
                };
                p2p_batches += 1;
                match peer_handler
                    .request_block_headers_from_hash(cursor, BlockRequestOrder::NewToOld)
                    .await
                {
                    Ok(HeaderFetchOutcome::Headers(headers)) if !headers.is_empty() => {
                        if stage_in_fullsync {
                            // Uncommitted Full->Snap escalation preflight: persist ancestry
                            // headers into `FULLSYNC_HEADERS` (separate from `HEADERS` /
                            // `BLOCK_NUMBERS`) so deep recoveries make forward progress across
                            // retries while an aborted preflight leaves Full mode untouched.
                            store.add_fullsync_batch(headers.clone()).await?;
                        } else {
                            // Persist fetched headers immediately so reconstruction progress is
                            // preserved across retries.
                            store.add_block_headers(headers.clone()).await?;
                        }
                        for h in headers {
                            p2p_cache.insert(h.hash(), h);
                        }
                        if !p2p_cache.contains_key(&cursor) {
                            return Ok(None);
                        }
                    }
                    _ => return Ok(None),
                }
            }
            LocalBatchOutcome::Invalid => return Ok(None),
        }
    }
}

/// Computes in O(1) whether publishing `chain_desc` (newest -> oldest, contiguous parent-linked,
/// anchored at canonical `anchor_height`) would exceed the configured `--max-reorg-depth` ceiling
/// relative to the current canonical head.
#[allow(clippy::as_conversions, clippy::indexing_slicing)]
fn exceeds_max_reorg_depth(
    store: &Store,
    chain_desc: &[(u64, H256)],
    anchor_height: u64,
    max_reorg_depth: Option<u64>,
) -> Result<bool, SyncError> {
    let Some(limit) = max_reorg_depth else {
        return Ok(false);
    };
    let (_, current_head) = store.canonical_head_snapshot();
    // Fast path: if even `anchor_height` is within `limit` blocks of `current_head`, no DB lookup
    // is needed — the actual common ancestor is at least `anchor_height`.
    if current_head.number.saturating_sub(anchor_height) <= limit {
        return Ok(false);
    }
    // Otherwise we need `common_ancestor_height >= min_needed`. Because canonicality along a
    // contiguous parent-linked chain is prefix-closed (monotonic), `common_ancestor_height >=
    // min_needed` holds if and only if the entry at height `min_needed` is canonical.
    let min_needed = current_head.number.saturating_sub(limit);
    let candidate_hash = chain_desc.first().and_then(|&(tip_num, _)| {
        let offset = tip_num.checked_sub(min_needed)? as usize;
        if let Some(&(n, h)) = chain_desc.get(offset)
            && n == min_needed
        {
            Some(h)
        } else {
            // Defensive fallback for any non-contiguous slice: binary search descending heights.
            chain_desc
                .binary_search_by(|&(n, _)| min_needed.cmp(&n))
                .ok()
                .map(|idx| chain_desc[idx].1)
        }
    });
    let Some(hash_at_min_needed) = candidate_hash else {
        return Ok(true);
    };
    Ok(!store
        .get_canonical_block_hash_sync(min_needed)?
        .is_some_and(|h| h == hash_at_min_needed))
}

/// Proves OUTSIDE `Store::lock_fcu` that `pivot_header` belongs to the current target's ancestry
/// (never using `self.target_head` shortcuts, so a refreshed pivot above the current target is
/// rejected) and that `numbers_and_hashes` is a contiguous parent-linked chain, then acquires
/// `Store::lock_fcu` and revalidates `(fcu_epoch, approved_rev)`, active Snap mode, anchor
/// canonicality, and `max_reorg_depth` before publishing the pivot without advancing the Engine
/// API `fcu_epoch`.
///
/// Clears incompatible snap checkpoints ONLY on proven competing-branch supersession (revalidated
/// and serialized under `Store::lock_fcu`); preserves checkpoints on inconclusive checks.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn publish_snap_pivot_if_current(
    store: &Store,
    peers: Option<&mut PeerHandler>,
    target: &super::full::SyncTargetGuard,
    pivot_header: &BlockHeader,
    block: ethrex_common::types::Block,
    numbers_and_hashes: Vec<(u64, H256)>,
    prefix_verified: bool,
    prefix_tip: Option<(u64, H256)>,
    prefix_base_parent: Option<(u64, H256)>,
    max_reorg_depth: Option<u64>,
) -> Result<bool, SyncError> {
    Ok(publish_snap_pivot_if_current_with_callback(
        store,
        peers,
        target,
        pivot_header,
        block,
        numbers_and_hashes,
        prefix_verified,
        prefix_tip,
        prefix_base_parent,
        max_reorg_depth,
        None,
    )
    .await?
    .is_some())
}

#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)]
async fn publish_snap_pivot_if_current_with_callback(
    store: &Store,
    mut peers: Option<&mut PeerHandler>,
    target: &super::full::SyncTargetGuard,
    pivot_header: &BlockHeader,
    block: ethrex_common::types::Block,
    numbers_and_hashes: Vec<(u64, H256)>,
    prefix_verified: bool,
    prefix_tip: Option<(u64, H256)>,
    prefix_base_parent: Option<(u64, H256)>,
    max_reorg_depth: Option<u64>,
    on_commit_finished: Option<Box<dyn FnOnce(bool) + Send + 'static>>,
) -> Result<Option<u64>, SyncError> {
    // 1. Validate / rehydrate the contiguous parent-linked header chain OUTSIDE `Store::lock_fcu`
    //    (O(1) when incrementally verified; bounded `spawn_blocking` batches on checkpoint resume).
    let Some((verified_chain, anchor_height)) = ensure_contiguous_pivot_chain(
        store,
        peers.as_deref_mut(),
        target,
        pivot_header,
        numbers_and_hashes,
        prefix_verified,
        prefix_tip,
        prefix_base_parent,
        false,
    )
    .await?
    else {
        warn!(
            pivot_number = pivot_header.number,
            pivot_hash = %format!("{:#x}", pivot_header.hash()),
            "Skipping snap pivot publication: could not establish contiguous canonical header chain"
        );
        return Ok(None);
    };

    // 2. Prove candidate-specific ancestry OUTSIDE `Store::lock_fcu`, then acquire `fcu_lock`
    //    and revalidate `(fcu_epoch, rev)` in O(1).
    let (fcu_guard, approved_rev) = match target
        .acquire_fcu_for_snap_pivot(store, peers, pivot_header.hash(), pivot_header.number)
        .await?
    {
        super::full::SnapPivotLockOutcome::Approved(guard, rev) => (guard, rev),
        super::full::SnapPivotLockOutcome::CompetingBranch(_fcu_guard) => {
            info!(
                pivot_number = pivot_header.number,
                pivot_hash = %format!("{:#x}", pivot_header.hash()),
                expected_fcu_epoch = target.target_fcu_epoch,
                current_fcu_epoch = store.fcu_epoch(),
                "Skipping superseded snap pivot publication: competing target branch proven"
            );
            // Clear incompatible checkpoint WHILE holding `_fcu_guard` (serialized against
            // concurrent Engine API target registration and revalidated at the rejected rev).
            if store.fcu_epoch() == target.target_fcu_epoch && store.is_snap_sync_active() {
                store.clear_snap_state_locked(_fcu_guard).await?;
            }
            return Ok(None);
        }
        super::full::SnapPivotLockOutcome::Inconclusive => {
            info!(
                pivot_number = pivot_header.number,
                pivot_hash = %format!("{:#x}", pivot_header.hash()),
                expected_fcu_epoch = target.target_fcu_epoch,
                current_fcu_epoch = store.fcu_epoch(),
                "Deferring snap pivot publication: ancestry check inconclusive (preserving checkpoint)"
            );
            return Ok(None);
        }
    };
    if !store.is_snap_sync_active() || !target.is_explicit_fcu_under_fcu_lock(&fcu_guard) {
        info!(
            pivot_number = pivot_header.number,
            "Skipping snap pivot publication: snap sync is no longer active or target is not an explicit FCU"
        );
        return Ok(None);
    }
    // O(1) anchor check under `fcu_lock`: confirm the oldest entry's parent is still canonical
    // (or, for height 0, that the candidate matches the configured canonical genesis hash).
    let Some(&(oldest_num, oldest_hash)) = verified_chain.last() else {
        warn!("Skipping snap pivot publication: verified chain is empty");
        return Ok(None);
    };
    if oldest_num == 0 {
        if store.get_canonical_block_hash_sync(0)? != Some(oldest_hash) {
            warn!(
                candidate_genesis = %format!("{oldest_hash:#x}"),
                "Skipping snap pivot publication: height-0 candidate does not match canonical genesis"
            );
            return Ok(None);
        }
    } else {
        let anchor_parent = if oldest_hash == pivot_header.hash() {
            Some(pivot_header.parent_hash)
        } else {
            store
                .get_block_header_by_hash(oldest_hash)?
                .map(|h| h.parent_hash)
        };
        let anchor_canonical = anchor_parent.is_some_and(|parent| {
            store
                .get_canonical_block_hash_sync(oldest_num - 1)
                .ok()
                .flatten()
                == Some(parent)
        });
        if !anchor_canonical {
            warn!(
                oldest_num,
                "Skipping snap pivot publication: chain anchor is no longer canonical"
            );
            return Ok(None);
        }
    }
    // Revalidate configured `--max-reorg-depth` under `fcu_lock` before canonical publication.
    if exceeds_max_reorg_depth(store, &verified_chain, anchor_height, max_reorg_depth)? {
        warn!(
            pivot_number = pivot_header.number,
            anchor_height,
            max_reorg_depth,
            "Skipping snap pivot publication: branch exceeds configured max_reorg_depth"
        );
        if target.revalidate_exact_target_under_fcu_lock(
            store,
            &fcu_guard,
            approved_rev,
            pivot_header.hash(),
        ) {
            target.mark_reorg_rejected(approved_rev);
        }
        return Ok(None);
    }
    // Atomically persist the pivot block WITH its durable `STASHED_ACCEPTED` marker before
    // canonical publication: if the process crashes or publication fails before the atomic
    // `forkchoice_update_from_snap_locked_with_callback` commit (which deletes the marker
    // together with publishing the canonical pivot), shallow FCU will never canonicalize the
    // unexecuted pivot without execution.
    store.stash_accepted_block(block).await?;
    store
        .forkchoice_update_from_snap_locked_with_callback(
            fcu_guard,
            verified_chain,
            pivot_header.number,
            pivot_header.hash(),
            None,
            None,
            on_commit_finished,
        )
        .await?;
    Ok(Some(anchor_height))
}

/// Fetches a single block body via p2p into memory without mutating `BODIES`.
///
/// Only interrupts on cancellation or authoritative `fcu_epoch` advancement — NOT on compatible
/// descendant target revisions — deferring final revision/ancestry authorization to the locked
/// publication path (`publish_snap_pivot_if_current_with_callback`) so an advancing chain does
/// not abort Snap completion right before publication.
#[allow(clippy::arithmetic_side_effects)]
async fn fetch_single_block_body(
    header: &BlockHeader,
    mut peers: PeerHandler,
    store: &Store,
    target: Option<&super::full::SyncTargetGuard>,
) -> Result<BlockBody, SyncError> {
    const MAX_EMPTY_ATTEMPTS: usize = 16;
    let headers = [header.clone()];
    let mut empty_attempts = 0usize;
    loop {
        if let Some(t) = target
            && (t.is_cancelled() || store.fcu_epoch() != t.target_fcu_epoch)
        {
            return Err(SyncError::TargetSuperseded);
        }
        debug!("Requesting pivot block body");
        if let Some(mut block_bodies) = peers.request_block_bodies(&headers).await?
            && let Some(body) = block_bodies.drain(..).next()
        {
            return Ok(body);
        }
        empty_attempts += 1;
        if empty_attempts >= MAX_EMPTY_ATTEMPTS {
            return Err(SyncError::NoBlocks);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
pub async fn update_pivot(
    block_number: u64,
    block_timestamp: u64,
    peers: &mut PeerHandler,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<BlockHeader, SyncError> {
    /// Maximum number of full peer rotations before giving up. With rotation,
    /// each pass tries every eligible peer once; the budget scales naturally
    /// with network size. Between rotations we back off exponentially.
    const MAX_ROTATIONS: u64 = 5;
    const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
    const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

    // We multiply the estimation by 0.9 in order to account for missing slots (~9% in tesnets)
    let new_pivot_block_number = block_number
        + ((current_unix_time().saturating_sub(block_timestamp) / *SECONDS_PER_BLOCK) as f64
            * MISSING_SLOTS_PERCENTAGE) as u64;
    // Prefer the block `PIVOT_DISTANCE` below the consensus client's latest forkchoice
    // head as the new pivot. The estimate above assumes blocks were produced every slot
    // since the stale pivot; when they were not (a shadowfork forking off its parent
    // network hours after the pivot block, a long outage), it lands past our chain's head,
    // and the only peers that can answer it by number are ones following another chain
    // with the same history. Staying `PIVOT_DISTANCE` back keeps a reorg of the head from
    // taking the pivot with it.
    //
    // A pivot goes stale `SNAP_LIMIT` blocks after its own, so the new one is ahead of it
    // only while it trails the head by less than that. Halving `SNAP_LIMIT` keeps a
    // shortened window (devnet runs that force pivot moves) from rejecting every
    // refresh; at the default `SNAP_LIMIT` the distance stays `PIVOT_DISTANCE`.
    let pivot_distance = PIVOT_DISTANCE.min(*SNAP_LIMIT as u64 / 2);
    let fcu_head = peers
        .shared_sync_target
        .get()
        .map(|shared| shared.load().head)
        .unwrap_or_else(|| {
            peers
                .latest_fcu_head
                .try_lock()
                .map(|head| *head)
                .unwrap_or_default()
        });
    debug!(
        "Current pivot is stale (number: {}, timestamp: {}). New pivot: {}",
        block_number,
        block_timestamp,
        if fcu_head.is_zero() {
            format!("number {new_pivot_block_number}")
        } else {
            format!("{pivot_distance} blocks below forkchoice head {fcu_head:?}")
        }
    );

    let mut rotation_count: u64 = 0;
    // Track peers that already failed this rotation so we try every eligible
    // peer once before retrying any. When the rotation is exhausted, clear
    // and start a new one.
    let mut excluded_peers: Vec<H256> = Vec::new();
    let mut fcu_epoch_sub = block_sync_state.store.subscribe_fcu_epoch();
    let is_superseded = |state: &SnapBlockSyncState| -> bool {
        state.target.as_ref().is_some_and(|t| {
            t.is_cancelled()
                || state.store.fcu_epoch() != t.target_fcu_epoch
                || !state.store.is_snap_sync_active()
        })
    };

    loop {
        if is_superseded(block_sync_state) {
            return Err(SyncError::TargetSuperseded);
        }
        if rotation_count >= MAX_ROTATIONS {
            #[cfg(feature = "metrics")]
            ethrex_metrics::sync::METRICS_SYNC.inc_pivot_update("max_failures");
            diagnostics
                .write()
                .await
                .push_pivot_change(super::PivotChangeEvent {
                    timestamp: current_unix_time(),
                    old_pivot_number: block_number,
                    new_pivot_number: new_pivot_block_number,
                    outcome: "max_failures".to_string(),
                    failure_reason: Some(format!("Exhausted {MAX_ROTATIONS} full rotations")),
                });
            return Err(SyncError::PeerHandler(
                crate::peer_handler::PeerHandlerError::BlockHeaders,
            ));
        }

        // Exponential backoff: doubles each rotation, capped at MAX_RETRY_DELAY
        if rotation_count > 0 {
            let delay = INITIAL_RETRY_DELAY.saturating_mul(1 << rotation_count.min(4));
            let delay = delay.min(MAX_RETRY_DELAY);
            debug!(
                "update_pivot: backing off for {}s (rotation={rotation_count})",
                delay.as_secs()
            );
            let sleep_fut = tokio::time::sleep(delay);
            tokio::pin!(sleep_fut);
            let mut poll_tick = tokio::time::interval(Duration::from_millis(250));
            poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = &mut sleep_fut => break,
                    _ = fcu_epoch_sub.changed() => {
                        if is_superseded(block_sync_state) {
                            return Err(SyncError::TargetSuperseded);
                        }
                    }
                    _ = poll_tick.tick() => {
                        if is_superseded(block_sync_state) {
                            return Err(SyncError::TargetSuperseded);
                        }
                    }
                }
            }
        }

        // Re-resolve the latest compatible FCU head AFTER backoff so an advancing chain updates
        // pivot refresh targets dynamically without querying an obsolete head.
        let fcu_head = peers
            .shared_sync_target
            .get()
            .map(|shared| shared.load().head)
            .unwrap_or_else(|| {
                peers
                    .latest_fcu_head
                    .try_lock()
                    .map(|head| *head)
                    .unwrap_or(fcu_head)
            });

        // One permit per attempt: consumed by `get_block_header` below.
        let Some((peer_id, mut connection, permit)) = peers
            .peer_table
            .get_best_peer_excluding(SUPPORTED_ETH_CAPABILITIES.to_vec(), excluded_peers.clone())
            .await?
        else {
            // Distinguish "rotation exhausted" from "no peers currently eligible
            // (all at capacity)". Read-only probe — does not bump `requests`.
            let any_eligible = peers
                .peer_table
                .has_eligible_peer(SUPPORTED_ETH_CAPABILITIES.to_vec())
                .await?;

            if !any_eligible {
                debug!("update_pivot: no eligible peers available, waiting");
                #[cfg(feature = "metrics")]
                ethrex_metrics::sync::METRICS_SYNC.inc_pivot_update("no_peers");
                rotation_count = rotation_count.saturating_add(1);
                if block_sync_state
                    .target
                    .as_ref()
                    .is_some_and(|t| t.is_cancelled())
                {
                    return Err(SyncError::TargetSuperseded);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            } else if excluded_peers.is_empty() {
                // Peers exist but none match — shouldn't happen in practice
                debug!("update_pivot: peers exist but none selectable, retrying");
                rotation_count = rotation_count.saturating_add(1);
                if block_sync_state
                    .target
                    .as_ref()
                    .is_some_and(|t| t.is_cancelled())
                {
                    return Err(SyncError::TargetSuperseded);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            } else {
                // All non-excluded peers were already tried — rotation done
                debug!(
                    "update_pivot: rotation {rotation_count} complete ({} peers tried), starting next",
                    excluded_peers.len()
                );
                excluded_peers.clear();
                rotation_count = rotation_count.saturating_add(1);
            }
            continue;
        };

        let peer_score = peers.peer_table.get_score(peer_id).await?;
        let diag = peers.read_peer_diagnostics().await;
        let eligible_count = diag.iter().filter(|p| p.eligible).count();
        let total_count = diag.len();
        debug!(
            eligible_peers = eligible_count,
            total_peers = total_count,
            selected_peer = %peer_id,
            peer_score = peer_score,
            excluded_count = excluded_peers.len(),
            rotation = rotation_count,
            "update_pivot: attempting with peer"
        );
        if fcu_head.is_zero() {
            debug!(
                "Trying to update pivot to {new_pivot_block_number} with peer {peer_id} (score: {peer_score})"
            );
        } else {
            debug!(
                "Trying to update pivot to {pivot_distance} blocks below {fcu_head:?} with peer {peer_id} (score: {peer_score})"
            );
        }

        // One attempt per peer per rotation. A peer that fails is excluded for
        // this rotation and will be retried (with backoff) in the next one.
        let outcome = {
            let req = async {
                if fcu_head.is_zero() {
                    peers
                        .get_block_header(&mut connection, permit, new_pivot_block_number)
                        .await
                } else {
                    peers
                        .get_block_header_behind(&mut connection, permit, fcu_head, pivot_distance)
                        .await
                }
            };
            tokio::pin!(req);
            let mut poll_tick = tokio::time::interval(Duration::from_millis(250));
            poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    res = &mut req => break res,
                    _ = fcu_epoch_sub.changed() => {
                        if is_superseded(block_sync_state) {
                            return Err(SyncError::TargetSuperseded);
                        }
                    }
                    _ = poll_tick.tick() => {
                        if is_superseded(block_sync_state) {
                            return Err(SyncError::TargetSuperseded);
                        }
                    }
                }
            }
        };

        let current_pivot_hash = block_sync_state.block_hashes.last().copied();
        match outcome {
            Ok(Some(pivot))
                if pivot.number < block_number
                    || (pivot.number == block_number
                        && current_pivot_hash == Some(pivot.hash())) =>
            {
                // The returned pivot is behind or identical to the current stale pivot
                // (e.g. the CL is still catching up or has not moved past `pivot_distance`);
                // keep looking / back off across rotations rather than re-accepting the same
                // stale pivot without backoff.
                debug!(
                    "update_pivot: new pivot {} ({:#x}) does not advance past current pivot {block_number}",
                    pivot.number,
                    pivot.hash()
                );
                excluded_peers.push(peer_id);
            }
            Ok(Some(pivot)) => {
                // Download the full range `[block_number + 1 ..= pivot.number]` in chunks
                // (`request_block_headers` caps each call at `MAX_HEADER_CHUNK` and queries
                // multiple peers, so an incomplete or truncated range is NOT a fault of `peer_id`).
                let block_headers = if pivot.number == block_number {
                    vec![pivot.clone()]
                } else {
                    let mut collected: Vec<BlockHeader> = Vec::new();
                    let mut next_start = block_number.saturating_add(1);
                    let mut range_complete = false;
                    while next_start <= pivot.number {
                        if is_superseded(block_sync_state) {
                            return Err(SyncError::TargetSuperseded);
                        }
                        let chunk_res = {
                            let req = peers.request_block_headers(next_start, pivot.hash());
                            tokio::pin!(req);
                            let mut poll_tick = tokio::time::interval(Duration::from_millis(250));
                            poll_tick
                                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                            loop {
                                tokio::select! {
                                    res = &mut req => break res?,
                                    _ = fcu_epoch_sub.changed() => {
                                        if is_superseded(block_sync_state) {
                                            return Err(SyncError::TargetSuperseded);
                                        }
                                    }
                                    _ = poll_tick.tick() => {
                                        if is_superseded(block_sync_state) {
                                            return Err(SyncError::TargetSuperseded);
                                        }
                                    }
                                }
                            }
                        };
                        let Some(mut chunk) = chunk_res else {
                            break;
                        };
                        let Some(first) = chunk.first() else {
                            break;
                        };
                        if first.number != next_start {
                            break;
                        }
                        if let Some(prev) = collected.last()
                            && first.parent_hash != prev.hash()
                        {
                            break;
                        }
                        if let Some(pivot_pos) = chunk
                            .iter()
                            .position(|h| h.number == pivot.number && h.hash() == pivot.hash())
                        {
                            chunk.truncate(pivot_pos + 1);
                            collected.extend(chunk);
                            range_complete = true;
                            break;
                        }
                        let Some(last_num) = chunk.last().map(|h| h.number) else {
                            break;
                        };
                        if last_num < next_start {
                            break;
                        }
                        collected.extend(chunk);
                        next_start = last_num.saturating_add(1);
                    }
                    if !range_complete {
                        warn!(
                            pivot_number = pivot.number,
                            pivot_hash = %format!("{:#x}", pivot.hash()),
                            collected_len = collected.len(),
                            "update_pivot: multi-peer range download did not reach pivot; trying another peer without penalizing pivot peer"
                        );
                        excluded_peers.push(peer_id);
                        continue;
                    }
                    collected
                };
                match block_sync_state
                    .validate_and_append_pivot_headers(peers, &pivot, block_headers)
                    .await?
                {
                    PivotAppendOutcome::Accepted => {}
                    PivotAppendOutcome::InvalidRange => {
                        warn!(
                            pivot_number = pivot.number,
                            pivot_hash = %format!("{:#x}", pivot.hash()),
                            "update_pivot: multi-peer pivot range failed continuity validation; trying another peer without penalizing pivot peer"
                        );
                        excluded_peers.push(peer_id);
                        continue;
                    }
                    PivotAppendOutcome::InconclusiveAncestry => {
                        warn!(
                            pivot_number = pivot.number,
                            pivot_hash = %format!("{:#x}", pivot.hash()),
                            "update_pivot: bridge ancestry lookup was inconclusive; trying another peer without penalizing pivot peer"
                        );
                        excluded_peers.push(peer_id);
                        continue;
                    }
                    PivotAppendOutcome::PolicyOrTargetRejected => {
                        warn!(
                            pivot_number = pivot.number,
                            pivot_hash = %format!("{:#x}", pivot.hash()),
                            "update_pivot: refreshed pivot rejected by target supersession or max_reorg_depth; aborting Snap cycle without penalizing peer"
                        );
                        return Err(SyncError::TargetSuperseded);
                    }
                }
                peers.peer_table.record_success(peer_id)?;
                #[cfg(feature = "metrics")]
                ethrex_metrics::sync::METRICS_SYNC.inc_pivot_update("success");
                info!("Snap sync pivot updated to block {}", pivot.number);
                {
                    let mut diag = diagnostics.write().await;
                    diag.push_pivot_change(super::PivotChangeEvent {
                        timestamp: current_unix_time(),
                        old_pivot_number: block_number,
                        new_pivot_number: pivot.number,
                        outcome: "success".to_string(),
                        failure_reason: None,
                    });
                    diag.pivot_block_number = Some(pivot.number);
                    diag.pivot_timestamp = Some(pivot.timestamp);
                    let pivot_age = current_unix_time().saturating_sub(pivot.timestamp);
                    diag.pivot_age_seconds = Some(pivot_age);
                    METRICS
                        .pivot_timestamp
                        .store(pivot.timestamp, std::sync::atomic::Ordering::Relaxed);
                }
                *METRICS.sync_head_hash.lock().await = pivot.hash();
                return Ok(pivot);
            }
            Ok(None) => {
                peers.peer_table.record_failure(peer_id)?;
                let peer_score = peers.peer_table.get_score(peer_id).await?;
                debug!(
                    "update_pivot: peer {peer_id} returned None (score: {peer_score}), excluding for this rotation"
                );
                #[cfg(feature = "metrics")]
                ethrex_metrics::sync::METRICS_SYNC.inc_pivot_update("peer_none");
                excluded_peers.push(peer_id);
            }
            Err(e) if e.is_recoverable() => {
                peers.peer_table.record_failure(peer_id)?;
                debug!("update_pivot: peer {peer_id} failed with {e}, excluding for this rotation");
                #[cfg(feature = "metrics")]
                ethrex_metrics::sync::METRICS_SYNC.inc_pivot_update("peer_error");
                excluded_peers.push(peer_id);
            }
            Err(e) => {
                // Non-recoverable error (e.g., dead peer table actor,
                // storage full) — surface it.
                return Err(SyncError::PeerHandler(e));
            }
        }
    }
}

pub fn block_is_stale(block_header: &BlockHeader) -> bool {
    let threshold = calculate_staleness_timestamp(block_header.timestamp);
    let now = current_unix_time();
    let is_stale = threshold < now;
    if is_stale {
        let pivot_age = now.saturating_sub(block_header.timestamp);
        let staleness_limit = staleness_window();
        debug!(
            pivot_number = block_header.number,
            pivot_timestamp = block_header.timestamp,
            pivot_age_seconds = pivot_age,
            staleness_threshold_seconds = staleness_limit,
            "Pivot block detected as stale"
        );
    }
    is_stale
}

#[allow(clippy::arithmetic_side_effects)]
pub fn calculate_staleness_timestamp(timestamp: u64) -> u64 {
    timestamp + staleness_window()
}

/// How long a pivot stays servable: peers hold state for roughly `SNAP_LIMIT`
/// blocks, which is that many block times.
///
/// The staleness check and the figure reported in diagnostics have to come from
/// here and not be spelled out twice, or they drift apart the moment the block
/// time is not the mainnet 12s.
#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
fn staleness_window() -> u64 {
    (*SNAP_LIMIT as u64) * *SECONDS_PER_BLOCK
}

/// Wait briefly for a peer that speaks snap/2, and report whether one arrived.
///
/// The sync starts within a couple of seconds of the node coming up, while
/// discovery has typically not produced a single completed handshake yet.
/// Sampling peer capabilities once at that moment answers "no peer speaks
/// snap/2" for a node whose peers all do, and the whole sync then runs on
/// snap/1 — which looks like a working sync, just not the one that was asked
/// for. Wait for the answer to mean something.
///
/// A post-Amsterdam network is expected to have snap/2 peers, so reaching the
/// deadline is the unusual case and snap/1 is the fallback.
async fn wait_for_snap2_peer(peers: &PeerHandler) -> bool {
    const DEADLINE: Duration = Duration::from_secs(30);
    const POLL: Duration = Duration::from_millis(500);

    let start = SystemTime::now();
    loop {
        if snap2_peer_available(peers).await {
            return true;
        }
        if start.elapsed().is_ok_and(|elapsed| elapsed >= DEADLINE) {
            warn!(
                "No snap/2 peer after {}s; falling back to snap/1 trie healing",
                DEADLINE.as_secs()
            );
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Whether any connected peer negotiated snap/2 and can serve block access lists.
async fn snap2_peer_available(peers: &PeerHandler) -> bool {
    peers
        .peer_table
        .peer_count_by_capabilities(vec![Capability::snap(2)])
        .await
        .map(|n| n > 0)
        .unwrap_or(false)
}

#[allow(clippy::expect_used)]
pub async fn validate_state_root(store: Store, state_root: H256) -> bool {
    info!("Starting validate_state_root");
    let validated = tokio::task::spawn_blocking(move || {
        store
            .open_locked_state_trie(state_root)
            .expect("couldn't open trie")
            .validate()
    })
    .await
    .expect("We should be able to create threads");

    if validated.is_ok() {
        info!("Successfully validated tree, {state_root} found");
    } else {
        error!("We have failed the validation of the state tree");
        std::process::exit(1);
    }
    validated.is_ok()
}

#[allow(clippy::expect_used)]
pub async fn validate_storage_root(store: Store, state_root: H256) -> bool {
    info!("Starting validate_storage_root");
    let is_valid = tokio::task::spawn_blocking(move || {
        store
            .iter_accounts(state_root)
            .expect("couldn't iterate accounts")
            .par_bridge()
            .try_for_each(|(hashed_address, account_state)| {
                let store_clone = store.clone();
                store_clone
                    .open_locked_storage_trie(
                        hashed_address,
                        state_root,
                        account_state.storage_root,
                    )
                    .expect("couldn't open storage trie")
                    .validate()
            })
    })
    .await
    .expect("We should be able to create threads");
    info!("Finished validate_storage_root");
    if is_valid.is_err() {
        std::process::exit(1);
    }
    is_valid.is_ok()
}

#[allow(clippy::expect_used)]
pub fn validate_bytecodes(store: Store, state_root: H256) -> bool {
    info!("Starting validate_bytecodes");
    let mut is_valid = true;
    for (account_hash, account_state) in store
        .iter_accounts(state_root)
        .expect("we couldn't iterate over accounts")
    {
        if account_state.code_hash != *EMPTY_KECCAK_HASH
            && !store
                .get_account_code(account_state.code_hash)
                .is_ok_and(|code| code.is_some())
        {
            error!(
                "Missing code hash {:x} for account {:x}",
                account_state.code_hash, account_hash
            );
            is_valid = false
        }
    }
    if !is_valid {
        std::process::exit(1);
    }
    is_valid
}

// ============================================================================
// Account and Storage Insertion (non-rocksdb)
// ============================================================================

#[cfg(not(feature = "rocksdb"))]
type StorageRoots = (H256, H256, Vec<(ethrex_trie::Nibbles, Vec<u8>)>);

#[cfg(not(feature = "rocksdb"))]
fn compute_storage_roots(
    store: Store,
    account_hash: H256,
    key_value_pairs: &[(H256, U256)],
) -> Result<StorageRoots, SyncError> {
    use ethrex_trie::{Nibbles, Node};

    let storage_trie = store.open_direct_storage_trie(account_hash, *EMPTY_TRIE_HASH)?;
    let trie_hash = match storage_trie.db().get(Nibbles::default())? {
        Some(noderlp) => Node::decode(&noderlp)?
            .compute_hash(&ethrex_crypto::NativeCrypto)
            .finalize(&ethrex_crypto::NativeCrypto),
        None => *EMPTY_TRIE_HASH,
    };
    let mut storage_trie = store.open_direct_storage_trie(account_hash, trie_hash)?;

    for (hashed_key, value) in key_value_pairs {
        if let Err(err) = storage_trie.insert(hashed_key.0.to_vec(), value.encode_to_vec()) {
            warn!(
                "Failed to insert hashed key {hashed_key:?} in account hash: {account_hash:?}, err={err:?}"
            );
        };
        METRICS.storage_leaves_inserted.inc();
    }

    let (storage_root, changes) =
        storage_trie.collect_changes_since_last_hash(&ethrex_crypto::NativeCrypto);

    Ok((account_hash, storage_root, changes))
}

/// Read the downloaded account leaves and collect what the storage and bytecode
/// downloads need from them: every code hash, and the served storage root of
/// every contract account. See the rocksdb [`scan_accounts`] for why the
/// account trie is not built here.
#[cfg(not(feature = "rocksdb"))]
async fn scan_accounts(
    storage_accounts: &mut AccountStorageRoots,
    account_state_snapshots_dir: &Path,
    _: &Path,
    code_hash_collector: &mut CodeHashCollector,
) -> Result<BTreeSet<H256>, SyncError> {
    let snapshot_files = async_fs::read_dir_paths(account_state_snapshots_dir).await?;
    for snapshot_path in snapshot_files {
        debug!("Reading account file from {snapshot_path:?}");
        let snapshot_contents = async_fs::read_file(&snapshot_path).await?;
        let account_states_snapshot: Vec<(H256, AccountState)> =
            RLPDecode::decode(&snapshot_contents)
                .map_err(|_| SyncError::SnapshotDecodeError(snapshot_path.clone()))?;

        storage_accounts.accounts_with_storage_root.extend(
            account_states_snapshot.iter().filter_map(|(hash, state)| {
                (state.storage_root != *EMPTY_TRIE_HASH)
                    .then_some((*hash, (Some(state.storage_root), Vec::new())))
            }),
        );

        let code_hashes_from_snapshot: Vec<H256> = account_states_snapshot
            .iter()
            .filter_map(|(_, state)| {
                (state.code_hash != *EMPTY_KECCAK_HASH).then_some(state.code_hash)
            })
            .collect();

        code_hash_collector.extend(code_hashes_from_snapshot);
        code_hash_collector.flush_if_needed().await?;
    }
    Ok(BTreeSet::from_iter(
        storage_accounts.accounts_with_storage_root.keys().copied(),
    ))
}

/// Build the account trie from the downloaded leaves, writing each contract
/// account's reconstructed storage root in place of the served one. See the
/// rocksdb [`insert_accounts`] for why the served roots cannot be used.
#[cfg(not(feature = "rocksdb"))]
async fn insert_accounts(
    store: Store,
    storage_roots: &BTreeMap<H256, H256>,
    account_state_snapshots_dir: &Path,
    _: &Path,
) -> Result<H256, SyncError> {
    let mut computed_state_root = *EMPTY_TRIE_HASH;
    let snapshot_files = async_fs::read_dir_paths(account_state_snapshots_dir).await?;
    for snapshot_path in snapshot_files {
        let snapshot_contents = async_fs::read_file(&snapshot_path).await?;
        let account_states_snapshot: Vec<(H256, AccountState)> =
            RLPDecode::decode(&snapshot_contents)
                .map_err(|_| SyncError::SnapshotDecodeError(snapshot_path.clone()))?;

        info!("Inserting accounts into the state trie");

        let store_clone = store.clone();
        let storage_roots = storage_roots.clone();
        let current_state_root: Result<H256, SyncError> =
            tokio::task::spawn_blocking(move || -> Result<H256, SyncError> {
                let mut trie = store_clone.open_direct_state_trie(computed_state_root)?;

                for (account_hash, mut account) in account_states_snapshot {
                    if let Some(root) = storage_roots.get(&account_hash) {
                        account.storage_root = *root;
                    }
                    trie.insert(account_hash.0.to_vec(), account.encode_to_vec())?;
                }
                info!("Comitting to disk");
                let current_state_root = trie.hash(&ethrex_crypto::NativeCrypto)?;
                Ok(current_state_root)
            })
            .await?;

        computed_state_root = current_state_root?;
    }
    async_fs::remove_dir_all(account_state_snapshots_dir).await?;
    info!("computed_state_root {computed_state_root}");
    Ok(computed_state_root)
}

/// Build every account's storage trie from the downloaded slots and return the
/// root each one hashes to. See the rocksdb [`insert_storages`] for why the
/// roots are returned rather than discarded.
#[cfg(not(feature = "rocksdb"))]
async fn insert_storages(
    store: Store,
    _: BTreeSet<H256>,
    account_storages_snapshots_dir: &Path,
    _: &Path,
) -> Result<BTreeMap<H256, H256>, SyncError> {
    use crate::utils::AccountsWithStorage;
    use rayon::iter::IntoParallelIterator;

    let mut storage_roots: BTreeMap<H256, H256> = BTreeMap::new();
    let snapshot_files = async_fs::read_dir_paths(account_storages_snapshots_dir).await?;
    for snapshot_path in snapshot_files {
        info!("Reading account storage file from {snapshot_path:?}");

        let snapshot_contents = async_fs::read_file(&snapshot_path).await?;

        #[expect(clippy::type_complexity)]
        let account_storages_snapshot: Vec<AccountsWithStorage> =
            RLPDecode::decode(&snapshot_contents)
                .map(|all_accounts: Vec<(Vec<H256>, Vec<(H256, U256)>)>| {
                    all_accounts
                        .into_iter()
                        .map(|(accounts, storages)| AccountsWithStorage { accounts, storages })
                        .collect()
                })
                .map_err(|_| SyncError::SnapshotDecodeError(snapshot_path.clone()))?;

        let store_clone = store.clone();
        info!("Starting compute of account_storages_snapshot");
        let storage_trie_node_changes = tokio::task::spawn_blocking(move || {
            let store: Store = store_clone;

            account_storages_snapshot
                .into_par_iter()
                .flat_map(|account_storages| {
                    let storages: Arc<[_]> = account_storages.storages.into();
                    account_storages
                        .accounts
                        .into_par_iter()
                        // FIXME: we probably want to make storages an Arc
                        .map(move |account| (account, storages.clone()))
                })
                .map(|(account, storages)| compute_storage_roots(store.clone(), account, &storages))
                .collect::<Result<Vec<_>, SyncError>>()
        })
        .await??;
        info!("Writing to db");

        // Accounts can be split across snapshot files and `compute_storage_roots`
        // resumes from what is already on disk, so the last root computed for an
        // account is the one covering all of its slots.
        let mut node_changes = Vec::with_capacity(storage_trie_node_changes.len());
        for (account_hash, storage_root, changes) in storage_trie_node_changes {
            storage_roots.insert(account_hash, storage_root);
            node_changes.push((account_hash, changes));
        }

        store.write_storage_trie_nodes_batch(node_changes).await?;
    }

    async_fs::remove_dir_all(account_storages_snapshots_dir).await?;

    Ok(storage_roots)
}

// ============================================================================
// Account and Storage Insertion (rocksdb)
// ============================================================================

/// Ingest the downloaded account leaves into the temp DB and collect what the
/// storage and bytecode downloads need from them: every code hash, and the
/// served storage root of every contract account.
///
/// The account trie is not built here. It is built by [`insert_accounts`] once
/// the storage tries exist, so each leaf can carry the root its storage
/// actually hashes to rather than the one served with it.
#[cfg(feature = "rocksdb")]
async fn scan_accounts(
    storage_accounts: &mut AccountStorageRoots,
    account_state_snapshots_dir: &Path,
    datadir: &Path,
    code_hash_collector: &mut CodeHashCollector,
) -> Result<BTreeSet<H256>, SyncError> {
    use crate::utils::get_rocksdb_temp_accounts_dir;

    let mut db_options = rocksdb::Options::default();
    db_options.create_if_missing(true);
    let db = rocksdb::DB::open(&db_options, get_rocksdb_temp_accounts_dir(datadir))
        .map_err(|e| SyncError::AccountTempDBDirNotFound(e.to_string()))?;
    let file_paths: Vec<PathBuf> = async_fs::read_dir_paths(account_state_snapshots_dir).await?;
    // Move SST files into the temp DB instead of copying them. The snapshot dir
    // and the temp DB live under the same datadir, so rename succeeds and we
    // avoid keeping two on-disk copies of the leaf data during ingest.
    let mut ingest_opts = rocksdb::IngestExternalFileOptions::default();
    ingest_opts.set_move_files(true);
    db.ingest_external_file_opts(&ingest_opts, file_paths)
        .map_err(|err| SyncError::RocksDBError(err.into_string()))?;

    for account in db.full_iterator(rocksdb::IteratorMode::Start) {
        let (account_hash, encoded) =
            account.map_err(|err| SyncError::RocksDBError(err.into_string()))?;
        let account_state = AccountState::decode(&encoded).map_err(SyncError::Rlp)?;
        if account_state.code_hash != *EMPTY_KECCAK_HASH {
            code_hash_collector.add(account_state.code_hash);
            code_hash_collector.flush_if_needed().await?;
        }
        if account_state.storage_root != *EMPTY_TRIE_HASH {
            storage_accounts.accounts_with_storage_root.insert(
                H256::from_slice(&account_hash),
                (Some(account_state.storage_root), Vec::new()),
            );
        }
    }

    drop(db); // close db before it is reopened for the trie build

    async_fs::remove_dir_all(account_state_snapshots_dir).await?;

    Ok(BTreeSet::from_iter(
        storage_accounts.accounts_with_storage_root.keys().copied(),
    ))
}

/// Build the account trie from the ingested leaves, writing each contract
/// account's reconstructed storage root in place of the served one.
///
/// The served roots come from whichever pivot was current when that account's
/// range was answered, so they disagree with the slots on disk as soon as the
/// pivot moves. `storage_roots` holds what each storage trie actually hashes
/// to; accounts absent from it hold no storage and are written through
/// unchanged.
#[cfg(feature = "rocksdb")]
#[allow(clippy::expect_used)]
async fn insert_accounts(
    store: Store,
    storage_roots: &BTreeMap<H256, H256>,
    _: &Path,
    datadir: &Path,
) -> Result<H256, SyncError> {
    use crate::utils::get_rocksdb_temp_accounts_dir;
    use ethrex_trie::trie_sorted::trie_from_sorted_accounts_wrap;

    let trie = store.open_direct_state_trie(*EMPTY_TRIE_HASH)?;
    let mut db_options = rocksdb::Options::default();
    db_options.create_if_missing(true);
    let db = rocksdb::DB::open(&db_options, get_rocksdb_temp_accounts_dir(datadir))
        .map_err(|e| SyncError::AccountTempDBDirNotFound(e.to_string()))?;

    let iter = db.full_iterator(rocksdb::IteratorMode::Start);
    let computed_state_root = trie_from_sorted_accounts_wrap(
        trie.db(),
        &mut iter
            .map(|k| k.expect("We shouldn't have a rocksdb error here")) // TODO: remove unwrap
            .map(|(k, v)| {
                METRICS
                    .account_tries_inserted
                    .fetch_add(1, Ordering::Relaxed);
                let account_hash = H256::from_slice(&k);
                match storage_roots.get(&account_hash) {
                    Some(root) => {
                        let mut account_state =
                            AccountState::decode(&v).expect("We should have accounts here");
                        account_state.storage_root = *root;
                        (account_hash, account_state.encode_to_vec())
                    }
                    None => (account_hash, v.to_vec()),
                }
            }),
    )
    .map_err(SyncError::TrieGenerationError)?;

    drop(db); // close db before removing directory

    async_fs::remove_dir_all(&get_rocksdb_temp_accounts_dir(datadir)).await?;

    Ok(computed_state_root)
}

/// Build every account's storage trie from the downloaded slots and return the
/// root each one hashes to.
///
/// The roots are what the account leaves are written with
/// (see [`insert_accounts`]): the served roots come from a spread of pivots and
/// only the reconstructed ones are consistent with the slots actually held.
#[cfg(feature = "rocksdb")]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::expect_used
)]
async fn insert_storages(
    store: Store,
    accounts_with_storage: BTreeSet<H256>,
    account_storages_snapshots_dir: &Path,
    datadir: &Path,
) -> Result<BTreeMap<H256, H256>, SyncError> {
    use crate::utils::get_rocksdb_temp_storage_dir;
    use crossbeam::channel::{bounded, unbounded};
    use ethrex_trie::{
        Nibbles, Node, ThreadPool,
        trie_sorted::{
            BUFFER_COUNT, SIZE_TO_WRITE_DB, TrieGenerationError, trie_from_sorted_accounts,
        },
    };
    use std::thread::scope;

    struct RocksDBIterator<'a> {
        iter: rocksdb::DBRawIterator<'a>,
        limit: H256,
    }

    impl<'a> Iterator for RocksDBIterator<'a> {
        type Item = (H256, Vec<u8>);

        #[allow(clippy::indexing_slicing)]
        fn next(&mut self) -> Option<Self::Item> {
            if !self.iter.valid() {
                return None;
            }
            let return_value = {
                let key = self.iter.key();
                let value = self.iter.value();
                match (key, value) {
                    (Some(key), Some(value)) => {
                        let hash = H256::from_slice(&key[0..32]);
                        let key = H256::from_slice(&key[32..]);
                        let value = value.to_vec();
                        if hash != self.limit {
                            None
                        } else {
                            Some((key, value))
                        }
                    }
                    _ => None,
                }
            };
            self.iter.next();
            return_value
        }
    }

    let mut db_options = rocksdb::Options::default();
    db_options.create_if_missing(true);
    let db = rocksdb::DB::open(&db_options, get_rocksdb_temp_storage_dir(datadir))
        .map_err(|err: rocksdb::Error| SyncError::RocksDBError(err.into_string()))?;
    let file_paths: Vec<PathBuf> = async_fs::read_dir_paths(account_storages_snapshots_dir).await?;
    // Move SST files into the temp DB instead of copying them. The snapshot dir
    // and the temp DB live under the same datadir, so rename succeeds and we
    // avoid keeping two on-disk copies of the leaf data during ingest.
    let mut ingest_opts = rocksdb::IngestExternalFileOptions::default();
    ingest_opts.set_move_files(true);
    db.ingest_external_file_opts(&ingest_opts, file_paths)
        .map_err(|err| SyncError::RocksDBError(err.into_string()))?;
    let snapshot = db.snapshot();

    let account_with_storage_and_tries = accounts_with_storage
        .into_iter()
        .map(|account_hash| {
            (
                account_hash,
                store
                    .open_direct_storage_trie(account_hash, *EMPTY_TRIE_HASH)
                    .expect("Should be able to open trie"),
            )
        })
        .collect::<Vec<(H256, Trie)>>();

    let (sender, receiver) = unbounded::<(H256, Result<H256, TrieGenerationError>)>();
    let mut storage_roots: BTreeMap<H256, H256> = BTreeMap::new();
    let mut failed: Vec<(H256, TrieGenerationError)> = Vec::new();
    let mut counter = 0;
    let thread_count = std::thread::available_parallelism()
        .map(|num| num.into())
        .unwrap_or(8);

    let (buffer_sender, buffer_receiver) = bounded::<Vec<(Nibbles, Node)>>(BUFFER_COUNT as usize);
    for _ in 0..BUFFER_COUNT {
        let _ = buffer_sender.send(Vec::with_capacity(SIZE_TO_WRITE_DB as usize));
    }

    scope(|scope| {
        let pool: Arc<ThreadPool<'_>> = Arc::new(ThreadPool::new(thread_count, scope));
        for (account_hash, trie) in account_with_storage_and_tries.iter() {
            let sender = sender.clone();
            let buffer_sender = buffer_sender.clone();
            let buffer_receiver = buffer_receiver.clone();
            if counter >= thread_count - 1 {
                if let Ok((account_hash, result)) = receiver.recv() {
                    match result {
                        Ok(root) => {
                            storage_roots.insert(account_hash, root);
                        }
                        Err(err) => failed.push((account_hash, err)),
                    }
                }
                counter -= 1;
            }
            counter += 1;
            let pool_clone = pool.clone();
            let mut iter = snapshot.raw_iterator();
            let task = Box::new(move || {
                let mut buffer: [u8; 64] = [0_u8; 64];
                buffer[..32].copy_from_slice(&account_hash.0);
                iter.seek(buffer);
                let iter = RocksDBIterator {
                    iter,
                    limit: *account_hash,
                };

                let result = trie_from_sorted_accounts(
                    trie.db(),
                    &mut iter.inspect(|_| METRICS.storage_leaves_inserted.inc()),
                    pool_clone,
                    buffer_sender,
                    buffer_receiver,
                )
                .inspect_err(|err: &TrieGenerationError| {
                    error!(
                        "we found an error while inserting the storage trie for the account {account_hash:x}, err {err}"
                    );
                });
                let _ = sender.send((*account_hash, result));
            });
            pool.execute(task);
        }
    });

    // Drain the roots produced after the last backpressure wait. Every task has
    // finished by now, so nothing is still in flight.
    for (account_hash, result) in receiver.try_iter() {
        match result {
            Ok(root) => {
                storage_roots.insert(account_hash, root);
            }
            Err(err) => failed.push((account_hash, err)),
        }
    }
    if let Some((account_hash, err)) = failed.pop() {
        error!(
            "storage trie generation failed for {} accounts, first: {account_hash:x}",
            failed.len() + 1
        );
        return Err(SyncError::TrieGenerationError(err));
    }

    // close db before removing directory
    drop(snapshot);
    drop(db);

    async_fs::remove_dir_all(account_storages_snapshots_dir).await?;
    async_fs::remove_dir_all(&get_rocksdb_temp_storage_dir(datadir)).await?;

    Ok(storage_roots)
}

#[cfg(test)]
mod block_sync_state_tests {
    use super::*;
    use ethrex_storage::EngineType;

    // A crash between writing the header-download checkpoint and the headers
    // themselves leaves a checkpoint pointing at an unknown header. Resuming
    // from it must fall back to the canonical head instead of failing with
    // the same recoverable error on every retry, forever.
    #[tokio::test]
    async fn dangling_header_checkpoint_falls_back_to_canonical_head() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let dangling = H256::random();
        store
            .set_header_download_checkpoint(dangling)
            .await
            .expect("write checkpoint");
        let state = SnapBlockSyncState::new(store.clone());
        let head = state.get_current_head().await.expect("resume head");
        let canonical = store
            .get_latest_canonical_block_hash()
            .await
            .expect("read canonical")
            .expect("canonical head");
        assert_eq!(
            head, canonical,
            "resume returned a checkpoint whose header was never stored"
        );
    }

    #[tokio::test]
    async fn valid_header_checkpoint_is_resumed() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let header = BlockHeader::default();
        let hash = header.hash();
        store
            .add_block_headers(vec![header])
            .await
            .expect("store header");
        store
            .set_header_download_checkpoint(hash)
            .await
            .expect("write checkpoint");
        let state = SnapBlockSyncState::new(store.clone());
        assert_eq!(state.get_current_head().await.expect("resume head"), hash);
    }
}

#[cfg(test)]
#[path = "snap_sync_soundness_tests.rs"]
mod snap_sync_soundness_tests;
