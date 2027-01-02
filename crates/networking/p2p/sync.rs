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
pub use flat_staging::is_retired_staging_trash_name;
mod full;
pub(crate) use full::SyncTargetGuard;
mod healing;
pub mod snap2;
mod snap_sync;
pub(crate) mod storage_ingest;
pub(crate) mod verified_roots;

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
pub(crate) use full::sync_head_executed_verified;

use crate::metrics::METRICS;
use crate::peer_handler::{BlockRequestOrder, HeaderFetchOutcome, PeerHandler, PeerHandlerError};
use crate::snap::constants::{EXECUTE_BATCH_SIZE_DEFAULT, MIN_FULL_BLOCKS};
use crate::utils::delete_leaves_folder_cancellable;
use ethrex_blockchain::{Blockchain, error::ChainError};
use ethrex_common::{
    H256,
    types::{BlockHash, BlockHeader, BlockNumber},
};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_storage::{Store, error::StoreError};
use ethrex_trie::TrieError;
use ethrex_trie::trie_sorted::TrieGenerationError;
use spawned_concurrency::error::ActorError;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc::error::SendError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

// Re-export types used by submodules
pub(crate) use snap_sync::AnchoredHistoryResult;
pub use snap_sync::{
    SnapBlockSyncState, block_is_stale, calculate_staleness_timestamp, update_pivot,
    validate_bytecodes, validate_state_root, validate_storage_root,
};

#[cfg(feature = "sync-test")]
#[allow(clippy::expect_used)]
fn execute_batch_size_from_env() -> usize {
    std::env::var("EXECUTE_BATCH_SIZE")
        .map(|var| {
            var.parse()
                .expect("Execute batch size environmental variable is not a number")
        })
        .unwrap_or(EXECUTE_BATCH_SIZE_DEFAULT)
}
#[cfg(feature = "sync-test")]
lazy_static::lazy_static! {
    static ref EXECUTE_BATCH_SIZE: usize = execute_batch_size_from_env();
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
    /// Instant Sync: validate live tip statelessly from verified execution witnesses while
    /// background Snap Sync builds full local storage and hands off atomically.
    Witness,
}

/// Centralized Snap/Witness -> Full completion transition.
///
/// Clears all in-memory Snap recovery/active flags and notifies any attached Instant Sync
/// (`--syncmode witness`) coordinator so it hands off atomically (or arms deferred handoff retry
/// until local canonical commits catch up to the witness head).
pub(crate) fn complete_snap_to_full_transition(
    snap_enabled: &AtomicBool,
    snap_recovery_in_progress: Option<&AtomicBool>,
    store: &Store,
    blockchain: &Blockchain,
) {
    if let Some(recovery) = snap_recovery_in_progress {
        recovery.store(false, Ordering::Release);
    }
    snap_enabled.store(false, Ordering::Release);
    store.set_snap_sync_active(false);
    blockchain.set_state_sync_active(false);
    blockchain.set_state_sync_needs_trie_nodes(false);
    blockchain.notify_witness_handoff_ready();
}

/// Serialized, cancellation-safe canonical WAL finalization helper shared by `SyncManager` and
/// `SnapSync`. Runs [`Store::finalize_pending_canonical_wal`] on Tokio's blocking pool and
/// notifies any attached Instant Sync (`--syncmode witness`) watcher strictly AFTER
/// `pending_canonical_wal_sync` clears so handoff can never strand on the WAL gate (P1-R3-01).
pub(crate) async fn finalize_pending_canonical_wal_and_notify(
    store: Store,
    manifest: Option<(BlockNumber, BlockHash, H256)>,
    blockchain_post_wal: Option<Arc<Blockchain>>,
    on_wal_synced: impl FnOnce() + Send + 'static,
) -> Result<bool, ethrex_storage::error::StoreError> {
    tokio::task::spawn_blocking(move || {
        let finalized = store.finalize_pending_canonical_wal(manifest, on_wal_synced)?;
        if finalized && let Some(bc) = blockchain_post_wal {
            bc.notify_witness_handoff_ready();
        }
        Ok(finalized)
    })
    .await
    .map_err(|e| {
        ethrex_storage::error::StoreError::Custom(format!(
            "pending canonical WAL finalization task failed: {e}"
        ))
    })?
}

/// Which snap protocol version a snap sync uses for state.
///
/// EIP-8189 has a node use either snap/1 or snap/2 for a state sync, not both.
/// `Auto` picks snap/2 when the pivot is post-Amsterdam and a snap/2 peer
/// connects, and snap/1 otherwise. The other two pin the choice, for operators
/// who need one protocol whatever the peer set looks like.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
pub enum SnapVersion {
    #[default]
    Auto,
    /// snap/1 with trie healing, even on a post-Amsterdam chain.
    V1,
    /// snap/2 with block access lists, and no fallback to snap/1.
    V2,
}

impl std::fmt::Display for SnapVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapVersion::Auto => write!(f, "auto"),
            SnapVersion::V1 => write!(f, "1"),
            SnapVersion::V2 => write!(f, "2"),
        }
    }
}

impl std::str::FromStr for SnapVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(SnapVersion::Auto),
            "1" => Ok(SnapVersion::V1),
            "2" => Ok(SnapVersion::V2),
            other => Err(format!(
                "invalid snap version {other:?}, expected one of auto, 1 or 2"
            )),
        }
    }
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

/// Irrecoverable sync error that stopped the node, set by [`Syncer::start_sync`] before it
/// cancels the node's token.
static FATAL_SYNC_ERROR: OnceLock<String> = OnceLock::new();

