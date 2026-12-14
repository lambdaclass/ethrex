//! Snap sync implementation
//!
//! This module contains the logic for snap synchronization mode where state is
//! fetched via snap p2p requests while blocks and receipts are fetched in parallel.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use ethrex_blockchain::Blockchain;
use ethrex_common::types::{AccountState, BlockHeader};
use ethrex_common::{
    H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
};
use ethrex_rlp::decode::RLPDecode;
#[cfg(not(feature = "rocksdb"))]
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    EngineType, Store,
    api::{BulkAccountIter, BulkSlotIter, FlatStateSlotOpener},
    error::StoreError,
};
use ethrex_trie::{Node, TrieIterator};
use rayon::iter::{ParallelBridge, ParallelIterator};
use tracing::{debug, error, info, warn};

use crate::metrics::{CurrentStepValue, METRICS};
use crate::peer_handler::PeerHandler;
use crate::peer_table::PeerTableServerProtocol as _;
use crate::rlpx::p2p::{Capability, SUPPORTED_ETH_CAPABILITIES};
use crate::snap::{
    async_fs,
    client::{download_account_ranges, stream_storage_ranges},
    constants::{
        ACCOUNT_RANGE_CHUNK_COUNT, MAX_HEADER_FETCH_ATTEMPTS,
        MAX_PENDING_ACCOUNTS_FOR_HEALING_FALLBACK, MAX_STORAGE_RANGE_REQUEST_ATTEMPTS,
        MIN_FULL_BLOCKS, MISSING_SLOTS_PERCENTAGE, PIVOT_DISTANCE, SECONDS_PER_BLOCK, SNAP_LIMIT,
    },
    telemetry::{SNAP_TELEMETRY, SnapTelemetrySnapshot},
};
use crate::sync::backfill::reconcile_frontier;
use crate::sync::bal_healing::advance_state_via_bals;
use crate::sync::code_collector::CodeHashCollector;
use crate::sync::healing::{heal_state_trie_wrap, heal_storage_trie};
use crate::sync::snap2::{
    DownloadCursor, FlatState, download_state, generate::reconstruct_and_verify_staged_pivot,
};
use crate::utils::{
    current_unix_time, get_account_state_snapshots_dir, get_account_storages_snapshots_dir,
    get_code_hashes_snapshots_dir,
};

