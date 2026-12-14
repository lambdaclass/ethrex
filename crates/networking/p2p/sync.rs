//! Sync module - orchestrates full and snap synchronization
//!
//! This module provides the main `Syncer` type that coordinates synchronization
//! between full sync mode (all blocks executed) and snap sync mode (state fetched
//! via snap protocol).

mod backfill;
pub mod bal_healing;
pub(crate) mod code_collector;
#[cfg(all(test, feature = "ethrexdb"))]
mod ethrexdb_snap_tests;
pub(crate) mod flat_healing;
pub(crate) mod flat_staging;
mod full;
mod healing;
pub mod snap2;
mod snap_sync;
pub(crate) mod storage_ingest;

pub use backfill::{
    BackfillConfig, reconcile_history_bounds_at_startup, reconcile_history_bounds_when_synced,
    run_history_backfill,
};

/// Test-only re-export of the full-sync resume-point predicate so integration tests can
/// assert that canonical-but-stateless blocks are not treated as already-executed.
#[cfg(feature = "test-utils")]
pub use full::{first_resume_point_in_batch, is_resume_point};

/// Re-exported for the sync manager's pre-cycle heal wait and for integration tests.
pub use full::sync_head_executed;

use crate::metrics::METRICS;
use crate::peer_handler::{BlockRequestOrder, HeaderFetchOutcome, PeerHandler, PeerHandlerError};
use crate::snap::constants::{EXECUTE_BATCH_SIZE_DEFAULT, MIN_FULL_BLOCKS};
use crate::utils::delete_leaves_folder;
use ethrex_blockchain::{Blockchain, error::ChainError};
use ethrex_common::{
    H256,
    types::{BlockHeader, BlockNumber},
};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_storage::{Store, error::StoreError};
use ethrex_trie::TrieError;
use ethrex_trie::trie_sorted::TrieGenerationError;
use spawned_concurrency::error::ActorError;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc::error::SendError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

// Re-export types used by submodules
pub use snap_sync::{
    SnapBlockSyncState, block_is_stale, calculate_staleness_timestamp, update_pivot,
    validate_bytecodes, validate_state_root, validate_storage_root,
};

#[cfg(feature = "sync-test")]
lazy_static::lazy_static! {
    static ref EXECUTE_BATCH_SIZE: usize = std::env::var("EXECUTE_BATCH_SIZE").map(|var| var.parse().expect("Execute batch size environmental variable is not a number")).unwrap_or(EXECUTE_BATCH_SIZE_DEFAULT);
}
#[cfg(not(feature = "sync-test"))]
lazy_static::lazy_static! {
    static ref EXECUTE_BATCH_SIZE: usize = EXECUTE_BATCH_SIZE_DEFAULT;
}

#[derive(Debug, PartialEq, Clone, Default)]
pub enum SyncMode {
    #[default]
    Full,
    Snap,
}

/// Controls optional backfill of historical chain data (block bodies + receipts)
/// for blocks below the snap-sync pivot. Snap sync itself only stores headers
/// below the pivot; when enabled, a background task fills bodies and receipts
/// down to a floor so the node can serve historical block/tx/receipt/log queries.
/// Off by default (opt-in via `--history.chain`).
#[derive(Debug, PartialEq, Clone, Default)]
pub enum HistoryChain {
    /// No backfill — headers-only below the pivot (current behavior).
    #[default]
    Off,
    /// Backfill down to the merge (Paris) activation block.
    PostMerge,
    /// Backfill as far back as receipts are decodable — down to the Byzantium
    /// block, not genesis (pre-EIP-658 receipts carry a post-state root, which
    /// [`ethrex_common::types::Receipt`] cannot represent). Best-effort: many
    /// peers no longer serve pre-merge history after the 2025 history-expiry
    /// rollout.
    All,
    /// Backfill down to an explicit block number, for operators who want only a
    /// recent slice of history rather than everything back to the merge. A value
    /// below the merge block is honoured but is best-effort for the same reason
    /// as [`HistoryChain::All`].
    Block(BlockNumber),
}