/// Returns the irrecoverable sync error that initiated the node shutdown, if any.
/// The node's `main` checks it after the shutdown sequence to exit non-zero.
pub fn fatal_sync_error() -> Option<&'static str> {
    FATAL_SYNC_ERROR.get().map(String::as_str)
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
    /// Set when destructive Snap recovery has begun (durable `SNAP_RECOVERY_IN_PROGRESS_KEY`
    /// committed on disk) and cleared atomically inside the pivot publication commit callback.
    /// Suppresses Snap->Full short-chain fallbacks until Snap finishes publishing a pivot.
    snap_recovery_in_progress: Arc<AtomicBool>,
    /// The snap protocol version state syncs use (`--snap-version`).
    snap_version: SnapVersion,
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
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        peers: PeerHandler,
        snap_enabled: Arc<AtomicBool>,
        snap_permitted: bool,
        snap_version: SnapVersion,
        cancel_token: CancellationToken,
        blockchain: Arc<Blockchain>,
        datadir: PathBuf,
        diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    ) -> Self {
        Self {
            snap_enabled,
            snap_permitted,
            snap_recovery_in_progress: Arc::new(AtomicBool::new(false)),
            snap_version,
            peers,
            cancel_token,
            blockchain,
            datadir,
            diagnostics,
        }
    }

    /// The snap protocol version this syncer's state syncs use.
    pub(crate) fn snap_version(&self) -> SnapVersion {
        self.snap_version
    }

    pub(crate) fn set_snap_recovery_in_progress(&self, active: bool) {
        self.snap_recovery_in_progress
            .store(active, Ordering::Release);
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
        let target = full::SyncTargetGuard::from_epoch(store.fcu_epoch(), sync_head);
        self.start_sync_with_target(sync_head, store, target).await;
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    pub(crate) fn snap_recovery_flag(&self) -> Arc<AtomicBool> {
        self.snap_recovery_in_progress.clone()
    }

    pub(crate) fn datadir(&self) -> &Path {
        &self.datadir
    }

    pub(crate) fn cancel_token(&self) -> &CancellationToken {
        &self.cancel_token
    }

    pub(crate) async fn start_sync_with_target(
        &mut self,
        sync_head: H256,
        store: Store,
        target: full::SyncTargetGuard,
    ) {
        // Keep speculative warm-start paused across the entire sync cycle (full sync,
        // snap/1, and snap/2 download + reconstruction).
        let _sync_fg_guard = self.blockchain.enter_foreground_activity();
        let start_time = Instant::now();
        let sync_fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), SyncError>> + Send + '_>,
        > = Box::pin(self.sync_cycle_with_target(sync_head, store.clone(), target));
        let sync_res = sync_fut.await;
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
                    false if self.cancel_token.is_cancelled() => {
                        // The node is already shutting down (a stopped peer table
                        // actor is the usual cause), so this error is a symptom of
                        // the shutdown, not a new reason for it.
                        debug!(%error, "Sync cycle aborted during shutdown");
                    }
                    false => {
                        // We can't recover this error, so we shut the node down. Cancel
                        // the node's token instead of exiting the process: the shutdown
                        // sequence then flushes the database and stores the known peers
                        // before the node exits non-zero.
                        error!(
                            time_elapsed_s = start_time.elapsed().as_secs(),
                            %sync_head,
                            %error, "Sync cycle failed, shutting down as the error is irrecoverable",
                        );
                        let _ = FATAL_SYNC_ERROR.set(error.to_string());
                        self.cancel_token.cancel();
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
    async fn sync_cycle_with_target(
        &mut self,
        sync_head: H256,
        store: Store,
        target: full::SyncTargetGuard,
    ) -> Result<(), SyncError> {
        // Take picture of the current sync mode, we will update the original value when we need to
        if self.snap_enabled.load(Ordering::Acquire)
            || self.snap_recovery_in_progress.load(Ordering::Acquire)
        {
            // Require an explicit Engine API FCU target matching THIS cycle's target BEFORE
            // running the short-chain probe or fallback: a non-explicit `newPayload` download
            // hint must never disable Snap mode, erase a retained checkpoint, or enter Snap
            // header download (even if an unrelated explicit FCU for another branch raced in).
            {
                let auth_guard = store.lock_fcu().await;
                if !target.is_target_explicit_fcu_under_fcu_lock(&store, &auth_guard) {
                    debug!(
                        %sync_head,
                        "Deferring Snap probe/cycle: active sync target is not an explicit FCU for this target, waiting for explicit FCU"
                    );
                    return Ok(());
                }
            }
            // Probe the sync head's block number before committing to snap sync.
            // On a fresh devnet the chain head may be only a few blocks deep; the
            // existing in-loop `head_close_to_0` guard in `sync_cycle_snap`
            // (snap_sync.rs, same `< MIN_FULL_BLOCKS` check) is only reached
            // after a successful header batch, which can stall when peers are
            // barely synced themselves. Keep the hash-checked header so a fresh
            // snap/1 client can request proofs while it fetches history.
            // Skip the short-chain FullSync pre-check while state-recovery Snap is in progress
            // (a competing branch may diverge below retained state even when the old canonical
            // tip is still extendable).
            let mut target = target;
            let mut sync_head = sync_head;
            let mut probe = None;
            if !self.snap_recovery_in_progress.load(Ordering::Acquire)
                && !store.is_snap_recovery_in_progress()?
            {
                // Bounded re-probe loop: if an advancing FCU at the same `fcu_epoch` arrives
                // while probing a short chain (< MIN_FULL_BLOCKS), re-probe the replacement head
                // directly instead of returning early and starving short-chain FullSync fallback.
                const MAX_SHORT_CHAIN_REPROBES: usize = 3;
                for _ in 0..MAX_SHORT_CHAIN_REPROBES {
                    let Some(probed_header) = probe_sync_head(&mut self.peers, sync_head).await
                    else {
                        break;
                    };
                    let sync_head_number = probed_header.number;
                    probe = Some(probed_header);
                    if sync_head_number >= *MIN_FULL_BLOCKS {
                        break;
                    }
                    if !snap_sync::can_fallback_to_full_sync(
                        &store,
                        sync_head,
                        sync_head_number,
                        self.snap_recovery_in_progress.load(Ordering::Acquire),
                    )? {
                        break;
                    }
                    let _fcu_guard = store.lock_fcu().await;
                    if self.cancel_token.is_cancelled()
                        || self.snap_recovery_in_progress.load(Ordering::Acquire)
                        || store.is_snap_recovery_in_progress()?
                        || store.fcu_epoch() != target.target_fcu_epoch
                    {
                        info!(
                            sync_head_number,
                            %sync_head,
                            "Short-chain Snap->Full fallback superseded during probe; preserving Snap state"
                        );
                        return Ok(());
                    }
                    let (cur_rev, cur_head) = target.current_rev_and_head();
                    if cur_rev != target.target_rev {
                        if !cur_head.is_zero() && target.is_explicit_fcu_under_fcu_lock(&_fcu_guard)
                        {
                            // If the replacement head is already known locally to also sit below
                            // `MIN_FULL_BLOCKS`, proceed directly to FullSync fallback without
                            // requiring an unchanged revision across another network probe.
                            let replacement_known_short = store
                                .get_block_header_by_hash(cur_head)?
                                .is_some_and(|hdr| hdr.number < *MIN_FULL_BLOCKS);
                            target.rebind_target(cur_rev, cur_head);
                            sync_head = cur_head;
                            probe = None;
                            if !replacement_known_short {
                                drop(_fcu_guard);
                                continue;
                            }
                        } else {
                            info!(
                                sync_head_number,
                                %sync_head,
                                "Short-chain Snap->Full fallback superseded during probe; preserving Snap state"
                            );
                            return Ok(());
                        }
                    }
                    info!(
                        sync_head_number,
                        "Sync head below MIN_FULL_BLOCKS ({}), using full sync", *MIN_FULL_BLOCKS
                    );
                    // Clear any stale snap checkpoint BEFORE disabling snap mode so a failed
                    // cleanup never strands `sync_manager.rs` looping FullSync with a live checkpoint.
                    if let Err(e) = store.clear_snap_state_locked(_fcu_guard).await {
                        warn!("Failed to clear stale snap state: {e}");
                        return Err(e.into());
                    }
                    complete_snap_to_full_transition(
                        &self.snap_enabled,
                        Some(&self.snap_recovery_in_progress),
                        &store,
                        &self.blockchain,
                    );
                    return full::sync_cycle_full_with_target(
                        &mut self.peers,
                        self.blockchain.clone(),
                        self.cancel_token.clone(),
                        sync_head,
                        store,
                        &self.diagnostics,
                        target,
                        false,
                    )
                    .await;
                }
            }
            // If an advancing explicit FCU arrived during the short-chain peer probe at the SAME
            // `fcu_epoch`, adopt its latest `(rev, head)` before entering ordinary Snap sync so
            // slow probes do not get rejected on entry and starve Snap synchronization.
            if store.fcu_epoch() == target.target_fcu_epoch {
                let (cur_rev, cur_head) = target.current_rev_and_head();
                if cur_rev != target.target_rev && !cur_head.is_zero() {
                    target.rebind_target(cur_rev, cur_head);
                    sync_head = cur_head;
                    probe = None;
                }
            }
            self.run_snap_cycle(sync_head, store, target, None, false, probe)
                .await
        } else {
            let result = full::sync_cycle_full_with_target(
                &mut self.peers,
                self.blockchain.clone(),
                self.cancel_token.clone(),
                sync_head,
                store.clone(),
                &self.diagnostics,
                target.clone(),
                self.snap_permitted,
            )
            .await;
            if !matches!(result, Err(SyncError::StateUnrecoverable)) {
                return result;
            }
            // Verify OUTSIDE `fcu_lock` that the current sync target is still `sync_head` or
            // positively extends it (so advancing consensus slots never starve Snap recovery,
            // while competing branches are rejected), then revalidate under `Store::lock_fcu`
            // alongside local state BEFORE enabling Snap and raising `store.snap_sync_active`.
            let target = target.with_cancel_token(self.cancel_token.clone());
            let active_guard = {
                let fcu_guard = if let Some(head_number) = target.unrecoverable_head_number() {
                    target
                        .acquire_fcu_if_extending(
                            &store,
                            Some(&mut self.peers),
                            sync_head,
                            head_number,
                        )
                        .await?
                } else {
                    let guard = store.lock_fcu().await;
                    if target.is_replaced_under_fcu_lock(&store, &guard) {
                        None
                    } else {
                        Some(guard)
                    }
                };
                let Some(fcu_guard) = fcu_guard else {
                    info!(
                        %sync_head,
                        target_rev = target.target_rev,
                        target_fcu_epoch = target.target_fcu_epoch,
                        "Sync target superseded before snap escalation; aborting stale recovery"
                    );
                    let _ = store.clear_fullsync_headers().await;
                    return Ok(());
                };
                if !target.is_explicit_fcu_under_fcu_lock(&fcu_guard) {
                    info!(
                        %sync_head,
                        "Skipping destructive Snap escalation for non-explicit newPayload download hint"
                    );
                    drop(fcu_guard);
                    let _ = store.clear_fullsync_headers().await;
                    return Ok(());
                }
                if full::sync_head_executed_verified(&store, sync_head)? {
                    info!(
                        %sync_head,
                        "Sync head became locally executed before snap escalation; skipping snap"
                    );
                    drop(fcu_guard);
                    let _ = store.clear_fullsync_headers().await;
                    return Ok(());
                }
                if let Some(resume_parent_number) = target.unrecoverable_resume_parent()
                    && let Some(parent) = store.get_block_header(resume_parent_number)?
                    && store.can_extend_state_root(parent.state_root)?
                {
                    info!(
                        %sync_head,
                        resume_parent_number,
                        "Resume parent state became reachable before snap escalation; skipping snap"
                    );
                    drop(fcu_guard);
                    let _ = store.clear_fullsync_headers().await;
                    return Ok(());
                }
                if !self.snap_permitted {
                    warn!(
                        %sync_head,
                        "Full sync has no reachable state to resume from, and snap sync is disabled \
                         (--syncmode full). Cannot recover in-protocol without discarding retained \
                         state; operator intervention required (e.g. `ethrex removedb`)."
                    );
                    drop(fcu_guard);
                    let _ = store.clear_fullsync_headers().await;
                    return result;
                }
                warn!(
                    %sync_head,
                    "Full sync has no reachable state to resume from; switching to snap sync"
                );
                // Keep preflight escalation scoped to this target: do NOT flip persistent
                // `snap_enabled` / `snap_recovery_in_progress` until destructive invalidation
                // actually commits `SNAP_RECOVERY_IN_PROGRESS_KEY` on disk, so a competing FCU
                // superseding this target during preflight leaves healthy Full mode intact.
                SnapSyncActiveGuard::activate(store.clone())
            };
            self.run_snap_cycle(sync_head, store, target, Some(active_guard), true, None)
                .await
        }
    }

    /// Runs one snap-sync cycle, enabling snap metrics and `store.snap_sync_active` for its
    /// duration.
    async fn run_snap_cycle(
        &mut self,
        sync_head: H256,
        store: Store,
        target: full::SyncTargetGuard,
        active_guard: Option<SnapSyncActiveGuard>,
        is_escalation_attempt: bool,
        probe: Option<BlockHeader>,
    ) -> Result<(), SyncError> {
        let _active_guard = {
            let _fcu_guard = store.lock_fcu().await;
            if store.fcu_epoch() != target.target_fcu_epoch
                || (!is_escalation_attempt
                    && !self.snap_enabled.load(Ordering::Acquire)
                    && !self.snap_recovery_in_progress.load(Ordering::Acquire))
            {
                info!(
                    %sync_head,
                    expected_fcu_epoch = target.target_fcu_epoch,
                    current_fcu_epoch = store.fcu_epoch(),
                    "Snap cycle superseded before destructive cleanup; aborting"
                );
                drop(_fcu_guard);
                if is_escalation_attempt && !self.snap_recovery_in_progress.load(Ordering::Acquire)
                {
                    let _ = store.clear_fullsync_headers().await;
                }
                return Ok(());
            }
            active_guard.unwrap_or_else(|| SnapSyncActiveGuard::activate(store.clone()))
        };
        // Guard against wiping Snap/2 or Snap/1 staging if a prior canonical WAL sync is still
        // pending (normally finalized at the top of `spawn_sync_loop` independently of sync target).
        if store.is_canonical_wal_sync_pending() {
            return Err(SyncError::Store(StoreError::Custom(
                "cannot start new snap cycle while canonical WAL sync is pending".to_string(),
            )));
        }
        // P1-2 / P1-3 / P1-4: Hold the persistent per-datadir cycle barrier across recursive
        // shutdown-cancellable directory cleanup so external future cancellation can never detach
        // unguarded filesystem deletion into the next cycle's staging initialization.
        wait_for_snap_cycle_barrier(&self.datadir).await;
        let cleanup_guard = snap_cycle_barrier(&self.datadir).read_owned().await;
        let datadir_for_cleanup = self.datadir.clone();
        let cleanup_cancel = self.cancel_token.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _guard = cleanup_guard;
            delete_leaves_folder_cancellable(&datadir_for_cleanup, &cleanup_cancel);
        })
        .await;
        METRICS.enable().await;
        let sync_cycle_result = snap_sync::sync_cycle_snap_with_target(
            &mut self.peers,
            self.blockchain.clone(),
            self.snap_enabled.clone(),
            self.snap_recovery_in_progress.clone(),
            is_escalation_attempt,
            self.snap_version,
            self.cancel_token.clone(),
            sync_head,
            probe,
            store,
            &self.datadir,
            &self.diagnostics,
            target,
        )
        .await;
        if !self.snap_enabled.load(Ordering::Acquire)
            && !self.snap_recovery_in_progress.load(Ordering::Acquire)
        {
            self.blockchain.set_state_sync_active(false);
            self.blockchain.set_state_sync_needs_trie_nodes(false);
        }
        METRICS.disable().await;
        sync_cycle_result
    }
}

