//! Snap sync implementation
//!
//! This module contains the logic for snap synchronization mode where state is
//! fetched via snap p2p requests while blocks and receipts are fetched in parallel.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ethrex_blockchain::Blockchain;
use ethrex_common::types::{AccountState, BlockHeader};
use ethrex_common::{
    H256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
};
use ethrex_rlp::decode::RLPDecode;
#[cfg(not(feature = "rocksdb"))]
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, error::StoreError};
use rayon::iter::{IntoParallelIterator, ParallelBridge, ParallelIterator};
use tracing::{debug, error, info, warn};

use crate::metrics::{CurrentStepValue, METRICS};
use crate::peer_handler::PeerHandler;
use crate::peer_table::PeerTableServerProtocol as _;
use crate::rlpx::p2p::{Capability, SUPPORTED_ETH_CAPABILITIES};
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
    ACCOUNT_HASH_CACHE_DEPTH, FLAT_STAGING_DIR_NAME, SHARD_COUNT, SnapFlatStaging,
    log_staging_summary,
};
use crate::sync::healing::{heal_state_trie_wrap_with_barrier, heal_storage_trie_with_barrier};
use crate::sync::snap2::{
    DownloadCursor, FlatState, download_state, generate::reconstruct_and_verify_staged_pivot,
};
use crate::sync::storage_ingest::{
    CleanEmptyScope, EarlyFlatStoragePipeline, ParallelFlatAccountWriters,
    StorageRangeDeferralMode, stream_storage_ranges_flat,
};
use crate::utils::{
    current_unix_time, get_account_state_snapshots_dir, get_account_storages_snapshots_dir,
    get_code_hashes_snapshots_dir,
};

use super::{AccountStorageRoots, SyncError, snap_cycle_barrier, wait_for_snap_cycle_barrier};

/// Persisted State during the Block Sync phase for SnapSync
#[derive(Clone)]
pub struct SnapBlockSyncState {
    pub block_hashes: Vec<H256>,
    store: Store,
}