/// Diagnostic snapshot of the sync state, used by admin RPC endpoints.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SyncDiagnostics {
    pub sync_mode: String,
    pub current_phase: String,
    /// Highest block whose post-state is actually on disk (the executed/state head).
    /// Updated by the full-sync cycle. May trail the canonical head when an FCU
    /// canonicalized blocks before their state was computed; `eth_syncing` reports
    /// this rather than the canonical pointer so the node isn't shown as near-synced
    /// while it has no state up to the tip.
    pub executed_head: u64,
    /// Number of sync cycles actually started (after any pre-cycle heal wait).
    /// A synced node following the tip should see this stay flat; steady growth
    /// means forkchoice heads keep arriving that we cannot resolve locally.
    pub sync_cycles_started: u64,
    pub pivot_block_number: Option<u64>,
    pub pivot_timestamp: Option<u64>,
    pub pivot_age_seconds: Option<u64>,
    pub staleness_threshold_seconds: u64,
    pub phase_progress: std::collections::HashMap<String, u64>,
    pub recent_pivot_changes: std::collections::VecDeque<PivotChangeEvent>,
    pub recent_errors: std::collections::VecDeque<SyncErrorEvent>,
    /// Number of snap/2 `GetBlockAccessLists` requests sent.
    pub snap2_bal_requests_sent: u64,
    /// Number of blocks whose BAL was successfully applied.
    pub snap2_blocks_replayed: u64,
    /// Number of BAL validation failures (hash mismatch or state-root mismatch).
    pub snap2_validation_failures: u64,
    /// Number of requested BALs a peer reported as unavailable (`0x80` sentinel).
    pub snap2_bals_unavailable: u64,
    /// Number of snap/2 peer-level failures.
    pub snap2_peer_failures: u64,
    /// Range responses that verified and contributed leaves.
    pub snap2_ranges_served: u64,
    /// Range responses that could not be verified, so the range is re-requested.
    pub snap2_ranges_unverified: u64,
    /// Contracts a storage response did not reach, re-queued for another round.
    /// A rate close to the request size means responses are being truncated and
    /// the batch is mostly being re-requested rather than drained.
    pub snap2_storage_requeued: u64,
    /// Contracts served only in part, still owed slots from a later request.
    pub snap2_storage_partial: u64,
    /// Pivot whose state root the snap/2 reconstruction reproduced, once it has.
    ///
    /// The phase fields describe the sync only while it is running, and a state
    /// small enough to download between two polls leaves no trace in them at
    /// all. This is the terminal fact — the sync took the snap/2 path and the
    /// state it built hashes to the pivot's root — so it is latched rather than
    /// sampled.
    pub snap2_reconstructed_block: Option<u64>,
    /// `--history.chain` mode, present only when historical backfill is enabled.
    pub backfill_mode: Option<String>,
    /// Lowest block the backfill will fill down to (merge block or genesis).
    pub backfill_floor: Option<u64>,
    /// Lowest block currently holding full chain data (the backfill frontier,
    /// equal to `earliest_block_number`); decreases toward `backfill_floor`.
    pub backfill_frontier: Option<u64>,
    /// Whether backfill has reached its floor (nothing left to fill).
    pub backfill_complete: bool,
    /// Set when backfill has made no progress for several consecutive attempts,
    /// i.e. no peer is serving the range it needs. Distinguishes a genuine stall
    /// from a healthy idle, which otherwise look identical.
    pub backfill_stalled: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PivotChangeEvent {
    pub timestamp: u64,
    pub old_pivot_number: u64,
    pub new_pivot_number: u64,
    pub outcome: String,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncErrorEvent {
    pub timestamp: u64,
    pub error_type: String,
    pub error_message: String,
    pub recoverable: bool,
}

impl SyncDiagnostics {
    const MAX_PIVOT_CHANGES: usize = 10;
    const MAX_ERRORS: usize = 20;

    pub fn push_pivot_change(&mut self, event: PivotChangeEvent) {
        if self.recent_pivot_changes.len() >= Self::MAX_PIVOT_CHANGES {
            self.recent_pivot_changes.pop_front();
        }
        self.recent_pivot_changes.push_back(event);
    }

    pub fn push_error(&mut self, event: SyncErrorEvent) {
        if self.recent_errors.len() >= Self::MAX_ERRORS {
            self.recent_errors.pop_front();
        }
        self.recent_errors.push_back(event);
    }
}

/// Manager in charge the sync process
#[derive(Debug)]
pub struct Syncer {
    /// This is also held by the SyncManager allowing it to track the latest syncmode, without modifying it
    /// No outside process should modify this value, only being modified by the sync cycle
    snap_enabled: Arc<AtomicBool>,
    /// Whether the node was configured to allow snap sync (`--syncmode snap`, the default).
    /// A snap-default node flips `snap_enabled` to full once it has synced state, so at
    /// recovery time `snap_enabled` alone cannot tell an explicitly full-sync node from a
    /// snap-default one that switched. This records the configured intent so the
    /// unreachable-state recovery only escalates to snap when the operator did not opt out
    /// of it — escalating a `--syncmode full` node would wipe state it was told to keep.
    snap_permitted: bool,
    peers: PeerHandler,
    // Used for cancelling long-living tasks upon shutdown
    cancel_token: CancellationToken,
    blockchain: Arc<Blockchain>,
    /// This string indicates a folder where the snap algorithm will store temporary files that are
    /// used during the syncing process
    datadir: PathBuf,
    diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
}

impl Syncer {
    pub fn new(
        peers: PeerHandler,
        snap_enabled: Arc<AtomicBool>,
        snap_permitted: bool,
        cancel_token: CancellationToken,
        blockchain: Arc<Blockchain>,
        datadir: PathBuf,
        diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    ) -> Self {
        Self {
            snap_enabled,
            snap_permitted,
            peers,
            cancel_token,
            blockchain,
            datadir,
            diagnostics,
        }
    }

    /// Starts a sync cycle, updating the state with all blocks between the current head and the sync head
    /// Will perform either full or snap sync depending on the manager's `snap_mode`
    /// In full mode, all blocks will be fetched via p2p eth requests and executed to rebuild the state
    /// In snap mode, blocks and receipts will be fetched and stored in parallel while the state is fetched via p2p snap requests
    /// After the sync cycle is complete, the sync mode will be set to full
    /// If the sync fails, no error will be returned but a warning will be emitted
    /// [WARNING] Sync is done optimistically, so headers and bodies may be stored even if their data has not been fully synced if the sync is aborted halfway
    /// [WARNING] Sync is currenlty simplified and will not download bodies + receipts previous to the pivot during snap sync
    pub async fn start_sync(&mut self, sync_head: H256, store: Store) {
        // Keep speculative warm-start paused across the entire sync cycle (full sync,
        // snap/1, and snap/2 download + reconstruction).
        let _sync_fg_guard = self.blockchain.enter_foreground_activity();
        let start_time = Instant::now();
        let sync_res = self.sync_cycle(sync_head, store.clone()).await;
        let (head_version, head_header) = store.canonical_head_snapshot();
        if head_version > 0 {
            self.blockchain
                .notify_canonical_head_advanced(head_version, head_header);
        }
        match sync_res {
            Ok(()) => {
                self.diagnostics.write().await.current_phase = "idle".to_string();
                info!(
                    time_elapsed_s = start_time.elapsed().as_secs(),
                    %sync_head,
                    "Sync cycle finished successfully",
                );
            }

            // If the error is irrecoverable, we exit ethrex
            Err(error) => {
                let recoverable = error.is_recoverable();
                self.diagnostics.write().await.current_phase = "idle".to_string();
                debug!(
                    error_type = %error,
                    recoverable = recoverable,
                    action = if recoverable { "retry" } else { "exit" },
                    "Sync cycle error classification"
                );
                self.diagnostics.write().await.push_error(SyncErrorEvent {
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    error_type: format!("{:?}", std::mem::discriminant(&error)),
                    error_message: error.to_string(),
                    recoverable,
                });
                match recoverable {
                    false => {
                        // We exit the node, as we can't recover this error
                        error!(
                            time_elapsed_s = start_time.elapsed().as_secs(),
                            %sync_head,
                            %error, "Sync cycle failed, exiting as the error is irrecoverable",
                        );
                        std::process::exit(2);
                    }
                    true => {
                        // We do nothing, as the error is recoverable
                        warn!(
                            time_elapsed_s = start_time.elapsed().as_secs(),
                            %sync_head,
                            %error, "Sync cycle failed, retrying",
                        );
                    }
                }
            }
        }
    }

    /// Performs the sync cycle described in `start_sync`, returns an error if the sync fails at any given step and aborts all active processes
    async fn sync_cycle(&mut self, sync_head: H256, store: Store) -> Result<(), SyncError> {
        // Take picture of the current sync mode, we will update the original value when we need to
        if self.snap_enabled.load(Ordering::Relaxed) {
            // Probe the sync head's block number before committing to snap sync.
            // On a fresh devnet the chain head may be only a few blocks deep; the
            // existing in-loop `head_close_to_0` guard in `sync_cycle_snap`
            // (snap_sync.rs, same `< MIN_FULL_BLOCKS` check) is only reached
            // after a successful header batch, which can stall when peers are
            // barely synced themselves. Keep the hash-checked header so a fresh
            // snap/1 client can request proofs while it fetches history.
            let probe = probe_sync_head(&mut self.peers, sync_head).await;
            if let Some(sync_head_number) = probe.as_ref().map(|header| header.number)
                && sync_head_number < *MIN_FULL_BLOCKS
            {
                info!(
                    sync_head_number,
                    "Sync head below MIN_FULL_BLOCKS ({}), using full sync", *MIN_FULL_BLOCKS
                );
                self.snap_enabled.store(false, Ordering::Relaxed);
                self.blockchain.set_state_sync_needs_trie_nodes(false);
                // Clear any stale snap checkpoint so the manager loop in
                // `sync_manager.rs` doesn't keep re-entering this branch
                // after the full sync completes. Mirrors the cleanup done
                // when the manager auto-switches to full on startup.
                if let Err(e) = store.clear_snap_state().await {
                    warn!("Failed to clear stale snap state: {e}");
                }
                return full::sync_cycle_full(
                    &mut self.peers,
                    self.blockchain.clone(),
                    self.cancel_token.clone(),
                    sync_head,
                    store,
                    &self.diagnostics,
                )
                .await;
            }
            self.run_snap_cycle(sync_head, store, probe).await
        } else {
            let result = full::sync_cycle_full(
                &mut self.peers,
                self.blockchain.clone(),
                self.cancel_token.clone(),
                sync_head,
                store.clone(),
                &self.diagnostics,
            )
            .await;
            if !matches!(result, Err(SyncError::StateUnrecoverable)) {
                return result;
            }
            // Full sync walked all the way to genesis without finding a single block whose
            // post-state we can still read, so it has no base to execute from. This happens
            // when the layered store drops the state of every canonical block we hold —
            // typically after a deep reorg unwinds past the retained window, leaving the
            // canonical chain and the state history pointing at different branches.
            //
            // Full sync cannot dig itself out: it needs a stateful parent and there is none,
            // so every later cycle repeats the same walk and pauses again while the chain
            // moves on — the node goes quiet indefinitely. Snap sync is the only in-protocol
            // way to obtain state we do not have.
            //
            // Only escalate when snap sync is permitted (`--syncmode snap`, the default). A
            // node explicitly run with `--syncmode full` opted out of snap, and the snap
            // cycle wipes the leaves folder to re-heal state from a pivot — silently doing
            // that would discard data the operator chose to keep. For those nodes, surface
            // the unrecoverable state so the operator can act (e.g. `ethrex removedb`)
            // rather than trading a stall for data loss.
            if !self.snap_permitted {
                warn!(
                    %sync_head,
                    "Full sync has no reachable state to resume from, and snap sync is disabled \
                     (--syncmode full). Cannot recover in-protocol without discarding retained \
                     state; operator intervention required (e.g. `ethrex removedb`)."
                );
                return result;
            }
            warn!(
                %sync_head,
                "Full sync has no reachable state to resume from; switching to snap sync"
            );
            self.snap_enabled.store(true, Ordering::Relaxed);
            self.run_snap_cycle(sync_head, store, None).await
        }
    }

    /// Runs one snap-sync cycle, enabling snap metrics for its duration.
    async fn run_snap_cycle(
        &mut self,
        sync_head: H256,
        store: Store,
        probe: Option<BlockHeader>,
    ) -> Result<(), SyncError> {
        METRICS.enable().await;
        // P1-2 / P1-3: Wait for any detached blocking builder or shard writer from a previously
        // cancelled sync cycle on this `datadir` to exit BEFORE wiping snapshot directories!
        wait_for_snap_cycle_barrier(&self.datadir).await;
        // We validate that we have the folders that are being used empty, as we currently assume
        // they are. If they are not empty we empty the folder
        delete_leaves_folder(&self.datadir);
        let sync_cycle_result = snap_sync::sync_cycle_snap(
            &mut self.peers,
            self.blockchain.clone(),
            &self.snap_enabled,
            sync_head,
            probe,
            store,
            &self.datadir,
            &self.diagnostics,
        )
        .await;
        METRICS.disable().await;
        sync_cycle_result
    }
}

/// Persistent per-datadir barrier serializing snap-sync retries behind any detached blocking
/// account-trie builder or shard writers from an externally cancelled cycle (P1-2 + P1-3).
static SNAP_CYCLE_BARRIERS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::RwLock<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Return the persistent cycle barrier `RwLock` for `datadir`.
///
/// Active background builders and shard writers hold an `OwnedRwLockReadGuard` until their
/// blocking I/O finishes. A new sync cycle acquires `write_owned().await` before touching
/// `datadir` or `store`, guaranteeing zero concurrent writes across retries even after external
/// future cancellation.
fn normalize_barrier_path(datadir: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(datadir) {
        return canon;
    }
    let abs = if datadir.is_absolute() {
        datadir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(datadir))
            .unwrap_or_else(|_| datadir.to_path_buf())
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut resolved = canon;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        cur = parent;
    }
    abs
}