/// RAII guard keeping `store.is_snap_sync_active()` true for the duration of an active Snap
/// cycle or Full->Snap escalation, and resetting it on exit, cancellation, or panic.
struct SnapSyncActiveGuard(Store);

impl SnapSyncActiveGuard {
    fn activate(store: Store) -> Self {
        store.set_snap_sync_active(true);
        Self(store)
    }
}

impl Drop for SnapSyncActiveGuard {
    fn drop(&mut self) {
        self.0.set_snap_sync_active(false);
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

#[cfg(test)]
tokio::task_local! {
    /// Lets the first pivot expire before bulk storage starts on it.
    pub(crate) static BULK_STORAGE_DELAY: std::time::Duration;
}

/// Kills the process with SIGKILL when a crash-recovery test asked for it at this `point`.
#[cfg(test)]
pub(crate) fn crash_point(point: &str) {
    // Points that were passed, for the test to check.
    if let Ok(path) = std::env::var("ETHREX_SNAP_POINT_LOG")
        && let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = std::io::Write::write_all(&mut log, format!("{point}\n").as_bytes());
    }
    if std::env::var("ETHREX_SNAP_CRASH_POINT").is_ok_and(|armed| armed == point) {
        let pid = std::process::id().to_string();
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid])
            .status();
        loop {
            std::thread::park();
        }
    }
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn crash_point(_point: &str) {}

type SnapCycleGuard = Arc<tokio::sync::OwnedRwLockReadGuard<()>>;

tokio::task_local! {
    // Only the foreground heal inherits the overlap's guard. Detached blocking work clones it.
    static HEAL_CYCLE_GUARD: SnapCycleGuard;
}

async fn snap_cycle_read(datadir: &Path) -> SnapCycleGuard {
    let barrier = snap_cycle_barrier(datadir);
    if let Ok(guard) = HEAL_CYCLE_GUARD.try_with(Arc::clone)
        && Arc::ptr_eq(tokio::sync::OwnedRwLockReadGuard::rwlock(&guard), &barrier)
    {
        return guard;
    }
    Arc::new(barrier.read_owned().await)
}

/// Wait until all background builders and shard writers from any prior cycle on `datadir` exit.
pub(crate) async fn wait_for_snap_cycle_barrier(datadir: &Path) {
    let barrier = snap_cycle_barrier(datadir);
    let _guard = barrier.write_owned().await;
}

/// Removes `dir` under the persistent per-datadir cycle barrier using shutdown-cancellable,
/// no-follow directory-handle traversal so external future cancellation can never detach
/// unguarded deletion into the next cycle and SIGTERM never blocks Tokio shutdown.
pub(crate) async fn remove_dir_under_cycle_barrier_cancellable(
    dir: PathBuf,
    cancel: CancellationToken,
) -> Result<(), SyncError> {
    let barrier = snap_cycle_barrier(dir.parent().unwrap_or(&dir));
    let guard = barrier.read_owned().await;
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        let _guard = guard;
        if cancel.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        match ethrex_storage::remove_dir_all_cancellable_nofollow(&dir, || cancel.is_cancelled()) {
            Ok(false) if cancel.is_cancelled() => return Err(SyncError::TargetSuperseded),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(SyncError::Store(StoreError::Custom(format!(
                    "remove directory {}: {err}",
                    dir.display()
                ))));
            }
        }
        Ok(())
    })
    .await??;
    Ok(())
}

static SNAP_STORAGE_RESPONSE_BUDGETS: LazyLock<
    std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Semaphore>>>,
> = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Shared per-datadir storage response budget (`893 MiB` in 64 KiB permits) shared across initial
/// bulk ingestion, pivot rotations, post-heal recovery rounds, and cycle retries so late decoded
/// frames still draining from connection mailboxes count against the next round's budget (P1-3).
pub(crate) fn snap_storage_response_budget(datadir: &Path) -> Arc<tokio::sync::Semaphore> {
    let key = normalize_barrier_path(datadir);
    let mut map = SNAP_STORAGE_RESPONSE_BUDGETS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| {
        Arc::new(tokio::sync::Semaphore::new(
            storage_ingest::STORAGE_RESPONSE_BUDGET_PERMITS,
        ))
    }))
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

/// Hard in-RAM ceiling on `AccountStorageRoots::healed_accounts` across ALL phases (state heal,
/// reconciliation, sliding-window bulk storage, and final healing). Any overflow beyond this bound
/// spills sequentially with its 1-byte auxiliary provenance flags (`33 bytes/entry`) to
/// `healed_accounts_overflow.bin` so both `healed_accounts` and `account_flags` stay strictly
/// bounded in RAM with zero dropped accounts (P1-3 + P1-4 + P1-5).
pub const MAX_HEALED_ACCOUNTS_RAM: usize = 1_000_000;

const HEALED_OVERFLOW_RECORD_BYTES: usize = 33;

/// Disk-backed overflow queue for `AccountStorageRoots::healed_accounts` and their packed
/// auxiliary bitflags. Never created during normal Mainnet syncs (`healed_accounts` stays far
/// below `MAX_HEALED_ACCOUNTS_RAM`); activates only if a state-heal pass mutates `> 1,000,000`
/// behind-cursor or previously-verified contracts.
#[derive(Debug, Default)]
struct HealedAccountsOverflow {
    path: Option<std::path::PathBuf>,
    writer: Option<std::io::BufWriter<std::fs::File>>,
    count: usize,
    io_error: Option<String>,
}

impl Drop for HealedAccountsOverflow {
    fn drop(&mut self) {
        self.writer = None;
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(path.with_extension("bin.tmp"));
        }
    }
}