impl SnapBlockSyncState {
    pub fn new(store: Store) -> Self {
        Self {
            block_hashes: Vec::new(),
            store,
        }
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
        // Offload the persisted header chain walk (up to ~27M RocksDB lookups on Mainnet) to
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
                    if header.number <= canonical_num {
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
                    expected_num = Some(header.number - 1);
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

    /// Obtain the current head from where to start or resume block sync
    pub async fn get_current_head(&self) -> Result<H256, SyncError> {
        if let Some(head) = self.store.get_header_download_checkpoint().await? {
            // A checkpoint pointing at a header we never stored (a crash
            // between the checkpoint write and the header write) would make
            // every resume fail with the same recoverable error, retrying
            // forever. Restart header download from the canonical head
            // instead; the checkpoint is overwritten by the first stored
            // batch.
            if self.store.get_block_number(head).await?.is_some() {
                return Ok(head);
            }
            warn!(
                checkpoint = %head,
                "Header download checkpoint has no stored header; restarting header download from the canonical head"
            );
        }
        self.store
            .get_latest_canonical_block_hash()
            .await?
            .ok_or(SyncError::NoLatestCanonical)
    }

    /// Stores incoming headers to the Store and saves their hashes
    pub async fn process_incoming_headers(
        &mut self,
        block_headers: impl Iterator<Item = BlockHeader>,
    ) -> Result<(), SyncError> {
        let mut block_headers_vec = Vec::with_capacity(block_headers.size_hint().1.unwrap_or(0));
        let mut block_hashes = Vec::with_capacity(block_headers.size_hint().1.unwrap_or(0));
        for header in block_headers {
            block_hashes.push(header.hash());
            block_headers_vec.push(header);
        }
        let checkpoint = *block_hashes.last().ok_or(SyncError::InvalidRangeReceived)?;
        // Store the headers before the checkpoint that references them: a
        // crash after the headers commit only re-downloads a suffix, while a
        // crash after a checkpoint-first write leaves a dangling checkpoint.
        self.store.add_block_headers(block_headers_vec).await?;
        self.store
            .set_header_download_checkpoint(checkpoint)
            .await?;
        self.block_hashes.extend_from_slice(&block_hashes);
        Ok(())
    }
}

/// Account proofs can be fetched before historical headers arrive. No
/// header checkpoint can be advanced by a pivot change until the original
/// chain has reached the exact hash supplied by the consensus client.
struct PendingHistory {
    head: BlockHeader,
    hashes: tokio::sync::oneshot::Receiver<Vec<H256>>,
}

async fn anchored_history(
    peers: &mut PeerHandler,
    store: &Store,
    head: &BlockHeader,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<Vec<H256>, SyncError> {
    /// Maximum duration `request_headers_at_height` may make zero header progress before we cancel
    /// the stalled fetch and retry (prevents unbounded livelock while completed flat accounts wait
    /// on the oneshot barrier, without falsely aborting slow-but-making-progress 500k batches).
    const ANCHORED_HEADER_STALL_TIMEOUT: Duration = Duration::from_secs(90);
    const ANCHORED_HEADER_POLL_INTERVAL: Duration = Duration::from_secs(5);

    let mut state = SnapBlockSyncState::new(store.clone());
    let mut parent = store
        .get_canonical_block_hash(0)
        .await?
        .ok_or(SyncError::NoLatestCanonical)?;
    let mut next = 1u64;
    let target = head.hash();
    let mut attempts = 0u64;
    let mut invalid_batches = 0u64;
    while next <= head.number {
        let _ = peers.peer_table.prune_table();
        let batch_opt = {
            let mut req_fut = Box::pin(peers.request_headers_at_height(
                next,
                target,
                head.number,
                SystemTime::now(),
            ));
            let mut last_downloaded = METRICS.downloaded_headers.get();
            let mut last_progress = Instant::now();
            loop {
                tokio::select! {
                    res = &mut req_fut => break res?,
                    _ = tokio::time::sleep(ANCHORED_HEADER_POLL_INTERVAL) => {
                        let cur = METRICS.downloaded_headers.get();
                        if cur > last_downloaded {
                            last_downloaded = cur;
                            last_progress = Instant::now();
                        } else if last_progress.elapsed() >= ANCHORED_HEADER_STALL_TIMEOUT {
                            warn!(
                                next,
                                target = %target,
                                stalled_secs = last_progress.elapsed().as_secs(),
                                "Anchored header download made zero progress; cancelling stalled fetch"
                            );
                            break None;
                        }
                    }
                }
            }
        };
        let Some(batch) = batch_opt else {
            attempts += 1;
            if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                warn!(
                    next,
                    target = %target,
                    attempts,
                    "Anchored header download failed to fetch headers after {attempts} attempts"
                );
                return Err(SyncError::NoBlockHeaders);
            }
            debug!(
                next,
                attempts,
                max_attempts = MAX_HEADER_FETCH_ATTEMPTS,
                "Anchored header batch returned empty; retrying"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        let Some((retained, new_parent, new_next, reached)) =
            validate_header_batch_toward_target(batch, parent, next, head)
        else {
            invalid_batches += 1;
            if invalid_batches >= MAX_HEADER_FETCH_ATTEMPTS {
                warn!(
                    next,
                    target = %target,
                    invalid_batches,
                    "Anchored header download received {invalid_batches} invalid/unlinked batches"
                );
                return Err(SyncError::InvalidRangeReceived);
            }
            warn!(
                next,
                expected_parent = %parent,
                invalid_batches,
                "Anchored header batch failed contiguous parent-hash validation; retrying"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        attempts = 0;
        invalid_batches = 0;
        parent = new_parent;
        next = new_next;
        // Save the same durable checkpoints as a sequential sync.
        state.process_incoming_headers(retained.into_iter()).await?;
        diagnostics
            .write()
            .await
            .phase_progress
            .insert("headers_downloaded".into(), next - 1);
        if reached {
            break;
        }
    }
    if parent != target || next != head.number + 1 {
        return Err(SyncError::InvalidRangeReceived);
    }
    info!(
        height = head.number,
        "Historical headers reached the snap pivot"
    );
    Ok(state.block_hashes)
}

fn eligible_probe(header: &BlockHeader, target: H256) -> bool {
    header.hash() == target
        && header.number >= *MIN_FULL_BLOCKS
        && header.block_access_list_hash.is_none()
        && !block_is_stale(header)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_overlapped_snap_cycle(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    head: BlockHeader,
    store: &Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    let (tx, hashes) = tokio::sync::oneshot::channel();
    let mut history_peers = peers.clone();
    let mut state = SnapBlockSyncState::new(store.clone());
    let pending = PendingHistory {
        head: head.clone(),
        hashes,
    };
    info!(
        height = head.number,
        "Downloading snap/1 accounts alongside historical headers"
    );
    let history = async {
        // Stop the history walk if a local failure ends account download.
        let mut tx = tx;
        tokio::select! {
            _ = tx.closed() => {},
            result = anchored_history(&mut history_peers, store, &head, diagnostics) => {
                let _ = tx.send(result?);
            }
        }
        Ok::<_, SyncError>(())
    };
    // History errors close the sender. Drain account file writers before
    // returning, so a new cycle cannot race the previous cycle's writes.
    let (history, accounts) = tokio::join!(
        history,
        snap_sync_with_history(
            peers,
            store,
            &mut state,
            blockchain,
            datadir,
            diagnostics,
            Some(pending),
        )
    );
    history?;
    accounts?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
/// Performs snap sync cycle - fetches state via snap protocol while downloading blocks in parallel
pub async fn sync_cycle_snap(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    snap_enabled: &std::sync::atomic::AtomicBool,
    sync_head: H256,
    probe: Option<BlockHeader>,
    store: Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    // Decided again on every cycle, so a node started before the fork offers snap/2
    // once Amsterdam is active, and a cycle restarted from full sync withholds it.
    blockchain.set_state_sync_needs_trie_nodes(crate::sync_manager::state_sync_needs_trie_nodes(
        true,
        &store.get_chain_config(),
        crate::utils::current_unix_time(),
    ));

    // Default-enable concurrent anchored header + flat account download on cold EthrexDB snap
    // sync (opt out via `ETHREXDB_SNAP_OVERLAP=0`). Never overlaps if a persisted header
    // checkpoint or flat staging manifest already exists so resumes always use sequential resume.
    // Use `try_exists()` so filesystem/permission errors fail closed instead of selecting `open_fresh`.
    let overlap_enabled = !std::env::var("ETHREXDB_SNAP_OVERLAP").is_ok_and(|v| v == "0");
    let manifest_exists = datadir
        .join(FLAT_STAGING_DIR_NAME)
        .join("manifest.bin")
        .try_exists()
        .map_err(|e| SyncError::FileSystem(format!("check flat staging manifest: {e}")))?;
    if overlap_enabled
        && let Some(head) = probe.filter(|h| eligible_probe(h, sync_head))
        && store.is_inline_merkle_v2()
        && store.get_latest_block_number()? == 0
        && store.get_header_download_checkpoint().await?.is_none()
        && !manifest_exists
        && !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|v| !v.is_empty())
    {
        run_overlapped_snap_cycle(
            peers,
            blockchain.clone(),
            head,
            &store,
            datadir,
            diagnostics,
        )
        .await?;
    } else if !sequential_snap(
        peers,
        blockchain.clone(),
        snap_enabled,
        sync_head,
        store.clone(),
        datadir,
        diagnostics,
    )
    .await?
    {
        return Ok(());
    }

    store.clear_snap_state().await?;
    snap_enabled.store(false, Ordering::Relaxed);
    blockchain.set_state_sync_needs_trie_nodes(false);
    Ok(())
}

async fn sequential_snap(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    snap_enabled: &std::sync::atomic::AtomicBool,
    sync_head: H256,
    store: Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<bool, SyncError> {
    // Request all block headers between the current head and the sync head
    // We will begin from the current head so that we download the earliest state first
    // This step is not parallelized
    let mut block_sync_state = SnapBlockSyncState::new(store.clone());
    // Check if we have some blocks downloaded from a previous sync attempt
    // This applies only to snap sync—full sync always starts fetching headers
    // from the canonical block, which updates as new block headers are fetched.
    let mut current_head = block_sync_state.resume_from_checkpoint().await?;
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

    // If a persisted header checkpoint sits ABOVE the new consensus `sync_head` (e.g. after a
    // reorg to a shorter branch), rewind the checkpoint down to at most `pending_block.header.number`
    // immediately so `request_block_headers(current_head_number, sync_head)` is not stuck
    // requesting a range with `from > to`.
    if let Some(ref pb) = pending_block
        && current_head_number > pb.header.number
    {
        warn!(
            checkpoint_num = current_head_number,
            checkpoint_hash = %current_head,
            target_num = pb.header.number,
            target_hash = %sync_head,
            "Persisted snap header checkpoint is above sync_head; rewinding"
        );
        while current_head_number > pb.header.number && current_head_number > 0 {
            let Some(cur_hdr) = store.get_block_header_by_hash(current_head)? else {
                break;
            };
            if block_sync_state.block_hashes.last() == Some(&current_head) {
                block_sync_state.block_hashes.pop();
            }
            current_head = cur_hdr.parent_hash;
            current_head_number = current_head_number.saturating_sub(1);
        }
        store.set_header_download_checkpoint(current_head).await?;
    }

    if current_head == sync_head {
        let head_found = store.get_latest_block_number()? > 0;
        let head_close_to_0 = current_head_number < *MIN_FULL_BLOCKS;
        if head_found || head_close_to_0 {
            // P2-2: Startup GC of any superseded flat staging directory left behind by a crash
            // right after canonical pivot activation completed.
            if head_found && store.is_inline_merkle_v2() {
                cleanup_scratch_dir(&datadir.join(FLAT_STAGING_DIR_NAME)).await;
            }
            info!("Sync head is already downloaded, switching to FullSync");
            snap_enabled.store(false, Ordering::Relaxed);
            blockchain.set_state_sync_needs_trie_nodes(false);
            return super::full::sync_cycle_full(
                peers,
                blockchain,
                tokio_util::sync::CancellationToken::new(),
                sync_head,
                store.clone(),
                diagnostics,
            )
            .await
            .map(|()| false);
        }
        snap_sync(
            peers,
            &store,
            &mut block_sync_state,
            blockchain.clone(),
            datadir,
            diagnostics,
        )
        .await?;
        return Ok(true);
    }

    let mut attempts = 0;
    let mut anchor_mismatches = 0u64;

    loop {
        // Prune dead/unresponsive peers periodically to allow replacements to be promoted
        let _ = peers.peer_table.prune_table();

        debug!("Requesting Block Headers from {current_head}");

        let Some(mut block_headers) = peers
            .request_block_headers(current_head_number, sync_head)
            .await?
        else {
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
                    store.set_header_download_checkpoint(current_head).await?;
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
                return Ok(false);
            }
            attempts += 1;
            debug!(
                "Failed to fetch headers for sync head (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}), retrying in 2s"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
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
            && current_head != sync_head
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
            anchor_mismatches += 1;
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
                    store.set_header_download_checkpoint(current_head).await?;
                    anchor_mismatches = 0;
                    continue;
                }
                warn!(
                    expected_hash = %current_head,
                    expected_num = current_head_number,
                    "Missing local header for diverged snap checkpoint; aborting sync cycle"
                );
                return Ok(false);
            }
            if anchor_mismatches >= MAX_HEADER_FETCH_ATTEMPTS {
                warn!(
                    expected_hash = %current_head,
                    expected_num = current_head_number,
                    got_hash = %first_block_hash,
                    got_num = first_block_number,
                    "Header batch anchoring failed {anchor_mismatches} times; aborting sync cycle"
                );
                return Ok(false);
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
            .position(|header| header.hash() == sync_head)
        {
            sync_head_found = true;
            block_headers.drain(index + 1..);
        }

        if !headers_form_contiguous_chain(&block_headers) {
            warn!("Received non-contiguous header batch in sequential_snap; retrying");
            continue;
        }

        // Update current fetch head from the actual final retained header.
        let Some(final_header) = block_headers.last() else {
            continue;
        };
        current_head = final_header.hash();
        current_head_number = final_header.number;

        // If the sync head is not 0 we search to fullsync
        let head_found = sync_head_found && store.get_latest_block_number()? > 0;
        // Or the head is very close to 0. A pre-check in `sync.rs::sync_cycle`
        // also gates on `< MIN_FULL_BLOCKS`; keep both — this one stays as a
        // safety net for callers that enter `sync_cycle_snap` directly.
        let head_close_to_0 = current_head_number < *MIN_FULL_BLOCKS;

        if head_found || head_close_to_0 {
            // Too few blocks for a snap sync, switching to full sync
            info!("Sync head is found, switching to FullSync");
            snap_enabled.store(false, Ordering::Relaxed);
            blockchain.set_state_sync_needs_trie_nodes(false);
            return super::full::sync_cycle_full(
                peers,
                blockchain,
                tokio_util::sync::CancellationToken::new(),
                sync_head,
                store.clone(),
                diagnostics,
            )
            .await
            .map(|()| false);
        }

        // Discard the first header as we already have it
        if block_headers.len() > 1 {
            let block_headers_iter = block_headers.into_iter().skip(1);

            block_sync_state
                .process_incoming_headers(block_headers_iter)
                .await?;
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

    snap_sync(
        peers,
        &store,
        &mut block_sync_state,
        blockchain.clone(),
        datadir,
        diagnostics,
    )
    .await?;

    Ok(true)
}

/// Main snap sync logic - downloads state via snap protocol
pub async fn snap_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    blockchain: Arc<Blockchain>,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    snap_sync_with_history(
        peers,
        store,
        block_sync_state,
        blockchain,
        datadir,
        diagnostics,
        None,
    )
    .await
}

async fn snap_sync_with_history(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    blockchain: Arc<Blockchain>,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    mut pending: Option<PendingHistory>,
) -> Result<(), SyncError> {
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

    if block_is_stale(&pivot_header)
        && let Some(history) = pending.take()
    {
        block_sync_state.block_hashes = history
            .hashes
            .await
            .map_err(|_| SyncError::NoBlockHeaders)?;
    }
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
        )
        .await;
    }

    // P0 #2: On EthrexDB (`is_inline_merkle_v2()`), bypass `snap1_trie_scratch` RocksDB
    // completely and run direct 16-shard flat-state staging -> single-pass EthrexDB v6 bulk load!
    if store.is_inline_merkle_v2() {
        cleanup_scratch_dir(&datadir.join("snap1_trie_scratch")).await;
        return snap1_ethrexdb_direct_sync(
            peers,
            store,
            block_sync_state,
            blockchain,
            &mut pivot_header,
            code_hash_collector,
            datadir,
            diagnostics,
            pending,
        )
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

    {
        let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
        store.generate_flatkeyvalue()?;
    }
    blockchain.clear_flat_state_cache();

    debug_assert!(validate_state_root(store.clone(), pivot_header.state_root).await);
    debug_assert!(validate_storage_root(store.clone(), pivot_header.state_root).await);

    debug!("Finished healing");

    // P0-3: Derive exact missing required bytecodes directly from the final healed state trie
    // in bounded streaming batches so obsolete/deleted contracts never block activation!
    reconcile_required_trie_bytecodes(peers, store, pivot_header.state_root, diagnostics).await?;
    prepare_pivot_body_and_flush(peers, store, &pivot_header).await?;
    debug_assert!(validate_bytecodes(store.clone(), pivot_header.state_root));
    let finalize_res = finalize_snap_sync_canonical(
        store,
        &pivot_header,
        std::mem::take(&mut block_sync_state.block_hashes),
        datadir,
        false,
    )
    .await;
    if finalize_res.is_ok() {
        log_snap_sync_complete_telemetry("snap/1", &telemetry_start, sync_start.elapsed());
    }
    finalize_res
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
        elapsed_ms = elapsed.as_millis() as u64,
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
}

async fn cleanup_scratch_dir(dir: &Path) {
    if dir.exists()
        && let Err(e) = async_fs::remove_dir_all(dir).await
    {
        warn!(path = %dir.display(), error = %e, "Failed to remove snap/1 trie scratch directory");
    }
}

/// Direct EthrexDB Snap/1 sync pipeline:
/// - Zero intermediate RocksDB trie (`snap1_trie_scratch` eliminated).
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
    pending: Option<PendingHistory>,
) -> Result<(), SyncError> {
    let total_t0 = Instant::now();
    let telemetry_start = SNAP_TELEMETRY.snapshot();
    let genesis_hash = store.get_canonical_block_hash(0).await?.unwrap_or_default();
    let staging_dir = datadir.join(FLAT_STAGING_DIR_NAME);
    let has_pending_history = pending.is_some();

    let open_guard = snap_cycle_barrier(datadir).read_owned().await;
    let (staging, resumed_progress) = tokio::task::spawn_blocking(move || {
        let _guard = open_guard;
        if has_pending_history {
            Ok::<_, SyncError>((Arc::new(SnapFlatStaging::open_fresh(staging_dir)?), None))
        } else {
            let (st, prog) = SnapFlatStaging::open_or_resume(staging_dir, genesis_hash)?;
            Ok((Arc::new(st), prog))
        }
    })
    .await??;

    let mut storage_accounts = AccountStorageRoots::default();
    let mut history = pending.map(|h| h.hashes);
    let mut account_download_ms = 0u64;
    let mut storage_download_ms = 0u64;
    let mut wait_peer_ms = 0u64;
    let mut verify_cpu_ms = 0u64;
    let mut disk_write_ms = 0u64;
    let mut single_pivot = true;
    let mut early_storage_touched: HashSet<H256> = HashSet::new();

    let has_resumed_manifest = resumed_progress.is_some();
    let resumed_accounts = resumed_progress
        .as_ref()
        .is_some_and(|p| p.accounts_complete);

    if resumed_accounts {
        // P1-7: Move `verified_storage_roots` directly into the streaming scan (zero clone) and
        // P1-5: Populate the destination pending storage BTreeMap directly inside `spawn_blocking`
        // (eliminating any temporary `Vec<(H256, H256)>` duplicate allocation) and stream missing
        // code hashes in bounded 4,096-hash chunks.
        let verified_roots_map = resumed_progress
            .map(|p| p.verified_storage_roots)
            .unwrap_or_default();
        let mut pending_map = std::mem::take(&mut storage_accounts.accounts_with_storage_root);
        let staging_scan = staging.clone();
        let store_scan = store.clone();
        let (code_tx, mut code_rx) = tokio::sync::mpsc::channel::<Vec<H256>>(8);
        type PendingStorageMap =
            std::collections::BTreeMap<H256, (Option<H256>, Vec<(H256, H256)>)>;
        type ResumedLists = (HashMap<H256, H256>, PendingStorageMap, u64);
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
                type ShardScanOut = Result<(Vec<(H256, H256)>, u64), SyncError>;
                let shard_results: Vec<ShardScanOut> = (0..SHARD_COUNT)
                    .into_par_iter()
                    .map(|shard| {
                        let mut shard_reused = 0u64;
                        let mut shard_pending = Vec::new();
                        let mut code_chunk = Vec::with_capacity(RESUME_CODE_CHUNK);
                        let mut recent_codes = HashSet::with_capacity(RESUME_CODE_CHUNK * 2);
                        for (scanned, entry) in
                            staging_scan.iter_account_shard_all(shard)?.enumerate()
                        {
                            if scanned.is_multiple_of(4_096)
                                && cancel_resume_worker.load(Ordering::Acquire)
                            {
                                return Ok((shard_pending, shard_reused));
                            }
                            let (acct_hash, acct) = entry?;
                            if acct.storage_root != *EMPTY_TRIE_HASH {
                                if verified_roots_map.get(&acct_hash) == Some(&acct.storage_root) {
                                    shard_reused += 1;
                                } else {
                                    shard_pending.push((acct_hash, acct.storage_root));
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
                        if !code_chunk.is_empty() && !cancel_resume_worker.load(Ordering::Acquire) {
                            let _ = code_tx.blocking_send(code_chunk);
                        }
                        Ok((shard_pending, shard_reused))
                    })
                    .collect();

                let mut reused = 0u64;
                for res in shard_results {
                    let (shard_pending, shard_reused) = res?;
                    reused += shard_reused;
                    for (acct_hash, storage_root) in shard_pending {
                        pending_map.insert(acct_hash, (Some(storage_root), Vec::new()));
                    }
                }
                Ok((verified_roots_map, pending_map, reused))
            });

        while let Some(chunk) = code_rx.recv().await {
            for code_hash in chunk {
                code_hash_collector.add(code_hash);
            }
            code_hash_collector.flush_if_needed().await?;
        }
        let (verified_roots_map, pending_map, reused_count) = scan_handle.await??;

        storage_accounts.verified_storage_roots = verified_roots_map;
        storage_accounts.reused_storage_accounts += reused_count;
        storage_accounts.accounts_with_storage_root = pending_map;
        single_pivot = false;
        info!(
            pending_storage_accounts = storage_accounts.accounts_with_storage_root.len(),
            reused_verified_storage = storage_accounts.reused_storage_accounts,
            "Resumed EthrexDB Snap/1 flat staging from verified account checkpoint"
        );
    } else if history.is_some()
        || !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|var| !var.is_empty())
    {
        let acct_t0 = Instant::now();
        diagnostics.write().await.current_phase = "account_ranges".to_string();

        let account_writers = ParallelFlatAccountWriters::spawn(staging.clone()).await;
        let early_storage = if !has_pending_history && !block_is_stale(pivot_header) {
            Some(
                EarlyFlatStoragePipeline::spawn(
                    peers.clone(),
                    pivot_header.clone(),
                    staging.clone(),
                )
                .await,
            )
        } else {
            None
        };

        let dl_res = download_account_ranges_to_flat_staging(
            peers,
            H256::zero()..=H256::repeat_byte(0xff),
            &account_writers,
            early_storage.as_ref(),
            pivot_header,
            block_sync_state,
            diagnostics,
            Some((&mut storage_accounts, &mut code_hash_collector)),
            &mut history,
        )
        .await;

        let writers_res = account_writers.finish().await;
        let early_res = match early_storage {
            Some(pipe) => Some(pipe.finish().await),
            None => None,
        };

        single_pivot = match dl_res {
            Ok(sp) => sp,
            Err(err) => {
                if has_pending_history && let Ok(st) = Arc::try_unwrap(staging) {
                    let _ = st.destroy().await;
                }
                return Err(SyncError::Snap(err));
            }
        };
        disk_write_ms += match writers_res {
            Ok(ms) => ms,
            Err(err) => {
                if has_pending_history && let Ok(st) = Arc::try_unwrap(staging) {
                    let _ = st.destroy().await;
                }
                return Err(err);
            }
        };

        if let Some(early_out) = early_res {
            let early_out = early_out?;
            wait_peer_ms += early_out.stats.wait_peer_ms;
            verify_cpu_ms += early_out.stats.verify_cpu_ms;
            disk_write_ms += early_out.stats.disk_write_ms;
            for (acct, verified_root) in early_out.verified_roots {
                early_storage_touched.insert(acct);
                storage_accounts.record_verified_storage_root(acct, verified_root);
                if let Some((Some(pending_root), ivs)) =
                    storage_accounts.accounts_with_storage_root.get(&acct)
                    && *pending_root == verified_root
                    && ivs.is_empty()
                {
                    storage_accounts.accounts_with_storage_root.remove(&acct);
                }
            }
        }

        // Wait for history anchor before writing anything into the target `store`.
        if let Some(rx) = history {
            diagnostics.write().await.current_phase = "headers".into();
            match rx.await {
                Ok(hashes) => block_sync_state.block_hashes = hashes,
                Err(_) => {
                    if let Ok(st) = Arc::try_unwrap(staging) {
                        let _ = st.destroy().await;
                    }
                    return Err(SyncError::NoBlockHeaders);
                }
            }
        }

        account_download_ms = acct_t0.elapsed().as_millis() as u64;
        save_flat_staging_progress(
            &staging,
            datadir,
            genesis_hash,
            pivot_header,
            &mut storage_accounts,
            true,
        )
        .await?;
    }

    // Detached speculative background bytecode downloader: bounded, cancellable, and never
    // blocks pivot refreshes or final activation on obsolete/abandoned-fork code hashes (P0-2).
    *METRICS.bytecode_download_start_time.lock().await = Some(SystemTime::now());
    let bg_codes = code_hash_collector
        .spawn_background_download(peers.clone(), store.clone(), true)
        .await?;

    // P0 #1 + P0 #3 + P1: Pivot-decoupled parallel 16-shard flat storage download loop.
    let stor_t0 = Instant::now();
    diagnostics.write().await.current_phase = "storage_ranges".to_string();
    *METRICS.storage_tries_download_start_time.lock().await = Some(SystemTime::now());

    let mut storage_attempts = 0u64;
    let mut consecutive_no_progress_rounds = 0u32;
    let mut downloaded_storage_accounts = 0u64;
    let mut downloaded_storage_slots = 0u64;
    let mut pivot_refreshed = !single_pivot;
    while !storage_accounts.accounts_with_storage_root.is_empty() {
        let is_stale = block_is_stale(pivot_header);
        let proactive_entry_refresh = !is_stale
            && storage_attempts == 0
            && pivot_needs_proactive_storage_refresh(pivot_header, current_unix_time());
        if is_stale {
            let old_pivot = pivot_header.number;
            let pivot_age_s = current_unix_time().saturating_sub(pivot_header.timestamp);
            info!(
                reason = "stale_during_storage",
                old_pivot,
                pivot_age_s,
                pending_storage_accounts = storage_accounts.accounts_with_storage_root.len(),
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
                    *pivot_header = new_pivot;
                    pivot_refreshed = true;
                }
                Err(err) => {
                    let _ = bg_codes.cancel_and_drain().await;
                    return Err(err);
                }
            }
        } else if proactive_entry_refresh {
            match try_proactive_pre_storage_pivot_refresh(
                pivot_header,
                peers,
                block_sync_state,
                diagnostics,
                storage_accounts.accounts_with_storage_root.len(),
                storage_accounts.reused_storage_accounts,
            )
            .await
            {
                Ok(true) => {
                    pivot_refreshed = true;
                }
                Ok(false) => {}
                Err(err) => {
                    let _ = bg_codes.cancel_and_drain().await;
                    return Err(err);
                }
            }
        }

        let pending_accounts = storage_accounts.accounts_with_storage_root.len();
        storage_attempts += 1;
        if storage_attempts >= MAX_STORAGE_RANGE_REQUEST_ATTEMPTS
            && pending_accounts <= MAX_PENDING_ACCOUNTS_FOR_HEALING_FALLBACK
        {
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

        let replace_existing = resumed_accounts || pivot_refreshed;
        let deferral_mode = if pivot_refreshed {
            StorageRangeDeferralMode::StalePivotRoots
        } else {
            StorageRangeDeferralMode::StrictFreshRoots
        };
        let initial_clean_empty =
            if !has_resumed_manifest && !pivot_refreshed && storage_attempts == 1 {
                if early_storage_touched.is_empty() {
                    CleanEmptyScope::All
                } else {
                    CleanEmptyScope::AllExcept(&early_storage_touched)
                }
            } else {
                CleanEmptyScope::None
            };
        match stream_storage_ranges_flat(
            peers,
            &mut storage_accounts,
            pivot_header,
            &staging,
            deferral_mode,
            replace_existing,
            initial_clean_empty,
        )
        .await
        {
            Ok(round_stats) => {
                wait_peer_ms += round_stats.wait_peer_ms;
                verify_cpu_ms += round_stats.verify_cpu_ms;
                disk_write_ms += round_stats.disk_write_ms;
                downloaded_storage_accounts += round_stats.accounts_completed;
                downloaded_storage_slots += round_stats.slots_downloaded;
                if let Err(err) = save_flat_staging_progress(
                    &staging,
                    datadir,
                    genesis_hash,
                    pivot_header,
                    &mut storage_accounts,
                    true,
                )
                .await
                {
                    let _ = bg_codes.cancel_and_drain().await;
                    return Err(err);
                }
                // P0-1: Exclude `pivot_went_stale` from progress! A round that downloaded zero
                // slots, completed zero accounts, and deferred zero accounts MUST advance the
                // no-progress counter even when the pivot expired.
                let made_progress = round_stats.slots_downloaded > 0
                    || round_stats.accounts_completed > 0
                    || round_stats.accounts_deferred_stale_root > 0;
                if made_progress {
                    consecutive_no_progress_rounds = 0;
                } else {
                    consecutive_no_progress_rounds += 1;
                    // P0-1: No-progress fallback independent of pending count so large changed-root
                    // cohorts can never livelock the range-download loop.
                    if consecutive_no_progress_rounds >= 2
                        && !storage_accounts.accounts_with_storage_root.is_empty()
                    {
                        warn!(
                            pending_accounts = storage_accounts.accounts_with_storage_root.len(),
                            consecutive_no_progress_rounds,
                            "Flat storage download made zero progress across consecutive rounds; transferring remaining accounts to healing"
                        );
                        for &acc_hash in storage_accounts.accounts_with_storage_root.keys() {
                            storage_accounts.healed_accounts.insert(acc_hash);
                            storage_accounts.incomplete_bulk_accounts.insert(acc_hash);
                        }
                        storage_accounts.accounts_with_storage_root.clear();
                        break;
                    }
                }
            }
            Err(err) => {
                let _ = bg_codes.cancel_and_drain().await;
                return Err(err);
            }
        }
    }
    storage_download_ms += stor_t0.elapsed().as_millis() as u64;
    *METRICS.storage_tries_download_end_time.lock().await = Some(SystemTime::now());

    // Flat State & Storage Healing (ZERO RocksDB trie!).
    diagnostics.write().await.current_phase = "healing".to_string();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
    let mut heal_timings = FlatHealingTimings::default();
    let mut global_state_leafs_healed: u64 = 0;
    let mut global_storage_leafs_healed: u64 = 0;

    let hash_t0 = Instant::now();
    let staging_for_idx = staging.clone();
    let idx_guard = snap_cycle_barrier(datadir).read_owned().await;
    let (computed_root, mut account_hash_index) = tokio::task::spawn_blocking(move || {
        let _guard = idx_guard;
        staging_for_idx.flush_all_overlays()?;
        staging_for_idx.build_account_hash_index(ACCOUNT_HASH_CACHE_DEPTH)
    })
    .await??;
    let hash_elapsed = hash_t0.elapsed();
    verify_cpu_ms += hash_elapsed.as_millis() as u64;
    SNAP_TELEMETRY.record_verify_cpu(hash_elapsed);

    let fast_path_clean = computed_root == pivot_header.state_root
        && storage_accounts.healed_accounts.is_empty()
        && !block_is_stale(pivot_header);

    if !fast_path_clean {
        let mut healing_done = false;
        let mut bulk_redownload_attempts: HashMap<H256, (u8, u8)> = HashMap::new();
        let mut bulk_exhausted: HashSet<H256> = HashSet::new();
        let mut heavy_escalation_count: HashMap<H256, u8> = HashMap::new();
        let mut escalated_on_current_pivot: HashSet<H256> = HashSet::new();
        let mut cleared_empty_accounts: HashSet<H256> = HashSet::new();
        let mut partition_start_shard: usize = 0;
        let mut heal_group_cursor: usize = 0;
        while !healing_done {
            if block_is_stale(pivot_header) {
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
                        }
                        *pivot_header = new_pivot;
                    }
                    Err(err) => {
                        let _ = bg_codes.cancel_and_drain().await;
                        return Err(err);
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
                        let _ = bg_codes.cancel_and_drain().await;
                        return Err(err);
                    }
                }
            };

            // Forward newly discovered healing code hashes as non-blocking speculative hints.
            bg_codes.try_push(code_hash_collector.drain_buffer_hints());

            if !state_done {
                continue;
            }

            // Route empty-local-storage and incomplete-bulk accounts in `healed_accounts` through
            // fast `GetStorageRanges` (`stream_storage_ranges_flat`, 430k+ slots/s) with their
            // freshly healed pivot storage roots instead of downloading millions of slots via
            // slow `GetTrieNodes` (~20k slots/s)!
            let heal_deadline = calculate_staleness_timestamp(pivot_header.timestamp);
            let partition = match partition_healed_storage_for_bulk_redownload(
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
                    let _ = bg_codes.cancel_and_drain().await;
                    return Err(err);
                }
            };

            // Prune any accounts no longer in `healed_accounts` (e.g., deleted/EOA/reused) so
            // `cleared_empty_accounts` stays strictly scoped to active cleared contracts.
            cleared_empty_accounts.retain(|acct| storage_accounts.healed_accounts.contains(acct));

            if !partition.bulk_range_redownload.is_empty() {
                const YIELD_CADENCE: usize = 4_096;
                let bulk_contracts = partition.bulk_range_redownload.len();
                let mut attempted_accounts = Vec::with_capacity(bulk_contracts);
                let mut bulk_clean_empty = partition.proven_empty_bulk;
                for (i, (acct, storage_root)) in
                    partition.bulk_range_redownload.into_iter().enumerate()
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
                    if cleared_empty_accounts.remove(&acct) {
                        bulk_clean_empty.insert(acct);
                    }
                    attempted_accounts.push(acct);
                }
                info!(
                    bulk_contracts,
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
                        let _ = bg_codes.cancel_and_drain().await;
                        return Err(err);
                    }
                };
                wait_peer_ms += round_stats.wait_peer_ms;
                verify_cpu_ms += round_stats.verify_cpu_ms;
                disk_write_ms += round_stats.disk_write_ms;
                downloaded_storage_accounts += round_stats.accounts_completed;
                downloaded_storage_slots += round_stats.slots_downloaded;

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
                let pivot_fresh = !round_stats.pivot_went_stale && !block_is_stale(pivot_header);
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
                        if *fresh_tries >= 2 || *total_tries >= 4 {
                            bulk_exhausted.insert(acct);
                            storage_accounts.incomplete_bulk_accounts.remove(&acct);
                        } else if pivot_fresh {
                            any_retryable_bulk = true;
                        }
                    } else if interrupted_in_progress.contains(&acct) {
                        let (_, total_tries) =
                            bulk_redownload_attempts.entry(acct).or_insert((0, 0));
                        *total_tries = total_tries.saturating_add(1);
                        if *total_tries >= 4 {
                            bulk_exhausted.insert(acct);
                            storage_accounts.incomplete_bulk_accounts.remove(&acct);
                        }
                    } else if !storage_accounts.incomplete_bulk_accounts.contains(&acct) {
                        bulk_redownload_attempts.remove(&acct);
                    }
                }

                if (round_stats.accounts_completed >= 100
                    || round_stats.slots_downloaded >= 100_000)
                    && let Err(err) = save_flat_staging_progress(
                        &staging,
                        datadir,
                        genesis_hash,
                        pivot_header,
                        &mut storage_accounts,
                        true,
                    )
                    .await
                {
                    let _ = bg_codes.cancel_and_drain().await;
                    return Err(err);
                }

                if round_stats.pivot_went_stale
                    || block_is_stale(pivot_header)
                    || partition.timed_out
                    || any_retryable_bulk
                {
                    continue;
                }
            } else {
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
                    continue;
                }
            }