pub(crate) fn snap_cycle_barrier(datadir: &Path) -> Arc<tokio::sync::RwLock<()>> {
    let key = normalize_barrier_path(datadir);
    let mut map = SNAP_CYCLE_BARRIERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::RwLock::new(()))),
    )
}

/// Wait until all background builders and shard writers from any prior cycle on `datadir` exit.
pub(crate) async fn wait_for_snap_cycle_barrier(datadir: &Path) {
    let barrier = snap_cycle_barrier(datadir);
    let _guard = barrier.write_owned().await;
}

/// Number of attempts to fetch the sync head's header for the snap-vs-full pre-check.
const PROBE_SYNC_HEAD_ATTEMPTS: u32 = 3;
/// Delay between probe attempts.
const PROBE_SYNC_HEAD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// Tries to fetch the block header matching `sync_head`.
///
/// Returns `None` if peers don't respond with the requested header within
/// `PROBE_SYNC_HEAD_ATTEMPTS`. Callers should treat that as "couldn't decide"
/// and fall through to the regular sync path.
///
/// Worst-case latency budget: `PROBE_SYNC_HEAD_ATTEMPTS` × `PEER_REPLY_TIMEOUT`
/// (5s, from `snap/constants.rs`) + (`PROBE_SYNC_HEAD_ATTEMPTS` − 1) ×
/// `PROBE_SYNC_HEAD_RETRY_DELAY` = ~19s on a peer-starved network before we
/// fall through to the snap path. On a healthy network the first attempt
/// usually returns in well under a second.
async fn probe_sync_head(peers: &mut PeerHandler, sync_head: H256) -> Option<BlockHeader> {
    for attempt in 1..=PROBE_SYNC_HEAD_ATTEMPTS {
        match peers
            .request_block_headers_from_hash(sync_head, BlockRequestOrder::NewToOld)
            .await
        {
            Ok(HeaderFetchOutcome::Headers(headers)) => {
                if let Some(header) = headers.into_iter().find(|h| h.hash() == sync_head) {
                    return Some(header);
                }
                debug!("Sync head probe: response did not contain target header");
            }
            Ok(outcome) => {
                debug!(
                    reason = outcome.failure_reason(),
                    "Sync head probe attempt {attempt}/{PROBE_SYNC_HEAD_ATTEMPTS}: no headers"
                );
            }
            Err(e) => {
                warn!("Sync head probe attempt {attempt}/{PROBE_SYNC_HEAD_ATTEMPTS} failed: {e}");
            }
        }
        if attempt < PROBE_SYNC_HEAD_ATTEMPTS {
            tokio::time::sleep(PROBE_SYNC_HEAD_RETRY_DELAY).await;
        }
    }
    None
}

