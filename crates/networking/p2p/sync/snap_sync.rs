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
use crate::peer_handler::{BlockHeaderRangeOutcome, PeerHandler};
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

use super::{AccountStorageRoots, SnapVersion, SyncError};

#[cfg(not(feature = "rocksdb"))]
use ethrex_common::U256;

/// Persisted State during the Block Sync phase for SnapSync
#[derive(Clone)]
pub struct SnapBlockSyncState {
    pub block_hashes: Vec<H256>,
    /// The snap protocol version this sync uses for state (`--snap-version`).
    snap_version: SnapVersion,
    store: Store,
}

impl SnapBlockSyncState {
    pub fn new(store: Store) -> Self {
        Self {
            block_hashes: Vec::new(),
            snap_version: SnapVersion::Auto,
            store,
        }
    }

    pub(crate) fn with_snap_version(mut self, snap_version: SnapVersion) -> Self {
        self.snap_version = snap_version;
        self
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

    /// Resume from a persisted header checkpoint while restoring every unpublished
    /// header hash between the canonical anchor and the checkpoint into `block_hashes`.
    ///
    /// Without restoring that prefix, a resumed sync cycle would pass only the suffix
    /// downloaded after the checkpoint to `forkchoice_update`, leaving canonical header
    /// lookups below the checkpoint missing (or failing with `NoBlockHeaders` when the
    /// sync head has not moved past the checkpoint).
    pub async fn resume_from_checkpoint(&mut self) -> Result<H256, SyncError> {
        self.block_hashes.clear();
        if let Some(checkpoint) = self.store.get_header_download_checkpoint().await? {
            let mut cursor = checkpoint;
            let mut unpublished_desc = Vec::new();
            let mut anchored = false;
            let mut steps: usize = 0;

            while let Some(header) = self.store.get_block_header_by_hash(cursor)? {
                if self
                    .store
                    .get_canonical_block_hash_sync(header.number)?
                    .is_some_and(|canonical| canonical == header.hash())
                {
                    anchored = true;
                    break;
                }
                if header.number == 0 {
                    break;
                }
                unpublished_desc.push(header.hash());
                cursor = header.parent_hash;
                steps = steps.saturating_add(1);
                if steps & 4095 == 0 {
                    tokio::task::yield_now().await;
                }
            }

            if anchored {
                unpublished_desc.reverse();
                self.block_hashes = unpublished_desc;
                return Ok(checkpoint);
            }

            warn!(
                checkpoint = %checkpoint,
                "Header download checkpoint does not connect to a canonical header; restarting header download from the canonical head"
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
    snap_version: SnapVersion,
    sync_head: H256,
    store: Store,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    // Decided again on every cycle, so a node started before the fork offers snap/2
    // once Amsterdam is active, and a cycle restarted from full sync withholds it.
    blockchain.set_state_sync_needs_trie_nodes(crate::sync_manager::state_sync_needs_trie_nodes(
        true,
        snap_version,
        &store.get_chain_config(),
        crate::utils::current_unix_time(),
    ));

    // Request all block headers between the current head and the sync head
    // We will begin from the current head so that we download the earliest state first
    // This step is not parallelized
    let mut block_sync_state =
        SnapBlockSyncState::new(store.clone()).with_snap_version(snap_version);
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
    METRICS
        .current_step
        .set(CurrentStepValue::DownloadingHeaders);
    debug!(
        "Syncing from current head {:?} to sync_head {:?}",
        current_head, sync_head
    );
    let pending_block = match store.get_pending_block(sync_head).await {
        Ok(res) => res,
        Err(e) => return Err(e.into()),
    };

    let mut attempts = 0;

    // When a resumed cycle already holds every header up to `sync_head`, skip the
    // peer fetch loop (which would ask past `sync_head` and produce an empty suffix)
    // while still honoring the short-chain FullSync switch.
    let already_at_sync_head =
        current_head == sync_head && !block_sync_state.block_hashes.is_empty();
    if already_at_sync_head {
        let head_found = store.get_latest_block_number()? > 0;
        let head_close_to_0 = current_head_number < *MIN_FULL_BLOCKS;
        if head_found || head_close_to_0 {
            info!("Sync head is found, switching to FullSync");
            store.clear_snap_state().await?;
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
            .await;
        }
        // Populate head metrics so cold restarts resuming at the exact checkpoint
        // still trigger the sync progress banner and phase timestamps.
        METRICS
            .sync_head_block
            .store(current_head_number, Ordering::Relaxed);
        *METRICS.sync_head_hash.lock().await = sync_head;
    }

    if !already_at_sync_head {
        loop {
            // Prune dead/unresponsive peers periodically to allow replacements to be promoted
            let _ = peers.peer_table.prune_table();

            debug!("Requesting Block Headers from {current_head}");

            let block_headers = match peers
                .request_block_headers_with_options(current_head_number, sync_head, true)
                .await?
            {
                BlockHeaderRangeOutcome::Headers(headers) => headers,
                BlockHeaderRangeOutcome::StartPastTarget { sync_head_number } => {
                    // The persisted checkpoint is ahead of the current forkchoice target
                    // (e.g. a reorg onto a shorter chain). Rewind the local cursor and
                    // trim `block_hashes` down to the verified target height before
                    // requesting the overlap header.
                    warn!(
                        %current_head,
                        current_head_number,
                        sync_head_number,
                        %sync_head,
                        "Persisted checkpoint is ahead of sync head; rewinding local cursor to target height"
                    );
                    rewind_cursor_to_height(
                        &store,
                        &mut block_sync_state,
                        &mut current_head,
                        &mut current_head_number,
                        sync_head_number,
                    )?;
                    attempts = 0;
                    continue;
                }
                BlockHeaderRangeOutcome::Unavailable => {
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
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };

            debug!("Sync Log 1: In snap sync");
            debug!(
                "Sync Log 2: State block hashes len {}",
                block_sync_state.block_hashes.len()
            );

            let decision = classify_header_batch(
                current_head,
                current_head_number,
                sync_head,
                block_headers,
                pending_block.as_ref().map(|b| &b.header),
            );
            let (sync_head_found, headers_to_store, new_head, new_head_number) = match decision {
                HeaderBatchDecision::Empty => {
                    if attempts >= MAX_HEADER_FETCH_ATTEMPTS {
                        warn!(
                            "Sync received unusable header batches for {attempts} attempts, aborting to wait for a newer sync head"
                        );
                        return Ok(());
                    }
                    attempts += 1;
                    debug!(
                        "Received empty or misaligned header batch (attempt {attempts}/{MAX_HEADER_FETCH_ATTEMPTS}), retrying in 2s"
                    );
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                HeaderBatchDecision::RewindToParent => {
                    // `current_head` does not lie on the chain leading to `sync_head`;
                    // rewind to its parent in the local store until we reach a common ancestor.
                    let Some(current_header) = store.get_block_header_by_hash(current_head)? else {
                        return Err(SyncError::NoBlockHeaders);
                    };
                    if current_header.number == 0 {
                        return Err(SyncError::NoBlockHeaders);
                    }
                    warn!(
                        %current_head,
                        current_head_number,
                        "Sync failed to connect header batch to current head, going back to the previous parent"
                    );
                    if block_sync_state.block_hashes.last() == Some(&current_head) {
                        block_sync_state.block_hashes.pop();
                    }
                    current_head = current_header.parent_hash;
                    current_head_number = current_header.number.saturating_sub(1);
                    attempts = 0;
                    continue;
                }
                HeaderBatchDecision::Accept {
                    sync_head_found,
                    headers_to_store,
                    new_head,
                    new_head_number,
                } => {
                    attempts = 0;
                    (sync_head_found, headers_to_store, new_head, new_head_number)
                }
            };

            debug!(
                "Accepted {} new block headers ending at #{} ({:?})",
                headers_to_store.len(),
                new_head_number,
                new_head
            );

            // Update current fetch head
            current_head = new_head;
            current_head_number = new_head_number;

            // If the sync head is not 0 we search to fullsync
            let head_found = sync_head_found && store.get_latest_block_number()? > 0;
            // Or the head is very close to 0. A pre-check in `sync.rs::sync_cycle`
            // also gates on `< MIN_FULL_BLOCKS`; keep both — this one stays as a
            // safety net for callers that enter `sync_cycle_snap` directly.
            let head_close_to_0 = new_head_number < *MIN_FULL_BLOCKS;

            if head_found || head_close_to_0 {
                // Too few blocks for a snap sync, switching to full sync
                info!("Sync head is found, switching to FullSync");
                store.clear_snap_state().await?;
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
                .await;
            }

            if !headers_to_store.is_empty() {
                block_sync_state
                    .process_incoming_headers(headers_to_store.into_iter())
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

    store.clear_snap_state().await?;
    snap_enabled.store(false, Ordering::Relaxed);
    // The state sync is over and asks for no more trie nodes, so new connections
    // can be offered snap/2 again.
    blockchain.set_state_sync_needs_trie_nodes(false);

    Ok(())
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
    if use_snap2_for_state(
        block_sync_state.snap_version,
        &pivot_header,
        &blockchain,
        peers,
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
        .await?;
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
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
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

    // Derive mandatory missing bytecodes strictly from the final caught-up `flat` state so
    // obsolete or cleared code hashes (e.g. cleared EIP-7702 delegations from earlier pivots)
    // accumulated during download can never stall bytecode fetching indefinitely.
    if let Err(err) =
        populate_mandatory_flat_code_hashes(store, &flat, &mut code_hash_collector).await
    {
        return Err(discard_partial_state(flat, datadir, err).await);
    }

    diagnostics.write().await.current_phase = "snap2_reconstruction".to_string();
    enter_snap2_reconstruction();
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
        datadir,
        diagnostics,
    )
    .await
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

/// Discard pre-catchup speculative code hashes and repopulate `code_hash_collector`
/// strictly with missing bytecodes still referenced by the final caught-up `flat` state.
async fn populate_mandatory_flat_code_hashes(
    store: &Store,
    flat: &FlatState,
    code_hash_collector: &mut CodeHashCollector,
) -> Result<(), SyncError> {
    code_hash_collector.clear_spilled().await?;
    let mut seen = HashSet::new();
    for (idx, entry) in flat.iter_accounts().enumerate() {
        if idx & 4095 == 0 {
            tokio::task::yield_now().await;
        }
        let (_account_hash, encoded) = entry?;
        let account = AccountState::decode(&encoded)?;
        if account.code_hash != *EMPTY_KECCAK_HASH
            && seen.insert(account.code_hash)
            && !store.has_persisted_account_code(account.code_hash)?
        {
            code_hash_collector.add(account.code_hash);
            code_hash_collector.flush_if_needed().await?;
        }
    }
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

/// Download the bytecodes the state references, store the pivot block, and make
/// it the canonical head.
///
/// Shared by snap/1 and snap/2: both arrive here with the state at `pivot_header`
/// on disk, however they reconciled it.
async fn finish_snap_sync(
    peers: &mut PeerHandler,
    store: &Store,
    block_sync_state: &SnapBlockSyncState,
    pivot_header: &BlockHeader,
    code_hash_collector: CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<super::SyncDiagnostics>>,
) -> Result<(), SyncError> {
    // Finish code hash collection
    code_hash_collector.finish().await?;

    METRICS.bytecodes_to_download.store(0, Ordering::Relaxed);
    METRICS.downloaded_bytecodes.store(0, Ordering::Relaxed);
    METRICS
        .current_step
        .set(CurrentStepValue::RequestingBytecodes);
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
            // If we haven't seen the code hash yet and it is not already durably stored, add it.
            if seen_code_hashes.insert(hash) && !store.has_persisted_account_code(hash)? {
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

    store_block_bodies(vec![pivot_header.clone()], peers.clone(), store.clone()).await?;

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
    Ok(())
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
            for (hash, body) in current_block_headers
                .map(|h| h.hash())
                .zip(block_bodies.into_iter())
            {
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

#[derive(Debug, PartialEq, Eq)]
enum HeaderBatchDecision {
    /// Batch was empty or started at an unexpected height; retry without rewinding.
    Empty,
    /// `current_head` does not connect to the returned batch (hash mismatch at
    /// `current_head_number` after a reorg, or a single-header dead end before
    /// `sync_head`). Caller must rewind `current_head` to its local parent.
    RewindToParent,
    /// Batch connects at `current_head` and yields the suffix strictly after it.
    Accept {
        sync_head_found: bool,
        headers_to_store: Vec<BlockHeader>,
        new_head: H256,
        new_head_number: u64,
    },
}

/// Validate a header batch requested from `current_head_number` toward `sync_head`
/// before dropping the overlap header at index 0.
fn classify_header_batch(
    current_head: H256,
    current_head_number: u64,
    sync_head: H256,
    mut block_headers: Vec<BlockHeader>,
    pending_header: Option<&BlockHeader>,
) -> HeaderBatchDecision {
    let Some(first) = block_headers.first() else {
        return HeaderBatchDecision::Empty;
    };
    if first.number != current_head_number {
        return HeaderBatchDecision::Empty;
    }
    if first.hash() != current_head {
        return HeaderBatchDecision::RewindToParent;
    }

    let last_hash = block_headers.last().expect("non-empty batch").hash();
    if let Some(pending) = pending_header
        && pending.parent_hash == last_hash
    {
        block_headers.push(pending.clone());
    }

    let mut sync_head_found = false;
    if let Some(index) = block_headers
        .iter()
        .position(|header| header.hash() == sync_head)
    {
        sync_head_found = true;
        block_headers.drain(index + 1..);
    }

    if block_headers.len() == 1 && !sync_head_found {
        return HeaderBatchDecision::RewindToParent;
    }

    let last = block_headers.last().expect("batch retains overlap header");
    let new_head = last.hash();
    let new_head_number = last.number;
    let headers_to_store = block_headers.into_iter().skip(1).collect();

    HeaderBatchDecision::Accept {
        sync_head_found,
        headers_to_store,
        new_head,
        new_head_number,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PivotSpanProgress {
    NeedMore { next_number: u64 },
    Complete,
}

/// Validate and append one header batch fetched for a pivot transition
/// `(old_number, old_hash) -> pivot`.
fn append_pivot_header_batch(
    all_headers: &mut Vec<BlockHeader>,
    expected_parent: &mut Option<H256>,
    expected_number: u64,
    pivot: &BlockHeader,
    mut batch: Vec<BlockHeader>,
) -> Result<PivotSpanProgress, SyncError> {
    let Some(first) = batch.first() else {
        return Err(SyncError::NoBlockHeaders);
    };
    if first.number != expected_number {
        return Err(SyncError::InvalidRangeReceived);
    }
    if let Some(parent) = *expected_parent
        && first.parent_hash != parent
    {
        return Err(SyncError::ChainReorgDetected {
            expected_parent: parent,
            actual_parent: first.parent_hash,
        });
    }
    for pair in batch.windows(2) {
        if pair[1].number != pair[0].number + 1 || pair[1].parent_hash != pair[0].hash() {
            return Err(SyncError::InvalidRangeReceived);
        }
    }

    let pivot_hash = pivot.hash();
    if let Some(index) = batch.iter().position(|h| h.hash() == pivot_hash) {
        batch.drain(index + 1..);
        let terminal = batch.last().expect("pivot present in batch");
        if terminal.number != pivot.number {
            return Err(SyncError::InvalidRangeReceived);
        }
        *expected_parent = Some(terminal.hash());
        all_headers.extend(batch);
        return Ok(PivotSpanProgress::Complete);
    }

    let last = batch.last().expect("non-empty batch");
    if last.number >= pivot.number {
        return Err(SyncError::ChainReorgDetected {
            expected_parent: pivot_hash,
            actual_parent: last.hash(),
        });
    }

    *expected_parent = Some(last.hash());
    let next_number = last.number + 1;
    all_headers.extend(batch);
    Ok(PivotSpanProgress::NeedMore { next_number })
}

/// Rewind `(current_head, current_head_number)` and trim `block_sync_state.block_hashes`
/// down to at most `target_number` using the locally stored parent links.
fn rewind_cursor_to_height(
    store: &Store,
    block_sync_state: &mut SnapBlockSyncState,
    current_head: &mut H256,
    current_head_number: &mut u64,
    target_number: u64,
) -> Result<(), SyncError> {
    while *current_head_number > target_number {
        let Some(header) = store.get_block_header_by_hash(*current_head)? else {
            return Err(SyncError::NoBlockHeaders);
        };
        if header.number == 0 {
            return Err(SyncError::NoBlockHeaders);
        }
        if block_sync_state.block_hashes.last() == Some(current_head) {
            block_sync_state.block_hashes.pop();
        }
        *current_head = header.parent_hash;
        *current_head_number = header.number.saturating_sub(1);
    }
    Ok(())
}

/// Fetch and verify every header from `old_number + 1` through `pivot` before
/// checkpointing or accepting the pivot update.
async fn fetch_pivot_header_span(
    peers: &mut PeerHandler,
    old_number: u64,
    old_hash: Option<H256>,
    pivot: &BlockHeader,
) -> Result<Vec<BlockHeader>, SyncError> {
    let pivot_hash = pivot.hash();
    let mut all_headers = Vec::new();
    let mut expected_parent = old_hash;
    let mut next_number = old_number + 1;

    while next_number <= pivot.number {
        let batch = match peers
            .request_block_headers_with_options(next_number, pivot_hash, false)
            .await?
        {
            BlockHeaderRangeOutcome::Headers(headers) => headers,
            BlockHeaderRangeOutcome::Unavailable
            | BlockHeaderRangeOutcome::StartPastTarget { .. } => {
                return Err(SyncError::NoBlockHeaders);
            }
        };
        match append_pivot_header_batch(
            &mut all_headers,
            &mut expected_parent,
            next_number,
            pivot,
            batch,
        )? {
            PivotSpanProgress::Complete => return Ok(all_headers),
            PivotSpanProgress::NeedMore { next_number: next } => {
                next_number = next;
            }
        }
    }

    Err(SyncError::NoBlockHeaders)
}

#[derive(Debug, PartialEq, Eq)]
enum PivotCandidate {
    Behind,
    Unchanged,
    Reorg {
        expected_parent: H256,
        actual_parent: H256,
    },
    Advanced,
}

/// Classify a candidate pivot returned during `update_pivot` relative to the
/// active pivot `(old_number, old_hash)`.
fn classify_pivot_candidate(
    old_number: u64,
    old_hash: Option<H256>,
    candidate: &BlockHeader,
) -> PivotCandidate {
    if candidate.number < old_number {
        return PivotCandidate::Behind;
    }
    if candidate.number == old_number {
        let candidate_hash = candidate.hash();
        return match old_hash {
            Some(expected) if expected != candidate_hash => PivotCandidate::Reorg {
                expected_parent: expected,
                actual_parent: candidate_hash,
            },
            _ => PivotCandidate::Unchanged,
        };
    }
    PivotCandidate::Advanced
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
    let old_pivot_hash = block_sync_state.block_hashes.last().copied();
    let initial_fcu_head = **peers.latest_fcu_head.load();
    debug!(
        "Current pivot is stale (number: {}, timestamp: {}). New pivot: {}",
        block_number,
        block_timestamp,
        if initial_fcu_head.is_zero() {
            format!("number {new_pivot_block_number}")
        } else {
            format!("{pivot_distance} blocks below forkchoice head {initial_fcu_head:?}")
        }
    );

    let mut rotation_count: u64 = 0;
    // Track peers that already failed this rotation so we try every eligible
    // peer once before retrying any. When the rotation is exhausted, clear
    // and start a new one.
    let mut excluded_peers: Vec<H256> = Vec::new();

    loop {
        let fcu_head = **peers.latest_fcu_head.load();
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
            Ok(Some(pivot)) => match classify_pivot_candidate(block_number, old_pivot_hash, &pivot)
            {
                PivotCandidate::Behind => {
                    // The new pivot is behind the current one (e.g. the CL is still
                    // catching up); keep looking rather than moving the pivot back.
                    debug!(
                        "update_pivot: new pivot {} is behind the current pivot {block_number}",
                        pivot.number
                    );
                    excluded_peers.push(peer_id);
                }
                PivotCandidate::Unchanged => {
                    // The chain has not advanced past the current pivot yet; wait
                    // within the bounded retry budget rather than requesting an empty
                    // header span at `block_number + 1` and discarding downloaded state.
                    debug!(
                        "update_pivot: candidate pivot {} matches current pivot {block_number}; waiting for advancement",
                        pivot.number
                    );
                    excluded_peers.push(peer_id);
                }
                PivotCandidate::Reorg {
                    expected_parent,
                    actual_parent,
                } => {
                    warn!(
                        pivot_number = pivot.number,
                        %expected_parent,
                        %actual_parent,
                        "update_pivot: candidate at current pivot height is a different block (reorg)"
                    );
                    return Err(SyncError::ChainReorgDetected {
                        expected_parent,
                        actual_parent,
                    });
                }
                PivotCandidate::Advanced => {
                    let block_headers =
                        fetch_pivot_header_span(peers, block_number, old_pivot_hash, &pivot)
                            .await?;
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
                    METRICS
                        .sync_head_block
                        .store(pivot.number, Ordering::Relaxed);
                    *METRICS.sync_head_hash.lock().await = pivot.hash();
                    return Ok(pivot);
                }
            },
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

/// How long a snap sync waits for a snap/2 peer before deciding there is none.
const SNAP2_PEER_WAIT: Duration = Duration::from_secs(30);

/// Wait briefly for a peer that speaks snap/2, and report whether one arrived.
///
/// The sync starts within a couple of seconds of the node coming up, while
/// discovery has typically not produced a single completed handshake yet.
/// Sampling peer capabilities once at that moment answers "no peer speaks
/// snap/2" for a node whose peers all do, and the whole sync then runs on
/// snap/1 — which looks like a working sync, just not the one that was asked
/// for. Wait for the answer to mean something.
///
/// When `rotate_non_snap2` is set and the first probe finds no snap/2 peer,
/// connected peers that did not negotiate snap/2 (including snap/1-only peers)
/// are disconnected once so fresh snap/2 peers can fill their slots.
async fn wait_for_snap2_peer(peers: &PeerHandler, rotate_non_snap2: bool) -> bool {
    const POLL: Duration = Duration::from_millis(500);

    // Monotonic, so a wall-clock step cannot cut the wait short or stretch it.
    let start = tokio::time::Instant::now();
    let mut rotated = false;
    loop {
        if snap2_peer_available(peers).await {
            return true;
        }
        if rotate_non_snap2 && !rotated {
            let _ = peers.peer_table.disconnect_non_snap2_peers();
            rotated = true;
        }
        if start.elapsed() >= SNAP2_PEER_WAIT {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Whether this snap sync downloads state with snap/2 rather than snap/1.
async fn use_snap2_for_state(
    snap_version: SnapVersion,
    pivot_header: &BlockHeader,
    blockchain: &Blockchain,
    peers: &PeerHandler,
) -> Result<bool, SyncError> {
    let rotate_non_snap2 = matches!(snap_version, SnapVersion::V2);
    select_snap2_for_state(snap_version, pivot_header, blockchain, || {
        wait_for_snap2_peer(peers, rotate_non_snap2)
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
/// Whenever the decision lands on snap/1, `state_sync_needs_trie_nodes` is set
/// to `true` so subsequent handshakes negotiate snap/1 alone instead of snap/2
/// (which removes `GetTrieNodes`).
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
    let has_access_lists = pivot_header.block_access_list_hash.is_some();
    match snap_version {
        SnapVersion::V1 => {
            blockchain.set_state_sync_needs_trie_nodes(true);
            Ok(false)
        }
        SnapVersion::Auto => {
            if !has_access_lists {
                blockchain.set_state_sync_needs_trie_nodes(true);
                return Ok(false);
            }
            if wait_for_peer().await {
                return Ok(true);
            }
            blockchain.set_state_sync_needs_trie_nodes(true);
            warn!(
                "No snap/2 peer after {}s; falling back to snap/1 trie healing",
                SNAP2_PEER_WAIT.as_secs()
            );
            Ok(false)
        }
        SnapVersion::V2 => {
            if !has_access_lists {
                return Err(SyncError::Snap2Unavailable(format!(
                    "pivot block {} predates Amsterdam and carries no block access lists",
                    pivot_header.number
                )));
            }
            if !wait_for_peer().await {
                return Err(SyncError::Snap2Unavailable(format!(
                    "no snap/2 peer connected within {}s",
                    SNAP2_PEER_WAIT.as_secs()
                )));
            }
            Ok(true)
        }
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
mod snap_version_tests {
    use super::*;
    use ethrex_storage::EngineType;
    use std::sync::atomic::AtomicUsize;

    fn pivot(post_amsterdam: bool) -> BlockHeader {
        BlockHeader {
            number: 7,
            block_access_list_hash: post_amsterdam.then(H256::zero),
            ..Default::default()
        }
    }

    fn blockchain() -> Blockchain {
        Blockchain::default_with_store(
            Store::new("", EngineType::InMemory).expect("in-memory store"),
        )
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

    /// A peer handler whose peer table never gains a peer.
    fn peerless_handler() -> PeerHandler {
        let store = Store::new("", EngineType::InMemory).expect("store");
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
        assert!(matches!(
            select(SnapVersion::Auto, false, false).await,
            (Ok(false), 0)
        ));
    }

    /// `--snap-version 1` always chooses snap/1 without waiting for a snap/2 peer.
    #[tokio::test]
    async fn v1_pin_always_chooses_snap1_without_waiting() {
        for post_amsterdam in [false, true] {
            for peer_arrives in [false, true] {
                assert!(matches!(
                    select(SnapVersion::V1, post_amsterdam, peer_arrives).await,
                    (Ok(false), 0)
                ));
            }
        }
    }

    /// `--snap-version 2` chooses snap/2 only when access lists and a snap/2 peer
    /// are available, and otherwise fails recoverably without falling back.
    #[tokio::test]
    async fn v2_pin_fails_recoverably_instead_of_falling_back() {
        assert!(matches!(
            select(SnapVersion::V2, true, true).await,
            (Ok(true), 1)
        ));
        let (no_peer, waits) = select(SnapVersion::V2, true, false).await;
        assert_eq!(waits, 1);
        let err = no_peer.expect_err("must not fall back to snap/1");
        assert!(matches!(err, SyncError::Snap2Unavailable(_)));
        assert!(err.is_recoverable());

        let (pre_fork, waits) = select(SnapVersion::V2, false, true).await;
        assert_eq!(waits, 0);
        let err = pre_fork.expect_err("must not fall back pre-Amsterdam");
        assert!(matches!(err, SyncError::Snap2Unavailable(_)));
        assert!(err.is_recoverable());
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

        assert!(!wait_for_snap2_peer(&peers, true).await);

        assert!(virtual_start.elapsed() >= SNAP2_PEER_WAIT);
        assert!(
            real_start.elapsed() < SNAP2_PEER_WAIT / 3,
            "the wait took {:?} of real time",
            real_start.elapsed()
        );
    }

    fn make_chained_headers(parent: &BlockHeader, count: usize) -> Vec<BlockHeader> {
        let mut out = Vec::with_capacity(count);
        let mut prev = parent.clone();
        for i in 0..count {
            let header = BlockHeader {
                parent_hash: prev.hash(),
                number: prev.number + 1,
                timestamp: prev.timestamp + 12,
                extra_data: bytes::Bytes::from(vec![i as u8]),
                ..Default::default()
            };
            prev = header.clone();
            out.push(header);
        }
        out
    }

    #[tokio::test]
    async fn resume_from_checkpoint_restores_unpublished_headers_and_canonicalizes_full_range() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis = BlockHeader {
            number: 0,
            timestamp: 1_000,
            ..Default::default()
        };
        let genesis_block = ethrex_common::types::Block::new(genesis.clone(), Default::default());
        store.add_block(genesis_block).await.expect("add genesis");
        store
            .forkchoice_update(vec![(0, genesis.hash())], 0, genesis.hash(), None, None)
            .await
            .expect("canonical genesis");

        // Initial cycle stores headers 1..=5 and checkpoints at 5 (without canonicalizing).
        let headers = make_chained_headers(&genesis, 8);
        let first_batch = headers[..5].to_vec();
        let second_batch = headers[5..].to_vec();
        let checkpoint_hash = first_batch.last().expect("non-empty").hash();

        let mut initial = SnapBlockSyncState::new(store.clone());
        initial
            .process_incoming_headers(first_batch.iter().cloned())
            .await
            .expect("store first batch");

        // Resumed cycle with unchanged sync_head == checkpoint must recover headers 1..=5.
        let mut resumed_same_head = SnapBlockSyncState::new(store.clone());
        let head = resumed_same_head
            .resume_from_checkpoint()
            .await
            .expect("resume same head");
        assert_eq!(head, checkpoint_hash);
        assert_eq!(
            resumed_same_head.block_hashes,
            first_batch.iter().map(|h| h.hash()).collect::<Vec<_>>()
        );

        // Resumed cycle that downloads additional headers 6..=8 must canonicalize 1..=8 with no gap.
        resumed_same_head
            .process_incoming_headers(second_batch.iter().cloned())
            .await
            .expect("store second batch");
        let tip = second_batch.last().expect("tip");
        let numbers_and_hashes = resumed_same_head
            .block_hashes
            .iter()
            .rev()
            .enumerate()
            .map(|(i, hash)| (tip.number - i as u64, *hash))
            .collect::<Vec<_>>();
        store
            .forkchoice_update(numbers_and_hashes, tip.number, tip.hash(), None, None)
            .await
            .expect("fcu");

        for expected in std::iter::once(&genesis).chain(headers.iter()) {
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(expected.number)
                    .expect("canonical lookup"),
                Some(expected.hash()),
                "block {} must be canonical after resumed snap sync",
                expected.number
            );
        }
    }

    #[tokio::test]
    async fn resume_from_checkpoint_falls_back_to_canonical_head_when_unanchored() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis = BlockHeader {
            number: 0,
            timestamp: 1_000,
            ..Default::default()
        };
        let genesis_block = ethrex_common::types::Block::new(genesis.clone(), Default::default());
        store.add_block(genesis_block).await.expect("add genesis");
        store
            .forkchoice_update(vec![(0, genesis.hash())], 0, genesis.hash(), None, None)
            .await
            .expect("canonical genesis");

        // Store an orphan header whose parent is missing from the store and point the checkpoint to it.
        let orphan = BlockHeader {
            parent_hash: H256::repeat_byte(0xab),
            number: 5,
            timestamp: 1_060,
            ..Default::default()
        };
        store
            .add_block_headers(vec![orphan.clone()])
            .await
            .expect("add orphan");
        store
            .set_header_download_checkpoint(orphan.hash())
            .await
            .expect("set checkpoint");

        let mut resumed = SnapBlockSyncState::new(store.clone());
        let head = resumed
            .resume_from_checkpoint()
            .await
            .expect("fallback to canonical head");
        assert_eq!(head, genesis.hash());
        assert!(resumed.block_hashes.is_empty());
    }

    #[test]
    fn classify_pivot_candidate_handles_behind_unchanged_reorg_and_advanced() {
        let old = BlockHeader {
            number: 100,
            timestamp: 2_000,
            extra_data: bytes::Bytes::from_static(b"old"),
            ..Default::default()
        };
        let old_hash = old.hash();

        let behind = BlockHeader {
            number: 99,
            ..old.clone()
        };
        assert_eq!(
            classify_pivot_candidate(old.number, Some(old_hash), &behind),
            PivotCandidate::Behind
        );

        assert_eq!(
            classify_pivot_candidate(old.number, Some(old_hash), &old),
            PivotCandidate::Unchanged
        );
        assert_eq!(
            classify_pivot_candidate(old.number, None, &old),
            PivotCandidate::Unchanged
        );

        let reorg_sibling = BlockHeader {
            number: 100,
            timestamp: 2_000,
            extra_data: bytes::Bytes::from_static(b"fork"),
            ..Default::default()
        };
        assert_eq!(
            classify_pivot_candidate(old.number, Some(old_hash), &reorg_sibling),
            PivotCandidate::Reorg {
                expected_parent: old_hash,
                actual_parent: reorg_sibling.hash(),
            }
        );

        let advanced = BlockHeader {
            number: 101,
            parent_hash: old_hash,
            ..Default::default()
        };
        assert_eq!(
            classify_pivot_candidate(old.number, Some(old_hash), &advanced),
            PivotCandidate::Advanced
        );
    }

    #[tokio::test]
    async fn header_batch_validation_rewinds_on_reorg_and_same_height_sibling_without_joining_forks()
     {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis = BlockHeader {
            number: 0,
            timestamp: 1_000,
            ..Default::default()
        };
        let genesis_block = ethrex_common::types::Block::new(genesis.clone(), Default::default());
        store.add_block(genesis_block).await.expect("add genesis");
        store
            .forkchoice_update(vec![(0, genesis.hash())], 0, genesis.hash(), None, None)
            .await
            .expect("canonical genesis");

        // Shared prefix 1..=3, then fork A (4a..=5a) checkpointed vs fork B (4b..=6b).
        let shared = make_chained_headers(&genesis, 3);
        let fork_a = make_chained_headers(shared.last().expect("shared tip"), 2);
        let mut fork_b_first = BlockHeader {
            parent_hash: shared.last().expect("shared tip").hash(),
            number: 4,
            timestamp: 1_048,
            extra_data: bytes::Bytes::from_static(b"fork-b-4"),
            ..Default::default()
        };
        let mut fork_b = vec![fork_b_first.clone()];
        for extra in [b"fork-b-5".as_slice(), b"fork-b-6".as_slice()] {
            fork_b_first = BlockHeader {
                parent_hash: fork_b_first.hash(),
                number: fork_b_first.number + 1,
                timestamp: fork_b_first.timestamp + 12,
                extra_data: bytes::Bytes::copy_from_slice(extra),
                ..Default::default()
            };
            fork_b.push(fork_b_first.clone());
        }

        let mut initial = SnapBlockSyncState::new(store.clone());
        initial
            .process_incoming_headers(shared.iter().chain(fork_a.iter()).cloned())
            .await
            .expect("store fork A");

        // Resume from checkpoint 5a while sync_head moved to 5b (same height sibling reorg).
        let mut resumed = SnapBlockSyncState::new(store.clone());
        let mut current_head = resumed.resume_from_checkpoint().await.expect("resume");
        let mut current_head_number = store
            .get_block_number(current_head)
            .await
            .expect("num")
            .expect("present");
        let sync_head = fork_b[1].hash(); // block 5b

        // 1-header reply [5b] at height 5 must rewind instead of accepting stale pivot 5a.
        assert_eq!(
            classify_header_batch(
                current_head,
                current_head_number,
                sync_head,
                vec![fork_b[1].clone()],
                None,
            ),
            HeaderBatchDecision::RewindToParent
        );

        // Multi-header reply [5b, 6b] at height 5 must also rewind instead of splicing forks.
        assert_eq!(
            classify_header_batch(
                current_head,
                current_head_number,
                fork_b[2].hash(),
                vec![fork_b[1].clone(), fork_b[2].clone()],
                None,
            ),
            HeaderBatchDecision::RewindToParent
        );

        // Drive the rewind loop down to common ancestor #3 and reconnect onto fork B (through 6b).
        let target_b = fork_b[2].hash();
        let fork_b_chain: Vec<BlockHeader> = shared.iter().chain(fork_b.iter()).cloned().collect();
        loop {
            let start_idx = (current_head_number - 1) as usize;
            let batch = fork_b_chain[start_idx..].to_vec();
            match classify_header_batch(current_head, current_head_number, target_b, batch, None) {
                HeaderBatchDecision::RewindToParent => {
                    let cur = store
                        .get_block_header_by_hash(current_head)
                        .expect("header lookup")
                        .expect("stored");
                    if resumed.block_hashes.last() == Some(&current_head) {
                        resumed.block_hashes.pop();
                    }
                    current_head = cur.parent_hash;
                    current_head_number = cur.number - 1;
                }
                HeaderBatchDecision::Accept {
                    sync_head_found,
                    headers_to_store,
                    new_head,
                    new_head_number,
                } => {
                    assert!(sync_head_found);
                    assert_eq!(new_head, target_b);
                    assert_eq!(new_head_number, 6);
                    resumed
                        .process_incoming_headers(headers_to_store.into_iter())
                        .await
                        .expect("store fork B suffix");
                    break;
                }
                HeaderBatchDecision::Empty => panic!("unexpected empty decision"),
            }
        }

        let expected_hashes: Vec<H256> = fork_b_chain.iter().map(|h| h.hash()).collect();
        assert_eq!(resumed.block_hashes, expected_hashes);

        let tip = fork_b.last().expect("tip");
        let numbers_and_hashes = resumed
            .block_hashes
            .iter()
            .rev()
            .enumerate()
            .map(|(i, hash)| (tip.number - i as u64, *hash))
            .collect::<Vec<_>>();
        store
            .forkchoice_update(numbers_and_hashes, tip.number, tip.hash(), None, None)
            .await
            .expect("fcu fork B");
        for header in &fork_b_chain {
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(header.number)
                    .expect("canonical"),
                Some(header.hash())
            );
        }
    }

    #[test]
    fn append_pivot_header_batch_requires_complete_verified_span_through_pivot() {
        let old_pivot = BlockHeader {
            number: 100,
            timestamp: 2_000,
            ..Default::default()
        };
        let span = make_chained_headers(&old_pivot, 5); // blocks 101..=105
        let new_pivot = span.last().expect("pivot").clone();

        // Multi-batch completion: prefix 101..=102 asks for more; suffix 103..=105 completes.
        let mut all = Vec::new();
        let mut expected_parent = Some(old_pivot.hash());
        let first_step = append_pivot_header_batch(
            &mut all,
            &mut expected_parent,
            101,
            &new_pivot,
            span[..2].to_vec(),
        )
        .expect("prefix accepted");
        assert_eq!(first_step, PivotSpanProgress::NeedMore { next_number: 103 });
        assert_eq!(all.len(), 2);

        let second_step = append_pivot_header_batch(
            &mut all,
            &mut expected_parent,
            103,
            &new_pivot,
            span[2..].to_vec(),
        )
        .expect("suffix completes span");
        assert_eq!(second_step, PivotSpanProgress::Complete);
        assert_eq!(all.len(), 5);
        assert_eq!(all.last().expect("last").hash(), new_pivot.hash());

        // Reorged first parent is rejected with ChainReorgDetected.
        let mut reorg_all = Vec::new();
        let mut wrong_parent = Some(H256::repeat_byte(0xee));
        let err = append_pivot_header_batch(
            &mut reorg_all,
            &mut wrong_parent,
            101,
            &new_pivot,
            span.clone(),
        )
        .expect_err("reorg must fail");
        assert!(matches!(err, SyncError::ChainReorgDetected { .. }));

        // Reaching pivot height with a different hash is rejected with ChainReorgDetected.
        let mut sibling_span = span.clone();
        sibling_span[4].extra_data = bytes::Bytes::from_static(b"wrong-tip");
        let mut sibling_all = Vec::new();
        let mut ok_parent = Some(old_pivot.hash());
        let err = append_pivot_header_batch(
            &mut sibling_all,
            &mut ok_parent,
            101,
            &new_pivot,
            sibling_span,
        )
        .expect_err("wrong terminal hash must fail");
        assert!(matches!(err, SyncError::ChainReorgDetected { .. }));

        // Height gap is rejected with InvalidRangeReceived.
        let mut gap_all = Vec::new();
        let mut ok_parent = Some(old_pivot.hash());
        let err = append_pivot_header_batch(
            &mut gap_all,
            &mut ok_parent,
            101,
            &new_pivot,
            span[1..].to_vec(),
        )
        .expect_err("gap must fail");
        assert!(matches!(err, SyncError::InvalidRangeReceived));
    }

    #[tokio::test]
    async fn rewind_cursor_to_height_trims_checkpoint_above_lower_target() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis = BlockHeader {
            number: 0,
            timestamp: 1_000,
            ..Default::default()
        };
        let genesis_block = ethrex_common::types::Block::new(genesis.clone(), Default::default());
        store.add_block(genesis_block).await.expect("add genesis");
        store
            .forkchoice_update(vec![(0, genesis.hash())], 0, genesis.hash(), None, None)
            .await
            .expect("canonical genesis");

        // Checkpoint saved at height 8 while new forkchoice target is at height 5.
        let headers = make_chained_headers(&genesis, 8);
        let mut initial = SnapBlockSyncState::new(store.clone());
        initial
            .process_incoming_headers(headers.iter().cloned())
            .await
            .expect("store headers 1..=8");

        let mut resumed = SnapBlockSyncState::new(store.clone());
        let mut current_head = resumed.resume_from_checkpoint().await.expect("resume");
        let mut current_head_number = store
            .get_block_number(current_head)
            .await
            .expect("num")
            .expect("present");
        assert_eq!(current_head_number, 8);
        assert_eq!(resumed.block_hashes.len(), 8);

        rewind_cursor_to_height(
            &store,
            &mut resumed,
            &mut current_head,
            &mut current_head_number,
            5,
        )
        .expect("rewind to 5");
        assert_eq!(current_head_number, 5);
        assert_eq!(current_head, headers[4].hash());
        assert_eq!(
            resumed.block_hashes,
            headers[..5].iter().map(|h| h.hash()).collect::<Vec<_>>()
        );
    }
}