            // Cap heavy-healer escalation to at most 1 per contract per pivot and 2 total across
            // pivots so a genuinely churning mega-contract can never bounce forever.
            let mut no_escalate: HashSet<H256> =
                HashSet::with_capacity(bulk_exhausted.len() + escalated_on_current_pivot.len());
            no_escalate.extend(bulk_exhausted.iter().copied());
            no_escalate.extend(escalated_on_current_pivot.iter().copied());
            for (&acct, &count) in &heavy_escalation_count {
                if count >= 2 {
                    no_escalate.insert(acct);
                }
            }

            // Any remaining cleared-empty account that was not dispatched to bulk could be written
            // by `heal_flat_storage`, so clear provenance before entering delta healing.
            cleared_empty_accounts.clear();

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
                        let _ = bg_codes.cancel_and_drain().await;
                        return Err(err);
                    }
                }
            };

            match storage_outcome {
                FlatStorageHealOutcome::Complete => {
                    healing_done = true;
                }
                FlatStorageHealOutcome::Stale { escalated }
                | FlatStorageHealOutcome::EscalatedHeavy(escalated) => {
                    if !escalated.is_empty() {
                        let escalated_to_clear: Vec<H256> = escalated
                            .into_iter()
                            .filter(|a| !bulk_exhausted.contains(a))
                            .collect();
                        for &acct in &escalated_to_clear {
                            escalated_on_current_pivot.insert(acct);
                            heavy_escalation_count
                                .entry(acct)
                                .and_modify(|c| *c = c.saturating_add(1))
                                .or_insert(1);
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
                            let _ = bg_codes.cancel_and_drain().await;
                            return Err(err);
                        }
                        cleared_empty_accounts.extend(escalated_to_clear);
                    }
                    healing_done = false;
                }
            }
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
    wait_peer_ms += heal_timings.wait_peer_ms;
    verify_cpu_ms += heal_timings.verify_cpu_ms;
    disk_write_ms += heal_timings.disk_write_ms;

    // Crash-atomic pivot installation ordering (identical guarantees to `b22e5bfc`):
    // 1. P0-3 + P1-7: Cancel any in-flight speculative bytecode fetches, discard speculative spill
    //    files (best-effort, NEVER a correctness dependency), stream exact missing required
    //    bytecodes directly from the final healed flat accounts in bounded 1,000-hash batches,
    //    download the pivot body, and flush CodeSlab + RocksDB.
    // 2. Enforce release-mode bytecode completeness while streaming sorted flat shards directly
    //    into `EthrexDbHybrid::bulk_load_inline_merkle_v2_staged_pivot` (exact root verification +
    //    post-load Merkle verify + durable pivot manifest).
    // 3. Commit RocksDB canonical mappings + `flushed_upto` + earliest frontier, complete manifest,
    //    and only then delete `snap1_flat_staging`.
    let spec_codes = bg_codes.cancel_and_drain().await?;
    if let Err(err) = code_hash_collector.clear_spilled().await {
        warn!(error = %err, "Failed to clean up speculative code hash spill files (ignored; final reconciliation reads healed state)");
    }

    let reconciled = reconcile_required_flat_bytecodes(peers, store, &staging, diagnostics).await?;
    debug!(
        speculative = spec_codes,
        reconciled, "Reconciled exact required bytecodes for final healed flat state"
    );
    prepare_pivot_body_and_flush(peers, store, pivot_header).await?;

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
    let staging_mib = staging
        .spawn_blocking_guarded(|st| {
            log_staging_summary(st);
            Ok(st.disk_usage_bytes() / (1024 * 1024))
        })
        .await?;

    let rebuild_t0 = Instant::now();
    let target_store = store.clone();
    let staging_ingest = staging.clone();
    let pivot_number = pivot_header.number;
    let pivot_hash = pivot_header.hash();
    let pivot_state_root = pivot_header.state_root;
    let ingest_guard = snap_cycle_barrier(datadir).read_owned().await;
    let ingest_res = {
        let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
        tokio::task::spawn_blocking(move || {
            let _guard = ingest_guard;
            staging_ingest.ingest_into_ethrexdb_v6(
                &target_store,
                pivot_number,
                pivot_hash,
                pivot_state_root,
            )
        })
        .await?
    };
    let rebuild_ms = rebuild_t0.elapsed().as_millis() as u64;

    match ingest_res {
        Ok(computed) => {
            info!(
                block = pivot_number,
                root = %computed,
                total_ms = total_t0.elapsed().as_millis() as u64,
                account_download_ms,
                storage_download_ms,
                healing_ms = heal_timings.healing_ms,
                rebuild_ms,
                wait_peer_ms,
                verify_cpu_ms,
                disk_write_ms,
                reused_storage_accounts = storage_accounts.reused_storage_accounts,
                staging_mib,
                "Direct flat-shard snap/1 state atomically ingested into ethrexdb Format v6 (zero RocksDB trie)"
            );
        }
        Err(err) => {
            // P2-2: Destroy staging on state-root mismatch OR key-order corruption
            // (`KeysNotStrictlyIncreasing`) so a corrupt checkpoint can never cause an infinite
            // retry loop, while preserving resumable staging on transient operational I/O errors.
            let should_destroy = match &err {
                SyncError::StateRootMismatch(_, _) => true,
                SyncError::Store(StoreError::Custom(msg)) => {
                    msg.contains("strictly increasing") || msg.contains("KeysNotStrictlyIncreasing")
                }
                _ => false,
            };
            if should_destroy && let Ok(st) = Arc::try_unwrap(staging) {
                let _ = st.destroy().await;
            }
            return Err(err);
        }
    }

    blockchain.clear_flat_state_cache();

    debug_assert!(validate_state_root(store.clone(), pivot_header.state_root).await);
    debug_assert!(validate_storage_root(store.clone(), pivot_header.state_root).await);
    debug!("Finished direct EthrexDB snap/1 healing and ingestion");

    let finalize_res = finalize_snap_sync_canonical(
        store,
        pivot_header,
        std::mem::take(&mut block_sync_state.block_hashes),
        datadir,
        true,
    )
    .await;
    if finalize_res.is_ok() {
        match Arc::try_unwrap(staging) {
            Ok(st) => {
                if let Err(err) = st.destroy().await {
                    warn!(error = %err, "Failed to delete snap1_flat_staging after pivot activation");
                }
            }
            Err(_) => {
                warn!(
                    "Could not unwrap SnapFlatStaging after activation; cleanup deferred to startup GC"
                );
            }
        }
        log_snap_sync_complete_telemetry(
            "snap/1-ethrexdb-direct",
            &telemetry_start,
            total_t0.elapsed(),
        );
    }
    finalize_res
}