impl HealedAccountsOverflow {
    fn set_dir(&mut self, dir: &std::path::Path) {
        self.writer = None;
        let path = dir.join("healed_accounts_overflow.bin");
        let tmp_path = path.with_extension("bin.tmp");
        self.io_error = None;
        for stale in [&path, &tmp_path] {
            if let Err(err) = std::fs::remove_file(stale)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                self.io_error = Some(format!(
                    "remove stale healed overflow {}: {err}",
                    stale.display()
                ));
            }
        }
        self.path = Some(path);
        self.count = 0;
    }

    fn clear(&mut self) -> std::io::Result<()> {
        self.writer = None;
        if let Some(path) = &self.path {
            let tmp_path = path.with_extension("bin.tmp");
            for stale in [path, &tmp_path] {
                if let Err(err) = std::fs::remove_file(stale)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    self.io_error =
                        Some(format!("clear healed overflow {}: {err}", stale.display()));
                    return Err(err);
                }
            }
        }
        self.count = 0;
        self.io_error = None;
        Ok(())
    }

    fn push(&mut self, account_hash: H256, flags: u8) -> bool {
        let Some(path) = self.path.clone() else {
            return false;
        };
        if self.io_error.is_some() {
            return true;
        }
        if self.writer.is_none() {
            // P1-3: Create the spill directory fallibly before opening the overflow file (the
            // directory may not yet exist if no verified-root shard has spilled yet).
            if let Some(parent) = path.parent()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                self.io_error = Some(format!(
                    "create healed overflow dir {}: {err}",
                    parent.display()
                ));
                return true;
            }
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                Ok(file) => {
                    self.writer = Some(std::io::BufWriter::with_capacity(64 * 1024, file));
                }
                Err(err) => {
                    self.io_error = Some(format!("open healed overflow {}: {err}", path.display()));
                    return true;
                }
            }
        }
        if let Some(writer) = self.writer.as_mut() {
            use std::io::Write as _;
            let mut rec = [0u8; HEALED_OVERFLOW_RECORD_BYTES];
            let (hash_dst, flag_dst) = rec.split_at_mut(32);
            hash_dst.copy_from_slice(account_hash.as_bytes());
            if let Some(slot) = flag_dst.first_mut() {
                *slot = flags;
            }
            if let Err(err) = writer.write_all(&rec) {
                self.io_error = Some(format!("write healed overflow {}: {err}", path.display()));
                self.writer = None;
            } else {
                self.count = self.count.saturating_add(1);
            }
        }
        true
    }

    fn check_healthy(&self) -> std::io::Result<()> {
        if let Some(msg) = &self.io_error {
            return Err(std::io::Error::other(msg.clone()));
        }
        Ok(())
    }

    /// Stream spilled `(account_hash, flags)` records back into `healed_accounts` and
    /// `account_flags` up to `ram_cap`.
    ///
    /// P1-4: Validates that the overflow file exists and contains EXACTLY `self.count` complete
    /// 33-byte records with zero trailing bytes BEFORE committing in-memory updates or replacing
    /// the original overflow file — missing or truncated files latch `io_error` and return `Err`.
    #[allow(clippy::too_many_arguments)]
    fn refill_into(
        &mut self,
        healed_accounts: &mut HashSet<H256>,
        incomplete_bulk_accounts: &mut HashSet<H256>,
        account_flags: &mut rustc_hash::FxHashMap<H256, u8>,
        persisted_storage_count: &mut usize,
        post_heal_deferred_count: &mut usize,
        verified_roots: &verified_roots::VerifiedStorageRoots,
        ram_cap: usize,
        deferred_cap: usize,
    ) -> std::io::Result<usize> {
        self.check_healthy()?;
        if let Some(mut writer) = self.writer.take() {
            use std::io::Write as _;
            if let Err(err) = writer.flush() {
                self.io_error = Some(format!("flush healed overflow: {err}"));
                return Err(err);
            }
        }
        if self.count == 0 {
            return Ok(0);
        }
        let Some(path) = self.path.clone() else {
            let err = std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "healed overflow path missing with non-zero record count",
            );
            self.io_error = Some(err.to_string());
            return Err(err);
        };

        use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
        let file = std::fs::File::open(&path).inspect_err(|err| {
            self.io_error = Some(format!("open healed overflow {}: {err}", path.display()));
        })?;
        let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
        let expected_records = self.count;
        // P1-1 + P2-1: Strictly `O(ram_cap)` two-pass streaming refill with ZERO unbounded
        // auxiliary sets AND 100% atomic per-account flag aggregation across ALL records in ANY
        // order (both `ram_cap` and `deferred_cap` boundaries)!
        //
        // Pass 1: Scan all `expected_records`, verify exact EOF, admit at most `ram_cap` new
        // distinct accounts (+ already-in-RAM `healed_accounts`) into `staged`, and merge ALL
        // flags across every occurrence of every candidate account in the entire file.
        let mut staged: rustc_hash::FxHashMap<H256, u8> = rustc_hash::FxHashMap::default();
        let mut new_staged_count = 0usize;
        let mut rec = [0u8; HEALED_OVERFLOW_RECORD_BYTES];

        for idx in 0..expected_records {
            if let Err(err) = reader.read_exact(&mut rec) {
                let msg =
                    format!("truncated healed overflow at record {idx}/{expected_records}: {err}");
                self.io_error = Some(msg.clone());
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, msg));
            }
            let (hash_bytes, flag_slice) = rec.split_at(32);
            let acct = H256::from_slice(hash_bytes);
            let flags = flag_slice.first().copied().unwrap_or(0);
            if let Some(existing) = staged.get_mut(&acct) {
                *existing = merge_account_flags(*existing, flags);
            } else if healed_accounts.contains(&acct) {
                staged.insert(acct, flags);
            } else if healed_accounts.len().saturating_add(new_staged_count) < ram_cap {
                staged.insert(acct, flags);
                new_staged_count = new_staged_count.saturating_add(1);
            }
        }

        // Verify exact EOF (no trailing garbage or partial extra record) BEFORE rewriting anything.
        let mut trailing = [0u8; 1];
        match reader.read(&mut trailing) {
            Ok(0) => {}
            Ok(_) => {
                let msg = format!(
                    "healed overflow has trailing bytes beyond expected {expected_records} records"
                );
                self.io_error = Some(msg.clone());
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, msg));
            }
            Err(err) => {
                self.io_error = Some(format!("verify healed overflow EOF: {err}"));
                return Err(err);
            }
        }

        // Enforce `deferred_cap` atomically against the COMPLETE merged flags for each candidate.
        // Rejected candidates stay intact on disk in Pass 2 and NEVER free slots for partial later
        // accounts (eliminating split provenance across RAM/disk boundaries, P2-1!).
        let mut staged_deferred_count = 0usize;
        staged.retain(|acct, flags| {
            let adds_deferred = (*flags & FLAG_POST_HEAL_DEFERRED) != 0
                && !account_flags
                    .get(acct)
                    .is_some_and(|&f| (f & FLAG_POST_HEAL_DEFERRED) != 0);
            if adds_deferred {
                if post_heal_deferred_count.saturating_add(staged_deferred_count) < deferred_cap {
                    staged_deferred_count = staged_deferred_count.saturating_add(1);
                    true
                } else {
                    false
                }
            } else {
                true
            }
        });

        // Fast path: if every candidate was held back by `deferred_cap`, skip Pass 2 rewrite!
        if staged.is_empty() {
            return Ok(0);
        }

        // Pass 2: Rewind to offset 0 and stream every non-admitted record straight to `tmp_path`
        // with O(1) memory, keeping every rejected account's full record sequence intact on disk.
        if let Err(err) = reader.seek(SeekFrom::Start(0)) {
            self.io_error = Some(format!("rewind healed overflow: {err}"));
            return Err(err);
        }
        let tmp_path = path.with_extension("bin.tmp");
        let mut tmp_writer: Option<std::io::BufWriter<std::fs::File>> = None;
        let mut remaining = 0usize;
        for idx in 0..expected_records {
            if let Err(err) = reader.read_exact(&mut rec) {
                drop(tmp_writer);
                let _ = std::fs::remove_file(&tmp_path);
                let msg = format!(
                    "truncated healed overflow on rewrite pass at record {idx}/{expected_records}: {err}"
                );
                self.io_error = Some(msg.clone());
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, msg));
            }
            let (hash_bytes, _) = rec.split_at(32);
            let acct = H256::from_slice(hash_bytes);
            if !staged.contains_key(&acct) {
                let w = if let Some(existing_w) = tmp_writer.as_mut() {
                    existing_w
                } else {
                    let f = std::fs::File::create(&tmp_path).inspect_err(|err| {
                        self.io_error = Some(format!("create healed overflow tmp: {err}"));
                    })?;
                    tmp_writer.insert(std::io::BufWriter::with_capacity(64 * 1024, f))
                };
                if let Err(err) = w.write_all(&rec) {
                    drop(tmp_writer);
                    let _ = std::fs::remove_file(&tmp_path);
                    self.io_error = Some(format!("write healed overflow tmp: {err}"));
                    return Err(err);
                }
                remaining = remaining.saturating_add(1);
            }
        }
        drop(reader);

        // P2-3 + P2-4: Resolve fallible verified-root membership via sorted shard-batched
        // sequential merge-scans (ONE 64 KiB BufReader pass per shard instead of 1M random 16 KiB
        // point reads!) BEFORE replacing/removing the original overflow file or mutating state!
        let mut by_shard: [Vec<H256>; crate::sync::flat_staging::SHARD_COUNT] = Default::default();
        for &acct in staged.keys() {
            let s = crate::sync::flat_staging::shard_for_account(acct);
            if let Some(bucket) = by_shard.get_mut(s) {
                bucket.push(acct);
            }
        }
        let mut already_verified: rustc_hash::FxHashSet<H256> = rustc_hash::FxHashSet::default();
        for (shard_idx, mut keys) in by_shard.into_iter().enumerate() {
            if keys.is_empty() {
                continue;
            }
            keys.sort_unstable();
            match verified_roots.try_lookup_sorted_shard_keys(shard_idx, &keys) {
                Ok(matches) => {
                    for (acct, root_opt) in keys.into_iter().zip(matches) {
                        if root_opt.is_some() {
                            already_verified.insert(acct);
                        }
                    }
                }
                Err(err) => {
                    drop(tmp_writer);
                    let _ = std::fs::remove_file(&tmp_path);
                    self.io_error = Some(format!(
                        "verify root shard {shard_idx} membership during overflow refill: {err}"
                    ));
                    return Err(err);
                }
            }
        }

        if let Some(mut w) = tmp_writer {
            if let Err(err) = w.flush() {
                drop(w);
                let _ = std::fs::remove_file(&tmp_path);
                self.io_error = Some(format!("flush healed overflow tmp: {err}"));
                return Err(err);
            }
            drop(w);
            if let Err(err) = std::fs::rename(&tmp_path, &path) {
                let _ = std::fs::remove_file(&tmp_path);
                self.io_error = Some(format!("rename healed overflow tmp: {err}"));
                return Err(err);
            }
            self.count = remaining;
        } else {
            // P2-5: Propagate non-NotFound removal failures BEFORE resetting `self.count = 0` so
            // a stale file can never be appended onto on a subsequent spill.
            if let Err(err) = std::fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                self.io_error = Some(format!("remove consumed healed overflow: {err}"));
                return Err(err);
            }
            let _ = std::fs::remove_file(&tmp_path);
            self.count = 0;
        }

        let mut loaded = 0usize;
        for (acct, raw_flags) in staged {
            if healed_accounts.insert(acct) {
                loaded = loaded.saturating_add(1);
            }
            // P2-2 + P2-1: Skip resurrecting stale auxiliary flags or incomplete markers for
            // accounts that already achieved verified storage while spilled.
            if already_verified.contains(&acct) {
                continue;
            }
            let was_incomplete_in_record = (raw_flags & FLAG_OVERFLOW_INCOMPLETE_BULK) != 0;
            let clean_flags = raw_flags & !FLAG_OVERFLOW_INCOMPLETE_BULK;
            if was_incomplete_in_record {
                incomplete_bulk_accounts.insert(acct);
            }
            if clean_flags != 0 {
                let entry = account_flags.entry(acct).or_insert(0);
                let had_persisted = (*entry & FLAG_PERSISTED_STORAGE) != 0;
                let had_deferred = (*entry & FLAG_POST_HEAL_DEFERRED) != 0;
                *entry = merge_account_flags(*entry, clean_flags);
                if !had_persisted && (*entry & FLAG_PERSISTED_STORAGE) != 0 {
                    *persisted_storage_count = persisted_storage_count.saturating_add(1);
                }
                if !had_deferred && (*entry & FLAG_POST_HEAL_DEFERRED) != 0 {
                    *post_heal_deferred_count = post_heal_deferred_count.saturating_add(1);
                }
            }
        }
        Ok(loaded)
    }
}

/// Shared storage-response budget wrapper supporting `#[derive(Default)]` on [`AccountStorageRoots`]
/// while allowing pipeline callers to attach the long-lived per-datadir budget semaphore (P1-3).
#[derive(Debug, Clone)]
pub(crate) struct StorageResponseBudget(pub(crate) Arc<tokio::sync::Semaphore>);

impl Default for StorageResponseBudget {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::Semaphore::new(
            storage_ingest::STORAGE_RESPONSE_BUDGET_PERMITS,
        )))
    }
}