#[derive(Debug, Default)]
#[allow(clippy::type_complexity)]
/// We store for optimization the accounts that need to heal storage
pub struct AccountStorageRoots {
    /// The accounts that have not been healed are guaranteed to have the original storage root
    /// we can read this storage root
    pub accounts_with_storage_root: BTreeMap<H256, (Option<H256>, Vec<(H256, H256)>)>,
    /// If an account has been healed, it may return to a previous state, so we just store the account
    /// in a hashset
    pub healed_accounts: HashSet<H256>,
    /// Accounts whose full storage has been cryptographically verified for the recorded
    /// `storage_root`. Preserved across pivot updates so contracts with unchanged
    /// `storage_root` skip redundant storage downloads and healing.
    pub verified_storage_roots: std::collections::HashMap<H256, H256>,
    /// Number of contract storage fetches/heals skipped because their `storage_root`
    /// remained unchanged across a pivot move.
    pub reused_storage_accounts: u64,
    /// Accounts whose bulk `GetStorageRanges` download was deferred or interrupted before
    /// completion (0 local slots or incomplete partial intervals). Routed back to fast
    /// `GetStorageRanges` after State Healing refreshes their pivot `storage_root` instead
    /// of downloading millions of slots via `GetTrieNodes`.
    pub incomplete_bulk_accounts: HashSet<H256>,
}