async fn save_flat_staging_progress(
    staging: &Arc<SnapFlatStaging>,
    datadir: &Path,
    genesis_hash: H256,
    pivot_header: &BlockHeader,
    storage_accounts: &mut AccountStorageRoots,
    accounts_complete: bool,
) -> Result<(), SyncError> {
    let st = staging.clone();
    let pivot_number = pivot_header.number;
    let pivot_hash = pivot_header.hash();
    let pivot_state_root = pivot_header.state_root;
    let verified = std::mem::take(&mut storage_accounts.verified_storage_roots);
    let guard = snap_cycle_barrier(datadir).read_owned().await;
    let (verified, res) = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let res = st.commit_manifest(
            genesis_hash,
            accounts_complete,
            pivot_number,
            pivot_hash,
            pivot_state_root,
            &verified,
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
) -> Result<u64, SyncError> {
    const RECONCILE_SCAN_CHUNK: usize = 2_048;
    const KNOWN_PRESENT_CACHE_CAP: usize = 65_536;
    const MAX_CODE_SCAN_PARALLELISM: usize = 4;
    let staging_codes = staging.clone();
    let store_codes = store.clone();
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
    let scan_handle = tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        let _guard = scan_guard;
        staging_codes.flush_all_overlays()?;
        // Cap parallel scanner shards at 4 so channel backpressure can never monopolize the
        // global Rayon worker pool while still saturating NVMe reads.
        let shard_concurrency =
            compute_storage_prep_concurrency(&staging_codes).clamp(1, MAX_CODE_SCAN_PARALLELISM);
        let shards: Vec<usize> = (0..SHARD_COUNT).collect();
        for shard_chunk in shards.chunks(shard_concurrency) {
            if cancel_worker.load(Ordering::Acquire) {
                return Ok(());
            }
            let results: Vec<Result<(), SyncError>> = shard_chunk
                .into_par_iter()
                .map(|&shard| -> Result<(), SyncError> {
                    let mut batch = Vec::with_capacity(RECONCILE_SCAN_CHUNK);
                    let mut batch_seen = rustc_hash::FxHashSet::with_capacity_and_hasher(
                        RECONCILE_SCAN_CHUNK,
                        Default::default(),
                    );
                    let mut known_present = rustc_hash::FxHashSet::default();
                    for (scanned, entry) in staging_codes.iter_account_shard_all(shard)?.enumerate()
                    {
                        if scanned.is_multiple_of(4_096) && cancel_worker.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let (_, acct) = entry?;
                        if acct.code_hash == *EMPTY_KECCAK_HASH
                            || known_present.contains(&acct.code_hash)
                            || batch_seen.contains(&acct.code_hash)
                        {
                            continue;
                        }
                        if store_codes.has_account_code(acct.code_hash)? {
                            if known_present.len() >= KNOWN_PRESENT_CACHE_CAP {
                                known_present.clear();
                            }
                            known_present.insert(acct.code_hash);
                            continue;
                        }
                        // P1-4: Only insert missing code hashes into `batch_seen` so its size is
                        // strictly bounded by `RECONCILE_SCAN_CHUNK`.
                        batch_seen.insert(acct.code_hash);
                        batch.push(acct.code_hash);
                        if batch.len() >= RECONCILE_SCAN_CHUNK {
                            let to_send = std::mem::replace(
                                &mut batch,
                                Vec::with_capacity(RECONCILE_SCAN_CHUNK),
                            );
                            batch_seen.clear();
                            if tx.blocking_send(to_send).is_err() {
                                cancel_worker.store(true, Ordering::Release);
                                return Ok(());
                            }
                        }
                    }
                    if !batch.is_empty() && !cancel_worker.load(Ordering::Acquire) {
                        let _ = tx.blocking_send(batch);
                    }
                    Ok(())
                })
                .collect();
            for res in results {
                res?;
            }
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
            if store_codes.has_account_code(acct.code_hash)? {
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
        rounds += 1;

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
        pivot_refreshes += 1;
    }

    Ok((rounds, pivot_refreshes))
}

/// P0-3 + P1-5 barrier: guarantees `build_accounts_handle` (including any in-flight
/// `spawn_blocking` RocksDB trie writes) is ALWAYS joined on every returned path AND signals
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
        .await?;
        // The only prefetched data are proof-verified account snapshots
        // and their metadata. Do not start insertion, storage, or healing
        // before the original history is anchored to the consensus head.
        if let Some(rx) = history {
            diagnostics.write().await.current_phase = "headers".into();
            block_sync_state.block_hashes = rx.await.map_err(|_| SyncError::NoBlockHeaders)?;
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
                .spawn_background_download(peers.clone(), code_store.clone(), false)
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
                    if let Some(codes) = bg_codes.take() {
                        let _ = codes.cancel_and_drain().await;
                    }
                    return Err(err);
                }
            };

            storage_range_request_attempts += rounds;
            if refreshes > 0 {
                info!(
                    rounds,
                    pivot_refreshes = refreshes,
                    "Completed decoupled storage download rounds while account trie built"
                );
            }
            info!(
                rebuild_ms = rebuild_t0.elapsed().as_millis() as u64,
                "Finished RocksDB account trie construction"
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
                rebuild_ms = rebuild_t0.elapsed().as_millis() as u64,
                "Finished RocksDB account trie construction"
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
            storage_range_request_attempts += 1;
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
                    consecutive_no_progress_rounds += 1;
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
        healing_ms = heal_t0.elapsed().as_millis() as u64,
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
) -> Result<(), SyncError> {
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
    )
    .await
    {
        Ok(pivot_header) => pivot_header,
        Err(err) => return Err(discard_partial_state(flat, datadir, err).await),
    };

    if store.is_inline_merkle_v2() {
        // Download and durably persist bytecodes + pivot body BEFORE activating `ethrexdb.dat`,
        // enforce bytecode completeness in release mode, activate under the durable pivot
        // manifest, commit RocksDB canonical metadata + `flushed_upto`, complete manifest, and
        // only then destroy `flat`.
        if let Err(err) = prepare_pivot_dependencies(
            peers,
            store,
            &pivot_header,
            code_hash_collector,
            diagnostics,
        )
        .await
        {
            return Err(discard_partial_state(flat, datadir, err).await);
        }
        if let Err(err) = verify_flat_bytecodes_present(store, &flat).await {
            return Err(discard_partial_state(flat, datadir, err).await);
        }

        diagnostics.write().await.current_phase = "snap2_reconstruction".to_string();
        *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
        {
            let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
            if let Err(err) = reconstruct_and_verify_staged_pivot(store, &flat, &pivot_header).await
            {
                return Err(discard_partial_state(flat, datadir, err).await);
            }
        }
        *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
        diagnostics.write().await.snap2_reconstructed_block = Some(pivot_header.number);

        blockchain.clear_flat_state_cache();
        finalize_snap_sync_canonical(
            store,
            &pivot_header,
            std::mem::take(&mut block_sync_state.block_hashes),
            datadir,
            true,
        )
        .await?;
        flat.destroy().await?;
        log_snap_sync_complete_telemetry("snap/2", &telemetry_start, sync_start.elapsed());
        return Ok(());
    }

    diagnostics.write().await.current_phase = "snap2_reconstruction".to_string();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
    {
        let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
        if let Err(err) = reconstruct_and_verify_staged_pivot(store, &flat, &pivot_header).await {
            return Err(discard_partial_state(flat, datadir, err).await);
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
    diagnostics.write().await.snap2_reconstructed_block = Some(pivot_header.number);

    flat.destroy().await?;
    {
        let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
        store.generate_flatkeyvalue()?;
    }
    blockchain.clear_flat_state_cache();

    finish_snap_sync(
        peers,
        store,
        block_sync_state,
        &pivot_header,
        code_hash_collector,
        datadir,
        diagnostics,
    )
    .await?;

    log_snap_sync_complete_telemetry("snap/2", &telemetry_start, sync_start.elapsed());
    Ok(())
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

/// Download the pivot block body and durably flush CodeSlab + RocksDB BEFORE activating state.
/// Never rescans speculative `code_hashes_snapshot_dir` spill files (P0-3).
async fn prepare_pivot_body_and_flush(
    peers: &mut PeerHandler,
    store: &Store,
    pivot_header: &BlockHeader,
) -> Result<(), SyncError> {
    store_block_bodies(vec![pivot_header.clone()], peers.clone(), store.clone()).await?;
    let block = store
        .get_block_by_hash(pivot_header.hash())
        .await?
        .ok_or(SyncError::CorruptDB)?;
    store.add_block(block).await?;
    // Flush CodeSlab + RocksDB so bytecodes and pivot body are durable before state activation.
    store.flush_code_slab()?;
    store.flush_all_cfs()?;
    Ok(())
}

/// Download pending bytecodes and the pivot block body and flush them durably to disk BEFORE
/// activating `ethrexdb.dat` so no post-swap failure can leave state ahead of code or bodies.
async fn prepare_pivot_dependencies(
    peers: &mut PeerHandler,
    store: &Store,
    pivot_header: &BlockHeader,
    mut code_hash_collector: CodeHashCollector,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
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
    prepare_pivot_body_and_flush(peers, store, pivot_header).await
}

/// Release-mode completeness check verifying every contract in `flat` has its bytecode durable
/// in `store` before activating `ethrexdb.dat`.
async fn verify_flat_bytecodes_present(store: &Store, flat: &FlatState) -> Result<(), SyncError> {
    let store = store.clone();
    let flat = flat.clone();
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        for entry in flat.iter_accounts() {
            let (account_hash, encoded) = entry?;
            let account = AccountState::decode(&encoded)?;
            if account.code_hash != *EMPTY_KECCAK_HASH
                && !store.has_account_code(account.code_hash)?
            {
                return Err(SyncError::Store(StoreError::Custom(format!(
                    "missing bytecode {:x} for account {:x} before snap/2 pivot activation",
                    account.code_hash, account_hash
                ))));
            }
        }
        Ok(())
    })
    .await?
}

/// Commit validated canonical mappings, durable `flushed_upto`, earliest block frontier, and
/// finalize any pending EthrexDB pivot-installation manifest.
async fn finalize_snap_sync_canonical(
    store: &Store,
    pivot_header: &BlockHeader,
    hint_hashes: Vec<H256>,
    datadir: &Path,
    complete_v2_manifest: bool,
) -> Result<(), SyncError> {
    let val_t0 = Instant::now();
    let validated = store
        .validate_canonical_chain_contiguous(pivot_header, hint_hashes)
        .await?
        .ok_or(SyncError::CorruptDB)?;
    let validated_blocks = validated.len();
    let validate_ms = val_t0.elapsed().as_millis() as u64;

    // Advance durable body-flush marker before publishing canonical head: a crash before FCU
    // keeps `latest = 0` (`min(P, 0) = 0`), while once FCU commits `min(P, P) = P` so restart
    // never rewinds a synced node back to genesis.
    store.advance_flushed_upto(pivot_header.number)?;

    let fcu_t0 = Instant::now();
    store.forkchoice_update_contiguous(validated).await?;
    let fcu_ms = fcu_t0.elapsed().as_millis() as u64;
    info!(
        pivot = pivot_header.number,
        validated_blocks,
        validate_ms,
        fcu_ms,
        "Validated and committed canonical snap-sync header chain"
    );

    // Snap sync stores bodies only from the pivot onward; every block below the
    // pivot is headers-only. Record the true frontier — the lowest block with a
    // stored body — so RPC (`earliest` tag, feeHistory) reflects what is
    // actually available instead of genesis. Historical backfill, when enabled,
    // lowers this frontier further as it fills bodies/receipts downward.
    // Recomputing rather than writing the pivot keeps the value a lower bound:
    // a later snap cycle must not push the frontier above blocks that already
    // have bodies (e.g. backfilled ones), and a fresh node must not keep the
    // genesis-init placeholder (0) that `min` with the pivot would preserve.
    store
        .update_earliest_block_number(reconcile_frontier(store).await?)
        .await?;
    if store.is_inline_merkle_v2() {
        store.flush_all_cfs()?;
    }
    if complete_v2_manifest {
        store.complete_pivot_installation(
            pivot_header.number,
            pivot_header.hash(),
            pivot_header.state_root,
        )?;
    }
    let code_hashes_dir = get_code_hashes_snapshots_dir(datadir);
    if code_hashes_dir.exists() {
        async_fs::remove_dir_all(&code_hashes_dir).await?;
    }
    Ok(())
}

/// Download the bytecodes the state references, store the pivot block, and make
/// it the canonical head.
///
/// Shared by non-v2 snap/1 and snap/2: both arrive here with the state at `pivot_header`
/// on disk, however they reconciled it.
async fn finish_snap_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    pivot_header: &BlockHeader,
    code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    prepare_pivot_dependencies(peers, store, pivot_header, code_hash_collector, diagnostics)
        .await?;
    debug_assert!(validate_bytecodes(store.clone(), pivot_header.state_root));
    finalize_snap_sync_canonical(
        store,
        pivot_header,
        std::mem::take(&mut block_sync_state.block_hashes),
        datadir,
        false,
    )
    .await
}

