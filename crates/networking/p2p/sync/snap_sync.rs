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
use ethrex_common::types::{AccountState, BlockHeader, Code};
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
use crate::peer_handler::PeerHandler;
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

    /// Obtain the current head from where to start or resume block sync, reconstructing any
    /// previously downloaded non-canonical header suffix back into `self.block_hashes` so
    /// checkpoint resume never leaves a canonicalization gap or an empty hash list.
    pub async fn get_current_head(&mut self) -> Result<H256, SyncError> {
        self.block_hashes.clear();
        if let Some(head) = self.store.get_header_download_checkpoint().await? {
            let mut suffix_rev = Vec::new();
            let mut cursor = head;
            let mut complete = false;
            loop {
                if self.store.is_canonical_sync(cursor)? {
                    complete = true;
                    break;
                }
                let Some(header) = self.store.get_block_header_by_hash(cursor)? else {
                    break;
                };
                if self.store.get_canonical_block_hash_sync(header.number)? == Some(cursor) {
                    complete = true;
                    break;
                }
                suffix_rev.push(cursor);
                if header.number == 0 {
                    break;
                }
                cursor = header.parent_hash;
            }
            if complete && !suffix_rev.is_empty() {
                suffix_rev.reverse();
                self.block_hashes = suffix_rev;
                return Ok(head);
            }
            if complete && self.store.get_block_number(head).await?.is_some() {
                return Ok(head);
            }
            warn!(
                checkpoint = %head,
                "Header download checkpoint is incomplete or missing stored ancestry; restarting header download from the canonical head"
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

/// Performs snap sync cycle - fetches state via snap protocol while downloading blocks in parallel
#[allow(clippy::too_many_arguments)]
pub async fn sync_cycle_snap(
    peers: &mut PeerHandler,
    blockchain: Arc<Blockchain>,
    snap_enabled: &std::sync::atomic::AtomicBool,
    cancel_token: tokio_util::sync::CancellationToken,
    sync_head: H256,
    expected_canonical_epoch: Option<u64>,
    state_recovery: bool,
    committed_by_sync: &mut Option<u64>,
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

    // Request all block headers between the current head and the sync head
    // We will begin from the current head so that we download the earliest state first
    // This step is not parallelized
    let mut block_sync_state = SnapBlockSyncState::new(store.clone());
    // Check if we have some blocks downloaded from a previous sync attempt
    // This applies only to snap sync—full sync always starts fetching headers
    // from the canonical block, which updates as new block headers are fetched.
    let mut current_head = block_sync_state.get_current_head().await?;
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

    const MAX_HEADER_REWINDS: u32 = 256;
    let mut attempts = 0;
    let mut rewinds = 0u32;

    if current_head == sync_head {
        if block_sync_state.block_hashes.is_empty() {
            block_sync_state.block_hashes.push(sync_head);
        }
    } else {
        loop {
            if cancel_token.is_cancelled() {
                return Err(SyncError::Cancelled);
            }
            // Prune dead/unresponsive peers periodically to allow replacements to be promoted
            let _ = peers.peer_table.prune_table();

            debug!("Requesting Block Headers from {current_head}");

            let fetched = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                res = peers.request_block_headers(current_head_number, sync_head) => res?,
            };
            let Some(mut block_headers) = fetched else {
                if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                    warn!(
                        "Sync failed to find target block header after {attempts} attempts, aborting to wait for a newer sync head"
                    );
                    return Err(SyncError::WaitingForNewerHead);
                }
                attempts += 1;
                debug!(
                    "Failed to fetch headers for sync head (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}), retrying in 2s"
                );
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            };
            debug!("Sync Log 1: In snap sync");
            debug!(
                "Sync Log 2: State block hashes len {}",
                block_sync_state.block_hashes.len()
            );

            let (first_block_hash, first_block_number, first_block_parent_hash) =
                match block_headers.first() {
                    Some(header) => (header.hash(), header.number, header.parent_hash),
                    None => {
                        if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                            warn!(
                                "Sync failed to receive non-empty headers after {attempts} attempts, aborting to wait for a newer sync head"
                            );
                            return Err(SyncError::WaitingForNewerHead);
                        }
                        attempts += 1;
                        tokio::select! {
                            biased;
                            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        }
                        continue;
                    }
                };
            let contiguous = block_headers.windows(2).all(|w| {
                w[1].parent_hash == w[0].hash() && w[1].number == w[0].number.saturating_add(1)
            });
            if !contiguous {
                if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                    warn!(
                        "Sync received repeated non-contiguous header batches after {attempts} attempts, aborting to wait for a newer sync head"
                    );
                    return Err(SyncError::WaitingForNewerHead);
                }
                attempts += 1;
                warn!(
                    "Received non-contiguous header batch during snap sync (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}); retrying"
                );
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }
            if first_block_hash != current_head || first_block_number != current_head_number {
                // Peer returned a header on a different fork at `current_head_number` (e.g. a
                // reorg invalidated a resumed checkpoint). Rewind along our stored ancestry until
                // we reach the common ancestor instead of splicing disconnected forks together,
                // while bounding total rewinds per cycle so forward/rewind oscillation cannot
                // keep the worker stuck on a stale target indefinitely.
                if let Some(local_hdr) = store.get_block_header_by_hash(current_head)?
                    && local_hdr.number > 0
                {
                    if rewinds >= MAX_HEADER_REWINDS {
                        warn!(
                            rewinds,
                            "Snap sync header loop exceeded rewind budget; waiting for a newer sync head"
                        );
                        return Err(SyncError::WaitingForNewerHead);
                    }
                    rewinds += 1;
                    warn!(
                        expected = %current_head,
                        received = %first_block_hash,
                        number = current_head_number,
                        rewinds,
                        "Header batch diverged from current snap sync head; rewinding to parent"
                    );
                    if block_sync_state.block_hashes.last() == Some(&current_head) {
                        block_sync_state.block_hashes.pop();
                    }
                    current_head = local_hdr.parent_hash;
                    current_head_number = local_hdr.number - 1;
                    store.set_header_download_checkpoint(current_head).await?;
                    continue;
                }
                if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                    warn!(
                        expected = %current_head,
                        received = %first_block_hash,
                        "Header batch did not match current snap sync head after {attempts} attempts, aborting to wait for a newer sync head"
                    );
                    return Err(SyncError::WaitingForNewerHead);
                }
                attempts += 1;
                warn!(
                    expected = %current_head,
                    received = %first_block_hash,
                    "Header batch did not match current snap sync head (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}); retrying"
                );
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }
            let (mut last_block_hash, mut last_block_number) = match block_headers.last() {
                Some(header) => (header.hash(), header.number),
                None => continue,
            };
            // TODO(#2126): This is just a temporary solution to avoid a bug where the sync would get stuck
            // on a loop when the target head is not found, i.e. on a reorg with a side-chain.
            if first_block_hash == last_block_hash
                && first_block_hash == current_head
                && current_head != sync_head
            {
                if first_block_number > 0 {
                    if rewinds >= MAX_HEADER_REWINDS {
                        warn!(
                            rewinds,
                            "Snap sync header loop exceeded rewind budget on singleton responses; waiting for a newer sync head"
                        );
                        return Err(SyncError::WaitingForNewerHead);
                    }
                    rewinds += 1;
                    // There is no path to the sync head; walk back until a common ancestor.
                    warn!(
                        rewinds,
                        "Sync failed to find target block header, going back to the previous parent"
                    );
                    if block_sync_state.block_hashes.last() == Some(&current_head) {
                        block_sync_state.block_hashes.pop();
                    }
                    current_head = first_block_parent_hash;
                    current_head_number = first_block_number - 1;
                    store.set_header_download_checkpoint(current_head).await?;
                    continue;
                }
                if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                    warn!(
                        "Sync only received genesis header for non-genesis sync_head after {attempts} attempts, aborting to wait for a newer sync head"
                    );
                    return Err(SyncError::WaitingForNewerHead);
                }
                attempts += 1;
                warn!(
                    "Sync only received genesis header for non-genesis sync_head (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}); retrying"
                );
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                continue;
            }

            // Valid forward header batch received: reset consecutive failure counter.
            attempts = 0;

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

            if let Some(last) = block_headers.last() {
                last_block_hash = last.hash();
                last_block_number = last.number;
            }

            // Update current fetch head
            current_head = last_block_hash;
            current_head_number = last_block_number;

            // If the sync head is not 0 and our local head actually has usable state on disk, we
            // can hand off to FullSync. Never bounce back to FullSync during missing-state recovery
            // (`state_recovery == true`) or when the local canonical head has no state on disk.
            let local_head_number = store.get_latest_block_number()?;
            let local_head_has_state = store
                .get_block_header(local_head_number)?
                .is_some_and(|hdr| store.has_state_root(hdr.state_root).unwrap_or(false));
            let head_found =
                !state_recovery && sync_head_found && local_head_number > 0 && local_head_has_state;
            // Or the head is very close to 0. A pre-check in `sync.rs::sync_cycle`
            // also gates on `< MIN_FULL_BLOCKS`; keep both — this one stays as a
            // safety net for callers that enter `sync_cycle_snap` directly.
            let head_close_to_0 =
                !state_recovery && last_block_number < *MIN_FULL_BLOCKS && local_head_has_state;

            if head_found || head_close_to_0 {
                // Too few blocks for a snap sync, switching to full sync
                info!("Sync head is found, switching to FullSync");
                snap_enabled.store(false, Ordering::Relaxed);
                blockchain.set_state_sync_needs_trie_nodes(false);
                // Clear any snap header checkpoint written by earlier batches in this loop so
                // `SyncManager` does not spin retrying snap sync after FullSync completes.
                store.clear_snap_state().await?;
                return super::full::sync_cycle_full(
                    peers,
                    blockchain,
                    cancel_token,
                    sync_head,
                    expected_canonical_epoch,
                    committed_by_sync,
                    store.clone(),
                    diagnostics,
                )
                .await;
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
        if block_sync_state.block_hashes.is_empty() && current_head == sync_head {
            block_sync_state.block_hashes.push(sync_head);
        }
    }

    if cancel_token.is_cancelled() {
        return Err(SyncError::Cancelled);
    }

    let pivot_committed = snap_sync(
        peers,
        &store,
        &mut block_sync_state,
        blockchain.clone(),
        expected_canonical_epoch,
        &cancel_token,
        committed_by_sync,
        datadir,
        diagnostics,
    )
    .await?;

    store.clear_snap_state().await?;
    if pivot_committed {
        snap_enabled.store(false, Ordering::Relaxed);
        // The state sync is over and asks for no more trie nodes, so new connections
        // can be offered snap/2 again.
        blockchain.set_state_sync_needs_trie_nodes(false);
    }

    Ok(())
}