#[derive(Debug, Default)]
#[allow(clippy::type_complexity)]
/// We store for optimization the accounts that need to heal storage
pub struct AccountStorageRoots {
    /// The accounts that have not been healed are guaranteed to have the original storage root
    /// we can read this storage root
    pub accounts_with_storage_root: BTreeMap<H256, (Option<H256>, Vec<(H256, H256)>)>,
    /// If an account has been healed, it may return to a previous state, so we just store the account
    /// in a hashset (bounded to `<= MAX_HEALED_ACCOUNTS_RAM` via `healed_overflow`).
    pub healed_accounts: HashSet<H256>,
    /// Accounts whose full storage has been cryptographically verified for the recorded
    /// `storage_root`. Backed by a 16-shard disk-spillable map so 30M+ Mainnet contracts stay
    /// strictly bounded in RAM (~132 MiB hot ceiling, zero 6 GiB HashMap reallocation cliff).
    pub verified_storage_roots: verified_roots::VerifiedStorageRoots,
    /// Number of contract storage fetches/heals skipped because their `storage_root`
    /// remained unchanged across a pivot move.
    pub reused_storage_accounts: u64,
    /// Accounts whose bulk `GetStorageRanges` download was deferred or interrupted before
    /// completion (0 local slots or incomplete partial intervals). Routed back to fast
    /// `GetStorageRanges` after State Healing refreshes their pivot `storage_root` instead
    /// of downloading millions of slots via `GetTrieNodes`.
    pub incomplete_bulk_accounts: HashSet<H256>,
    /// Compact per-account bitflags packing:
    /// - bit 0 (`0x01`): `delta_heal_eligible` (complete storage base on disk; route to delta heal
    ///   across arbitrary P0 -> P1 -> P2 rotations instead of bulk re-download),
    /// - bit 1 (`0x02`): `persisted_storage` (previously verified on disk; permanently disqualifies
    ///   from clean-empty multi-interval promotion),
    /// - bit 2 (`0x04`): `post_heal_deferred` (explicitly transferred out of initial bulk to
    ///   post-heal recovery; bounded to `<= 250_000` accounts),
    /// - bits 3..=4 (`0x18`): bounded cross-pivot retry counter (`0..=3`) for interrupted memory
    ///   downloads so perpetually mutating mega-contracts cannot starve `disk_cursor`.
    ///
    /// When `healed_accounts` overflows to disk, excess entries' flags are popped out of this map
    /// and persisted alongside them in `healed_overflow` (33 B/record) so this map stays bounded!
    pub account_flags: rustc_hash::FxHashMap<H256, u8>,
    /// Exact count of in-RAM entries with `FLAG_POST_HEAL_DEFERRED` set (including spilled
    /// deferred entries so the 250k deferred cap cannot be bypassed by spilling).
    pub post_heal_deferred_count: usize,
    /// Exact count of in-RAM entries with `FLAG_PERSISTED_STORAGE` set.
    pub persisted_storage_count: usize,
    /// Conservative 1-byte latch set if any entry carrying `FLAG_PERSISTED_STORAGE` was spilled
    /// to `healed_overflow`: guarantees `is_persisted_storage` / `has_any_persisted_storage` never
    /// produce a false negative while spilled persisted storage exists (P1-5).
    pub persisted_storage_overflowed: bool,
    /// Optional active `StagingPendingStorageCursor` per-shard bounds
    /// `(shard_next_keys, allow_empty_ahead_skip)` set during mid-storage state healing so
    /// untouched ahead-of-cursor accounts are NOT inserted into `healed_accounts` only to be
    /// discarded during reconciliation (P1-3).
    pub(crate) initial_bulk_cursor:
        Option<([Option<H256>; crate::sync::flat_staging::SHARD_COUNT], bool)>,
    /// Disk-backed overflow spill if `healed_accounts` ever reaches `MAX_HEALED_ACCOUNTS_RAM`.
    healed_overflow: HealedAccountsOverflow,
    /// Shared storage response-memory semaphore persisted across bulk rounds, pivot rotations,
    /// and recovery rounds (P1-3).
    pub(crate) storage_response_budget: StorageResponseBudget,
}

const FLAG_DELTA_HEAL_ELIGIBLE: u8 = 0x01;
const FLAG_PERSISTED_STORAGE: u8 = 0x02;
const FLAG_POST_HEAL_DEFERRED: u8 = 0x04;
const FLAG_RETRY_SHIFT: u8 = 3;
const FLAG_RETRY_MASK: u8 = 0x18;
/// Stored only inside `HealedAccountsOverflow` 33-byte records (never in RAM `account_flags`) so
/// `incomplete_bulk_accounts` is popped out of RAM on spill and restored on refill (P1-2).
const FLAG_OVERFLOW_INCOMPLETE_BULK: u8 = 0x20;
/// Bit 6 (`0x40`): account exhausted global bulk storage redownload retries (spilled & restored
/// alongside `healed_accounts` so `bulk_exhausted` stays bounded in RAM, P1-3).
const FLAG_BULK_EXHAUSTED: u8 = 0x40;
/// Bit 7 (`0x80`): account hit the heavy-escalation cap (`>= 2` escalations; spilled & restored
/// alongside `healed_accounts` so `heavy_escalation_count` stays bounded in RAM, P1-3).
const FLAG_HEAVY_EXHAUSTED: u8 = 0x80;

/// Combine two packed flag bytes safely: single-bit flags merge with bitwise OR while the 2-bit
/// retry counter (`FLAG_RETRY_MASK`) merges via `.max()` so `1 | 2` never becomes `3` (P2-2).
#[inline]
fn merge_account_flags(a: u8, b: u8) -> u8 {
    let single_bits = (a | b) & !FLAG_RETRY_MASK;
    let retry_a = (a & FLAG_RETRY_MASK) >> FLAG_RETRY_SHIFT;
    let retry_b = (b & FLAG_RETRY_MASK) >> FLAG_RETRY_SHIFT;
    single_bits | (retry_a.max(retry_b) << FLAG_RETRY_SHIFT)
}

impl AccountStorageRoots {
    pub fn set_storage_response_budget(&mut self, sem: Arc<tokio::sync::Semaphore>) {
        self.storage_response_budget = StorageResponseBudget(sem);
    }

    #[inline]
    pub fn is_delta_heal_eligible(&self, account_hash: &H256) -> bool {
        self.account_flags
            .get(account_hash)
            .is_some_and(|&f| (f & FLAG_DELTA_HEAL_ELIGIBLE) != 0)
    }

    #[inline]
    pub fn mark_delta_heal_eligible(&mut self, account_hash: H256) {
        let entry = self.account_flags.entry(account_hash).or_insert(0);
        *entry |= FLAG_DELTA_HEAL_ELIGIBLE;
    }

    #[inline]
    pub fn clear_delta_heal_eligible(&mut self, account_hash: &H256) {
        if let Some(flags) = self.account_flags.get_mut(account_hash) {
            *flags &= !FLAG_DELTA_HEAL_ELIGIBLE;
            if *flags == 0 {
                self.account_flags.remove(account_hash);
            }
        }
    }

    #[inline]
    pub fn is_persisted_storage(&self, account_hash: &H256) -> bool {
        self.persisted_storage_overflowed
            || self
                .account_flags
                .get(account_hash)
                .is_some_and(|&f| (f & FLAG_PERSISTED_STORAGE) != 0)
    }

    #[inline]
    pub fn has_any_persisted_storage(&self) -> bool {
        self.persisted_storage_overflowed || self.persisted_storage_count > 0
    }

    #[inline]
    pub fn mark_persisted_storage(&mut self, account_hash: H256) {
        let entry = self.account_flags.entry(account_hash).or_insert(0);
        if (*entry & FLAG_PERSISTED_STORAGE) == 0 {
            *entry |= FLAG_PERSISTED_STORAGE;
            self.persisted_storage_count = self.persisted_storage_count.saturating_add(1);
        }
    }

    #[inline]
    pub fn clear_persisted_storage(&mut self, account_hash: &H256) {
        if let Some(flags) = self.account_flags.get_mut(account_hash) {
            if (*flags & FLAG_PERSISTED_STORAGE) != 0 {
                *flags &= !FLAG_PERSISTED_STORAGE;
                self.persisted_storage_count = self.persisted_storage_count.saturating_sub(1);
            }
            if *flags == 0 {
                self.account_flags.remove(account_hash);
            }
        }
    }

    #[inline]
    pub fn is_post_heal_deferred(&self, account_hash: &H256) -> bool {
        self.account_flags
            .get(account_hash)
            .is_some_and(|&f| (f & FLAG_POST_HEAL_DEFERRED) != 0)
    }

    #[inline]
    pub fn mark_post_heal_deferred(&mut self, account_hash: H256) {
        let entry = self.account_flags.entry(account_hash).or_insert(0);
        if (*entry & FLAG_POST_HEAL_DEFERRED) == 0 {
            *entry |= FLAG_POST_HEAL_DEFERRED;
            self.post_heal_deferred_count = self.post_heal_deferred_count.saturating_add(1);
        }
    }

    #[inline]
    pub fn clear_post_heal_deferred(&mut self, account_hash: &H256) {
        if let Some(flags) = self.account_flags.get_mut(account_hash) {
            if (*flags & FLAG_POST_HEAL_DEFERRED) != 0 {
                *flags &= !FLAG_POST_HEAL_DEFERRED;
                self.post_heal_deferred_count = self.post_heal_deferred_count.saturating_sub(1);
            }
            if *flags == 0 {
                self.account_flags.remove(account_hash);
            }
        }
    }

    /// Increment the bounded cross-pivot retry counter (`0..=3`) and return the updated value.
    #[inline]
    pub fn increment_cross_pivot_retry(&mut self, account_hash: H256) -> u8 {
        let entry = self.account_flags.entry(account_hash).or_insert(0);
        let cur = (*entry & FLAG_RETRY_MASK) >> FLAG_RETRY_SHIFT;
        let next = cur.saturating_add(1).min(3);
        *entry = (*entry & !FLAG_RETRY_MASK) | (next << FLAG_RETRY_SHIFT);
        next
    }

    #[inline]
    pub fn clear_cross_pivot_retry(&mut self, account_hash: &H256) {
        if let Some(flags) = self.account_flags.get_mut(account_hash) {
            *flags &= !FLAG_RETRY_MASK;
            if *flags == 0 {
                self.account_flags.remove(account_hash);
            }
        }
    }

    pub fn clear_auxiliary_flags(&mut self) {
        self.account_flags = rustc_hash::FxHashMap::default();
        self.post_heal_deferred_count = 0;
        self.persisted_storage_count = 0;
        self.persisted_storage_overflowed = false;
    }

    /// Reset ALL tracking collections, auxiliary flags, deferred counters, and overflow spill
    /// files when state healing clears the entire account state to `EMPTY_TRIE_HASH` (P2-3).
    pub fn clear_all_for_empty_state(&mut self) -> std::io::Result<()> {
        self.accounts_with_storage_root.clear();
        self.healed_accounts.clear();
        self.incomplete_bulk_accounts.clear();
        self.verified_storage_roots.clear();
        self.clear_auxiliary_flags();
        self.healed_overflow.clear()
    }

    /// Returns `true` if `account_hash` already has verified storage matching `storage_root`.
    #[inline]
    pub fn is_verified_for_root(&self, account_hash: H256, storage_root: H256) -> bool {
        self.verified_storage_roots.get(&account_hash) == Some(storage_root)
    }

    #[inline]
    pub fn mark_bulk_exhausted(&mut self, account_hash: H256) {
        let entry = self.account_flags.entry(account_hash).or_insert(0);
        *entry |= FLAG_BULK_EXHAUSTED;
    }

    #[inline]
    pub fn is_bulk_exhausted(&self, account_hash: &H256) -> bool {
        self.account_flags
            .get(account_hash)
            .is_some_and(|&f| (f & FLAG_BULK_EXHAUSTED) != 0)
    }