impl AccountStorageRoots {
    /// Returns `true` if `account_hash` already has verified storage matching `storage_root`.
    #[inline]
    pub fn is_verified_for_root(&self, account_hash: H256, storage_root: H256) -> bool {
        self.verified_storage_roots.get(&account_hash) == Some(&storage_root)
    }

    /// Record that `account_hash`'s full storage has been verified against `storage_root`.
    #[inline]
    pub fn record_verified_storage_root(&mut self, account_hash: H256, storage_root: H256) {
        self.incomplete_bulk_accounts.remove(&account_hash);
        self.verified_storage_roots
            .insert(account_hash, storage_root);
    }

    /// Increment the counter of contracts reused across a pivot update.
    #[inline]
    pub fn record_reused_storage(&mut self) {
        self.reused_storage_accounts = self.reused_storage_accounts.saturating_add(1);
    }

    /// Remove tracking for an account deleted during state healing.
    pub fn remove_deleted_account(&mut self, account_hash: H256) {
        self.accounts_with_storage_root.remove(&account_hash);
        self.healed_accounts.remove(&account_hash);
        self.incomplete_bulk_accounts.remove(&account_hash);
        self.verified_storage_roots.remove(&account_hash);
    }

    /// Mark an account whose healed `storage_root` is now empty.
    pub fn mark_empty_storage(&mut self, account_hash: H256) {
        self.accounts_with_storage_root.remove(&account_hash);
        self.incomplete_bulk_accounts.remove(&account_hash);
        self.verified_storage_roots.remove(&account_hash);
        // P0-1: Keep `account_hash` tracked in `healed_accounts` instead of dropping it: if a
        // later pivot restores an identical prior leaf on disk (which trie state healing skips
        // re-visiting), storage healing still verifies it; while still empty/absent, storage
        // healing skips it in O(1).
        self.healed_accounts.insert(account_hash);
    }