use super::{AccountStorageRoots, SyncError};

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
        let mut reversed = Vec::new();
        let mut cursor = checkpoint;
        let mut expected_num: Option<u64> = None;
        while cursor != canonical_hash {
            let Some(header) = self.store.get_block_header_by_hash(cursor)? else {
                warn!(
                    checkpoint = %checkpoint,
                    missing = %cursor,
                    "Header download checkpoint chain is incomplete; restarting from canonical head"
                );
                self.block_hashes.clear();
                return Ok(canonical_hash);
            };
            if header.number <= canonical_num {
                warn!(
                    checkpoint = %checkpoint,
                    header_number = header.number,
                    canonical_num,
                    "Header download checkpoint does not link to canonical head; restarting from canonical head"
                );
                self.block_hashes.clear();
                return Ok(canonical_hash);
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
                self.block_hashes.clear();
                return Ok(canonical_hash);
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
            self.block_hashes.clear();
            return Ok(canonical_hash);
        }
        reversed.reverse();
        self.block_hashes = reversed;
        Ok(checkpoint)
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
    let mut state = SnapBlockSyncState::new(store.clone());
    let mut parent = store
        .get_canonical_block_hash(0)
        .await?
        .ok_or(SyncError::NoLatestCanonical)?;
    let mut next = 1;
    let target = head.hash();
    while next <= head.number {
        let _ = peers.peer_table.prune_table();
        let batch = peers
            .request_headers_at_height(next, target, head.number, SystemTime::now())
            .await?
            .ok_or(SyncError::NoBlockHeaders)?;
        let first = batch.first().ok_or(SyncError::NoBlockHeaders)?;
        let last = batch.last().ok_or(SyncError::NoBlockHeaders)?;
        if first.parent_hash != parent
            || first.number != next
            || last.number > head.number
            || last.number.checked_sub(next) != Some(batch.len() as u64 - 1)
        {
            return Err(SyncError::InvalidRangeReceived);
        }
        parent = last.hash();
        next = last
            .number
            .checked_add(1)
            .ok_or(SyncError::InvalidRangeReceived)?;
        // Save the same durable checkpoints as a sequential sync.
        state.process_incoming_headers(batch.into_iter()).await?;
        diagnostics
            .write()
            .await
            .phase_progress
            .insert("headers_downloaded".into(), next - 1);
    }
    if parent != target {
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

    if std::env::var("ETHREXDB_SNAP_OVERLAP").is_ok_and(|v| v == "1")
        && let Some(head) = probe.filter(|h| eligible_probe(h, sync_head))
        && store.is_inline_merkle_v2()
        && store.get_latest_block_number()? == 0
        && store.get_header_download_checkpoint().await?.is_none()
        && !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|v| !v.is_empty())
    {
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
                result = anchored_history(&mut history_peers, &store, &head, diagnostics) => {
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
                &store,
                &mut state,
                blockchain.clone(),
                datadir,
                diagnostics,
                Some(pending),
            )
        );
        history?;
        accounts?;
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

    let scratch_dir = datadir.join("snap1_trie_scratch");
    let mut scratch_store = if store.is_inline_merkle_v2() {
        cleanup_scratch_dir(&scratch_dir).await;
        #[cfg(feature = "rocksdb")]
        let s = Store::new(&scratch_dir, EngineType::RocksDB)?;
        #[cfg(not(feature = "rocksdb"))]
        let s = Store::new("", EngineType::InMemory)?;
        Some(s)
    } else {
        None
    };

    let sync_start = Instant::now();
    let telemetry_start = SNAP_TELEMETRY.snapshot();
    let sync_result = snap1_download_and_heal(
        peers,
        scratch_store.as_ref().unwrap_or(store),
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
    .await;

    if let Err(err) = sync_result {
        drop(scratch_store);
        cleanup_scratch_dir(&scratch_dir).await;
        return Err(err);
    }

    if let Some(trie_store) = scratch_store.take() {
        // Crash-atomic pivot installation ordering:
        // 1. Download and durably persist ALL bytecodes and the pivot block body BEFORE swapping
        //    live `ethrexdb.dat`, so a network or I/O failure never leaves EthrexDB at pivot P
        //    without code or body.
        // 2. Enforce bytecode completeness in release mode while streaming the healed trie into
        //    the staged v6 database, then publish under the durable pivot manifest (`.prev` kept).
        // 3. Commit RocksDB canonical mappings, `flushed_upto`, and earliest frontier, flush all
        //    CFs, finalize/remove the pivot manifest + `.prev`, and only then delete scratch dirs.
        if let Err(err) = prepare_pivot_dependencies(
            peers,
            store,
            &pivot_header,
            code_hash_collector,
            diagnostics,
        )
        .await
        {
            drop(trie_store);
            cleanup_scratch_dir(&scratch_dir).await;
            return Err(err);
        }

        diagnostics.write().await.current_phase = "ethrexdb_ingestion".to_string();
        let ingest_res = {
            let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
            ingest_healed_trie_to_inline_merkle_v2(store.clone(), trie_store, &pivot_header).await
        };
        if let Err(err) = ingest_res {
            cleanup_scratch_dir(&scratch_dir).await;
            return Err(err);
        }

        blockchain.clear_flat_state_cache();

        debug_assert!(validate_state_root(store.clone(), pivot_header.state_root).await);
        debug_assert!(validate_storage_root(store.clone(), pivot_header.state_root).await);
        debug!("Finished healing");

        let finalize_res = finalize_snap_sync_canonical(store, &pivot_header, datadir, true).await;
        cleanup_scratch_dir(&scratch_dir).await;
        if finalize_res.is_ok() {
            log_snap_sync_complete_telemetry("snap/1", &telemetry_start, sync_start.elapsed());
        }
        return finalize_res;
    }

    {
        let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
        store.generate_flatkeyvalue()?;
    }
    blockchain.clear_flat_state_cache();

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
    )
    .await?;

    log_snap_sync_complete_telemetry("snap/1", &telemetry_start, sync_start.elapsed());
    Ok(())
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

/// Fail-closed streaming leaf iterator over an `ethrex_trie::TrieIterator` yielding entries in
/// strictly ascending `H256` order while surfacing both decode errors and underlying `TrieError`s.
struct CheckedTrieLeafIter<T> {
    iter: TrieIterator,
    _marker: std::marker::PhantomData<T>,
}

impl<T: RLPDecode> CheckedTrieLeafIter<T> {
    fn new(iter: TrieIterator) -> Self {
        Self {
            iter,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<T: RLPDecode> Iterator for CheckedTrieLeafIter<T> {
    type Item = Result<(H256, T), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.iter.next() {
                Some((path, Node::Leaf(leaf))) => {
                    let raw = path.as_ref();
                    let key_nibbles = if raw.last() == Some(&16) {
                        &raw[..raw.len() - 1]
                    } else {
                        raw
                    };
                    if key_nibbles.len() != 64 {
                        return Some(Err(StoreError::Custom(format!(
                            "unexpected trie leaf nibble length: {}",
                            key_nibbles.len()
                        ))));
                    }
                    let bytes = path.to_bytes();
                    if bytes.len() != 32 {
                        return Some(Err(StoreError::Custom(format!(
                            "unexpected trie leaf path length: {}",
                            bytes.len()
                        ))));
                    }
                    return match T::decode(&leaf.value) {
                        Ok(val) => Some(Ok((H256::from_slice(&bytes), val))),
                        Err(e) => Some(Err(StoreError::RLPDecode(e))),
                    };
                }
                Some((path, Node::Branch(branch))) => {
                    if !branch.value.is_empty() {
                        let raw = path.as_ref();
                        let key_nibbles = if raw.last() == Some(&16) {
                            &raw[..raw.len() - 1]
                        } else {
                            raw
                        };
                        if key_nibbles.len() != 64 {
                            return Some(Err(StoreError::Custom(format!(
                                "unexpected trie branch nibble length: {}",
                                key_nibbles.len()
                            ))));
                        }
                        let bytes = path.to_bytes();
                        if bytes.len() != 32 {
                            return Some(Err(StoreError::Custom(format!(
                                "unexpected trie branch value path length: {}",
                                bytes.len()
                            ))));
                        }
                        return match T::decode(&branch.value) {
                            Ok(val) => Some(Ok((H256::from_slice(&bytes), val))),
                            Err(e) => Some(Err(StoreError::RLPDecode(e))),
                        };
                    }
                }
                Some((_, Node::Extension(_))) => {}
                None => {
                    if let Some(err) = self.iter.take_error() {
                        return Some(Err(StoreError::Trie(err)));
                    }
                    return None;
                }
            }
        }
    }
}

/// Stream a fully healed snap/1 state trie (and its storage tries) from `trie_store` directly into
/// `target_store`'s inline-Merkle v2 backend (`ethrexdb` Format v6) in strictly bounded RAM,
/// verifying the exact `pivot_header.state_root` and atomically activating on success.
async fn ingest_healed_trie_to_inline_merkle_v2(
    target_store: Store,
    trie_store: Store,
    pivot_header: &BlockHeader,
) -> Result<(), SyncError> {
    let pivot_number = pivot_header.number;
    let pivot_hash = pivot_header.hash();
    let pivot_state_root = pivot_header.state_root;

    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        struct HealedTrieSlotOpener {
            trie_store: Store,
            state_root: H256,
            last_account: RefCell<Option<(H256, H256)>>,
        }

        impl FlatStateSlotOpener for HealedTrieSlotOpener {
            fn open_slots<'a>(
                &'a self,
                account_hash: H256,
            ) -> Result<BulkSlotIter<'a>, StoreError> {
                let storage_root = if let Some((cached_acct, cached_root)) =
                    *self.last_account.borrow()
                    && cached_acct == account_hash
                {
                    cached_root
                } else {
                    let state_trie = self.trie_store.open_locked_state_trie(self.state_root)?;
                    let Some(encoded) = state_trie.get(account_hash.as_bytes())? else {
                        return Ok(Box::new(std::iter::empty()));
                    };
                    AccountState::decode(&encoded)?.storage_root
                };
                if storage_root == *EMPTY_TRIE_HASH {
                    return Ok(Box::new(std::iter::empty()));
                }
                let storage_trie = self.trie_store.open_locked_storage_trie(
                    account_hash,
                    self.state_root,
                    storage_root,
                )?;
                Ok(Box::new(CheckedTrieLeafIter::<U256>::new(
                    storage_trie.into_iter(),
                )))
            }
        }

        let opener = HealedTrieSlotOpener {
            trie_store: trie_store.clone(),
            state_root: pivot_state_root,
            last_account: RefCell::new(None),
        };
        let state_trie = trie_store.open_locked_state_trie(pivot_state_root)?;
        let accounts: BulkAccountIter<'_> = Box::new(
            CheckedTrieLeafIter::<AccountState>::new(state_trie.into_iter()).map(|res| {
                let (acct_hash, account) = res?;
                // Release-mode bytecode completeness enforcement BEFORE activating `ethrexdb.dat`.
                if account.code_hash != *EMPTY_KECCAK_HASH
                    && !target_store.has_account_code(account.code_hash)?
                {
                    return Err(StoreError::Custom(format!(
                        "missing bytecode {:x} for account {:x} before pivot activation",
                        account.code_hash, acct_hash
                    )));
                }
                *opener.last_account.borrow_mut() = Some((acct_hash, account.storage_root));
                Ok((acct_hash, account))
            }),
        );

        let computed = match target_store.bulk_load_inline_merkle_v2_staged_pivot(
            pivot_number,
            pivot_hash,
            Some(pivot_state_root),
            true,
            accounts,
            &opener,
        ) {
            Ok(root) => root,
            Err(StoreError::StateRootMismatch(roots)) => {
                return Err(SyncError::StateRootMismatch(roots.0, roots.1));
            }
            Err(err) => return Err(SyncError::Store(err)),
        };
        if computed != pivot_state_root {
            return Err(SyncError::StateRootMismatch(pivot_state_root, computed));
        }
        info!(
            block = pivot_number,
            root = %computed,
            "snap/1 healed state atomically ingested into ethrexdb Format v6"
        );
        Ok(())
    })
    .await?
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
        let build_accounts = async {
            let _rebuild_timer = SNAP_TELEMETRY.time_rebuild();
            let root =
                insert_accounts(state_store.clone(), account_state_snapshots_dir, datadir).await?;
            *METRICS.account_tries_insert_end_time.lock().await = Some(SystemTime::now());
            Ok::<_, SyncError>(root)
        };

        // On one fresh pivot every served storage root is already authenticated
        // by its account proof. Storage writes use a separate trie and need no
        // account reads. A mixed snapshot must be healed before using its roots.
        let overlap = can_start_storage_download(single_pivot, pivot_header);
        let mut state_leafs_healed = 0_u64;
        let mut storage_range_request_attempts = 0_u64;
        let computed_state_root = if overlap {
            diagnostics.write().await.current_phase = "storage_ranges".to_string();
            *METRICS.storage_tries_download_start_time.lock().await = Some(SystemTime::now());
            // Bytecodes are content addressed. Share the peer table and its
            // request permits with the storage stream, then drain all writers
            // before healing, changing pivot, or propagating an error.
            *METRICS.bytecode_download_start_time.lock().await = Some(SystemTime::now());
            let mut code_peers = peers.clone();
            let (root, storage, codes) = tokio::join!(
                build_accounts,
                stream_storage_ranges(peers, &mut storage_accounts, pivot_header, state_store),
                code_hash_collector.download_pending(&mut code_peers, code_store)
            );
            storage?;
            codes?;
            storage_range_request_attempts += 1;
            root?
        } else {
            let root = build_accounts.await?;
            diagnostics.write().await.current_phase = "storage_ranges".to_string();
            *METRICS.storage_tries_download_start_time.lock().await = Some(SystemTime::now());
            root
        };

        debug!("Original state root: {state_root:?}");
        debug!("Computed state root after request_account_ranges: {computed_state_root:?}");

        let needs_healing = !overlap || computed_state_root != pivot_header.state_root;
        while needs_healing
            || block_is_stale(pivot_header)
            || !storage_accounts.accounts_with_storage_root.is_empty()
        {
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
                heal_state_trie_wrap(
                    pivot_header.state_root,
                    state_store.clone(),
                    peers,
                    calculate_staleness_timestamp(pivot_header.timestamp),
                    &mut state_leafs_healed,
                    &mut storage_accounts,
                    code_hash_collector,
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
                stream_storage_ranges(peers, &mut storage_accounts, pivot_header, state_store)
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
            heal_state_trie_wrap(
                pivot_header.state_root,
                state_store.clone(),
                peers,
                calculate_staleness_timestamp(pivot_header.timestamp),
                &mut global_state_leafs_healed,
                &mut storage_accounts,
                code_hash_collector,
            )
            .await?
        };
        if !healing_done {
            continue;
        }
        healing_done = {
            let _heal_timer = SNAP_TELEMETRY.time_healing();
            heal_storage_trie(
                pivot_header.state_root,
                &storage_accounts,
                peers,
                state_store.clone(),
                HashMap::new(),
                calculate_staleness_timestamp(pivot_header.timestamp),
                &mut global_storage_leafs_healed,
            )
            .await?
        };
        if healing_done {
            // The state now matches this pivot in full, so it can anchor the next replay.
            completed_pivot = Some(pivot_header.clone());
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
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
        finalize_snap_sync_canonical(store, &pivot_header, datadir, true).await?;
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

/// Build validated `(block_number, block_hash)` canonical mappings by walking backward from
/// `pivot_header` through stored parent links until reaching an already-canonical ancestor.
async fn build_validated_canonical_mappings(
    store: &Store,
    pivot_header: &BlockHeader,
) -> Result<Vec<(u64, H256)>, SyncError> {
    let mut mappings = Vec::new();
    let mut cursor_hash = pivot_header.hash();
    let mut expected_number = pivot_header.number;
    loop {
        if store.get_canonical_block_hash(expected_number).await? == Some(cursor_hash) {
            break;
        }
        let header = if cursor_hash == pivot_header.hash() {
            pivot_header.clone()
        } else {
            store
                .get_block_header_by_hash(cursor_hash)?
                .ok_or(SyncError::CorruptDB)?
        };
        if header.number != expected_number {
            return Err(SyncError::CorruptDB);
        }
        mappings.push((header.number, cursor_hash));
        if header.number == 0 {
            break;
        }
        expected_number -= 1;
        cursor_hash = header.parent_hash;
    }
    Ok(mappings)
}

/// Commit canonical mappings, durable `flushed_upto`, earliest block frontier, and finalize any
/// pending EthrexDB pivot-installation manifest.
async fn finalize_snap_sync_canonical(
    store: &Store,
    pivot_header: &BlockHeader,
    datadir: &Path,
    complete_v2_manifest: bool,
) -> Result<(), SyncError> {
    let numbers_and_hashes = build_validated_canonical_mappings(store, pivot_header).await?;
    // Advance durable body-flush marker before publishing canonical head: a crash before FCU
    // keeps `latest = 0` (`min(P, 0) = 0`), while once FCU commits `min(P, P) = P` so restart
    // never rewinds a synced node back to genesis.
    store.advance_flushed_upto(pivot_header.number)?;

    store
        .forkchoice_update(
            numbers_and_hashes,
            pivot_header.number,
            pivot_header.hash(),
            None,
            None,
        )
        .await?;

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
    _block_sync_state: &SnapBlockSyncState,
    pivot_header: &BlockHeader,
    code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    prepare_pivot_dependencies(peers, store, pivot_header, code_hash_collector, diagnostics)
        .await?;
    debug_assert!(validate_bytecodes(store.clone(), pivot_header.state_root));
    finalize_snap_sync_canonical(store, pivot_header, datadir, false).await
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
        let current_state_root: Result<H256, SyncError> =
            tokio::task::spawn_blocking(move || -> Result<H256, SyncError> {
                let mut trie = store_clone.open_direct_state_trie(computed_state_root)?;

                for (account_hash, account) in account_states_snapshot {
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

/// Ingest and stream account leaves in key order with a single database open.
#[cfg(feature = "rocksdb")]
async fn insert_accounts(
    store: Store,
    account_state_snapshots_dir: &Path,
    datadir: &Path,
) -> Result<H256, SyncError> {
    use crate::utils::get_rocksdb_temp_accounts_dir;
    use ethrex_trie::trie_sorted::trie_from_sorted_accounts_wrap;

    let file_paths = async_fs::read_dir_paths(account_state_snapshots_dir).await?;
    let temp_dir = get_rocksdb_temp_accounts_dir(datadir);
    let db_path = temp_dir.clone();
    let root = tokio::task::spawn_blocking(move || -> Result<H256, SyncError> {
        let mut db_options = rocksdb::Options::default();
        db_options.create_if_missing(true);
        let db = rocksdb::DB::open(&db_options, db_path)
            .map_err(|e| SyncError::AccountTempDBDirNotFound(e.to_string()))?;
        // Both directories live on the same filesystem. Move SSTs to avoid a copy.
        let mut ingest_opts = rocksdb::IngestExternalFileOptions::default();
        ingest_opts.set_move_files(true);
        db.ingest_external_file_opts(&ingest_opts, file_paths)
            .map_err(|err| SyncError::RocksDBError(err.into_string()))?;

        let trie = store.open_direct_state_trie(*EMPTY_TRIE_HASH)?;
        let mut read_error = None;
        let mut entries =
            db.full_iterator(rocksdb::IteratorMode::Start)
                .map_while(|row| match row {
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
                });
        let root = trie_from_sorted_accounts_wrap(trie.db(), &mut entries)
            .map_err(SyncError::TrieGenerationError)?;
        if let Some(err) = read_error {
            return Err(err);
        }
        Ok(root)
    })
    .await??;
    async_fs::remove_dir_all(account_state_snapshots_dir).await?;
    async_fs::remove_dir_all(&temp_dir).await?;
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
}