    #[inline]
    pub fn mark_heavy_exhausted(&mut self, account_hash: H256) {
        let entry = self.account_flags.entry(account_hash).or_insert(0);
        *entry |= FLAG_HEAVY_EXHAUSTED;
    }

    #[inline]
    pub fn is_heavy_exhausted(&self, account_hash: &H256) -> bool {
        self.account_flags
            .get(account_hash)
            .is_some_and(|&f| (f & FLAG_HEAVY_EXHAUSTED) != 0)
    }

    #[inline]
    pub fn clear_exhaustion_flags(&mut self, account_hash: &H256) {
        if let Some(flags) = self.account_flags.get_mut(account_hash) {
            *flags &= !(FLAG_BULK_EXHAUSTED | FLAG_HEAVY_EXHAUSTED);
            if *flags == 0 {
                self.account_flags.remove(account_hash);
            }
        }
    }

    /// Record that `account_hash`'s full storage has been verified against `storage_root`.
    /// Retires `FLAG_PERSISTED_STORAGE` once durable verification supersedes it so auxiliary
    /// provenance never grows with the cumulative 30M verified contract population (P1-6):
    /// any subsequent invalidation/deletion/mismatch automatically restores `FLAG_PERSISTED_STORAGE`
    /// upon removing the entry from `verified_storage_roots`.
    #[inline]
    pub fn record_verified_storage_root(&mut self, account_hash: H256, storage_root: H256) {
        self.incomplete_bulk_accounts.remove(&account_hash);
        self.clear_delta_heal_eligible(&account_hash);
        self.clear_persisted_storage(&account_hash);
        self.clear_post_heal_deferred(&account_hash);
        self.clear_cross_pivot_retry(&account_hash);
        self.clear_exhaustion_flags(&account_hash);
        self.verified_storage_roots
            .insert_no_prev(account_hash, storage_root);
    }

    /// Increment the counter of contracts reused across a pivot update.
    #[inline]
    pub fn record_reused_storage(&mut self) {
        self.reused_storage_accounts = self.reused_storage_accounts.saturating_add(1);
    }

    /// Configure the spill directory for BOTH `verified_storage_roots` and `healed_overflow`.
    pub fn set_spill_dir(&mut self, dir: std::path::PathBuf) {
        self.healed_overflow.set_dir(&dir);
        self.verified_storage_roots.set_spill_dir(dir);
    }

    /// Insert `account_hash` into `healed_accounts`, spilling to disk (along with its packed
    /// `account_flags` byte AND `incomplete_bulk_accounts` membership!) if `healed_accounts` has
    /// reached `MAX_HEALED_ACCOUNTS_RAM` so `healed_accounts`, `incomplete_bulk_accounts`, and
    /// `account_flags` all stay strictly bounded in RAM (P1-2 + P1-3 + P1-5).
    #[inline]
    pub fn insert_healed_account(&mut self, account_hash: H256) {
        if self.healed_accounts.contains(&account_hash) {
            return;
        }
        if self.healed_accounts.len() < MAX_HEALED_ACCOUNTS_RAM {
            self.healed_accounts.insert(account_hash);
        } else {
            let mut flags = self.account_flags.remove(&account_hash).unwrap_or(0);
            let was_incomplete = self.incomplete_bulk_accounts.remove(&account_hash);
            if was_incomplete {
                flags |= FLAG_OVERFLOW_INCOMPLETE_BULK;
            }
            if self.healed_overflow.push(account_hash, flags) {
                if (flags & FLAG_PERSISTED_STORAGE) != 0 {
                    self.persisted_storage_count = self.persisted_storage_count.saturating_sub(1);
                    self.persisted_storage_overflowed = true;
                }
                if (flags & FLAG_POST_HEAL_DEFERRED) != 0 {
                    self.post_heal_deferred_count = self.post_heal_deferred_count.saturating_sub(1);
                }
            } else {
                // Spill directory not configured (e.g. legacy non-flat path or unit test):
                // restore flags + incomplete marker and retain in RAM.
                if was_incomplete {
                    self.incomplete_bulk_accounts.insert(account_hash);
                }
                let clean_flags = flags & !FLAG_OVERFLOW_INCOMPLETE_BULK;
                if clean_flags != 0 {
                    self.account_flags.insert(account_hash, clean_flags);
                }
                self.healed_accounts.insert(account_hash);
            }
        }
    }

    #[inline]
    pub fn has_healed_overflow(&self) -> bool {
        self.healed_overflow.count > 0
    }

    #[inline]
    pub fn has_pending_healed_accounts(&self) -> bool {
        !self.healed_accounts.is_empty() || self.healed_overflow.count > 0
    }

    /// Stream spilled overflow `(account_hash, flags)` records back into `healed_accounts`,
    /// `incomplete_bulk_accounts`, and `account_flags` up to `MAX_HEALED_ACCOUNTS_RAM` while
    /// strictly enforcing `MAX_POST_HEAL_DEFERRED_ACCOUNTS` (`250,000`) on in-RAM deferred entries
    /// (P2-3).
    pub fn refill_healed_accounts_from_overflow(&mut self) -> std::io::Result<usize> {
        self.healed_overflow.refill_into(
            &mut self.healed_accounts,
            &mut self.incomplete_bulk_accounts,
            &mut self.account_flags,
            &mut self.persisted_storage_count,
            &mut self.post_heal_deferred_count,
            &self.verified_storage_roots,
            MAX_HEALED_ACCOUNTS_RAM,
            crate::sync::storage_ingest::MAX_POST_HEAL_DEFERRED_ACCOUNTS,
        )
    }

    /// Spill up to `target_spill` entries out of `healed_accounts` (along with their auxiliary
    /// `account_flags` byte AND `incomplete_bulk_accounts` membership!) into `healed_overflow` to
    /// immediately restore `heal_headroom` for bulk `GetStorageRanges` admission while keeping ALL
    /// auxiliary collections bounded in RAM (P1-2 + P1-5).
    pub fn spill_healed_accounts_batch(&mut self, target_spill: usize) -> std::io::Result<usize> {
        self.check_healthy()?;
        if target_spill == 0
            || self.healed_accounts.is_empty()
            || self.healed_overflow.path.is_none()
        {
            return Ok(0);
        }
        // P1-2: Prefer spilling `FLAG_POST_HEAL_DEFERRED` entries first so a single spill frees
        // BOTH `healed_accounts` RAM slots AND `post_heal_deferred_count` RAM slots, guaranteeing
        // retry-exhausted accounts can always transfer and initial bulk always terminates!
        let mut to_spill: Vec<H256> =
            Vec::with_capacity(target_spill.min(self.healed_accounts.len()));
        for &acct in &self.healed_accounts {
            if to_spill.len() >= target_spill {
                break;
            }
            if self.is_post_heal_deferred(&acct) {
                to_spill.push(acct);
            }
        }
        if to_spill.len() < target_spill {
            for &acct in &self.healed_accounts {
                if to_spill.len() >= target_spill {
                    break;
                }
                if !self.is_post_heal_deferred(&acct) {
                    to_spill.push(acct);
                }
            }
        }
        let mut spilled = 0usize;
        for acct in to_spill {
            let mut flags = self.account_flags.remove(&acct).unwrap_or(0);
            let was_incomplete = self.incomplete_bulk_accounts.remove(&acct);
            if was_incomplete {
                flags |= FLAG_OVERFLOW_INCOMPLETE_BULK;
            }
            if self.healed_overflow.push(acct, flags) {
                self.healed_accounts.remove(&acct);
                if (flags & FLAG_PERSISTED_STORAGE) != 0 {
                    self.persisted_storage_count = self.persisted_storage_count.saturating_sub(1);
                    self.persisted_storage_overflowed = true;
                }
                if (flags & FLAG_POST_HEAL_DEFERRED) != 0 {
                    self.post_heal_deferred_count = self.post_heal_deferred_count.saturating_sub(1);
                }
                spilled = spilled.saturating_add(1);
            } else {
                if was_incomplete {
                    self.incomplete_bulk_accounts.insert(acct);
                }
                let clean_flags = flags & !FLAG_OVERFLOW_INCOMPLETE_BULK;
                if clean_flags != 0 {
                    self.account_flags.insert(acct, clean_flags);
                }
                break;
            }
        }
        self.check_healthy()?;
        Ok(spilled)
    }

    /// Retire all auxiliary provenance flags for a terminal missing/empty account removed from
    /// `healed_accounts` during storage healing (P2-2).
    #[inline]
    pub fn retire_terminal_account_flags(&mut self, account_hash: &H256) {
        self.incomplete_bulk_accounts.remove(account_hash);
        self.clear_delta_heal_eligible(account_hash);
        self.clear_persisted_storage(account_hash);
        self.clear_post_heal_deferred(account_hash);
        self.clear_cross_pivot_retry(account_hash);
        self.clear_exhaustion_flags(account_hash);
    }

    /// Check that neither `verified_storage_roots` nor `healed_overflow` suffered a silent disk
    /// I/O error.
    pub fn check_healthy(&self) -> std::io::Result<()> {
        self.verified_storage_roots.check_healthy()?;
        self.healed_overflow.check_healthy()
    }

    #[inline]
    fn is_ahead_of_initial_bulk_cursor(&self, account_hash: H256) -> bool {
        let Some((shard_keys, _)) = self.initial_bulk_cursor else {
            return false;
        };
        let s = crate::sync::flat_staging::shard_for_account(account_hash);
        match shard_keys.get(s).copied().flatten() {
            None => false,
            Some(lo) => account_hash >= lo,
        }
    }

    /// Remove tracking for an account deleted during state healing.
    /// When `slots_cleared` is `true` (flat staging already durably tombstoned every slot of this
    /// account via `delete_slot_range_cached`), retire `FLAG_PERSISTED_STORAGE` so deleted accounts
    /// do not leak entries in `account_flags` (P2-1).
    pub fn remove_deleted_account_with_cleared(&mut self, account_hash: H256, slots_cleared: bool) {
        self.accounts_with_storage_root.remove(&account_hash);
        self.healed_accounts.remove(&account_hash);
        let had_verified = self.verified_storage_roots.remove(&account_hash).is_some();
        self.retire_terminal_account_flags(&account_hash);
        if !slots_cleared && had_verified {
            self.mark_persisted_storage(account_hash);
        }
    }

    /// Remove tracking for an account deleted during state healing.
    pub fn remove_deleted_account(&mut self, account_hash: H256) {
        self.remove_deleted_account_with_cleared(account_hash, false);
    }