/// Fetches all block bodies for the given block headers via p2p and stores them
pub async fn store_block_bodies(
    mut block_headers: Vec<BlockHeader>,
    mut peers: PeerHandler,
    store: Store,
) -> Result<(), SyncError> {
    loop {
        debug!("Requesting Block Bodies ");
        if let Some(block_bodies) = peers.request_block_bodies(&block_headers).await? {
            debug!(" Received {} Block Bodies", block_bodies.len());
            // Track which bodies we have already fetched
            let current_block_headers = block_headers.drain(..block_bodies.len());
            // Add bodies to storage
            for (hash, body) in current_block_headers.map(|h| h.hash()).zip(block_bodies) {
                store.add_block_body(hash, body).await?;
            }

            // Check if we need to ask for another batch
            if block_headers.is_empty() {
                break;
            }
        }
    }
    Ok(())
}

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
    let (peer_id, pivot, validated_headers) = fetch_pivot_update_candidate(
        block_number,
        block_timestamp,
        peers,
        block_sync_state,
        diagnostics,
        MAX_ROTATIONS,
    )
    .await?;
    commit_pivot_update(
        peer_id,
        pivot,
        validated_headers,
        block_number,
        peers,
        block_sync_state,
        diagnostics,
    )
    .await
}

/// Network-only candidate discovery + validated header range fetch for pivot rotation.
/// Does NOT mutate `block_sync_state` or `store`, so callers may bound this step with an
/// independent timeout (e.g., best-effort proactive pre-storage refresh) without risking
/// partial checkpoint commits.
async fn fetch_pivot_update_candidate(
    block_number: u64,
    block_timestamp: u64,
    peers: &mut PeerHandler,
    block_sync_state: &SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    max_rotations: u64,
) -> Result<(H256, BlockHeader, Vec<BlockHeader>), SyncError> {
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
        .latest_fcu_head
        .try_lock()
        .map(|head| *head)
        .unwrap_or_default();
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

    loop {
        if rotation_count >= max_rotations {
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
        if rotation_count > 0 {
            let delay = INITIAL_RETRY_DELAY.saturating_mul(1 << rotation_count.min(4));
            let delay = delay.min(MAX_RETRY_DELAY);
            debug!(
                "update_pivot: backing off for {}s (rotation={rotation_count})",
                delay.as_secs()
            );
            tokio::time::sleep(delay).await;
        }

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
                tokio::time::sleep(Duration::from_secs(1)).await;
            } else if excluded_peers.is_empty() {
                // Peers exist but none match — shouldn't happen in practice
                debug!("update_pivot: peers exist but none selectable, retrying");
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

        // Re-sample latest forkchoice head each attempt so head advancement during backoff
        // immediately becomes visible to candidate selection.
        let fcu_head = peers
            .latest_fcu_head
            .try_lock()
            .map(|head| *head)
            .unwrap_or(fcu_head);

        // One attempt per peer per rotation. A peer that fails is excluded for
        // this rotation and will be retried (with backoff) in the next one.
        let outcome = if fcu_head.is_zero() {
            peers
                .get_block_header(&mut connection, permit, new_pivot_block_number)
                .await
        } else {
            peers
                .get_block_header_behind(&mut connection, permit, fcu_head, pivot_distance)
                .await
        };

        match outcome {
            Ok(Some(pivot)) if pivot.number <= block_number => {
                // The new pivot is not ahead of the current one (e.g. the CL is still
                // catching up); keep looking rather than stalling or moving back.
                debug!(
                    "update_pivot: new pivot {} is not ahead of the current pivot {block_number}",
                    pivot.number
                );
                excluded_peers.push(peer_id);
            }
            Ok(Some(pivot)) => {
                let expected_parent = if let Some(&last_hash) = block_sync_state.block_hashes.last()
                {
                    last_hash
                } else {
                    block_sync_state
                        .store
                        .get_canonical_block_hash(block_number)
                        .await?
                        .ok_or(SyncError::NoLatestCanonical)?
                };
                let Some(validated_headers) =
                    fetch_validated_header_range(peers, expected_parent, block_number + 1, &pivot)
                        .await?
                else {
                    warn!(
                        old_pivot = block_number,
                        new_pivot = pivot.number,
                        new_pivot_hash = %pivot.hash(),
                        "update_pivot: failed to fetch complete validated header chain to candidate pivot; excluding peer"
                    );
                    peers.peer_table.record_failure(peer_id)?;
                    excluded_peers.push(peer_id);
                    continue;
                };
                return Ok((peer_id, pivot, validated_headers));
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
) -> Result<BlockHeader, SyncError> {
    block_sync_state
        .process_incoming_headers(validated_headers.into_iter())
        .await?;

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
    Ok(pivot)
}

fn headers_form_contiguous_chain(headers: &[BlockHeader]) -> bool {
    headers
        .windows(2)
        .all(|w| w[1].number == w[0].number.saturating_add(1) && w[1].parent_hash == w[0].hash())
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
            return (next_number - 1 == target.number).then_some((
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

/// Fetch headers in a loop from `start_number` until the exact `target.hash()` at `target.number`
/// is reached, validating the initial parent link, every intervening parent hash, and exact
/// contiguous block numbers. Returns `Ok(None)` if peers cannot supply the complete valid chain.
async fn fetch_validated_header_range(
    peers: &mut PeerHandler,
    mut expected_parent: H256,
    mut next_number: u64,
    target: &BlockHeader,
) -> Result<Option<Vec<BlockHeader>>, SyncError> {
    if target.number < next_number {
        return Ok(None);
    }
    let target_hash = target.hash();
    let mut collected = Vec::new();
    let mut attempts = 0u64;
    while next_number <= target.number {
        let Some(batch) = peers
            .request_block_headers(next_number, target_hash)
            .await?
        else {
            attempts += 1;
            if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                return Ok(None);
            }
            continue;
        };
        let Some((retained, new_parent, new_next, reached)) =
            validate_header_batch_toward_target(batch, expected_parent, next_number, target)
        else {
            return Ok(None);
        };
        attempts = 0;
        collected.extend(retained);
        expected_parent = new_parent;
        next_number = new_next;
        if reached {
            return Ok(Some(collected));
        }
    }
    Ok((expected_parent == target_hash && next_number == target.number + 1).then_some(collected))
}

fn can_start_storage_download(single_pivot: bool, pivot: &BlockHeader) -> bool {
    single_pivot && !block_is_stale(pivot)
}

/// Maximum pivot age allowed when entering bulk storage download.
/// On Mainnet (`staleness_window() = 1536s`), proactively refreshing pivots aged `>= 420s`
/// ensures bulk storage starts on a fresh `< 60s` pivot well inside every peer's snapshot
/// retention window, avoiding immediate mass-stale cohort resets and extra pivot cycles.
const PROACTIVE_STORAGE_PIVOT_MAX_AGE_SECS: u64 = 420;

fn pivot_needs_proactive_storage_refresh(pivot_header: &BlockHeader, now: u64) -> bool {
    let half_window = staleness_window() / 2;
    let max_age = PROACTIVE_STORAGE_PIVOT_MAX_AGE_SECS.min(half_window);
    max_age > 0 && now.saturating_sub(pivot_header.timestamp) >= max_age
}

/// Short independent deadline for best-effort proactive pre-storage pivot discovery so a
/// sluggish or unadvanced consensus head can never stall bulk storage download or expire the
/// existing fresh pivot.
const PROACTIVE_PIVOT_REFRESH_TIMEOUT: Duration = Duration::from_secs(20);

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
) -> Result<bool, SyncError> {
    try_proactive_pre_storage_pivot_refresh_with_timeout(
        pivot_header,
        peers,
        block_sync_state,
        diagnostics,
        pending_storage_accounts,
        reused_storage_accounts,
        PROACTIVE_PIVOT_REFRESH_TIMEOUT,
    )
    .await
}

async fn try_proactive_pre_storage_pivot_refresh_with_timeout(
    pivot_header: &mut BlockHeader,
    peers: &mut PeerHandler,
    block_sync_state: &mut SnapBlockSyncState,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
    pending_storage_accounts: usize,
    reused_storage_accounts: u64,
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
    let candidate = tokio::time::timeout(
        timeout,
        fetch_pivot_update_candidate(
            pivot_header.number,
            pivot_header.timestamp,
            peers,
            block_sync_state,
            diagnostics,
            1,
        ),
    )
    .await;

    match candidate {
        Ok(Ok((peer_id, new_pivot, validated_headers))) => {
            *pivot_header = commit_pivot_update(
                peer_id,
                new_pivot,
                validated_headers,
                old_pivot,
                peers,
                block_sync_state,
                diagnostics,
            )
            .await?;
            Ok(true)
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

pub fn calculate_staleness_timestamp(timestamp: u64) -> u64 {
    timestamp + staleness_window()
}

/// How long a pivot stays servable: peers hold state for roughly `SNAP_LIMIT`
/// blocks, which is that many block times.
///
/// The staleness check and the figure reported in diagnostics have to come from
/// here and not be spelled out twice, or they drift apart the moment the block
/// time is not the mainnet 12s.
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
#[cfg(not(feature = "rocksdb"))]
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
                std::fs::remove_dir_all(&snap_dir).map_err(|e| {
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

/// Ingest and stream account leaves in key order with a single database open.
#[cfg(feature = "rocksdb")]
async fn insert_accounts(
    store: Store,
    account_state_snapshots_dir: &Path,
    datadir: &Path,
    cancel: &Arc<AtomicBool>,
    cycle_guard: tokio::sync::OwnedRwLockReadGuard<()>,
) -> Result<H256, SyncError> {
    use crate::utils::get_rocksdb_temp_accounts_dir;
    use ethrex_trie::trie_sorted::trie_from_sorted_accounts_wrap;

    let file_paths = async_fs::read_dir_paths(account_state_snapshots_dir).await?;
    let snap_dir = account_state_snapshots_dir.to_path_buf();
    let temp_dir = get_rocksdb_temp_accounts_dir(datadir);
    let db_path = temp_dir.clone();
    let cancel_inner = cancel.clone();
    // P1-1: Hold `cycle_guard` on the blocking thread all the way through `remove_dir_all` so
    // external cancellation can NEVER release the barrier while directory cleanup is still running.
    let root = tokio::task::spawn_blocking(move || -> Result<H256, SyncError> {
        let _cycle_guard = cycle_guard;
        if cancel_inner.load(Ordering::Acquire) {
            return Ok(*EMPTY_TRIE_HASH);
        }
        let mut db_options = rocksdb::Options::default();
        db_options.create_if_missing(true);
        let db = rocksdb::DB::open(&db_options, db_path)
            .map_err(|e| SyncError::AccountTempDBDirNotFound(e.to_string()))?;
        // Both directories live on the same filesystem. Move SSTs to avoid a copy.
        let mut ingest_opts = rocksdb::IngestExternalFileOptions::default();
        ingest_opts.set_move_files(true);
        db.ingest_external_file_opts(&ingest_opts, file_paths)
            .map_err(|err| SyncError::RocksDBError(err.into_string()))?;

        if cancel_inner.load(Ordering::Acquire) {
            return Ok(*EMPTY_TRIE_HASH);
        }

        let trie = store.open_direct_state_trie(*EMPTY_TRIE_HASH)?;
        let mut read_error = None;
        let mut entries = db
            .full_iterator(rocksdb::IteratorMode::Start)
            .map_while(|row| {
                if cancel_inner.load(Ordering::Relaxed) {
                    return None;
                }
                match row {
                    Ok((key, value)) => {
                        METRICS
                            .account_tries_inserted
                            .fetch_add(1, Ordering::Relaxed);
                        Some((H256::from_slice(&key), value.into_vec()))
                    }
                    Err(err) => {
                        read_error = Some(SyncError::RocksDBError(err.into_string()));
                        None
                    }
                }
            });
        let root = trie_from_sorted_accounts_wrap(trie.db(), &mut entries)
            .map_err(SyncError::TrieGenerationError)?;
        drop(entries);
        drop(db);
        if let Some(err) = read_error {
            return Err(err);
        }
        if !cancel_inner.load(Ordering::Acquire) {
            std::fs::remove_dir_all(&snap_dir).map_err(|e| {
                SyncError::Store(StoreError::Custom(format!(
                    "failed to remove account state snapshots dir: {e}"
                )))
            })?;
            std::fs::remove_dir_all(&temp_dir).map_err(|e| {
                SyncError::Store(StoreError::Custom(format!(
                    "failed to remove rocksdb temp accounts dir: {e}"
                )))
            })?;
        }
        Ok(root)
    })
    .await??;
    Ok(root)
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
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            snap_sync_with_history(
                &mut peers,
                &store,
                &mut state,
                context.blockchain,
                dir.path(),
                &diag,
                Some(pending),
            ),
        )
        .await
        .expect("history failure must wake the downloader");
        assert!(matches!(
            result,
            Err(SyncError::Snap(crate::snap::SnapError::ValidationError(_)))
        ));
        assert_eq!(
            store.get_latest_canonical_block_hash().await.unwrap(),
            original
        );
        assert!(state.block_hashes.is_empty());
        assert!(!dir.path().join("snap1_trie_scratch").exists());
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

        // Deliberately slow account-trie build (10s!) simulating a 30-min Mainnet RocksDB trie build.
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
            Duration::from_millis(50),
        )
        .await
        .expect("proactive refresh timeout on a fresh pivot must fall back cleanly");
        assert!(!refreshed);
        assert_eq!(pivot_header.number, 100);
    }
}
