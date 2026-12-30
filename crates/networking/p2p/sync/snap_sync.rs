//! Snap sync implementation
//!
//! This module contains the logic for snap synchronization mode where state is
//! fetched via snap p2p requests while blocks and receipts are fetched in parallel.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ethrex_blockchain::Blockchain;
use ethrex_common::types::{AccountState, Block, BlockBody, BlockHeader};
use ethrex_common::{
    H256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
};
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, error::StoreError, store::ValidatedCanonicalChain};
use rayon::iter::{IntoParallelIterator, ParallelBridge, ParallelIterator};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, error, info, warn};

use crate::metrics::{CurrentStepValue, METRICS};
use crate::peer_handler::{
    BlockRequestOrder, HEADER_LINK_PATIENCE, HeaderFetchOutcome, HeaderLoads, HeaderSlot,
    PeerHandler, PeerHandlerError,
};
use crate::peer_table::PeerTableServerProtocol as _;
use crate::rlpx::p2p::{Capability, SUPPORTED_ETH_CAPABILITIES};
use crate::snap::stall_probe::Wait;
use crate::snap::{
    async_fs,
    client::{
        download_account_ranges, download_account_ranges_to_flat_staging,
        stream_storage_ranges_with_options,
    },
    constants::{
        ACCOUNT_RANGE_CHUNK_COUNT, MAX_HEADER_FETCH_ATTEMPTS,
        MAX_PENDING_ACCOUNTS_FOR_HEALING_FALLBACK, MAX_STORAGE_RANGE_REQUEST_ATTEMPTS,
        MIN_FULL_BLOCKS, MISSING_SLOTS_PERCENTAGE, PIVOT_DISTANCE, SECONDS_PER_BLOCK, SNAP_LIMIT,
    },
    telemetry::{SNAP_TELEMETRY, SnapTelemetrySnapshot},
};
use crate::sync::backfill::reconcile_frontier;
use crate::sync::bal_healing::advance_state_via_bals;
use crate::sync::code_collector::{CodeHashCollector, download_required_codes_stream};
use crate::sync::flat_healing::{
    FlatHealingTimings, FlatStorageHealOutcome, clear_escalated_storage_accounts,
    compute_storage_prep_concurrency, heal_flat_state_wrap, heal_flat_storage,
    partition_healed_storage_for_bulk_redownload,
};
use crate::sync::flat_staging::{
    ACCOUNT_HASH_CACHE_DEPTH, FLAT_STAGING_DIR_NAME, ReconciledFlatBytecodes, SHARD_COUNT,
    SnapFlatStaging, StreamingV6BulkCoordinator, VerifiedCodeSet, log_staging_summary, own_threads,
};
use crate::sync::healing::{heal_state_trie_wrap_with_barrier, heal_storage_trie_with_barrier};
use crate::sync::snap2::{
    DownloadCursor, FlatState, download_state,
    generate::{reconstruct_and_stage_ethrexdb_pivot, reconstruct_and_verify_staged_pivot},
};
use crate::sync::storage_ingest::{
    CleanEmptyScope, EarlyFlatStoragePipeline, ParallelFlatAccountWriters, PendingHistoryBridge,
    StagingPendingStorageCursor, StateHealStorageOverlap, StorageRangeDeferralMode,
    stream_storage_ranges_flat, stream_storage_ranges_flat_with_cursor_and_history,
};
use crate::utils::{
    current_unix_time, get_account_state_snapshots_dir, get_account_storages_snapshots_dir,
    get_code_hashes_snapshots_dir,
};

use super::{
    AccountStorageRoots, SnapVersion, SyncError, snap_cycle_barrier, snap_storage_response_budget,
    wait_for_snap_cycle_barrier,
};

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
    /// Shared with the background bytecode download, which starts before the header chain reached
    /// the consensus anchor.
    pub(crate) speculative_codes: Arc<super::code_collector::SpeculativeCodeStats>,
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
    /// The snap protocol version this sync uses for state (`--snap-version`).
    snap_version: SnapVersion,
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
            speculative_codes: Default::default(),
            target: None,
            publication_cleanup: None,
            persist_checkpoint: true,
            staged_tip_header: None,
            snap_version: SnapVersion::Auto,
            store,
        }
    }

    pub(crate) fn with_snap_version(mut self, snap_version: SnapVersion) -> Self {
        self.snap_version = snap_version;
        self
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

    /// Installs the complete verified header chain and contiguity metadata produced by
    /// `anchored_history` atomically so subsequent pivot refreshes never fall back to allocating
    /// a multi-hundred-MiB `HashMap<H256, usize>` over 25M+ headers (P1-2).
    pub(crate) fn install_anchored_history(&mut self, history: AnchoredHistoryResult) {
        self.block_hashes = history.block_hashes;
        self.verified_base_parent = history.verified_base_parent;
        self.verified_tip = history.verified_tip;
        self.verified_canonical_anchor = history.verified_canonical_anchor;
        self.verified_contiguous = history.verified_contiguous;
        self.speculative_codes.mark_anchored();
    }

    /// Drops the last headers of a chain that goes back to genesis, after they turned out to be of another
    /// one, and keeps the first `kept`. Returns the header that is the last one now, and the number after
    /// it, or `None` if the target has moved on from `approved_rev`, and then does nothing.
    async fn step_back(
        &mut self,
        kept: usize,
        approved_rev: u64,
    ) -> Result<Option<(H256, u64)>, SyncError> {
        let kept = kept.min(self.block_hashes.len());
        // First the checkpoint, so that a restart never begins with a header that was dropped, see
        // [`stored_history`].
        if self.store.get_header_download_checkpoint().await?.is_some() {
            let genesis = self.store.get_canonical_block_hash_sync(0)?;
            let last = kept
                .checked_sub(1)
                .and_then(|last| self.block_hashes.get(last));
            let checkpoint = last.copied().or(genesis);
            let checkpoint = checkpoint.ok_or(SyncError::NoLatestCanonical)?;
            let fcu_guard = self.store.lock_fcu().await;
            if self.target.as_ref().is_some_and(|target| {
                target.is_cancelled()
                    || !self.store.is_snap_sync_active()
                    || !target.is_explicit_fcu_under_fcu_lock(&fcu_guard)
                    || !target.revalidate_under_fcu_lock(&self.store, &fcu_guard, approved_rev)
            }) {
                return Ok(None);
            }
            self.store
                .set_header_download_checkpoint_locked(fcu_guard, checkpoint)
                .await?;
        }
        self.block_hashes.truncate(kept);
        let last = u64::try_from(kept).unwrap_or(u64::MAX);
        let store = self.store.clone();
        let hashes = std::mem::take(&mut self.block_hashes);
        let (hashes, genesis) = tokio::task::spawn_blocking(move || {
            // Those that stay are the proof for a restart that they were checked.
            if !store.cut_staged_canonical_hashes(last, &hashes)? {
                store.discard_staged_canonical_hashes()?;
                let genesis = store.get_canonical_block_hash_sync(0)?;
                if let Some(genesis) = genesis.filter(|_| !hashes.is_empty()) {
                    store.stage_canonical_hashes(1, genesis, &hashes)?;
                }
            }
            Ok::<_, StoreError>((hashes, store.get_canonical_block_hash_sync(0)?))
        })
        .await??;
        self.block_hashes = hashes;
        let genesis = genesis.ok_or(SyncError::NoLatestCanonical)?;
        let tip = self.block_hashes.last().copied();
        self.verified_tip = tip.map(|hash| (last, hash));
        if tip.is_none() {
            self.verified_base_parent = None;
            self.verified_contiguous = false;
        }
        Ok(Some((tip.unwrap_or(genesis), last.saturating_add(1))))
    }

    /// Installs `chain`, checked from above genesis up to `pivot` and given newest first.
    fn install_checked_chain(
        &mut self,
        chain: &[(u64, H256)],
        pivot: &BlockHeader,
    ) -> Result<(), StoreError> {
        if chain.len() <= self.block_hashes.len() {
            return Ok(());
        }
        let Some(genesis) = self.store.get_canonical_block_hash_sync(0)? else {
            return Ok(());
        };
        self.block_hashes = chain.iter().rev().map(|(_, hash)| *hash).collect();
        self.verified_base_parent = Some((0, genesis));
        self.verified_tip = Some((pivot.number, pivot.hash()));
        self.verified_contiguous = true;
        Ok(())
    }

    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) fn contiguity_metadata(
        &self,
    ) -> (
        Option<(u64, H256)>,
        Option<(u64, H256)>,
        Option<(u64, H256)>,
        bool,
    ) {
        (
            self.verified_base_parent,
            self.verified_tip,
            self.verified_canonical_anchor,
            self.verified_contiguous,
        )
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

    /// Obtain the current head from where to start or resume block sync, reconstructing
    /// `self.block_hashes` contiguously from the persisted header checkpoint back to the
    /// canonical head so resumed syncs never lose the downloaded prefix or fail when the
    /// checkpoint already equals `sync_head`.
    pub async fn resume_from_checkpoint(&mut self) -> Result<H256, SyncError> {
        self.block_hashes.clear();
        let canonical_num = self.store.get_latest_block_number()?;
        let canonical_hash = self
            .store
            .get_canonical_block_hash(canonical_num)
            .await?
            .ok_or(SyncError::NoLatestCanonical)?;
        let Some(checkpoint) = self.store.get_header_download_checkpoint().await? else {
            return Ok(canonical_hash);
        };
        if checkpoint == canonical_hash {
            return Ok(canonical_hash);
        }
        // Offload the persisted header chain walk (up to ~27M chain history lookups on Mainnet) to
        // `spawn_blocking` so Tokio workers, PeerTable, discovery, and RPC stay responsive.
        let store = self.store.clone();
        let (resumed_head, block_hashes) = tokio::task::spawn_blocking(
            move || -> Result<(H256, Vec<H256>), SyncError> {
                let mut reversed = Vec::new();
                let mut cursor = checkpoint;
                let mut expected_num: Option<u64> = None;
                while cursor != canonical_hash {
                    let Some(header) = store.get_block_header_by_hash(cursor)? else {
                        warn!(
                            checkpoint = %checkpoint,
                            missing = %cursor,
                            "Header download checkpoint chain is incomplete; restarting from canonical head"
                        );
                        return Ok((canonical_hash, Vec::new()));
                    };
                    if header.number < canonical_num {
                        if store.get_canonical_block_hash_sync(header.number)? == Some(cursor)
                            && reversed.is_empty()
                        {
                            // Valid canonical ancestor persisted by a recovery rewind (e.g.
                            // consensus target on a shorter branch than local canonical tip).
                            return Ok((checkpoint, Vec::new()));
                        }
                        warn!(
                            checkpoint = %checkpoint,
                            header_number = header.number,
                            canonical_num,
                            "Header download checkpoint does not link to canonical head; restarting from canonical head"
                        );
                        return Ok((canonical_hash, Vec::new()));
                    }
                    if header.number == canonical_num {
                        warn!(
                            checkpoint = %checkpoint,
                            header_number = header.number,
                            canonical_num,
                            "Header download checkpoint does not link to canonical head; restarting from canonical head"
                        );
                        return Ok((canonical_hash, Vec::new()));
                    }
                    if let Some(exp) = expected_num
                        && header.number != exp
                    {
                        warn!(
                            checkpoint = %checkpoint,
                            header_number = header.number,
                            expected = exp,
                            "Header download checkpoint has non-contiguous block numbers; restarting from canonical head"
                        );
                        return Ok((canonical_hash, Vec::new()));
                    }
                    reversed.push(cursor);
                    expected_num = Some(header.number.saturating_sub(1));
                    cursor = header.parent_hash;
                }
                if let Some(exp) = expected_num
                    && exp != canonical_num
                {
                    warn!(
                        checkpoint = %checkpoint,
                        expected = exp,
                        canonical_num,
                        "Header download checkpoint parent height mismatch; restarting from canonical head"
                    );
                    return Ok((canonical_hash, Vec::new()));
                }
                reversed.reverse();
                Ok((checkpoint, reversed))
            },
        )
        .await??;
        self.block_hashes = block_hashes;
        Ok(resumed_head)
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

    /// Precomputes hashes and incremental contiguity state for a batch of headers about to be
    /// appended to `self.block_hashes`. Preserves `verified_contiguous = true` iff `self` is
    /// already verified contiguous and every header in `headers` strictly extends `verified_tip`
    /// (or anchors at `first_base_parent` when `self.block_hashes` is empty).
    #[allow(clippy::type_complexity)]
    fn plan_header_contiguity(
        &self,
        headers: &[BlockHeader],
    ) -> (Vec<H256>, Option<(u64, H256)>, Option<(u64, H256)>, bool) {
        Self::plan_header_contiguity_from(
            headers,
            self.verified_contiguous,
            self.verified_tip,
            self.verified_base_parent,
            self.block_hashes.is_empty(),
        )
    }

    #[allow(clippy::type_complexity)]
    fn plan_header_contiguity_from(
        headers: &[BlockHeader],
        initial_contiguous: bool,
        initial_tip: Option<(u64, H256)>,
        initial_base_parent: Option<(u64, H256)>,
        base_is_empty: bool,
    ) -> (Vec<H256>, Option<(u64, H256)>, Option<(u64, H256)>, bool) {
        let mut block_hashes = Vec::with_capacity(headers.len());
        let mut batch_contiguous = initial_contiguous;
        let mut prev_tip = initial_tip;
        let mut first_base_parent = initial_base_parent;
        for header in headers {
            let hash = header.hash();
            if let Some((prev_num, prev_hash)) = prev_tip {
                if header.number != prev_num.saturating_add(1) || header.parent_hash != prev_hash {
                    batch_contiguous = false;
                }
            } else if base_is_empty {
                first_base_parent = header
                    .number
                    .checked_sub(1)
                    .map(|n| (n, header.parent_hash));
            } else {
                batch_contiguous = false;
            }
            prev_tip = Some((header.number, hash));
            block_hashes.push(hash);
        }
        (block_hashes, first_base_parent, prev_tip, batch_contiguous)
    }

    fn apply_header_contiguity(
        &mut self,
        block_hashes: &[H256],
        first_base_parent: Option<(u64, H256)>,
        prev_tip: Option<(u64, H256)>,
        batch_contiguous: bool,
    ) {
        self.block_hashes.extend_from_slice(block_hashes);
        self.verified_base_parent = first_base_parent;
        self.verified_tip = prev_tip;
        self.verified_contiguous = batch_contiguous;
    }

    /// Persist `block_headers_vec` and (when `self.persist_checkpoint` is enabled) commit
    /// `checkpoint` strictly under `fcu_lock` after revalidating `expected_rev`.
    ///
    /// Leaves all in-memory fields (`block_hashes`, `verified_*`, `staged_tip_header`) untouched
    /// when authorization fails so callers (such as `validate_and_append_pivot_headers`) can
    /// safely treat a benign same-epoch target revision tick as retryable without corrupting
    /// local contiguity state or advancing `HeaderDownloadCheckpoint`.
    async fn persist_headers_and_checkpoint_for_rev(
        &self,
        block_headers_vec: Vec<BlockHeader>,
        checkpoint: H256,
        expected_rev: Option<u64>,
        kind: HeaderBatch,
    ) -> Result<PersistHeadersOutcome, SyncError> {
        if self.persist_checkpoint {
            // Store the headers before the checkpoint that references them: a
            // crash after the headers commit only re-downloads a suffix, while a
            // crash after a checkpoint-first write leaves a dangling checkpoint.
            // Keep the expensive header write outside `fcu_lock`, then revalidate
            // authorization under `fcu_lock` before committing the checkpoint so a
            // concurrent superseding FCU can never have a stale checkpoint written over it.
            let wait = Wait::HeaderCommit.start();
            match kind {
                HeaderBatch::Download => {
                    store_downloaded_headers(&self.store, block_headers_vec).await?
                }
                HeaderBatch::PivotRefresh => {
                    self.store.add_block_headers(block_headers_vec).await?
                }
            }
            drop(wait);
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
                    let same_epoch_rev_advance = !target.is_cancelled()
                        && self.store.is_snap_sync_active()
                        && expected_rev.is_some_and(|rev| {
                            target.is_same_epoch_rev_advance_under_fcu_lock(
                                &self.store,
                                &fcu_guard,
                                rev,
                            )
                        });
                    return Ok(if same_epoch_rev_advance {
                        PersistHeadersOutcome::SameEpochRevChanged
                    } else {
                        PersistHeadersOutcome::HardSuperseded
                    });
                }
            }
            self.store
                .set_header_download_checkpoint_locked(fcu_guard, checkpoint)
                .await?;
            Ok(PersistHeadersOutcome::Persisted(None))
        } else {
            // Uncommitted Full->Snap escalation preflight: stage forward headers in
            // `FULLSYNC_HEADERS` (never read by Engine API FCU) rather than `HEADERS`,
            // preserving bounded RAM and cross-retry progress while leaving Full mode untouched
            // if preflight aborts before invalidation commits.
            let staged_tip = block_headers_vec.last().cloned().map(Box::new);
            self.store.add_fullsync_batch(block_headers_vec).await?;
            Ok(PersistHeadersOutcome::Persisted(staged_tip))
        }
    }

    async fn process_incoming_headers_for_rev(
        &mut self,
        block_headers: impl Iterator<Item = BlockHeader>,
        expected_rev: Option<u64>,
    ) -> Result<(), SyncError> {
        let block_headers_vec: Vec<BlockHeader> = block_headers.collect();
        let (block_hashes, first_base_parent, prev_tip, batch_contiguous) =
            self.plan_header_contiguity(&block_headers_vec);
        let checkpoint = *block_hashes.last().ok_or(SyncError::InvalidRangeReceived)?;
        match self
            .persist_headers_and_checkpoint_for_rev(
                block_headers_vec,
                checkpoint,
                expected_rev,
                HeaderBatch::Download,
            )
            .await?
        {
            PersistHeadersOutcome::Persisted(staged_tip) => {
                if !self.persist_checkpoint {
                    self.staged_tip_header = staged_tip.map(|h| *h);
                }
                self.apply_header_contiguity(
                    &block_hashes,
                    first_base_parent,
                    prev_tip,
                    batch_contiguous,
                );
                Ok(())
            }
            PersistHeadersOutcome::SameEpochRevChanged | PersistHeadersOutcome::HardSuperseded => {
                Err(SyncError::TargetSuperseded)
            }
        }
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
                    if !target.is_cancelled()
                        && self.store.fcu_epoch() == target.target_fcu_epoch =>
                {
                    // Target revision advanced during ancestry lookup at the SAME `fcu_epoch`
                    // (normal 12s Mainnet slot tick): defer as `InconclusiveAncestry` so
                    // `update_pivot` retries cleanly instead of aborting a multi-minute Snap cycle.
                    warn!(
                        pivot_number = pivot.number,
                        pivot_hash = %format!("{:#x}", pivot.hash()),
                        "Deferring Snap pivot refresh: target revision advanced during ancestry lookup at same epoch"
                    );
                    return Ok(PivotAppendOutcome::InconclusiveAncestry);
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
            let (block_hashes, first_base_parent, prev_tip, batch_contiguous) =
                self.plan_header_contiguity(&block_headers);
            let checkpoint = *block_hashes.last().ok_or(SyncError::InvalidRangeReceived)?;
            return match self
                .persist_headers_and_checkpoint_for_rev(
                    block_headers,
                    checkpoint,
                    approved_rev,
                    HeaderBatch::PivotRefresh,
                )
                .await?
            {
                PersistHeadersOutcome::Persisted(staged_tip) => {
                    if !self.persist_checkpoint {
                        self.staged_tip_header = staged_tip.map(|h| *h);
                    }
                    self.apply_header_contiguity(
                        &block_hashes,
                        first_base_parent,
                        prev_tip,
                        batch_contiguous,
                    );
                    Ok(PivotAppendOutcome::Accepted)
                }
                PersistHeadersOutcome::SameEpochRevChanged => {
                    warn!(
                        pivot_number = pivot.number,
                        pivot_hash = %format!("{:#x}", pivot.hash()),
                        "Deferring Snap pivot refresh: target revision advanced while committing pivot headers at same epoch"
                    );
                    Ok(PivotAppendOutcome::InconclusiveAncestry)
                }
                PersistHeadersOutcome::HardSuperseded => {
                    warn!(
                        pivot_number = pivot.number,
                        pivot_hash = %format!("{:#x}", pivot.hash()),
                        "Aborting Snap pivot refresh: target superseded while committing pivot headers"
                    );
                    Ok(PivotAppendOutcome::PolicyOrTargetRejected)
                }
            };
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
        // Compute post-splice contiguity and persist headers + checkpoint BEFORE mutating `self`,
        // so a same-epoch target rev tick during `add_block_headers` leaves `self.block_hashes`
        // and `self.verified_*` completely intact for a clean `update_pivot` retry.
        let (post_base_parent, post_tip, post_canonical_anchor, post_contiguous) = if keep_len == 0
        {
            (None, None, Some((rejoin_height, rejoin_hash)), true)
        } else if let Some(&retained_tip_hash) = self.block_hashes.get(keep_len - 1)
            && let Some(first_new) = bridge_desc.first()
            && first_new.parent_hash == retained_tip_hash
            && let Some(retained_num) = first_new.number.checked_sub(1)
        {
            (
                self.verified_base_parent,
                Some((retained_num, retained_tip_hash)),
                self.verified_canonical_anchor,
                self.verified_contiguous,
            )
        } else {
            (
                self.verified_base_parent,
                None,
                self.verified_canonical_anchor,
                false,
            )
        };
        let (new_hashes, next_base_parent, next_tip, next_contiguous) =
            Self::plan_header_contiguity_from(
                &bridge_desc,
                post_contiguous,
                post_tip,
                post_base_parent,
                keep_len == 0,
            );
        let checkpoint = *new_hashes.last().ok_or(SyncError::InvalidRangeReceived)?;
        match self
            .persist_headers_and_checkpoint_for_rev(
                bridge_desc,
                checkpoint,
                approved_rev,
                HeaderBatch::PivotRefresh,
            )
            .await?
        {
            PersistHeadersOutcome::Persisted(staged_tip) => {
                self.block_hashes.truncate(keep_len);
                self.verified_canonical_anchor = post_canonical_anchor;
                if !self.persist_checkpoint {
                    self.staged_tip_header = staged_tip.map(|h| *h);
                }
                self.apply_header_contiguity(
                    &new_hashes,
                    next_base_parent,
                    next_tip,
                    next_contiguous,
                );
                Ok(PivotAppendOutcome::Accepted)
            }
            PersistHeadersOutcome::SameEpochRevChanged => {
                warn!(
                    pivot_number = pivot.number,
                    pivot_hash = %format!("{:#x}", pivot.hash()),
                    "Deferring Snap pivot refresh: target revision advanced while committing divergent pivot splice at same epoch"
                );
                Ok(PivotAppendOutcome::InconclusiveAncestry)
            }
            PersistHeadersOutcome::HardSuperseded => {
                warn!(
                    pivot_number = pivot.number,
                    pivot_hash = %format!("{:#x}", pivot.hash()),
                    "Aborting Snap pivot refresh: target superseded while committing divergent pivot splice"
                );
                Ok(PivotAppendOutcome::PolicyOrTargetRejected)
            }
        }
    }
}

/// Why headers are stored.
#[derive(Clone, Copy)]
enum HeaderBatch {
    /// The forward download of the chain.
    Download,
    /// A newer pivot. The last blocks may still be reorganized, so their canonical rows wait for
    /// the publication.
    PivotRefresh,
}

/// Stores headers of the forward download. On a node without a canonical chain it also writes
/// their canonical rows ahead, if the headers are linked to each other and to those before. They
/// tell a sync that resumes after a restart that this part of the chain has been checked.
async fn store_downloaded_headers(
    store: &Store,
    headers: Vec<BlockHeader>,
) -> Result<(), StoreError> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        let first = headers
            .first()
            .map(|header| (header.number, header.parent_hash))
            .filter(|_| headers_form_contiguous_chain(&headers));
        let hashes: Vec<H256> = headers.iter().map(BlockHeader::hash).collect();
        store.add_block_headers_sync(headers)?;
        if let Some((first, parent)) = first
            && store.get_latest_block_number()? == 0
        {
            store.stage_canonical_hashes(first, parent, &hashes)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| StoreError::Custom(format!("header write join: {e}")))?
}

/// Blocks below the pivot whose canonical rows are left to the publication, as they may still be
/// reorganized.
const UNSTAGED_TAIL: u64 = 64;

/// Writes the canonical rows of `chain`, checked from its first block above genesis up to the pivot
/// and given newest first, that are not there yet. So the next restart does not check it again,
/// also if this process found the headers without these rows.
async fn stage_checked_chain(store: &Store, chain: &[(u64, H256)]) -> Result<(), SyncError> {
    let Some(&(pivot, _)) = chain.first() else {
        return Ok(());
    };
    let last = pivot.saturating_sub(UNSTAGED_TAIL);
    // Those up to the highest staged block are there if it is in this chain.
    let hash_at = |number: u64| {
        let index = usize::try_from(pivot.checked_sub(number)?).ok()?;
        chain.get(index).filter(|(n, _)| *n == number).map(|e| e.1)
    };
    let (staged, parent) = match store.staged_canonical_tip() {
        Some((number, hash)) if hash_at(number) == Some(hash) => (number, hash),
        _ => match store.get_canonical_block_hash_sync(0)? {
            Some(genesis) => (0, genesis),
            None => return Ok(()),
        },
    };
    let missing: Vec<H256> = chain
        .iter()
        .rev()
        .filter(|(number, _)| (staged.saturating_add(1)..=last).contains(number))
        .map(|(_, hash)| *hash)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let blocks = missing.len();
        let written = store.stage_canonical_hashes(staged.saturating_add(1), parent, &missing)?;
        info!(
            blocks,
            written,
            elapsed_ms = started.elapsed().as_millis(),
            "Recorded the checked header chain for later restarts"
        );
        Ok::<_, StoreError>(())
    })
    .await
    .map_err(|e| StoreError::Custom(format!("canonical row write join: {e}")))??;
    Ok(())
}

enum PersistHeadersOutcome {
    Persisted(Option<Box<BlockHeader>>),
    SameEpochRevChanged,
    HardSuperseded,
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
    if is_state_recovery || !sync_head_found || store.is_canonical_wal_sync_pending() {
        return Ok(false);
    }
    let head_found = store.get_latest_block_number()? > 0;
    let head_close_to_0 = last_block_number < *MIN_FULL_BLOCKS;
    Ok(head_found || head_close_to_0)
}

/// Complete verified header chain plus incremental contiguity metadata transferred from
/// [`anchored_history`] to the active [`SnapBlockSyncState`] on handoff (P1-2).
#[derive(Debug, Clone)]
pub(crate) struct AnchoredHistoryResult {
    pub(crate) block_hashes: Vec<H256>,
    pub(crate) verified_base_parent: Option<(u64, H256)>,
    pub(crate) verified_tip: Option<(u64, H256)>,
    pub(crate) verified_canonical_anchor: Option<(u64, H256)>,
    pub(crate) verified_contiguous: bool,
}

/// Account proofs can be fetched before historical headers arrive. No
/// header checkpoint can be advanced by a pivot change until the original
/// chain has reached the exact hash supplied by the consensus client.
struct PendingHistory {
    head: BlockHeader,
    hashes: tokio::sync::oneshot::Receiver<AnchoredHistoryResult>,
}

/// Batches of headers that are downloaded at the same time, by their first number and in order.
struct HeaderFetches<T> {
    /// Headers of a batch.
    size: u64,
    at_once: usize,
    running: VecDeque<(u64, HeaderFetch<T>)>,
}

type HeaderFetch<T> = AbortOnDropHandle<Result<T, PeerHandlerError>>;

impl<T> HeaderFetches<T> {
    /// Makes the batch that starts at `next` the first one, and starts those that are missing up to
    /// `last`. Batches that do not line up with `next` any more are given up.
    async fn align(
        &mut self,
        next: u64,
        last: u64,
        start: impl Fn(u64) -> HeaderFetch<T>,
    ) -> Result<(), SyncError> {
        let (keep, give_up) =
            std::mem::take(&mut self.running)
                .into_iter()
                .partition(|(first, _)| {
                    first
                        .checked_sub(next)
                        .is_some_and(|ahead| ahead.is_multiple_of(self.size))
                });
        self.running = keep;
        Self::give_up(give_up).await?;
        if self.running.front().is_none_or(|(first, _)| *first != next) {
            // The very first one, or this batch has failed.
            self.running.push_front((next, start(next)));
        }
        while self.running.len() < self.at_once
            && let Some(first) = self
                .running
                .back()
                .and_then(|(first, _)| first.checked_add(self.size))
            && first <= last
        {
            self.running.push_back((first, start(first)));
        }
        Ok(())
    }

    /// Waits for the first batch. Can be cancelled and called again.
    async fn first(&mut self) -> Result<T, SyncError> {
        let (_, fetch) = self.running.front_mut().ok_or(SyncError::NoBlockHeaders)?;
        let result = fetch.await;
        self.running.pop_front();
        Ok(result??)
    }

    async fn give_up_first(&mut self) -> Result<(), SyncError> {
        Self::give_up(self.running.pop_front().into_iter().collect()).await
    }

    /// Ends all batches.
    async fn close(mut self) -> Result<(), SyncError> {
        Self::give_up(std::mem::take(&mut self.running)).await
    }

    /// Stops batches whose headers are not needed, and waits until they have ended. One that has failed
    /// by itself, even while it was stopped, is still reported.
    async fn give_up(fetches: VecDeque<(u64, HeaderFetch<T>)>) -> Result<(), SyncError> {
        for (_, fetch) in &fetches {
            fetch.abort();
        }
        let mut results = Vec::new();
        for (_, fetch) in fetches {
            results.push(match fetch.await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(err)) => Err(err.into()),
                Err(err) if err.is_cancelled() => Ok(()),
                Err(err) => Err(err.into()),
            });
        }
        SyncError::worst(results)
    }
}

async fn anchored_history(
    peers: &mut PeerHandler,
    store: &Store,
    head: &BlockHeader,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    sync_target: &super::full::SyncTargetGuard,
    tx: tokio::sync::oneshot::Sender<AnchoredHistoryResult>,
) -> Result<(), SyncError> {
    // The last answers of a batch take 10 to 20 seconds on a full link, as long as all others together,
    // and the next batches use that time.
    let fetches = HeaderFetches {
        // Small in tests, so that short chains take several.
        size: if cfg!(test) { 12 } else { 250_000 },
        at_once: 4,
        running: VecDeque::new(),
    };
    anchored_history_with(fetches, peers, store, head, diagnostics, sync_target, tx).await
}

async fn anchored_history_with(
    mut fetches: HeaderFetches<Option<Vec<HeaderSlot>>>,
    peers: &mut PeerHandler,
    store: &Store,
    head: &BlockHeader,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    sync_target: &super::full::SyncTargetGuard,
    tx: tokio::sync::oneshot::Sender<AnchoredHistoryResult>,
) -> Result<(), SyncError> {
    let result = anchored_history_from(
        &mut fetches,
        peers,
        store,
        head,
        diagnostics,
        sync_target,
        tx,
    )
    .await;
    SyncError::worst([result, fetches.close().await])
}

/// Downloads headers up to `head` until the receiver of `tx` is dropped, while the consensus client still
/// follows the chain to its tip. The sync that comes next goes on from them as after a restart, and checks
/// where they meet its own target.
pub(super) async fn early_history(
    mut peers: PeerHandler,
    store: &Store,
    head: &BlockHeader,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    sync_target: &super::full::SyncTargetGuard,
    tx: tokio::sync::oneshot::Sender<AnchoredHistoryResult>,
) -> Result<(), SyncError> {
    // What runs at the end is lost, so the batches are smaller than later.
    let fetches = HeaderFetches {
        size: if cfg!(test) { 12 } else { 64_000 },
        at_once: 8,
        running: VecDeque::new(),
    };
    let result = anchored_history_with(
        fetches,
        &mut peers,
        store,
        head,
        diagnostics,
        sync_target,
        tx,
    )
    .await;
    match result {
        // The next attempt asks for the same headers, and the target is checked by the caller.
        Err(err) if err.is_recoverable() || matches!(err, SyncError::TargetSuperseded) => {
            debug!(%err, "Early header download ended");
            Ok(())
        }
        result => result,
    }
}

/// Downloads the chain up to `head` and returns its hashes from block 1 on.
#[cfg(all(test, feature = "ethrexdb"))]
pub(super) async fn download_history(
    peers: &mut PeerHandler,
    store: &Store,
    head: &BlockHeader,
) -> Result<Vec<H256>, SyncError> {
    store.set_snap_sync_active(true);
    let target = super::full::SyncTargetGuard::from_epoch(store.fcu_epoch(), head.hash());
    let (tx, rx) = tokio::sync::oneshot::channel();
    anchored_history(peers, store, head, &Default::default(), &target, tx).await?;
    let history = rx.await.map_err(|_| SyncError::NoBlockHeaders)?;
    Ok(history.block_hashes)
}

/// Makes `approved_rev` the current revision of the target, if `head` is still on its chain. Returns
/// `false` if that is not known now, and an error if the target was replaced.
async fn approve_target(
    sync_target: &super::full::SyncTargetGuard,
    store: &Store,
    peers: &mut PeerHandler,
    head: &BlockHeader,
    approved_rev: &mut u64,
) -> Result<bool, SyncError> {
    if sync_target.current_rev() == *approved_rev {
        return Ok(true);
    }
    let outcome = sync_target
        .resolve_eligibility_outside_lock_detailed(
            store,
            Some(peers),
            head.hash(),
            head.number,
            false,
        )
        .await?;
    match outcome {
        super::full::TargetAncestryOutcome::Approved(rev)
            if sync_target.current_rev() == rev
                && store.fcu_epoch() == sync_target.target_fcu_epoch =>
        {
            *approved_rev = rev;
            Ok(true)
        }
        super::full::TargetAncestryOutcome::CompetingBranch(_) => Err(SyncError::TargetSuperseded),
        super::full::TargetAncestryOutcome::Approved(_)
        | super::full::TargetAncestryOutcome::Inconclusive => {
            if sync_target.is_cancelled()
                || store.fcu_epoch() != sync_target.target_fcu_epoch
                || !store.is_snap_sync_active()
                || sync_target.current_rev_and_head().1.is_zero()
            {
                return Err(SyncError::TargetSuperseded);
            }
            Ok(false)
        }
    }
}

/// Missing headers that take long enough to download the state meanwhile, after a restart.
const MISSING_HEADERS_TO_OVERLAP: u64 = if cfg!(test) { 100 } else { 100_000 };

/// Headers that a resumed download requests again below the highest one stored. The last ones may have
/// been replaced in a reorg.
const RESUMED_HEADERS_OVERLAP: u64 = if cfg!(test) { 4 } else { 128 };

/// The chain from block 1 on that an earlier download checked and stored, up to block `last` at most.
///
/// The `checkpoint` is written after the rows of its header. If it is below the highest row, either this
/// was interrupted, or the rows above it turned out to be wrong and were not deleted any more.
fn stored_history(
    store: &Store,
    last: u64,
    checkpoint: Option<H256>,
) -> Result<Option<AnchoredHistoryResult>, SyncError> {
    let Some((tip, tip_hash)) = store.staged_canonical_tip() else {
        return Ok(None);
    };
    let checked = match checkpoint {
        Some(hash) => match store.get_block_header_by_hash(hash)? {
            Some(header) => header.number,
            None => return Ok(None),
        },
        None => tip,
    };
    if checked == 0 {
        store.discard_staged_canonical_hashes()?;
        return Ok(None);
    }
    let last = last
        .min(tip)
        .min(checked)
        .saturating_sub(RESUMED_HEADERS_OVERLAP);
    let Some(genesis) = store.get_canonical_block_hash_sync(0)? else {
        return Ok(None);
    };
    if last == 0 {
        return Ok(None);
    }
    let Some((1, mut block_hashes)) = store.staged_canonical_hashes(tip, tip_hash)? else {
        return Ok(None);
    };
    let index = |number: u64| usize::try_from(number).ok()?.checked_sub(1);
    let row = index(checked).and_then(|index| block_hashes.get(index));
    if checked <= tip && checkpoint.is_some_and(|hash| row != Some(&hash)) {
        return Ok(None);
    }
    if checked < tip && !store.cut_staged_canonical_hashes(checked, &block_hashes)? {
        store.discard_staged_canonical_hashes()?;
    }
    block_hashes.truncate(usize::try_from(last).unwrap_or(usize::MAX));
    let Some(&hash) = block_hashes.last() else {
        return Ok(None);
    };
    Ok(Some(AnchoredHistoryResult {
        block_hashes,
        verified_base_parent: Some((0, genesis)),
        verified_tip: Some((last, hash)),
        verified_canonical_anchor: None,
        verified_contiguous: true,
    }))
}

/// The last headers up to the block `target`, which their hashes prove, if a peer has them.
async fn request_last_headers(peers: &mut PeerHandler, target: H256) -> Option<Vec<BlockHeader>> {
    const ATTEMPTS: usize = 8;
    for _ in 0..ATTEMPTS {
        let mut headers = request_headers_below(peers.clone(), target).await;
        if cfg!(test) {
            // So that short chains have others too.
            headers.truncate(8);
        }
        if !headers.is_empty() {
            headers.reverse();
            return Some(headers);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// Requests the headers below those in `last` by their hashes, some at a time, until they meet the chain
/// `stored`, which begins with block 1. Returns how many headers of that are right, once this is known,
/// and whether there are any new ones.
async fn extend_last_headers(
    peers: &PeerHandler,
    last: &mut Vec<BlockHeader>,
    stored: &[H256],
) -> (Option<usize>, bool) {
    const REQUESTS: usize = 32;
    let index = |number: u64| usize::try_from(number).ok()?.checked_sub(1);
    let is_stored =
        |number: u64, hash: H256| index(number).and_then(|index| stored.get(index)) == Some(&hash);
    let mut extended = false;
    for _ in 0..REQUESTS {
        let Some(first) = last.first() else {
            break;
        };
        let below = first.number.saturating_sub(1);
        if below == 0 || is_stored(below, first.parent_hash) {
            // The first ones may be stored as well.
            let known = last
                .iter()
                .take_while(|header| is_stored(header.number, header.hash()))
                .count();
            let right = usize::try_from(below).unwrap_or(usize::MAX);
            return (Some(right.saturating_add(known)), extended);
        }
        let mut headers = request_headers_below(peers.clone(), first.parent_hash).await;
        if cfg!(test) {
            headers.truncate(8);
        }
        // Down to block 1, as genesis is not one of them.
        headers.retain(|header| header.number > 0);
        if headers.is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        extended = true;
        headers.reverse();
        last.splice(..0, headers);
    }
    (None, extended)
}

/// Puts the headers of `last` from block `first` on in the place of those in `slots`.
fn replace_last_headers(slots: &mut Vec<HeaderSlot>, last: &[BlockHeader], first: u64) {
    let last: Vec<_> = last
        .iter()
        .filter(|header| header.number >= first)
        .cloned()
        .collect();
    let Some(from) = last.first().map(|header| header.number) else {
        return;
    };
    slots.retain_mut(|slot| slot.keep_below(from));
    slots.push(HeaderSlot::new(H256::zero(), last));
}

async fn anchored_history_from(
    fetches: &mut HeaderFetches<Option<Vec<HeaderSlot>>>,
    peers: &mut PeerHandler,
    store: &Store,
    head: &BlockHeader,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    sync_target: &super::full::SyncTargetGuard,
    mut tx: tokio::sync::oneshot::Sender<AnchoredHistoryResult>,
) -> Result<(), SyncError> {
    /// Maximum duration `request_headers_at_height` may make zero header progress before we cancel
    /// the stalled fetch and retry (prevents unbounded livelock while completed flat accounts wait
    /// on the oneshot barrier, without falsely aborting slow-but-making-progress 500k batches).
    const ANCHORED_HEADER_STALL_TIMEOUT: Duration = Duration::from_secs(90);
    const ANCHORED_HEADER_POLL_INTERVAL: Duration = Duration::from_secs(5);
    /// Without any new header for this long the cycle ends. A peer that sends wrong headers or none is
    /// no reason for that, as the state is downloaded meanwhile and would be lost.
    const HISTORY_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 12 } else { 600 });
    /// Steps back that count as progress. After them it has to get further than before in time.
    const MAX_FREE_STEPS_BACK: u32 = 8;
    /// Slots that wait for later headers to decide about them. More than that only come together if a single
    /// peer has sent all that are linked. Then they are taken, as there is nobody else to ask, and if they
    /// are wrong it shows at the end.
    const MAX_UNDECIDED: usize = if cfg!(test) { 40 } else { 4_096 };

    let mut state = SnapBlockSyncState::new(store.clone()).with_target(sync_target.clone());
    let mut approved_rev = sync_target.target_rev;
    let genesis = store
        .get_canonical_block_hash(0)
        .await?
        .ok_or(SyncError::NoLatestCanonical)?;
    let mut parent = genesis;
    let mut next = 1u64;
    let target = head.hash();
    // After a restart, go on from what was checked and stored before.
    let stored = {
        let checkpoint = store.get_header_download_checkpoint().await?;
        let (store, below) = (store.clone(), head.number.saturating_sub(1));
        tokio::task::spawn_blocking(move || stored_history(&store, below, checkpoint)).await??
    };
    if let Some(stored) = stored
        && let Some((number, hash)) = stored.verified_tip
    {
        info!(number, "Going on from the headers that were stored before");
        (parent, next) = (hash, number.saturating_add(1));
        state.install_anchored_history(stored);
    }
    // The highest header that was linked.
    let mut furthest = next.saturating_sub(1);
    let mut last_progress = Instant::now();
    let mut attempts = 0u64;
    let mut unlinked_rounds = 0u64;
    let mut steps_back = 0u32;
    let mut last_headers: Option<Vec<BlockHeader>> = None;
    // From `next` on: headers that are not known to be of the chain yet, and not stored.
    let mut undecided: Vec<HeaderSlot> = Vec::new();
    // Whether these have to be linked before others are of use.
    let mut repair = false;
    // Whether to take all that are linked, see `MAX_UNDECIDED`.
    let mut take_all = false;
    struct PendingHeaderWrite {
        retained: Vec<BlockHeader>,
        batch_hashes: Vec<H256>,
        next_base_parent: Option<(u64, H256)>,
        next_tip: Option<(u64, H256)>,
        next_contiguous: bool,
        checkpoint_authorized: bool,
        approved_rev: u64,
        next_after: u64,
    }

    async fn flush_pending_header_write(
        pw: PendingHeaderWrite,
        state: &mut SnapBlockSyncState,
        store: &Store,
        diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
        sync_target: &super::full::SyncTargetGuard,
    ) -> Result<(), SyncError> {
        let store_bg = store.clone();
        let retained = pw.retained;
        let first = retained
            .first()
            .map(|header| (header.number, header.parent_hash));
        let batch_hashes = pw.batch_hashes;
        let checkpoint = batch_hashes.last().copied();
        // Offload the synchronous RLP-encoding + chain history WriteBatch commit to the blocking pool
        // so concurrent header network fetches and account downloads never stall on Tokio workers.
        let wait = Wait::HeaderCommit.start();
        let batch_hashes = tokio::task::spawn_blocking(move || {
            store_bg.add_block_headers_sync(retained)?;
            // Writing the canonical rows of the whole chain takes about a minute on Mainnet, which
            // would otherwise pass at the end of the sync, when nothing else is left to do.
            if let Some((first, parent)) = first {
                store_bg.stage_canonical_hashes(first, parent, &batch_hashes)?;
            }
            Ok::<_, StoreError>(batch_hashes)
        })
        .await
        .map_err(|e| SyncError::Store(StoreError::Custom(format!("header write join: {e}"))))??;
        drop(wait);

        let hard_superseded = || {
            sync_target.is_cancelled()
                || store.fcu_epoch() != sync_target.target_fcu_epoch
                || !store.is_snap_sync_active()
                || sync_target.current_rev_and_head().1.is_zero()
        };

        if pw.checkpoint_authorized {
            let checkpoint = checkpoint.ok_or(SyncError::InvalidRangeReceived)?;
            let fcu_guard = store.lock_fcu().await;
            let authorized = !sync_target.is_cancelled()
                && store.is_snap_sync_active()
                && sync_target.is_explicit_fcu_under_fcu_lock(&fcu_guard)
                && sync_target.revalidate_under_fcu_lock(store, &fcu_guard, pw.approved_rev);
            if authorized {
                store
                    .set_header_download_checkpoint_locked(fcu_guard, checkpoint)
                    .await?;
            } else {
                drop(fcu_guard);
                if hard_superseded() {
                    return Err(SyncError::TargetSuperseded);
                }
            }
        } else if hard_superseded() {
            return Err(SyncError::TargetSuperseded);
        }

        state.apply_header_contiguity(
            &batch_hashes,
            pw.next_base_parent,
            pw.next_tip,
            pw.next_contiguous,
        );
        diagnostics
            .write()
            .await
            .phase_progress
            .insert("headers_downloaded".into(), pw.next_after.saturating_sub(1));
        Ok(())
    }

    enum FetchOutcome {
        Batch(Option<Vec<HeaderSlot>>),
        Cancelled,
    }

    let mut pending_write: Option<PendingHeaderWrite> = None;
    let loads = HeaderLoads::default();
    let size = fetches.size;
    let start_fetch = |peers: &PeerHandler, start: u64| {
        let (mut peers, loads, height) = (peers.clone(), loads.clone(), head.number);
        let task = tokio::spawn(async move {
            peers
                .request_headers_at_height(start, target, height, SystemTime::now(), size, &loads)
                .await
        });
        AbortOnDropHandle::new(task)
    };

    while next <= head.number {
        if tx.is_closed() {
            return Ok(());
        }
        if sync_target.is_cancelled()
            || store.fcu_epoch() != sync_target.target_fcu_epoch
            || !store.is_snap_sync_active()
        {
            return Err(SyncError::TargetSuperseded);
        }
        let _ = peers.peer_table.prune_table();
        let write_in_flight = pending_write.take();
        // Overlap persisting the validated prior 500k-header batch into chain history concurrently
        // with fetching the next 500k-header batch from peers (bounded to 1 in-flight batch via
        // cooperative `tx.closed()` + `tokio::join!`: zero detached blocking writes even when
        // account download fails mid-write, strict sequential checkpoints!).
        let next_fetch = undecided.last().map_or(next, HeaderSlot::end);
        if !repair {
            fetches
                .align(next_fetch, head.number, |start| start_fetch(peers, start))
                .await?;
        }
        let fetch_fut = async {
            if repair {
                return Ok(FetchOutcome::Batch(Some(Vec::new())));
            }
            let mut last_downloaded = METRICS.downloaded_headers.get();
            let mut last_progress = Instant::now();
            loop {
                tokio::select! {
                    _ = tx.closed() => break Ok(FetchOutcome::Cancelled),
                    res = fetches.first() => break match res {
                        // Such as a peer table that is busy.
                        Err(SyncError::PeerHandler(err)) if err.is_recoverable() => {
                            debug!(%err, "Requesting headers failed");
                            Ok(FetchOutcome::Batch(None))
                        }
                        res => res.map(FetchOutcome::Batch),
                    },
                    _ = tokio::time::sleep(ANCHORED_HEADER_POLL_INTERVAL) => {
                        if sync_target.is_cancelled()
                            || store.fcu_epoch() != sync_target.target_fcu_epoch
                            || !store.is_snap_sync_active()
                        {
                            return Err(SyncError::TargetSuperseded);
                        }
                        let cur = METRICS.downloaded_headers.get();
                        if cur > last_downloaded {
                            last_downloaded = cur;
                            last_progress = Instant::now();
                        } else if last_progress.elapsed() >= ANCHORED_HEADER_STALL_TIMEOUT {
                            warn!(
                                next = next_fetch,
                                target = %target,
                                stalled_secs = last_progress.elapsed().as_secs(),
                                "Anchored header download made zero progress; cancelling stalled fetch"
                            );
                            break fetches.give_up_first().await.map(|()| FetchOutcome::Batch(None));
                        }
                    }
                }
            }
        };
        let persist_fut = async {
            if let Some(pw) = write_in_flight {
                flush_pending_header_write(pw, &mut state, store, diagnostics, sync_target).await?;
            }
            Ok::<_, SyncError>(())
        };
        // Wait for BOTH branches via `tokio::join!` so neither a fetch error nor consumer
        // cancellation (`tx.closed()`) can drop or detach an already-started blocking header write.
        let (fetch_res, persist_res) = tokio::join!(fetch_fut, persist_fut);
        let fetched = match (fetch_res, persist_res) {
            (Ok(fetched), Ok(())) => fetched,
            (Err(err), Ok(())) | (Ok(_), Err(err)) => return Err(err),
            (Err(fetch), Err(persist)) => return Err(SyncError::more_severe(persist, fetch)),
        };
        let batch_opt = match fetched {
            FetchOutcome::Cancelled => return Ok(()),
            FetchOutcome::Batch(b) => b,
        };
        let Some(batch) = batch_opt else {
            attempts = attempts.saturating_add(1);
            if last_progress.elapsed() >= HISTORY_PATIENCE {
                warn!(next = next_fetch, target = %target, attempts, "No peer sends the headers");
                return Err(SyncError::NoBlockHeaders);
            }
            debug!(
                next = next_fetch,
                attempts, "Anchored header batch returned empty; retrying"
            );
            tokio::select! {
                _ = tx.closed() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            continue;
        };
        let more = !batch.is_empty();
        undecided.extend(batch);
        let after = undecided.last().map_or(next, HeaderSlot::end);
        let is_last = after > head.number;
        if is_last && (more || last_headers.is_none()) {
            // By hash, as peers may not serve the head by its number any more after a reorg.
            if last_headers.is_none() {
                last_headers = request_last_headers(peers, target).await;
            }
            if let Some(last) = &last_headers {
                replace_last_headers(&mut undecided, last, next);
            }
        }
        let end = is_last.then_some(target);
        let accept_all = std::mem::take(&mut take_all);
        let slots = undecided.len();
        let link = peers.link_headers(
            &mut undecided,
            Some(parent),
            end,
            accept_all,
            &loads,
            // The end is certain, and what is before it can be found by hash.
            if is_last {
                HEADER_LINK_PATIENCE.mul_f64(0.25)
            } else {
                HEADER_LINK_PATIENCE
            },
        );
        let superseded = async {
            while !sync_target.is_cancelled()
                && store.fcu_epoch() == sync_target.target_fcu_epoch
                && store.is_snap_sync_active()
            {
                tokio::time::sleep(ANCHORED_HEADER_POLL_INTERVAL).await;
            }
        };
        let linked = tokio::select! {
            biased;
            _ = tx.closed() => return Ok(()),
            linked = link => linked,
            _ = superseded => return Err(SyncError::TargetSuperseded),
        };
        let linked = match linked {
            Err(err) if err.is_recoverable() && last_progress.elapsed() < HISTORY_PATIENCE => {
                debug!(%err, "Requesting headers again failed");
                // They are still there, and the next ones may not exist.
                repair = !undecided.is_empty();
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            linked => linked?,
        };
        repair = !linked.complete;
        attempts = 0;
        // Headers that were there before, and had to be dropped, are no progress.
        let reached_now = linked
            .headers
            .last()
            .map(|header| header.number)
            .max((linked.complete).then(|| after.saturating_sub(1)));
        if reached_now.is_some_and(|number| number > furthest) {
            furthest = reached_now.unwrap_or(furthest);
            last_progress = Instant::now();
        }
        if linked.headers.is_empty() {
            if linked.complete {
                // No more of them before these are decided.
                take_all = undecided.len() > MAX_UNDECIDED;
                repair = take_all;
                continue;
            }
            unlinked_rounds = unlinked_rounds.saturating_add(1);
            // Who disagreed before may have been right, and is needed now.
            loads.forgive();
            warn!(
                next,
                target = %target,
                slots,
                unlinked_rounds,
                "No peer has the headers that belong between those that were downloaded; retrying"
            );
            if last_progress.elapsed() >= HISTORY_PATIENCE {
                return Err(SyncError::InvalidRangeReceived);
            }
            let mut keep = None;
            if is_last && let Some(last) = &mut last_headers {
                let (right, extended) = extend_last_headers(peers, last, &state.block_hashes).await;
                if extended {
                    last_progress = Instant::now();
                }
                if right == Some(state.block_hashes.len()) || (right.is_none() && extended) {
                    replace_last_headers(&mut undecided, last, next);
                    continue;
                }
                keep = right;
            }
            // In the middle of the chain the other peers have to agree that the last header that was stored
            // is wrong, or nobody who is there may have a child of it for longer, as the one who sent it can
            // be gone. At the end what is wrong can be found by hash.
            let unsupported = !linked.parent_supported && unlinked_rounds >= 3;
            let go_back = unsupported || linked.parent_refuted && unlinked_rounds >= 2;
            if !is_last && unlinked_rounds >= 3 && (!go_back || next == 1) {
                // Those that support it may be gone as well. And genesis is never wrong, so what does not
                // follow it is. A peer is not asked again for what it has sent, so all is dropped.
                undecided.clear();
                unlinked_rounds = 0;
                repair = false;
                continue;
            }
            if !is_last && go_back {
                let first_step: usize = if cfg!(test) { 8 } else { 256 };
                let dropped = first_step.saturating_mul(4usize.saturating_pow(steps_back.min(4)));
                keep = Some(state.block_hashes.len().saturating_sub(dropped));
            }
            if let Some(keep) = keep
                && next > 1
                && approve_target(sync_target, store, peers, head, &mut approved_rev).await?
                && let Some(last) = state.step_back(keep, approved_rev).await?
            {
                (parent, next) = last;
                warn!(
                    next,
                    "The last headers stored are not of the chain; going back"
                );
                steps_back = steps_back.saturating_add(1);
                let steps = u64::from(steps_back);
                let progress = &mut diagnostics.write().await.phase_progress;
                progress.insert("header_steps_back".into(), steps);
                unlinked_rounds = 0;
                undecided.clear();
                repair = false;
                // Those found by hash are certain and need no other peers.
                if is_last && let Some(last) = &last_headers {
                    replace_last_headers(&mut undecided, last, next);
                    repair = undecided.first().is_some_and(|slot| slot.first() == next);
                    if !repair {
                        undecided.clear();
                    }
                }
                loads.forgive();
                if steps_back <= MAX_FREE_STEPS_BACK {
                    furthest = next;
                    last_progress = Instant::now();
                }
            }
            continue;
        }
        unlinked_rounds = 0;
        let Some((retained, new_parent, new_next, reached)) =
            validate_header_batch_toward_target(linked.headers, parent, next, head)
        else {
            return Err(SyncError::InvalidRangeReceived);
        };
        parent = new_parent;
        next = new_next;
        // Revalidate same-epoch target replacement before committing each durable checkpoint so a
        // competing explicit FCU replacing `sync_target` cannot have stale anchored checkpoints
        // written over it (P1-2). If a normal 12s Mainnet slot tick races with resolution or the
        // chain history header write at the SAME `fcu_epoch`, retain the persisted headers in memory
        // without advancing `HeaderDownloadCheckpoint` instead of tearing down overlapped sync.
        let (batch_hashes, next_base_parent, next_tip, next_contiguous) =
            state.plan_header_contiguity(&retained);
        let checkpoint_authorized =
            approve_target(sync_target, store, peers, head, &mut approved_rev).await?;
        pending_write = Some(PendingHeaderWrite {
            retained,
            batch_hashes,
            next_base_parent,
            next_tip,
            next_contiguous,
            checkpoint_authorized,
            approved_rev,
            next_after: next,
        });
        if reached {
            break;
        }
    }
    if tx.is_closed() {
        return Ok(());
    }
    if let Some(pw) = pending_write.take() {
        flush_pending_header_write(pw, &mut state, store, diagnostics, sync_target).await?;
    }
    if parent != target || next != head.number.saturating_add(1) {
        return Err(SyncError::InvalidRangeReceived);
    }
    info!(
        height = head.number,
        "Historical headers reached the snap pivot"
    );
    super::crash_point("before_history_anchor");
    let _ = tx.send(AnchoredHistoryResult {
        block_hashes: state.block_hashes,
        verified_base_parent: state.verified_base_parent,
        verified_tip: state.verified_tip,
        verified_canonical_anchor: state.verified_canonical_anchor,
        verified_contiguous: state.verified_contiguous,
    });
    Ok(())
}

/// Preferred maximum pivot header age (in seconds) when entering cold overlapped EthrexDB
/// snap sync. Consensus clients performing checkpoint sync commonly emit their initial
/// `forkchoiceUpdated` at a finalized checkpoint block that is already 10–20 minutes old
/// (still inside the 1536s Mainnet staleness window) while catching up the final ~64–128
/// beacon slots over the next ~60–75 seconds. Waiting within a bounded 90s window for a
/// fresher live head avoids adopting an already-aging checkpoint that would expire mid-accounts
/// and stall waiting on `anchored_history` for 8+ minutes.
const COLD_OVERLAP_PREFERRED_FRESH_AGE_SECS: u64 = 180;

/// Maximum wall time to wait for an initially missing/unfetched overlap head header before
/// falling back to sequential snap.
const OVERLAP_REPROBE_MAX_WALL_TIME: Duration = Duration::from_secs(20);

/// Maximum wall time (measured from probe entry) to wait for a consensus client performing
/// checkpoint sync to advance an already-aging initial checkpoint head (`age > 180s`) to a
/// fresh live head before falling back to the valid aging probe header.
const OVERLAP_AGING_CHECKPOINT_WAIT_MAX_WALL_TIME: Duration = Duration::from_secs(90);

/// Poll cadence inside the cold overlap probe loop.
const OVERLAP_REPROBE_RETRY_INTERVAL: Duration = Duration::from_millis(500);

fn header_is_fresh_for_cold_overlap(header: &BlockHeader, now_unix: u64) -> bool {
    let max_preferred_age = COLD_OVERLAP_PREFERRED_FRESH_AGE_SECS.min(staleness_window() / 2);
    now_unix.saturating_sub(header.timestamp) <= max_preferred_age
}

fn should_wait_for_fresher_cold_overlap_head(header: &BlockHeader, now_unix: u64) -> bool {
    header.number >= *MIN_FULL_BLOCKS
        && header.block_access_list_hash.is_none()
        && !header_is_fresh_for_cold_overlap(header, now_unix)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColdOverlapProbeOutcome {
    Ready,
    SupersededOrCancelled,
}

async fn wait_for_fcu_epoch_change(
    store: &Store,
    expected_epoch: u64,
    rx: &mut ethrex_storage::store::FcuEpochSubscription,
) {
    loop {
        if store.fcu_epoch() != expected_epoch {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Resolves the initial head header for cold overlapped EthrexDB snap sync in two strictly
/// bounded, immediately cancellable phases:
/// 1. Missing-header phase (`missing_timeout`, default 20s): fetches the current FCU head header
///    if `probe` is missing or mismatched.
/// 2. Aging-checkpoint phase (`aging_timeout`, default 90s from probe start): ONLY when we
///    already hold a matching aging/stale header AND a live shared sync target is attached,
///    waits for the consensus client to finish checkpoint catchup and emit a fresh live head,
///    atomically rebinding `(target, sync_head, probe)` only after fetching the newer header.
///
/// Always checks hard supersession / cancellation across both fresh-probe and waited-probe
/// entry paths so a superseded cycle never launches overlapped staging.
#[allow(clippy::too_many_arguments)]
async fn resolve_cold_overlap_probe(
    store: &Store,
    peers: &mut PeerHandler,
    cancel_token: &tokio_util::sync::CancellationToken,
    target: &mut super::full::SyncTargetGuard,
    sync_head: &mut H256,
    probe: &mut Option<BlockHeader>,
    missing_timeout: Duration,
    aging_timeout: Duration,
    retry_interval: Duration,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<ColdOverlapProbeOutcome, SyncError> {
    let is_hard_superseded = |store: &Store, target: &super::full::SyncTargetGuard| -> bool {
        cancel_token.is_cancelled()
            || store.fcu_epoch() != target.target_fcu_epoch
            || !store.is_snap_sync_active()
            || target.current_rev_and_head().1.is_zero()
    };

    let target_epoch = target.target_fcu_epoch;
    let mut epoch_rx = store.subscribe_fcu_epoch();
    if is_hard_superseded(store, target) {
        return Ok(ColdOverlapProbeOutcome::SupersededOrCancelled);
    }

    let probe_start = tokio::time::Instant::now();
    let mut attempts = 0usize;

    // Phase 1: Fetch missing/mismatched head header within `missing_timeout` (20s).
    if probe.as_ref().is_none_or(|h| h.hash() != *sync_head) {
        let missing_deadline = probe_start
            .checked_add(missing_timeout)
            .unwrap_or(probe_start);
        let mut phase_err: Option<SyncError> = None;
        let missing_loop = async {
            loop {
                if is_hard_superseded(store, target) {
                    break;
                }
                {
                    let auth_guard = store.lock_fcu().await;
                    if store.fcu_epoch() == target.target_fcu_epoch
                        && store.is_snap_sync_active()
                        && target.is_explicit_fcu_under_fcu_lock(&auth_guard)
                    {
                        let (cur_rev, cur_head) = target.current_rev_and_head();
                        if cur_rev != target.target_rev && !cur_head.is_zero() {
                            target.rebind_target(cur_rev, cur_head);
                            *sync_head = cur_head;
                        }
                    }
                }
                if let Some(hdr) =
                    fetch_cold_overlap_header(store, peers, *sync_head, &mut attempts).await?
                {
                    *probe = Some(hdr);
                    break;
                }
                tokio::time::sleep(retry_interval).await;
            }
            Ok::<(), SyncError>(())
        };
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                return Ok(ColdOverlapProbeOutcome::SupersededOrCancelled);
            }
            _ = wait_for_fcu_epoch_change(store, target_epoch, &mut epoch_rx) => {
                return Ok(ColdOverlapProbeOutcome::SupersededOrCancelled);
            }
            _ = tokio::time::sleep_until(missing_deadline) => {}
            res = missing_loop => {
                if let Err(err) = res {
                    phase_err = Some(err);
                }
            }
        }
        if is_hard_superseded(store, target) {
            return Ok(ColdOverlapProbeOutcome::SupersededOrCancelled);
        }
        if let Some(err) = phase_err {
            return Err(err);
        }
        if probe.as_ref().is_none_or(|h| h.hash() != *sync_head) {
            info!(
                %sync_head,
                attempts,
                timeout_secs = missing_timeout.as_secs(),
                "Cold EthrexDB overlap probe did not obtain head header within timeout; falling back to sequential snap"
            );
            return Ok(ColdOverlapProbeOutcome::Ready);
        }
    }

    // Phase 2: If we hold an aging/stale checkpoint header and a live shared target is attached,
    // wait up to `aging_timeout` (90s from probe start) for the CL to finish checkpoint sync and
    // deliver a fresh live tip.
    if target.has_shared_target()
        && let Some(ref aging) = *probe
        && aging.hash() == *sync_head
        && should_wait_for_fresher_cold_overlap_head(aging, current_unix_time())
    {
        let aging_deadline = probe_start
            .checked_add(aging_timeout)
            .unwrap_or(probe_start);
        info!(
            pivot_number = aging.number,
            pivot_age_s = current_unix_time().saturating_sub(aging.timestamp),
            max_wait_secs = aging_timeout.as_secs(),
            "Cold EthrexDB overlap probe received aging head; waiting for live head"
        );
        // The chain below that head is needed in any case, so its headers use the time.
        let (early_head, early_target, early_peers) =
            (aging.clone(), target.clone(), peers.clone());
        let (tx, until_live) = tokio::sync::oneshot::channel();
        let early = Box::pin(early_history(
            early_peers,
            store,
            &early_head,
            diagnostics,
            &early_target,
            tx,
        ));
        let mut phase_err: Option<SyncError> = None;
        let aging_loop = async {
            loop {
                if is_hard_superseded(store, target) {
                    break;
                }
                let latest_rev_head = {
                    let auth_guard = store.lock_fcu().await;
                    if store.fcu_epoch() == target.target_fcu_epoch
                        && store.is_snap_sync_active()
                        && target.is_explicit_fcu_under_fcu_lock(&auth_guard)
                    {
                        let (cur_rev, cur_head) = target.current_rev_and_head();
                        if cur_rev != target.target_rev && !cur_head.is_zero() {
                            Some((cur_rev, cur_head))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some((cur_rev, cur_head)) = latest_rev_head {
                    if cur_head == *sync_head {
                        target.rebind_target(cur_rev, cur_head);
                    } else if let Some(hdr) =
                        fetch_cold_overlap_header(store, peers, cur_head, &mut attempts).await?
                    {
                        let wait_more =
                            should_wait_for_fresher_cold_overlap_head(&hdr, current_unix_time());
                        let hdr_number = hdr.number;
                        let hdr_age_s = current_unix_time().saturating_sub(hdr.timestamp);
                        // Atomically advance `(target, sync_head, probe)` only after `cur_head`'s
                        // header is in hand so hitting `aging_deadline` mid-fetch can never leave
                        // `probe` mismatched with `sync_head`.
                        target.rebind_target(cur_rev, cur_head);
                        *sync_head = cur_head;
                        *probe = Some(hdr);
                        if !wait_more {
                            info!(
                                pivot_number = hdr_number,
                                pivot_age_s = hdr_age_s,
                                waited_ms = probe_start.elapsed().as_millis(),
                                "Cold EthrexDB overlap probe adopted fresh live head"
                            );
                            break;
                        }
                        continue;
                    }
                }
                tokio::time::sleep(retry_interval).await;
            }
            Ok::<(), SyncError>(())
        };
        let wait = async {
            let superseded = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => true,
                _ = wait_for_fcu_epoch_change(store, target_epoch, &mut epoch_rx) => true,
                _ = tokio::time::sleep_until(aging_deadline) => false,
                res = aging_loop => {
                    if let Err(err) = res {
                        phase_err = Some(err);
                    }
                    false
                }
            };
            // Ends the early download, after a write that has begun.
            drop(until_live);
            superseded
        };
        let (superseded, early) = tokio::join!(wait, early);
        if let Err(err) = early {
            phase_err = Some(match phase_err {
                Some(other) => SyncError::more_severe(other, err),
                None => err,
            });
        }
        if superseded {
            return phase_err.map_or(Ok(ColdOverlapProbeOutcome::SupersededOrCancelled), Err);
        }
        if is_hard_superseded(store, target) {
            return Ok(ColdOverlapProbeOutcome::SupersededOrCancelled);
        }
        if let Some(err) = phase_err {
            return Err(err);
        }
        if let Some(ref hdr) = *probe
            && should_wait_for_fresher_cold_overlap_head(hdr, current_unix_time())
        {
            info!(
                pivot_number = hdr.number,
                pivot_age_s = current_unix_time().saturating_sub(hdr.timestamp),
                waited_secs = probe_start.elapsed().as_secs(),
                attempts,
                "Cold EthrexDB overlap probe did not receive a fresher head within timeout; proceeding with available probe header"
            );
        }
    }

    if is_hard_superseded(store, target) {
        return Ok(ColdOverlapProbeOutcome::SupersededOrCancelled);
    }
    Ok(ColdOverlapProbeOutcome::Ready)
}

async fn fetch_cold_overlap_header(
    store: &Store,
    peers: &mut PeerHandler,
    head_hash: H256,
    attempts: &mut usize,
) -> Result<Option<BlockHeader>, SyncError> {
    let store_for_read = store.clone();
    let local_hdr =
        tokio::task::spawn_blocking(move || store_for_read.get_block_header_by_hash(head_hash))
            .await??;
    if let Some(hdr) = local_hdr
        && hdr.hash() == head_hash
    {
        return Ok(Some(hdr));
    }
    if let Some(pending) = store.get_pending_block(head_hash).await?
        && pending.header.hash() == head_hash
    {
        return Ok(Some(pending.header));
    }
    *attempts = attempts.saturating_add(1);
    if let Ok(HeaderFetchOutcome::Headers(headers)) = peers
        .request_block_headers_from_hash(head_hash, BlockRequestOrder::NewToOld)
        .await
        && let Some(hdr) = headers.into_iter().find(|h| h.hash() == head_hash)
    {
        return Ok(Some(hdr));
    }
    Ok(None)
}

fn eligible_probe(header: &BlockHeader, target: H256) -> bool {
    header.hash() == target
        && header.number >= *MIN_FULL_BLOCKS
        && header.block_access_list_hash.is_none()
        && !block_is_stale(header)
}

#[cfg(all(test, feature = "ethrexdb"))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_overlapped_snap_cycle(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    head: BlockHeader,
    store: &Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    let target = head.hash();
    run_overlapped_snap_cycle_toward(peers, blockchain, head, target, store, datadir, diagnostics)
        .await
        .map(drop)
}

/// Starts on the pivot `head` while the consensus client follows `target`. Returns whether a pivot
/// was published.
#[cfg(all(test, feature = "ethrexdb"))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_overlapped_snap_cycle_toward(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    head: BlockHeader,
    target: H256,
    store: &Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<bool, SyncError> {
    struct ResetGuard<'a>(&'a Store, bool);
    impl Drop for ResetGuard<'_> {
        fn drop(&mut self) {
            self.0.set_snap_sync_active(self.1);
        }
    }
    let _active = ResetGuard(store, store.is_snap_sync_active());
    store.set_snap_sync_active(true);
    let target = super::full::SyncTargetGuard::from_epoch(store.fcu_epoch(), target);
    run_overlapped_snap_cycle_with_target(
        peers,
        blockchain,
        None,
        SnapVersion::Auto,
        head,
        store,
        datadir,
        diagnostics,
        &target,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_overlapped_snap_cycle_with_target(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    publication_cleanup: Option<(
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicBool>,
    )>,
    snap_version: SnapVersion,
    head: BlockHeader,
    store: &Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
) -> Result<bool, SyncError> {
    let (tx, hashes) = tokio::sync::oneshot::channel();
    let mut history_peers = peers.clone();
    let mut state =
        SnapBlockSyncState::with_max_reorg_depth(store.clone(), blockchain.options.max_reorg_depth)
            .with_target(target.clone())
            .with_snap_version(snap_version);
    if let Some((snap_enabled, snap_recovery)) = publication_cleanup {
        state = state.with_publication_cleanup(snap_enabled, snap_recovery, blockchain.clone());
    }
    let pending = PendingHistory {
        head: head.clone(),
        hashes,
    };
    info!(
        height = head.number,
        "Downloading snap/1 accounts alongside historical headers"
    );
    // Boxed, as both are large: together they overflow the 2 MiB stack of a thread in debug builds.
    let history = Box::pin(anchored_history(
        &mut history_peers,
        store,
        &head,
        diagnostics,
        target,
        tx,
    ));
    // History errors close the sender. Drain account file writers before
    // returning, so a new cycle cannot race the previous cycle's writes.
    let (history, accounts) = tokio::join!(
        history,
        Box::pin(snap_sync_with_history(
            peers,
            store,
            &mut state,
            blockchain,
            datadir,
            diagnostics,
            target,
            Some(pending),
        ))
    );
    overlapped_cycle_result(history, accounts)
}

/// Result of a cycle that downloads headers and state side by side: whether it published a pivot.
///
/// If both sides fail, an error that must not be retried comes first and a failure of this machine
/// second, then the error of `history`. If that leaves a superseded target, the cycle ends without
/// an error, as the next one starts over with the new target anyway.
fn overlapped_cycle_result(
    history: Result<(), SyncError>,
    state: Result<bool, SyncError>,
) -> Result<bool, SyncError> {
    let published = *state.as_ref().unwrap_or(&false);
    let failure = match (history.err(), state.err()) {
        (Some(history), Some(state)) => Some(SyncError::more_severe(history, state)),
        (history, state) => history.or(state),
    };
    match failure {
        None => Ok(published),
        Some(SyncError::TargetSuperseded) => Ok(false),
        Some(err) => Err(err),
    }
}

/// Combines the final build with the authorization of its pivot, which run side by side. Returns
/// `None` if the target was superseded, which must not hide that the build failed.
fn build_and_authorization<B, A>(
    build: Result<B, SyncError>,
    authorization: Result<Option<A>, SyncError>,
) -> Result<Option<(B, A)>, SyncError> {
    match (build, authorization) {
        (Ok(build), Ok(authorization)) => Ok(authorization.map(|a| (build, a))),
        (Err(build), Err(authorization)) => {
            warn!(%build, %authorization, "Both the final build and the pivot authorization failed");
            Err(SyncError::more_severe(build, authorization))
        }
        (Err(err), Ok(_)) | (Ok(_), Err(err)) => Err(err),
    }
}

async fn write_guarded_snap_checkpoint(
    store: &Store,
    cancel_token: &tokio_util::sync::CancellationToken,
    target: &super::full::SyncTargetGuard,
    active_rev: u64,
    checkpoint: H256,
) -> Result<bool, SyncError> {
    let fcu_guard = store.lock_fcu().await;
    if cancel_token.is_cancelled()
        || !store.is_snap_sync_active()
        || !target.is_explicit_fcu_under_fcu_lock(&fcu_guard)
        || !target.revalidate_under_fcu_lock(store, &fcu_guard, active_rev)
    {
        return Ok(false);
    }
    store
        .set_header_download_checkpoint_locked(fcu_guard, checkpoint)
        .await?;
    Ok(true)
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]
/// Performs snap sync cycle - fetches state via snap protocol while downloading blocks in parallel
pub(crate) async fn sync_cycle_snap_with_target(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    snap_enabled: Arc<std::sync::atomic::AtomicBool>,
    snap_recovery_in_progress: Arc<std::sync::atomic::AtomicBool>,
    is_escalation_attempt: bool,
    snap_version: SnapVersion,
    cancel_token: tokio_util::sync::CancellationToken,
    sync_head: H256,
    probe: Option<BlockHeader>,
    store: Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: super::full::SyncTargetGuard,
) -> Result<(), SyncError> {
    if store.is_canonical_wal_sync_pending() {
        // A prior snap pivot publication committed to chain history but failed WAL fsync;
        // confirm canonical WAL durability before starting any new snap cycle or fallback path.
        let store_for_wal = store.clone();
        tokio::task::spawn_blocking(move || store_for_wal.confirm_canonical_wal_sync()).await??;
    }
    // Require an explicit Engine API FCU matching THIS cycle's target before downloading or
    // checkpointing Snap headers: neither a non-explicit `newPayload` download hint nor a racing
    // explicit FCU for an unrelated competing branch is authorized to drive this cycle's writes.
    let mut sync_head = sync_head;
    let mut probe = probe;
    // Attach the syncer's cancellation token BEFORE branching into overlapped vs sequential Snap
    // so overlapped Snap honors sync cancellation identically to sequential Snap (P1-3).
    let mut target = target.with_cancel_token(cancel_token.clone());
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
                probe = None;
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
    // `state_sync_active` and `state_sync_needs_trie_nodes` immediately. For uncommitted
    // Full->Snap escalation preflight, defer updating them until destructive invalidation
    // actually commits so an aborted preflight never leaves warm-start slices suppressed on
    // pre-Amsterdam chains.
    let desired_needs_trie_nodes = crate::sync_manager::state_sync_needs_trie_nodes(
        true,
        snap_version,
        &store.get_chain_config(),
        crate::utils::current_unix_time(),
    );
    if !uncommitted_escalation {
        blockchain.set_state_sync_active(true);
        blockchain.set_state_sync_needs_trie_nodes(desired_needs_trie_nodes);
    }

    // Enable concurrent anchored header + flat account download on cold EthrexDB snap sync.
    // A restart goes on that way from the headers and the state stored before, as long as many headers
    // are missing. With most of them there, and in recoveries, the sequential path resumes with full
    // preflight checks.
    if store.is_inline_merkle_v2()
        && !uncommitted_escalation
        && !snap_recovery_in_progress.load(Ordering::Acquire)
        && !store.is_snap_recovery_in_progress()?
        && store.get_latest_block_number()? == 0
        && !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|v| !v.is_empty())
    {
        let manifest_exists = datadir
            .join(FLAT_STAGING_DIR_NAME)
            .join("manifest.bin")
            .try_exists()
            .map_err(|e| SyncError::FileSystem(format!("check flat staging manifest: {e}")))?;
        let checkpoint = store.get_header_download_checkpoint().await?.is_some();
        let resumed = manifest_exists || checkpoint;
        let stored_headers = store.staged_canonical_tip().map(|(number, _)| number);
        // Without rows of its headers, what a checkpoint covers has to be checked first.
        if !checkpoint || stored_headers.is_some() {
            if matches!(
                resolve_cold_overlap_probe(
                    &store,
                    peers,
                    &cancel_token,
                    &mut target,
                    &mut sync_head,
                    &mut probe,
                    OVERLAP_REPROBE_MAX_WALL_TIME,
                    OVERLAP_AGING_CHECKPOINT_WAIT_MAX_WALL_TIME,
                    OVERLAP_REPROBE_RETRY_INTERVAL,
                    diagnostics,
                )
                .await?,
                ColdOverlapProbeOutcome::SupersededOrCancelled
            ) {
                return Ok(());
            }
            let many_missing = |head: &BlockHeader| {
                let missing = head.number.saturating_sub(stored_headers.unwrap_or(0));
                !resumed || missing >= MISSING_HEADERS_TO_OVERLAP
            };
            if let Some(head) = probe.filter(|h| eligible_probe(h, sync_head) && many_missing(h)) {
                let published = run_overlapped_snap_cycle_with_target(
                    peers,
                    blockchain.clone(),
                    Some((snap_enabled.clone(), snap_recovery_in_progress.clone())),
                    snap_version,
                    head,
                    &store,
                    datadir,
                    diagnostics,
                    &target,
                )
                .await?;
                if published {
                    if let Err(err) = store.clear_snap_state().await {
                        warn!(
                            "Post-snap clear_snap_state maintenance failed (pivot already published): {err}"
                        );
                    }
                    crate::sync::complete_snap_to_full_transition(
                        &snap_enabled,
                        Some(&snap_recovery_in_progress),
                        &store,
                        &blockchain,
                    );
                }
                return Ok(());
            }
        }
    }

    sequential_snap(
        peers,
        blockchain,
        snap_enabled,
        snap_recovery_in_progress,
        is_escalation_attempt,
        uncommitted_escalation,
        desired_needs_trie_nodes,
        snap_version,
        cancel_token,
        sync_head,
        store,
        datadir,
        diagnostics,
        target,
    )
    .await
}

/// Returns `true` when the store already holds a nonzero canonical chain AND (on hybrid EthrexDB
/// Format v6) `anchor_hash` descends from a local block whose exact state is still retained above
/// EthrexDB's rollback floor. When a fork diverges below EthrexDB's rollback floor, returning
/// `false` prevents `sync_cycle_snap` from bouncing back to `FullSync` in an infinite loop and
/// allows SnapSync to install a fresh pivot state base on the target fork.
fn sync_head_has_available_state_base(store: &Store, anchor_hash: H256) -> Result<bool, SyncError> {
    let latest = store.get_latest_block_number()?;
    if latest == 0 {
        return Ok(false);
    }
    if !store.is_inline_merkle_v2() {
        return Ok(store
            .get_block_header(latest)?
            .is_some_and(|hdr| store.has_block_state(&hdr).unwrap_or(false)));
    }
    let floor = store.inline_merkle_v2_rollback_floor().unwrap_or(0);
    let mut cursor = anchor_hash;
    while let Some(hdr) = store.get_block_header_by_hash(cursor)? {
        // Require EXECUTABLE (extendable above the rollback floor), not merely readable below the
        // sealed floor, so a readable-but-sealed ancestor can never bounce back into FullSync.
        if hdr.number >= floor
            && store.inline_merkle_v2_can_extend_block(hdr.number, cursor, hdr.state_root)
        {
            return Ok(true);
        }
        if hdr.number < floor {
            return Ok(false);
        }
        if store.get_canonical_block_hash_sync(hdr.number)? == Some(cursor) {
            // Reached the canonical chain at a block whose state is no longer extendable.
            return Ok(false);
        }
        if hdr.number == 0 {
            return Ok(false);
        }
        cursor = hdr.parent_hash;
    }
    Ok(false)
}

/// Returns `true` ONLY when switching from SnapSync to FullSync is safe because an executable
/// local state base exists AND this snap cycle was NOT entered specifically to recover from
/// `SyncError::StateUnrecoverable`.
///
/// Prevents infinite `FullSync -> StateUnrecoverable -> SnapSync -> FullSync` oscillation on
/// short chains (`< MIN_FULL_BLOCKS`) when a node's durable/sealed tip diverges from the target
/// fork below its rollback floor.
pub(crate) fn can_fallback_to_full_sync(
    store: &Store,
    anchor_hash: H256,
    target_height: u64,
    force_snap_recovery: bool,
) -> Result<bool, SyncError> {
    if force_snap_recovery || store.is_canonical_wal_sync_pending() {
        return Ok(false);
    }
    if sync_head_has_available_state_base(store, anchor_hash)? {
        return Ok(true);
    }
    if target_height < *MIN_FULL_BLOCKS {
        let latest = store.get_latest_block_number()?;
        if latest == 0 && store.inline_merkle_v2_rollback_floor().unwrap_or(0) == 0 {
            let genesis_state_available = store
                .get_block_header(0)?
                .is_some_and(|hdr| store.has_block_state(&hdr).unwrap_or(false));
            return Ok(genesis_state_available);
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn sequential_snap(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    snap_enabled: Arc<std::sync::atomic::AtomicBool>,
    snap_recovery_in_progress: Arc<std::sync::atomic::AtomicBool>,
    is_escalation_attempt: bool,
    uncommitted_escalation: bool,
    desired_needs_trie_nodes: bool,
    snap_version: SnapVersion,
    cancel_token: tokio_util::sync::CancellationToken,
    sync_head: H256,
    store: Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: super::full::SyncTargetGuard,
) -> Result<(), SyncError> {
    // Request all block headers between the current head and the sync head
    // We will begin from the current head so that we download the earliest state first
    // This step is not parallelized
    let mut target = target.with_cancel_token(cancel_token.clone());
    let mut block_sync_state =
        SnapBlockSyncState::with_max_reorg_depth(store.clone(), blockchain.options.max_reorg_depth)
            .with_target(target.clone())
            .with_persist_checkpoint(!uncommitted_escalation)
            .with_snap_version(snap_version)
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
    //    `HEADERS`, `PENDING_BLOCKS`, or via P2P hash lookups when `current_head_number > 0`)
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
                // The forward download below cannot tell that the target is lower than the
                // checkpoint, so one peer that fails must not skip this check.
                None if current_head_number > 0 => {
                    request_enough_headers_below(peers.clone(), &store, &target, sync_head, 1)
                        .await
                        .into_iter()
                        .next()
                }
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
        let can_fallback =
            should_fallback_to_full_sync(&store, true, target_hdr.number, recovery_active)?
                && (!store.is_inline_merkle_v2()
                    || can_fallback_to_full_sync(
                        &store,
                        sync_head,
                        target_hdr.number,
                        recovery_active,
                    )?);
        if can_fallback {
            if store.is_canonical_wal_sync_pending() {
                // A prior snap pivot publication committed to chain history but failed WAL
                // fsync; confirm WAL durability before discarding staging or reopening FullSync.
                let store_for_wal = store.clone();
                tokio::task::spawn_blocking(move || store_for_wal.confirm_canonical_wal_sync())
                    .await??;
            }
            if store.is_inline_merkle_v2() && store.get_latest_block_number()? > 0 {
                let staging_dir = datadir.join(FLAT_STAGING_DIR_NAME);
                if let Err(err) = crate::sync::flat_staging::retire_and_delete_staging_dir_async(
                    staging_dir,
                    cancel_token.clone(),
                )
                .await
                {
                    warn!(
                        error = %err,
                        "Failed to retire snap1_flat_staging during local-head FullSync fallback"
                    );
                }
            }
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
                if let Err(e) = store.clear_snap_state_locked(_fcu_guard).await {
                    warn!(
                        "Failed to clear stale snap state during local-head FullSync fallback; preserving Snap: {e}"
                    );
                    return Err(e.into());
                }
                crate::sync::complete_snap_to_full_transition(
                    &snap_enabled,
                    None,
                    &store,
                    &blockchain,
                );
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
    let mut anchor_mismatches = 0u64;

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
        METRICS
            .current_step
            .set(CurrentStepValue::DownloadingHeaders);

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
                // If we failed to fetch headers starting from a persisted non-genesis checkpoint
                // (e.g. checkpoint sits above `sync_head` when `pending_block` is absent, or on
                // an abandoned fork), rewind the persisted checkpoint before aborting so the next
                // sync cycle makes monotonic progress instead of repeating the same unreachable
                // height forever.
                if current_head_number > 0 {
                    let rewind_steps = current_head_number.min(64);
                    for _ in 0..rewind_steps {
                        let Some(cur_hdr) = store.get_block_header_by_hash(current_head)? else {
                            break;
                        };
                        if block_sync_state.block_hashes.last() == Some(&current_head) {
                            block_sync_state.block_hashes.pop();
                        }
                        current_head = cur_hdr.parent_hash;
                        current_head_number = current_head_number.saturating_sub(1);
                    }
                    if block_sync_state.persist_checkpoint
                        && !write_guarded_snap_checkpoint(
                            &store,
                            &cancel_token,
                            &target,
                            active_rev,
                            current_head,
                        )
                        .await?
                    {
                        info!(
                            sync_head = %active_sync_head,
                            "Skipping failed-fetch Snap checkpoint rewind: target superseded or inactive"
                        );
                        return Ok(());
                    }
                    warn!(
                        rewound_to_num = current_head_number,
                        rewound_to_hash = %current_head,
                        "Rewound snap header checkpoint after {attempts} failed fetch attempts"
                    );
                } else {
                    warn!(
                        "Sync failed to find target block header after {attempts} attempts, aborting to wait for a newer sync head"
                    );
                }
                return Ok(());
            }
            attempts = attempts.saturating_add(1);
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
            if block_sync_state.block_hashes.last() == Some(&current_head) {
                block_sync_state.block_hashes.pop();
            }
            current_head = first_block_parent_hash;
            current_head_number = current_head_number.saturating_sub(1);
            anchor_mismatches = 0;
            continue;
        }
        if first_block_hash != current_head || first_block_number != current_head_number {
            anchor_mismatches = anchor_mismatches.saturating_add(1);
            if first_block_number == current_head_number
                && current_head_number > 0
                && anchor_mismatches >= 2
            {
                if let Some(cur_header) = store.get_block_header_by_hash(current_head)? {
                    warn!(
                        expected_hash = %current_head,
                        expected_num = current_head_number,
                        got_hash = %first_block_hash,
                        parent_hash = %cur_header.parent_hash,
                        "Persisted snap header checkpoint diverges from peer chain; rewinding to parent"
                    );
                    if block_sync_state.block_hashes.last() == Some(&current_head) {
                        block_sync_state.block_hashes.pop();
                    }
                    current_head = cur_header.parent_hash;
                    current_head_number = current_head_number.saturating_sub(1);
                    if block_sync_state.persist_checkpoint
                        && !write_guarded_snap_checkpoint(
                            &store,
                            &cancel_token,
                            &target,
                            active_rev,
                            current_head,
                        )
                        .await?
                    {
                        info!(
                            sync_head = %active_sync_head,
                            "Skipping diverged Snap checkpoint rewind: target superseded or inactive"
                        );
                        return Ok(());
                    }
                    anchor_mismatches = 0;
                    continue;
                }
                warn!(
                    expected_hash = %current_head,
                    expected_num = current_head_number,
                    "Missing local header for diverged snap checkpoint; aborting sync cycle"
                );
                return Ok(());
            }
            if anchor_mismatches >= MAX_HEADER_FETCH_ATTEMPTS {
                warn!(
                    expected_hash = %current_head,
                    expected_num = current_head_number,
                    got_hash = %first_block_hash,
                    got_num = first_block_number,
                    "Header batch anchoring failed {anchor_mismatches} times; aborting sync cycle"
                );
                return Ok(());
            }
            warn!(
                expected_hash = %current_head,
                expected_num = current_head_number,
                got_hash = %first_block_hash,
                got_num = first_block_number,
                anchor_mismatches,
                "Received header batch not anchored at current_head; retrying"
            );
            continue;
        }
        anchor_mismatches = 0;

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
            && block.header.number == last_block_number.saturating_add(1)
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
            block_headers.drain(index.saturating_add(1)..);
        }

        if !headers_form_contiguous_chain(&block_headers) {
            warn!("Received non-contiguous header batch in sequential_snap; retrying");
            continue;
        }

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
        let anchor_hash = block_headers
            .first()
            .map(BlockHeader::hash)
            .unwrap_or(current_head);
        let can_fallback = should_fallback_to_full_sync(
            &store,
            sync_head_found,
            fallback_height,
            recovery_active,
        )? && (!store.is_inline_merkle_v2()
            || can_fallback_to_full_sync(&store, anchor_hash, fallback_height, recovery_active)?);
        if can_fallback {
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
                    if let Err(e) = store.clear_snap_state_locked(_fcu_guard).await {
                        warn!(
                            "Failed to clear stale snap state during short-chain FullSync fallback; preserving Snap: {e}"
                        );
                        return Err(e.into());
                    }
                    crate::sync::complete_snap_to_full_transition(
                        &snap_enabled,
                        None,
                        &store,
                        &blockchain,
                    );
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

        // Update current fetch head from the actual final retained header.
        let Some(final_header) = block_headers.last() else {
            continue;
        };
        current_head = final_header.hash();
        current_head_number = final_header.number;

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
            let (batch_hashes, next_base_parent, next_tip, next_contiguous) =
                block_sync_state.plan_header_contiguity(&headers_vec);
            if rev_changed && prev_persist_checkpoint {
                // Target revision moved mid-fetch: keep downloaded headers in `HEADERS` and
                // memory without advancing `HeaderDownloadCheckpoint` until the new revision is
                // stable or preflight-verified, while preserving incrementally verified
                // contiguity so `ensure_contiguous_pivot_chain` stays O(1) instead of rescanning
                // 26M+ headers one-by-one from chain history.
                let wait = Wait::HeaderCommit.start();
                store_downloaded_headers(&store, headers_vec).await?;
                drop(wait);
                block_sync_state.apply_header_contiguity(
                    &batch_hashes,
                    next_base_parent,
                    next_tip,
                    next_contiguous,
                );
            } else {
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
                        // and verified contiguity in memory without advancing
                        // `HeaderDownloadCheckpoint`, and if `sync_head_found` is already true,
                        // exit into preflight instead of chasing advancing FCUs forever.
                        block_sync_state.apply_header_contiguity(
                            &batch_hashes,
                            next_base_parent,
                            next_tip,
                            next_contiguous,
                        );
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
                u64::try_from(block_sync_state.block_hashes.len()).unwrap_or(u64::MAX),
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
    let (mut approved_rev, verified_chain_for_promotion, mut fresh_viability_header, pivot_header) = {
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
        if !uncommitted_escalation && anchor_height == 0 && store.get_latest_block_number()? == 0 {
            // A resumed sync only had the headers downloaded since. With all of them the
            // publication checks the chain in parallel instead of walking back to genesis.
            block_sync_state.install_checked_chain(&verified_chain, &pivot_header)?;
            stage_checked_chain(&store, &verified_chain).await?;
        }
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
        let Some(viability_header) = resolve_escalation_viability_header(
            uncommitted_escalation,
            &pivot_header,
            target.current_head(),
            |head| request_replacement_pivot_headers(peers.clone(), &store, &target, head),
        )
        .await
        else {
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
            pivot_header,
        )
    };

    // A cycle pinned to snap/2 needs a pivot snap/2 can sync and a snap/2 peer to sync it from.
    // Check both before draining persistence and taking `Store::lock_fcu` for the destructive
    // invalidation below, so a cycle that cannot run fails while a node escalating from full sync
    // still has the journal and state it follows the chain with. The wait for a peer runs outside
    // the lock, and the revalidation under it below still decides whether the cycle goes ahead.
    ensure_snap2_can_sync(snap_version, &fresh_viability_header)?;
    let (snap2_offer, peers_rotated_for_snap) = if snap_version == SnapVersion::V2 {
        let peer_handler: &PeerHandler = peers;
        let preflight = preflight_snap2_recovery(
            &blockchain,
            store.is_inline_merkle_v2() && uncommitted_escalation,
            move || {
                let _ = peer_handler.peer_table.disconnect_non_snap2_peers();
            },
            move || snap2_peer_available(peer_handler),
            &store,
            &target,
            &cancel_token,
        )
        .await?;
        let (offer, rotated_peers) = match preflight {
            Snap2Preflight::Ready {
                offer,
                rotated_peers,
            } => (offer, rotated_peers),
            Snap2Preflight::Aborted => {
                info!(
                    %sync_head,
                    approved_rev,
                    "Aborting Snap reconstruction while waiting for a snap/2 peer: cycle cancelled, superseded by an authoritative FCU, or its sync target cleared"
                );
                if uncommitted_escalation {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            }
        };
        // The wait outlives slots, and each slot moves the sync target to a new revision in the
        // same epoch. Prove the pivot is an ancestor of the newest target, and find the fresh
        // pivot that target leaves the cycle, before the revalidation under `Store::lock_fcu`
        // below compares against that revision. Only the target moved above the pivot, so
        // `verified_chain` from `anchor_height` to the pivot, and with it the `max_reorg_depth`
        // check above, still hold; the viability header's staleness is rechecked under the lock.
        let viability_peers = peers.clone();
        let reproof = reprove_after_snap2_wait(
            &store,
            peers,
            &target,
            &pivot_header,
            uncommitted_escalation,
            Snap2Approval {
                approved_rev,
                viability_header: fresh_viability_header,
                offer,
            },
            |head| {
                request_replacement_pivot_headers(viability_peers.clone(), &store, &target, head)
            },
        )
        .await?;
        match reproof {
            Snap2Reproof::Approved(approval) => {
                let approval = *approval;
                approved_rev = approval.approved_rev;
                fresh_viability_header = approval.viability_header;
                ensure_snap2_can_sync(snap_version, &fresh_viability_header)?;
                (approval.offer, rotated_peers)
            }
            Snap2Reproof::CompetingBranch => {
                warn!(
                    pivot_number = pivot_header.number,
                    "Aborting Snap reconstruction: the sync target moved to a competing branch while waiting for a snap/2 peer"
                );
                if uncommitted_escalation {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            }
            Snap2Reproof::Inconclusive => {
                warn!(
                    pivot_number = pivot_header.number,
                    "Aborting Snap reconstruction: pivot ancestry not verified against the sync target that arrived while waiting for a snap/2 peer"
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
            Snap2Reproof::NoFreshPivot => {
                warn!(
                    pivot_number = pivot_header.number,
                    pivot_timestamp = pivot_header.timestamp,
                    %sync_head,
                    "Aborting Snap reconstruction: the sync target that arrived while waiting for a snap/2 peer leaves no fresh pivot to replace the stale one"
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
        }
    } else {
        (None, false)
    };

    // Drain persistence FIRST, then acquire `Store::lock_fcu` and revalidate `(approved_rev,
    // fcu_epoch, cancel, snap_sync_active, prospective pivot freshness)` immediately before
    // destructive invalidation (holding `fcu_guard` through the blocking invalidation transaction)
    // so a competing explicit FCU or staleness expiry during draining can never cause stale invalidation.
    store.wait_for_persistence_idle().await?;
    // The last snap/2 peer can leave while the pivot is reproven or persistence drains. Ask again
    // outside `Store::lock_fcu`, so a cycle with no snap/2 peer left fails here, withdrawing the
    // snap offer, instead of dropping the journal and then timing out waiting for one.
    let peer_handler: &PeerHandler = peers;
    check_snap2_peer_before_recovery(snap_version, move || snap2_peer_available(peer_handler))
        .await?;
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
    let on_invalidated = enter_snap_recovery_on_commit(
        blockchain.clone(),
        snap_recovery_in_progress.clone(),
        snap_enabled.clone(),
        desired_needs_trie_nodes,
        snap2_offer.as_ref().map(Snap2Offer::commit_handle),
    );
    enter_snap_recovery(
        &store,
        invalidation_guard,
        snap_version,
        &fresh_viability_header,
        on_invalidated,
    )
    .await?;
    // Recovery committed and kept the offer, so dropping it withdraws nothing.
    drop(snap2_offer);
    // Synced EthrexDB nodes withhold snap capabilities during normal operation; rotate existing
    // non-snap peers once snap-recovery escalation commits so slots open immediately for fresh
    // snap-negotiated connections even if the peer table is full, unless the snap/2 peer wait
    // already did.
    if store.is_inline_merkle_v2() && uncommitted_escalation && !peers_rotated_for_snap {
        let _ = peers.peer_table.disconnect_non_snap_peers();
    }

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
    crate::sync::complete_snap_to_full_transition(
        &snap_enabled,
        Some(&snap_recovery_in_progress),
        &store,
        &blockchain,
    );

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
    snap_sync_with_history(
        peers,
        store,
        block_sync_state,
        blockchain,
        datadir,
        diagnostics,
        target,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn snap_sync_with_history(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    blockchain: Arc<Blockchain>,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
    mut pending: Option<PendingHistory>,
) -> Result<bool, SyncError> {
    // P1-2 / P1-3: Serialize behind any detached blocking builder or shard writers from an
    // externally cancelled prior cycle on this `datadir` before touching staging or `store`.
    wait_for_snap_cycle_barrier(datadir).await;

    let mut pivot_header = if let Some(history) = &pending {
        history.head.clone()
    } else {
        let hash = block_sync_state
            .block_hashes
            .last()
            .ok_or(SyncError::NoBlockHeaders)?;
        store
            .get_block_header_by_hash(*hash)?
            .ok_or(SyncError::CorruptDB)?
    };

    while block_is_stale(&pivot_header) {
        if let Some(history) = pending.take() {
            let hist = history
                .hashes
                .await
                .map_err(|_| SyncError::NoBlockHeaders)?;
            block_sync_state.install_anchored_history(hist);
        }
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

    let code_hashes_snapshot_dir = get_code_hashes_snapshots_dir(datadir);
    async_fs::ensure_dir_exists(&code_hashes_snapshot_dir).await?;

    // Create collector to store code hashes in files
    let mut code_hash_collector: CodeHashCollector =
        CodeHashCollector::new(code_hashes_snapshot_dir.clone());

    // EIP-8189: "if both snap/1 and snap/2 are supported, it should use either
    // snap/1 or snap/2 for state sync; running both simultaneously is not
    // recommended". snap/2 needs access lists, so it needs a post-Amsterdam
    // pivot and a peer that speaks it.
    if use_snap2_for_state(
        block_sync_state.snap_version,
        &pivot_header,
        peers,
        &blockchain,
    )
    .await?
    {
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

    // P0 #2: On EthrexDB (`is_inline_merkle_v2()`), bypass `snap1_trie_scratch` chain history
    // completely and run direct 16-shard flat-state staging -> single-pass EthrexDB v6 bulk load!
    if store.is_inline_merkle_v2() {
        cleanup_scratch_dir(
            &datadir.join("snap1_trie_scratch"),
            target.cancel_token().clone(),
        )
        .await;
        return Box::pin(snap1_ethrexdb_direct_sync(
            peers,
            store,
            block_sync_state,
            blockchain,
            &mut pivot_header,
            code_hash_collector,
            datadir,
            diagnostics,
            target,
            pending,
        ))
        .await;
    }

    let sync_start = Instant::now();
    let telemetry_start = SNAP_TELEMETRY.snapshot();
    snap1_download_and_heal(
        peers,
        store,
        store,
        block_sync_state,
        &mut pivot_header,
        &mut code_hash_collector,
        &account_state_snapshots_dir,
        datadir,
        diagnostics,
        state_root,
        pending,
    )
    .await?;

    blockchain.clear_flat_state_cache();

    debug_assert!(validate_state_root(store.clone(), pivot_header.state_root).await);
    debug_assert!(validate_storage_root(store.clone(), pivot_header.state_root).await);

    debug!("Finished healing");

    // P0-3: Derive exact missing required bytecodes directly from the final healed state trie
    // in bounded streaming batches so obsolete/deleted contracts never block activation!
    reconcile_required_trie_bytecodes(peers, store, pivot_header.state_root, diagnostics).await?;
    let published = finish_snap_sync_inner(
        peers,
        store,
        block_sync_state,
        &pivot_header,
        code_hash_collector,
        datadir,
        diagnostics,
        target,
        blockchain.options.max_reorg_depth,
        true,
    )
    .await?;
    if published {
        log_snap_sync_complete_telemetry("snap/1", &telemetry_start, sync_start.elapsed());
    }
    Ok(published)
}

fn log_snap_sync_complete_telemetry(
    protocol: &'static str,
    telemetry_start: &SnapTelemetrySnapshot,
    elapsed: Duration,
) {
    let final_report = SNAP_TELEMETRY
        .snapshot()
        .report_since(telemetry_start, elapsed);
    info!(
        protocol,
        elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        network_bytes_per_sec = final_report.network_bytes_per_sec,
        unique_verified_slots_per_sec = final_report.unique_verified_slots_per_sec,
        persisted_slots_per_sec = final_report.persisted_slots_per_sec,
        shared_root_dedup_slots = final_report.shared_root_dedup_slots,
        wait_peer_ms = final_report.wait_peer_ms,
        verify_cpu_ms = final_report.verify_cpu_ms,
        disk_write_ms = final_report.disk_write_ms,
        rebuild_ms = final_report.rebuild_ms,
        healing_ms = final_report.healing_ms,
        hedges_triggered = final_report.hedges_triggered,
        hedges_won = final_report.hedges_won,
        "Snap sync complete separated telemetry summary"
    );
    crate::snap::telemetry::WIRE_BYTES.log();
}

async fn cleanup_scratch_dir(dir: &Path, cancel: tokio_util::sync::CancellationToken) {
    if let Err(e) =
        crate::sync::remove_dir_under_cycle_barrier_cancellable(dir.to_path_buf(), cancel).await
    {
        warn!(path = %dir.display(), error = %e, "Failed to remove snap/1 trie scratch directory");
    }
}

/// Prune lifetime-wide recovery bookkeeping to accounts still live in `healed_accounts` or
/// `accounts_with_storage_root` (retiring verified, deleted, pruned, and overflow-spilled entries;
/// durable global exhaustion state is persisted in `account_flags` bits `0x40`/`0x80` and spilled
/// with `healed_overflow`, P1-3).
fn prune_recovery_bookkeeping(
    storage_accounts: &AccountStorageRoots,
    bulk_redownload_attempts: &mut HashMap<H256, (u8, u8)>,
    bulk_exhausted: &mut HashSet<H256>,
    heavy_escalation_count: &mut HashMap<H256, u8>,
    escalated_on_current_pivot: &mut HashSet<H256>,
) {
    let is_live = |acct: &H256| -> bool {
        storage_accounts.healed_accounts.contains(acct)
            || storage_accounts
                .accounts_with_storage_root
                .contains_key(acct)
    };
    bulk_redownload_attempts.retain(|acct, _| is_live(acct));
    bulk_exhausted.retain(|acct| is_live(acct));
    heavy_escalation_count.retain(|acct, _| is_live(acct));
    escalated_on_current_pivot.retain(|acct| is_live(acct));
}

/// Maximum wall-clock seconds spent in a single saturation-triggered mid-bulk recovery flush so
/// slow/broken trie-node peers can never monopolize a fresh pivot window and starve
/// `GetStorageRanges` bulk work (P1-6).
const MID_BULK_HEAL_MAX_SECONDS: u64 = 60;

/// Cooperative wall-clock deadline passed to `heal_flat_storage` when draining post-rotation
/// `deferred_delta_heal` contracts on a freshly rotated pivot (`< PROACTIVE_STORAGE_PIVOT_MAX_AGE_SECS`)
/// before entering bulk storage, clearing `healed_accounts` so all 256 byte-shards unblock for
/// overlapped EthrexDB v6 builds. Any final escalation clear/compaction finishes cleanly afterwards.
///
const POST_ROTATION_DELTA_UNBLOCK_MAX_SECONDS: u64 = 90;

/// Limit of [`POST_ROTATION_DELTA_UNBLOCK_MAX_SECONDS`] plus the time for which storage can be
/// downloaded meanwhile, so that waiting costs little.
///
/// The drain comes to the giant contracts last. On Mainnet it took 90 seconds to all but 13 of 6,233,
/// and 45 more for those. If it stops before, their byte-shards can only be built at the very end,
/// which takes one thread up to 6 minutes.
const POST_ROTATION_DELTA_UNBLOCK_OVERLAPPED_MAX_SECONDS: u64 = 240;

/// Bounded mid-bulk healing drain shared between post-reconciliation saturation / post-rotation
/// delta-unblock checks (P1-3) and post-round saturation / 3-retry transfer checks (P1-4).
/// Returns `(drained_any, went_stale)`.
#[allow(clippy::too_many_arguments)]
async fn run_mid_bulk_healing_flush(
    pivot_header: &BlockHeader,
    staging: &Arc<SnapFlatStaging>,
    storage_accounts: &mut AccountStorageRoots,
    bulk_redownload_attempts: &mut HashMap<H256, (u8, u8)>,
    bulk_exhausted: &mut HashSet<H256>,
    escalated_on_current_pivot: &mut HashSet<H256>,
    heavy_escalation_count: &mut HashMap<H256, u8>,
    mid_bulk_heal_start_group: &mut usize,
    peers: &mut PeerHandler,
    global_storage_leafs_healed: &mut u64,
    heal_timings: &mut FlatHealingTimings,
    max_seconds: u64,
    reason: &'static str,
) -> Result<(bool, bool), SyncError> {
    if !storage_accounts.has_pending_healed_accounts() {
        return Ok((false, false));
    }
    if storage_accounts.healed_accounts.is_empty() && storage_accounts.has_healed_overflow() {
        storage_accounts
            .refill_healed_accounts_from_overflow()
            .map_err(|e| SyncError::FileSystem(format!("refill healed overflow: {e}")))?;
    }
    let before_healed = storage_accounts.healed_accounts.len();
    let mut no_escalate: HashSet<H256> = HashSet::with_capacity(
        bulk_exhausted
            .len()
            .saturating_add(escalated_on_current_pivot.len()),
    );
    no_escalate.extend(bulk_exhausted.iter().copied());
    no_escalate.extend(escalated_on_current_pivot.iter().copied());
    for (&acct, &count) in heavy_escalation_count.iter() {
        if count >= 2 {
            no_escalate.insert(acct);
        }
    }
    for &acct in &storage_accounts.healed_accounts {
        if storage_accounts.is_bulk_exhausted(&acct) || storage_accounts.is_heavy_exhausted(&acct) {
            no_escalate.insert(acct);
        }
    }
    let flush_t0 = Instant::now();
    info!(
        reason,
        healed_accounts = before_healed,
        has_overflow = storage_accounts.has_healed_overflow(),
        post_heal_deferred = storage_accounts.post_heal_deferred_count,
        pivot = pivot_header.number,
        max_seconds,
        "Running bounded mid-bulk storage healing drain before bulk storage"
    );
    let mid_bulk_deadline = calculate_staleness_timestamp(pivot_header.timestamp)
        .min(current_unix_time().saturating_add(max_seconds));
    let heal_res = heal_flat_storage(
        pivot_header.state_root,
        staging,
        storage_accounts,
        &no_escalate,
        mid_bulk_heal_start_group,
        peers,
        mid_bulk_deadline,
        global_storage_leafs_healed,
        heal_timings,
    )
    .await?;
    let (drained, went_stale) = match heal_res {
        FlatStorageHealOutcome::Complete => (
            storage_accounts.healed_accounts.len() < before_healed,
            false,
        ),
        FlatStorageHealOutcome::Stale { escalated }
        | FlatStorageHealOutcome::EscalatedHeavy(escalated) => {
            let escalated_to_clear: Vec<H256> = escalated
                .into_iter()
                .filter(|a| !bulk_exhausted.contains(a))
                .collect();
            for &acct in &escalated_to_clear {
                escalated_on_current_pivot.insert(acct);
                let count = heavy_escalation_count
                    .entry(acct)
                    .and_modify(|c| *c = c.saturating_add(1))
                    .or_insert(1);
                if *count >= 2 {
                    storage_accounts.mark_heavy_exhausted(acct);
                }
            }
            if !escalated_to_clear.is_empty() {
                clear_escalated_storage_accounts(staging, escalated_to_clear.clone(), heal_timings)
                    .await?;
            }
            let pivot_actually_stale = block_is_stale(pivot_header);
            // P2-3: Share the bounded escalation-to-bulk transfer across BOTH `EscalatedHeavy`
            // and local-budget `Stale` whenever the pivot remains usable so cleared accounts
            // return directly to fast bulk `GetStorageRanges` instead of repeating trie healing.
            let mut escalated_moved = 0usize;
            if !pivot_actually_stale {
                let headroom = crate::sync::storage_ingest::SLIDING_WINDOW_MAX_ACCOUNTS
                    .saturating_sub(storage_accounts.accounts_with_storage_root.len());
                for acct in escalated_to_clear.into_iter().take(headroom) {
                    storage_accounts.healed_accounts.remove(&acct);
                    storage_accounts
                        .accounts_with_storage_root
                        .insert(acct, (None, Vec::new()));
                    escalated_moved = escalated_moved.saturating_add(1);
                }
            }
            // P1-4: Count ONLY genuine healing completions/prunes as progress, NOT shuffling
            // escalated accounts back into the pending map!
            (
                storage_accounts
                    .healed_accounts
                    .len()
                    .saturating_add(escalated_moved)
                    < before_healed,
                pivot_actually_stale,
            )
        }
    };
    if storage_accounts.has_healed_overflow()
        && storage_accounts.healed_accounts.len() < crate::sync::MAX_HEALED_ACCOUNTS_RAM / 2
    {
        storage_accounts
            .refill_healed_accounts_from_overflow()
            .map_err(|e| SyncError::FileSystem(format!("refill healed overflow: {e}")))?;
    }
    // P1-2 + P1-3 + P1-5: Restore bulk admission headroom (`>= SLIDING_WINDOW_REFILL_BATCH`) AND
    // free saturated `post_heal_deferred_count` via local overflow spill INDEPENDENTLY of pivot
    // freshness (`went_stale`) so an expiring pivot or saturated deferred cap can NEVER block
    // `disk_cursor` or initial bulk termination!
    let target_ram_ceiling = crate::sync::storage_ingest::MAX_BULK_HEALED_CAP
        .saturating_sub(crate::sync::storage_ingest::SLIDING_WINDOW_REFILL_BATCH);
    let ram_excess = storage_accounts
        .healed_accounts
        .len()
        .saturating_sub(target_ram_ceiling);
    let deferred_excess = if storage_accounts.post_heal_deferred_count
        >= crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS
    {
        storage_accounts
            .post_heal_deferred_count
            .saturating_sub(crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS / 2)
    } else {
        0
    };
    let spill_target = ram_excess.max(deferred_excess);
    if spill_target > 0 {
        // P2-2: Conservatively preserve partially consumed heavy-escalation budgets (`count >= 1`)
        // in `account_flags` BEFORE spilling so spill/refill cycles can never reset escalation limits.
        for (&acct, &count) in heavy_escalation_count.iter() {
            if count >= 1 && storage_accounts.healed_accounts.contains(&acct) {
                storage_accounts.mark_heavy_exhausted(acct);
            }
        }
        let spilled = storage_accounts
            .spill_healed_accounts_batch(spill_target)
            .map_err(|e| SyncError::FileSystem(format!("spill saturated healed accounts: {e}")))?;
        if spilled > 0 {
            info!(
                spilled,
                remaining_healed_ram = storage_accounts.healed_accounts.len(),
                remaining_post_heal_deferred = storage_accounts.post_heal_deferred_count,
                "Spilled saturated healed accounts to disk overflow to guarantee bulk storage admission headroom"
            );
        }
    }
    prune_recovery_bookkeeping(
        storage_accounts,
        bulk_redownload_attempts,
        bulk_exhausted,
        heavy_escalation_count,
        escalated_on_current_pivot,
    );
    // P2-4: Recheck pivot freshness after refill/spill disk work before returning.
    let stale_after = went_stale || block_is_stale(pivot_header);
    info!(
        reason,
        before_healed,
        after_healed = storage_accounts.healed_accounts.len(),
        drained,
        went_stale = stale_after,
        elapsed_ms = u64::try_from(flush_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        "Finished bounded mid-bulk storage healing drain"
    );
    Ok((drained, stale_after))
}

/// Direct EthrexDB Snap/1 sync pipeline:
/// - Zero intermediate trie (`snap1_trie_scratch` eliminated).
/// - 16-shard parallel flat account & storage writers feeding [`SnapFlatStaging`].
/// - Detached background bytecode downloader and immediate stale-pivot refresh (zero 27-min stall).
/// - Unchanged `storage_root` preservation across pivot updates.
/// - Sound flat state & storage healing against streaming MPT hash indices.
/// - Single-pass streaming ingestion into `EthrexDbHybrid::bulk_load_inline_merkle_v2_staged_pivot`
///   with crash-atomic pivot installation ordering preserved intact.
#[allow(clippy::too_many_arguments)]
async fn snap1_ethrexdb_direct_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    blockchain: Arc<Blockchain>,
    pivot_header: &mut BlockHeader,
    mut code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
    pending: Option<PendingHistory>,
) -> Result<bool, SyncError> {
    let total_t0 = Instant::now();
    let telemetry_start = SNAP_TELEMETRY.snapshot();
    let genesis_hash = store.get_canonical_block_hash(0).await?.unwrap_or_default();
    let staging_dir = datadir.join(FLAT_STAGING_DIR_NAME);

    let open_guard = snap_cycle_barrier(datadir).read_owned().await;
    let open_cancel = target.cancel_token().clone();
    let (staging, resumed_progress) = tokio::task::spawn_blocking(move || {
        let _guard = open_guard;
        let (st, prog) =
            SnapFlatStaging::open_or_resume_cancellable(staging_dir, genesis_hash, &open_cancel)?;
        Ok::<_, SyncError>((Arc::new(st), prog))
    })
    .await??;

    let has_resumed_manifest = resumed_progress.is_some();
    super::crash_point(if has_resumed_manifest {
        "opened_checkpoint"
    } else {
        "opened_fresh"
    });
    let mut manifest_saved = has_resumed_manifest;
    let mut destroy_staging_on_exit = false;
    // On the heap, as unoptimized builds would copy a future of this size over the stack.
    let body_res: Result<bool, SyncError> = Box::pin(async {
        let mut storage_accounts = AccountStorageRoots::default();
        storage_accounts.set_spill_dir(staging.verified_roots_spill_dir());
        storage_accounts.set_storage_response_budget(snap_storage_response_budget(datadir));
        storage_accounts
            .verified_storage_roots
            .attach_staging(&staging);
        let mut history = pending.map(|h| h.hashes);
        let mut account_download_ms = 0u64;
        let mut storage_download_ms = 0u64;
        let mut wait_peer_ms = 0u64;
        let mut verify_cpu_ms = 0u64;
        let mut disk_write_ms = 0u64;
        let mut single_pivot = true;

        let resumed_accounts = resumed_progress
            .as_ref()
            .is_some_and(|p| p.accounts_complete);

    if resumed_accounts {
        // Phase 2.5: Move `verified_storage_roots` directly into the streaming scan (zero clone)
        // and stream ONLY missing code hashes + pending/reused counts — NEVER allocating the
        // 29M-entry `accounts_with_storage_root` `BTreeMap` (~3.13 GiB) because the sliding-window
        // `StagingPendingStorageCursor` streams unverified contracts straight from disk staging.
        let mut verified_roots_map = resumed_progress
            .map(|p| p.verified_storage_roots)
            .unwrap_or_default();
        verified_roots_map.attach_staging(&staging);
        let staging_scan = staging.clone();
        let store_scan = store.clone();
        let (code_tx, mut code_rx) = tokio::sync::mpsc::channel::<Vec<H256>>(8);
        type ResumedLists = (crate::sync::verified_roots::VerifiedStorageRoots, u64, u64);
        let resume_guard = snap_cycle_barrier(datadir).read_owned().await;
        let cancel_resume = Arc::new(AtomicBool::new(false));
        struct CancelResumeOnDrop(Arc<AtomicBool>);
        impl Drop for CancelResumeOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _cancel_resume_guard = CancelResumeOnDrop(cancel_resume.clone());
        let cancel_resume_worker = cancel_resume.clone();
        let scan_handle =
            tokio::task::spawn_blocking(move || -> Result<ResumedLists, SyncError> {
                let _guard = resume_guard;
                const RESUME_CODE_CHUNK: usize = 4_096;
                const RESUME_VERIFY_BATCH: usize = 16_384;
                type ShardScanOut = Result<(u64, u64), SyncError>;
                let mut shard_results: Vec<ShardScanOut> = Vec::with_capacity(SHARD_COUNT);
                // Charge +1 FD per shard when `verified_roots_map` has spilled shards so
                // concurrent `try_lookup_sorted_shard_batch` reads stay within live NOFILE headroom.
                let extra_fds_per_shard = usize::from(verified_roots_map.has_spilled_shards());
                let mut next_shard = 0usize;
                while next_shard < SHARD_COUNT {
                    let wave_width = staging_scan
                        .adaptive_account_scan_wave_width_with_extra_fds(extra_fds_per_shard);
                    let wave_start = next_shard;
                    let wave_end = wave_start.saturating_add(wave_width).min(SHARD_COUNT);
                    next_shard = wave_end;
                    let wave_res: Vec<ShardScanOut> = (wave_start..wave_end)
                        .into_par_iter()
                        .map(|shard| {
                            let mut shard_pending = 0u64;
                            let mut shard_reused = 0u64;
                            let mut code_chunk = Vec::with_capacity(RESUME_CODE_CHUNK);
                            let mut recent_codes = HashSet::with_capacity(RESUME_CODE_CHUNK * 2);
                            let mut verify_chunk: Vec<(H256, H256)> =
                                Vec::with_capacity(RESUME_VERIFY_BATCH);
                            let flush_verify_chunk =
                                |chunk: &mut Vec<(H256, H256)>,
                                 pending: &mut u64,
                                 reused: &mut u64,
                                 pre_reserved: bool|
                                 -> Result<(), SyncError> {
                                    if chunk.is_empty() {
                                        return Ok(());
                                    }
                                    let matches = if pre_reserved {
                                        verified_roots_map
                                            .try_lookup_sorted_shard_batch_pre_reserved(
                                                shard, chunk,
                                            )
                                    } else {
                                        verified_roots_map
                                            .try_lookup_sorted_shard_batch(shard, chunk)
                                    }
                                    .map_err(|e| {
                                        SyncError::FileSystem(format!(
                                            "resumed verified roots batch read shard {shard}: {e}"
                                        ))
                                    })?;
                                    for ((_, storage_root), matched) in chunk.drain(..).zip(matches)
                                    {
                                        if matched == Some(storage_root) {
                                            *reused = reused.saturating_add(1);
                                        } else {
                                            *pending = pending.saturating_add(1);
                                        }
                                    }
                                    Ok(())
                                };
                            let shard_extra_fds =
                                usize::from(verified_roots_map.has_spilled_shard(shard));
                            for (scanned, entry) in staging_scan
                                .iter_account_shard_all_with_extra_fds(shard, shard_extra_fds)?
                                .enumerate()
                            {
                                if scanned.is_multiple_of(4_096)
                                    && cancel_resume_worker.load(Ordering::Acquire)
                                {
                                    return Ok((shard_pending, shard_reused));
                                }
                                let (acct_hash, acct) = entry?;
                                if acct.storage_root != *EMPTY_TRIE_HASH {
                                    verify_chunk.push((acct_hash, acct.storage_root));
                                    if verify_chunk.len() >= RESUME_VERIFY_BATCH {
                                        flush_verify_chunk(
                                            &mut verify_chunk,
                                            &mut shard_pending,
                                            &mut shard_reused,
                                            true,
                                        )?;
                                    }
                                }
                                if acct.code_hash != *EMPTY_KECCAK_HASH {
                                    if recent_codes.len() >= RESUME_CODE_CHUNK * 4 {
                                        recent_codes.clear();
                                    }
                                    if recent_codes.insert(acct.code_hash)
                                        && !store_scan.has_account_code(acct.code_hash)?
                                    {
                                        code_chunk.push(acct.code_hash);
                                        if code_chunk.len() >= RESUME_CODE_CHUNK {
                                            let send_batch = std::mem::replace(
                                                &mut code_chunk,
                                                Vec::with_capacity(RESUME_CODE_CHUNK),
                                            );
                                            if code_tx.blocking_send(send_batch).is_err() {
                                                return Ok((shard_pending, shard_reused));
                                            }
                                        }
                                    }
                                }
                            }
                            flush_verify_chunk(
                                &mut verify_chunk,
                                &mut shard_pending,
                                &mut shard_reused,
                                false,
                            )?;
                            if !code_chunk.is_empty()
                                && !cancel_resume_worker.load(Ordering::Acquire)
                            {
                                let _ = code_tx.blocking_send(code_chunk);
                            }
                            Ok((shard_pending, shard_reused))
                        })
                        .collect();
                    shard_results.extend(wave_res);
                    if cancel_resume_worker.load(Ordering::Acquire) {
                        break;
                    }
                }

                let mut pending = 0u64;
                let mut reused = 0u64;
                for res in shard_results {
                    let (shard_pending, shard_reused) = res?;
                    pending = pending.saturating_add(shard_pending);
                    reused = reused.saturating_add(shard_reused);
                }
                Ok((verified_roots_map, pending, reused))
            });

        while let Some(chunk) = code_rx.recv().await {
            for code_hash in chunk {
                code_hash_collector.add(code_hash);
            }
            code_hash_collector.flush_if_needed().await?;
        }
        let (verified_roots_map, resumed_pending_count, resumed_verified_estimate) =
            scan_handle.await??;

        storage_accounts.verified_storage_roots = verified_roots_map;
        storage_accounts.set_spill_dir(staging.verified_roots_spill_dir());
        single_pivot = false;
        info!(
            pending_storage_accounts = resumed_pending_count,
            resumed_verified_estimate,
            "Resumed EthrexDB Snap/1 flat staging from verified account checkpoint (disk-backed cursor)"
        );
        super::crash_point("resumed_from_checkpoint");
    } else if history.is_some()
        || !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|var| !var.is_empty())
    {
        let acct_t0 = Instant::now();
        diagnostics.write().await.current_phase = "account_ranges".to_string();

        let account_writers = ParallelFlatAccountWriters::spawn(staging.clone()).await;
        // #1c: Stream verified contract accounts directly into parallel early storage downloads
        // even during cold sync (with headers still missing), overlapping storage downloads with
        // account ranges and historical headers while tracking live pivot updates cleanly.
        // Disabled on any resumed manifest (`has_resumed_manifest`) so stale staged slots from an
        // incomplete manifest can never bypass replacement (P2-6).
        let early_storage = if !has_resumed_manifest && !block_is_stale(pivot_header) {
            Some(
                EarlyFlatStoragePipeline::spawn(
                    peers.clone(),
                    pivot_header.clone(),
                    staging.clone(),
                    snap_storage_response_budget(datadir),
                )
                .await,
            )
        } else {
            None
        };

        // Phase 2.5: Pass `None` for `AccountStorageRoots` so cold account download NEVER
        // allocates a 29M-entry `accounts_with_storage_root` `BTreeMap` (~3.13 GiB RSS); the
        // sliding-window bulk storage feeder streams pending contracts straight from flat staging.
        let dl_res = download_account_ranges_to_flat_staging(
            peers,
            H256::zero()..=H256::repeat_byte(0xff),
            &account_writers,
            early_storage.as_ref(),
            pivot_header,
            block_sync_state,
            diagnostics,
            Some((None, &mut code_hash_collector)),
            &mut history,
        )
        .await;

        let writers_res = account_writers.finish().await;
        let early_res = match early_storage {
            Some(pipe) => {
                if dl_res.is_err() || writers_res.is_err() {
                    Some(pipe.cancel_and_finish().await)
                } else {
                    Some(pipe.finish().await)
                }
            }
            None => None,
        };

        single_pivot = match dl_res {
            Ok(sp) => sp,
            Err(err) => {
                let err = match err {
                    crate::snap::SnapError::TargetSuperseded => SyncError::TargetSuperseded,
                    crate::snap::SnapError::PivotUpdate(sync_err) => *sync_err,
                    other => SyncError::Snap(other),
                };
                // A failure to write what was downloaded must not look like one of a peer.
                let writer_errors = [writers_res.err(), early_res.and_then(|res| res.err())];
                return Err(writer_errors
                    .into_iter()
                    .flatten()
                    .fold(err, SyncError::more_severe));
            }
        };
        let (written_ms, early_res) = match (writers_res, early_res.transpose()) {
            (Ok(written_ms), Ok(early_res)) => (written_ms, early_res),
            (Err(err), Err(early_err)) => return Err(SyncError::more_severe(err, early_err)),
            (Err(err), _) | (_, Err(err)) => return Err(err),
        };
        disk_write_ms = disk_write_ms.saturating_add(written_ms);

        if let Some(early_out) = early_res {
            wait_peer_ms = wait_peer_ms.saturating_add(early_out.stats.wait_peer_ms);
            verify_cpu_ms = verify_cpu_ms.saturating_add(early_out.stats.verify_cpu_ms);
            disk_write_ms = disk_write_ms.saturating_add(early_out.stats.disk_write_ms);
            let early_verified_accounts = early_out.stats.accounts_completed;
            let early_slots = early_out.stats.slots_downloaded;
            storage_accounts
                .verified_storage_roots
                .extend_from(early_out.verified_roots)
                .map_err(|e| SyncError::FileSystem(format!("merge early verified roots: {e}")))?;
            if !early_out.incomplete_accounts.is_empty() {
                let incomplete_vec: Vec<H256> = early_out.incomplete_accounts.into_iter().collect();
                let incomplete_count = incomplete_vec.len();
                let mut clear_timings = FlatHealingTimings::default();
                clear_escalated_storage_accounts(&staging, incomplete_vec, &mut clear_timings)
                    .await?;
                disk_write_ms = disk_write_ms.saturating_add(clear_timings.disk_write_ms);
                info!(
                    incomplete_count,
                    clear_ms = clear_timings.disk_write_ms,
                    "Cleared incomplete overlapped early multi-interval contracts before bulk storage"
                );
            }
            if early_verified_accounts > 0 || early_slots > 0 {
                info!(
                    early_verified_accounts,
                    early_slots,
                    "Completed overlapped early Account->Storage download during account ranges"
                );
            }
        }

        account_download_ms = u64::try_from(acct_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        // Also if headers are missing, or their download has failed, for a restart to go on from here.
        // Nothing is published before they are complete, and its root is checked then.
        save_flat_staging_progress(
            &staging,
            None,
            datadir,
            genesis_hash,
            pivot_header,
            &mut storage_accounts,
            true,
        )
        .await?;
        manifest_saved = true;

        // Do NOT block Bulk Storage waiting for `anchored_history` (`0..pivot` historical headers):
        // Bulk Storage writes strictly to isolated `snap1_flat_staging` (leaving incremental
        // header persistence to `anchored_history` while keeping state publication strictly gated
        // until headers reach the anchor). We poll `history`
        // non-blockingly during storage/healing and unconditionally `await` `history` before any
        // `update_pivot`, bytecode reconciliation, pivot body fetch, or pivot activation.
        if let Some(rx) = history.as_mut() {
            match rx.try_recv() {
                Ok(hist) => {
                    block_sync_state.install_anchored_history(hist);
                    history = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    return Err(SyncError::NoBlockHeaders);
                }
            }
        }
    }

    // Detached speculative background bytecode downloader: bounded, cancellable, and never
    // blocks pivot refreshes or final activation on obsolete/abandoned-fork code hashes (P0-2).
    // Starts while `anchored_history` may still be running: bytecodes are verified against their own
    // hash, so an anchor that fails later leaves unused entries behind but never wrong ones.
    *METRICS.bytecode_download_start_time.lock().await = Some(SystemTime::now());
    if history.is_none() {
        block_sync_state.speculative_codes.mark_anchored();
    }
    let mut bg_codes = code_hash_collector
        .spawn_background_download(
            peers.clone(),
            store.clone(),
            true,
            Arc::clone(&block_sync_state.speculative_codes),
        )
        .await?;

    async fn await_pending_history_ready(
        history: &mut Option<tokio::sync::oneshot::Receiver<AnchoredHistoryResult>>,
        block_sync_state: &mut SnapBlockSyncState,
        diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    ) -> Result<(), SyncError> {
        let Some(rx) = history.take() else {
            return Ok(());
        };
        diagnostics.write().await.current_phase = "headers".into();
        match rx.await {
            Ok(hist) => {
                block_sync_state.install_anchored_history(hist);
                Ok(())
            }
            Err(_) => Err(SyncError::NoBlockHeaders),
        }
    }

    // The accounts are complete. If the pivot stays, nothing changes them any more, so their root can be
    // computed during the download of the storage instead of after it.
    let early_account_root = EarlyAccountRoot::default();
    if single_pivot {
        let guard = snap_cycle_barrier(datadir).read_owned().await;
        bg_codes.accompany(early_account_root.start(staging.clone(), guard));
    }

    // P0 #1 + P0 #3 + P1: Pivot-decoupled parallel 16-shard flat storage download loop.
    let stor_t0 = Instant::now();
    diagnostics.write().await.current_phase = "storage_ranges".to_string();
    *METRICS.storage_tries_download_start_time.lock().await = Some(SystemTime::now());

    let mut heal_timings = FlatHealingTimings::default();
    let mut global_state_leafs_healed: u64 = 0;
    let mut global_storage_leafs_healed: u64 = 0;
    let mut prebuilt_account_hash_index: Option<(
        Option<H256>,
        crate::sync::flat_staging::FlatAccountHashIndex,
    )> = None;

    let mut disk_cursor = StagingPendingStorageCursor::new();
    let mut mid_bulk_heal_start_group = 0usize;
    let mut pending_mid_bulk_healing_flush = false;
    let mut skip_pre_bulk_recovery_once = false;
    let mut bulk_redownload_attempts: HashMap<H256, (u8, u8)> = HashMap::new();
    let mut bulk_exhausted: HashSet<H256> = HashSet::new();
    let mut heavy_escalation_count: HashMap<H256, u8> = HashMap::new();
    let mut escalated_on_current_pivot: HashSet<H256> = HashSet::new();
    let mut cleared_empty_accounts: HashSet<H256> = HashSet::new();
    let mut storage_attempts = 0u64;
    let mut consecutive_no_progress_rounds = 0u32;
    let mut downloaded_storage_accounts = 0u64;
    let mut downloaded_storage_slots = 0u64;
    let mut pivot_refreshed = !single_pivot;
    let mut roots_fresh_for_current_pivot = single_pivot;
    let mut last_round_pivot_went_stale = false;
    let mut proactive_refresh_attempted = false;
    // One early rotation per cycle, independent of the refresh on entry: that one happens before
    // any storage rate is known.
    let mut early_rotation_attempted = false;
    let mut early_rotation_requested = None;
    let mut pivot_rotated_in_cycle = false;
    let mut pending_post_rotation_delta_unblock = false;
    let mut v6_stream: Option<Box<StreamingV6BulkCoordinator>> = None;
    while !disk_cursor.is_exhausted() || !storage_accounts.accounts_with_storage_root.is_empty() {
        let is_stale = block_is_stale(pivot_header) || last_round_pivot_went_stale;
        // Consumed even if the pivot is stale by now, so it is never rotated twice in a row.
        let rotate_early = std::mem::take(&mut early_rotation_requested);
        let proactive_entry_refresh = !is_stale
            && history.is_none()
            && (rotate_early.is_some()
                || (!proactive_refresh_attempted
                    && !pivot_rotated_in_cycle
                    && pivot_needs_proactive_storage_refresh(pivot_header, current_unix_time())));
        if is_stale {
            if let Err(err) = await_pending_history_ready(
                &mut history,
                block_sync_state,
                diagnostics,
            )
            .await
            {
                return Err(bg_codes.fail_with(err).await);
            }
            // P1-1: Commit the first durable manifest at the earliest writer-drained boundary
            // after `anchored_history` succeeds, BEFORE attempting a fallible `update_pivot`,
            // so a pivot-refresh failure never discards all staged accounts and storage.
            if !manifest_saved {
                if let Err(err) = save_flat_staging_progress(
                    &staging,
                    v6_stream.as_deref(),
                    datadir,
                    genesis_hash,
                    pivot_header,
                    &mut storage_accounts,
                    true,
                )
                .await
                {
                    return Err(bg_codes.fail_with(err).await);
                }
                manifest_saved = true;
            }
            let old_pivot = pivot_header.number;
            let pivot_age_s = current_unix_time().saturating_sub(pivot_header.timestamp);
            info!(
                reason = "stale_during_storage",
                old_pivot,
                pivot_age_s,
                pending_memory_storage_accounts = storage_accounts.accounts_with_storage_root.len(),
                disk_cursor_exhausted = disk_cursor.is_exhausted(),
                reused_storage_accounts = storage_accounts.reused_storage_accounts,
                "Refreshing stale snap pivot immediately (decoupled from account trie and bytecodes)"
            );
            match update_pivot(
                pivot_header.number,
                pivot_header.timestamp,
                peers,
                block_sync_state,
                diagnostics,
            )
            .await
            {
                Ok(new_pivot) => {
                    if new_pivot.state_root != pivot_header.state_root {
                        escalated_on_current_pivot.clear();
                        if let Some(old_stream) = v6_stream.take()
                            && let Err(err) = (*old_stream).abort_async().await
                        {
                            return Err(bg_codes.fail_with(err).await);
                        }
                    }
                    *pivot_header = new_pivot;
                    pivot_refreshed = true;
                    pivot_rotated_in_cycle = true;
                    roots_fresh_for_current_pivot = false;
                    // P2-1: Clear the previous pivot's stale-round latch immediately after
                    // installing the new pivot so a subsequent bounded recovery flush does not
                    // spuriously re-trigger another pivot refresh.
                    last_round_pivot_went_stale = false;
                }
                Err(err) => {
                    return Err(bg_codes.fail_with(err).await);
                }
            }
        } else if proactive_entry_refresh {
            proactive_refresh_attempted = true;
            // Commit the first durable manifest before attempting a fallible proactive pivot
            // refresh so a refresh failure can never discard staged accounts and storage (P1-1).
            if !manifest_saved {
                if let Err(err) = save_flat_staging_progress(
                    &staging,
                    v6_stream.as_deref(),
                    datadir,
                    genesis_hash,
                    pivot_header,
                    &mut storage_accounts,
                    true,
                )
                .await
                {
                    return Err(bg_codes.fail_with(err).await);
                }
                manifest_saved = true;
            }
            match try_proactive_pre_storage_pivot_refresh(
                pivot_header,
                peers,
                block_sync_state,
                diagnostics,
                storage_accounts.accounts_with_storage_root.len(),
                storage_accounts.reused_storage_accounts,
                rotate_early,
            )
            .await
            {
                Ok(true) => {
                    escalated_on_current_pivot.clear();
                    if let Some(old_stream) = v6_stream.take()
                        && let Err(err) = (*old_stream).abort_async().await
                    {
                        return Err(bg_codes.fail_with(err).await);
                    }
                    pivot_refreshed = true;
                    pivot_rotated_in_cycle = true;
                    roots_fresh_for_current_pivot = false;
                }
                Ok(false) => {}
                Err(err) => {
                    return Err(bg_codes.fail_with(err).await);
                }
            }
        }

        // Phase 2A-1 + Phase 2.5: Pre-Storage & Mid-Storage Incremental Flat State Heal!
        // Whenever the pivot rotates (pre-storage OR mid-storage), run one fast state heal pass
        // reusing `prebuilt_account_hash_index` (~10s incremental after first build) so all
        // contracts behind `disk_cursor` enter Bulk Storage with fresh pivot roots (eliminating
        // stale-root deferral storms and multi-minute post-heal bulk re-downloads).
        if !roots_fresh_for_current_pivot && !block_is_stale(pivot_header) {
            let pre_heal_t0 = Instant::now();
            diagnostics.write().await.current_phase = "pre_storage_state_heal".to_string();
            if let Err(err) = bg_codes.join_companion().await {
                return Err(bg_codes.fail_with(err).await);
            }
            if prebuilt_account_hash_index.is_none() {
                prebuilt_account_hash_index = early_account_root.take(&staging);
            }
            // Bulk storage waits for this heal, so download contracts it will reach later. On a
            // resumed manifest, staged slots may exist without a trace in `storage_accounts`.
            let storage_overlap = if has_resumed_manifest {
                None
            } else {
                match StateHealStorageOverlap::start(
                    peers,
                    pivot_header,
                    &staging,
                    &disk_cursor,
                    &mut storage_accounts,
                )
                .await
                {
                    Ok(overlap) => overlap,
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            };
            let (idx_root, mut account_hash_index) = if let Some(prebuilt) =
                prebuilt_account_hash_index.take()
            {
                prebuilt
            } else {
                let hash_t0 = Instant::now();
                let staging_for_idx = staging.clone();
                let idx_guard = match &storage_overlap {
                    Some(overlap) => overlap.cycle_guard(),
                    None => super::snap_cycle_read(datadir).await,
                };
                let idx_res = tokio::task::spawn_blocking(move || {
                    let _guard = idx_guard;
                    staging_for_idx.flush_all_overlays()?;
                    account_hash_index_apart(&staging_for_idx)
                })
                .await;
                let pair = match idx_res {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(err)) => {
                        let err = match storage_overlap {
                            Some(overlap) => overlap.cancel(err).await,
                            None => err,
                        };
                        return Err(bg_codes.fail_with(err).await);
                    }
                    Err(join_err) => {
                        let err = SyncError::from(join_err);
                        let err = match storage_overlap {
                            Some(overlap) => overlap.cancel(err).await,
                            None => err,
                        };
                        return Err(bg_codes.fail_with(err).await);
                    }
                };
                let hash_elapsed = hash_t0.elapsed();
                verify_cpu_ms = verify_cpu_ms
                    .saturating_add(u64::try_from(hash_elapsed.as_millis()).unwrap_or(u64::MAX));
                SNAP_TELEMETRY.record_verify_cpu(hash_elapsed);
                (Some(pair.0), pair.1)
            };

            // Track previously verified accounts invalidated by `mark_account_storage_changed`
            // via `FLAG_DELTA_HEAL_ELIGIBLE` (zero duplicate `HashSet`, P1-5), while keeping
            // `verified_storage_roots` live for `remove_deleted_account`, `mark_empty_storage`,
            // and `is_verified_for_root`.
            let state_done = if idx_root == Some(pivot_header.state_root) {
                true
            } else {
                let _heal_timer = SNAP_TELEMETRY.time_healing();
                // P1-3: Bind the active cursor position during mid-storage state heal so untouched
                // ahead-of-cursor accounts are NOT inserted into `healed_accounts` only to be
                // discarded during reconciliation.
                storage_accounts.initial_bulk_cursor =
                    Some((disk_cursor.position(), !has_resumed_manifest));
                let heal = Box::pin(heal_flat_state_wrap(
                    pivot_header.state_root,
                    &staging,
                    &mut account_hash_index,
                    peers,
                    calculate_staleness_timestamp(pivot_header.timestamp),
                    &mut global_state_leafs_healed,
                    &mut storage_accounts,
                    &mut code_hash_collector,
                    &mut heal_timings,
                ));
                let state_res = match &storage_overlap {
                    Some(overlap) => overlap.during_heal(heal).await,
                    None => heal.await,
                };
                storage_accounts.initial_bulk_cursor = None;
                match state_res {
                    Ok(done) => done,
                    Err(err) => {
                        let err = match storage_overlap {
                            Some(overlap) => overlap.cancel(err).await,
                            None => err,
                        };
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            };
            if let Some(overlap) = storage_overlap {
                match overlap.finish(&staging, &mut storage_accounts).await {
                    Ok(stats) => {
                        wait_peer_ms = wait_peer_ms.saturating_add(stats.wait_peer_ms);
                        verify_cpu_ms = verify_cpu_ms.saturating_add(stats.verify_cpu_ms);
                        disk_write_ms = disk_write_ms.saturating_add(stats.disk_write_ms);
                        downloaded_storage_accounts =
                            downloaded_storage_accounts.saturating_add(stats.accounts_completed);
                        downloaded_storage_slots =
                            downloaded_storage_slots.saturating_add(stats.slots_downloaded);
                    }
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            }
            bg_codes.try_push(code_hash_collector.drain_buffer_hints());
            if let Err(err) = storage_accounts.check_healthy() {
                return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                    "storage roots spill I/O error during state heal: {err}"
                ))).await);
            }

            super::crash_point("during_pivot_rotation");
            if state_done {
                const MAX_RECONCILE_CHUNK: usize = 65_536;
                // P1-3: Drain `healed_accounts` into a compact `Vec<H256>` (immediately freeing
                // the old `HashSet` table before populating the new set) and pop chunks from the
                // tail while shrinking so reconciliation NEVER holds two live `HashSet`s!
                let mut pending_healed: Vec<H256> =
                    std::mem::take(&mut storage_accounts.healed_accounts)
                        .into_iter()
                        .collect();
                let mut reconcile_complete = true;
                let mut refreshed_roots = 0usize;
                let mut reused_early = 0usize;
                let mut deferred_delta_heal = 0usize;
                let mut pruned_empty = 0usize;
                loop {
                    if block_is_stale(pivot_header) {
                        for acct in pending_healed {
                            storage_accounts.insert_healed_account(acct);
                        }
                        reconcile_complete = false;
                        break;
                    }
                    if pending_healed.is_empty() {
                        break;
                    }
                    let split_at = pending_healed.len().saturating_sub(MAX_RECONCILE_CHUNK);
                    let chunk = pending_healed.split_off(split_at);
                    if pending_healed.capacity()
                        >= pending_healed
                            .len()
                            .saturating_mul(2)
                            .saturating_add(MAX_RECONCILE_CHUNK)
                    {
                        pending_healed.shrink_to_fit();
                    }
                    let staging_lookup = staging.clone();
                    let lookup_guard = snap_cycle_barrier(datadir).read_owned().await;
                    let resolved_res = tokio::task::spawn_blocking(move || {
                        let _guard = lookup_guard;
                        let mut by_shard: Vec<Vec<H256>> = (0
                            ..crate::sync::flat_staging::SHARD_COUNT)
                            .map(|_| Vec::new())
                            .collect();
                        for acct in chunk {
                            let s = crate::sync::flat_staging::shard_for_account(acct);
                            if let Some(bucket) = by_shard.get_mut(s) {
                                bucket.push(acct);
                            }
                        }
                        type ShardResolved = (usize, Vec<(H256, Option<H256>)>);
                        let mut out: Vec<ShardResolved> = Vec::new();
                        for (shard_idx, mut accts) in by_shard.into_iter().enumerate() {
                            if accts.is_empty() {
                                continue;
                            }
                            accts.sort_unstable();
                            let mut cache =
                                crate::sync::flat_staging::AccountShardReaderCache::new();
                            let mut shard_out = Vec::with_capacity(accts.len());
                            for acct in accts {
                                let root = staging_lookup
                                    .get_account_cached(&mut cache, acct)?
                                    .map(|st| st.storage_root)
                                    .filter(|r| *r != *EMPTY_TRIE_HASH);
                                shard_out.push((acct, root));
                            }
                            out.push((shard_idx, shard_out));
                        }
                        Ok::<_, SyncError>(out)
                    })
                    .await;
                    let resolved_by_shard = match resolved_res {
                        Ok(Ok(v)) => v,
                        Ok(Err(err)) => {
                            for acct in pending_healed {
                                storage_accounts.insert_healed_account(acct);
                            }
                            return Err(bg_codes.fail_with(err).await);
                        }
                        Err(join_err) => {
                            for acct in pending_healed {
                                storage_accounts.insert_healed_account(acct);
                            }
                            return Err(bg_codes.fail_with(SyncError::from(join_err)).await);
                        }
                    };
                    // P2-4: Batch verified-root lookups per sorted shard (one sequential 64 KiB
                    // merge-scan per shard instead of per-account random 16 KiB point reads!).
                    for (shard_idx, resolved_shard) in resolved_by_shard {
                        let non_empty_keys: Vec<H256> = resolved_shard
                            .iter()
                            .filter_map(|&(acct, root)| root.map(|_| acct))
                            .collect();
                        let verified_roots_batch = if non_empty_keys.is_empty() {
                            Vec::new()
                        } else {
                            match storage_accounts
                                .verified_storage_roots
                                .try_lookup_sorted_shard_keys(shard_idx, &non_empty_keys)
                            {
                                Ok(v) => v,
                                Err(err) => {
                                    for h in pending_healed {
                                        storage_accounts.insert_healed_account(h);
                                    }
                                    return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                                        "verified storage roots shard {shard_idx} read during reconcile: {err}"
                                    ))).await);
                                }
                            }
                        };
                        let mut verified_iter = verified_roots_batch.into_iter();
                        for (acct, new_root_opt) in resolved_shard {
                            match new_root_opt {
                                None => {
                                    storage_accounts.accounts_with_storage_root.remove(&acct);
                                    match storage_accounts.verified_storage_roots.try_remove(&acct)
                                    {
                                        Ok(Some(_)) => {
                                            storage_accounts.mark_persisted_storage(acct);
                                        }
                                        Ok(None) => {}
                                        Err(err) => {
                                            for h in pending_healed {
                                                storage_accounts.insert_healed_account(h);
                                            }
                                            return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                                                "verified storage roots remove during reconcile: {err}"
                                            ))).await);
                                        }
                                    }
                                    storage_accounts.clear_delta_heal_eligible(&acct);
                                    storage_accounts.clear_post_heal_deferred(&acct);
                                    storage_accounts.clear_cross_pivot_retry(&acct);
                                    storage_accounts.clear_exhaustion_flags(&acct);
                                    if !has_resumed_manifest
                                        && !storage_accounts.is_persisted_storage(&acct)
                                        && !disk_cursor.has_passed(acct)
                                    {
                                        pruned_empty = pruned_empty.saturating_add(1);
                                    } else {
                                        storage_accounts.insert_healed_account(acct);
                                    }
                                }
                                Some(new_root) => {
                                    let verified_match =
                                        verified_iter.next().flatten() == Some(new_root);
                                    if verified_match {
                                        storage_accounts.accounts_with_storage_root.remove(&acct);
                                        storage_accounts.clear_delta_heal_eligible(&acct);
                                        storage_accounts.clear_post_heal_deferred(&acct);
                                        storage_accounts.clear_cross_pivot_retry(&acct);
                                        storage_accounts.clear_exhaustion_flags(&acct);
                                        reused_early = reused_early.saturating_add(1);
                                    } else if storage_accounts.is_post_heal_deferred(&acct) {
                                        // P1-2: Explicitly transferred to post-heal recovery (e.g.
                                        // no-progress fallback or repeated fresh-pivot stale deferral);
                                        // never re-admit into initial bulk so `disk_cursor` advances.
                                        storage_accounts.accounts_with_storage_root.remove(&acct);
                                        storage_accounts.insert_healed_account(acct);
                                    } else if !storage_accounts
                                        .incomplete_bulk_accounts
                                        .contains(&acct)
                                        && storage_accounts.is_delta_heal_eligible(&acct)
                                    {
                                        // P1-1 + P1-5: Contract already has a complete storage base on
                                        // disk (previously verified at P0 -> P1 -> P2 or completed
                                        // dirty multi-interval): keep it in `healed_accounts` with
                                        // `delta_heal_eligible` + `persisted_storage` flags so it
                                        // routes to delta healing and NEVER qualifies as clean-empty!
                                        storage_accounts.accounts_with_storage_root.remove(&acct);
                                        storage_accounts.mark_persisted_storage(acct);
                                        storage_accounts.mark_delta_heal_eligible(acct);
                                        storage_accounts.insert_healed_account(acct);
                                        deferred_delta_heal = deferred_delta_heal.saturating_add(1);
                                    } else if !disk_cursor.has_passed(acct)
                                        && !storage_accounts
                                            .accounts_with_storage_root
                                            .contains_key(&acct)
                                        && !storage_accounts
                                            .incomplete_bulk_accounts
                                            .contains(&acct)
                                    {
                                        // Contract lies ahead of `disk_cursor` and its fresh
                                        // `storage_root` is already persisted in `SnapFlatStaging`:
                                        // drop from `healed_accounts` so the disk-backed sliding
                                        // window streams it directly with zero extra memory!
                                        refreshed_roots = refreshed_roots.saturating_add(1);
                                    } else {
                                        let already_pending = storage_accounts
                                            .accounts_with_storage_root
                                            .contains_key(&acct);
                                        if !already_pending
                                            && storage_accounts.accounts_with_storage_root.len()
                                                >= crate::sync::storage_ingest::SLIDING_WINDOW_MAX_ACCOUNTS
                                        {
                                            // P1-2: Enforce the 500k pending-map ceiling during
                                            // reconciliation too; keep overflow in `healed_accounts`
                                            // for bounded post-heal / recovery-flush processing.
                                            storage_accounts.insert_healed_account(acct);
                                        } else {
                                            let keep_existing_ivs = storage_accounts
                                                .accounts_with_storage_root
                                                .get(&acct)
                                                .is_some_and(|(old_root, ivs)| {
                                                    *old_root == Some(new_root) && !ivs.is_empty()
                                                });
                                            if !keep_existing_ivs {
                                                storage_accounts
                                                    .accounts_with_storage_root
                                                    .insert(acct, (Some(new_root), Vec::new()));
                                            }
                                            refreshed_roots = refreshed_roots.saturating_add(1);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if reconcile_complete {
                    roots_fresh_for_current_pivot = true;
                }
                if let Err(err) = storage_accounts.check_healthy() {
                    return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                        "storage roots spill I/O error during reconcile: {err}"
                    ))).await);
                }
                let post_rotation_delta_unblock = should_flush_post_rotation_delta_heal(
                    skip_pre_bulk_recovery_once,
                    disk_cursor.is_exhausted(),
                    deferred_delta_heal,
                    storage_accounts.has_pending_healed_accounts(),
                    pivot_header,
                    current_unix_time(),
                );
                if !skip_pre_bulk_recovery_once
                    && (post_rotation_delta_unblock
                        || storage_accounts.healed_accounts.len()
                            >= crate::sync::storage_ingest::MAX_BULK_HEALED_CAP
                        || storage_accounts.post_heal_deferred_count
                            >= crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS)
                {
                    pending_mid_bulk_healing_flush = true;
                    if post_rotation_delta_unblock {
                        pending_post_rotation_delta_unblock = true;
                    }
                }
                info!(
                    pivot = pivot_header.number,
                    elapsed_ms =
                        u64::try_from(pre_heal_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                    refreshed_roots,
                    reused_early,
                    deferred_delta_heal,
                    pruned_empty,
                    pending_memory_storage_accounts =
                        storage_accounts.accounts_with_storage_root.len(),
                    disk_cursor_exhausted = disk_cursor.is_exhausted(),
                    "Completed flat state heal; all remaining bulk storage roots synchronized to fresh pivot"
                );
            }
            // P2-3: Preserve `Option<H256>` directly from `root_hash()` — never coerce a dirty
            // index (`None`) into `EMPTY_TRIE_HASH`!
            let updated_root = account_hash_index.root_hash();
            prebuilt_account_hash_index = Some((updated_root, account_hash_index));
            diagnostics.write().await.current_phase = "storage_ranges".to_string();
        }

        // P1-3 + P1-4 + P2-1: If a previous round or mid-storage state heal saturated
        // `healed_accounts` or `post_heal_deferred_count`, drain it on a FRESH pivot BEFORE
        // re-entering bulk storage — UNLESS the immediately preceding recovery attempt expired
        // with the previous pivot, in which case guarantee local headroom via spill and ONLY
        // consume `skip_pre_bulk_recovery_once` once a fresh pivot actually enters bulk!
        if skip_pre_bulk_recovery_once {
            let target_ram_ceiling = crate::sync::storage_ingest::MAX_BULK_HEALED_CAP
                .saturating_sub(crate::sync::storage_ingest::SLIDING_WINDOW_REFILL_BATCH);
            let ram_excess = storage_accounts
                .healed_accounts
                .len()
                .saturating_sub(target_ram_ceiling);
            let deferred_excess = if storage_accounts.post_heal_deferred_count
                >= crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS
            {
                storage_accounts.post_heal_deferred_count.saturating_sub(
                    crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS / 2,
                )
            } else {
                0
            };
            let spill_target = ram_excess.max(deferred_excess);
            if spill_target > 0 {
                for (&acct, &count) in &heavy_escalation_count {
                    if count >= 1 && storage_accounts.healed_accounts.contains(&acct) {
                        storage_accounts.mark_heavy_exhausted(acct);
                    }
                }
                if let Err(err) = storage_accounts.spill_healed_accounts_batch(spill_target) {
                    return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                        "spill saturated healed accounts before bulk: {err}"
                    ))).await);
                }
                prune_recovery_bookkeeping(
                    &storage_accounts,
                    &mut bulk_redownload_attempts,
                    &mut bulk_exhausted,
                    &mut heavy_escalation_count,
                    &mut escalated_on_current_pivot,
                );
            }
            if !block_is_stale(pivot_header) {
                skip_pre_bulk_recovery_once = false;
                pending_mid_bulk_healing_flush = false;
                pending_post_rotation_delta_unblock = false;
            }
        } else if pending_mid_bulk_healing_flush
            && storage_accounts.has_pending_healed_accounts()
            && !block_is_stale(pivot_header)
        {
            // Keep the link busy: the drain only touches contracts in the recovery set, and the
            // overlap only contracts outside of it.
            let storage_overlap = if has_resumed_manifest || !roots_fresh_for_current_pivot {
                None
            } else {
                match StateHealStorageOverlap::start(
                    peers,
                    pivot_header,
                    &staging,
                    &disk_cursor,
                    &mut storage_accounts,
                )
                .await
                {
                    Ok(overlap) => overlap,
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            };
            let (flush_max_secs, flush_reason) = if pending_post_rotation_delta_unblock {
                let overlap_secs = storage_overlap
                    .as_ref()
                    .map_or(0, StateHealStorageOverlap::expected_secs);
                let max_secs = POST_ROTATION_DELTA_UNBLOCK_MAX_SECONDS
                    .saturating_add(overlap_secs)
                    .min(POST_ROTATION_DELTA_UNBLOCK_OVERLAPPED_MAX_SECONDS);
                (max_secs, "post_rotation_delta_unblock")
            } else {
                (MID_BULK_HEAL_MAX_SECONDS, "recovery_set_saturated")
            };
            let flush = Box::pin(run_mid_bulk_healing_flush(
                pivot_header,
                &staging,
                &mut storage_accounts,
                &mut bulk_redownload_attempts,
                &mut bulk_exhausted,
                &mut escalated_on_current_pivot,
                &mut heavy_escalation_count,
                &mut mid_bulk_heal_start_group,
                peers,
                &mut global_storage_leafs_healed,
                &mut heal_timings,
                flush_max_secs,
                flush_reason,
            ));
            let flush_res = match &storage_overlap {
                Some(overlap) => overlap.during_heal(flush).await,
                None => flush.await,
            };
            let went_stale = match flush_res {
                Ok((_drained, went_stale)) => went_stale,
                Err(err) => {
                    let err = match storage_overlap {
                        Some(overlap) => overlap.cancel(err).await,
                        None => err,
                    };
                    return Err(bg_codes.fail_with(err).await);
                }
            };
            if let Some(overlap) = storage_overlap {
                match overlap.finish(&staging, &mut storage_accounts).await {
                    Ok(stats) => {
                        wait_peer_ms = wait_peer_ms.saturating_add(stats.wait_peer_ms);
                        verify_cpu_ms = verify_cpu_ms.saturating_add(stats.verify_cpu_ms);
                        disk_write_ms = disk_write_ms.saturating_add(stats.disk_write_ms);
                        downloaded_storage_accounts =
                            downloaded_storage_accounts.saturating_add(stats.accounts_completed);
                        downloaded_storage_slots =
                            downloaded_storage_slots.saturating_add(stats.slots_downloaded);
                    }
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            }
            if went_stale {
                last_round_pivot_went_stale = true;
                // P1-3: Ensure the next usable pivot dispatches bulk storage FIRST before
                // another potentially unsuccessful trie-node recovery attempt.
                skip_pre_bulk_recovery_once = true;
            }
            // P1-6: Always yield back to the bulk feeder after spending up to
            // `flush_max_secs` on a fresh pivot so broken trie-node peers can
            // never monopolize successive pivot windows (re-arms automatically if bulk
            // hits saturation again).
            pending_mid_bulk_healing_flush = false;
            pending_post_rotation_delta_unblock = false;
            if last_round_pivot_went_stale || block_is_stale(pivot_header) {
                continue;
            }
        }

        if disk_cursor.is_exhausted() && storage_accounts.accounts_with_storage_root.is_empty() {
            break;
        }

        let pending_accounts = storage_accounts.accounts_with_storage_root.len();
        storage_attempts = storage_attempts.saturating_add(1);
        if disk_cursor.is_exhausted()
            && storage_attempts >= MAX_STORAGE_RANGE_REQUEST_ATTEMPTS
            && pending_accounts <= MAX_PENDING_ACCOUNTS_FOR_HEALING_FALLBACK
        {
            let heal_headroom = crate::sync::storage_ingest::MAX_BULK_HEALED_CAP
                .saturating_sub(storage_accounts.healed_accounts.len());
            if heal_headroom >= pending_accounts {
                warn!(
                    pending_accounts,
                    attempts = storage_attempts,
                    "Remaining flat storage accounts exceeded attempt cap; handing off to flat storage healing"
                );
                for &acc_hash in storage_accounts.accounts_with_storage_root.keys() {
                    storage_accounts.healed_accounts.insert(acc_hash);
                    storage_accounts.incomplete_bulk_accounts.insert(acc_hash);
                }
                storage_accounts.accounts_with_storage_root.clear();
                break;
            }
            // P1-3: Recovery set is at capacity; drain up to `heal_headroom` and fall through so
            // the recovery flush drains `healed_accounts` before completing the handoff.
            let to_move: Vec<H256> = storage_accounts
                .accounts_with_storage_root
                .keys()
                .take(heal_headroom)
                .copied()
                .collect();
            for acc_hash in to_move {
                storage_accounts
                    .accounts_with_storage_root
                    .remove(&acc_hash);
                storage_accounts.healed_accounts.insert(acc_hash);
                storage_accounts.incomplete_bulk_accounts.insert(acc_hash);
            }
        }

        let replace_existing = has_resumed_manifest
            || pivot_refreshed
            || storage_accounts.has_any_persisted_storage()
            || !storage_accounts.verified_storage_roots.is_empty();
        let deferral_mode = if roots_fresh_for_current_pivot {
            if pivot_refreshed {
                StorageRangeDeferralMode::FreshRootsInitialBulk
            } else {
                StorageRangeDeferralMode::StrictFreshRoots
            }
        } else {
            StorageRangeDeferralMode::StalePivotRoots
        };
        let initial_clean_empty = if !has_resumed_manifest {
            CleanEmptyScope::All
        } else {
            CleanEmptyScope::None
        };
        // Also when the pivot may be refreshed once the headers are there. Its shards are lost then, but
        // the CPU has little else to do, and otherwise all of them are left to the end of the sync.
        if roots_fresh_for_current_pivot && !block_is_stale(pivot_header) {
            if v6_stream
                .as_ref()
                .is_some_and(|s| s.pivot_state_root() != pivot_header.state_root)
                && let Some(old_stream) = v6_stream.take()
                && let Err(err) = (*old_stream).abort_async().await
            {
                return Err(bg_codes.fail_with(err).await);
            }
            if let Some(stream) = v6_stream.as_mut() {
                // More storage turned up after all, so builders have to be told apart from it again.
                if stream.is_draining()
                    && let Err(err) = stream.pause_bg_workers_async().await
                {
                    return Err(bg_codes.fail_with(err).await);
                }
                if !stream.is_background_active() {
                    let resume_guard = Arc::new(snap_cycle_barrier(datadir).read_owned().await);
                    if let Err(err) = stream.resume_bg_workers_async(resume_guard).await {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            } else {
                let open_store = store.clone();
                let open_staging = staging.clone();
                let open_root = pivot_header.state_root;
                let open_guard = Arc::new(snap_cycle_barrier(datadir).read_owned().await);
                match tokio::task::spawn_blocking(move || {
                    StreamingV6BulkCoordinator::try_open(
                        open_store,
                        open_staging,
                        open_root,
                        open_guard,
                    )
                })
                .await
                {
                    Ok(Ok(Some(coord))) => {
                        v6_stream = Some(Box::new(coord));
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(err)) => {
                        warn!(
                            error = %err,
                            "Failed to open overlapped EthrexDB v6 bulk session; will use final parallel burst"
                        );
                    }
                    Err(join_err) => {
                        warn!(
                            error = %join_err,
                            "Overlapped EthrexDB v6 bulk session open task failed; will use final parallel burst"
                        );
                    }
                }
            }
        }
        #[cfg(test)]
        if !pivot_rotated_in_cycle
            && let Ok(delay) = super::BULK_STORAGE_DELAY.try_with(|delay| *delay)
        {
            tokio::time::sleep(delay).await;
        }
        let cursor_before = disk_cursor.position();
        match stream_storage_ranges_flat_with_cursor_and_history(
            peers,
            &mut storage_accounts,
            Some(&mut disk_cursor),
            pivot_header,
            &staging,
            deferral_mode,
            replace_existing,
            initial_clean_empty,
            Some(
                PendingHistoryBridge::new(&mut history, block_sync_state)
                    .with_break_on_ready_if_proactive(
                        !proactive_refresh_attempted && !pivot_rotated_in_cycle,
                    )
                    .with_break_on_projected_overrun(!early_rotation_attempted),
            ),
            v6_stream.as_deref_mut(),
        )
        .await
        {
            Ok(round_stats) => {
                if round_stats.history_failed {
                    return Err(bg_codes.fail_with(SyncError::NoBlockHeaders).await);
                }
                wait_peer_ms = wait_peer_ms.saturating_add(round_stats.wait_peer_ms);
                verify_cpu_ms = verify_cpu_ms.saturating_add(round_stats.verify_cpu_ms);
                disk_write_ms = disk_write_ms.saturating_add(round_stats.disk_write_ms);
                downloaded_storage_accounts =
                    downloaded_storage_accounts.saturating_add(round_stats.accounts_completed);
                downloaded_storage_slots =
                    downloaded_storage_slots.saturating_add(round_stats.slots_downloaded);
                // Builders that ran into a broken staging area make further work on it pointless.
                if let Some(Err(err)) = v6_stream.as_ref().map(|stream| stream.check_staging()) {
                    return Err(bg_codes.fail_with(err).await);
                }
                if history.is_none() {
                    if let Err(err) = save_flat_staging_progress(
                        &staging,
                        v6_stream.as_deref(),
                        datadir,
                        genesis_hash,
                        pivot_header,
                        &mut storage_accounts,
                        true,
                    )
                    .await
                    {
                        return Err(bg_codes.fail_with(err).await);
                    }
                    manifest_saved = true;
                }
                last_round_pivot_went_stale = round_stats.pivot_went_stale;
                let mut flush_drained_healed = false;
                if round_stats.needs_healing_flush
                    || storage_accounts.healed_accounts.len()
                        >= crate::sync::storage_ingest::MAX_BULK_HEALED_CAP
                    || storage_accounts.post_heal_deferred_count
                        >= crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS
                {
                    pending_mid_bulk_healing_flush = true;
                }
                // P1-1 + P1-2 + P1-4: Run the bounded mid-bulk healing drain immediately if the
                // current pivot is still fresh; otherwise `pending_mid_bulk_healing_flush` stays
                // armed and drains right after the upcoming pivot refresh + state heal!
                if pending_mid_bulk_healing_flush
                    && storage_accounts.has_pending_healed_accounts()
                    && !block_is_stale(pivot_header)
                {
                    match run_mid_bulk_healing_flush(
                        pivot_header,
                        &staging,
                        &mut storage_accounts,
                        &mut bulk_redownload_attempts,
                        &mut bulk_exhausted,
                        &mut escalated_on_current_pivot,
                        &mut heavy_escalation_count,
                        &mut mid_bulk_heal_start_group,
                        peers,
                        &mut global_storage_leafs_healed,
                        &mut heal_timings,
                        MID_BULK_HEAL_MAX_SECONDS,
                        "recovery_set_saturated",
                    )
                    .await
                    {
                        Ok((drained, went_stale)) => {
                            flush_drained_healed = drained;
                            if went_stale {
                                last_round_pivot_went_stale = true;
                                skip_pre_bulk_recovery_once = true;
                            }
                            // P2-2: Always consume the pending-flush latch after a bounded
                            // recovery invocation so one saturation event never triggers two
                            // consecutive 60-second healing attempts back-to-back!
                            pending_mid_bulk_healing_flush = false;
                            pending_post_rotation_delta_unblock = false;
                        }
                        Err(err) => {
                            return Err(bg_codes.fail_with(err).await);
                        }
                    }
                }
                if round_stats.kept_aged_pivot {
                    proactive_refresh_attempted = true;
                }
                if let Some(remaining) = round_stats.projected_pivot_overrun {
                    early_rotation_attempted = true;
                    early_rotation_requested = Some(remaining);
                }
                if round_stats.history_ready_for_proactive_refresh
                    || round_stats.projected_pivot_overrun.is_some()
                {
                    storage_attempts = storage_attempts.saturating_sub(1);
                }
                let cursor_advanced = disk_cursor.position() != cursor_before;
                // P1-2: Count durable work (slots, completed/reused accounts, disk cursor
                // advancement, recovery-flush drain, or planned proactive history-ready break)
                // as progress — NEVER repeated deferrals!
                let made_progress = round_stats.slots_downloaded > 0
                    || round_stats.accounts_completed > 0
                    || round_stats.accounts_reused > 0
                    || cursor_advanced
                    || flush_drained_healed
                    || round_stats.history_ready_for_proactive_refresh
                    || round_stats.projected_pivot_overrun.is_some();
                if made_progress {
                    consecutive_no_progress_rounds = 0;
                } else {
                    consecutive_no_progress_rounds =
                        consecutive_no_progress_rounds.saturating_add(1);
                    if consecutive_no_progress_rounds >= 2 {
                        if !storage_accounts.accounts_with_storage_root.is_empty() {
                            let defer_budget =
                                crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS
                                    .saturating_sub(storage_accounts.post_heal_deferred_count);
                            let heal_headroom = crate::sync::storage_ingest::MAX_BULK_HEALED_CAP
                                .saturating_sub(storage_accounts.healed_accounts.len());
                            let drain_limit = defer_budget.min(heal_headroom);
                            if drain_limit > 0 {
                                warn!(
                                    pending_accounts =
                                        storage_accounts.accounts_with_storage_root.len(),
                                    drain_limit,
                                    disk_cursor_exhausted = disk_cursor.is_exhausted(),
                                    consecutive_no_progress_rounds,
                                    "Flat storage download made zero progress across consecutive rounds; transferring active pending accounts permanently to post-heal recovery"
                                );
                                let to_drain: Vec<H256> = storage_accounts
                                    .accounts_with_storage_root
                                    .keys()
                                    .take(drain_limit)
                                    .copied()
                                    .collect();
                                for acc_hash in to_drain {
                                    storage_accounts
                                        .accounts_with_storage_root
                                        .remove(&acc_hash);
                                    storage_accounts.healed_accounts.insert(acc_hash);
                                    storage_accounts.incomplete_bulk_accounts.insert(acc_hash);
                                    storage_accounts.mark_post_heal_deferred(acc_hash);
                                }
                            } else {
                                // P1-2 + P1-4: Recovery-set cap reached under sustained global
                                // peer outage; hold active pending accounts bounded in memory
                                // while refreshing pivot instead of overflowing recovery sets.
                                warn!(
                                    pending_accounts =
                                        storage_accounts.accounts_with_storage_root.len(),
                                    healed_accounts = storage_accounts.healed_accounts.len(),
                                    post_heal_deferred = storage_accounts.post_heal_deferred_count,
                                    "Sustained zero-progress rounds hit recovery-set cap; waiting for healthy peers before advancing"
                                );
                            }
                        }
                        if disk_cursor.is_exhausted()
                            && storage_accounts.accounts_with_storage_root.is_empty()
                        {
                            break;
                        }
                        // Unscanned accounts remain on disk: force pivot refresh and pause briefly
                        // rather than draining millions of accounts into memory.
                        consecutive_no_progress_rounds = 0;
                        last_round_pivot_went_stale = true;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
            Err(err) => {
                return Err(bg_codes.fail_with(err).await);
            }
        }
    }
    storage_download_ms = storage_download_ms
        .saturating_add(u64::try_from(stor_t0.elapsed().as_millis()).unwrap_or(u64::MAX));
    *METRICS.storage_tries_download_end_time.lock().await = Some(SystemTime::now());

    // Flat State & Storage Healing (ZERO intermediate trie!).
    diagnostics.write().await.current_phase = "healing".to_string();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());

    if let Err(err) = bg_codes.join_companion().await {
        return Err(bg_codes.fail_with(err).await);
    }
    if prebuilt_account_hash_index.is_none() {
        prebuilt_account_hash_index = early_account_root.take(&staging);
    }
    let (computed_root, mut account_hash_index) =
        if let Some(prebuilt) = prebuilt_account_hash_index.take() {
            prebuilt
        } else {
            let hash_t0 = Instant::now();
            let staging_for_idx = staging.clone();
            let idx_guard = snap_cycle_barrier(datadir).read_owned().await;
            let pair = match tokio::task::spawn_blocking(move || {
                let _guard = idx_guard;
                staging_for_idx.flush_all_overlays()?;
                account_hash_index_apart(&staging_for_idx)
            })
            .await
            {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    return Err(bg_codes.fail_with(err).await);
                }
                Err(join_err) => {
                    return Err(bg_codes.fail_with(SyncError::from(join_err)).await);
                }
            };
            let hash_elapsed = hash_t0.elapsed();
            verify_cpu_ms = verify_cpu_ms
                .saturating_add(u64::try_from(hash_elapsed.as_millis()).unwrap_or(u64::MAX));
            SNAP_TELEMETRY.record_verify_cpu(hash_elapsed);
            (Some(pair.0), pair.1)
        };

    let fast_path_clean = computed_root == Some(pivot_header.state_root)
        && !storage_accounts.has_pending_healed_accounts()
        && !block_is_stale(pivot_header);

    if !fast_path_clean {
        let mut healing_done = false;
        let mut partition_start_shard: usize = 0;
        let mut skip_partition_once = false;
        let mut consecutive_zero_progress_bulk_rounds: u8 = 0;
        let mut heal_group_cursor: usize = 0;
        while !healing_done {
            if !PendingHistoryBridge::new(&mut history, block_sync_state)
                .poll_nonblocking()
            {
                return Err(bg_codes.fail_with(SyncError::NoBlockHeaders).await);
            }
            if block_is_stale(pivot_header) {
                if let Err(err) = await_pending_history_ready(
                    &mut history,
                    block_sync_state,
                    diagnostics,
                )
                .await
                {
                    return Err(bg_codes.fail_with(err).await);
                }
                // Builders that ran into a broken staging area make further work on it pointless.
                if let Some(Err(err)) = v6_stream.as_ref().map(|stream| stream.check_staging()) {
                    return Err(bg_codes.fail_with(err).await);
                }
                // P1-1: Persist the first durable manifest before a fallible healing pivot refresh.
                if !manifest_saved {
                    if let Err(err) = save_flat_staging_progress(
                        &staging,
                        v6_stream.as_deref(),
                        datadir,
                        genesis_hash,
                        pivot_header,
                        &mut storage_accounts,
                        true,
                    )
                    .await
                    {
                        return Err(bg_codes.fail_with(err).await);
                    }
                    manifest_saved = true;
                }
                let old_pivot = pivot_header.number;
                let pivot_age_s = current_unix_time().saturating_sub(pivot_header.timestamp);
                info!(
                    reason = "stale_during_healing",
                    old_pivot,
                    pivot_age_s,
                    healed_storage_pending = storage_accounts.healed_accounts.len(),
                    "Refreshing stale snap pivot during flat healing"
                );
                match update_pivot(
                    pivot_header.number,
                    pivot_header.timestamp,
                    peers,
                    block_sync_state,
                    diagnostics,
                )
                .await
                {
                    Ok(new_pivot) => {
                        if new_pivot.state_root != pivot_header.state_root {
                            escalated_on_current_pivot.clear();
                            if let Some(old_stream) = v6_stream.take()
                                && let Err(err) = (*old_stream).abort_async().await
                            {
                                return Err(bg_codes.fail_with(err).await);
                            }
                            // Clear per-pivot bulk exhaustion on pivot advance while retaining
                            // globally exhausted (`total_tries >= 8`) accounts so permanently
                            // unservable contracts do not loop forever across pivots.
                            bulk_exhausted.retain(|acct| {
                                bulk_redownload_attempts
                                    .get(acct)
                                    .is_some_and(|&(_, total_tries)| total_tries >= 8)
                            });
                            for (fresh_tries, _) in bulk_redownload_attempts.values_mut() {
                                *fresh_tries = 0;
                            }
                        }
                        *pivot_header = new_pivot;
                    }
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            }

            let state_done = {
                let _heal_timer = SNAP_TELEMETRY.time_healing();
                match heal_flat_state_wrap(
                    pivot_header.state_root,
                    &staging,
                    &mut account_hash_index,
                    peers,
                    calculate_staleness_timestamp(pivot_header.timestamp),
                    &mut global_state_leafs_healed,
                    &mut storage_accounts,
                    &mut code_hash_collector,
                    &mut heal_timings,
                )
                .await
                {
                    Ok(done) => done,
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            };

            // Forward newly discovered healing code hashes as non-blocking speculative hints.
            bg_codes.try_push(code_hash_collector.drain_buffer_hints());
            if let Err(err) = storage_accounts.check_healthy() {
                return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                    "storage roots spill I/O error during final state heal: {err}"
                ))).await);
            }

            // P1-3 + P2-1: Prune retired/deleted accounts from recovery bookkeeping right after
            // state healing (EVEN if state healing was interrupted and `!state_done`!).
            prune_recovery_bookkeeping(
                &storage_accounts,
                &mut bulk_redownload_attempts,
                &mut bulk_exhausted,
                &mut heavy_escalation_count,
                &mut escalated_on_current_pivot,
            );
            if !state_done {
                continue;
            }
            if storage_accounts.has_healed_overflow()
                && storage_accounts.healed_accounts.len() < crate::sync::MAX_HEALED_ACCOUNTS_RAM / 2
                && let Err(err) = storage_accounts.refill_healed_accounts_from_overflow()
            {
                return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                    "refill healed overflow during final heal: {err}"
                ))).await);
            }

            // Route empty-local-storage and incomplete-bulk accounts in `healed_accounts` through
            // fast `GetStorageRanges` (`stream_storage_ranges_flat`, 430k+ slots/s) with their
            // freshly healed pivot storage roots instead of downloading millions of slots via
            // slow `GetTrieNodes` (~20k slots/s)!
            let heal_deadline = calculate_staleness_timestamp(pivot_header.timestamp);
            let partition = if skip_partition_once {
                skip_partition_once = false;
                crate::sync::flat_healing::HealedStoragePartition {
                    bulk_range_redownload: Vec::new(),
                    proven_empty_bulk: HashSet::new(),
                    pruned_empty_or_missing: 0,
                    reused_verified: 0,
                    timed_out: false,
                }
            } else {
                match partition_healed_storage_for_bulk_redownload(
                    &staging,
                    &mut storage_accounts,
                    &bulk_exhausted,
                    heal_deadline,
                    &mut partition_start_shard,
                    &mut heal_timings,
                )
                .await
                {
                    Ok(p) => p,
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            };

            // Prune any accounts no longer in `healed_accounts` (e.g., deleted/EOA/reused) so
            // `cleared_empty_accounts` stays strictly scoped to active cleared contracts.
            cleared_empty_accounts.retain(|acct| storage_accounts.healed_accounts.contains(acct));

            if !partition.bulk_range_redownload.is_empty() {
                const YIELD_CADENCE: usize = 4_096;
                // Bound per-wave bulk dispatch from healing so even a worst-case partition never
                // spikes `accounts_with_storage_root` or `attempted_accounts` RSS. Any remaining
                // candidates stay in `healed_accounts` and are dispatched on the next iteration.
                let max_wave = crate::sync::flat_healing::MAX_HEALED_BULK_WAVE;
                let total_bulk_candidates = partition.bulk_range_redownload.len();
                let more_bulk_waves = total_bulk_candidates > max_wave;
                let bulk_contracts = total_bulk_candidates.min(max_wave);
                let mut attempted_accounts = Vec::with_capacity(bulk_contracts);
                let mut bulk_clean_empty = HashSet::new();
                for (i, (acct, storage_root)) in partition
                    .bulk_range_redownload
                    .into_iter()
                    .take(max_wave)
                    .enumerate()
                {
                    if i > 0 && i.is_multiple_of(YIELD_CADENCE) {
                        tokio::task::yield_now().await;
                    }
                    storage_accounts.healed_accounts.remove(&acct);
                    storage_accounts
                        .accounts_with_storage_root
                        .insert(acct, (Some(storage_root), Vec::new()));
                    // Consume cleared-empty provenance on dispatch so an interrupted or retried
                    // attempt is NEVER mistakenly treated as clean-empty on a subsequent round.
                    let was_proven_empty = partition.proven_empty_bulk.contains(&acct);
                    let was_cleared_empty = cleared_empty_accounts.remove(&acct);
                    if was_proven_empty || was_cleared_empty {
                        bulk_clean_empty.insert(acct);
                    }
                    attempted_accounts.push(acct);
                }
                info!(
                    bulk_contracts,
                    total_bulk_candidates,
                    more_bulk_waves,
                    proven_empty_bulk = bulk_clean_empty.len(),
                    delta_heal_contracts = storage_accounts.healed_accounts.len(),
                    pruned_empty_or_missing = partition.pruned_empty_or_missing,
                    reused_verified = partition.reused_verified,
                    partition_timed_out = partition.timed_out,
                    "Routing empty/incomplete healed storage accounts to bulk GetStorageRanges"
                );

                // Roots were freshly verified against `pivot_header.state_root` by State Healing,
                // so use `FreshRootsBoundedDeferral`: invalid proofs penalize misbehaving peers
                // (`VerifyFailure::InvalidProof`) and mass-stale sweeps are disabled, while
                // individual failing contracts still defer cleanly with `dispatched_failed_accounts`.
                let bulk_res = {
                    let _heal_timer = SNAP_TELEMETRY.time_healing();
                    stream_storage_ranges_flat(
                        peers,
                        &mut storage_accounts,
                        pivot_header,
                        &staging,
                        StorageRangeDeferralMode::FreshRootsBoundedDeferral,
                        true,
                        CleanEmptyScope::Only(&bulk_clean_empty),
                    )
                    .await
                };
                let round_stats = match bulk_res {
                    Ok(s) => s,
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                };
                wait_peer_ms = wait_peer_ms.saturating_add(round_stats.wait_peer_ms);
                verify_cpu_ms = verify_cpu_ms.saturating_add(round_stats.verify_cpu_ms);
                disk_write_ms = disk_write_ms.saturating_add(round_stats.disk_write_ms);
                downloaded_storage_accounts =
                    downloaded_storage_accounts.saturating_add(round_stats.accounts_completed);
                downloaded_storage_slots =
                    downloaded_storage_slots.saturating_add(round_stats.slots_downloaded);

                // Return any contracts that didn't finish this bulk round to `healed_accounts` +
                // `incomplete_bulk_accounts` so the next pivot refresh + state heal retries them.
                // Track which leftover contracts were actively interrupted mid-download
                // (`!intervals.is_empty()`) vs completely untouched (`intervals.is_empty()`).
                let leftover: Vec<(H256, bool)> = storage_accounts
                    .accounts_with_storage_root
                    .iter()
                    .map(|(&acct, (_, intervals))| (acct, !intervals.is_empty()))
                    .collect();
                let mut interrupted_in_progress: HashSet<H256> = HashSet::new();
                for (i, (acct, was_in_progress)) in leftover.into_iter().enumerate() {
                    if i > 0 && i.is_multiple_of(YIELD_CADENCE) {
                        tokio::task::yield_now().await;
                    }
                    storage_accounts.accounts_with_storage_root.remove(&acct);
                    storage_accounts.healed_accounts.insert(acct);
                    storage_accounts.incomplete_bulk_accounts.insert(acct);
                    if was_in_progress || round_stats.progressed_accounts.contains(&acct) {
                        interrupted_in_progress.insert(acct);
                    }
                }

                // Track failed bulk redownloads cleanly:
                // - Accounts explicitly dispatched & deferred (`dispatched_failed_accounts`)
                //   increment both fresh & total failure budgets (exhaust after 2 fresh or 4 total).
                // - Multi-interval contracts actively interrupted mid-download by pivot expiration
                //   (`interrupted_in_progress`) increment `total_tries` (exhaust after 4 pivot
                //   windows so a huge contract on slow peers never loops forever from zero while
                //   keeping all slots already downloaded for fast `GetTrieNodes` delta completion).
                // - Untouched leftover accounts (`intervals.is_empty()`) consume ZERO retry budget!
                // - Completed multi-interval contracts are removed from `incomplete_bulk_accounts`
                //   (even if still in `healed_accounts` for a fast local-root check), clearing their
                //   retry budget so they are NOT redundantly redownloaded.
                // Require the pivot to be genuinely fresh (< 15m old, well inside Geth's 25.6m
                // snap state retention window) before counting a zero-progress bulk attempt toward
                // `fresh_tries`, so failures on a nearly-expired 24m pivot never falsely exhaust
                // bulk downloads for a mega-contract.
                const PIVOT_FRESH_FOR_BULK_SECS: u64 = 900;
                let pivot_fresh = !round_stats.pivot_went_stale
                    && !block_is_stale(pivot_header)
                    && current_unix_time().saturating_sub(pivot_header.timestamp)
                        < PIVOT_FRESH_FOR_BULK_SECS;
                let mut any_retryable_bulk = false;
                for (i, acct) in attempted_accounts.into_iter().enumerate() {
                    if i > 0 && i.is_multiple_of(YIELD_CADENCE) {
                        tokio::task::yield_now().await;
                    }
                    if round_stats.dispatched_failed_accounts.contains(&acct) {
                        let (fresh_tries, total_tries) =
                            bulk_redownload_attempts.entry(acct).or_insert((0, 0));
                        *total_tries = total_tries.saturating_add(1);
                        let made_progress = round_stats.progressed_accounts.contains(&acct);
                        if pivot_fresh && !made_progress {
                            *fresh_tries = fresh_tries.saturating_add(1);
                        }
                        if *fresh_tries >= 2 || *total_tries >= 8 {
                            bulk_exhausted.insert(acct);
                            if *total_tries >= 8 {
                                storage_accounts.mark_bulk_exhausted(acct);
                            }
                            storage_accounts.incomplete_bulk_accounts.remove(&acct);
                        } else if pivot_fresh {
                            any_retryable_bulk = true;
                        }
                    } else if interrupted_in_progress.contains(&acct) {
                        let (_, total_tries) =
                            bulk_redownload_attempts.entry(acct).or_insert((0, 0));
                        *total_tries = total_tries.saturating_add(1);
                        if *total_tries >= 8 {
                            bulk_exhausted.insert(acct);
                            storage_accounts.mark_bulk_exhausted(acct);
                            storage_accounts.incomplete_bulk_accounts.remove(&acct);
                        }
                    } else if !storage_accounts.incomplete_bulk_accounts.contains(&acct) {
                        bulk_redownload_attempts.remove(&acct);
                    }
                }

                if round_stats.accounts_completed >= 100
                    || round_stats.slots_downloaded >= 100_000
                {
                    if let Err(err) = save_flat_staging_progress(
                        &staging,
                        v6_stream.as_deref(),
                        datadir,
                        genesis_hash,
                        pivot_header,
                        &mut storage_accounts,
                        true,
                    )
                    .await
                    {
                        return Err(bg_codes.fail_with(err).await);
                    }
                    manifest_saved = true;
                }

                let bulk_made_progress = round_stats.accounts_completed > 0
                    || round_stats.slots_downloaded > 0
                    || !round_stats.progressed_accounts.is_empty()
                    || !round_stats.dispatched_failed_accounts.is_empty();
                if bulk_made_progress {
                    consecutive_zero_progress_bulk_rounds = 0;
                } else {
                    consecutive_zero_progress_bulk_rounds =
                        consecutive_zero_progress_bulk_rounds.saturating_add(1);
                    if consecutive_zero_progress_bulk_rounds >= 2 {
                        // A non-empty bulk partition expired twice in a row before making any
                        // progress (untouched accounts consume zero retry budget): enter
                        // `heal_flat_storage` on the next fresh pivot instead of looping forever.
                        skip_partition_once = true;
                        consecutive_zero_progress_bulk_rounds = 0;
                    }
                }

                // P1-3: Prune completed/retired accounts from recovery bookkeeping BEFORE any
                // early `continue` on pivot expiration, partition timeout, or retryable waves!
                prune_recovery_bookkeeping(
                    &storage_accounts,
                    &mut bulk_redownload_attempts,
                    &mut bulk_exhausted,
                    &mut heavy_escalation_count,
                    &mut escalated_on_current_pivot,
                );

                if round_stats.pivot_went_stale
                    || block_is_stale(pivot_header)
                    || partition.timed_out
                    || any_retryable_bulk
                    || more_bulk_waves
                {
                    continue;
                }
            } else {
                prune_recovery_bookkeeping(
                    &storage_accounts,
                    &mut bulk_redownload_attempts,
                    &mut bulk_exhausted,
                    &mut heavy_escalation_count,
                    &mut escalated_on_current_pivot,
                );
                if partition.pruned_empty_or_missing > 0 || partition.reused_verified > 0 {
                    info!(
                        delta_heal_contracts = storage_accounts.healed_accounts.len(),
                        pruned_empty_or_missing = partition.pruned_empty_or_missing,
                        reused_verified = partition.reused_verified,
                        partition_timed_out = partition.timed_out,
                        "Classified healed storage accounts for incremental delta healing"
                    );
                }
                if partition.timed_out {
                    // Arm a one-shot partition bypass so if the pivot is stale (now or before
                    // `heal_flat_storage` finishes), the next fresh pivot enters
                    // `heal_flat_storage` directly instead of starving a large delta-healing cohort.
                    skip_partition_once = true;
                    if block_is_stale(pivot_header) {
                        continue;
                    }
                }
            }

            // Cap heavy-healer escalation to at most 1 per contract per pivot and 2 total across
            // pivots so a genuinely churning mega-contract can never bounce forever.
            let mut no_escalate: HashSet<H256> = HashSet::with_capacity(
                bulk_exhausted
                    .len()
                    .saturating_add(escalated_on_current_pivot.len()),
            );
            no_escalate.extend(bulk_exhausted.iter().copied());
            no_escalate.extend(escalated_on_current_pivot.iter().copied());
            for (&acct, &count) in &heavy_escalation_count {
                if count >= 2 {
                    no_escalate.insert(acct);
                }
            }
            for &acct in &storage_accounts.healed_accounts {
                if storage_accounts.is_bulk_exhausted(&acct)
                    || storage_accounts.is_heavy_exhausted(&acct)
                {
                    no_escalate.insert(acct);
                }
            }

            // Any remaining cleared-empty account that was not dispatched to bulk could be written
            // by `heal_flat_storage`, so clear provenance before entering delta healing.
            cleared_empty_accounts.clear();
            let healed_before_storage_heal = storage_accounts.healed_accounts.len();
            let leafs_before_storage_heal = global_storage_leafs_healed;

            let storage_outcome = {
                let _heal_timer = SNAP_TELEMETRY.time_healing();
                match heal_flat_storage(
                    pivot_header.state_root,
                    &staging,
                    &mut storage_accounts,
                    &no_escalate,
                    &mut heal_group_cursor,
                    peers,
                    calculate_staleness_timestamp(pivot_header.timestamp),
                    &mut global_storage_leafs_healed,
                    &mut heal_timings,
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        return Err(bg_codes.fail_with(err).await);
                    }
                }
            };

            let is_stale_outcome = matches!(storage_outcome, FlatStorageHealOutcome::Stale { .. });
            match storage_outcome {
                FlatStorageHealOutcome::Complete => {
                    prune_recovery_bookkeeping(
                        &storage_accounts,
                        &mut bulk_redownload_attempts,
                        &mut bulk_exhausted,
                        &mut heavy_escalation_count,
                        &mut escalated_on_current_pivot,
                    );
                    if storage_accounts.has_healed_overflow() {
                        if let Err(err) = storage_accounts.refill_healed_accounts_from_overflow() {
                            return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
                                "refill healed overflow during final heal: {err}"
                            ))).await);
                        }
                    } else {
                        healing_done = true;
                    }
                }
                FlatStorageHealOutcome::Stale { escalated }
                | FlatStorageHealOutcome::EscalatedHeavy(escalated) => {
                    prune_recovery_bookkeeping(
                        &storage_accounts,
                        &mut bulk_redownload_attempts,
                        &mut bulk_exhausted,
                        &mut heavy_escalation_count,
                        &mut escalated_on_current_pivot,
                    );
                    if is_stale_outcome
                        && escalated.is_empty()
                        && storage_accounts.healed_accounts.len() >= healed_before_storage_heal
                        && global_storage_leafs_healed == leafs_before_storage_heal
                    {
                        // Storage healing hit pivot staleness before making progress or escalating
                        // anything (e.g. partition finished just before expiry): arm the one-shot
                        // partition bypass so the next fresh pivot enters `heal_flat_storage`
                        // directly without starving delta healing.
                        skip_partition_once = true;
                    }
                    if !escalated.is_empty() {
                        let escalated_to_clear: Vec<H256> = escalated
                            .into_iter()
                            .filter(|a| {
                                !bulk_exhausted.contains(a)
                                    && !storage_accounts.is_bulk_exhausted(a)
                            })
                            .collect();
                        for &acct in &escalated_to_clear {
                            escalated_on_current_pivot.insert(acct);
                            let count = heavy_escalation_count
                                .entry(acct)
                                .and_modify(|c| *c = c.saturating_add(1))
                                .or_insert(1);
                            if *count >= 2 {
                                storage_accounts.mark_heavy_exhausted(acct);
                            }
                        }
                        // Clear stale partial staged slots so the upcoming bulk `GetStorageRanges`
                        // pass produces an exact local storage root (even for multi-interval
                        // mega-contracts) and crash-recovers cleanly if interrupted.
                        if let Err(err) = clear_escalated_storage_accounts(
                            &staging,
                            escalated_to_clear.clone(),
                            &mut heal_timings,
                        )
                        .await
                        {
                            return Err(bg_codes.fail_with(err).await);
                        }
                        cleared_empty_accounts.extend(escalated_to_clear);
                    }
                    healing_done = false;
                }
            }
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
    wait_peer_ms = wait_peer_ms.saturating_add(heal_timings.wait_peer_ms);
    verify_cpu_ms = verify_cpu_ms.saturating_add(heal_timings.verify_cpu_ms);
    disk_write_ms = disk_write_ms.saturating_add(heal_timings.disk_write_ms);
    // P2-2: Verify no spill/read I/O error was latched during final healing before discarding map.
    if let Err(err) = storage_accounts.verified_storage_roots.check_healthy() {
        return Err(bg_codes.fail_with(SyncError::FileSystem(format!(
            "verified storage roots I/O error during final healing: {err}"
        ))).await);
    }
    // Strictly await `anchored_history` BEFORE committing any late first durable manifest,
    // reclaiming `verified_storage_roots`, bytecode reconciliation, pivot body fetch, EthrexDB v6
    // bulk build, or canonical pivot activation (P1-1: guarantees a resumable `manifest.bin`
    // exists even when history finishes after the final bulk storage round, while preserving
    // clean unmanifested staging cleanup if header download fails).
    if let Err(err) = await_pending_history_ready(
        &mut history,
        block_sync_state,
        diagnostics,
    )
    .await
    {
        return Err(bg_codes.fail_with(err).await);
    }
    // Builders that ran into a broken staging area make further work on it pointless.
    if let Some(Err(err)) = v6_stream.as_ref().map(|stream| stream.check_staging()) {
        return Err(bg_codes.fail_with(err).await);
    }
    if !manifest_saved {
        if let Err(err) = save_flat_staging_progress(
            &staging,
            v6_stream.as_deref(),
            datadir,
            genesis_hash,
            pivot_header,
            &mut storage_accounts,
            true,
        )
        .await
        {
            return Err(bg_codes.fail_with(err).await);
        }
        manifest_saved = true;
    }

    // Reclaim the 16-shard `verified_storage_roots` map (both hot RAM & temporary spill files)
    // and auxiliary healing sets now that healing is complete and a durable manifest is committed,
    // before bytecode reconciliation + 256-bucket EthrexDB v6 bulk build begin.
    storage_accounts.verified_storage_roots =
        crate::sync::verified_roots::VerifiedStorageRoots::new();
    storage_accounts.clear_auxiliary_flags();

    // Crash-atomic pivot installation ordering (identical guarantees to `b22e5bfc`):
    // 1. P0-3 + P1-7: Cancel any in-flight speculative bytecode fetches, discard speculative spill
    //    files (best-effort, NEVER a correctness dependency), stream exact missing required
    //    bytecodes directly from the final healed flat accounts in bounded 1,000-hash batches,
    //    download the pivot body, and flush CodeSlab + chain history.
    // 2. Enforce release-mode bytecode completeness while streaming sorted flat shards directly
    //    into `EthrexDbHybrid::bulk_load_inline_merkle_v2_staged_pivot` (exact root verification +
    //    post-load Merkle verify + durable pivot manifest).
    // 3. Commit chain history canonical mappings + `flushed_upto` + earliest frontier, complete manifest,
    //    and only then delete `snap1_flat_staging`.
    let bg_verified_codes = bg_codes.verified_codes();
    let spec_codes = bg_codes.cancel_and_drain().await?;
    if let Err(err) = code_hash_collector.clear_spilled().await {
        warn!(error = %err, "Failed to clean up speculative code hash spill files (ignored; final reconciliation reads healed state)");
    }

    // The pivot is final from here on. The headers do not depend on the bytecodes or the build.
    let validation = ChainValidation::start(store, block_sync_state, pivot_header);
    let reconciled = Box::pin(reconcile_required_flat_bytecodes(
        peers,
        store,
        &staging,
        diagnostics,
        bg_verified_codes,
    ))
    .await;
    let reconciled_codes = match reconciled {
        Ok(reconciled_codes) => reconciled_codes,
        Err(err) => return Err(validation.fail_with(store, datadir, err).await),
    };
    info!(
        speculative = spec_codes,
        reconciled = reconciled_codes.reconciled(),
        persisted_bytes = block_sync_state.speculative_codes.persisted_bytes(),
        persisted_before_anchor_bytes =
            block_sync_state.speculative_codes.persisted_before_anchor_bytes(),
        peak_buffered_bytes = block_sync_state.speculative_codes.peak_buffered_bytes(),
        "Reconciled exact required bytecodes for final healed flat state"
    );
    // The build reads `ethrexdb.code` back from disk, so that file has to be complete by now.
    if let Err(err) = flush_blocking(store, Store::flush_code_slab).await {
        return Err(validation.fail_with(store, datadir, err).await);
    }

    {
        let mut diag = diagnostics.write().await;
        diag.phase_progress.insert(
            "reused_storage_accounts".to_string(),
            storage_accounts.reused_storage_accounts,
        );
        diag.phase_progress.insert(
            "downloaded_storage_accounts".to_string(),
            downloaded_storage_accounts,
        );
        diag.phase_progress.insert(
            "downloaded_storage_slots".to_string(),
            downloaded_storage_slots,
        );
    }

    diagnostics.write().await.current_phase = "ethrexdb_ingestion".to_string();
    let summary = staging
        .spawn_blocking_guarded(|st| {
            log_staging_summary(st);
            Ok(st.disk_usage_bytes() / (1024 * 1024))
        })
        .await;
    let staging_mib = match summary {
        Ok(staging_mib) => staging_mib,
        Err(err) => return Err(validation.fail_with(store, datadir, err).await),
    };

    let rebuild_t0 = Instant::now();
    let target_store = store.clone();
    let staging_ingest = staging.clone();
    let pivot_number = pivot_header.number;
    let pivot_hash = pivot_header.hash();
    let pivot_state_root = pivot_header.state_root;
    let active_v6_stream = v6_stream.take();
    let ingest_guard = snap_cycle_barrier(datadir).read_owned().await;
    let (stage_res, authorized) = {
        let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
        let build = tokio::task::spawn_blocking(move || {
            let _guard = ingest_guard;
            let coordinator = match active_v6_stream {
                Some(stream) => *stream,
                None => StreamingV6BulkCoordinator::open_burst_only(
                    target_store,
                    staging_ingest,
                    pivot_state_root,
                )?,
            };
            coordinator.finish(
                pivot_number,
                pivot_hash,
                pivot_state_root,
                Some(reconciled_codes),
            )
        });
        // The pivot body, everything it depends on in chain history and the validated header chain are
        // only needed for activation, which comes after both, so prepare them meanwhile. The build
        // only writes an off-line file, which is deleted if the pivot can not be activated.
        // Side by side as well: the flush waits for the scrub of the bytecodes, which the build runs.
        let mut body_peers = peers.clone();
        let (body, authorized) = tokio::join!(
            prepare_pivot_body_and_flush(&mut body_peers, store, pivot_header, Some(target)),
            preauthorize_ethrexdb_snap_pivot(
                store,
                peers,
                target,
                block_sync_state,
                pivot_header,
                blockchain.options.max_reorg_depth,
                datadir,
                Some(validation),
            )
        );
        let authorized = match (body, authorized) {
            (Err(body), Err(authorized)) => Err(SyncError::more_severe(body, authorized)),
            (Err(err), Ok(_)) | (Ok(_), Err(err)) => Err(err),
            (Ok(_), Ok(authorized)) => Ok(authorized),
        };
        (build.await?, authorized)
    };
    let rebuild_ms = u64::try_from(rebuild_t0.elapsed().as_millis()).unwrap_or(u64::MAX);

    match &stage_res {
        Ok(staged) => {
            let computed = staged.computed_root();
            info!(
                block = pivot_number,
                root = %computed,
                total_ms = u64::try_from(total_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                account_download_ms,
                storage_download_ms,
                healing_ms = heal_timings.healing_ms,
                rebuild_ms,
                wait_peer_ms,
                verify_cpu_ms,
                disk_write_ms,
                reused_storage_accounts = storage_accounts.reused_storage_accounts,
                staging_mib,
                "Direct flat-shard snap/1 state verified in off-line ethrexdb Format v6 staging file (zero intermediate trie)"
            );
        }
        Err(err) => {
            // P2-2: Destroy staging on state-root mismatch OR key-order corruption
            // (`KeysNotStrictlyIncreasing`) so a corrupt checkpoint can never cause an infinite
            // retry loop, while preserving resumable staging on transient operational I/O errors.
            let should_destroy = match err {
                SyncError::StateRootMismatch(_, _) => true,
                SyncError::Store(StoreError::Custom(msg)) => {
                    msg.contains("strictly increasing") || msg.contains("KeysNotStrictlyIncreasing")
                }
                _ => false,
            };
            if should_destroy {
                destroy_staging_on_exit = true;
            }
        }
    }
    let Some((staged_pivot, (validated, validate_ms))) =
        build_and_authorization(stage_res, authorized)?
    else {
        return Ok(false);
    };

    super::crash_point("before_activation");
    let published = publish_ethrexdb_snap_pivot_if_current(
        store,
        Some(peers),
        target,
        block_sync_state,
        pivot_header,
        validated,
        validate_ms,
        blockchain.options.max_reorg_depth,
        datadir,
        true,
        Some(staged_pivot),
    )
    .await?;
    super::crash_point("after_activation");
    if published {
        blockchain.clear_flat_state_cache();
        debug_assert!(validate_state_root(store.clone(), pivot_header.state_root).await);
        debug_assert!(validate_storage_root(store.clone(), pivot_header.state_root).await);
        debug!("Finished direct EthrexDB snap/1 healing, activation, and canonical publication");
        destroy_staging_on_exit = true;
    }
    Ok(published)
    })
    .await;

    // P2-3: Centralized staging lifecycle cleanup after all local writers, index builders, and
    // `bg_codes` have drained — destroys staging on publication, corruption, OR ANY error exit
    // before a resumable `manifest.bin` was committed, while preserving committed generations.
    // Also retire obsolete staging if canonical publication + WAL sync already succeeded and
    // reopened Full execution, even when a subsequent post-publication metadata WAL sync failed.
    let canonical_already_published = matches!(body_res, Ok(true))
        || (!store.is_canonical_wal_sync_pending()
            && !store.is_snap_sync_active()
            && store.get_latest_block_number().unwrap_or(0) >= pivot_header.number);
    if destroy_staging_on_exit
        || canonical_already_published
        || (body_res.is_err() && !manifest_saved)
    {
        let retire_async = canonical_already_published;
        match Arc::try_unwrap(staging) {
            Ok(st) => {
                // On successful publication, atomically rename `snap1_flat_staging` aside (< 1ms)
                // and delete the 130+ GiB retired staging directory in a bounded, shutdown-
                // cancellable background task so live FullSync catchup starts immediately. On
                // error/corruption exits, destroy synchronously (still shutdown-cancellable) so
                // disk space is reclaimed before retrying.
                let res = if retire_async {
                    st.destroy_async(target.cancel_token().clone()).await
                } else {
                    st.destroy_cancellable(target.cancel_token().clone()).await
                };
                if let Err(err) = res {
                    warn!(error = %err, "Failed to delete snap1_flat_staging during cleanup");
                }
            }
            Err(_) => {
                warn!(
                    "Could not unwrap SnapFlatStaging during cleanup; cleanup deferred to startup GC"
                );
            }
        }
    }
    if matches!(body_res, Ok(true)) {
        log_snap_sync_complete_telemetry(
            "snap/1-ethrexdb-direct",
            &telemetry_start,
            total_t0.elapsed(),
        );
    }
    body_res
}

/// Records in the staging area what it holds, for a later cycle to resume from.
///
/// Fails without doing so if one of the `builders` could not read or write the staging area.
pub(super) async fn save_flat_staging_progress(
    staging: &Arc<SnapFlatStaging>,
    builders: Option<&StreamingV6BulkCoordinator>,
    datadir: &Path,
    genesis_hash: H256,
    pivot_header: &BlockHeader,
    storage_accounts: &mut AccountStorageRoots,
    accounts_complete: bool,
) -> Result<(), SyncError> {
    // Builders carry on meanwhile, so look again right before the new manifest replaces the old one.
    let builder_error = builders.map(StreamingV6BulkCoordinator::staging_error);
    let usable = move || {
        let Some(error) = &builder_error else {
            return Ok(());
        };
        let failure = error
            .lock()
            .map_err(|_| SyncError::FlatStatePoisoned)?
            .take();
        failure.map_or(Ok(()), Err)
    };
    usable()?;
    let st = staging.clone();
    let pivot_number = pivot_header.number;
    let pivot_hash = pivot_header.hash();
    let pivot_state_root = pivot_header.state_root;
    let verified = std::mem::take(&mut storage_accounts.verified_storage_roots);
    let guard = snap_cycle_barrier(datadir).read_owned().await;
    let (verified, res) = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let res = st.commit_manifest_if(
            genesis_hash,
            accounts_complete,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            &verified,
            usable,
        );
        (verified, res)
    })
    .await?;
    storage_accounts.verified_storage_roots = verified;
    res
}

/// P0-3 + P1-7: Stream missing required bytecodes directly from final healed flat staging in
/// parallel shard chunks into a barrier-free multi-peer streaming downloader so obsolete/deleted
/// contracts never block activation, proxy duplicates skip repeated DB checks, and peak memory
/// stays O(1).
async fn reconcile_required_flat_bytecodes(
    peers: &mut PeerHandler,
    store: &Store,
    staging: &Arc<SnapFlatStaging>,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    verified_codes: Arc<VerifiedCodeSet>,
) -> Result<ReconciledFlatBytecodes, SyncError> {
    use sha2::{Digest, Sha256};

    const RECONCILE_SCAN_CHUNK: usize = 2_048;
    const LOCAL_PRESENT_CACHE_CAP: usize = 16_384;
    const MAX_CODE_SCAN_PARALLELISM: usize = 8;
    let gens_before = staging.all_byte_shard_gens();
    let staging_codes = staging.clone();
    let store_codes = store.clone();
    let verified_codes_scan = Arc::clone(&verified_codes);
    let scan_guard = snap_cycle_barrier(staging.root_dir().parent().unwrap_or(staging.root_dir()))
        .read_owned()
        .await;
    let cancel_scan = Arc::new(AtomicBool::new(false));
    struct CancelScanOnDrop(Arc<AtomicBool>);
    impl Drop for CancelScanOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let _cancel_scan_guard = CancelScanOnDrop(Arc::clone(&cancel_scan));
    let cancel_worker = Arc::clone(&cancel_scan);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<H256>>(16);
    let scan_handle = tokio::task::spawn_blocking(move || -> Result<Box<[[u8; 32]]>, SyncError> {
        let _guard = scan_guard;
        staging_codes.flush_all_overlays()?;
        type ShardCodeCommitments = [[u8; 32]; 16];
        let mut commitments =
            vec![[0u8; 32]; crate::sync::flat_staging::V6_SHARD_COUNT].into_boxed_slice();
        let shard_concurrency =
            compute_storage_prep_concurrency(&staging_codes).clamp(1, MAX_CODE_SCAN_PARALLELISM);
        let shards: Vec<usize> = (0..SHARD_COUNT).collect();
        let threads = own_threads("code-scan", shard_concurrency);
        for shard_chunk in shards.chunks(shard_concurrency) {
            if cancel_worker.load(Ordering::Acquire) {
                return Ok(commitments);
            }
            let scan = |&shard: &usize| -> Result<(usize, ShardCodeCommitments), SyncError> {
                let mut sub_hashers: [Sha256; 16] = std::array::from_fn(|_| Sha256::new());
                let mut batch = Vec::with_capacity(RECONCILE_SCAN_CHUNK);
                let mut batch_seen = rustc_hash::FxHashSet::with_capacity_and_hasher(
                    RECONCILE_SCAN_CHUNK,
                    Default::default(),
                );
                let mut local_present = rustc_hash::FxHashSet::default();
                for (scanned, entry) in staging_codes.iter_account_shard_all(shard)?.enumerate() {
                    if scanned.is_multiple_of(4_096) && cancel_worker.load(Ordering::Acquire) {
                        return Ok((shard, [[0u8; 32]; 16]));
                    }
                    let (acct_hash, acct) = entry?;
                    if acct.code_hash == *EMPTY_KECCAK_HASH {
                        continue;
                    }
                    // P1-5: Hash every non-empty `(acct_hash, code_hash)` pair in ascending
                    // key order BEFORE duplicate-skip filtering so the per-byte-shard
                    // commitment matches `SnapStagingShardedSource` bit-for-bit.
                    let sub_idx = usize::from(acct_hash.0[0] & 0x0f);
                    if let Some(hasher) = sub_hashers.get_mut(sub_idx) {
                        crate::sync::flat_staging::update_shard_code_commitment(
                            hasher,
                            acct_hash,
                            acct.code_hash,
                        );
                    }
                    if local_present.contains(&acct.code_hash)
                        || batch_seen.contains(&acct.code_hash)
                    {
                        continue;
                    }
                    if verified_codes_scan.contains(&acct.code_hash) {
                        if local_present.len() < LOCAL_PRESENT_CACHE_CAP {
                            local_present.insert(acct.code_hash);
                        }
                        continue;
                    }
                    if store_codes
                                .verify_account_code_integrity(acct.code_hash)
                                .map_err(|err| {
                                    SyncError::FileSystem(format!(
                                        "bytecode integrity read failed for {:x} during reconciliation: {err}",
                                        acct.code_hash
                                    ))
                                })?
                            {
                                verified_codes_scan.insert(acct.code_hash);
                                if local_present.len() < LOCAL_PRESENT_CACHE_CAP {
                                    local_present.insert(acct.code_hash);
                                }
                                continue;
                            }
                    // P1-4: Only insert missing code hashes into `batch_seen` so its size is
                    // strictly bounded by `RECONCILE_SCAN_CHUNK`.
                    batch_seen.insert(acct.code_hash);
                    batch.push(acct.code_hash);
                    if batch.len() >= RECONCILE_SCAN_CHUNK {
                        let to_send =
                            std::mem::replace(&mut batch, Vec::with_capacity(RECONCILE_SCAN_CHUNK));
                        batch_seen.clear();
                        if tx.blocking_send(to_send).is_err() {
                            cancel_worker.store(true, Ordering::Release);
                            return Ok((shard, [[0u8; 32]; 16]));
                        }
                    }
                }
                if !batch.is_empty() && !cancel_worker.load(Ordering::Acquire) {
                    let _ = tx.blocking_send(batch);
                }
                let digests: ShardCodeCommitments =
                    sub_hashers.map(|hasher| hasher.finalize().into());
                Ok((shard, digests))
            };
            let results: Vec<Result<(usize, ShardCodeCommitments), SyncError>> = match &threads {
                Some(threads) => {
                    threads.install(|| shard_chunk.into_par_iter().map(scan).collect())
                }
                None => shard_chunk.iter().map(scan).collect(),
            };
            for res in results {
                let (shard, digests) = res?;
                let base = shard.saturating_mul(16);
                for (off, digest) in digests.into_iter().enumerate() {
                    if let Some(slot) = commitments.get_mut(base.saturating_add(off)) {
                        *slot = digest;
                    }
                }
            }
        }
        Ok(commitments)
    });

    let first_batch = rx.recv().await;
    let total_reconciled = if let Some(first_batch) = first_batch {
        diagnostics.write().await.current_phase = "bytecodes".to_string();
        METRICS
            .current_step
            .set(CurrentStepValue::RequestingBytecodes);
        METRICS
            .bytecode_download_start_time
            .lock()
            .await
            .get_or_insert_with(SystemTime::now);
        let dl_res = download_required_codes_stream(peers, store, first_batch, rx, false).await;
        match dl_res {
            Ok(n) => n,
            Err(err) => {
                cancel_scan.store(true, Ordering::Release);
                if let Ok(Err(scan_err)) = scan_handle.await
                    && !scan_err.is_recoverable()
                {
                    return Err(scan_err);
                }
                return Err(err);
            }
        }
    } else {
        0
    };
    let code_commitments = scan_handle.await??;

    // Note: Once reconciliation finishes, `ethrexdb.code` is immutable and the mandatory uncached
    // on-disk `CodeSlab::scrub_all()` runs unconditionally inside `StreamingV6BulkCoordinator::finish`
    // concurrently with the final shard burst (or directly when zero burst shards remain) and joins
    // fail-closed right before `finish_inline_merkle_v2_sharded_bulk_session`.
    let gens_after = staging.all_byte_shard_gens();
    let verified_gens = (gens_before == gens_after).then_some(gens_before);
    *METRICS.bytecode_download_end_time.lock().await = Some(SystemTime::now());
    Ok(ReconciledFlatBytecodes::from_verified_reconciliation(
        total_reconciled,
        verified_codes,
        staging.instance_id(),
        store.backend_instance_token(),
        code_commitments,
        verified_gens,
    ))
}

/// P0-3 + P1-7: Stream missing required bytecodes directly from the final healed trie in `store`
/// into a barrier-free multi-peer streaming downloader so obsolete/deleted contracts never
/// re-enter mandatory downloads.
async fn reconcile_required_trie_bytecodes(
    peers: &mut PeerHandler,
    store: &Store,
    state_root: H256,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<u64, SyncError> {
    const RECONCILE_SCAN_CHUNK: usize = 2_048;
    const KNOWN_PRESENT_CACHE_CAP: usize = 65_536;
    let store_codes = store.clone();
    let cancel_scan = Arc::new(AtomicBool::new(false));
    struct CancelScanOnDrop(Arc<AtomicBool>);
    impl Drop for CancelScanOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let _cancel_scan_guard = CancelScanOnDrop(Arc::clone(&cancel_scan));
    let cancel_worker = Arc::clone(&cancel_scan);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<H256>>(16);
    let scan_handle = tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        let mut batch = Vec::with_capacity(RECONCILE_SCAN_CHUNK);
        let mut batch_seen = rustc_hash::FxHashSet::with_capacity_and_hasher(
            RECONCILE_SCAN_CHUNK,
            Default::default(),
        );
        let mut known_present = rustc_hash::FxHashSet::default();
        // P0-1: Walk the trie directly with fallible RLP decoding and mandatory `take_error()`
        // check so missing trie nodes, DB read errors, or decode failures NEVER silently truncate
        // bytecode reconciliation.
        // P1-4: Only insert missing code hashes into `batch_seen` so its size is strictly bounded
        // by `RECONCILE_SCAN_CHUNK`.
        let mut iter = store_codes.open_locked_state_trie(state_root)?.into_iter();
        for (scanned, (_, node)) in iter.by_ref().enumerate() {
            if scanned.is_multiple_of(4_096) && cancel_worker.load(Ordering::Acquire) {
                return Ok(());
            }
            let ethrex_trie::Node::Leaf(leaf) = node else {
                continue;
            };
            let acct = AccountState::decode(&leaf.value)?;
            if acct.code_hash == *EMPTY_KECCAK_HASH
                || known_present.contains(&acct.code_hash)
                || batch_seen.contains(&acct.code_hash)
            {
                continue;
            }
            if store_codes.verify_account_code_integrity(acct.code_hash)? {
                if known_present.len() >= KNOWN_PRESENT_CACHE_CAP {
                    known_present.clear();
                }
                known_present.insert(acct.code_hash);
                continue;
            }
            batch_seen.insert(acct.code_hash);
            batch.push(acct.code_hash);
            if batch.len() >= RECONCILE_SCAN_CHUNK {
                let to_send =
                    std::mem::replace(&mut batch, Vec::with_capacity(RECONCILE_SCAN_CHUNK));
                batch_seen.clear();
                if tx.blocking_send(to_send).is_err() {
                    cancel_worker.store(true, Ordering::Release);
                    return Ok(());
                }
            }
        }
        if let Some(err) = iter.take_error() {
            return Err(SyncError::from(err));
        }
        if !batch.is_empty() && !cancel_worker.load(Ordering::Acquire) {
            let _ = tx.blocking_send(batch);
        }
        Ok(())
    });

    let first_batch = rx.recv().await;
    let total_reconciled = if let Some(first_batch) = first_batch {
        diagnostics.write().await.current_phase = "bytecodes".to_string();
        METRICS
            .current_step
            .set(CurrentStepValue::RequestingBytecodes);
        METRICS
            .bytecode_download_start_time
            .lock()
            .await
            .get_or_insert_with(SystemTime::now);
        let dl_res = download_required_codes_stream(peers, store, first_batch, rx, false).await;
        match dl_res {
            Ok(n) => n,
            Err(err) => {
                cancel_scan.store(true, Ordering::Release);
                if let Ok(Err(scan_err)) = scan_handle.await
                    && !scan_err.is_recoverable()
                {
                    return Err(scan_err);
                }
                return Err(err);
            }
        }
    } else {
        0
    };
    scan_handle.await??;
    *METRICS.bytecode_download_end_time.lock().await = Some(SystemTime::now());
    Ok(total_reconciled)
}

/// Abstraction over one storage download round so the decoupled pivot-refresh loop
/// can be exercised cleanly in unit tests with slow/mocked account-trie builders.
trait DecoupledStorageRound {
    fn run_round<'a>(
        &'a mut self,
        peers: &'a mut PeerHandler,
        storage_accounts: &'a mut AccountStorageRoots,
        pivot_header: &'a BlockHeader,
        state_store: &'a Store,
        defer_mismatched_roots: bool,
        stop_when: Option<&'a AtomicBool>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), crate::snap::SnapError>> + Send + 'a>,
    >;
}

struct LiveTrieStorageRound {
    cycle_barrier: Arc<tokio::sync::RwLock<()>>,
}

impl DecoupledStorageRound for LiveTrieStorageRound {
    fn run_round<'a>(
        &'a mut self,
        peers: &'a mut PeerHandler,
        storage_accounts: &'a mut AccountStorageRoots,
        pivot_header: &'a BlockHeader,
        state_store: &'a Store,
        defer_mismatched_roots: bool,
        stop_when: Option<&'a AtomicBool>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), crate::snap::SnapError>> + Send + 'a>,
    > {
        let barrier = self.cycle_barrier.clone();
        Box::pin(async move {
            let _stats = stream_storage_ranges_with_options(
                peers,
                storage_accounts,
                pivot_header,
                state_store,
                defer_mismatched_roots,
                false,
                stop_when,
                Some(barrier),
            )
            .await?;
            Ok(())
        })
    }
}

/// Decoupled storage download + stale-pivot refresh loop while `build_accounts_handle`
/// and background bytecodes run concurrently.
///
/// Eliminates the 27-minute storage stall caused by `tokio::join!(build_accounts,
/// stream_storage_ranges, download_pending)` waiting for account-trie construction and
/// bytecode download to finish before refreshing a stale pivot!
#[allow(clippy::too_many_arguments)]
async fn run_decoupled_storage_while_building<R: DecoupledStorageRound>(
    peers: &mut PeerHandler,
    storage_accounts: &mut AccountStorageRoots,
    pivot_header: &mut BlockHeader,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    state_store: &Store,
    build_accounts_handle: &mut tokio::task::JoinHandle<Result<H256, SyncError>>,
    build_done: &AtomicBool,
    storage_round: &mut R,
) -> Result<(u64, u64), SyncError> {
    let mut rounds = 0u64;
    let mut pivot_refreshes = 0u64;
    let mut pivot_refreshed = false;

    loop {
        // P1-7: Once the pivot has rotated, pass `build_done` so storage exits immediately
        // as soon as account-trie construction completes and hands off to state healing.
        let stop_signal = pivot_refreshed.then_some(build_done);
        storage_round
            .run_round(
                peers,
                storage_accounts,
                pivot_header,
                state_store,
                pivot_refreshed,
                stop_signal,
            )
            .await?;
        rounds = rounds.saturating_add(1);

        if storage_accounts.accounts_with_storage_root.is_empty() {
            break;
        }
        if build_accounts_handle.is_finished() || build_done.load(Ordering::Acquire) {
            debug!(
                "Account trie build finished during decoupled storage; handing off to state healing"
            );
            break;
        }
        if !block_is_stale(pivot_header) {
            break;
        }

        // P0 #1 FIX: Refresh the stale pivot IMMEDIATELY without waiting for
        // `build_accounts_handle` or detached bytecode downloads to complete!
        let old_pivot = pivot_header.number;
        let pivot_age_s = current_unix_time().saturating_sub(pivot_header.timestamp);
        info!(
            reason = "stale_during_storage_while_building_accounts",
            old_pivot,
            pivot_age_s,
            build_accounts_running = true,
            pending_storage_accounts = storage_accounts.accounts_with_storage_root.len(),
            reused_storage_accounts = storage_accounts.reused_storage_accounts,
            "Refreshing stale snap pivot immediately without waiting for account trie build or bytecodes"
        );
        *pivot_header = update_pivot(
            pivot_header.number,
            pivot_header.timestamp,
            peers,
            block_sync_state,
            diagnostics,
        )
        .await?;
        pivot_refreshed = true;
        pivot_refreshes = pivot_refreshes.saturating_add(1);
    }

    Ok((rounds, pivot_refreshes))
}

/// P0-3 + P1-5 barrier: guarantees `build_accounts_handle` (including any in-flight
/// `spawn_blocking` intermediate trie writes) is ALWAYS joined on every returned path AND signals
/// cooperative cancellation immediately if the enclosing future is dropped/cancelled mid-flight.
#[allow(clippy::too_many_arguments)]
async fn join_decoupled_storage_and_builder<R: DecoupledStorageRound>(
    peers: &mut PeerHandler,
    storage_accounts: &mut AccountStorageRoots,
    pivot_header: &mut BlockHeader,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    state_store: &Store,
    mut build_accounts_handle: tokio::task::JoinHandle<Result<H256, SyncError>>,
    build_done: Arc<AtomicBool>,
    cancel_build: Arc<AtomicBool>,
    storage_round: &mut R,
) -> Result<(H256, u64, u64), SyncError> {
    struct CancelOnDrop {
        cancel: Arc<AtomicBool>,
        armed: bool,
    }
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            if self.armed {
                self.cancel.store(true, Ordering::Release);
            }
        }
    }
    let mut drop_guard = CancelOnDrop {
        cancel: cancel_build.clone(),
        armed: true,
    };

    let decoupled_res = run_decoupled_storage_while_building(
        peers,
        storage_accounts,
        pivot_header,
        block_sync_state,
        diagnostics,
        state_store,
        &mut build_accounts_handle,
        &build_done,
        storage_round,
    )
    .await;

    match decoupled_res {
        Ok((rounds, refreshes)) => {
            let root = build_accounts_handle.await??;
            drop_guard.armed = false;
            Ok((root, rounds, refreshes))
        }
        Err(err) => {
            // Signal cooperative cancellation AND unconditionally await the blocking builder
            // before returning so zero DB writes can ever outlive this sync cycle (P0-3).
            cancel_build.store(true, Ordering::Release);
            let _ = build_accounts_handle.await;
            drop_guard.armed = false;
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn snap1_download_and_heal(
    peers: &mut PeerHandler,
    state_store: &Store,
    code_store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    pivot_header: &mut BlockHeader,
    code_hash_collector: &mut CodeHashCollector,
    account_state_snapshots_dir: &Path,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    state_root: H256,
    pending: Option<PendingHistory>,
) -> Result<(), SyncError> {
    let mut storage_accounts = AccountStorageRoots::default();
    let mut history = pending.map(|h| h.hashes);
    let mut bg_codes = None;
    let cycle_barrier = snap_cycle_barrier(datadir);
    if history.is_some() || !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|var| !var.is_empty())
    {
        // Read metadata directly from verified leaves before encoding the snapshots.
        diagnostics.write().await.current_phase = "account_ranges".to_string();
        let single_pivot = download_account_ranges(
            peers,
            H256::zero()..=H256::repeat_byte(0xff),
            account_state_snapshots_dir,
            pivot_header,
            block_sync_state,
            diagnostics,
            Some((&mut storage_accounts, code_hash_collector)),
            &mut history,
        )
        .await
        .map_err(|err| match err {
            crate::snap::SnapError::TargetSuperseded => SyncError::TargetSuperseded,
            crate::snap::SnapError::PivotUpdate(sync_err) => *sync_err,
            other => SyncError::Snap(other),
        })?;
        // The only prefetched data are proof-verified account snapshots
        // and their metadata. Do not start insertion, storage, or healing
        // before the original history is anchored to the consensus head.
        if let Some(rx) = history {
            diagnostics.write().await.current_phase = "headers".into();
            let hist = rx.await.map_err(|_| SyncError::NoBlockHeaders)?;
            block_sync_state.install_anchored_history(hist);
        }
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
        let state_store_for_build = state_store.clone();
        let snap_dir_owned = account_state_snapshots_dir.to_path_buf();
        let datadir_owned = datadir.to_path_buf();

        // On one fresh pivot every served storage root is already authenticated
        // by its account proof. Storage writes use a separate trie and need no
        // account reads. A mixed snapshot must be healed before using its roots.
        let overlap = can_start_storage_download(single_pivot, pivot_header);
        let mut state_leafs_healed = 0_u64;
        let mut storage_range_request_attempts = 0_u64;

        let computed_state_root = if overlap {
            diagnostics.write().await.current_phase = "storage_ranges".to_string();
            *METRICS.storage_tries_download_start_time.lock().await = Some(SystemTime::now());
            *METRICS.bytecode_download_start_time.lock().await = Some(SystemTime::now());

            // P0-3: Spawn speculative background bytecodes BEFORE spawning `build_accounts_handle`
            // so no early `?` can ever leave the blocking trie builder running unjoined!
            let detached_codes = code_hash_collector
                .spawn_background_download(
                    peers.clone(),
                    code_store.clone(),
                    false,
                    Default::default(),
                )
                .await?;
            bg_codes = Some(detached_codes);

            // P0 #1 FIX: Spawn account-trie build independently so stale pivots refresh
            // IMMEDIATELY without waiting for account trie construction or bytecodes to finish!
            // Hold a read guard on the persistent per-datadir cycle barrier inside `insert_accounts`'s
            // blocking task until `spawn_blocking` exits so even an externally cancelled future can
            // never overlap DB writes or directory deletion with the next retry cycle (P1-2).
            let rebuild_t0 = Instant::now();
            let build_done = Arc::new(AtomicBool::new(false));
            let cancel_build = Arc::new(AtomicBool::new(false));
            let build_done_worker = build_done.clone();
            let cancel_worker = cancel_build.clone();
            let builder_guard = cycle_barrier.clone().read_owned().await;
            let build_accounts_handle = tokio::spawn(async move {
                struct DoneGuard(Arc<AtomicBool>);
                impl Drop for DoneGuard {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                let _guard = DoneGuard(build_done_worker);
                let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
                let root = insert_accounts(
                    state_store_for_build,
                    &snap_dir_owned,
                    &datadir_owned,
                    &cancel_worker,
                    builder_guard,
                )
                .await?;
                *METRICS.account_tries_insert_end_time.lock().await = Some(SystemTime::now());
                Ok::<_, SyncError>(root)
            });

            let mut runner = LiveTrieStorageRound {
                cycle_barrier: cycle_barrier.clone(),
            };
            let (root, rounds, refreshes) = match join_decoupled_storage_and_builder(
                peers,
                &mut storage_accounts,
                pivot_header,
                block_sync_state,
                diagnostics,
                state_store,
                build_accounts_handle,
                build_done,
                cancel_build,
                &mut runner,
            )
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    return Err(match bg_codes.take() {
                        Some(codes) => codes.fail_with(err).await,
                        None => err,
                    });
                }
            };

            storage_range_request_attempts = storage_range_request_attempts.saturating_add(rounds);
            if refreshes > 0 {
                info!(
                    rounds,
                    pivot_refreshes = refreshes,
                    "Completed decoupled storage download rounds while account trie built"
                );
            }
            info!(
                rebuild_ms = u64::try_from(rebuild_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                "Finished account trie construction"
            );
            root
        } else {
            let rebuild_t0 = Instant::now();
            let cancel_build = Arc::new(AtomicBool::new(false));
            struct NonOverlapCancelOnDrop(Arc<AtomicBool>);
            impl Drop for NonOverlapCancelOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            let _cancel_on_drop = NonOverlapCancelOnDrop(cancel_build.clone());
            let builder_guard = cycle_barrier.clone().read_owned().await;
            let root = {
                let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
                insert_accounts(
                    state_store_for_build,
                    &snap_dir_owned,
                    &datadir_owned,
                    &cancel_build,
                    builder_guard,
                )
                .await?
            };
            *METRICS.account_tries_insert_end_time.lock().await = Some(SystemTime::now());
            info!(
                rebuild_ms = u64::try_from(rebuild_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                "Finished account trie construction"
            );
            diagnostics.write().await.current_phase = "storage_ranges".to_string();
            *METRICS.storage_tries_download_start_time.lock().await = Some(SystemTime::now());
            root
        };

        debug!("Original state root: {state_root:?}");
        debug!("Computed state root after request_account_ranges: {computed_state_root:?}");

        let needs_healing = !overlap || computed_state_root != pivot_header.state_root;
        let mut consecutive_no_progress_rounds = 0u32;
        while needs_healing
            || block_is_stale(pivot_header)
            || !storage_accounts.accounts_with_storage_root.is_empty()
        {
            if storage_range_request_attempts == 0
                && !storage_accounts.accounts_with_storage_root.is_empty()
                && !block_is_stale(pivot_header)
                && pivot_needs_proactive_storage_refresh(pivot_header, current_unix_time())
            {
                let _ = try_proactive_pre_storage_pivot_refresh(
                    pivot_header,
                    peers,
                    block_sync_state,
                    diagnostics,
                    storage_accounts.accounts_with_storage_root.len(),
                    storage_accounts.reused_storage_accounts,
                    None,
                )
                .await?;
            }
            while block_is_stale(pivot_header) {
                *pivot_header = update_pivot(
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
            let healed_state = {
                let _heal_timer = SNAP_TELEMETRY.time_healing();
                heal_state_trie_wrap_with_barrier(
                    pivot_header.state_root,
                    state_store.clone(),
                    peers,
                    calculate_staleness_timestamp(pivot_header.timestamp),
                    &mut state_leafs_healed,
                    &mut storage_accounts,
                    code_hash_collector,
                    Some(cycle_barrier.clone()),
                )
                .await?
            };
            if !healed_state {
                continue;
            };

            let pending_accounts = storage_accounts.accounts_with_storage_root.len();
            debug!(
                "Started request_storage_ranges with {pending_accounts} accounts with storage root unchanged"
            );
            storage_range_request_attempts = storage_range_request_attempts.saturating_add(1);
            // The attempt limit exists for accounts whose storage root reverted to a
            // value we already downloaded: no peer can serve those ranges, so only
            // healing gets them done. Healing is much slower per account than a range
            // download, so the limit is ignored while the pending set is large — EXCEPT
            // when consecutive rounds make zero progress (P0-2 no-progress fallback).
            if (storage_range_request_attempts < MAX_STORAGE_RANGE_REQUEST_ATTEMPTS
                || pending_accounts > MAX_PENDING_ACCOUNTS_FOR_HEALING_FALLBACK)
                && consecutive_no_progress_rounds < 2
            {
                if storage_range_request_attempts >= MAX_STORAGE_RANGE_REQUEST_ATTEMPTS {
                    warn!(
                        pending_accounts,
                        attempts = storage_range_request_attempts,
                        "Storage ranges are past the attempt limit, but too many accounts are still pending to fall back to healing. Downloading again."
                    );
                }
                let round_stats = stream_storage_ranges_with_options(
                    peers,
                    &mut storage_accounts,
                    pivot_header,
                    state_store,
                    false,
                    true,
                    None,
                    Some(cycle_barrier.clone()),
                )
                .await?;
                if round_stats.slots_downloaded > 0
                    || round_stats.accounts_completed > 0
                    || round_stats.accounts_deferred > 0
                {
                    consecutive_no_progress_rounds = 0;
                } else if !storage_accounts.accounts_with_storage_root.is_empty() {
                    consecutive_no_progress_rounds =
                        consecutive_no_progress_rounds.saturating_add(1);
                }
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
                    consecutive_no_progress_rounds,
                    "Storage could not be downloaded after multiple attempts or zero progress. Marking for healing."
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
            if !block_is_stale(pivot_header) {
                break;
            }
            debug!("Pivot became stale during storage download, restarting loop");
        }
        debug!("Finished request_storage_ranges");
        *METRICS.storage_tries_download_end_time.lock().await = Some(SystemTime::now());
    }

    diagnostics.write().await.current_phase = "healing".to_string();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
    let heal_t0 = Instant::now();
    debug!("Starting healing process");
    let mut global_state_leafs_healed: u64 = 0;
    let mut global_storage_leafs_healed: u64 = 0;
    let mut healing_done = false;
    // The pivot the local state is known to match in full. `None` until a healing pass
    // completes, since BAL replay can only build on a state whose root was verified.
    let mut completed_pivot: Option<BlockHeader> = None;
    while !healing_done {
        // This if is an edge case for the skip snap sync scenario
        if block_is_stale(pivot_header) {
            *pivot_header = update_pivot(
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
            let bal_res = {
                let _heal_timer = SNAP_TELEMETRY.time_healing();
                advance_state_via_bals(
                    code_store,
                    state_store,
                    peers,
                    base,
                    pivot_header.hash(),
                    diagnostics,
                )
                .await
            };
            match bal_res {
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

        healing_done = {
            let _heal_timer = SNAP_TELEMETRY.time_healing();
            heal_state_trie_wrap_with_barrier(
                pivot_header.state_root,
                state_store.clone(),
                peers,
                calculate_staleness_timestamp(pivot_header.timestamp),
                &mut global_state_leafs_healed,
                &mut storage_accounts,
                code_hash_collector,
                Some(cycle_barrier.clone()),
            )
            .await?
        };
        if !healing_done {
            continue;
        }
        healing_done = {
            let _heal_timer = SNAP_TELEMETRY.time_healing();
            heal_storage_trie_with_barrier(
                pivot_header.state_root,
                &storage_accounts,
                peers,
                state_store.clone(),
                HashMap::new(),
                calculate_staleness_timestamp(pivot_header.timestamp),
                &mut global_storage_leafs_healed,
                Some(cycle_barrier.clone()),
            )
            .await?
        };
        if healing_done {
            // The state now matches this pivot in full, so it can anchor the next replay.
            completed_pivot = Some(pivot_header.clone());
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
    info!(
        healing_ms = u64::try_from(heal_t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        state_leafs_healed = global_state_leafs_healed,
        storage_leafs_healed = global_storage_leafs_healed,
        reused_storage_accounts = storage_accounts.reused_storage_accounts,
        "Finished snap/1 healing phase"
    );
    if let Some(codes) = bg_codes {
        codes.cancel_and_drain().await?;
    }
    Ok(())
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
    let sync_start = Instant::now();
    let telemetry_start = SNAP_TELEMETRY.snapshot();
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
        target.cancel_token(),
    )
    .await
    {
        Ok(pivot_header) => pivot_header,
        Err(err) => {
            return Err(discard_partial_state(flat, datadir, target.cancel_token(), err).await);
        }
    };

    // Derive mandatory missing bytecodes strictly from the final caught-up `flat` state so
    // obsolete or cleared code hashes (e.g. cleared EIP-7702 delegations from earlier pivots)
    // accumulated during download can never stall bytecode fetching indefinitely.
    if let Err(err) = populate_mandatory_flat_code_hashes(
        store,
        &flat,
        &mut code_hash_collector,
        datadir,
        target.cancel_token(),
    )
    .await
    {
        return Err(discard_partial_state(flat, datadir, target.cancel_token(), err).await);
    }

    if store.is_inline_merkle_v2() {
        // Download and durably persist bytecodes + stashed pivot body BEFORE activating
        // `ethrexdb.dat`, enforce bytecode completeness in release mode, preauthorize target &
        // `max_reorg_depth`, activate under the durable pivot manifest, commit chain history canonical
        // metadata + `flushed_upto` + recovery cleanup atomically under `Store::lock_fcu`,
        // complete manifest, and only then destroy `flat`.
        if let Err(err) = prepare_pivot_dependencies(
            peers,
            store,
            &pivot_header,
            code_hash_collector,
            diagnostics,
            Some(target),
        )
        .await
        {
            return Err(discard_partial_state(flat, datadir, target.cancel_token(), err).await);
        }
        if let Err(err) =
            verify_flat_bytecodes_present(store, &flat, datadir, target.cancel_token()).await
        {
            return Err(discard_partial_state(flat, datadir, target.cancel_token(), err).await);
        }

        let Some((validated, validate_ms)) = preauthorize_ethrexdb_snap_pivot(
            store,
            peers,
            target,
            block_sync_state,
            &pivot_header,
            blockchain.options.max_reorg_depth,
            datadir,
            None,
        )
        .await?
        else {
            let _ = flat
                .destroy_cancellable(target.cancel_token().clone())
                .await;
            return Ok(false);
        };

        diagnostics.write().await.current_phase = "snap2_reconstruction".to_string();
        enter_snap2_reconstruction();
        *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
        if target.cancel_token().is_cancelled() {
            return Err(discard_partial_state(
                flat,
                datadir,
                target.cancel_token(),
                SyncError::TargetSuperseded,
            )
            .await);
        }
        let staged_pivot = {
            let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
            match reconstruct_and_stage_ethrexdb_pivot(
                store,
                &flat,
                &pivot_header,
                datadir,
                target.cancel_token(),
            )
            .await
            {
                Ok(staged) => staged,
                Err(err) => {
                    return Err(
                        discard_partial_state(flat, datadir, target.cancel_token(), err).await,
                    );
                }
            }
        };
        *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
        diagnostics.write().await.snap2_reconstructed_block = Some(pivot_header.number);

        let pub_res = publish_ethrexdb_snap_pivot_if_current(
            store,
            Some(peers),
            target,
            block_sync_state,
            &pivot_header,
            validated,
            validate_ms,
            blockchain.options.max_reorg_depth,
            datadir,
            true,
            Some(staged_pivot),
        )
        .await;
        match pub_res {
            Ok(true) => {
                blockchain.clear_flat_state_cache();
                flat.destroy_cancellable(target.cancel_token().clone())
                    .await?;
                log_snap_sync_complete_telemetry("snap/2", &telemetry_start, sync_start.elapsed());
                return Ok(true);
            }
            Ok(false) => {
                let _ = flat
                    .destroy_cancellable(target.cancel_token().clone())
                    .await;
                return Ok(false);
            }
            Err(err) => {
                if !store.is_canonical_wal_sync_pending() && !store.is_snap_sync_active() {
                    let _ = flat
                        .destroy_cancellable(target.cancel_token().clone())
                        .await;
                }
                return Err(err);
            }
        }
    }

    diagnostics.write().await.current_phase = "snap2_reconstruction".to_string();
    enter_snap2_reconstruction();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
    if target.cancel_token().is_cancelled() {
        return Err(discard_partial_state(
            flat,
            datadir,
            target.cancel_token(),
            SyncError::TargetSuperseded,
        )
        .await);
    }
    {
        let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
        if let Err(err) = reconstruct_and_verify_staged_pivot(
            store,
            &flat,
            &pivot_header,
            datadir,
            target.cancel_token(),
        )
        .await
        {
            return Err(discard_partial_state(flat, datadir, target.cancel_token(), err).await);
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
    diagnostics.write().await.snap2_reconstructed_block = Some(pivot_header.number);

    flat.destroy_cancellable(target.cancel_token().clone())
        .await?;
    blockchain.clear_flat_state_cache();

    let published = finish_snap_sync(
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
    .await?;

    if published {
        log_snap_sync_complete_telemetry("snap/2", &telemetry_start, sync_start.elapsed());
    }
    Ok(published)
}

/// Report the snap/2 trie reconstruction as the current step, counting its
/// insertions from zero so a retried attempt does not show the last one's.
fn enter_snap2_reconstruction() {
    METRICS.account_tries_inserted.store(0, Ordering::Relaxed);
    METRICS.storage_leaves_inserted.reset();
    METRICS
        .current_step
        .set(CurrentStepValue::Snap2ReconstructingState);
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
async fn discard_partial_state(
    flat: FlatState,
    datadir: &Path,
    cancel: &tokio_util::sync::CancellationToken,
    err: SyncError,
) -> SyncError {
    warn!("snap/2 sync failed ({err}); discarding partial state and restarting");
    if let Err(cleanup) = flat.destroy_cancellable(cancel.clone()).await {
        error!("failed to discard the snap/2 flat state: {cleanup}");
    }
    for dir in [
        get_account_state_snapshots_dir(datadir),
        get_account_storages_snapshots_dir(datadir),
    ] {
        if let Err(cleanup) =
            crate::sync::remove_dir_under_cycle_barrier_cancellable(dir.clone(), cancel.clone())
                .await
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
    block_sync_state: &mut SnapBlockSyncState,
    pivot_header: &BlockHeader,
    code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
    max_reorg_depth: Option<u64>,
) -> Result<bool, SyncError> {
    finish_snap_sync_inner(
        peers,
        store,
        block_sync_state,
        pivot_header,
        code_hash_collector,
        datadir,
        diagnostics,
        target,
        max_reorg_depth,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_snap_sync_inner(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    pivot_header: &BlockHeader,
    code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: &super::full::SyncTargetGuard,
    max_reorg_depth: Option<u64>,
    skip_code_hash_dir_download: bool,
) -> Result<bool, SyncError> {
    let code_hashes_dir = get_code_hashes_snapshots_dir(datadir);
    if !skip_code_hash_dir_download {
        METRICS
            .current_step
            .set(CurrentStepValue::RequestingBytecodes);
        METRICS
            .bytecode_download_start_time
            .lock()
            .await
            .get_or_insert_with(SystemTime::now);
        diagnostics.write().await.current_phase = "bytecodes".to_string();
        code_hash_collector.download_pending(peers, store).await?;
        // Release-mode cryptographic + JUMPDEST bytecode completeness check across the verified
        // pivot state trie so non-inline snap/2 backends uphold the exact same invariant as inline
        // snap/2 and trie snap/1 before canonical finalization.
        reconcile_required_trie_bytecodes(peers, store, pivot_header.state_root, diagnostics)
            .await?;
        *METRICS.bytecode_download_end_time.lock().await = Some(SystemTime::now());
    }
    store.flush_all_cfs()?;
    crate::sync::remove_dir_under_cycle_barrier_cancellable(
        code_hashes_dir,
        target.cancel_token().clone(),
    )
    .await?;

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
                    crate::sync::complete_snap_to_full_transition(
                        &snap_enabled,
                        Some(&snap_recovery),
                        &store_for_cb,
                        &blockchain,
                    );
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

/// Whether a stored header is the one its key says. The store takes the hash from the key, so
/// `header.hash()` does not tell.
fn is_header_of(header: &BlockHeader, hash: H256) -> bool {
    header.compute_block_hash(&ethrex_common::NativeCrypto) == hash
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
                    // One that is damaged is replaced.
                    let stored = store_clone.get_block_header_by_hash(hash)?;
                    if !stored.is_some_and(|header| is_header_of(&header, hash))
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
/// - **Resumed download:** the canonical rows written ahead during the download, also by an earlier
///   process, stand for headers that are stored and linked down to the canonical head, so once the
///   chain reaches one of them the rest is read from there ([`Store::staged_canonical_hashes`]).
/// - **Rehydration path:** Without such rows, walks locally stored headers in bounded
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
    let mut failed_requests: u64 = 0;
    const LOCAL_REHYDRATE_BATCH: usize = 4_096;
    const MAX_REBUILD_P2P_BATCHES: usize = 32;
    const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
    let started = Instant::now();
    let first_num = expected_num;
    let mut last_progress = started;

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

        let (rows_store, rows_num, rows_hash) = (store.clone(), expected_num, cursor);
        let staged = tokio::task::spawn_blocking(move || {
            rows_store.staged_canonical_hashes(rows_num, rows_hash)
        })
        .await
        .map_err(|e| {
            SyncError::Store(ethrex_storage::error::StoreError::Custom(e.to_string()))
        })??;
        if let Some((first, hashes)) = staged {
            info!(
                blocks = hashes.len(),
                walked = first_num.saturating_sub(expected_num),
                elapsed_ms = started.elapsed().as_millis(),
                "Resumed the header chain that was checked while it was downloaded"
            );
            rebuilt.extend((first..).zip(hashes).collect::<Vec<_>>().into_iter().rev());
            return Ok(Some((rebuilt, first.saturating_sub(1))));
        }
        if last_progress.elapsed() >= PROGRESS_INTERVAL {
            last_progress = Instant::now();
            info!(
                checked = first_num.saturating_sub(expected_num),
                remaining = expected_num,
                elapsed_s = started.elapsed().as_secs(),
                "Checking the stored header chain below the snap pivot"
            );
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
                    // A damaged one is asked for again, as the publication would refuse it every
                    // time.
                    let stored = store_clone.get_block_header_by_hash(cur)?;
                    let header_opt = match stored.filter(|header| is_header_of(header, cur)) {
                        Some(hdr) => Some(hdr),
                        None if stage_in_fullsync => store_clone
                            .get_fullsync_header_sync(num)?
                            .filter(|hdr| is_header_of(hdr, cur)),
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
                match peer_handler
                    .request_block_headers_from_hash(cursor, BlockRequestOrder::NewToOld)
                    .await
                {
                    Ok(HeaderFetchOutcome::Headers(headers)) if !headers.is_empty() => {
                        p2p_batches += 1;
                        failed_requests = 0;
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
                    // One peer that fails or sends other headers must not end the cycle: the same
                    // header is asked for again, from another peer.
                    Ok(outcome) => {
                        failed_requests += 1;
                        if failed_requests >= MAX_HEADER_FETCH_ATTEMPTS {
                            warn!(
                                number = expected_num,
                                hash = %format!("{cursor:#x}"),
                                attempts = failed_requests,
                                reason = outcome.failure_reason(),
                                "No peer sent a missing header below the snap pivot"
                            );
                            return Ok(None);
                        }
                        wait_for_next_header_peer(target, &outcome).await;
                    }
                    Err(error) => {
                        warn!(%error, "Could not ask for a missing header below the snap pivot");
                        return Ok(None);
                    }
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

/// Download the pivot block body, stash it WITH its durable `STASHED_ACCEPTED` marker, and
/// durably flush CodeSlab + chain history BEFORE activating state.
///
/// Stashing (rather than bare `add_block`) ensures an abandoned or superseded pivot can never
/// leave an unexecuted body in `BODIES` that a later shallow FCU mistakes for an executed block;
/// atomic canonical publication deletes the stash marker in the same commit batch.
/// Never rescans speculative `code_hashes_snapshot_dir` spill files (P0-3).
/// Runs a flush, which can take many seconds, away from the async worker threads.
async fn flush_blocking(
    store: &Store,
    flush: impl FnOnce(&Store) -> Result<(), StoreError> + Send + 'static,
) -> Result<(), SyncError> {
    let store = store.clone();
    Ok(tokio::task::spawn_blocking(move || flush(&store)).await??)
}

async fn prepare_pivot_body_and_flush(
    peers: &mut PeerHandler,
    store: &Store,
    pivot_header: &BlockHeader,
    target: Option<&super::full::SyncTargetGuard>,
) -> Result<(), SyncError> {
    let body = fetch_single_block_body(pivot_header, peers.clone(), store, target).await?;
    let block = Block::new(pivot_header.clone(), body);
    store.stash_accepted_block(block).await?;
    // Flush CodeSlab + chain history so bytecodes and stashed pivot body are durable before state activation.
    flush_blocking(store, |store| {
        store.flush_code_slab()?;
        store.flush_all_cfs()
    })
    .await
}

/// Download pending bytecodes and the stashed pivot block body and flush them durably to disk
/// BEFORE activating `ethrexdb.dat` so no post-swap failure can leave state ahead of code or bodies.
async fn prepare_pivot_dependencies(
    peers: &mut PeerHandler,
    store: &Store,
    pivot_header: &BlockHeader,
    code_hash_collector: CodeHashCollector,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    target: Option<&super::full::SyncTargetGuard>,
) -> Result<(), SyncError> {
    METRICS
        .current_step
        .set(CurrentStepValue::RequestingBytecodes);
    METRICS
        .bytecode_download_start_time
        .lock()
        .await
        .get_or_insert_with(SystemTime::now);
    diagnostics.write().await.current_phase = "bytecodes".to_string();
    code_hash_collector.download_pending(peers, store).await?;
    *METRICS.bytecode_download_end_time.lock().await = Some(SystemTime::now());
    prepare_pivot_body_and_flush(peers, store, pivot_header, target).await
}

/// Discard pre-catchup speculative code hashes and repopulate `code_hash_collector` strictly
/// with missing bytecodes still referenced by the final caught-up `flat` account state.
/// Holds the snap-cycle barrier for `datadir` across blocking scan so cancellation cannot race
/// subsequent scratch cleanup.
async fn populate_mandatory_flat_code_hashes(
    store: &Store,
    flat: &FlatState,
    code_hash_collector: &mut CodeHashCollector,
    datadir: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), SyncError> {
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    code_hash_collector.clear_spilled().await?;
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let cycle_guard = super::snap_cycle_barrier(datadir).read_owned().await;
    let store_clone = store.clone();
    let flat_clone = flat.clone();
    let cancel_clone = cancel.clone();
    let missing_codes = tokio::task::spawn_blocking(move || -> Result<Vec<H256>, SyncError> {
        let _guard = cycle_guard;
        let mut missing = Vec::new();
        let mut seen = HashSet::new();
        for (idx, entry) in flat_clone.iter_accounts().enumerate() {
            if idx & 4095 == 0 && cancel_clone.is_cancelled() {
                return Err(SyncError::TargetSuperseded);
            }
            let (_account_hash, encoded) = entry?;
            let account = AccountState::decode(&encoded)?;
            if account.code_hash != *EMPTY_KECCAK_HASH
                && seen.insert(account.code_hash)
                && !store_clone.has_account_code(account.code_hash)?
            {
                missing.push(account.code_hash);
            }
        }
        if cancel_clone.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        Ok(missing)
    })
    .await??;
    for (idx, code_hash) in missing_codes.into_iter().enumerate() {
        if idx & 4095 == 0 && cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        code_hash_collector.add(code_hash);
    }
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    Ok(())
}

/// Release-mode completeness check verifying every contract in `flat` has its bytecode durable
/// in `store` before activating `ethrexdb.dat`. Holds the snap-cycle barrier for `datadir` across
/// the blocking scan so cancellation cannot race subsequent scratch cleanup.
async fn verify_flat_bytecodes_present(
    store: &Store,
    flat: &FlatState,
    datadir: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), SyncError> {
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let cycle_guard = super::snap_cycle_barrier(datadir).read_owned().await;
    let store = store.clone();
    let flat = flat.clone();
    let cancel_clone = cancel.clone();
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        let _guard = cycle_guard;
        let verified = VerifiedCodeSet::new();
        for (idx, entry) in flat.iter_accounts().enumerate() {
            if idx & 4095 == 0 && cancel_clone.is_cancelled() {
                return Err(SyncError::TargetSuperseded);
            }
            let (account_hash, encoded) = entry?;
            let account = AccountState::decode(&encoded)?;
            if account.code_hash != *EMPTY_KECCAK_HASH && !verified.contains(&account.code_hash) {
                if !store.verify_account_code_integrity(account.code_hash)? {
                    return Err(SyncError::Store(StoreError::Custom(format!(
                        "missing or corrupt bytecode {:x} for account {:x} before snap/2 pivot activation",
                        account.code_hash, account_hash
                    ))));
                }
                verified.insert(account.code_hash);
            }
        }
        if cancel_clone.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        Ok(())
    })
    .await??;
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    Ok(())
}

fn exceeds_max_reorg_depth_contiguous(
    store: &Store,
    validated: &ValidatedCanonicalChain,
    max_reorg_depth: Option<u64>,
) -> Result<bool, SyncError> {
    let Some(limit) = max_reorg_depth else {
        return Ok(false);
    };
    let (_, current_head) = store.canonical_head_snapshot();
    let anchor_height = validated.anchor_height();
    if current_head.number.saturating_sub(anchor_height) <= limit {
        return Ok(false);
    }
    let min_needed = current_head.number.saturating_sub(limit);
    let Some(hash_at_min_needed) = validated.hash_at(min_needed) else {
        return Ok(true);
    };
    Ok(!store
        .get_canonical_block_hash_sync(min_needed)?
        .is_some_and(|h| h == hash_at_min_needed))
}

/// The validation of the whole header chain below a pivot, started before its result is needed.
struct ChainValidation {
    pivot_hash: H256,
    task: tokio::task::JoinHandle<Result<(Option<ValidatedCanonicalChain>, u64), StoreError>>,
}

impl ChainValidation {
    /// Takes the hashes of the chain out of `block_sync_state`, so the pivot has to be final.
    fn start(
        store: &Store,
        block_sync_state: &mut SnapBlockSyncState,
        pivot_header: &BlockHeader,
    ) -> Self {
        let hint_hashes = std::mem::take(&mut block_sync_state.block_hashes);
        let (store, pivot_header) = (store.clone(), pivot_header.clone());
        Self {
            pivot_hash: pivot_header.hash(),
            task: tokio::spawn(async move {
                let started = Instant::now();
                let validated = store
                    .validate_canonical_chain_contiguous(&pivot_header, hint_hashes)
                    .await?;
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                Ok((validated, elapsed))
            }),
        }
    }

    /// The validated chain and the milliseconds it took, or `None` if the chain is broken.
    async fn finish(
        self,
        store: &Store,
        datadir: &Path,
    ) -> Result<Option<(ValidatedCanonicalChain, u64)>, SyncError> {
        let (validated, elapsed) = self.task.await??;
        if let Some(validated) = validated {
            return Ok(Some((validated, elapsed)));
        }
        // Otherwise the next cycle would take the same rows for a checked chain, and end here again.
        // Without them it walks the chain and downloads the headers that are missing.
        // The guard keeps the next cycle, which stages new rows, waiting if this one is cancelled.
        let guard = super::snap_cycle_read(datadir).await;
        let store = store.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            store.discard_staged_canonical_hashes()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("canonical row deletion join: {e}")))??;
        Ok(None)
    }

    /// Ends a cycle that fails with `error` before it needs the result, and returns the error to
    /// report.
    async fn fail_with(self, store: &Store, datadir: &Path, error: SyncError) -> SyncError {
        match self.finish(store, datadir).await {
            Ok(_) => error,
            Err(validation) => {
                error!(%validation, cycle_error = %error, "Validation of the header chain failed");
                SyncError::more_severe(error, validation)
            }
        }
    }
}

/// [`SnapFlatStaging::build_account_hash_index`] on own threads.
fn account_hash_index_apart(staging: &SnapFlatStaging) -> Result<AccountRootIndex, SyncError> {
    let threads = own_threads("account-root", rayon::current_num_threads());
    staging.build_account_hash_index_on(ACCOUNT_HASH_CACHE_DEPTH, threads.as_ref())
}

/// The root of the staged accounts and its hash index, computed before they are needed.
#[derive(Clone, Default)]
struct EarlyAccountRoot(Arc<std::sync::Mutex<Option<(u64, AccountRootIndex)>>>);

type AccountRootIndex = (H256, crate::sync::flat_staging::FlatAccountHashIndex);

impl EarlyAccountRoot {
    /// The task has to be waited for before [`Self::take`], also if the result is not used: it reports
    /// failures of the staging area.
    fn start<G: Send + 'static>(
        &self,
        staging: Arc<SnapFlatStaging>,
        cycle_guard: G,
    ) -> tokio::task::JoinHandle<Result<(), SyncError>> {
        let result = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let _guard = cycle_guard;
            staging.flush_all_overlays()?;
            let account_gen = staging.account_gen();
            let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
            // Otherwise it is computed when it is needed.
            let Some(threads) = own_threads("early-root", (cores / 4).clamp(1, 4)) else {
                return Ok(());
            };
            let index =
                staging.build_account_hash_index_on(ACCOUNT_HASH_CACHE_DEPTH, Some(&threads))?;
            *result.lock().map_err(|_| SyncError::FlatStatePoisoned)? = Some((account_gen, index));
            Ok(())
        })
    }

    /// The result, unless an account has changed since.
    fn take(
        &self,
        staging: &SnapFlatStaging,
    ) -> Option<(
        Option<H256>,
        crate::sync::flat_staging::FlatAccountHashIndex,
    )> {
        let (account_gen, (root, index)) = self.0.lock().ok()?.take()?;
        (account_gen == staging.account_gen()).then_some((Some(root), index))
    }
}

/// Validate the contiguous header chain, target ancestry, explicit-FCU authorization, and
/// `--max-reorg-depth` BEFORE activating live `ethrexdb.dat` state so a superseded or rejected
/// branch never swaps live state.
/// `validation` is one that was started earlier. It only counts for the same pivot.
#[allow(clippy::too_many_arguments)]
async fn preauthorize_ethrexdb_snap_pivot(
    store: &Store,
    peers: &mut PeerHandler,
    target: &super::full::SyncTargetGuard,
    block_sync_state: &mut SnapBlockSyncState,
    pivot_header: &BlockHeader,
    max_reorg_depth: Option<u64>,
    datadir: &Path,
    validation: Option<ChainValidation>,
) -> Result<Option<(ValidatedCanonicalChain, u64)>, SyncError> {
    let validation = validation
        .filter(|started| started.pivot_hash == pivot_header.hash())
        .unwrap_or_else(|| ChainValidation::start(store, block_sync_state, pivot_header));
    let Some((validated, validate_ms)) = validation.finish(store, datadir).await? else {
        warn!(
            pivot_number = pivot_header.number,
            pivot_hash = %format!("{:#x}", pivot_header.hash()),
            "Skipping EthrexDB snap pivot activation: could not establish contiguous canonical header chain"
        );
        return Ok(None);
    };

    let (fcu_guard, approved_rev) = match target
        .acquire_fcu_for_snap_pivot(store, Some(peers), pivot_header.hash(), pivot_header.number)
        .await?
    {
        super::full::SnapPivotLockOutcome::Approved(guard, rev) => (guard, rev),
        super::full::SnapPivotLockOutcome::CompetingBranch(fcu_guard) => {
            info!(
                pivot_number = pivot_header.number,
                pivot_hash = %format!("{:#x}", pivot_header.hash()),
                expected_fcu_epoch = target.target_fcu_epoch,
                current_fcu_epoch = store.fcu_epoch(),
                "Skipping EthrexDB snap pivot activation: competing target branch proven"
            );
            if store.fcu_epoch() == target.target_fcu_epoch && store.is_snap_sync_active() {
                store.clear_snap_state_locked(fcu_guard).await?;
            }
            return Ok(None);
        }
        super::full::SnapPivotLockOutcome::Inconclusive => {
            info!(
                pivot_number = pivot_header.number,
                pivot_hash = %format!("{:#x}", pivot_header.hash()),
                expected_fcu_epoch = target.target_fcu_epoch,
                current_fcu_epoch = store.fcu_epoch(),
                "Deferring EthrexDB snap pivot activation: ancestry check inconclusive (preserving checkpoint)"
            );
            return Ok(None);
        }
    };
    if !store.is_snap_sync_active() || !target.is_explicit_fcu_under_fcu_lock(&fcu_guard) {
        info!(
            pivot_number = pivot_header.number,
            "Skipping EthrexDB snap pivot activation: snap sync is no longer active or target is not an explicit FCU"
        );
        return Ok(None);
    }
    if exceeds_max_reorg_depth_contiguous(store, &validated, max_reorg_depth)? {
        warn!(
            pivot_number = pivot_header.number,
            anchor_height = validated.anchor_height(),
            max_reorg_depth,
            "Skipping EthrexDB snap pivot activation: branch exceeds configured max_reorg_depth"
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
    drop(fcu_guard);
    Ok(Some((validated, validate_ms)))
}

/// Re-acquire `Store::lock_fcu` via [`super::full::SyncTargetGuard::acquire_fcu_for_snap_pivot`],
/// re-verify active Snap mode, explicit FCU authorization, and `--max-reorg-depth`, then (if a
/// staged EthrexDB pivot handle is provided) atomically activate it UNDER `fcu_guard`, commit
/// all contiguous canonical mappings, `FLUSHED_UPTO_KEY`, and durable + in-memory recovery cleanup
/// atomically, and finalize the pivot-installation manifest under `fcu_guard` before reopening
/// Full execution.
#[allow(clippy::too_many_arguments)]
pub(super) async fn publish_ethrexdb_snap_pivot_if_current(
    store: &Store,
    peers: Option<&mut PeerHandler>,
    target: &super::full::SyncTargetGuard,
    block_sync_state: &SnapBlockSyncState,
    pivot_header: &BlockHeader,
    validated: ValidatedCanonicalChain,
    validate_ms: u64,
    max_reorg_depth: Option<u64>,
    datadir: &Path,
    complete_v2_manifest: bool,
    staged_pivot: Option<Box<dyn ethrex_storage::api::StagedInlineMerkleV2Pivot>>,
) -> Result<bool, SyncError> {
    let (fcu_guard, approved_rev) = match target
        .acquire_fcu_for_snap_pivot(store, peers, pivot_header.hash(), pivot_header.number)
        .await?
    {
        super::full::SnapPivotLockOutcome::Approved(guard, rev) => (guard, rev),
        super::full::SnapPivotLockOutcome::CompetingBranch(fcu_guard) => {
            info!(
                pivot_number = pivot_header.number,
                pivot_hash = %format!("{:#x}", pivot_header.hash()),
                expected_fcu_epoch = target.target_fcu_epoch,
                current_fcu_epoch = store.fcu_epoch(),
                "Skipping superseded EthrexDB snap pivot publication: competing target branch proven"
            );
            if store.fcu_epoch() == target.target_fcu_epoch && store.is_snap_sync_active() {
                store.clear_snap_state_locked(fcu_guard).await?;
            }
            return Ok(false);
        }
        super::full::SnapPivotLockOutcome::Inconclusive => {
            info!(
                pivot_number = pivot_header.number,
                pivot_hash = %format!("{:#x}", pivot_header.hash()),
                expected_fcu_epoch = target.target_fcu_epoch,
                current_fcu_epoch = store.fcu_epoch(),
                "Deferring EthrexDB snap pivot publication: ancestry check inconclusive (preserving checkpoint)"
            );
            return Ok(false);
        }
    };
    if !store.is_snap_sync_active() || !target.is_explicit_fcu_under_fcu_lock(&fcu_guard) {
        info!(
            pivot_number = pivot_header.number,
            "Skipping EthrexDB snap pivot publication: snap sync is no longer active or target is not an explicit FCU"
        );
        return Ok(false);
    }
    if exceeds_max_reorg_depth_contiguous(store, &validated, max_reorg_depth)? {
        warn!(
            pivot_number = pivot_header.number,
            anchor_height = validated.anchor_height(),
            max_reorg_depth,
            "Skipping EthrexDB snap pivot publication: branch exceeds configured max_reorg_depth"
        );
        if target.revalidate_exact_target_under_fcu_lock(
            store,
            &fcu_guard,
            approved_rev,
            pivot_header.hash(),
        ) {
            target.mark_reorg_rejected(approved_rev);
        }
        return Ok(false);
    }

    let validated_blocks = validated.len();
    let anchor_height = validated.anchor_height();
    let stashed_ancestors_to_clear: Vec<H256> = validated
        .hashes()
        .iter()
        .copied()
        .filter(|&h| h != pivot_header.hash() && store.is_block_stashed_accepted(h))
        .collect();

    let pivot_num = pivot_header.number;
    let pivot_hash = pivot_header.hash();
    let pivot_state_root = pivot_header.state_root;
    let cleanup_handles = block_sync_state.publication_cleanup.clone();
    let cleanup_handles_retry = cleanup_handles.clone();
    let canonical_wal_synced = Arc::new(AtomicBool::new(false));
    let canonical_wal_synced_cb = Arc::clone(&canonical_wal_synced);
    let store_for_cb = store.clone();
    let on_commit_finished: Option<Box<dyn FnOnce(bool) + Send + 'static>> = Some(Box::new(
        move |succeeded| {
            if succeeded {
                // Separate mandatory canonical WAL durability (~1 ms `fdatasync`) from
                // best-effort manifest cleanup: confirm chain history's canonical pivot commit is
                // power-loss durable BEFORE finalizing the manifest or reopening Full execution.
                let deferred_manifest =
                    complete_v2_manifest.then_some((pivot_num, pivot_hash, pivot_state_root));
                match store_for_cb.confirm_canonical_wal_sync_with_manifest(deferred_manifest) {
                    Ok(()) => {
                        canonical_wal_synced_cb.store(true, Ordering::Release);
                    }
                    Err(err) => {
                        error!(
                            pivot = pivot_num,
                            error = %err,
                            "Post-commit chain history sync_wal failed under fcu_guard; deferring Full execution reopen until WAL durability is confirmed"
                        );
                        return;
                    }
                }
                // Finalize the pivot-installation manifest INSIDE the cancellation-safe commit
                // callback while `fcu_guard` is still held and BEFORE reopening Full execution so
                // a concurrent head advancement can never race manifest finalization (P2-2).
                if complete_v2_manifest
                    && let Err(err) = store_for_cb.complete_pivot_installation(
                        pivot_num,
                        pivot_hash,
                        pivot_state_root,
                    )
                {
                    warn!(
                        pivot = pivot_num,
                        error = %err,
                        "Post-commit complete_pivot_installation failed under fcu_guard (canonical WAL already synced; startup/checkpoint reconciliation will clean up)"
                    );
                }
                if let Some((snap_enabled, snap_recovery, blockchain)) = cleanup_handles {
                    crate::sync::complete_snap_to_full_transition(
                        &snap_enabled,
                        Some(&snap_recovery),
                        &store_for_cb,
                        &blockchain,
                    );
                }
            }
        },
    ));

    // Drain persistence FIRST (before any live DB mutation), then move `fcu_guard`, `staged_pivot`
    // activation, chain history canonical FCU commit, confirmed-failure rollback, and
    // `on_commit_finished` into ONE cancellation-safe blocking task so external cancellation can
    // never release `fcu_guard` early or leave an uncommitted pivot live.
    let fcu_t0 = Instant::now();
    store
        .forkchoice_update_from_snap_contiguous_locked_with_callback(
            fcu_guard,
            validated,
            staged_pivot,
            on_commit_finished,
        )
        .await?;
    if !canonical_wal_synced.load(Ordering::Acquire) {
        // Retry mandatory WAL sync + deferred manifest reconciliation + recovery flag teardown
        // inside ONE serialized, cancellation-safe blocking task (`finalize_pending_canonical_wal`)
        // and notify the witness watcher strictly AFTER `pending_canonical_wal_sync` clears.
        let store_for_wal = store.clone();
        let store_for_cb = store.clone();
        let deferred_manifest =
            complete_v2_manifest.then_some((pivot_num, pivot_hash, pivot_state_root));
        let bc_post_wal = cleanup_handles_retry.as_ref().map(|(_, _, bc)| bc.clone());
        let _ = crate::sync::finalize_pending_canonical_wal_and_notify(
            store_for_wal,
            deferred_manifest,
            bc_post_wal,
            move || {
                if let Some((snap_enabled, snap_recovery, blockchain)) = cleanup_handles_retry {
                    crate::sync::complete_snap_to_full_transition(
                        &snap_enabled,
                        Some(&snap_recovery),
                        &store_for_cb,
                        &blockchain,
                    );
                }
            },
        )
        .await?;
    }
    let fcu_ms = u64::try_from(fcu_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    info!(
        pivot = pivot_header.number,
        validated_blocks,
        validate_ms,
        fcu_ms,
        "Validated and committed canonical EthrexDB snap-sync header chain"
    );

    // Best-effort post-publication maintenance: clear any remaining ancestor stash markers,
    // update earliest body frontier, sync chain history WAL, schedule background flush, and clean up
    // code hash scratch dir.
    for hash in stashed_ancestors_to_clear {
        if let Err(err) = store.clear_stashed_accepted_block(hash) {
            warn!(%hash, "Post-snap ancestor stash clear failed (pivot already published): {err}");
        }
    }
    if let Err(err) = store.clear_canonical_stashed_accepted_blocks() {
        warn!(
            "Post-snap clear_canonical_stashed_accepted_blocks failed (pivot already published): {err}"
        );
    }
    match compute_recovered_body_frontier(store, pivot_header.number, anchor_height).await {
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
    // Fsync chain history WAL (~1 ms) after post-publication metadata updates so `earliest_block_number`
    // and cleared ancestor stashes are guaranteed durable before reporting success or spawning
    // asynchronous SST materialization.
    {
        let store_for_wal = store.clone();
        tokio::task::spawn_blocking(move || store_for_wal.sync_wal()).await??;
    }
    if store.is_inline_merkle_v2()
        && let Err(err) = store.spawn_background_flush_all_cfs()
    {
        warn!(
            "Post-snap background chain history flush spawn failed (pivot already WAL-durable): {err}"
        );
    }
    let code_hashes_dir = get_code_hashes_snapshots_dir(datadir);
    if let Err(err) = crate::sync::remove_dir_under_cycle_barrier_cancellable(
        code_hashes_dir,
        target.cancel_token().clone(),
    )
    .await
    {
        warn!("Post-snap code_hashes_dir cleanup failed (pivot already published): {err}");
    }
    Ok(true)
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
    /// All of the state is there by now, so an outage is waited for.
    const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 8 } else { 600 });
    let headers = [header.clone()];
    let started = Instant::now();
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
        if started.elapsed() >= PATIENCE {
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
    let mut excluded_peers: Vec<H256> = Vec::new();
    let mut rotation_count: u64 = 0;
    loop {
        let (peer_id, pivot, validated_headers) = fetch_pivot_update_candidate(
            block_number,
            block_timestamp,
            peers,
            block_sync_state,
            diagnostics,
            MAX_ROTATIONS,
            &mut rotation_count,
            &mut excluded_peers,
        )
        .await?;
        if let Some(updated) = commit_pivot_update(
            peer_id,
            pivot,
            validated_headers,
            block_number,
            peers,
            block_sync_state,
            diagnostics,
        )
        .await?
        {
            return Ok(updated);
        }
        excluded_peers.push(peer_id);
    }
}

/// Resolves the authoritative latest FCU head for pivot selection, preferring
/// `peers.shared_sync_target` (`SyncManager`'s live `ArcSwap`) and consulting the legacy
/// `latest_fcu_head` mutex only when no shared target is attached.
fn resolve_pivot_fcu_head(peers: &PeerHandler, fallback: H256) -> H256 {
    peers
        .shared_sync_target
        .get()
        .map(|shared| shared.load().head)
        .unwrap_or_else(|| {
            peers
                .latest_fcu_head
                .try_lock()
                .map(|head| *head)
                .unwrap_or(fallback)
        })
}

/// Network-only candidate discovery + validated header range fetch for pivot rotation.
/// Does NOT mutate `block_sync_state` or `store`, so callers may bound this step with an
/// independent timeout (e.g., best-effort proactive pre-storage refresh) without risking
/// partial checkpoint commits.
#[allow(clippy::too_many_arguments)]
async fn fetch_pivot_update_candidate(
    block_number: u64,
    block_timestamp: u64,
    peers: &mut PeerHandler,
    block_sync_state: &SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    max_rotations: u64,
    rotation_count: &mut u64,
    excluded_peers: &mut Vec<H256>,
) -> Result<(H256, BlockHeader, Vec<BlockHeader>), SyncError> {
    const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
    const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

    // We multiply the estimation by 0.9 in order to account for missing slots (~9% in tesnets)
    #[allow(clippy::as_conversions)] // f64 MISSING_SLOTS_PERCENTAGE heuristic estimate
    let estimated_blocks = ((current_unix_time()
        .saturating_sub(block_timestamp)
        .checked_div(*SECONDS_PER_BLOCK)
        .unwrap_or(0)) as f64
        * MISSING_SLOTS_PERCENTAGE) as u64;
    let new_pivot_block_number = block_number.saturating_add(estimated_blocks);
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
    let pivot_distance = PIVOT_DISTANCE.min(u64::try_from(*SNAP_LIMIT).unwrap_or(u64::MAX) / 2);
    let fcu_head = resolve_pivot_fcu_head(peers, H256::zero());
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
        if *rotation_count >= max_rotations {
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
                    failure_reason: Some(format!("Exhausted {max_rotations} full rotations")),
                });
            return Err(SyncError::PeerHandler(
                crate::peer_handler::PeerHandlerError::BlockHeaders,
            ));
        }

        // Exponential backoff: doubles each rotation, capped at MAX_RETRY_DELAY
        if *rotation_count > 0 {
            let delay = INITIAL_RETRY_DELAY.saturating_mul(1 << (*rotation_count).min(4));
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
        let fcu_head = resolve_pivot_fcu_head(peers, fcu_head);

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
                *rotation_count = rotation_count.saturating_add(1);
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
                *rotation_count = rotation_count.saturating_add(1);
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
                *rotation_count = rotation_count.saturating_add(1);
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

        // Re-sample latest forkchoice head each attempt so head advancement during backoff
        // immediately becomes visible to candidate selection (always preferring `shared_sync_target`
        // so the zero legacy `latest_fcu_head` mutex never clobbers the live FCU head).
        let fcu_head = resolve_pivot_fcu_head(peers, fcu_head);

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
                            chunk.truncate(pivot_pos.saturating_add(1));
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
                return Ok((peer_id, pivot, block_headers));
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

/// Atomically persists a validated pivot header range and updates diagnostics/metrics.
/// Always called outside any cancellable timeout so checkpoint publication cannot be
/// interrupted mid-write.
async fn commit_pivot_update(
    peer_id: H256,
    pivot: BlockHeader,
    validated_headers: Vec<BlockHeader>,
    old_block_number: u64,
    peers: &mut PeerHandler,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<Option<BlockHeader>, SyncError> {
    match block_sync_state
        .validate_and_append_pivot_headers(peers, &pivot, validated_headers)
        .await?
    {
        PivotAppendOutcome::Accepted => {}
        PivotAppendOutcome::InvalidRange => {
            warn!(
                pivot_number = pivot.number,
                pivot_hash = %format!("{:#x}", pivot.hash()),
                "update_pivot: multi-peer pivot range failed continuity validation; trying another peer without penalizing pivot peer"
            );
            return Ok(None);
        }
        PivotAppendOutcome::InconclusiveAncestry => {
            warn!(
                pivot_number = pivot.number,
                pivot_hash = %format!("{:#x}", pivot.hash()),
                "update_pivot: bridge ancestry lookup was inconclusive; trying another peer without penalizing pivot peer"
            );
            return Ok(None);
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
            old_pivot_number: old_block_number,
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
    Ok(Some(pivot))
}

fn headers_form_contiguous_chain(headers: &[BlockHeader]) -> bool {
    headers.windows(2).all(|w| {
        matches!(w, [prev, next] if next.number == prev.number.saturating_add(1) && next.parent_hash == prev.hash())
    })
}

/// Validate a batch of headers extending `(expected_parent, next_number)` toward `target`,
/// returning `(retained, next_parent, next_number, reached_target)` or `None` if any parent
/// link or block number is invalid or if `target.number` is reached with a mismatched hash.
fn validate_header_batch_toward_target(
    batch: Vec<BlockHeader>,
    mut expected_parent: H256,
    mut next_number: u64,
    target: &BlockHeader,
) -> Option<(Vec<BlockHeader>, H256, u64, bool)> {
    if batch.is_empty() || next_number > target.number {
        return None;
    }
    let target_hash = target.hash();
    let mut retained = Vec::with_capacity(batch.len());
    for header in batch {
        if header.number != next_number || header.parent_hash != expected_parent {
            return None;
        }
        let h = header.hash();
        retained.push(header);
        expected_parent = h;
        next_number = next_number.checked_add(1)?;
        if h == target_hash {
            return (next_number.saturating_sub(1) == target.number).then_some((
                retained,
                expected_parent,
                next_number,
                true,
            ));
        }
        if next_number > target.number {
            return None;
        }
    }
    Some((retained, expected_parent, next_number, false))
}

fn can_start_storage_download(single_pivot: bool, pivot: &BlockHeader) -> bool {
    single_pivot && !block_is_stale(pivot)
}

/// Maximum pivot age allowed when entering bulk storage download.
/// On Mainnet (`staleness_window() = 1536s`), proactively refreshing pivots aged `>= 420s`
/// ensures bulk storage starts on a fresh `< 60s` pivot well inside every peer's snapshot
/// retention window, avoiding immediate mass-stale cohort resets and extra pivot cycles.
const PROACTIVE_STORAGE_PIVOT_MAX_AGE_SECS: u64 = 420;

pub(crate) fn pivot_needs_proactive_storage_refresh(pivot_header: &BlockHeader, now: u64) -> bool {
    let half_window = staleness_window() / 2;
    let max_age = PROACTIVE_STORAGE_PIVOT_MAX_AGE_SECS.min(half_window);
    max_age > 0 && now.saturating_sub(pivot_header.timestamp) >= max_age
}

/// Time a pivot rotation costs before bulk storage resumes, mostly the flat state heal (measured
/// at 110 s on Mainnet).
const PIVOT_ROTATION_COST_SECS: u64 = 120;

/// Kept free before pivot expiry for the final healing, which also needs servable state.
const PIVOT_EXPIRY_MARGIN_SECS: u64 = 60;

/// Decide whether bulk storage should give up its pivot now instead of at expiry.
///
/// A rotation changes accounts in every byte-shard, so all EthrexDB v6 shards built so far are
/// lost. When the rest of the download cannot finish on this pivot, that loss is certain, and
/// rotating earlier makes it smaller. `progress` is the share of the account key space streamed;
/// the rate since the start of the round (`progress_at_start`, `elapsed`) gives the time left.
///
/// Returns the remaining duration only if the work overruns this pivot, fits on a refreshed
/// one, and the refresh extends the deadline by more than it costs.
pub(crate) fn projected_pivot_overrun(
    pivot_timestamp: u64,
    now: u64,
    elapsed: Duration,
    progress_at_start: f64,
    progress: f64,
    share: f64,
) -> Option<Duration> {
    let remaining = projected_storage_time(elapsed, progress_at_start, progress, share)?;
    let expected_age = PIVOT_DISTANCE.saturating_mul(*SECONDS_PER_BLOCK);
    rotation_is_worthwhile(
        pivot_timestamp,
        now.saturating_sub(expected_age),
        now,
        remaining,
    )
    .then_some(remaining)
}

/// Time the rest of bulk storage takes at the rate of this round, once there is enough of it to tell.
///
/// `share` is what storage had of the bytes received in the round. The headers and bytecodes that had
/// the rest are done early, so the link is free for storage then.
fn projected_storage_time(
    elapsed: Duration,
    progress_at_start: f64,
    progress: f64,
    share: f64,
) -> Option<Duration> {
    const MIN_ELAPSED: Duration = Duration::from_secs(120);
    const MIN_PROGRESS: f64 = 0.05;

    let done = progress - progress_at_start;
    if elapsed < MIN_ELAPSED || done < MIN_PROGRESS {
        return None;
    }
    Duration::try_from_secs_f64(elapsed.as_secs_f64() * (1.0 - progress).max(0.0) / done * share)
        .ok()
}

/// Whether bulk storage is projected to finish on its pivot, with a tenth to spare. A refresh would
/// then only cost time. `false` as long as it cannot be told.
pub(crate) fn rest_fits_on_pivot(
    pivot_timestamp: u64,
    now: u64,
    elapsed: Duration,
    progress_at_start: f64,
    progress: f64,
    share: f64,
) -> bool {
    projected_storage_time(elapsed, progress_at_start, progress, share).is_some_and(|remaining| {
        remaining.mul_f64(1.1) <= usable_pivot_time(now.saturating_sub(pivot_timestamp))
    })
}

/// How long a pivot of this age can still be downloaded from.
fn usable_pivot_time(age: u64) -> Duration {
    Duration::from_secs(
        staleness_window()
            .saturating_sub(age)
            .saturating_sub(PIVOT_EXPIRY_MARGIN_SECS),
    )
}

// Recheck at discovery time, before mutating the header chain or retiring the v6 session.
// A lagging forkchoice head may advance by only one block, even after a long bulk round.
fn rotation_is_worthwhile(old: u64, candidate: u64, now: u64, remaining: Duration) -> bool {
    let age = now.saturating_sub(old);
    let resumed_age = now
        .saturating_sub(candidate)
        .saturating_add(PIVOT_ROTATION_COST_SECS);
    age >= resumed_age.saturating_add(PIVOT_ROTATION_COST_SECS)
        && remaining > usable_pivot_time(age)
        && remaining <= usable_pivot_time(resumed_age)
}

/// Minimum remaining seconds before pivot staleness required to run the optional bounded
/// post-rotation `deferred_delta_heal` unblock flush (on Mainnet `staleness_window() = 1536s`,
/// a freshly rotated pivot starts `~300s` old from `PIVOT_DISTANCE = 25` plus `~120s` state
/// healing = `~420–450s` old, leaving `~1,100s` > `600s` remaining).
const POST_ROTATION_DELTA_UNBLOCK_MIN_REMAINING_SECS: u64 = 600;

/// Returns `true` when post-rotation flat state healing produced deferred delta-heal contracts on
/// a freshly rotated pivot with ample remaining staleness headroom (`>= 600s` on Mainnet, or half
/// the window on short test windows) while unscanned bulk storage shards remain on disk. Draining
/// those contracts immediately (bounded by [`POST_ROTATION_DELTA_UNBLOCK_MAX_SECONDS`]) clears
/// `healed_accounts` before opening `StreamingV6BulkCoordinator`, unblocking all 256 byte-shards
/// for overlapped background builds instead of masking ~85% of shards until post-storage healing.
fn should_flush_post_rotation_delta_heal(
    skip_pre_bulk_recovery_once: bool,
    disk_cursor_exhausted: bool,
    deferred_delta_heal: usize,
    has_pending_healed_accounts: bool,
    pivot_header: &BlockHeader,
    now: u64,
) -> bool {
    let window = staleness_window();
    let min_remaining = POST_ROTATION_DELTA_UNBLOCK_MIN_REMAINING_SECS.min(window / 2);
    let remaining = calculate_staleness_timestamp(pivot_header.timestamp).saturating_sub(now);
    !skip_pre_bulk_recovery_once
        && !disk_cursor_exhausted
        && deferred_delta_heal > 0
        && has_pending_healed_accounts
        && !block_is_stale(pivot_header)
        && remaining >= min_remaining
}

/// Short independent deadline for best-effort proactive pre-storage pivot discovery so a
/// sluggish or unadvanced consensus head can never stall bulk storage download or expire the
/// existing fresh pivot, while allowing 2–3 normal 12s Mainnet slot-tick retries during commit.
const PROACTIVE_PIVOT_REFRESH_TIMEOUT: Duration = Duration::from_secs(45);

/// Best-effort proactive pivot refresh before entering bulk storage download.
/// Candidate discovery + header fetching runs under [`PROACTIVE_PIVOT_REFRESH_TIMEOUT`] with
/// zero checkpoint mutations; checkpoint publication (`commit_pivot_update`) runs strictly
/// outside the timeout. If the deadline expires or peers cannot advance the pivot while the
/// existing pivot is still fresh (`!block_is_stale`), logs a warning and continues on the
/// current fresh pivot. Storage and fatal actor errors are always propagated.
async fn try_proactive_pre_storage_pivot_refresh(
    pivot_header: &mut BlockHeader,
    peers: &mut PeerHandler,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    pending_storage_accounts: usize,
    reused_storage_accounts: u64,
    projected_remaining: Option<Duration>,
) -> Result<bool, SyncError> {
    // Bound best-effort discovery by remaining pivot freshness so a pivot near staleness never
    // expires during proactive discovery and triggers a spurious sync-cycle retry instead of
    // handing off cleanly to ordinary stale-pivot rotation.
    let remaining_fresh_secs =
        calculate_staleness_timestamp(pivot_header.timestamp).saturating_sub(current_unix_time());
    if remaining_fresh_secs <= 5 {
        return Ok(false);
    }
    let bounded_timeout = PROACTIVE_PIVOT_REFRESH_TIMEOUT
        .min(Duration::from_secs(remaining_fresh_secs.saturating_sub(5)));
    try_proactive_pre_storage_pivot_refresh_with_timeout(
        pivot_header,
        peers,
        block_sync_state,
        diagnostics,
        pending_storage_accounts,
        reused_storage_accounts,
        projected_remaining,
        bounded_timeout,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn try_proactive_pre_storage_pivot_refresh_with_timeout(
    pivot_header: &mut BlockHeader,
    peers: &mut PeerHandler,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    pending_storage_accounts: usize,
    reused_storage_accounts: u64,
    projected_remaining: Option<Duration>,
    timeout: Duration,
) -> Result<bool, SyncError> {
    let old_pivot = pivot_header.number;
    let pivot_age_s = current_unix_time().saturating_sub(pivot_header.timestamp);
    info!(
        reason = "proactive_pre_storage_refresh",
        old_pivot,
        pivot_age_s,
        pending_storage_accounts,
        reused_storage_accounts,
        timeout_secs = timeout.as_secs(),
        "Proactively refreshing aging snap pivot before entering bulk storage"
    );
    let mut proactive_rotations = 0u64;
    let mut proactive_excluded = Vec::new();
    let candidate = tokio::time::timeout(
        timeout,
        fetch_pivot_update_candidate(
            pivot_header.number,
            pivot_header.timestamp,
            peers,
            block_sync_state,
            diagnostics,
            1,
            &mut proactive_rotations,
            &mut proactive_excluded,
        ),
    )
    .await;

    match candidate {
        Ok(Ok((peer_id, new_pivot, validated_headers))) => {
            if let Some(remaining) = projected_remaining
                && !rotation_is_worthwhile(
                    pivot_header.timestamp,
                    new_pivot.timestamp,
                    current_unix_time(),
                    remaining,
                )
            {
                info!(
                    old_pivot,
                    candidate = new_pivot.number,
                    ?remaining,
                    "Skipping early rotation with insufficient pivot lifetime"
                );
                return Ok(false);
            }
            if let Some(updated) = commit_pivot_update(
                peer_id,
                new_pivot,
                validated_headers,
                old_pivot,
                peers,
                block_sync_state,
                diagnostics,
            )
            .await?
            {
                *pivot_header = updated;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        Err(_elapsed) if !block_is_stale(pivot_header) => {
            warn!(
                old_pivot,
                pivot_age_s,
                timeout_secs = timeout.as_secs(),
                "Proactive pre-storage pivot refresh timed out; continuing with current fresh pivot"
            );
            Ok(false)
        }
        Err(_elapsed) => Err(SyncError::PeerHandler(
            crate::peer_handler::PeerHandlerError::BlockHeaders,
        )),
        Ok(Err(err)) if is_benign_proactive_refresh_error(&err, pivot_header) => {
            warn!(
                error = %err,
                old_pivot,
                pivot_age_s,
                "Proactive pre-storage pivot refresh could not advance pivot; continuing with current fresh pivot"
            );
            Ok(false)
        }
        Ok(Err(err)) => Err(err),
    }
}

fn is_benign_proactive_refresh_error(err: &SyncError, pivot_header: &BlockHeader) -> bool {
    if block_is_stale(pivot_header) {
        return false;
    }
    match err {
        SyncError::PeerHandler(pe) => pe.is_recoverable(),
        SyncError::PeerTableError(ae) => ae.is_timeout(),
        _ => false,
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
    const POLL: Duration = Duration::from_millis(500);

    // Monotonic, so a wall-clock step cannot cut the wait short or stretch it.
    let start = tokio::time::Instant::now();
    loop {
        if snap2_peer_available(peers).await {
            return true;
        }
        if start.elapsed() >= SNAP2_PEER_WAIT {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// How long a snap sync waits for a snap/2 peer before deciding there is none.
const SNAP2_PEER_WAIT: Duration = Duration::from_secs(30);

/// Whether this snap sync downloads state with snap/2 rather than snap/1.
async fn use_snap2_for_state(
    snap_version: SnapVersion,
    pivot_header: &BlockHeader,
    peers: &PeerHandler,
    blockchain: &Blockchain,
) -> Result<bool, SyncError> {
    select_snap2_for_state(snap_version, pivot_header, blockchain, || {
        wait_for_snap2_peer(peers)
    })
    .await
}

/// [`use_snap2_for_state`] with the wait for a snap/2 peer injected.
///
/// Under [`SnapVersion::Auto`] snap/2 is used when the pivot carries a block
/// access list commitment and a snap/2 peer shows up, and snap/1 otherwise.
/// The operator pins skip that choice: [`SnapVersion::V1`] never uses snap/2,
/// and [`SnapVersion::V2`] fails the cycle instead of falling back, so a node
/// told to use snap/2 never ends up healing tries without saying so.
///
/// Choosing snap/1 also marks the sync as needing trie nodes. Past Amsterdam a
/// cycle starts out offering snap/2 to the peers that connect, in case it runs
/// snap/2; once it heals with snap/1, a peer that negotiated snap/2 could not
/// serve the trie nodes it asks for.
async fn select_snap2_for_state<F, Fut>(
    snap_version: SnapVersion,
    pivot_header: &BlockHeader,
    blockchain: &Blockchain,
    wait_for_peer: F,
) -> Result<bool, SyncError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let use_snap2 = match snap_version {
        SnapVersion::V1 => false,
        SnapVersion::Auto if !carries_access_lists(pivot_header) => false,
        SnapVersion::Auto => {
            let peer_arrived = wait_for_peer().await;
            if !peer_arrived {
                warn!(
                    "No snap/2 peer after {}s; falling back to snap/1 trie healing",
                    SNAP2_PEER_WAIT.as_secs()
                );
            }
            peer_arrived
        }
        SnapVersion::V2 => {
            ensure_snap2_can_sync(snap_version, pivot_header)?;
            if !wait_for_peer().await {
                return Err(SyncError::Snap2Unavailable(format!(
                    "no snap/2 peer connected within {}s",
                    SNAP2_PEER_WAIT.as_secs()
                )));
            }
            true
        }
    };
    if !use_snap2 && !blockchain.state_sync_needs_trie_nodes() {
        blockchain.set_state_sync_needs_trie_nodes(true);
    }
    Ok(use_snap2)
}

/// Whether `pivot_header` commits to a block access list, which a snap/2 sync
/// needs to roll its flat state forward. Blocks before Amsterdam do not.
fn carries_access_lists(pivot_header: &BlockHeader) -> bool {
    pivot_header.block_access_list_hash.is_some()
}

/// Fail a sync pinned to snap/2 when snap/2 cannot sync `pivot_header`.
fn ensure_snap2_can_sync(
    snap_version: SnapVersion,
    pivot_header: &BlockHeader,
) -> Result<(), SyncError> {
    if snap_version == SnapVersion::V2 && !carries_access_lists(pivot_header) {
        return Err(SyncError::Snap2Unavailable(format!(
            "pivot block {} predates Amsterdam and carries no block access lists",
            pivot_header.number
        )));
    }
    Ok(())
}

/// Commit the cycle to a snap state sync: persist the snap recovery marker and drop
/// the flat-KV and journal metadata the sync is about to make stale.
///
/// `pivot_header` is the pivot the cycle is going to sync. A sync pinned to snap/2
/// is checked against it first, and if snap/2 cannot sync it the cycle fails before
/// anything is dropped: a node escalating from full sync keeps the journal and state
/// it can still follow the chain with.
async fn enter_snap_recovery(
    store: &Store,
    fcu_guard: tokio::sync::OwnedMutexGuard<()>,
    snap_version: SnapVersion,
    pivot_header: &BlockHeader,
    on_invalidated: Box<dyn FnOnce(bool) + Send + 'static>,
) -> Result<(), SyncError> {
    ensure_snap2_can_sync(snap_version, pivot_header)?;
    store
        .invalidate_flatkeyvalue_for_snap_recovery_locked_with_callback(
            fcu_guard,
            Some(on_invalidated),
        )
        .await?;
    Ok(())
}

/// The callback [`enter_snap_recovery`] runs once the invalidation transaction has committed or
/// failed: on commit it moves the node's in-memory state into snap recovery.
///
/// It runs inside the invalidation's blocking task, which finishes even if the cycle's future is
/// dropped, so the in-memory state always follows the durable recovery marker. A snap offer raised
/// for the snap/2 peer wait is kept, since the node now state-syncs.
fn enter_snap_recovery_on_commit(
    blockchain: Arc<Blockchain>,
    snap_recovery_in_progress: Arc<AtomicBool>,
    snap_enabled: Arc<AtomicBool>,
    needs_trie_nodes: bool,
    snap2_offer: Option<Snap2OfferCommit>,
) -> Box<dyn FnOnce(bool) + Send + 'static> {
    Box::new(move |committed| {
        if !committed {
            return;
        }
        snap_recovery_in_progress.store(true, Ordering::Release);
        snap_enabled.store(true, Ordering::SeqCst);
        let enter_state_sync = || {
            blockchain.set_state_sync_active(true);
            blockchain.set_state_sync_needs_trie_nodes(needs_trie_nodes);
        };
        match snap2_offer {
            Some(offer) => offer.keep(enter_state_sync),
            None => enter_state_sync(),
        }
        blockchain.clear_flat_state_cache();
    })
}

/// snap/1 and snap/2 offered to the peers that connect while a node that withholds snap waits for
/// a snap/2 peer.
///
/// A synced EthrexDB node offers no snap while it follows the chain, so none of its peers
/// negotiated snap/2. Dropping the offer withdraws it, unless snap recovery committed first: the
/// node then state-syncs and keeps offering snap.
struct Snap2Offer {
    blockchain: Arc<Blockchain>,
    /// Whether snap recovery committed. Its commit callback runs in a blocking task that can
    /// outlive the cycle's future, and so run after this offer is dropped; both change the
    /// state-sync flags under this lock, which orders them.
    committed: Arc<std::sync::Mutex<bool>>,
}

impl Snap2Offer {
    /// Starts offering snap to the peers that connect next, or returns `None` when the node
    /// already state-syncs and so already offers it.
    ///
    /// A node that does not state-sync has both state-sync flags clear, which is what dropping
    /// the offer restores.
    fn raise(blockchain: &Arc<Blockchain>) -> Option<Self> {
        if blockchain.is_state_sync_active() {
            return None;
        }
        blockchain.set_state_sync_active(true);
        blockchain.set_state_sync_needs_trie_nodes(false);
        Some(Self {
            blockchain: Arc::clone(blockchain),
            committed: Arc::default(),
        })
    }

    /// The handle snap recovery's commit callback keeps this offer with.
    fn commit_handle(&self) -> Snap2OfferCommit {
        Snap2OfferCommit(Arc::clone(&self.committed))
    }
}

impl Drop for Snap2Offer {
    fn drop(&mut self) {
        let committed = self
            .committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*committed {
            self.blockchain.set_state_sync_active(false);
            self.blockchain.set_state_sync_needs_trie_nodes(false);
        }
    }
}

/// Keeps a [`Snap2Offer`] once snap recovery commits.
struct Snap2OfferCommit(Arc<std::sync::Mutex<bool>>);

impl Snap2OfferCommit {
    /// Runs `enter_state_sync`, which sets the state-sync flags snap recovery runs with, and
    /// keeps the offer from being withdrawn after it, whether or not the offer was dropped
    /// already.
    fn keep(self, enter_state_sync: impl FnOnce()) {
        let mut committed = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *committed = true;
        enter_state_sync();
    }
}

/// What a cycle pinned to snap/2 found while it waited for a snap/2 peer, when it found no
/// reason to fail.
enum Snap2Preflight {
    /// A snap/2 peer is connected.
    Ready {
        /// The snap offer raised for the wait, if any, which has to live until snap recovery
        /// commits.
        offer: Option<Snap2Offer>,
        /// Whether the wait disconnected the peers that did not negotiate snap/2.
        rotated_peers: bool,
    },
    /// The cycle was cancelled, an authoritative FCU superseded it, or its sync target was
    /// cleared.
    Aborted,
}

/// Waits up to [`SNAP2_PEER_WAIT`] for a snap/2 peer before a cycle pinned to snap/2 enters snap
/// recovery, outside `Store::lock_fcu`, and fails with [`SyncError::Snap2Unavailable`] when none
/// connects.
///
/// Entering snap recovery drops the journal and flat-KV metadata that a node escalating from full
/// sync still follows the chain with. Without a snap/2 peer the cycle would fail right after
/// that, so it waits for one first, and a node that finds none keeps what it had.
///
/// A node that withholds snap while it follows the chain (`withholds_snap`) has no peer that
/// negotiated snap/2, so for the wait it offers snap to new peers. The offer is withdrawn when
/// the wait ends without a peer, and handed back otherwise, to keep until snap recovery commits.
///
/// `snap2_peer_connected` is asked every 500ms. When the first answer finds no snap/2 peer, the
/// wait calls `rotate_peers` once to disconnect the peers that did not negotiate snap/2, which
/// opens their slots even when snap/1 peers fill the table.
///
/// The wait gives up as soon as `cancel_token` fires or an authoritative FCU advances
/// `fcu_epoch`, and within 500ms once the sync target is cleared. A new target in the same epoch
/// does not end it: each slot brings one, and the caller proves the pivot against the newest
/// target once the wait is over. Neither a new target nor a slow answer moves the deadline.
async fn preflight_snap2_recovery<R, P, Fut>(
    blockchain: &Arc<Blockchain>,
    withholds_snap: bool,
    rotate_peers: R,
    mut snap2_peer_connected: P,
    store: &Store,
    target: &super::full::SyncTargetGuard,
    cancel_token: &tokio_util::sync::CancellationToken,
) -> Result<Snap2Preflight, SyncError>
where
    R: FnOnce(),
    P: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    const POLL: Duration = Duration::from_millis(500);

    let offer = if withholds_snap {
        Snap2Offer::raise(blockchain)
    } else {
        None
    };
    // Subscribe before the first check, so an FCU between the two still wakes the wait.
    let mut epoch_rx = store.subscribe_fcu_epoch();
    let mut epoch_open = true;
    // One deadline on the runtime's monotonic clock, which no wakeup restarts.
    let deadline = tokio::time::sleep(SNAP2_PEER_WAIT);
    tokio::pin!(deadline);
    // Asks for a snap/2 peer until one is connected, and resolves to whether it rotated the
    // peers. It runs inside the select below, so a slow answer never holds the wait past its
    // deadline, a cancellation or an authoritative FCU.
    let probe = async move {
        let mut rotate_peers = Some(rotate_peers);
        loop {
            if snap2_peer_connected().await {
                return rotate_peers.is_none();
            }
            if let Some(rotate_peers) = rotate_peers.take() {
                rotate_peers();
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::pin!(probe);
    loop {
        if cancel_token.is_cancelled()
            || store.fcu_epoch() != target.target_fcu_epoch
            || target.current_head().is_zero()
        {
            return Ok(Snap2Preflight::Aborted);
        }
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {}
            changed = epoch_rx.changed(), if epoch_open => {
                // The store owns the sender, so it stays open; if it ever closes, the wait
                // falls back to polling instead of spinning.
                epoch_open = changed.is_ok();
            }
            () = &mut deadline => {
                return Err(SyncError::Snap2Unavailable(format!(
                    "no snap/2 peer connected within {}s",
                    SNAP2_PEER_WAIT.as_secs()
                )));
            }
            rotated_peers = &mut probe => {
                return Ok(Snap2Preflight::Ready { offer, rotated_peers });
            }
            // Clearing the sync target wakes nothing, so the check above runs on this tick too.
            () = tokio::time::sleep(POLL) => {}
        }
    }
}

/// Proves that `pivot_header` is an ancestor of the newest sync target, which moved past the
/// revision the pivot was approved at while the cycle waited for a snap/2 peer.
///
/// The outcome is decided for the revision still current once the walk ends. A walk that a
/// newer target ended or overtook runs again, up to four walks in all, while the cycle is live;
/// otherwise the outcome is [`super::full::TargetAncestryOutcome::Inconclusive`].
async fn reprove_pivot_ancestry(
    store: &Store,
    peers: &mut PeerHandler,
    target: &super::full::SyncTargetGuard,
    pivot_header: &BlockHeader,
) -> Result<super::full::TargetAncestryOutcome, SyncError> {
    use super::full::TargetAncestryOutcome;

    const MAX_WALKS: usize = 4;
    for _ in 0..MAX_WALKS {
        let rev_before_walk = target.current_rev();
        let outcome = target
            .resolve_eligibility_outside_lock_detailed(
                store,
                Some(&mut *peers),
                pivot_header.hash(),
                pivot_header.number,
                false,
            )
            .await?;
        let decided_rev = match outcome {
            TargetAncestryOutcome::Approved(rev) | TargetAncestryOutcome::CompetingBranch(rev) => {
                Some(rev)
            }
            TargetAncestryOutcome::Inconclusive => None,
        };
        if decided_rev == Some(target.current_rev()) && store.fcu_epoch() == target.target_fcu_epoch
        {
            return Ok(outcome);
        }
        if target.current_rev() == rev_before_walk || !target.may_retry_ancestry(store) {
            break;
        }
    }
    Ok(TargetAncestryOutcome::Inconclusive)
}

/// How far below the sync target head `update_pivot` picks the pivot that replaces a stale one.
///
/// A pivot goes stale `SNAP_LIMIT` blocks after its own, so the replacement stays ahead of it only
/// while it trails the head by less than that; halving `SNAP_LIMIT` leaves room for a refresh.
fn replacement_pivot_distance() -> u64 {
    PIVOT_DISTANCE.min(u64::try_from(*SNAP_LIMIT).unwrap_or(u64::MAX) / 2)
}

/// Asks a peer for `head` and the headers below it, newest first, or returns none when no peer
/// serves them.
async fn request_headers_below(mut peers: PeerHandler, head: H256) -> Vec<BlockHeader> {
    match peers
        .request_block_headers_from_hash(head, BlockRequestOrder::NewToOld)
        .await
    {
        Ok(HeaderFetchOutcome::Headers(headers)) => headers,
        _ => Vec::new(),
    }
}

/// Waits before headers are asked for again after `failed`. Ends early if the cycle is cancelled.
async fn wait_for_next_header_peer(
    target: &super::full::SyncTargetGuard,
    failed: &HeaderFetchOutcome,
) {
    let delay = match failed {
        HeaderFetchOutcome::NoPeerAvailable => Duration::from_secs(2),
        _ => Duration::from_millis(250),
    };
    tokio::select! {
        biased;
        () = target.cancel_token().cancelled() => {}
        () = tokio::time::sleep(delay) => {}
    }
}

/// `head` and the headers below it, down to the pivot that would replace a stale one.
async fn request_replacement_pivot_headers(
    peers: PeerHandler,
    store: &Store,
    target: &super::full::SyncTargetGuard,
    head: H256,
) -> Vec<BlockHeader> {
    let distance = usize::try_from(replacement_pivot_distance()).unwrap_or(usize::MAX);
    request_enough_headers_below(peers, store, target, head, distance.saturating_add(1)).await
}

/// `head` and the headers below it, newest first, at least `count` or down to genesis. A peer that fails
/// or sends fewer proves nothing, so others are asked, up to a limit. Then it returns none.
async fn request_enough_headers_below(
    mut peers: PeerHandler,
    store: &Store,
    target: &super::full::SyncTargetGuard,
    head: H256,
    count: usize,
) -> Vec<BlockHeader> {
    for _ in 0..MAX_HEADER_FETCH_ATTEMPTS {
        if target.is_cancelled() || store.fcu_epoch() != target.target_fcu_epoch {
            break;
        }
        let outcome = match peers
            .request_block_headers_from_hash(head, BlockRequestOrder::NewToOld)
            .await
        {
            Ok(HeaderFetchOutcome::Headers(headers))
                if headers.len() >= count
                    || headers.last().is_some_and(|header| header.number == 0) =>
            {
                return headers;
            }
            Ok(outcome) => outcome,
            Err(error) => {
                warn!(%error, %head, "Could not ask for headers of the sync target");
                break;
            }
        };
        wait_for_next_header_peer(target, &outcome).await;
    }
    Vec::new()
}

/// The header whose freshness decides whether a cycle escalating from full sync may drop the
/// journal and state it follows the chain with, or `None` when the cycle has no usable fresh
/// pivot.
///
/// That is `pivot_header` itself unless the cycle is an uncommitted escalation and
/// `pivot_header` is stale. Such a cycle syncs the pivot `update_pivot` replaces it with,
/// [`replacement_pivot_distance`] below `cur_head`, so that replacement has to be above
/// `pivot_header` and fresh. It counts only if a peer serves `cur_head` and the headers down to
/// it, as `fetch_headers` returns them, since `update_pivot` fetches it from peers too; headers
/// only the local node holds do not count.
async fn resolve_escalation_viability_header<F, Fut>(
    uncommitted_escalation: bool,
    pivot_header: &BlockHeader,
    cur_head: H256,
    fetch_headers: F,
) -> Option<BlockHeader>
where
    F: FnOnce(H256) -> Fut,
    Fut: std::future::Future<Output = Vec<BlockHeader>>,
{
    if !uncommitted_escalation || !block_is_stale(pivot_header) {
        return Some(pivot_header.clone());
    }
    if cur_head == pivot_header.hash() || cur_head.is_zero() {
        return None;
    }
    let pivot_distance = replacement_pivot_distance();
    let peer_batch: HashMap<H256, BlockHeader> = fetch_headers(cur_head)
        .await
        .into_iter()
        .map(|header| (header.hash(), header))
        .collect();
    let mut cursor = cur_head;
    let mut steps = 0u64;
    while let Some(header) = peer_batch.get(&cursor) {
        if steps == pivot_distance {
            let fresh_replacement = header.number > pivot_header.number && !block_is_stale(header);
            return fresh_replacement.then(|| header.clone());
        }
        if header.number == 0 {
            return None;
        }
        cursor = header.parent_hash;
        steps = steps.saturating_add(1);
    }
    None
}

/// A cycle pinned to snap/2 cleared to enter snap recovery once its snap/2 peer wait is over.
struct Snap2Approval {
    /// The sync target revision the pivot is proved against.
    approved_rev: u64,
    /// The header that has to be fresh, as [`resolve_escalation_viability_header`] picks it for
    /// the target at `approved_rev`.
    viability_header: BlockHeader,
    /// The snap offer raised for the wait, if any.
    offer: Option<Snap2Offer>,
}

/// Whether a cycle pinned to snap/2 still goes ahead once its snap/2 peer wait is over.
enum Snap2Reproof {
    /// The pivot holds against the newest sync target.
    Approved(Box<Snap2Approval>),
    /// The newest sync target is on a branch that does not contain the pivot.
    CompetingBranch,
    /// The pivot could not be proved against a target that stayed put.
    Inconclusive,
    /// The pivot is stale and the newest sync target leaves no fresh pivot to replace it.
    NoFreshPivot,
}

/// Checks a cycle pinned to snap/2 against the sync target it finds once its snap/2 peer wait
/// is over, outside `Store::lock_fcu`.
///
/// A target still at `approval.approved_rev` leaves `approval` as it is. A newer target needs
/// the pivot proved as its ancestor and the viability header picked again for it, both bound to
/// one revision: the head comes from the revision the proof was decided at, and a target that
/// moves before the lookup ends sends the cycle back to the proof, up to four attempts in all,
/// while the cycle is live. Anything but [`Snap2Reproof::Approved`] drops the snap offer, which
/// withdraws it.
async fn reprove_after_snap2_wait<F, Fut>(
    store: &Store,
    peers: &mut PeerHandler,
    target: &super::full::SyncTargetGuard,
    pivot_header: &BlockHeader,
    uncommitted_escalation: bool,
    approval: Snap2Approval,
    mut fetch_headers: F,
) -> Result<Snap2Reproof, SyncError>
where
    F: FnMut(H256) -> Fut,
    Fut: std::future::Future<Output = Vec<BlockHeader>>,
{
    use super::full::TargetAncestryOutcome;

    const MAX_ATTEMPTS: usize = 4;
    if target.current_rev() == approval.approved_rev {
        return Ok(Snap2Reproof::Approved(Box::new(approval)));
    }
    for _ in 0..MAX_ATTEMPTS {
        let rev = match reprove_pivot_ancestry(store, peers, target, pivot_header).await? {
            TargetAncestryOutcome::Approved(rev) => rev,
            TargetAncestryOutcome::CompetingBranch(_) => {
                return Ok(Snap2Reproof::CompetingBranch);
            }
            TargetAncestryOutcome::Inconclusive => return Ok(Snap2Reproof::Inconclusive),
        };
        let (head_rev, head) = target.current_rev_and_head();
        if head_rev == rev {
            let viability_header = resolve_escalation_viability_header(
                uncommitted_escalation,
                pivot_header,
                head,
                &mut fetch_headers,
            )
            .await;
            if target.current_rev() == rev {
                let Some(viability_header) = viability_header else {
                    return Ok(Snap2Reproof::NoFreshPivot);
                };
                return Ok(Snap2Reproof::Approved(Box::new(Snap2Approval {
                    approved_rev: rev,
                    viability_header,
                    offer: approval.offer,
                })));
            }
        }
        if !target.may_retry_ancestry(store) {
            break;
        }
    }
    Ok(Snap2Reproof::Inconclusive)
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

/// Fails a cycle pinned to snap/2 with [`SyncError::Snap2Unavailable`] when no snap/2 peer is
/// connected right before it takes `Store::lock_fcu` to enter snap recovery.
///
/// [`preflight_snap2_recovery`] found a peer, but the pivot reproof and the persistence drain run
/// after it. Without a peer, the cycle would drop the journal and then fail waiting for one.
/// `snap2_peer_connected` is only asked for a cycle pinned to snap/2.
async fn check_snap2_peer_before_recovery<P, Fut>(
    snap_version: SnapVersion,
    snap2_peer_connected: P,
) -> Result<(), SyncError>
where
    P: FnOnce() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if snap_version != SnapVersion::V2 || snap2_peer_connected().await {
        return Ok(());
    }
    Err(SyncError::Snap2Unavailable(
        "no snap/2 peer connected before snap recovery".to_string(),
    ))
}

#[allow(clippy::expect_used)]
pub async fn validate_state_root(store: Store, state_root: H256) -> bool {
    info!("Starting validate_state_root");
    if store.is_inline_merkle_v2() {
        let verified = tokio::task::spawn_blocking(move || store.verify_inline_merkle_v2())
            .await
            .expect("We should be able to create threads");
        let ok = matches!(verified, Ok(Some(root)) if root == state_root);
        if ok {
            info!("Successfully validated inline-Merkle v2 state tree, {state_root} found");
        } else {
            error!("Failed inline-Merkle v2 state tree validation: {verified:?}");
            std::process::exit(1);
        }
        return ok;
    }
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
    if store.is_inline_merkle_v2() {
        // `verify_inline_merkle_v2` recomputes every contract's storage root and verifies it
        // against the inline-Merkle state root.
        return validate_state_root(store, state_root).await;
    }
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
    if store.is_inline_merkle_v2() {
        let store_for_lookup = store.clone();
        store
            .visit_inline_merkle_v2_accounts(&mut |account_hash, account_state| {
                if account_state.code_hash != *EMPTY_KECCAK_HASH
                    && !store_for_lookup
                        .get_account_code(account_state.code_hash)
                        .is_ok_and(|code| code.is_some())
                {
                    error!(
                        "Missing code hash {:x} for account {:x}",
                        account_state.code_hash, account_hash
                    );
                    is_valid = false;
                }
                Ok(())
            })
            .expect("failed to scan inline-Merkle v2 accounts for bytecode validation");
    } else {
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
    }
    if !is_valid {
        std::process::exit(1);
    }
    is_valid
}

/// Build the account trie using the served storage roots.
async fn insert_accounts(
    store: Store,
    account_state_snapshots_dir: &Path,
    _: &Path,
    cancel: &Arc<AtomicBool>,
    cycle_guard: tokio::sync::OwnedRwLockReadGuard<()>,
) -> Result<H256, SyncError> {
    let mut computed_state_root = *EMPTY_TRIE_HASH;
    let mut cycle_guard = Some(cycle_guard);
    let snapshot_files = async_fs::read_dir_paths(account_state_snapshots_dir).await?;
    for snapshot_path in snapshot_files {
        if cancel.load(Ordering::Acquire) {
            return Ok(computed_state_root);
        }
        let snapshot_contents = async_fs::read_file(&snapshot_path).await?;
        let account_states_snapshot: Vec<(H256, AccountState)> =
            RLPDecode::decode(&snapshot_contents)
                .map_err(|_| SyncError::SnapshotDecodeError(snapshot_path.clone()))?;

        info!("Inserting accounts into the state trie");

        let store_clone = store.clone();
        let cancel_inner = cancel.clone();
        let guard = cycle_guard.take();
        let (current_state_root, guard) = tokio::task::spawn_blocking(
            move || -> (
                Result<H256, SyncError>,
                Option<tokio::sync::OwnedRwLockReadGuard<()>>,
            ) {
                let res = (|| -> Result<H256, SyncError> {
                    let mut trie = store_clone.open_direct_state_trie(computed_state_root)?;

                    for (account_hash, account) in account_states_snapshot {
                        if cancel_inner.load(Ordering::Acquire) {
                            return Ok(computed_state_root);
                        }
                        trie.insert(account_hash.0.to_vec(), account.encode_to_vec())?;
                    }
                    info!("Comitting to disk");
                    let current_state_root = trie.hash(&ethrex_crypto::NativeCrypto)?;
                    Ok(current_state_root)
                })();
                (res, guard)
            },
        )
        .await?;
        cycle_guard = guard;

        computed_state_root = current_state_root?;
    }
    if !cancel.load(Ordering::Acquire) {
        let snap_dir = account_state_snapshots_dir.to_path_buf();
        let cancel_inner = cancel.clone();
        let guard = cycle_guard.take();
        tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
            let _cycle_guard = guard;
            if !cancel_inner.load(Ordering::Acquire) {
                ethrex_storage::remove_dir_all_cancellable_nofollow(&snap_dir, || {
                    cancel_inner.load(Ordering::Acquire)
                })
                .map_err(|e| {
                    SyncError::Store(StoreError::Custom(format!(
                        "failed to remove account state snapshots dir: {e}"
                    )))
                })?;
            }
            Ok(())
        })
        .await??;
    }
    info!("computed_state_root {computed_state_root}");
    Ok(computed_state_root)
}

#[cfg(test)]
mod block_sync_state_tests {
    use super::*;
    use ethrex_storage::EngineType;

    #[test]
    fn early_accounts_require_a_fresh_hash_matched_snap1_head() {
        let header = BlockHeader {
            number: *MIN_FULL_BLOCKS,
            timestamp: current_unix_time(),
            ..Default::default()
        };
        assert!(eligible_probe(&header, header.hash()));
        assert!(!eligible_probe(&header, H256::zero()));
        let stale = BlockHeader {
            timestamp: current_unix_time() - staleness_window() - 1,
            number: *MIN_FULL_BLOCKS,
            ..Default::default()
        };
        assert!(!eligible_probe(&stale, stale.hash()));
        let post_fork = BlockHeader {
            block_access_list_hash: Some(H256::zero()),
            number: *MIN_FULL_BLOCKS,
            timestamp: current_unix_time(),
            ..Default::default()
        };
        assert!(!eligible_probe(&post_fork, post_fork.hash()));
    }

    #[tokio::test]
    async fn header_batches_run_side_by_side_and_keep_their_failures() {
        use std::sync::Mutex as StdMutex;
        type Finish = tokio::sync::oneshot::Sender<Result<u64, PeerHandlerError>>;
        // Each batch ends when the test says so.
        let started: StdMutex<HashMap<u64, Finish>> = Default::default();
        let start = |first: u64| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            assert!(
                started
                    .lock()
                    .unwrap()
                    .insert(first, tx)
                    .is_none_or(|old| old.is_closed())
            );
            AbortOnDropHandle::new(tokio::spawn(async move { rx.await.expect("a result") }))
        };
        let finish = |first, result| {
            let tx = started.lock().unwrap().remove(&first).unwrap();
            assert!(tx.send(result).is_ok());
        };
        let new = || HeaderFetches::<u64> {
            size: 10,
            at_once: 4,
            running: VecDeque::new(),
        };
        let firsts = |fetches: &HeaderFetches<u64>| -> Vec<u64> {
            fetches.running.iter().map(|(first, _)| *first).collect()
        };
        let settle = || tokio::time::sleep(Duration::from_millis(20));

        // The later ones end earlier, and wait for their turn.
        let mut fetches = new();
        fetches.align(1, 45, start).await.unwrap();
        assert_eq!(firsts(&fetches), [1, 11, 21, 31]);
        for first in [31, 21, 11] {
            finish(first, Ok(first));
        }
        let early = tokio::time::timeout(Duration::from_millis(20), fetches.first()).await;
        assert!(early.is_err());
        finish(1, Ok(1));
        assert_eq!(fetches.first().await.unwrap(), 1);
        fetches.align(11, 45, start).await.unwrap();
        assert_eq!(firsts(&fetches), [11, 21, 31, 41]);
        // One that has to be repeated leaves the others as they are.
        assert_eq!(fetches.first().await.unwrap(), 11);
        fetches.align(11, 45, start).await.unwrap();
        assert_eq!(firsts(&fetches), [11, 21, 31, 41]);
        fetches.give_up_first().await.unwrap();
        settle().await;
        fetches.align(11, 45, start).await.unwrap();
        // A batch that was cut short gives up the others, and none is left running.
        fetches.align(15, 45, start).await.unwrap();
        assert_eq!(firsts(&fetches), [15, 25, 35, 45]);
        settle().await;
        assert!(started.lock().unwrap()[&41].is_closed());
        // The same, but one has failed by then.
        finish(35, Err(PeerHandlerError::BlockHeaders));
        settle().await;
        assert!(fetches.align(17, 45, start).await.is_err());

        // Or it fails while it is being stopped.
        let (running, started_running) = std::sync::mpsc::channel();
        let stopped = Arc::new(std::sync::Barrier::new(4));
        let stuck = |first: u64| {
            let (running, stopped) = (running.clone(), Arc::clone(&stopped));
            AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
                running.send(()).unwrap();
                stopped.wait();
                (first != 11)
                    .then_some(first)
                    .ok_or(PeerHandlerError::BlockHeaders)
            }))
        };
        let mut fetches = new();
        fetches.align(1, 25, stuck).await.unwrap();
        for _ in 0..3 {
            started_running.recv().unwrap();
        }
        let mut close = Box::pin(fetches.close());
        assert!(futures::poll!(&mut close).is_pending());
        stopped.wait();
        assert!(close.await.is_err());

        // At the end as well, also if it panics, which must not be tried again.
        let mut fetches = new();
        fetches.align(1, 45, start).await.unwrap();
        finish(21, Err(PeerHandlerError::BlockHeaders));
        drop(started.lock().unwrap().remove(&31));
        settle().await;
        let reported = fetches.close().await.unwrap_err();
        assert!(matches!(reported, SyncError::JoinHandle(_)), "{reported}");
        settle().await;
        assert!(started.lock().unwrap()[&1].is_closed());
    }

    /// The batches of the chain are downloaded at the same time, but checked and stored in order.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn history_arrives_complete_in_overlapping_batches() {
        let mut genesis = ethrex_common::types::Genesis::try_from(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/l1.json"
        )))
        .unwrap();
        genesis.alloc.clear();
        // Batches have 12 headers in tests. The last one is full, then has one header, then two.
        for count in [36u64, 37, 38] {
            let mut provider = Store::new("", EngineType::InMemory).unwrap();
            let mut store = Store::new("", EngineType::InMemory).unwrap();
            provider.add_initial_state(genesis.clone()).await.unwrap();
            store.add_initial_state(genesis.clone()).await.unwrap();
            let mut header = genesis.get_block().header;
            let mut chain = Vec::new();
            for number in 1..=count {
                header.parent_hash = header.hash();
                header.number = number;
                header.timestamp = current_unix_time() - (count - number) * 12;
                header.hash = Default::default();
                chain.push(header.clone());
            }
            let hashes: Vec<_> = chain.iter().map(|h| (h.number, h.hash())).collect();
            provider.add_block_headers(chain).await.unwrap();
            let body = ethrex_common::types::BlockBody::default();
            provider
                .add_block(Block::new(header.clone(), body))
                .await
                .unwrap();
            provider
                .forkchoice_update(hashes.clone(), count, header.hash(), None, None)
                .await
                .unwrap();
            let (mut peers, _) =
                super::super::snap_bench::connect_peers(&provider, store.clone()).await;
            store.set_snap_sync_active(true);
            let target =
                super::super::full::SyncTargetGuard::from_epoch(store.fcu_epoch(), header.hash());
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::time::timeout(
                Duration::from_secs(20),
                anchored_history(
                    &mut peers,
                    &store,
                    &header,
                    &Default::default(),
                    &target,
                    tx,
                ),
            )
            .await
            .expect("history arrives")
            .unwrap();
            let history = rx.await.unwrap();
            let expected: Vec<_> = hashes.iter().map(|(_, hash)| *hash).collect();
            assert_eq!(history.block_hashes, expected);
            assert_eq!(history.verified_tip, Some((count, header.hash())));
            assert!(history.verified_contiguous);
            for hash in &expected {
                assert!(store.get_block_header_by_hash(*hash).unwrap().is_some());
            }

            // A restarted download goes on from there, also if the last ones are of another chain.
            let last = count - 1 - RESUMED_HEADERS_OVERLAP;
            let checkpoint = Some(header.hash());
            let stored = stored_history(&store, count - 1, checkpoint);
            let stored = stored.unwrap().unwrap();
            assert_eq!(stored.block_hashes, expected[..last as usize]);
            assert_eq!(stored.verified_tip.unwrap().0, last);
            assert_eq!(
                stored_history(&store, 3, checkpoint).unwrap().map(|_| ()),
                None
            );
            let (tx, rx) = tokio::sync::oneshot::channel();
            let diagnostics = Default::default();
            anchored_history(&mut peers, &store, &header, &diagnostics, &target, tx)
                .await
                .unwrap();
            assert_eq!(rx.await.unwrap().block_hashes, expected);

            // Killed after the checkpoint went back and before the rows were cut.
            let back = Some(expected[24]);
            let stored = stored_history(&store, count - 1, back).unwrap().unwrap();
            assert_eq!(stored.block_hashes, expected[..25 - 4]);
            assert_eq!(store.staged_canonical_tip(), Some((25, expected[24])));

            // What turns out to be wrong is gone for a restart as well, wherever that begins.
            let mut state = SnapBlockSyncState::new(store.clone());
            state.install_anchored_history(AnchoredHistoryResult {
                block_hashes: expected.clone(),
                verified_base_parent: Some((0, genesis.get_block().hash())),
                verified_tip: Some((count, header.hash())),
                verified_canonical_anchor: None,
                verified_contiguous: true,
            });
            for kept in [20usize, 0] {
                let tip = kept.checked_sub(1).map(|index| expected[index]);
                let tip = tip.unwrap_or(genesis.get_block().hash());
                let next = kept as u64 + 1;
                assert_eq!(state.step_back(kept, 0).await.unwrap(), Some((tip, next)));
                assert_eq!(state.block_hashes, expected[..kept]);
                let checkpoint = store.get_header_download_checkpoint().await.unwrap();
                assert_eq!(checkpoint, Some(tip));
                let staged = store.staged_canonical_tip();
                assert_eq!(staged, (kept > 0).then_some((kept as u64, tip)));
            }
        }
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failed_history_never_activates_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(dir.path().join("client"), EngineType::EthrexDbHybrid).unwrap();
        let mut genesis = ethrex_common::types::Genesis::try_from(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/l1.json"
        )))
        .unwrap();
        genesis.alloc.clear();
        store.add_initial_state(genesis).await.unwrap();
        let original = store.get_latest_canonical_block_hash().await.unwrap();
        let context = super::super::snap_bench::context(3, store.clone());
        let mut peers = PeerHandler::new(
            context.table.clone(),
            crate::rlpx::initiator::RLPxInitiator::spawn(context.clone()),
        );
        let (tx, hashes) = tokio::sync::oneshot::channel();
        drop(tx);
        let pending = PendingHistory {
            head: BlockHeader {
                number: *MIN_FULL_BLOCKS,
                timestamp: current_unix_time(),
                ..Default::default()
            },
            hashes,
        };
        let mut state = SnapBlockSyncState::new(store.clone());
        let diag = Arc::new(tokio::sync::RwLock::new(
            super::super::SyncDiagnostics::default(),
        ));
        let target =
            super::super::full::SyncTargetGuard::from_epoch(store.fcu_epoch(), pending.head.hash());
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            snap_sync_with_history(
                &mut peers,
                &store,
                &mut state,
                context.blockchain,
                dir.path(),
                &diag,
                &target,
                Some(pending),
            ),
        )
        .await
        .expect("history failure must wake the downloader");
        assert!(matches!(result, Err(SyncError::NoBlockHeaders)));
        assert_eq!(
            store.get_latest_canonical_block_hash().await.unwrap(),
            original
        );
        assert!(state.block_hashes.is_empty());
        assert!(!dir.path().join("snap1_trie_scratch").exists());
    }

    #[test]
    fn a_local_failure_is_reported_first_among_equally_final_errors() {
        let local = || SyncError::FileSystem("No space left on device".into());
        for (first, second) in [
            (SyncError::NoLatestCanonical, local()),
            (local(), SyncError::NoLatestCanonical),
        ] {
            assert!(matches!(
                SyncError::more_severe(first, second),
                SyncError::FileSystem(_)
            ));
        }
    }

    #[test]
    fn a_failed_final_build_is_reported_whatever_became_of_the_target() {
        let full_disk = || SyncError::Store(StoreError::Custom("No space left on device".into()));
        let result = build_and_authorization::<u8, u8>;
        assert!(matches!(result(Ok(1), Ok(Some(2))), Ok(Some((1, 2)))));
        assert!(matches!(result(Ok(1), Ok(None)), Ok(None)));
        for authorization in [
            Ok(Some(2)),
            Ok(None),
            Err(SyncError::TargetSuperseded),
            Err(SyncError::NoBlockHeaders),
        ] {
            assert!(matches!(
                result(Err(full_disk()), authorization),
                Err(SyncError::Store(_))
            ));
        }
        assert!(matches!(
            result(Err(full_disk()), Err(SyncError::NoLatestCanonical)),
            Err(SyncError::NoLatestCanonical)
        ));
    }

    #[tokio::test]
    async fn an_early_account_root_counts_until_an_account_changes() {
        let account = |nonce| ethrex_common::types::AccountState {
            nonce,
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let staging = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("staging")).unwrap());
        let key = H256::repeat_byte(0x25);
        staging.upsert_account(key, account(1)).unwrap();
        // Some in every shard, and more than one below the same prefix.
        for i in 0..2_000u64 {
            let hash = ethrex_common::utils::keccak(i.to_be_bytes());
            staging.upsert_account(hash, account(i)).unwrap();
        }
        let early = EarlyAccountRoot::default();
        let start = || early.start(Arc::clone(&staging), ());

        start().await.unwrap().unwrap();
        staging
            .upsert_slot(key, key, ethrex_common::U256::one())
            .unwrap();
        let (root, _) = early.take(&staging).expect("no account has changed");
        // One shard after another it comes to the same.
        assert_eq!(root, Some(staging.build_account_hash_index(2).unwrap().0));
        assert_eq!(root, Some(account_hash_index_apart(&staging).unwrap().0));
        assert!(early.take(&staging).is_none(), "taken");

        // It does not wait for the shared pool, nor keep others waiting for it.
        let all = || Arc::new(std::sync::Barrier::new(rayon::current_num_threads() + 1));
        let (blocked, released) = (all(), all());
        let barriers = (Arc::clone(&blocked), Arc::clone(&released));
        rayon::spawn_broadcast(move |_| {
            barriers.0.wait();
            barriers.1.wait();
        });
        blocked.wait();
        let done = tokio::time::timeout(Duration::from_secs(30), start()).await;
        released.wait();
        done.expect("independent of the shared pool")
            .unwrap()
            .unwrap();
        staging.upsert_account(key, account(2)).unwrap();
        assert!(early.take(&staging).is_none(), "outdated");

        // A staging area that can not be read is reported by the task.
        let broken = Arc::new(SnapFlatStaging::open_fresh(dir.path().join("other")).unwrap());
        broken.upsert_account(key, account(1)).unwrap();
        std::fs::remove_dir_all(dir.path().join("other")).unwrap();
        assert!(early.start(broken.clone(), ()).await.unwrap().is_err());
        assert!(early.take(&broken).is_none());
    }

    #[tokio::test]
    async fn a_validation_that_is_not_needed_any_more_still_reports_its_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new("", EngineType::InMemory).unwrap();
        let validation = |result| ChainValidation {
            pivot_hash: H256::zero(),
            task: tokio::spawn(async { result }),
        };
        let full_disk = || StoreError::Custom("No space left on device".into());
        let reported = validation(Err(full_disk()))
            .fail_with(&store, dir.path(), SyncError::NoBlockHeaders)
            .await;
        assert!(matches!(reported, SyncError::Store(_)), "{reported}");
        let reported = validation(Ok((None, 1)))
            .fail_with(&store, dir.path(), SyncError::NoBlockHeaders)
            .await;
        assert!(matches!(reported, SyncError::NoBlockHeaders), "{reported}");
        // A cancelled cycle does not delete rows once another one has the datadir.
        let next_cycle = snap_cycle_barrier(dir.path()).write_owned().await;
        let deletion = validation(Ok((None, 1)));
        let waiting = tokio::time::timeout(
            Duration::from_millis(50),
            deletion.finish(&store, dir.path()),
        );
        assert!(waiting.await.is_err());
        drop(next_cycle);
        // A pivot that is not stored has no chain.
        let mut state = SnapBlockSyncState::new(store.clone());
        let pivot = BlockHeader {
            number: 5,
            ..Default::default()
        };
        let started = ChainValidation::start(&store, &mut state, &pivot);
        assert!(started.finish(&store, dir.path()).await.unwrap().is_none());
    }

    #[test]
    fn overlapped_cycle_reports_the_failure_that_matters() {
        let full_disk = || SyncError::Store(StoreError::Custom("No space left on device".into()));
        let result = overlapped_cycle_result;
        assert!(matches!(result(Ok(()), Ok(true)), Ok(true)));
        assert!(matches!(
            result(
                Err(SyncError::TargetSuperseded),
                Err(SyncError::NoBlockHeaders)
            ),
            Ok(false)
        ));
        assert!(matches!(
            result(Ok(()), Err(SyncError::TargetSuperseded)),
            Ok(false)
        ));
        for history in [SyncError::TargetSuperseded, SyncError::NoBlockHeaders] {
            assert!(matches!(
                result(Err(history), Err(full_disk())),
                Err(SyncError::Store(_))
            ));
        }
        assert!(matches!(
            result(Err(full_disk()), Err(SyncError::FlatStatePoisoned)),
            Err(SyncError::FlatStatePoisoned)
        ));
    }

    #[test]
    fn early_storage_download_requires_one_fresh_pivot() {
        let fresh = BlockHeader {
            timestamp: current_unix_time(),
            ..Default::default()
        };
        let stale = BlockHeader {
            timestamp: current_unix_time() - staleness_window() - 1,
            ..Default::default()
        };
        assert!(can_start_storage_download(true, &fresh));
        assert!(!can_start_storage_download(false, &fresh));
        assert!(!can_start_storage_download(true, &stale));
        assert!(!can_start_storage_download(false, &stale));
    }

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

    #[tokio::test]
    async fn resume_from_checkpoint_reconstructs_full_prefix() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis = BlockHeader {
            number: 0,
            ..Default::default()
        };
        let genesis_hash = genesis.hash();
        store
            .add_block_header(genesis_hash, genesis.clone())
            .await
            .expect("store genesis");
        store
            .forkchoice_update(vec![(0, genesis_hash)], 0, genesis_hash, None, None)
            .await
            .expect("canonical genesis");

        let mut headers = Vec::new();
        let mut parent = genesis_hash;
        for n in 1u64..=5 {
            let h = BlockHeader {
                number: n,
                parent_hash: parent,
                ..Default::default()
            };
            parent = h.hash();
            headers.push(h);
        }
        let expected_hashes: Vec<H256> = headers.iter().map(|h| h.hash()).collect();
        store
            .add_block_headers(headers)
            .await
            .expect("store headers");
        store
            .set_header_download_checkpoint(parent)
            .await
            .expect("set checkpoint");

        let mut state = SnapBlockSyncState::new(store.clone());
        let resumed = state.resume_from_checkpoint().await.expect("resume");
        assert_eq!(resumed, parent);
        assert_eq!(
            state.block_hashes, expected_hashes,
            "resumed SnapBlockSyncState must reconstruct the entire downloaded prefix"
        );
    }

    #[test]
    fn validate_header_batch_rejects_incomplete_or_disconnected_ranges() {
        let h0 = BlockHeader {
            number: 10,
            ..Default::default()
        };
        let h1 = BlockHeader {
            number: 11,
            parent_hash: h0.hash(),
            ..Default::default()
        };
        let h2 = BlockHeader {
            number: 12,
            parent_hash: h1.hash(),
            ..Default::default()
        };
        let h3 = BlockHeader {
            number: 13,
            parent_hash: h2.hash(),
            ..Default::default()
        };
        // Disconnected first parent must be rejected.
        assert!(
            validate_header_batch_toward_target(vec![h1.clone()], H256::repeat_byte(0xaa), 11, &h3)
                .is_none()
        );
        // Gap in block numbers must be rejected.
        assert!(
            validate_header_batch_toward_target(vec![h1.clone(), h3.clone()], h0.hash(), 11, &h3)
                .is_none()
        );
        // Reaching target height on a different hash must be rejected.
        let wrong_h3 = BlockHeader {
            number: 13,
            parent_hash: h2.hash(),
            gas_used: 999,
            ..Default::default()
        };
        assert!(
            validate_header_batch_toward_target(
                vec![h1.clone(), h2.clone(), wrong_h3],
                h0.hash(),
                11,
                &h3
            )
            .is_none()
        );
        // Valid partial prefix returns reached = false so caller continues fetching.
        let (retained, next_parent, next_num, reached) =
            validate_header_batch_toward_target(vec![h1, h2.clone()], h0.hash(), 11, &h3)
                .expect("valid prefix");
        assert_eq!(retained.len(), 2);
        assert_eq!(next_parent, h2.hash());
        assert_eq!(next_num, 13);
        assert!(!reached);
        // Valid final batch returns reached = true.
        let (retained2, final_parent, final_next, reached2) =
            validate_header_batch_toward_target(vec![h3.clone()], next_parent, next_num, &h3)
                .expect("valid final batch");
        assert_eq!(retained2.len(), 1);
        assert_eq!(final_parent, h3.hash());
        assert_eq!(final_next, 14);
        assert!(reached2);
    }

    /// P0 #1 regression test: proves stale pivot refresh during storage download is completely
    /// decoupled from slow account-trie construction and slow bytecode downloads (zero stall!).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stale_pivot_refreshes_immediately_while_account_trie_and_bytecodes_are_slow() {
        use crate::network::{P2PContext, serve_p2p_requests};
        use crate::peer_table::PeerTableServer;
        use crate::rlpx::initiator::{RLPxInitiator, RlpxInitiatorProtocol as _};
        use crate::types::{NetworkConfig, Node};
        use crate::utils::public_key_from_signing_key;
        use ethrex_common::types::Genesis;
        use secp256k1::SecretKey;
        use std::net::{Ipv4Addr, TcpListener};
        use tokio_util::task::TaskTracker;

        let make_ctx = |key: u8, store: Store| {
            let signer = SecretKey::from_byte_array(&[key; 32]).expect("key");
            let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .expect("bind")
                .local_addr()
                .expect("addr")
                .port();
            let node = Node::new(
                Ipv4Addr::LOCALHOST.into(),
                port,
                port,
                public_key_from_signing_key(&signer),
            );
            let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
            let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
            P2PContext::new(
                node.clone(),
                NetworkConfig::from_node(&node),
                TaskTracker::new(),
                signer,
                table,
                store,
                blockchain,
                "ethrex/decoupled-pivot-test".into(),
                None,
                1000,
                100.0,
            )
            .expect("ctx")
        };

        let mut genesis = Genesis::try_from(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/l1.json"
        )))
        .expect("genesis");
        genesis.alloc.clear();

        // Build provider chain with blocks 1..=30 so `update_pivot` can advance from stale block 1
        // to fresh block `30 - PIVOT_DISTANCE` (or latest FCU-anchored pivot).
        let mut provider = Store::new("", EngineType::InMemory).expect("provider");
        provider
            .add_initial_state(genesis.clone())
            .await
            .expect("provider genesis");

        let now = current_unix_time();
        let stale_ts = now.saturating_sub(staleness_window() + 120);
        let mut parent = genesis.get_block().hash();
        let mut headers = Vec::new();
        let mut canonical = Vec::new();
        let total_blocks = PIVOT_DISTANCE + 5;
        for num in 1..=total_blocks {
            let mut blk = genesis.get_block();
            blk.header.parent_hash = parent;
            blk.header.number = num;
            blk.header.timestamp = if num == 1 { stale_ts } else { now };
            blk.header.hash = Default::default();
            let h = blk.hash();
            provider.add_block(blk.clone()).await.expect("add block");
            headers.push(blk.header);
            canonical.push((num, h));
            parent = h;
        }
        let head_hash = parent;
        provider
            .forkchoice_update(canonical, total_blocks, head_hash, None, None)
            .await
            .expect("provider fcu");

        let mut client_store = Store::new("", EngineType::InMemory).expect("client store");
        client_store
            .add_initial_state(genesis)
            .await
            .expect("client genesis");
        let mut sync_state = SnapBlockSyncState::new(client_store.clone());
        sync_state
            .process_incoming_headers(std::iter::once(headers[0].clone()))
            .await
            .expect("seed stale pivot");

        let server_ctx = make_ctx(21, provider.clone());
        server_ctx.blockchain.set_synced();
        let server_node = server_ctx.local_node.clone();
        let server_handle = tokio::spawn(serve_p2p_requests(server_ctx));

        let client_ctx = make_ctx(22, client_store.clone());
        let initiator = RLPxInitiator::spawn(client_ctx.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        initiator.initiate(server_node).expect("dial");
        tokio::time::timeout(Duration::from_secs(10), async {
            while client_ctx.table.peer_count().await.expect("count") < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect");

        let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
        *peers.latest_fcu_head.lock().await = head_hash;

        // Deliberately slow account-trie build (10s!) simulating a 30-min Mainnet intermediate trie build.
        let mut slow_build_accounts: tokio::task::JoinHandle<Result<H256, SyncError>> =
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(*EMPTY_TRIE_HASH)
            });

        // Two pending storage accounts: round 1 drains the first on stale pivot 1; round 2 drains
        // the second ONLY AFTER pivot refreshes to the new fresh pivot!
        let mut storage_accounts = AccountStorageRoots::default();
        let acct1 = H256::repeat_byte(0x11);
        let acct2 = H256::repeat_byte(0x22);
        storage_accounts
            .accounts_with_storage_root
            .insert(acct1, (Some(H256::repeat_byte(0xa1)), Vec::new()));
        storage_accounts
            .accounts_with_storage_root
            .insert(acct2, (Some(H256::repeat_byte(0xa2)), Vec::new()));

        struct TwoRoundStaleMock {
            seen_pivots: Vec<(u64, bool)>,
            acct1: H256,
            acct2: H256,
        }
        impl DecoupledStorageRound for TwoRoundStaleMock {
            fn run_round<'a>(
                &'a mut self,
                _peers: &'a mut PeerHandler,
                storage_accounts: &'a mut AccountStorageRoots,
                pivot_header: &'a BlockHeader,
                _state_store: &'a Store,
                defer_mismatched_roots: bool,
                _stop_when: Option<&'a AtomicBool>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<(), crate::snap::SnapError>>
                        + Send
                        + 'a,
                >,
            > {
                self.seen_pivots
                    .push((pivot_header.number, defer_mismatched_roots));
                if self.seen_pivots.len() == 1 {
                    storage_accounts
                        .accounts_with_storage_root
                        .remove(&self.acct1);
                } else {
                    storage_accounts
                        .accounts_with_storage_root
                        .remove(&self.acct2);
                }
                Box::pin(async { Ok(()) })
            }
        }

        let mut pivot_header = headers[0].clone();
        assert!(block_is_stale(&pivot_header));
        let diagnostics = Arc::new(tokio::sync::RwLock::new(
            super::super::SyncDiagnostics::default(),
        ));
        let mut runner = TwoRoundStaleMock {
            seen_pivots: Vec::new(),
            acct1,
            acct2,
        };
        let build_done = AtomicBool::new(false);

        let t0 = Instant::now();
        let (rounds, refreshes) = tokio::time::timeout(
            Duration::from_secs(5),
            run_decoupled_storage_while_building(
                &mut peers,
                &mut storage_accounts,
                &mut pivot_header,
                &mut sync_state,
                &diagnostics,
                &client_store,
                &mut slow_build_accounts,
                &build_done,
                &mut runner,
            ),
        )
        .await
        .expect("pivot refresh must NEVER stall waiting for slow account-trie build")
        .expect("decoupled storage loop");

        let elapsed = t0.elapsed();
        assert_eq!(rounds, 2);
        assert_eq!(refreshes, 1);
        assert!(
            !slow_build_accounts.is_finished(),
            "storage finished and refreshed pivot while 10s account-trie build was STILL running"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "expected prompt decoupled refresh, took {elapsed:?}"
        );
        assert!(pivot_header.number > 1);
        assert_eq!(runner.seen_pivots[0], (1, false));
        assert_eq!(runner.seen_pivots[1], (pivot_header.number, true));
        assert!(storage_accounts.accounts_with_storage_root.is_empty());

        slow_build_accounts.abort();
        server_handle.abort();
    }

    /// P0-3 regression test: when decoupled storage fails mid-cycle while a blocking account-trie
    /// builder is still executing, `join_decoupled_storage_and_builder` MUST signal cancellation
    /// and wait for the blocking thread to finish before returning (zero escaped DB writes!).
    #[tokio::test]
    async fn decoupled_storage_error_joins_blocking_builder_before_returning() {
        use crate::network::P2PContext;
        use crate::peer_table::PeerTableServer;
        use crate::rlpx::initiator::RLPxInitiator;
        use crate::types::{NetworkConfig, Node};
        use crate::utils::public_key_from_signing_key;
        use ethrex_common::types::Genesis;
        use secp256k1::SecretKey;
        use std::net::{Ipv4Addr, TcpListener};
        use tokio_util::task::TaskTracker;

        let mut store = Store::new("", EngineType::InMemory).expect("store");
        let mut genesis = Genesis::try_from(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/l1.json"
        )))
        .expect("genesis");
        genesis.alloc.clear();
        store.add_initial_state(genesis).await.expect("genesis");
        let mut sync_state = SnapBlockSyncState::new(store.clone());

        let signer = SecretKey::from_byte_array(&[31u8; 32]).expect("key");
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        let node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            port,
            port,
            public_key_from_signing_key(&signer),
        );
        let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let ctx = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            table.clone(),
            store.clone(),
            blockchain,
            "ethrex/p0-3-join-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = RLPxInitiator::spawn(ctx);
        let mut peers = PeerHandler::new(table, initiator);

        let blocking_finished = Arc::new(AtomicBool::new(false));
        let blocking_finished_worker = blocking_finished.clone();
        let build_done = Arc::new(AtomicBool::new(false));
        let cancel_build = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel_build.clone();
        let build_done_worker = build_done.clone();

        let builder_handle = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(15));
                    if cancel_worker.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(30));
                        break;
                    }
                }
                blocking_finished_worker.store(true, Ordering::Release);
            })
            .await?;
            build_done_worker.store(true, Ordering::Release);
            Ok::<H256, SyncError>(*EMPTY_TRIE_HASH)
        });

        struct FailingStorageRound;
        impl DecoupledStorageRound for FailingStorageRound {
            fn run_round<'a>(
                &'a mut self,
                _peers: &'a mut PeerHandler,
                _storage_accounts: &'a mut AccountStorageRoots,
                _pivot_header: &'a BlockHeader,
                _state_store: &'a Store,
                _defer_mismatched_roots: bool,
                _stop_when: Option<&'a AtomicBool>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<(), crate::snap::SnapError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Err(crate::snap::SnapError::NoAccountStorages)
                })
            }
        }

        let mut storage_accounts = AccountStorageRoots::default();
        let mut pivot_header = BlockHeader::default();
        let diagnostics = Arc::new(tokio::sync::RwLock::new(
            super::super::SyncDiagnostics::default(),
        ));
        let mut runner = FailingStorageRound;

        let res = join_decoupled_storage_and_builder(
            &mut peers,
            &mut storage_accounts,
            &mut pivot_header,
            &mut sync_state,
            &diagnostics,
            &store,
            builder_handle,
            build_done,
            cancel_build.clone(),
            &mut runner,
        )
        .await;

        assert!(res.is_err(), "expected storage error to propagate");
        assert!(
            cancel_build.load(Ordering::Acquire),
            "cancel_build must be signaled on storage error"
        );
        assert!(
            blocking_finished.load(Ordering::Acquire),
            "blocking account-trie builder MUST have finished BEFORE returning (P0-3)"
        );

        // P1-2: Now test external future cancellation (dropping `join_decoupled_storage_and_builder`
        // mid-flight). Verify `cancel_build` fires immediately on drop AND the persistent
        // per-datadir cycle barrier prevents a brand-new `SnapBlockSyncState` retry cycle from
        // touching `datadir` until the cancelled blocking thread finishes!
        let cancel_dir = tempfile::tempdir().expect("tempdir");
        let blocking_finished2 = Arc::new(AtomicBool::new(false));
        let bf2_worker = blocking_finished2.clone();
        let build_done2 = Arc::new(AtomicBool::new(false));
        let cancel_build2 = Arc::new(AtomicBool::new(false));
        let cancel2_worker = cancel_build2.clone();
        let held_guard = snap_cycle_barrier(cancel_dir.path()).read_owned().await;

        let builder_handle2 = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                let _cycle_guard = held_guard;
                while !cancel2_worker.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(40));
                bf2_worker.store(true, Ordering::Release);
            })
            .await?;
            Ok::<H256, SyncError>(*EMPTY_TRIE_HASH)
        });

        struct HangingStorageRound;
        impl DecoupledStorageRound for HangingStorageRound {
            fn run_round<'a>(
                &'a mut self,
                _peers: &'a mut PeerHandler,
                _storage_accounts: &'a mut AccountStorageRoots,
                _pivot_header: &'a BlockHeader,
                _state_store: &'a Store,
                _defer_mismatched_roots: bool,
                _stop_when: Option<&'a AtomicBool>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<(), crate::snap::SnapError>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(())
                })
            }
        }

        let mut hanging = HangingStorageRound;
        let timed_out = tokio::time::timeout(
            Duration::from_millis(30),
            join_decoupled_storage_and_builder(
                &mut peers,
                &mut storage_accounts,
                &mut pivot_header,
                &mut sync_state,
                &diagnostics,
                &store,
                builder_handle2,
                build_done2,
                cancel_build2.clone(),
                &mut hanging,
            ),
        )
        .await;
        assert!(timed_out.is_err(), "future was externally cancelled");
        assert!(
            cancel_build2.load(Ordering::Acquire),
            "Drop guard MUST signal cancel_build immediately on future cancellation (P1-2)"
        );
        // Next sync cycle creates a FRESH `SnapBlockSyncState::new` and waits on the persistent
        // per-datadir cycle barrier — MUST wait until the cancelled blocking thread finishes!
        let _fresh_next_cycle_state = SnapBlockSyncState::new(store.clone());
        wait_for_snap_cycle_barrier(cancel_dir.path()).await;
        assert!(
            blocking_finished2.load(Ordering::Acquire),
            "persistent cycle barrier MUST serialize next cycle behind cancelled blocking builder (P1-2)"
        );
    }

    #[test]
    fn early_rotation_only_when_rest_overruns_this_pivot_but_fits_the_next() {
        if staleness_window() != 1_536 {
            return; // devnet overrides
        }
        let now = 2_000_000_000u64;
        let check = |age: u64, elapsed: u64, start: f64, progress: f64| {
            projected_pivot_overrun(
                now - age,
                now,
                Duration::from_secs(elapsed),
                start,
                progress,
                1.0,
            )
            .is_some()
        };
        let old = now - 900;
        let work = Duration::from_secs(600);
        assert!(!rotation_is_worthwhile(old, old + 12, now, work));
        assert!(!rotation_is_worthwhile(old, now - 760, now, work));
        assert!(rotation_is_worthwhile(old, now - 300, now, work));
        // 40% in 400 s leaves 600 s of work.
        assert!(!check(800, 400, 0.0, 0.4), "676 s left on this pivot: fits");
        assert!(
            check(900, 400, 0.0, 0.4),
            "576 s left on this pivot: overrun"
        );
        // 20% in 400 s leaves 1,600 s, more than any pivot offers; 45% in 900 s leaves 1,100 s.
        assert!(!check(900, 400, 0.0, 0.2));
        assert!(!check(1_400, 900, 0.0, 0.45));
        // Progress made before this round must not inflate the rate: 10% in 200 s, 50% left.
        assert!(check(700, 200, 0.4, 0.5));
        // A refresh that buys less time than it costs is refused.
        assert!(!check(539, 400, 0.0, 0.3));
        assert!(check(700, 400, 0.0, 0.3));
        // Too early to project, or nothing left to do.
        assert!(!check(1_400, 119, 0.0, 0.1));
        assert!(!check(1_400, 400, 0.0, 0.04));
        assert!(!check(1_500, 900, 0.0, 1.0));

        let fits = |age: u64, elapsed: u64, start: f64, progress: f64| {
            rest_fits_on_pivot(
                now - age,
                now,
                Duration::from_secs(elapsed),
                start,
                progress,
                1.0,
            )
        };
        // 40% in 400 s leaves 600 s of work, 660 s with the margin.
        assert!(fits(800, 400, 0.0, 0.4), "676 s left");
        assert!(!fits(830, 400, 0.0, 0.4), "646 s left");
        // Half of what arrived was something else, which is done before: 300 s.
        assert!(rest_fits_on_pivot(
            now - 1_100,
            now,
            Duration::from_secs(400),
            0.0,
            0.4,
            0.5
        ));
        // Never while it cannot be told.
        assert!(!fits(430, 119, 0.0, 0.5));
        assert!(!fits(430, 400, 0.0, 0.04));
    }

    #[test]
    fn proactive_storage_pivot_refresh_triggers_at_420s_or_half_window() {
        let now = 2_000_000_000u64;
        let threshold = PROACTIVE_STORAGE_PIVOT_MAX_AGE_SECS.min(staleness_window() / 2);
        assert!(threshold > 0);

        let fresh = BlockHeader {
            timestamp: now - (threshold - 1),
            ..Default::default()
        };
        assert!(
            !pivot_needs_proactive_storage_refresh(&fresh, now),
            "fresh pivot below threshold must not trigger proactive refresh"
        );

        let at_threshold = BlockHeader {
            timestamp: now - threshold,
            ..Default::default()
        };
        assert!(
            pivot_needs_proactive_storage_refresh(&at_threshold, now),
            "pivot at threshold must trigger proactive refresh before bulk storage"
        );

        let aged_832s = BlockHeader {
            timestamp: now - 832,
            ..Default::default()
        };
        assert!(
            pivot_needs_proactive_storage_refresh(&aged_832s, now),
            "832s-old pivot on entry to bulk storage must proactively refresh"
        );

        let future = BlockHeader {
            timestamp: now + 60,
            ..Default::default()
        };
        assert!(
            !pivot_needs_proactive_storage_refresh(&future, now),
            "future timestamp must saturate cleanly to 0 age"
        );

        // Proactive refresh errors from peer/candidate unavailability are benign ONLY while
        // the current pivot is still fresh; store errors and stale pivots must propagate.
        let fresh_live = BlockHeader {
            timestamp: current_unix_time().saturating_sub(500),
            ..Default::default()
        };
        assert!(is_benign_proactive_refresh_error(
            &SyncError::PeerHandler(crate::peer_handler::PeerHandlerError::BlockHeaders),
            &fresh_live
        ));
        assert!(!is_benign_proactive_refresh_error(
            &SyncError::Store(StoreError::Custom("disk full".into())),
            &fresh_live
        ));
        let stale_live = BlockHeader {
            timestamp: current_unix_time().saturating_sub(staleness_window() + 60),
            ..Default::default()
        };
        assert!(!is_benign_proactive_refresh_error(
            &SyncError::PeerHandler(crate::peer_handler::PeerHandlerError::BlockHeaders),
            &stale_live
        ));
    }

    #[test]
    fn post_rotation_delta_unblock_policy_requires_fresh_pivot_and_remaining_cursor() {
        let now = current_unix_time();
        let window = staleness_window();
        let fresh_pivot = BlockHeader {
            timestamp: now.saturating_sub(30),
            ..Default::default()
        };
        // A freshly rotated Mainnet pivot (`PIVOT_DISTANCE = 25` -> 300s + ~130s state heal =
        // 430s old, leaving ~1106s >= 600s remaining) MUST still trigger the unblock flush.
        let post_heal_rotated_pivot = BlockHeader {
            timestamp: now.saturating_sub(450.min(window / 3)),
            ..Default::default()
        };
        // A pivot with less than `min(600s, window / 2)` remaining must NOT trigger the flush.
        let low_headroom_pivot = BlockHeader {
            timestamp: now.saturating_sub(window.saturating_sub(
                POST_ROTATION_DELTA_UNBLOCK_MIN_REMAINING_SECS.min(window / 2) / 2,
            )),
            ..Default::default()
        };
        assert!(should_flush_post_rotation_delta_heal(
            false,
            false,
            1_200,
            true,
            &fresh_pivot,
            now,
        ));
        assert!(should_flush_post_rotation_delta_heal(
            false,
            false,
            2_394,
            true,
            &post_heal_rotated_pivot,
            now,
        ));
        assert!(!should_flush_post_rotation_delta_heal(
            true,
            false,
            1_200,
            true,
            &fresh_pivot,
            now,
        ));
        assert!(!should_flush_post_rotation_delta_heal(
            false,
            true,
            1_200,
            true,
            &fresh_pivot,
            now,
        ));
        assert!(!should_flush_post_rotation_delta_heal(
            false,
            false,
            0,
            true,
            &fresh_pivot,
            now,
        ));
        assert!(!should_flush_post_rotation_delta_heal(
            false,
            false,
            1_200,
            false,
            &fresh_pivot,
            now,
        ));
        assert!(!should_flush_post_rotation_delta_heal(
            false,
            false,
            1_200,
            true,
            &low_headroom_pivot,
            now,
        ));
    }

    #[tokio::test]
    async fn proactive_pivot_refresh_times_out_cleanly_without_blocking_fresh_pivot() {
        use crate::network::P2PContext;
        use crate::peer_table::PeerTableServer;
        use crate::rlpx::initiator::RLPxInitiator;
        use crate::sync::SyncDiagnostics;
        use crate::types::{NetworkConfig, Node};
        use crate::utils::public_key_from_signing_key;
        use std::net::Ipv4Addr;
        use tokio_util::task::TaskTracker;

        let store = Store::new("", EngineType::InMemory).expect("store");
        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            public_key_from_signing_key(&signer),
        );
        let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let ctx = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            table.clone(),
            store.clone(),
            blockchain,
            "ethrex/proactive-timeout-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = RLPxInitiator::spawn(ctx);
        let mut peers = PeerHandler::new(table, initiator);
        let mut sync_state = SnapBlockSyncState::new(store);
        let diagnostics = Arc::new(tokio::sync::RwLock::new(SyncDiagnostics::default()));

        let mut pivot_header = BlockHeader {
            number: 100,
            timestamp: current_unix_time().saturating_sub(500),
            ..Default::default()
        };
        let refreshed = try_proactive_pre_storage_pivot_refresh_with_timeout(
            &mut pivot_header,
            &mut peers,
            &mut sync_state,
            &diagnostics,
            10,
            0,
            None,
            Duration::from_millis(50),
        )
        .await
        .expect("proactive refresh timeout on a fresh pivot must fall back cleanly");
        assert!(!refreshed);
        assert_eq!(pivot_header.number, 100);
    }

    #[test]
    fn plan_and_apply_header_contiguity_preserves_verified_flag_across_rev_changes() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let mut sync_state = SnapBlockSyncState::new(store);
        assert!(sync_state.verified_contiguous);

        let genesis_hash = H256::from_low_u64_be(0x99);
        let h1 = BlockHeader {
            number: 1,
            parent_hash: genesis_hash,
            ..Default::default()
        };
        let h2 = BlockHeader {
            number: 2,
            parent_hash: h1.hash(),
            ..Default::default()
        };
        let h3 = BlockHeader {
            number: 3,
            parent_hash: h2.hash(),
            ..Default::default()
        };

        let h2_hash = h2.hash();
        let h3_hash = h3.hash();
        let (hashes_1, base_1, tip_1, ok_1) = sync_state.plan_header_contiguity(&[h1, h2]);
        assert!(ok_1);
        assert_eq!(base_1, Some((0, genesis_hash)));
        assert_eq!(tip_1, Some((2, h2_hash)));
        sync_state.apply_header_contiguity(&hashes_1, base_1, tip_1, ok_1);
        assert!(sync_state.verified_contiguous);

        // Next contiguous batch (e.g. persisted after rev_changed without checkpoint advance)
        // must keep `verified_contiguous == true` so `ensure_contiguous_pivot_chain` stays O(1).
        let (hashes_2, base_2, tip_2, ok_2) = sync_state.plan_header_contiguity(&[h3]);
        assert!(ok_2);
        assert_eq!(base_2, Some((0, genesis_hash)));
        assert_eq!(tip_2, Some((3, h3_hash)));
        sync_state.apply_header_contiguity(&hashes_2, base_2, tip_2, ok_2);
        assert!(sync_state.verified_contiguous);
        assert_eq!(sync_state.block_hashes.len(), 3);

        // A broken parent link must immediately flip `verified_contiguous` to `false`.
        let bad_h4 = BlockHeader {
            number: 4,
            parent_hash: H256::from_low_u64_be(0xdead),
            ..Default::default()
        };
        let (hashes_3, base_3, tip_3, ok_3) = sync_state.plan_header_contiguity(&[bad_h4]);
        assert!(!ok_3);
        sync_state.apply_header_contiguity(&hashes_3, base_3, tip_3, ok_3);
        assert!(!sync_state.verified_contiguous);
    }

    #[test]
    fn cold_overlap_fresh_head_predicate_scales_with_staleness_window() {
        let now = 1_800_000_000u64;
        let max_preferred_age = COLD_OVERLAP_PREFERRED_FRESH_AGE_SECS.min(staleness_window() / 2);

        let fresh = BlockHeader {
            number: (*MIN_FULL_BLOCKS).saturating_add(100),
            timestamp: now - max_preferred_age.min(12),
            ..Default::default()
        };
        assert!(header_is_fresh_for_cold_overlap(&fresh, now));
        assert!(!should_wait_for_fresher_cold_overlap_head(&fresh, now));

        let at_boundary = BlockHeader {
            number: (*MIN_FULL_BLOCKS).saturating_add(100),
            timestamp: now - max_preferred_age,
            ..Default::default()
        };
        assert!(header_is_fresh_for_cold_overlap(&at_boundary, now));
        assert!(!should_wait_for_fresher_cold_overlap_head(
            &at_boundary,
            now
        ));

        // Aging finalized checkpoint (~18.6m old on Mainnet) should trigger bounded wait.
        let aging_ckpt = BlockHeader {
            number: (*MIN_FULL_BLOCKS).saturating_add(100),
            timestamp: now - max_preferred_age - 1,
            ..Default::default()
        };
        assert!(!header_is_fresh_for_cold_overlap(&aging_ckpt, now));
        assert!(should_wait_for_fresher_cold_overlap_head(&aging_ckpt, now));

        // Already-stale checkpoint should also trigger bounded wait so a fresh live FCU can rescue.
        let stale_ckpt = BlockHeader {
            number: (*MIN_FULL_BLOCKS).saturating_add(100),
            timestamp: now - staleness_window() - 60,
            ..Default::default()
        };
        assert!(!header_is_fresh_for_cold_overlap(&stale_ckpt, now));
        assert!(should_wait_for_fresher_cold_overlap_head(&stale_ckpt, now));

        // Low-height or post-Amsterdam BAL headers can never enter cold overlap; never wait.
        let low_height = BlockHeader {
            number: (*MIN_FULL_BLOCKS).saturating_sub(1),
            timestamp: now - max_preferred_age - 60,
            ..Default::default()
        };
        assert!(!should_wait_for_fresher_cold_overlap_head(&low_height, now));

        let post_amsterdam = BlockHeader {
            number: (*MIN_FULL_BLOCKS).saturating_add(100),
            timestamp: now - max_preferred_age - 60,
            block_access_list_hash: Some(H256::from_low_u64_be(1)),
            ..Default::default()
        };
        assert!(!should_wait_for_fresher_cold_overlap_head(
            &post_amsterdam,
            now
        ));

        // Future timestamp must saturate cleanly to age 0.
        let future = BlockHeader {
            number: (*MIN_FULL_BLOCKS).saturating_add(100),
            timestamp: now + 60,
            ..Default::default()
        };
        assert!(header_is_fresh_for_cold_overlap(&future, now));
        assert!(!should_wait_for_fresher_cold_overlap_head(&future, now));
    }

    #[tokio::test]
    async fn validate_and_append_pivot_headers_defers_on_same_epoch_rev_advance_without_mutating_state()
     {
        use crate::network::P2PContext;
        use crate::peer_table::PeerTableServer;
        use crate::rlpx::initiator::RLPxInitiator;
        use crate::sync::full::SyncTargetGuard;
        use crate::sync_manager::SyncTargetState;
        use crate::types::{NetworkConfig, Node};
        use crate::utils::public_key_from_signing_key;
        use bytes::Bytes;
        use ethrex_common::types::Genesis;
        use std::net::Ipv4Addr;
        use tokio_util::task::TaskTracker;

        let mut store = Store::new("", EngineType::InMemory).expect("store");
        store
            .add_initial_state(Genesis::default())
            .await
            .expect("genesis");
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let h1 = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            state_root: genesis.state_root,
            timestamp: genesis.timestamp + 12,
            extra_data: Bytes::from(vec![0x01]),
            ..Default::default()
        };
        let h2 = BlockHeader {
            parent_hash: h1.hash(),
            number: 2,
            state_root: genesis.state_root,
            timestamp: h1.timestamp + 12,
            extra_data: Bytes::from(vec![0x02]),
            ..Default::default()
        };
        let h3 = BlockHeader {
            parent_hash: h2.hash(),
            number: 3,
            state_root: genesis.state_root,
            timestamp: h2.timestamp + 12,
            extra_data: Bytes::from(vec![0x03]),
            ..Default::default()
        };
        // Divergent fork off h1 for testing divergent-splice rollback safety.
        let h2_alt = BlockHeader {
            parent_hash: h1.hash(),
            number: 2,
            state_root: genesis.state_root,
            timestamp: h1.timestamp + 12,
            extra_data: Bytes::from(vec![0x2a]),
            ..Default::default()
        };
        let h3_alt = BlockHeader {
            parent_hash: h2_alt.hash(),
            number: 3,
            state_root: genesis.state_root,
            timestamp: h2_alt.timestamp + 12,
            extra_data: Bytes::from(vec![0x3a]),
            ..Default::default()
        };
        store
            .add_block_headers(vec![h1.clone(), h2.clone(), h3.clone()])
            .await
            .expect("seed headers");
        store
            .set_header_download_checkpoint(h1.hash())
            .await
            .expect("seed checkpoint");
        store.set_snap_sync_active(true);

        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            public_key_from_signing_key(&signer),
        );
        let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let ctx = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            table.clone(),
            store.clone(),
            blockchain,
            "ethrex/pivot-rev-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = RLPxInitiator::spawn(ctx);
        let mut peers = PeerHandler::new(table, initiator);

        let epoch = store.fcu_epoch();
        let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 1,
            epoch,
            head: h2.hash(),
            is_explicit_fcu: true,
        }));
        let target = SyncTargetGuard::with_shared_target(epoch, 1, h2.hash(), true, shared.clone());
        let mut sync_state = SnapBlockSyncState::new(store.clone()).with_target(target);
        sync_state.block_hashes = vec![h1.hash()];
        sync_state.verified_base_parent = Some((0, genesis.hash()));
        sync_state.verified_tip = Some((1, h1.hash()));
        sync_state.verified_contiguous = true;

        // 1. Fast-path same-epoch rev tick while waiting on `fcu_lock` MUST defer as
        // `InconclusiveAncestry` (not abort the cycle) and leave state & checkpoint unmutated.
        let fcu_hold = store.lock_fcu().await;
        let shared_bump = shared.clone();
        let h3_hash = h3.hash();
        let bump_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            shared_bump.store(Arc::new(SyncTargetState {
                rev: 2,
                epoch,
                head: h3_hash,
                is_explicit_fcu: true,
            }));
            drop(fcu_hold);
        });
        let outcome = sync_state
            .validate_and_append_pivot_headers(&mut peers, &h2, vec![h2.clone()])
            .await
            .expect("same-epoch rev tick must not return Err(TargetSuperseded)");
        bump_task.await.expect("bump task");
        assert_eq!(outcome, PivotAppendOutcome::InconclusiveAncestry);
        assert_eq!(sync_state.block_hashes, vec![h1.hash()]);
        assert_eq!(sync_state.verified_tip, Some((1, h1.hash())));
        assert_eq!(
            store.get_header_download_checkpoint().await.unwrap(),
            Some(h1.hash())
        );

        // Retry with no contention now commits cleanly against rev=2 (h3 extends h2).
        let accepted = sync_state
            .validate_and_append_pivot_headers(&mut peers, &h2, vec![h2.clone()])
            .await
            .expect("retry commit");
        assert_eq!(accepted, PivotAppendOutcome::Accepted);
        assert_eq!(sync_state.block_hashes, vec![h1.hash(), h2.hash()]);
        assert_eq!(sync_state.verified_tip, Some((2, h2.hash())));
        assert_eq!(
            store.get_header_download_checkpoint().await.unwrap(),
            Some(h2.hash())
        );

        // 2. Divergent-splice same-epoch rev tick MUST NOT truncate `block_hashes` or mutate checkpoint.
        store
            .add_block_headers(vec![h2_alt.clone(), h3_alt.clone()])
            .await
            .expect("alt headers");
        shared.store(Arc::new(SyncTargetState {
            rev: 3,
            epoch,
            head: h2_alt.hash(),
            is_explicit_fcu: true,
        }));
        let fcu_hold_2 = store.lock_fcu().await;
        let shared_bump_2 = shared.clone();
        let h3_alt_hash = h3_alt.hash();
        let bump_task_2 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            shared_bump_2.store(Arc::new(SyncTargetState {
                rev: 4,
                epoch,
                head: h3_alt_hash,
                is_explicit_fcu: true,
            }));
            drop(fcu_hold_2);
        });
        let splice_outcome = sync_state
            .validate_and_append_pivot_headers(&mut peers, &h2_alt, vec![h2_alt.clone()])
            .await
            .expect("divergent splice same-epoch rev tick");
        bump_task_2.await.expect("bump task 2");
        assert_eq!(splice_outcome, PivotAppendOutcome::InconclusiveAncestry);
        assert_eq!(
            sync_state.block_hashes,
            vec![h1.hash(), h2.hash()],
            "divergent splice must not truncate block_hashes on deferred rev tick"
        );
        assert_eq!(sync_state.verified_tip, Some((2, h2.hash())));
        assert_eq!(
            store.get_header_download_checkpoint().await.unwrap(),
            Some(h2.hash())
        );

        // 3. Hard supersession (snap deactivated while waiting on `fcu_lock`) MUST reject cleanly.
        let fcu_hold_3 = store.lock_fcu().await;
        let store_deactivate = store.clone();
        let deactivate_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            store_deactivate.set_snap_sync_active(false);
            drop(fcu_hold_3);
        });
        let hard_outcome = sync_state
            .validate_and_append_pivot_headers(&mut peers, &h2_alt, vec![h2_alt.clone()])
            .await
            .expect("hard supersession");
        deactivate_task.await.expect("deactivate task");
        assert_eq!(hard_outcome, PivotAppendOutcome::PolicyOrTargetRejected);
        assert_eq!(sync_state.block_hashes, vec![h1.hash(), h2.hash()]);
        assert_eq!(
            store.get_header_download_checkpoint().await.unwrap(),
            Some(h2.hash())
        );

        // 4. Successful divergent splice with `keep_len == 0` (forking back to canonical genesis)
        // updates `block_hashes`, `verified_canonical_anchor`, `verified_tip`, and checkpoint.
        store.set_snap_sync_active(true);
        let h1_fork = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            state_root: genesis.state_root,
            timestamp: genesis.timestamp + 12,
            extra_data: Bytes::from(vec![0xf1]),
            ..Default::default()
        };
        let h2_fork = BlockHeader {
            parent_hash: h1_fork.hash(),
            number: 2,
            state_root: genesis.state_root,
            timestamp: h1_fork.timestamp + 12,
            extra_data: Bytes::from(vec![0xf2]),
            ..Default::default()
        };
        store
            .add_block_headers(vec![h1_fork.clone(), h2_fork.clone()])
            .await
            .expect("fork headers");
        shared.store(Arc::new(SyncTargetState {
            rev: 5,
            epoch,
            head: h2_fork.hash(),
            is_explicit_fcu: true,
        }));
        let full_splice = sync_state
            .validate_and_append_pivot_headers(&mut peers, &h2_fork, vec![h2_fork.clone()])
            .await
            .expect("keep_len == 0 divergent splice");
        assert_eq!(full_splice, PivotAppendOutcome::Accepted);
        assert_eq!(
            sync_state.block_hashes,
            vec![h1_fork.hash(), h2_fork.hash()]
        );
        assert_eq!(
            sync_state.verified_canonical_anchor,
            Some((0, genesis.hash()))
        );
        assert_eq!(sync_state.verified_tip, Some((2, h2_fork.hash())));
        assert!(sync_state.verified_contiguous);
        assert_eq!(
            store.get_header_download_checkpoint().await.unwrap(),
            Some(h2_fork.hash())
        );
    }

    #[tokio::test]
    async fn resolve_pivot_fcu_head_prefers_shared_sync_target_over_zero_legacy_head() {
        use crate::network::P2PContext;
        use crate::peer_table::PeerTableServer;
        use crate::rlpx::initiator::RLPxInitiator;
        use crate::sync_manager::SyncTargetState;
        use crate::types::{NetworkConfig, Node};
        use crate::utils::public_key_from_signing_key;
        use std::net::Ipv4Addr;
        use tokio_util::task::TaskTracker;

        let store = Store::new("", EngineType::InMemory).expect("store");
        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            public_key_from_signing_key(&signer),
        );
        let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let ctx = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            table.clone(),
            store.clone(),
            blockchain,
            "ethrex/pivot-fcu-head-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = RLPxInitiator::spawn(ctx);
        let peers = PeerHandler::new(table, initiator);

        // Legacy `latest_fcu_head` stays zero (as in production with SyncManager), while
        // `shared_sync_target` holds the live authoritative FCU head.
        let live_head = H256::from_low_u64_be(0xCAFE_BABE);
        let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 7,
            epoch: store.fcu_epoch(),
            head: live_head,
            is_explicit_fcu: true,
        }));
        let _ = peers.shared_sync_target.set(shared);
        assert_eq!(*peers.latest_fcu_head.lock().await, H256::zero());
        assert_eq!(
            resolve_pivot_fcu_head(&peers, H256::zero()),
            live_head,
            "shared_sync_target must never be clobbered by the zero legacy latest_fcu_head mutex"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_cold_overlap_probe_adopts_fresh_head_falls_back_on_timeout_and_honors_cancel_and_epoch()
     {
        // The time of the paused clock, which does not depend on how busy the machine is.
        use crate::network::P2PContext;
        use crate::peer_table::PeerTableServer;
        use crate::rlpx::initiator::RLPxInitiator;
        use crate::sync::full::SyncTargetGuard;
        use crate::sync_manager::SyncTargetState;
        use crate::types::{NetworkConfig, Node};
        use crate::utils::public_key_from_signing_key;
        use bytes::Bytes;
        use ethrex_common::types::Genesis;
        use std::net::Ipv4Addr;
        use tokio::time::Instant;
        use tokio_util::sync::CancellationToken;
        use tokio_util::task::TaskTracker;

        let mut store = Store::new("", EngineType::InMemory).expect("store");
        store
            .add_initial_state(Genesis::default())
            .await
            .expect("genesis");
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let now = current_unix_time();
        let aging_ckpt = BlockHeader {
            parent_hash: genesis.hash(),
            number: (*MIN_FULL_BLOCKS).saturating_add(100),
            state_root: genesis.state_root,
            timestamp: now.saturating_sub(COLD_OVERLAP_PREFERRED_FRESH_AGE_SECS + 600),
            extra_data: Bytes::from(vec![0xaa]),
            ..Default::default()
        };
        let fresh_tip = BlockHeader {
            parent_hash: aging_ckpt.hash(),
            number: aging_ckpt.number + 1,
            state_root: genesis.state_root,
            timestamp: now.saturating_sub(12),
            extra_data: Bytes::from(vec![0xbb]),
            ..Default::default()
        };
        store
            .add_block_headers(vec![aging_ckpt.clone(), fresh_tip.clone()])
            .await
            .expect("seed headers");
        store.set_snap_sync_active(true);

        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = Node::new(
            Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            public_key_from_signing_key(&signer),
        );
        let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let ctx = P2PContext::new(
            node.clone(),
            NetworkConfig::from_node(&node),
            TaskTracker::new(),
            signer,
            table.clone(),
            store.clone(),
            blockchain,
            "ethrex/cold-overlap-probe-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        let initiator = RLPxInitiator::spawn(ctx);
        let mut peers = PeerHandler::new(table, initiator);

        let epoch = store.fcu_epoch();

        // 1. Aging checkpoint waits for fresh live head arriving mid-window and adopts it cleanly.
        let shared = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 1,
            epoch,
            head: aging_ckpt.hash(),
            is_explicit_fcu: true,
        }));
        let mut target =
            SyncTargetGuard::with_shared_target(epoch, 1, aging_ckpt.hash(), true, shared.clone());
        let mut sync_head = aging_ckpt.hash();
        let mut probe = Some(aging_ckpt.clone());
        let cancel = CancellationToken::new();
        let shared_adv = shared.clone();
        let fresh_hash = fresh_tip.hash();
        let adv_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            shared_adv.store(Arc::new(SyncTargetState {
                rev: 2,
                epoch,
                head: fresh_hash,
                is_explicit_fcu: true,
            }));
        });
        let t0 = Instant::now();
        let out = resolve_cold_overlap_probe(
            &store,
            &mut peers,
            &cancel,
            &mut target,
            &mut sync_head,
            &mut probe,
            Duration::from_millis(80),
            Duration::from_secs(2),
            Duration::from_millis(15),
            &Default::default(),
        )
        .await
        .expect("adopt fresh head");
        adv_task.await.expect("adv task");
        assert_eq!(out, ColdOverlapProbeOutcome::Ready);
        assert_eq!(sync_head, fresh_tip.hash());
        assert_eq!(
            probe.as_ref().map(BlockHeader::hash),
            Some(fresh_tip.hash())
        );
        assert_eq!(target.target_rev, 2);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "must return immediately once fresh live head arrives"
        );

        // 2. When no fetchable fresh head arrives before `aging_timeout`, keeps `(target, sync_head, probe)`
        //    consistent and falls back cleanly to the valid aging probe header.
        let shared_2 = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 10,
            epoch,
            head: aging_ckpt.hash(),
            is_explicit_fcu: true,
        }));
        let mut target_2 = SyncTargetGuard::with_shared_target(
            epoch,
            10,
            aging_ckpt.hash(),
            true,
            shared_2.clone(),
        );
        let mut sync_head_2 = aging_ckpt.hash();
        let mut probe_2 = Some(aging_ckpt.clone());
        // Simulate an unfetchable replacement FCU arriving right before deadline.
        shared_2.store(Arc::new(SyncTargetState {
            rev: 11,
            epoch,
            head: H256::from_low_u64_be(0xdead_0001),
            is_explicit_fcu: true,
        }));
        let out_2 = resolve_cold_overlap_probe(
            &store,
            &mut peers,
            &cancel,
            &mut target_2,
            &mut sync_head_2,
            &mut probe_2,
            Duration::from_millis(40),
            Duration::from_millis(120),
            Duration::from_millis(20),
            &Default::default(),
        )
        .await
        .expect("timeout fallback");
        assert_eq!(out_2, ColdOverlapProbeOutcome::Ready);
        assert_eq!(sync_head_2, aging_ckpt.hash());
        assert_eq!(target_2.target_rev, 10);
        assert_eq!(target_2.target_head, aging_ckpt.hash());
        assert_eq!(
            probe_2.as_ref().map(BlockHeader::hash),
            Some(aging_ckpt.hash()),
            "probe, sync_head, and target must stay consistent when unfetchable FCU times out"
        );

        // 3. Cancellation exits aging wait promptly (strictly under retry interval / timeout).
        let cancel_3 = CancellationToken::new();
        let cancel_fire = cancel_3.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel_fire.cancel();
        });
        let mut target_3 = SyncTargetGuard::with_shared_target(
            epoch,
            10,
            aging_ckpt.hash(),
            true,
            Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
                rev: 10,
                epoch,
                head: aging_ckpt.hash(),
                is_explicit_fcu: true,
            })),
        );
        let mut sync_head_3 = aging_ckpt.hash();
        let mut probe_3 = Some(aging_ckpt.clone());
        let t_cancel = Instant::now();
        let out_3 = resolve_cold_overlap_probe(
            &store,
            &mut peers,
            &cancel_3,
            &mut target_3,
            &mut sync_head_3,
            &mut probe_3,
            Duration::from_secs(2),
            Duration::from_secs(5),
            Duration::from_millis(400),
            &Default::default(),
        )
        .await
        .expect("cancel during aging wait");
        cancel_task.await.expect("cancel task");
        assert_eq!(out_3, ColdOverlapProbeOutcome::SupersededOrCancelled);
        assert!(
            t_cancel.elapsed() < Duration::from_millis(200),
            "cancellation must abort aging-checkpoint wait promptly (elapsed={:?})",
            t_cancel.elapsed()
        );

        // 4. Authoritative `fcu_epoch` advance aborts aging wait promptly, AND even an already-fresh
        //    probe returns `SupersededOrCancelled` after hard supersession.
        let mut target_4 = SyncTargetGuard::with_shared_target(
            epoch,
            10,
            aging_ckpt.hash(),
            true,
            Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
                rev: 10,
                epoch,
                head: aging_ckpt.hash(),
                is_explicit_fcu: true,
            })),
        );
        let mut sync_head_4 = aging_ckpt.hash();
        let mut probe_4 = Some(aging_ckpt.clone());
        let store_epoch = store.clone();
        let h1_for_fcu = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            state_root: genesis.state_root,
            timestamp: genesis.timestamp + 12,
            ..Default::default()
        };
        store
            .add_block_headers(vec![h1_for_fcu.clone()])
            .await
            .expect("seed h1");
        let h1_hash = h1_for_fcu.hash();
        let epoch_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            store_epoch
                .forkchoice_update(vec![(1, h1_hash)], 1, h1_hash, None, None)
                .await
                .expect("bump fcu_epoch");
        });
        let t_epoch = Instant::now();
        let out_4 = resolve_cold_overlap_probe(
            &store,
            &mut peers,
            &cancel,
            &mut target_4,
            &mut sync_head_4,
            &mut probe_4,
            Duration::from_secs(2),
            Duration::from_secs(5),
            Duration::from_millis(400),
            &Default::default(),
        )
        .await
        .expect("epoch bump during aging wait");
        epoch_task.await.expect("epoch task");
        assert_eq!(out_4, ColdOverlapProbeOutcome::SupersededOrCancelled);
        assert!(
            t_epoch.elapsed() < Duration::from_millis(200),
            "fcu_epoch advance must abort aging-checkpoint wait promptly (elapsed={:?})",
            t_epoch.elapsed()
        );

        // Fresh matching probe with stale epoch MUST also return SupersededOrCancelled immediately.
        let mut fresh_head = fresh_tip.hash();
        let mut fresh_probe = Some(fresh_tip);
        let out_fresh_stale = resolve_cold_overlap_probe(
            &store,
            &mut peers,
            &cancel,
            &mut target_4,
            &mut fresh_head,
            &mut fresh_probe,
            Duration::from_secs(2),
            Duration::from_secs(5),
            Duration::from_millis(400),
            &Default::default(),
        )
        .await
        .expect("fresh probe with stale epoch");
        assert_eq!(
            out_fresh_stale,
            ColdOverlapProbeOutcome::SupersededOrCancelled
        );
    }
}

#[cfg(test)]
mod snap_version_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn pivot(post_amsterdam: bool) -> BlockHeader {
        BlockHeader {
            number: 7,
            block_access_list_hash: post_amsterdam.then(H256::zero),
            ..Default::default()
        }
    }

    /// Selects the state protocol with a scripted peer wait, returning the
    /// decision and how many times the wait ran.
    async fn select(
        snap_version: SnapVersion,
        post_amsterdam: bool,
        peer_arrives: bool,
    ) -> (Result<bool, SyncError>, usize) {
        let waits = AtomicUsize::new(0);
        let decision =
            select_snap2_for_state(snap_version, &pivot(post_amsterdam), &blockchain(), || {
                waits.fetch_add(1, Ordering::Relaxed);
                std::future::ready(peer_arrives)
            })
            .await;
        (decision, waits.into_inner())
    }

    fn blockchain() -> Blockchain {
        Blockchain::default_with_store(
            Store::new("", ethrex_storage::EngineType::InMemory).expect("in-memory store"),
        )
    }

    /// A peer handler whose peer table never gains a peer.
    fn peerless_handler() -> PeerHandler {
        let store = Store::new("", ethrex_storage::EngineType::InMemory).expect("store");
        let signer = secp256k1::SecretKey::new(&mut rand::rngs::OsRng);
        let node = crate::types::Node::new(
            std::net::Ipv4Addr::LOCALHOST.into(),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&signer),
        );
        let peer_table = crate::peer_table::PeerTableServer::spawn(
            node.node_id(),
            crate::peer_table::TARGET_PEERS,
            store.clone(),
        );
        let ctx = crate::network::P2PContext::new(
            node.clone(),
            crate::types::NetworkConfig::from_node(&node),
            tokio_util::task::TaskTracker::new(),
            signer,
            peer_table.clone(),
            store.clone(),
            Arc::new(Blockchain::default_with_store(store)),
            "ethrex/snap-version-test".into(),
            None,
            1000,
            100.0,
        )
        .expect("ctx");
        PeerHandler::new(
            peer_table,
            crate::rlpx::initiator::RLPxInitiator::spawn(ctx),
        )
    }

    /// Falling back to snap/1 past Amsterdam SHALL mark the sync as needing
    /// trie nodes, so a peer speaking both versions that connects afterwards is
    /// offered snap/1 alone and can serve the healing. Choosing snap/2, or
    /// failing a snap/2 pin, leaves snap/2 on offer.
    #[tokio::test]
    async fn falling_back_to_snap1_stops_offering_snap2() {
        use crate::rlpx::p2p::{Capability, advertised_snap_capabilities};

        for (snap_version, peer_arrives, needs_trie_nodes) in [
            (SnapVersion::Auto, false, true),
            (SnapVersion::V1, true, true),
            (SnapVersion::Auto, true, false),
            (SnapVersion::V2, true, false),
            (SnapVersion::V2, false, false),
        ] {
            let blockchain = blockchain();
            // What a cycle starting past Amsterdam sets, before it picks a protocol.
            blockchain.set_state_sync_needs_trie_nodes(false);

            let _ = select_snap2_for_state(snap_version, &pivot(true), &blockchain, || {
                std::future::ready(peer_arrives)
            })
            .await;

            let case = format!("{snap_version}, snap/2 peer: {peer_arrives}");
            assert_eq!(
                blockchain.state_sync_needs_trie_nodes(),
                needs_trie_nodes,
                "{case}"
            );
            let offered = advertised_snap_capabilities(blockchain.state_sync_needs_trie_nodes());
            assert!(offered.contains(&Capability::snap(1)), "{case}");
            assert_eq!(
                offered.contains(&Capability::snap(2)),
                !needs_trie_nodes,
                "{case}"
            );
        }
    }

    /// The wait for a snap/2 peer SHALL run on the runtime's monotonic clock:
    /// with the clock paused it gives up as soon as the virtual deadline passes,
    /// where a wall-clock deadline would hold it for the full wait in real time.
    #[tokio::test(start_paused = true)]
    async fn the_snap2_peer_wait_runs_on_the_monotonic_clock() {
        let peers = peerless_handler();
        let real_start = std::time::Instant::now();
        let virtual_start = tokio::time::Instant::now();

        assert!(!wait_for_snap2_peer(&peers).await);

        assert!(virtual_start.elapsed() >= SNAP2_PEER_WAIT);
        assert!(
            real_start.elapsed() < SNAP2_PEER_WAIT / 3,
            "the wait took {:?} of real time",
            real_start.elapsed()
        );
    }

    /// The default picks snap/2 only for a post-Amsterdam pivot with a snap/2
    /// peer, and otherwise falls back to snap/1 as it always has.
    #[tokio::test]
    async fn auto_uses_snap2_only_with_access_lists_and_a_peer() {
        assert!(matches!(
            select(SnapVersion::Auto, true, true).await,
            (Ok(true), 1)
        ));
        assert!(matches!(
            select(SnapVersion::Auto, true, false).await,
            (Ok(false), 1)
        ));
        assert!(matches!(
            select(SnapVersion::Auto, false, true).await,
            (Ok(false), 0)
        ));
    }

    /// Pinned to snap/1, the sync never waits for or uses a snap/2 peer, even
    /// past Amsterdam.
    #[tokio::test]
    async fn v1_never_uses_snap2() {
        for (post_amsterdam, peer_arrives) in [(true, true), (true, false), (false, true)] {
            assert!(matches!(
                select(SnapVersion::V1, post_amsterdam, peer_arrives).await,
                (Ok(false), 0)
            ));
        }
    }

    /// Pinned to snap/2, the sync uses it when it can and fails the cycle with
    /// a recoverable error when it cannot, instead of falling back to snap/1.
    #[tokio::test]
    async fn v2_fails_instead_of_falling_back() {
        assert!(matches!(
            select(SnapVersion::V2, true, true).await,
            (Ok(true), 1)
        ));

        let (no_peer, waits) = select(SnapVersion::V2, true, false).await;
        assert_eq!(waits, 1);
        let err = no_peer.expect_err("no snap/2 peer must fail the cycle");
        assert!(matches!(err, SyncError::Snap2Unavailable(_)), "{err:?}");
        assert!(err.is_recoverable());

        let (pre_fork, waits) = select(SnapVersion::V2, false, true).await;
        assert_eq!(waits, 0, "a pre-Amsterdam pivot fails before waiting");
        let err = pre_fork.expect_err("a pre-Amsterdam pivot must fail the cycle");
        assert!(matches!(err, SyncError::Snap2Unavailable(_)), "{err:?}");
        assert!(err.is_recoverable());
    }

    /// Entering snap recovery pinned to snap/2 with a pivot from before
    /// Amsterdam SHALL fail before anything is dropped: the journal stays and
    /// no recovery marker is written. Any pivot snap/2 can sync, or a version
    /// that does not need it, enters recovery as before.
    #[tokio::test]
    async fn a_snap2_pin_fails_before_dropping_the_journal() {
        use ethrex_common::types::Genesis;
        use ethrex_storage::EngineType;

        for (snap_version, post_amsterdam, enters) in [
            (SnapVersion::V2, false, false),
            (SnapVersion::V2, true, true),
            (SnapVersion::Auto, false, true),
            (SnapVersion::V1, false, true),
        ] {
            let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
            store
                .add_initial_state(Genesis::default())
                .await
                .expect("genesis");
            store
                .put_state_history_entry_for_test(5, b"journal entry")
                .expect("seed journal");
            let committed = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&committed);

            let entered = enter_snap_recovery(
                &store,
                store.lock_fcu().await,
                snap_version,
                &pivot(post_amsterdam),
                Box::new(move |done| {
                    if done {
                        seen.fetch_add(1, Ordering::Relaxed);
                    }
                }),
            )
            .await;

            let case = format!("{snap_version}, post-Amsterdam: {post_amsterdam}");
            if enters {
                entered.unwrap_or_else(|err| panic!("{case}: {err}"));
                assert!(
                    store.is_snap_recovery_in_progress().expect("marker"),
                    "{case}"
                );
                assert_eq!(
                    store.highest_state_history_block_number().expect("journal"),
                    None,
                    "{case}"
                );
                assert_eq!(committed.load(Ordering::Relaxed), 1, "{case}");
            } else {
                let err = entered.expect_err(&case);
                assert!(
                    matches!(err, SyncError::Snap2Unavailable(_)),
                    "{case}: {err:?}"
                );
                assert!(
                    !store.is_snap_recovery_in_progress().expect("marker"),
                    "{case}"
                );
                assert_eq!(
                    store.highest_state_history_block_number().expect("journal"),
                    Some(5),
                    "{case}: the journal was dropped"
                );
                assert_eq!(committed.load(Ordering::Relaxed), 0, "{case}");
            }
        }
    }

    /// A store whose state history journal holds one entry, which entering
    /// snap recovery drops.
    async fn store_with_journal() -> Store {
        let mut store =
            Store::new("", ethrex_storage::EngineType::InMemory).expect("in-memory store");
        store
            .add_initial_state(ethrex_common::types::Genesis::default())
            .await
            .expect("genesis");
        store
            .put_state_history_entry_for_test(5, b"journal entry")
            .expect("seed journal");
        store
    }

    /// Whether `store` still has its journal entry and no snap recovery marker.
    fn kept_its_journal(store: &Store) -> bool {
        store.highest_state_history_block_number().expect("journal") == Some(5)
            && !store.is_snap_recovery_in_progress().expect("marker")
    }

    /// A sync target approved at revision 1, and the shared state that moves it.
    fn approved_target(
        store: &Store,
    ) -> (
        crate::sync::full::SyncTargetGuard,
        crate::sync_manager::SharedSyncTarget,
    ) {
        let epoch = store.fcu_epoch();
        let head = H256::repeat_byte(0x01);
        let latest = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::sync_manager::SyncTargetState {
                rev: 1,
                epoch,
                head,
                is_explicit_fcu: true,
            },
        ));
        let target = crate::sync::full::SyncTargetGuard::with_shared_target(
            epoch,
            1,
            head,
            true,
            Arc::clone(&latest),
        );
        (target, latest)
    }

    /// The state-sync flags an EthrexDB node decides what snap to offer by.
    fn state_sync_flags(blockchain: &Blockchain) -> (bool, bool) {
        (
            blockchain.is_state_sync_active(),
            blockchain.state_sync_needs_trie_nodes(),
        )
    }

    /// Pinned to snap/2 past Amsterdam with no snap/2 peer, a cycle SHALL fail
    /// once the wait runs out, before snap recovery drops anything: the journal
    /// stays and no recovery marker is written. Either node rotates the peers
    /// without snap/2 once. A node that withholds snap offers snap/1 and snap/2
    /// to new peers throughout the wait and withdraws the offer when the wait
    /// fails; any other node keeps its flags.
    #[tokio::test(start_paused = true)]
    async fn without_a_snap2_peer_the_cycle_fails_before_dropping_the_journal() {
        use crate::rlpx::p2p::{Capability, advertised_snap_capabilities_for_store};

        for withholds_snap in [true, false] {
            let store = store_with_journal().await;
            let blockchain = Arc::new(blockchain());
            let (target, _latest) = approved_target(&store);
            let rotations = AtomicUsize::new(0);
            let flags_while_waiting = std::sync::Mutex::new(Vec::new());
            let started = tokio::time::Instant::now();

            let preflight = preflight_snap2_recovery(
                &blockchain,
                withholds_snap,
                || {
                    rotations.fetch_add(1, Ordering::Relaxed);
                },
                || {
                    flags_while_waiting
                        .lock()
                        .expect("flags")
                        .push(state_sync_flags(&blockchain));
                    std::future::ready(false)
                },
                &store,
                &target,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;

            let case = format!("withholds snap: {withholds_snap}");
            let err = match preflight {
                Ok(_) => panic!("{case}: no snap/2 peer must fail the cycle"),
                Err(err) => err,
            };
            assert!(
                matches!(err, SyncError::Snap2Unavailable(_)),
                "{case}: {err:?}"
            );
            assert!(err.is_recoverable(), "{case}");
            assert!(started.elapsed() >= SNAP2_PEER_WAIT, "{case}");
            assert!(kept_its_journal(&store), "{case}");

            let flags_while_waiting = flags_while_waiting.into_inner().expect("flags");
            assert!(flags_while_waiting.len() > 1, "{case}");
            assert!(
                flags_while_waiting
                    .iter()
                    .all(|&flags| flags == (withholds_snap, false)),
                "{case}: {flags_while_waiting:?}"
            );
            assert_eq!(rotations.into_inner(), 1, "{case}");
            assert_eq!(state_sync_flags(&blockchain), (false, false), "{case}");

            // What an EthrexDB node offers in `Hello` with those flags: snap/2
            // during the wait only if it raised the offer, and nothing after.
            let offers = |(active, needs_trie_nodes): (bool, bool)| {
                advertised_snap_capabilities_for_store(active, needs_trie_nodes, true)
            };
            assert_eq!(
                offers((withholds_snap, false)).contains(&Capability::snap(2)),
                withholds_snap,
                "{case}"
            );
            assert!(offers(state_sync_flags(&blockchain)).is_empty(), "{case}");
        }
    }

    /// With a snap/2 peer connected, the cycle SHALL enter snap recovery at
    /// once, dropping the journal, without rotating any peer, and a node that
    /// withholds snap SHALL keep offering it, since it now state-syncs.
    #[tokio::test(start_paused = true)]
    async fn a_snap2_peer_lets_snap_recovery_drop_the_journal() {
        let store = store_with_journal().await;
        let blockchain = Arc::new(blockchain());
        let (target, _latest) = approved_target(&store);
        let rotations = AtomicUsize::new(0);
        let snap_recovery_in_progress = Arc::new(AtomicBool::new(false));
        let snap_enabled = Arc::new(AtomicBool::new(false));
        let started = tokio::time::Instant::now();

        let preflight = preflight_snap2_recovery(
            &blockchain,
            true,
            || {
                rotations.fetch_add(1, Ordering::Relaxed);
            },
            || std::future::ready(true),
            &store,
            &target,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("a snap/2 peer is connected");
        let Snap2Preflight::Ready {
            offer,
            rotated_peers,
        } = preflight
        else {
            panic!("the cycle was not superseded");
        };
        assert!(offer.is_some());
        assert!(!rotated_peers);
        assert_eq!(started.elapsed(), Duration::ZERO);

        enter_snap_recovery(
            &store,
            store.lock_fcu().await,
            SnapVersion::V2,
            &pivot(true),
            enter_snap_recovery_on_commit(
                Arc::clone(&blockchain),
                Arc::clone(&snap_recovery_in_progress),
                Arc::clone(&snap_enabled),
                false,
                offer.as_ref().map(Snap2Offer::commit_handle),
            ),
        )
        .await
        .expect("enter snap recovery");
        drop(offer);

        assert!(store.is_snap_recovery_in_progress().expect("marker"));
        assert_eq!(
            store.highest_state_history_block_number().expect("journal"),
            None
        );
        assert!(snap_recovery_in_progress.load(Ordering::Acquire));
        assert!(snap_enabled.load(Ordering::Acquire));
        assert_eq!(state_sync_flags(&blockchain), (true, false));
        assert_eq!(rotations.into_inner(), 0);
    }

    /// A snap/2 peer that the wait found but that leaves before snap recovery
    /// is entered, here while persistence drains, SHALL fail a cycle pinned to
    /// snap/2 before anything is dropped: the journal stays, no recovery marker
    /// is written, and the snap offer is withdrawn. A peer still connected
    /// lets the cycle enter snap recovery.
    #[tokio::test(start_paused = true)]
    async fn a_snap2_peer_that_leaves_before_recovery_keeps_the_journal() {
        for still_connected in [false, true] {
            let store = store_with_journal().await;
            let blockchain = Arc::new(blockchain());
            let (target, _latest) = approved_target(&store);
            let peer_connected = AtomicBool::new(true);
            let snap_recovery_in_progress = Arc::new(AtomicBool::new(false));

            let preflight = preflight_snap2_recovery(
                &blockchain,
                true,
                || {},
                || std::future::ready(peer_connected.load(Ordering::Acquire)),
                &store,
                &target,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect("a snap/2 peer is connected");
            let Snap2Preflight::Ready { offer, .. } = preflight else {
                panic!("the cycle was not superseded");
            };
            assert!(offer.is_some());

            peer_connected.store(still_connected, Ordering::Release);
            store.wait_for_persistence_idle().await.expect("drain");

            // The cycle from here on: the offer lives until snap recovery
            // commits, and an error drops it.
            let entered = async {
                check_snap2_peer_before_recovery(SnapVersion::V2, || {
                    std::future::ready(peer_connected.load(Ordering::Acquire))
                })
                .await?;
                enter_snap_recovery(
                    &store,
                    store.lock_fcu().await,
                    SnapVersion::V2,
                    &pivot(true),
                    enter_snap_recovery_on_commit(
                        Arc::clone(&blockchain),
                        Arc::clone(&snap_recovery_in_progress),
                        Arc::new(AtomicBool::new(false)),
                        false,
                        offer.as_ref().map(Snap2Offer::commit_handle),
                    ),
                )
                .await?;
                drop(offer);
                Ok::<(), SyncError>(())
            }
            .await;

            let case = format!("peer still connected: {still_connected}");
            if still_connected {
                entered.unwrap_or_else(|err| panic!("{case}: {err}"));
                assert!(snap_recovery_in_progress.load(Ordering::Acquire), "{case}");
                assert!(
                    store.is_snap_recovery_in_progress().expect("marker"),
                    "{case}"
                );
                assert_eq!(state_sync_flags(&blockchain), (true, false), "{case}");
            } else {
                let err = entered.expect_err(&case);
                assert!(
                    matches!(err, SyncError::Snap2Unavailable(_)),
                    "{case}: {err:?}"
                );
                assert!(err.is_recoverable(), "{case}");
                assert!(!snap_recovery_in_progress.load(Ordering::Acquire), "{case}");
                assert!(kept_its_journal(&store), "{case}");
                assert_eq!(state_sync_flags(&blockchain), (false, false), "{case}");
            }
        }
    }

    /// Only a cycle pinned to snap/2 asks for a snap/2 peer right before snap
    /// recovery; any other goes ahead without asking, even with no peer.
    #[tokio::test]
    async fn only_a_snap2_pin_asks_for_a_peer_before_recovery() {
        for (snap_version, asks) in [
            (SnapVersion::Auto, 0),
            (SnapVersion::V1, 0),
            (SnapVersion::V2, 1),
        ] {
            let asked = AtomicUsize::new(0);
            let checked = check_snap2_peer_before_recovery(snap_version, || {
                asked.fetch_add(1, Ordering::Relaxed);
                std::future::ready(snap_version == SnapVersion::V2)
            })
            .await;
            checked.unwrap_or_else(|err| panic!("{snap_version}: {err}"));
            assert_eq!(asked.into_inner(), asks, "{snap_version}");
        }
    }

    /// What ends a snap/2 peer wait early.
    #[derive(Debug, Clone, Copy)]
    enum Supersede {
        Cancel,
        AuthoritativeFcu,
        ClearedTarget,
    }

    /// A cycle cancelled, superseded by an authoritative FCU, or left without a
    /// sync target while it waits for a snap/2 peer SHALL stop waiting without
    /// entering snap recovery: the journal stays, no recovery marker is
    /// written, and the snap offer is withdrawn. Cancellation and an
    /// authoritative FCU end the wait when they happen, and a cleared target
    /// within a poll, even while a peer query never answers.
    #[tokio::test(start_paused = true)]
    async fn a_superseded_wait_withdraws_the_offer_and_keeps_the_journal() {
        const SUPERSEDE_AFTER: Duration = Duration::from_millis(1_250);
        const POLL: Duration = Duration::from_millis(500);

        for hung_query in [false, true] {
            for supersede in [
                Supersede::Cancel,
                Supersede::AuthoritativeFcu,
                Supersede::ClearedTarget,
            ] {
                let store = store_with_journal().await;
                let blockchain = Arc::new(blockchain());
                let (target, latest) = approved_target(&store);
                let cancel = tokio_util::sync::CancellationToken::new();
                let started = tokio::time::Instant::now();

                let (preflight, flags_while_waiting) = tokio::join!(
                    preflight_snap2_recovery(
                        &blockchain,
                        true,
                        || {},
                        move || async move {
                            if hung_query {
                                std::future::pending::<()>().await;
                            }
                            false
                        },
                        &store,
                        &target,
                        &cancel,
                    ),
                    async {
                        tokio::time::sleep(SUPERSEDE_AFTER).await;
                        let flags = state_sync_flags(&blockchain);
                        match supersede {
                            Supersede::Cancel => cancel.cancel(),
                            Supersede::AuthoritativeFcu => {
                                store.bump_fcu_epoch();
                            }
                            Supersede::ClearedTarget => {
                                latest.store(Arc::new(crate::sync_manager::SyncTargetState {
                                    rev: 2,
                                    epoch: store.fcu_epoch(),
                                    head: H256::zero(),
                                    is_explicit_fcu: false,
                                }));
                            }
                        }
                        flags
                    }
                );

                let case = format!("{supersede:?}, hung peer query: {hung_query}");
                assert!(
                    matches!(preflight, Ok(Snap2Preflight::Aborted)),
                    "{case}: the wait must end as superseded"
                );
                let latest_end = match supersede {
                    Supersede::ClearedTarget => SUPERSEDE_AFTER + POLL,
                    Supersede::Cancel | Supersede::AuthoritativeFcu => SUPERSEDE_AFTER,
                };
                assert!(started.elapsed() <= latest_end, "{case}");
                assert_eq!(flags_while_waiting, (true, false), "{case}");
                assert_eq!(state_sync_flags(&blockchain), (false, false), "{case}");
                assert!(kept_its_journal(&store), "{case}");
            }
        }
    }

    /// Each slot moves the sync target to a new revision in the same epoch,
    /// so a wait that ended on a new target would rarely outlast a slot. A new
    /// target in the same epoch SHALL neither end the wait nor withdraw the
    /// snap offer, and SHALL NOT restart the deadline: a snap/2 peer that
    /// connects after it still ends the wait as ready. The wait cannot tell a
    /// descendant from a competing branch; the cycle proves the pivot against
    /// the newest target once the wait is over.
    #[tokio::test(start_paused = true)]
    async fn a_new_slot_keeps_the_offer_and_the_wait_for_a_snap2_peer() {
        const NEW_SLOT_AFTER: Duration = Duration::from_secs(12);
        const PEER_AFTER: Duration = Duration::from_secs(15);
        const POLL: Duration = Duration::from_millis(500);

        let store = store_with_journal().await;
        let blockchain = Arc::new(blockchain());
        let (target, latest) = approved_target(&store);
        let rotations = AtomicUsize::new(0);
        let peer_connected = AtomicBool::new(false);
        let started = tokio::time::Instant::now();

        let cancel = tokio_util::sync::CancellationToken::new();
        let (preflight, flags_after_new_slot) = tokio::join!(
            preflight_snap2_recovery(
                &blockchain,
                true,
                || {
                    rotations.fetch_add(1, Ordering::Relaxed);
                },
                || std::future::ready(peer_connected.load(Ordering::Acquire)),
                &store,
                &target,
                &cancel,
            ),
            async {
                tokio::time::sleep(NEW_SLOT_AFTER).await;
                latest.store(Arc::new(crate::sync_manager::SyncTargetState {
                    rev: 2,
                    epoch: store.fcu_epoch(),
                    head: H256::repeat_byte(0x02),
                    is_explicit_fcu: true,
                }));
                tokio::time::sleep(PEER_AFTER - NEW_SLOT_AFTER).await;
                let flags = state_sync_flags(&blockchain);
                peer_connected.store(true, Ordering::Release);
                flags
            }
        );

        let Ok(Snap2Preflight::Ready {
            offer,
            rotated_peers,
        }) = preflight
        else {
            panic!("a new target in the same epoch must not end the wait");
        };
        let waited = started.elapsed();
        assert!(
            waited >= PEER_AFTER && waited <= PEER_AFTER + POLL,
            "{waited:?}"
        );
        assert_eq!(target.current_rev(), 2);
        assert_eq!(flags_after_new_slot, (true, false));
        assert!(offer.is_some());
        assert!(rotated_peers);
        assert_eq!(rotations.into_inner(), 1);
        drop(offer);
        assert_eq!(state_sync_flags(&blockchain), (false, false));
        assert!(kept_its_journal(&store));
    }

    /// A peer query that never answers SHALL NOT hold the wait past its
    /// deadline: the cycle fails at the deadline as if no snap/2 peer had
    /// connected, before snap recovery drops anything, and the offer is
    /// withdrawn.
    #[tokio::test(start_paused = true)]
    async fn a_peer_query_that_never_answers_ends_at_the_deadline() {
        const POLL: Duration = Duration::from_millis(500);

        let store = store_with_journal().await;
        let blockchain = Arc::new(blockchain());
        let (target, _latest) = approved_target(&store);
        let started = tokio::time::Instant::now();

        let preflight = preflight_snap2_recovery(
            &blockchain,
            true,
            || {},
            std::future::pending::<bool>,
            &store,
            &target,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;

        let err = match preflight {
            Ok(_) => panic!("a peer query that never answers must fail the cycle"),
            Err(err) => err,
        };
        assert!(matches!(err, SyncError::Snap2Unavailable(_)), "{err:?}");
        let waited = started.elapsed();
        assert!(
            waited >= SNAP2_PEER_WAIT && waited < SNAP2_PEER_WAIT + POLL,
            "{waited:?}"
        );
        assert_eq!(state_sync_flags(&blockchain), (false, false));
        assert!(kept_its_journal(&store));
    }

    /// Once the wait is over, the pivot SHALL be proved against the newest
    /// sync target: approved at that target's revision when the target
    /// descends from the pivot, and a competing branch when it does not.
    #[tokio::test(start_paused = true)]
    async fn the_pivot_is_proved_against_the_target_that_arrived_during_the_wait() {
        use crate::sync::full::TargetAncestryOutcome;
        use crate::sync_manager::SyncTargetState;

        let store = store_with_journal().await;
        let genesis = store
            .get_block_header(0)
            .expect("read genesis")
            .expect("genesis");
        let child_of = |parent: &BlockHeader, tag: u8| BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            extra_data: vec![tag].into(),
            ..Default::default()
        };
        let pivot = child_of(&genesis, 0x01);
        let descendant = child_of(&pivot, 0x02);
        let fork = child_of(&genesis, 0x03);
        let fork_child = child_of(&fork, 0x04);
        for header in [&pivot, &descendant, &fork, &fork_child] {
            store
                .add_block_header(header.hash(), header.clone())
                .await
                .expect("store header");
        }
        let epoch = store.fcu_epoch();
        let latest = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
            rev: 1,
            epoch,
            head: pivot.hash(),
            is_explicit_fcu: true,
        }));
        let target = crate::sync::full::SyncTargetGuard::with_shared_target(
            epoch,
            1,
            pivot.hash(),
            true,
            Arc::clone(&latest),
        );
        let mut peers = peerless_handler();
        let move_target = |rev, head| {
            latest.store(Arc::new(SyncTargetState {
                rev,
                epoch,
                head,
                is_explicit_fcu: true,
            }));
        };

        move_target(2, descendant.hash());
        assert_eq!(
            reprove_pivot_ancestry(&store, &mut peers, &target, &pivot)
                .await
                .expect("walk from the descendant"),
            TargetAncestryOutcome::Approved(2)
        );

        move_target(3, fork_child.hash());
        assert_eq!(
            reprove_pivot_ancestry(&store, &mut peers, &target, &pivot)
                .await
                .expect("walk from the fork"),
            TargetAncestryOutcome::CompetingBranch(3)
        );
    }

    /// Where the sync target moves while a cycle waits for a snap/2 peer.
    #[derive(Debug, Clone, Copy)]
    enum TargetMove {
        /// Back to the stale pivot itself.
        ToStalePivot,
        /// To a newer descendant.
        ToDescendant,
        /// To a newer descendant, and once more while the replacement pivot is looked up.
        AgainDuringLookup,
    }

    /// A cycle escalating from full sync whose pivot went stale drops the
    /// journal only for a fresh pivot that replaces the stale one below the
    /// sync target head. Once a snap/2 peer connects, that replacement SHALL be
    /// looked up again for the target that arrived during the wait. A target
    /// back at the stale pivot leaves none, so the cycle SHALL stop before snap
    /// recovery: the journal stays, no recovery marker is written, and the snap
    /// offer is withdrawn, even though the replacement found for the first
    /// target is still fresh. A newer descendant SHALL move both the approved
    /// revision and the replacement to it, and a target that moves during the
    /// lookup SHALL bind both to where it moved.
    #[tokio::test(start_paused = true)]
    async fn the_replacement_pivot_is_looked_up_again_for_the_target_after_the_snap2_wait() {
        use crate::sync_manager::SyncTargetState;

        const NEW_SLOT_AFTER: Duration = Duration::from_secs(12);
        const PEER_AFTER: Duration = Duration::from_secs(15);

        let distance = usize::try_from(replacement_pivot_distance()).expect("distance");
        for target_move in [
            TargetMove::ToStalePivot,
            TargetMove::ToDescendant,
            TargetMove::AgainDuringLookup,
        ] {
            let case = format!("{target_move:?}");
            let store = store_with_journal().await;
            let genesis = store
                .get_block_header(0)
                .expect("read genesis")
                .expect("genesis");
            // The pivot dates from the genesis timestamp, so it is stale; every
            // header above it is fresh.
            let pivot = BlockHeader {
                parent_hash: genesis.hash(),
                number: genesis.number + 1,
                timestamp: genesis.timestamp,
                block_access_list_hash: Some(H256::zero()),
                ..Default::default()
            };
            let now = crate::utils::current_unix_time();
            let mut chain = vec![pivot.clone()];
            for _ in 0..distance + 3 {
                let parent = chain.last().expect("parent");
                let header = BlockHeader {
                    parent_hash: parent.hash(),
                    number: parent.number + 1,
                    timestamp: now,
                    block_access_list_hash: Some(H256::zero()),
                    ..Default::default()
                };
                chain.push(header);
            }
            for header in &chain {
                store
                    .add_block_header(header.hash(), header.clone())
                    .await
                    .expect("store header");
            }
            // Each head's replacement pivot is `distance` headers below it.
            let first_head = chain[distance + 1].hash();
            let descendant_head = chain[distance + 2].hash();
            let last_head = chain[distance + 3].hash();
            let served: Vec<BlockHeader> = chain.iter().rev().cloned().collect();

            let epoch = store.fcu_epoch();
            let latest = Arc::new(arc_swap::ArcSwap::from_pointee(SyncTargetState {
                rev: 1,
                epoch,
                head: first_head,
                is_explicit_fcu: true,
            }));
            let target = crate::sync::full::SyncTargetGuard::with_shared_target(
                epoch,
                1,
                first_head,
                true,
                Arc::clone(&latest),
            );
            let move_target = |rev, head| {
                latest.store(Arc::new(SyncTargetState {
                    rev,
                    epoch,
                    head,
                    is_explicit_fcu: true,
                }));
            };
            // A peer serving the whole chain. Its second lookup is the one after
            // the wait, during which the target moves again in that case.
            let lookups = AtomicUsize::new(0);
            let fetch_headers = |_head: H256| {
                if lookups.fetch_add(1, Ordering::Relaxed) == 1
                    && matches!(target_move, TargetMove::AgainDuringLookup)
                {
                    move_target(3, last_head);
                }
                std::future::ready(served.clone())
            };

            assert!(block_is_stale(&pivot), "{case}");
            let viability_header =
                resolve_escalation_viability_header(true, &pivot, first_head, &fetch_headers)
                    .await
                    .expect("the first target leaves a fresh replacement pivot");
            assert_eq!(viability_header.hash(), chain[1].hash(), "{case}");

            let blockchain = Arc::new(blockchain());
            let peer_connected = AtomicBool::new(false);
            let cancel = tokio_util::sync::CancellationToken::new();
            let head_during_wait = match target_move {
                TargetMove::ToStalePivot => pivot.hash(),
                TargetMove::ToDescendant | TargetMove::AgainDuringLookup => descendant_head,
            };
            let (preflight, ()) = tokio::join!(
                preflight_snap2_recovery(
                    &blockchain,
                    true,
                    || {},
                    || std::future::ready(peer_connected.load(Ordering::Acquire)),
                    &store,
                    &target,
                    &cancel,
                ),
                async {
                    tokio::time::sleep(NEW_SLOT_AFTER).await;
                    move_target(2, head_during_wait);
                    tokio::time::sleep(PEER_AFTER - NEW_SLOT_AFTER).await;
                    peer_connected.store(true, Ordering::Release);
                }
            );
            let Ok(Snap2Preflight::Ready { offer, .. }) = preflight else {
                panic!("{case}: a new target in the same epoch must not end the wait");
            };
            assert!(offer.is_some(), "{case}");
            assert_eq!(target.current_rev(), 2, "{case}");

            let mut peers = peerless_handler();
            let reproof = reprove_after_snap2_wait(
                &store,
                &mut peers,
                &target,
                &pivot,
                true,
                Snap2Approval {
                    approved_rev: 1,
                    viability_header,
                    offer,
                },
                &fetch_headers,
            )
            .await
            .expect("re-proof");

            match (target_move, reproof) {
                (TargetMove::ToStalePivot, Snap2Reproof::NoFreshPivot) => {
                    assert_eq!(state_sync_flags(&blockchain), (false, false), "{case}");
                }
                (TargetMove::ToDescendant, Snap2Reproof::Approved(approval)) => {
                    assert_eq!(approval.approved_rev, 2, "{case}");
                    assert_eq!(approval.viability_header.hash(), chain[2].hash(), "{case}");
                    assert!(approval.offer.is_some(), "{case}");
                    assert_eq!(state_sync_flags(&blockchain), (true, false), "{case}");
                }
                (TargetMove::AgainDuringLookup, Snap2Reproof::Approved(approval)) => {
                    assert_eq!(approval.approved_rev, 3, "{case}");
                    assert_eq!(approval.viability_header.hash(), chain[3].hash(), "{case}");
                    assert!(approval.offer.is_some(), "{case}");
                    assert_eq!(state_sync_flags(&blockchain), (true, false), "{case}");
                }
                (_, Snap2Reproof::Approved(_)) => panic!("{case}: approved"),
                (_, Snap2Reproof::NoFreshPivot) => panic!("{case}: no fresh pivot"),
                (_, Snap2Reproof::CompetingBranch) => panic!("{case}: competing branch"),
                (_, Snap2Reproof::Inconclusive) => panic!("{case}: inconclusive"),
            }
            assert_eq!(state_sync_flags(&blockchain), (false, false), "{case}");
            assert!(kept_its_journal(&store), "{case}");
        }
    }

    /// Snap recovery's commit callback runs in a blocking task that outlives a
    /// cycle cancelled mid-commit, so it can run after the cycle dropped its
    /// snap offer. Whichever comes first, a committed recovery SHALL leave the
    /// node offering snap, and an offer whose recovery did not commit SHALL be
    /// withdrawn. A node that already state-syncs raises no offer.
    #[test]
    fn a_committed_recovery_keeps_the_snap_offer_in_either_order() {
        for drop_first in [true, false] {
            let blockchain = Arc::new(blockchain());
            let offer = Snap2Offer::raise(&blockchain).expect("an offer");
            let on_commit = enter_snap_recovery_on_commit(
                Arc::clone(&blockchain),
                Arc::default(),
                Arc::default(),
                false,
                Some(offer.commit_handle()),
            );
            if drop_first {
                drop(offer);
                on_commit(true);
            } else {
                on_commit(true);
                drop(offer);
            }
            assert_eq!(
                state_sync_flags(&blockchain),
                (true, false),
                "offer dropped first: {drop_first}"
            );
        }

        let blockchain = Arc::new(blockchain());
        let offer = Snap2Offer::raise(&blockchain).expect("an offer");
        let on_commit = enter_snap_recovery_on_commit(
            Arc::clone(&blockchain),
            Arc::default(),
            Arc::default(),
            false,
            Some(offer.commit_handle()),
        );
        on_commit(false);
        drop(offer);
        assert_eq!(state_sync_flags(&blockchain), (false, false));

        blockchain.set_state_sync_active(true);
        assert!(Snap2Offer::raise(&blockchain).is_none());
        assert_eq!(state_sync_flags(&blockchain), (true, false));
    }

    /// The parser accepts exactly the values `--snap-version` documents, and
    /// prints them back the same way.
    #[test]
    fn snap_version_parses_its_cli_values() {
        for (arg, expected) in [
            ("auto", SnapVersion::Auto),
            ("1", SnapVersion::V1),
            ("2", SnapVersion::V2),
        ] {
            let parsed: SnapVersion = arg.parse().expect("valid snap version");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), arg);
        }
        for invalid in ["", "0", "3", "v1", "snap/2", "Auto"] {
            assert!(invalid.parse::<SnapVersion>().is_err(), "{invalid:?}");
        }
        assert_eq!(SnapVersion::default(), SnapVersion::Auto);
    }
}

#[cfg(test)]
#[path = "snap_sync_soundness_tests.rs"]
mod snap_sync_soundness_tests;