    /// Mark an account whose healed `storage_root` is now empty.
    /// When `slots_cleared` is `true` (flat staging already durably tombstoned every slot of this
    /// account via `delete_slot_range_cached`), retire `FLAG_PERSISTED_STORAGE` (P2-1) and skip
    /// inserting untouched ahead-of-cursor accounts into `healed_accounts` (P1-3).
    pub fn mark_empty_storage_with_cleared(&mut self, account_hash: H256, slots_cleared: bool) {
        self.accounts_with_storage_root.remove(&account_hash);
        let had_verified = self.verified_storage_roots.remove(&account_hash).is_some();
        self.retire_terminal_account_flags(&account_hash);
        if !slots_cleared && had_verified {
            self.mark_persisted_storage(account_hash);
        }
        let allow_empty_ahead_skip = self
            .initial_bulk_cursor
            .is_some_and(|(_, allow_empty)| allow_empty);
        if slots_cleared
            && allow_empty_ahead_skip
            && !self.is_persisted_storage(&account_hash)
            && self.is_ahead_of_initial_bulk_cursor(account_hash)
        {
            return;
        }
        // P0-1: Keep `account_hash` tracked in `healed_accounts` instead of dropping it: if a
        // later pivot restores an identical prior leaf on disk (which trie state healing skips
        // re-visiting), storage healing still verifies it; while still empty/absent, storage
        // healing skips it in O(1).
        self.insert_healed_account(account_hash);
    }

    /// Mark an account whose healed `storage_root` is now empty.
    pub fn mark_empty_storage(&mut self, account_hash: H256) {
        self.mark_empty_storage_with_cleared(account_hash, false);
    }