/// Main snap sync logic - downloads state via snap protocol.
///
/// Returns `Ok(true)` if the snap pivot was durably committed as canonical head, or `Ok(false)`
/// if an intervening Engine forkchoice update superseded `expected_canonical_epoch`.
#[allow(clippy::too_many_arguments)]
pub async fn snap_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    blockchain: Arc<Blockchain>,
    expected_canonical_epoch: Option<u64>,
    cancel_token: &tokio_util::sync::CancellationToken,
    committed_by_sync: &mut Option<u64>,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<bool, SyncError> {
    if cancel_token.is_cancelled() {
        return Err(SyncError::Cancelled);
    }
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
        pivot_header = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
            res = update_pivot(
                pivot_header.number,
                pivot_header.timestamp,
                peers,
                block_sync_state,
                diagnostics,
            ) => res?,
        };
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
    let has_snap2 = if pivot_header.block_access_list_hash.is_some() {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
            res = wait_for_snap2_peer(peers) => res,
        }
    } else {
        false
    };
    if has_snap2 {
        return snap2_sync(
            peers,
            store,
            block_sync_state,
            blockchain,
            pivot_header,
            code_hash_collector,
            expected_canonical_epoch,
            cancel_token,
            committed_by_sync,
            datadir,
            diagnostics,
        )
        .await;
    }

    let mut storage_accounts = AccountStorageRoots::default();
    let mut replacement_guard: Option<ethrex_storage::SnapStateReplacementGuard> = None;
    if !std::env::var("SKIP_START_SNAP_SYNC").is_ok_and(|var| !var.is_empty()) {
        // We start by downloading all of the leafs of the trie of accounts
        // The function request_account_range writes the leafs into files in
        // account_state_snapshots_dir

        diagnostics.write().await.current_phase = "account_ranges".to_string();
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
            res = request_account_range(
                peers,
                H256::zero(),
                H256::repeat_byte(0xff),
                account_state_snapshots_dir.as_ref(),
                &mut pivot_header,
                block_sync_state,
                diagnostics,
            ) => res?,
        };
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
        // Acquire exclusive snap state-replacement ownership (pausing background trie commits,
        // blocking competing FCUs, and arming atomic `SNAP_STATE_TRIE_MUTATED_KEY` recording on
        // non-empty snap trie writes) BEFORE writing any snap trie nodes to disk.
        let cancel_for_replace = cancel_token.clone();
        let Some(guard) = store
            .begin_snap_state_replacement(expected_canonical_epoch, move || {
                !cancel_for_replace.is_cancelled()
            })
            .await?
        else {
            if cancel_token.is_cancelled() {
                return Err(SyncError::Cancelled);
            }
            return Ok(false);
        };
        replacement_guard = Some(guard);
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
            if cancel_token.is_cancelled() {
                return Err(SyncError::Cancelled);
            }
            while block_is_stale(&pivot_header) {
                pivot_header = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                    res = update_pivot(
                        pivot_header.number,
                        pivot_header.timestamp,
                        peers,
                        block_sync_state,
                        diagnostics,
                    ) => res?,
                };
            }
            // heal_state_trie_wrap returns false if we ran out of time before fully healing the trie
            // We just need to update the pivot and start again
            let healed = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                res = heal_state_trie_wrap(
                    pivot_header.state_root,
                    store.clone(),
                    peers,
                    calculate_staleness_timestamp(pivot_header.timestamp),
                    &mut state_leafs_healed,
                    &mut storage_accounts,
                    &mut code_hash_collector,
                ) => res?,
            };
            if !healed {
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
                chunk_index = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                    res = request_storage_ranges(
                        peers,
                        &mut storage_accounts,
                        account_storages_snapshots_dir.as_ref(),
                        chunk_index,
                        &mut pivot_header,
                        store.clone(),
                    ) => res?,
                };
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

    let replacement_guard = match replacement_guard {
        Some(guard) => guard,
        None => {
            let cancel_for_replace = cancel_token.clone();
            let Some(guard) = store
                .begin_snap_state_replacement(expected_canonical_epoch, move || {
                    !cancel_for_replace.is_cancelled()
                })
                .await?
            else {
                if cancel_token.is_cancelled() {
                    return Err(SyncError::Cancelled);
                }
                return Ok(false);
            };
            guard
        }
    };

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
        if cancel_token.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        // This if is an edge case for the skip snap sync scenario
        if block_is_stale(&pivot_header) {
            pivot_header = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                res = update_pivot(
                    pivot_header.number,
                    pivot_header.timestamp,
                    peers,
                    block_sync_state,
                    diagnostics,
                ) => res?,
            };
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
            let bal_res = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                res = advance_state_via_bals(store, peers, base, pivot_header.hash(), diagnostics) => res,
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

        healing_done = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
            res = heal_state_trie_wrap(
                pivot_header.state_root,
                store.clone(),
                peers,
                calculate_staleness_timestamp(pivot_header.timestamp),
                &mut global_state_leafs_healed,
                &mut storage_accounts,
                &mut code_hash_collector,
            ) => res?,
        };
        if !healing_done {
            continue;
        }
        healing_done = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
            res = heal_storage_trie(
                pivot_header.state_root,
                &storage_accounts,
                peers,
                store.clone(),
                HashMap::new(),
                calculate_staleness_timestamp(pivot_header.timestamp),
                &mut global_storage_leafs_healed,
            ) => res?,
        };
        if healing_done {
            // The state now matches this pivot in full, so it can anchor the next replay.
            completed_pivot = Some(pivot_header.clone());
        }
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());

    store.generate_flatkeyvalue()?;

    debug_assert!(validate_state_root(store.clone(), pivot_header.state_root).await);
    debug_assert!(validate_storage_root(store.clone(), pivot_header.state_root).await);

    debug!("Finished healing");

    finish_snap_sync(
        peers,
        store,
        block_sync_state,
        &pivot_header,
        code_hash_collector,
        replacement_guard,
        expected_canonical_epoch,
        cancel_token,
        committed_by_sync,
        datadir,
        diagnostics,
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
    expected_canonical_epoch: Option<u64>,
    cancel_token: &tokio_util::sync::CancellationToken,
    committed_by_sync: &mut Option<u64>,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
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

    let download_res = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => Err(SyncError::Cancelled),
        res = download_state(
            peers,
            store,
            &flat,
            &mut cursor,
            pivot_header,
            block_sync_state,
            &mut code_hash_collector,
            datadir,
            diagnostics,
        ) => res,
    };
    let pivot_header = match download_res {
        Ok(pivot_header) => pivot_header,
        Err(err) => return Err(discard_partial_state(flat, datadir, err).await),
    };

    // Acquire exclusive snap state-replacement ownership BEFORE `reconstruct_and_verify` writes
    // the new state trie into `store`.
    let cancel_for_replace = cancel_token.clone();
    let replacement_guard = match store
        .begin_snap_state_replacement(expected_canonical_epoch, move || {
            !cancel_for_replace.is_cancelled()
        })
        .await
    {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            let _ = flat.destroy().await;
            if cancel_token.is_cancelled() {
                return Err(SyncError::Cancelled);
            }
            return Ok(false);
        }
        Err(err) => return Err(discard_partial_state(flat, datadir, err.into()).await),
    };

    diagnostics.write().await.current_phase = "snap2_reconstruction".to_string();
    *METRICS.heal_start_time.lock().await = Some(SystemTime::now());
    if let Err(err) = reconstruct_and_verify(store, &flat, &pivot_header).await {
        return Err(discard_partial_state(flat, datadir, err).await);
    }
    *METRICS.heal_end_time.lock().await = Some(SystemTime::now());
    diagnostics.write().await.snap2_reconstructed_block = Some(pivot_header.number);

    flat.destroy().await?;
    store.generate_flatkeyvalue()?;

    finish_snap_sync(
        peers,
        store,
        block_sync_state,
        &pivot_header,
        code_hash_collector,
        replacement_guard,
        expected_canonical_epoch,
        cancel_token,
        committed_by_sync,
        datadir,
        diagnostics,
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
    replacement_guard: ethrex_storage::SnapStateReplacementGuard,
    expected_canonical_epoch: Option<u64>,
    cancel_token: &tokio_util::sync::CancellationToken,
    committed_by_sync: &mut Option<u64>,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<bool, SyncError> {
    if cancel_token.is_cancelled() {
        return Err(SyncError::Cancelled);
    }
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
                    let bytecodes = tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
                        res = request_bytecodes(peers, &code_hashes_to_download) => res?,
                    }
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
        let bytecodes = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
            res = request_bytecodes(peers, &code_hashes_to_download) => res?,
        }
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

    store_block_bodies(
        vec![pivot_header.clone()],
        peers.clone(),
        store.clone(),
        cancel_token,
    )
    .await?;

    if cancel_token.is_cancelled() {
        return Err(SyncError::Cancelled);
    }

    let block = store
        .get_block_by_hash(pivot_header.hash())
        .await?
        .ok_or(SyncError::CorruptDB)?;

    store.add_block(block).await?;

    let numbers_and_hashes = block_sync_state
        .block_hashes
        .iter()
        .rev()
        .enumerate()
        .map(|(i, hash)| (pivot_header.number - i as u64, *hash))
        .collect::<Vec<_>>();

    // Snap sync replaced the disk state trie directly outside `commit_to_disk_inner`.
    // Atomically verify cancellation and `expected_canonical_epoch` under `fcu_lock`, clear
    // obsolete pre-snap deep-reorg marker/history, advance `flushed_upto` to at least the pivot,
    // commit the canonical chain up to the pivot, and refresh the in-memory trie cache. Capture
    // the durable epoch inside `on_committed` so even a post-commit error preserves sync's
    // durable epoch advance.
    let cancel_for_commit = cancel_token.clone();
    let durable_epoch = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let durable_epoch_hook = Arc::clone(&durable_epoch);
    let commit_res = store
        .commit_snap_pivot_forkchoice(
            replacement_guard,
            expected_canonical_epoch,
            numbers_and_hashes,
            pivot_header.number,
            pivot_header.hash(),
            move || !cancel_for_commit.is_cancelled(),
            move |epoch| {
                durable_epoch_hook.store(epoch, Ordering::Release);
            },
        )
        .await;
    let recorded_epoch = durable_epoch.load(Ordering::Acquire);
    if recorded_epoch != u64::MAX {
        *committed_by_sync = Some(recorded_epoch);
    }
    let Some(_) = commit_res? else {
        if cancel_token.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        info!(
            pivot = pivot_header.number,
            "Canonical forkchoice advanced during snap sync; skipping superseded pivot commit"
        );
        return Ok(false);
    };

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
    Ok(true)
}