    /// Record that a healed account now has a changed non-empty `storage_root`.
    pub fn mark_account_storage_changed(&mut self, account_hash: H256, new_root: H256) {
        self.verified_storage_roots.remove(&account_hash);
        if let Some((known_root, intervals)) =
            self.accounts_with_storage_root.get_mut(&account_hash)
        {
            if *known_root == Some(new_root) && intervals.is_empty() {
                return;
            }
            // Refresh the pending bulk target root; if partial intervals were already
            // written under an older root, also mark for healing so stale slots are pruned.
            if !intervals.is_empty() {
                intervals.clear();
                self.healed_accounts.insert(account_hash);
            }
            *known_root = Some(new_root);
        } else {
            self.healed_accounts.insert(account_hash);
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum SyncError {
    #[error(transparent)]
    Chain(#[from] ChainError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Send(String),
    #[error(transparent)]
    Trie(#[from] TrieError),
    #[error(transparent)]
    Rlp(#[from] RLPDecodeError),
    #[error(transparent)]
    JoinHandle(#[from] tokio::task::JoinError),
    #[error("Missing data from DB")]
    CorruptDB,
    /// A forkchoice update was rewriting the canonical chain at this block while the
    /// history bounds were being reconciled. Retrying resolves it, unless the
    /// database is damaged and the block is missing for good.
    #[error("The canonical chain changed at block {0} while reconciling the history bounds")]
    CanonicalChainMoved(u64),
    #[error("Failed to fetch latest canonical block, unable to sync")]
    NoLatestCanonical,
    #[error("No block with a reachable post-state to resume full sync from, down to genesis")]
    StateUnrecoverable,
    #[error("Range received is invalid")]
    InvalidRangeReceived,
    #[error("Failed to fetch block number for head {0}")]
    BlockNumber(H256),
    #[error("No blocks found")]
    NoBlocks,
    #[error("Failed to read snapshot from {0:?} with error {1:?}")]
    SnapshotReadError(PathBuf, std::io::Error),
    #[error("Failed to RLP decode account_state_snapshot from {0:?}")]
    SnapshotDecodeError(PathBuf),
    #[error("Failed to RLP decode code_hashes_snapshot from {0:?}")]
    CodeHashesSnapshotDecodeError(PathBuf),
    #[error("Failed to get account state for block {0:?} and account hash {1:?}")]
    AccountState(H256, H256),
    #[error("Failed to fetch bytecodes from peers")]
    BytecodesNotFound,
    #[error("Failed to get account state snapshots directory")]
    AccountStateSnapshotsDirNotFound,
    #[error("Failed to get account storages snapshots directory")]
    AccountStoragesSnapshotsDirNotFound,
    #[error("Failed to get code hashes snapshots directory")]
    CodeHashesSnapshotsDirNotFound,
    #[error("Got different state roots for account hash: {0:?}, expected: {1:?}, computed: {2:?}")]
    DifferentStateRoots(H256, H256, H256),
    #[error("Failed to get block headers")]
    NoBlockHeaders,
    #[error("Peer handler error: {0}")]
    PeerHandler(#[from] PeerHandlerError),
    #[error("Parent not found in healing queue. Parent: {0}, path: {1}")]
    HealingQueueInconsistency(String, String),
    #[error("Filesystem error: {0}")]
    FileSystem(String),
    #[error("Sorted Trie Generation Error: {0}")]
    TrieGenerationError(#[from] TrieGenerationError),
    #[error("Failed to get account temp db directory: {0}")]
    AccountTempDBDirNotFound(String),
    #[error("Failed to get storage temp db directory: {0}")]
    StorageTempDBDirNotFound(String),
    #[error("RocksDB Error: {0}")]
    RocksDBError(String),
    #[error("Flat state lock poisoned")]
    FlatStatePoisoned,
    #[error("snap/2 catch-up stalled at block {0}: {1}")]
    Snap2CatchUpStalled(u64, String),
    #[error("Bytecode file error")]
    BytecodeFileError,
    #[error("Error in Peer Table: {0}")]
    PeerTableError(#[from] ActorError),
    #[error("Missing fullsync batch")]
    MissingFullsyncBatch,
    #[error("Snap error: {0}")]
    Snap(#[from] crate::snap::SnapError),
    /// The state root produced by BAL replay differs from the block header's state root.
    /// A peer switch may recover this (the peer sent a bad BAL).
    #[error("State root mismatch: expected {0:?}, got {1:?}")]
    StateRootMismatch(H256, H256),
    /// A block header required for BAL replay could not be found in local storage.
    /// This indicates a deeper invariant violation (DB inconsistency).
    #[error("Missing header for BAL replay: {0:?}")]
    MissingHeaderForBal(H256),
    /// The canonical chain has no block hash recorded at a number we just walked
    /// through, while loading the BAL-replay header range. A real DB inconsistency;
    /// reporting the number (not a zero hash) is what makes it debuggable.
    #[error("Missing canonical block at number {0} during BAL replay")]
    MissingCanonicalBlock(u64),
    /// During BAL replay, a block's `parent_hash` did not match the expected
    /// hash of the previously-applied block. The local chain view differs from
    /// the peer's. Not recoverable by retrying with the same peer — caller must
    /// fall back to snap/1 healing (which is what `snap_sync.rs` does).
    #[error(
        "Chain reorg detected during BAL replay: actual parent {actual_parent:?} != expected {expected_parent:?}"
    )]
    ChainReorgDetected {
        expected_parent: H256,
        actual_parent: H256,
    },
}

impl SyncError {
    pub fn is_recoverable(&self) -> bool {
        // PeerHandler delegates to its own classification so that transient
        // peer/network errors retry while structural errors (dead actor,
        // local storage full) still exit.
        if let SyncError::PeerHandler(e) = self {
            return e.is_recoverable();
        }
        match self {
            SyncError::SnapshotReadError(_, _)
            | SyncError::SnapshotDecodeError(_)
            | SyncError::CodeHashesSnapshotDecodeError(_)
            | SyncError::AccountState(_, _)
            | SyncError::BytecodesNotFound
            | SyncError::AccountStateSnapshotsDirNotFound
            | SyncError::AccountStoragesSnapshotsDirNotFound
            | SyncError::CodeHashesSnapshotsDirNotFound
            | SyncError::DifferentStateRoots(_, _, _)
            | SyncError::HealingQueueInconsistency(_, _)
            | SyncError::TrieGenerationError(_)
            | SyncError::AccountTempDBDirNotFound(_)
            | SyncError::StorageTempDBDirNotFound(_)
            | SyncError::RocksDBError(_)
            | SyncError::FlatStatePoisoned
            | SyncError::BytecodeFileError
            | SyncError::NoLatestCanonical
            | SyncError::MissingFullsyncBatch
            | SyncError::Snap(_)
            | SyncError::FileSystem(_) => false,
            // A peer switch may resolve this (the BAL was wrong).
            SyncError::StateRootMismatch(_, _) => true,
            // Not raised by a sync cycle, which is what consults this. Recoverable all
            // the same: the forkchoice update behind it finishes.
            SyncError::CanonicalChainMoved(_) => true,
            // A header the catch-up span needs is not stored, which means the
            // header download that came with the new pivot was short. Retrying
            // the cycle re-downloads it; the snap/2 path discards its partial
            // state first, so the retry starts clean.
            SyncError::MissingHeaderForBal(_) => true,
            // DB inconsistency — not recoverable by switching peers.
            SyncError::MissingCanonicalBlock(_) => false,
            // caps/snap.md gives one remedy for a catch-up that cannot finish,
            // whether the access lists ran out or the chain moved under it:
            // "the syncing node **must** discard partial state and restart
            // synchronization". The snap/2 path discards before returning
            // these, so retrying the cycle is the restart.
            SyncError::Snap2CatchUpStalled(_, _) => true,
            SyncError::ChainReorgDetected { .. } => true,
            // A timed-out actor request is transient (mailbox pressure or a
            // slow handler — requests use spawned-concurrency's 5s default
            // timeout); a stopped actor means p2p is shutting down and must
            // stay fatal.
            SyncError::PeerTableError(error) => error.is_timeout(),
            SyncError::Chain(_)
            | SyncError::Store(_)
            | SyncError::Send(_)
            | SyncError::Trie(_)
            | SyncError::Rlp(_)
            | SyncError::JoinHandle(_)
            | SyncError::CorruptDB
            | SyncError::InvalidRangeReceived
            | SyncError::BlockNumber(_)
            | SyncError::NoBlocks
            | SyncError::NoBlockHeaders => true,
            // `sync_cycle` escalates this to snap sync before it can reach the
            // classifier, so reaching here means the escalation itself failed to run.
            // Retry rather than exit: killing the process does not restore the missing
            // state, and the restart path refuses to boot without it.
            SyncError::StateUnrecoverable => true,
            // PeerHandler handled above by delegation
            SyncError::PeerHandler(_) => unreachable!(),
        }
    }
}

impl<T> From<SendError<T>> for SyncError {
    fn from(value: SendError<T>) -> Self {
        Self::Send(value.to_string())
    }
}

#[cfg(all(test, feature = "rocksdb"))]
mod snap_bench;