    /// Record that a healed account now has a changed non-empty `storage_root`.
    pub fn mark_account_storage_changed(&mut self, account_hash: H256, new_root: H256) {
        let had_verified_storage = self.verified_storage_roots.remove(&account_hash).is_some();
        if had_verified_storage {
            self.mark_persisted_storage(account_hash);
            if !self.incomplete_bulk_accounts.contains(&account_hash) {
                self.mark_delta_heal_eligible(account_hash);
            }
        }
        if let Some((known_root, intervals)) =
            self.accounts_with_storage_root.get_mut(&account_hash)
        {
            // P1-6: Preserve valid partial storage intervals whenever `storage_root` is unchanged
            // (e.g., an account's balance or nonce changed without touching storage).
            if *known_root == Some(new_root) {
                return;
            }
            // Refresh the pending bulk target root; if partial intervals were already
            // written under an older root, also mark for healing so stale slots are pruned.
            let had_partial_intervals = !intervals.is_empty();
            if had_partial_intervals {
                intervals.clear();
            }
            *known_root = Some(new_root);
            if had_partial_intervals {
                self.insert_healed_account(account_hash);
            }
        } else if !had_verified_storage
            && !self.is_delta_heal_eligible(&account_hash)
            && !self.is_post_heal_deferred(&account_hash)
            && !self.incomplete_bulk_accounts.contains(&account_hash)
            && self.is_ahead_of_initial_bulk_cursor(account_hash)
        {
            // P1-3: Account lies ahead of `disk_cursor` with no prior verified/incomplete state;
            // its fresh `storage_root` is already persisted in `SnapFlatStaging` and `disk_cursor`
            // will stream it directly without touching `healed_accounts`.
        } else {
            self.insert_healed_account(account_hash);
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
    #[error("Snap sync target superseded or rejected by configured reorg policy")]
    TargetSuperseded,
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
    #[error("Flat state lock poisoned")]
    FlatStatePoisoned,
    #[error("snap/2 catch-up stalled at block {0}: {1}")]
    Snap2CatchUpStalled(u64, String),
    /// The snap/2 range download went too long without verified forward
    /// progress at pivot block `.0`.
    #[error("snap/2 state download stalled at pivot block {0}: {1}")]
    Snap2DownloadStalled(u64, String),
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
    /// `--snap-version 2` pins state sync to snap/2, and this cycle cannot run it.
    #[error("snap/2 state sync required by --snap-version 2 but unavailable: {0}")]
    Snap2Unavailable(String),
}

impl SyncError {
    /// Whether this comes from this machine, such as a full disk, and not from peers or the target.
    /// [`Self::is_recoverable`] does not tell: a database error is worth another attempt too.
    pub(crate) fn is_local_failure(&self) -> bool {
        matches!(
            self,
            SyncError::Store(_)
                | SyncError::FileSystem(_)
                | SyncError::BytecodeFileError
                | SyncError::FlatStatePoisoned
                | SyncError::CorruptDB
                | SyncError::JoinHandle(_)
        )
    }

    /// Which of the errors of two concurrent tasks to report. One that must not be retried comes
    /// first, then a failure of this machine, which neither another peer nor another target can
    /// fix, then `first`.
    pub(crate) fn more_severe(first: Self, second: Self) -> Self {
        let severity = |error: &Self| (!error.is_recoverable(), error.is_local_failure());
        if severity(&second) > severity(&first) {
            second
        } else {
            first
        }
    }

    /// The most severe error of `results`, if any. See [`Self::more_severe`].
    pub(crate) fn worst(results: impl IntoIterator<Item = Result<(), Self>>) -> Result<(), Self> {
        match results
            .into_iter()
            .filter_map(Result::err)
            .reduce(Self::more_severe)
        {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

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
            // Same remedy for a download that stopped advancing: the partial
            // state is discarded and the next cycle starts from a fresh pivot
            // and peer set.
            SyncError::Snap2DownloadStalled(_, _) => true,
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
            SyncError::StateUnrecoverable | SyncError::TargetSuperseded => true,
            // Pinned to snap/2 with no way to run it yet: the next cycle tries
            // again, with a newer pivot and whatever peers have connected.
            SyncError::Snap2Unavailable(_) => true,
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

#[cfg(all(test, feature = "ethrexdb"))]
mod snap_bench;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod healed_overflow_tests {
    use super::*;

    #[test]
    fn healed_overflow_creates_nested_dir_spills_flags_and_refills_losslessly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // P1-3 regression: spill directory does NOT exist yet before first `push`!
        let nested_dir = tmp.path().join("nonexistent").join("spill_dir");
        assert!(!nested_dir.exists());

        let mut overflow = HealedAccountsOverflow::default();
        overflow.set_dir(&nested_dir);

        let mut all_pushed = HashSet::new();
        for i in 0u64..10 {
            let h = H256::from_low_u64_be(i.saturating_add(1));
            let flags = if i % 2 == 0 {
                FLAG_DELTA_HEAL_ELIGIBLE | FLAG_PERSISTED_STORAGE
            } else {
                0
            };
            assert!(overflow.push(h, flags));
            all_pushed.insert(h);
        }
        // Push duplicate to verify dedup on refill.
        assert!(overflow.push(H256::from_low_u64_be(1), FLAG_DELTA_HEAL_ELIGIBLE));
        assert_eq!(overflow.count, 11);
        assert!(nested_dir.exists());

        let mut healed = HashSet::new();
        let mut incomplete = HashSet::new();
        let mut flags_map = rustc_hash::FxHashMap::default();
        let mut persisted_count = 0usize;
        let mut deferred_count = 0usize;
        let verified = verified_roots::VerifiedStorageRoots::default();

        // First partial refill with ram_cap = 4: pulls 4 unique accounts + restores their flags.
        let loaded1 = overflow
            .refill_into(
                &mut healed,
                &mut incomplete,
                &mut flags_map,
                &mut persisted_count,
                &mut deferred_count,
                &verified,
                4,
                100,
            )
            .expect("refill 1");
        assert_eq!(loaded1, 4);
        assert_eq!(healed.len(), 4);
        assert!(overflow.count > 0);
        let overflow_file = nested_dir.join("healed_accounts_overflow.bin");
        assert!(overflow_file.exists());

        // Drain first 4 and refill next 4.
        let mut collected: HashSet<H256> = std::mem::take(&mut healed);
        let loaded2 = overflow
            .refill_into(
                &mut healed,
                &mut incomplete,
                &mut flags_map,
                &mut persisted_count,
                &mut deferred_count,
                &verified,
                4,
                100,
            )
            .expect("refill 2");
        assert_eq!(loaded2, 4);
        collected.extend(std::mem::take(&mut healed));

        // Final refill pulls remaining 2 and removes the overflow file cleanly.
        let loaded3 = overflow
            .refill_into(
                &mut healed,
                &mut incomplete,
                &mut flags_map,
                &mut persisted_count,
                &mut deferred_count,
                &verified,
                4,
                100,
            )
            .expect("refill 3");
        assert_eq!(loaded3, 2);
        collected.extend(std::mem::take(&mut healed));
        assert_eq!(overflow.count, 0);
        assert!(!overflow_file.exists());
        assert_eq!(collected, all_pushed);
        assert_eq!(persisted_count, 5);
        for i in (0u64..10).step_by(2) {
            let h = H256::from_low_u64_be(i.saturating_add(1));
            assert_eq!(
                flags_map.get(&h).copied(),
                Some(FLAG_DELTA_HEAL_ELIGIBLE | FLAG_PERSISTED_STORAGE)
            );
        }
        overflow.check_healthy().expect("healthy");
    }

    #[test]
    fn healed_overflow_rejects_missing_and_truncated_files() {
        // 1. Missing overflow file with count > 0 MUST fail and latch io_error (P1-4).
        let tmp1 = tempfile::tempdir().expect("tempdir");
        let dir1 = tmp1.path().join("spill1");
        let mut ov1 = HealedAccountsOverflow::default();
        ov1.set_dir(&dir1);
        assert!(ov1.push(H256::from_low_u64_be(1), FLAG_DELTA_HEAL_ELIGIBLE));
        // Flush writer by dropping it via simulated external deletion after flushing.
        if let Some(mut w) = ov1.writer.take() {
            use std::io::Write as _;
            w.flush().expect("flush");
        }
        let path1 = dir1.join("healed_accounts_overflow.bin");
        std::fs::remove_file(&path1).expect("remove overflow file");

        let mut healed = HashSet::new();
        let mut incomplete = HashSet::new();
        let mut flags = rustc_hash::FxHashMap::default();
        let mut persisted = 0usize;
        let mut deferred = 0usize;
        let verified = verified_roots::VerifiedStorageRoots::default();
        let err1 = ov1
            .refill_into(
                &mut healed,
                &mut incomplete,
                &mut flags,
                &mut persisted,
                &mut deferred,
                &verified,
                4,
                100,
            )
            .expect_err("missing overflow file must error");
        assert_eq!(err1.kind(), std::io::ErrorKind::NotFound);
        assert!(ov1.check_healthy().is_err());
        assert!(healed.is_empty());

        // 2. Truncated overflow file MUST fail without losing the original file or committing partial state.
        let tmp2 = tempfile::tempdir().expect("tempdir");
        let dir2 = tmp2.path().join("spill2");
        let mut ov2 = HealedAccountsOverflow::default();
        ov2.set_dir(&dir2);
        assert!(ov2.push(H256::from_low_u64_be(10), 0));
        assert!(ov2.push(H256::from_low_u64_be(20), 0));
        if let Some(mut w) = ov2.writer.take() {
            use std::io::Write as _;
            w.flush().expect("flush");
        }
        let path2 = dir2.join("healed_accounts_overflow.bin");
        // Truncate 2nd record mid-record (33 + 10 = 43 bytes instead of 66 bytes).
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path2)
            .expect("open for truncate");
        file.set_len(43).expect("truncate");
        drop(file);

        let err2 = ov2
            .refill_into(
                &mut healed,
                &mut incomplete,
                &mut flags,
                &mut persisted,
                &mut deferred,
                &verified,
                4,
                100,
            )
            .expect_err("truncated overflow file must error");
        assert_eq!(err2.kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(ov2.check_healthy().is_err());
        assert!(healed.is_empty());
        assert!(
            path2.exists(),
            "original overflow file must be preserved on error"
        );

        // 3. P1-2 + P1-5 + P2-1 + P2-2: `spill_healed_accounts_batch` pops `healed_accounts`,
        //    `incomplete_bulk_accounts`, AND `account_flags` out of RAM; refill restores incomplete
        //    + flags for unverified accounts, skips resurrecting flags/incomplete for accounts
        //    verified while spilled, and decrements `post_heal_deferred_count` cleanly!
        let tmp3 = tempfile::tempdir().expect("tempdir");
        let mut roots = AccountStorageRoots::default();
        roots.set_spill_dir(tmp3.path().join("spill3"));
        let a1 = H256::from_low_u64_be(101);
        let a2 = H256::from_low_u64_be(102);
        roots.healed_accounts.insert(a1);
        roots.healed_accounts.insert(a2);
        roots.incomplete_bulk_accounts.insert(a1);
        roots.incomplete_bulk_accounts.insert(a2);
        roots.mark_delta_heal_eligible(a1);
        roots.mark_persisted_storage(a1);
        roots.mark_post_heal_deferred(a1);
        roots.mark_delta_heal_eligible(a2);
        roots.mark_post_heal_deferred(a2);
        assert_eq!(roots.post_heal_deferred_count, 2);

        let spilled = roots.spill_healed_accounts_batch(2).expect("spill batch");
        assert_eq!(spilled, 2);
        assert!(roots.healed_accounts.is_empty());
        assert!(roots.incomplete_bulk_accounts.is_empty());
        assert!(roots.account_flags.is_empty());
        assert!(roots.persisted_storage_overflowed);
        // P1-2: Spilling pops in-RAM deferred entries out of `post_heal_deferred_count` too!
        assert_eq!(roots.post_heal_deferred_count, 0);

        // Verify `a1` while spilled — refill must NOT resurrect its retired flags/incomplete AND
        // restores `post_heal_deferred_count` to exact 1 (only `a2`)!
        roots.record_verified_storage_root(a1, H256::from_low_u64_be(999));
        let refilled = roots
            .refill_healed_accounts_from_overflow()
            .expect("refill");
        assert_eq!(refilled, 2);
        assert!(!roots.is_delta_heal_eligible(&a1));
        assert!(!roots.is_post_heal_deferred(&a1));
        assert!(!roots.incomplete_bulk_accounts.contains(&a1));
        assert!(roots.is_delta_heal_eligible(&a2));
        assert!(roots.is_post_heal_deferred(&a2));
        assert!(roots.incomplete_bulk_accounts.contains(&a2));
        assert_eq!(roots.post_heal_deferred_count, 1);

        // P2-2: Verify retry counter merge uses `max`, NOT bitwise OR (`1 | 2 == 3` bug!).
        let r1 = (1u8 << FLAG_RETRY_SHIFT) | FLAG_DELTA_HEAL_ELIGIBLE;
        let r2 = (2u8 << FLAG_RETRY_SHIFT) | FLAG_PERSISTED_STORAGE;
        let merged = merge_account_flags(r1, r2);
        assert_eq!((merged & FLAG_RETRY_MASK) >> FLAG_RETRY_SHIFT, 2);
        assert_ne!(merged & FLAG_DELTA_HEAL_ELIGIBLE, 0);
        assert_ne!(merged & FLAG_PERSISTED_STORAGE, 0);

        // P2-1: Verify order-independent atomic per-account provenance under saturated
        // `deferred_cap` (both `(deferred, non-deferred)` and `(non-deferred, deferred, non-deferred)`).
        let tmp4 = tempfile::tempdir().expect("tempdir");
        let mut ov4 = HealedAccountsOverflow::default();
        ov4.set_dir(&tmp4.path().join("ov4"));
        let x = H256::from_low_u64_be(501);
        let y = H256::from_low_u64_be(502);
        // Case A: deferred arrives FIRST, then non-deferred arrives SECOND.
        assert!(ov4.push(x, FLAG_POST_HEAL_DEFERRED));
        assert!(ov4.push(x, FLAG_DELTA_HEAL_ELIGIBLE | FLAG_OVERFLOW_INCOMPLETE_BULK));
        // Case B: non-deferred FIRST, deferred SECOND, another non-deferred THIRD.
        assert!(ov4.push(y, FLAG_PERSISTED_STORAGE));
        assert!(ov4.push(y, FLAG_POST_HEAL_DEFERRED));
        assert!(ov4.push(y, FLAG_DELTA_HEAL_ELIGIBLE));

        let mut healed4 = HashSet::new();
        let mut incomplete4 = HashSet::new();
        let mut flags4 = rustc_hash::FxHashMap::default();
        let mut persisted4 = 0usize;
        let mut deferred4 = 1usize; // saturated against deferred_cap = 1!
        let verified4 = verified_roots::VerifiedStorageRoots::new();

        // Pass 1 (saturated deferred_cap=1): NEITHER x nor y may split into RAM!
        let moved1 = ov4
            .refill_into(
                &mut healed4,
                &mut incomplete4,
                &mut flags4,
                &mut persisted4,
                &mut deferred4,
                &verified4,
                16,
                1,
            )
            .expect("saturated refill");
        assert_eq!(moved1, 0);
        assert!(healed4.is_empty());
        assert!(incomplete4.is_empty());
        assert!(flags4.is_empty());
        assert!(ov4.count >= 2);

        // Pass 2 (deferred_cap=10): BOTH x and y refill atomically with ALL flags intact!
        let moved2 = ov4
            .refill_into(
                &mut healed4,
                &mut incomplete4,
                &mut flags4,
                &mut persisted4,
                &mut deferred4,
                &verified4,
                16,
                10,
            )
            .expect("unsaturated refill");
        assert_eq!(moved2, 2);
        assert_eq!(ov4.count, 0);
        assert!(healed4.contains(&x));
        assert!(healed4.contains(&y));
        assert!(incomplete4.contains(&x));
        let fx = flags4.get(&x).copied().unwrap_or(0);
        let fy = flags4.get(&y).copied().unwrap_or(0);
        assert_ne!(fx & FLAG_POST_HEAL_DEFERRED, 0);
        assert_ne!(fx & FLAG_DELTA_HEAL_ELIGIBLE, 0);
        assert_ne!(fy & FLAG_POST_HEAL_DEFERRED, 0);
        assert_ne!(fy & FLAG_PERSISTED_STORAGE, 0);
        assert_ne!(fy & FLAG_DELTA_HEAL_ELIGIBLE, 0);
        assert_eq!(deferred4, 3);

        // Verify a 4-record `A, B, A, B` RAM-cap boundary sequence NEVER splits
        // B across disk and RAM when `ram_cap = 1` and `deferred_cap` is saturated!
        let tmp5 = tempfile::tempdir().expect("tempdir");
        let mut ov5 = HealedAccountsOverflow::default();
        ov5.set_dir(&tmp5.path().join("ov5"));
        let a = H256::from_low_u64_be(601);
        let b = H256::from_low_u64_be(602);
        assert!(ov5.push(a, FLAG_DELTA_HEAL_ELIGIBLE));
        assert!(ov5.push(b, FLAG_OVERFLOW_INCOMPLETE_BULK));
        assert!(ov5.push(a, FLAG_POST_HEAL_DEFERRED));
        assert!(ov5.push(b, FLAG_DELTA_HEAL_ELIGIBLE));

        let mut healed5 = HashSet::new();
        let mut incomplete5 = HashSet::new();
        let mut flags5 = rustc_hash::FxHashMap::default();
        let mut persisted5 = 0usize;
        let mut deferred5 = 1usize; // saturated against deferred_cap = 1
        let verified5 = verified_roots::VerifiedStorageRoots::new();

        // Pass 1 (`ram_cap = 1, deferred_cap = 1`): A fills the 1 RAM slot, gets rejected by
        // `deferred_cap`, and MUST NOT admit B's second record without B's incomplete_bulk!
        let m1 = ov5
            .refill_into(
                &mut healed5,
                &mut incomplete5,
                &mut flags5,
                &mut persisted5,
                &mut deferred5,
                &verified5,
                1,
                1,
            )
            .expect("4-record saturated refill");
        assert_eq!(m1, 0);
        assert!(healed5.is_empty());
        assert!(incomplete5.is_empty());
        assert!(flags5.is_empty());
        assert_eq!(ov5.count, 4);

        // Pass 2 (`ram_cap = 4, deferred_cap = 10`): BOTH A and B refill atomically with ALL flags!
        let m2 = ov5
            .refill_into(
                &mut healed5,
                &mut incomplete5,
                &mut flags5,
                &mut persisted5,
                &mut deferred5,
                &verified5,
                4,
                10,
            )
            .expect("4-record unsaturated refill");
        assert_eq!(m2, 2);
        assert_eq!(ov5.count, 0);
        assert!(incomplete5.contains(&b));
        assert_ne!(
            flags5.get(&b).copied().unwrap_or(0) & FLAG_DELTA_HEAL_ELIGIBLE,
            0
        );
        assert_ne!(
            flags5.get(&a).copied().unwrap_or(0) & FLAG_POST_HEAL_DEFERRED,
            0
        );
        assert_ne!(
            flags5.get(&a).copied().unwrap_or(0) & FLAG_DELTA_HEAL_ELIGIBLE,
            0
        );
    }
}