/// Fetches all block bodies for the given block headers via p2p and stores them
async fn store_block_bodies(
    mut block_headers: Vec<BlockHeader>,
    mut peers: PeerHandler,
    store: Store,
    cancel_token: &tokio_util::sync::CancellationToken,
) -> Result<(), SyncError> {
    loop {
        if cancel_token.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        debug!("Requesting Block Bodies ");
        let fetched = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(SyncError::Cancelled),
            res = peers.request_block_bodies(&block_headers) => res?,
        };
        if let Some(block_bodies) = fetched {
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

        // Read `fcu_head` AFTER any rotation/no-peer sleep and right before sending the header
        // request so a forkchoice update during backoff immediately supersedes the old branch.
        let fcu_head = *peers.latest_fcu_head.lock().await;
        if rotation_count == 0 && excluded_peers.is_empty() {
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
        }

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
                // The candidate pivot does not advance past the stale current pivot (e.g. the CL
                // is still catching up); keep looking instead of returning the same stale pivot.
                debug!(
                    "update_pivot: candidate pivot {} is not ahead of current pivot {block_number}",
                    pivot.number
                );
                excluded_peers.push(peer_id);
            }
            Ok(Some(pivot)) => {
                // Fetch and validate the contiguous header chain from the current pivot to the
                // new pivot BEFORE accepting the update so a reorg or partial peer response never
                // splices disconnected hashes into `block_sync_state.block_hashes`. Because
                // `request_block_headers` queries the general peer pool rather than `peer_id`
                // directly, never penalize `peer_id`'s score if the connecting-header fetch fails.
                let Some(block_headers) = peers
                    .request_block_headers(block_number + 1, pivot.hash())
                    .await?
                else {
                    debug!(
                        "update_pivot: failed to fetch connecting headers to new pivot {} from peer pool; trying next peer",
                        pivot.number
                    );
                    excluded_peers.push(peer_id);
                    continue;
                };
                let old_pivot_hash = block_sync_state.block_hashes.last().copied();
                let links_old_pivot = block_headers.first().is_some_and(|first| {
                    first.number == block_number + 1
                        && old_pivot_hash.is_none_or(|old_h| first.parent_hash == old_h)
                });
                let contiguous = block_headers.windows(2).all(|w| {
                    w[1].parent_hash == w[0].hash() && w[1].number == w[0].number.saturating_add(1)
                });
                let reaches_new_pivot = block_headers
                    .last()
                    .is_some_and(|last| last.number == pivot.number && last.hash() == pivot.hash());
                if !links_old_pivot || !contiguous || !reaches_new_pivot {
                    warn!(
                        old_pivot = block_number,
                        new_pivot = pivot.number,
                        links_old_pivot,
                        contiguous,
                        reaches_new_pivot,
                        "update_pivot: connecting header batch did not form a contiguous chain from old pivot to new pivot; trying next peer"
                    );
                    excluded_peers.push(peer_id);
                    continue;
                }
                block_sync_state
                    .process_incoming_headers(block_headers.into_iter())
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
        let mut state = SnapBlockSyncState::new(store.clone());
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
        let mut state = SnapBlockSyncState::new(store.clone());
        assert_eq!(state.get_current_head().await.expect("resume head"), hash);
    }

    #[tokio::test]
    async fn resumed_non_canonical_checkpoint_reconstructs_full_suffix() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis = store
            .get_latest_canonical_block_hash()
            .await
            .expect("read canonical")
            .expect("canonical genesis");
        let h1 = BlockHeader {
            parent_hash: genesis,
            number: 1,
            ..Default::default()
        };
        let h2 = BlockHeader {
            parent_hash: h1.hash(),
            number: 2,
            ..Default::default()
        };
        let (hash1, hash2) = (h1.hash(), h2.hash());
        store
            .add_block_headers(vec![h1, h2])
            .await
            .expect("store headers");
        store
            .set_header_download_checkpoint(hash2)
            .await
            .expect("write checkpoint");
        let mut state = SnapBlockSyncState::new(store.clone());
        assert_eq!(state.get_current_head().await.expect("resume head"), hash2);
        assert_eq!(state.block_hashes, vec![hash1, hash2]);
    }
}
