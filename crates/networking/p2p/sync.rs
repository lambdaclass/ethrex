//! Sync module - orchestrates full and snap synchronization
//!
//! This module provides the main `Syncer` type that coordinates synchronization
//! between full sync mode (all blocks executed) and snap sync mode (state fetched
//! via snap protocol).

mod backfill;
pub mod bal_healing;
mod code_collector;
mod full;
mod healing;
pub mod snap2;
mod snap_sync;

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
use ethrex_common::{H256, types::BlockNumber};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_storage::{Store, error::StoreError};
use ethrex_trie::TrieError;
use ethrex_trie::trie_sorted::TrieGenerationError;
use spawned_concurrency::error::ActorError;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{
    Arc,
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

/// Outcome of one [`Syncer::start_sync_for_epoch`] cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncCycleOutcome {
    /// Cycle finished (or hit a recoverable error that may retry on persisted snap state).
    Completed,
    /// Cycle stopped because the cancellation token fired.
    Cancelled,
    /// Cycle exhausted its header retry/rewind budget for the current target and should wait
    /// until a newer forkchoice target arrives rather than spinning on the same target.
    WaitForNewerHead,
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
    /// Epoch span `(cycle_start_epoch, last_sync_committed_epoch)` of the most recent sync
    /// cycle that durably advanced canonical state, stored on `Syncer` (protected by the
    /// `SyncManager` mutex) so worker handoffs preserve sync's own epoch window across tasks.
    last_sync_epoch_window: Option<(u64, u64)>,
    /// Set to `true` once FullSync escalates to snap sync due to `StateUnrecoverable`; stays
    /// armed across recoverable snap retries until snap sync actually finishes so a retry never
    /// clears the snap checkpoint and bounces back to FullSync.
    state_recovery: bool,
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
            last_sync_epoch_window: None,
            state_recovery: false,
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
        let start_epoch = store.canonical_epoch();
        self.start_sync_for_epoch(sync_head, Some(start_epoch), store)
            .await;
    }

    /// Runs one sync cycle for `sync_head`, carrying forward sync's own durable epoch window
    /// (stored on `self`) so targets queued during a prior sync commit are not falsely treated
    /// as superseded by sync's own progress, even across worker handoffs or recoverable errors.
    pub async fn start_sync_for_epoch(
        &mut self,
        sync_head: H256,
        target_set_epoch: Option<u64>,
        store: Store,
    ) -> SyncCycleOutcome {
        let start_time = Instant::now();
        let cycle_start_epoch = store.canonical_epoch();
        let effective_epoch = target_set_epoch.map(|set_epoch| match self.last_sync_epoch_window {
            Some((win_start, win_end))
                if set_epoch >= win_start
                    && set_epoch <= win_end
                    && cycle_start_epoch == win_end =>
            {
                win_end
            }
            _ => set_epoch,
        });
        let mut committed_by_sync: Option<u64> = None;
        let result = self
            .sync_cycle(
                sync_head,
                effective_epoch,
                &mut committed_by_sync,
                store.clone(),
            )
            .await;
        // Record any durable canonical epoch sync itself committed — even if a later batch or
        // post-commit step returned a recoverable error — so queued targets are never stranded.
        // If this cycle made no commit and canonical_epoch has not moved past the previous window,
        // retain the existing window so a retry of the same queued target is not falsely rejected.
        match committed_by_sync {
            Some(end) => {
                let start = match self.last_sync_epoch_window {
                    Some((prev_start, prev_end)) if prev_end == cycle_start_epoch => prev_start,
                    _ => cycle_start_epoch,
                };
                self.last_sync_epoch_window = Some((start, end));
            }
            None => {
                let end_epoch = store.canonical_epoch();
                if let Some((_, win_end)) = self.last_sync_epoch_window
                    && end_epoch != win_end
                {
                    self.last_sync_epoch_window = None;
                }
            }
        }
        let outcome =
            if matches!(result, Err(SyncError::Cancelled)) || self.cancel_token.is_cancelled() {
                SyncCycleOutcome::Cancelled
            } else if matches!(result, Err(SyncError::WaitingForNewerHead)) {
                SyncCycleOutcome::WaitForNewerHead
            } else {
                SyncCycleOutcome::Completed
            };
        match result {
            Ok(()) => {
                self.diagnostics.write().await.current_phase = "idle".to_string();
                info!(
                    time_elapsed_s = start_time.elapsed().as_secs(),
                    %sync_head,
                    "Sync cycle finished successfully",
                );
            }
            Err(SyncError::WaitingForNewerHead) => {
                self.diagnostics.write().await.current_phase = "idle".to_string();
                info!(
                    time_elapsed_s = start_time.elapsed().as_secs(),
                    %sync_head,
                    "Sync cycle paused after exhausting header retries; waiting for a newer forkchoice head",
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
        outcome
    }

    /// Performs the sync cycle described in `start_sync`, returns an error if the sync fails at any given step and aborts all active processes
    async fn sync_cycle(
        &mut self,
        sync_head: H256,
        expected_canonical_epoch: Option<u64>,
        committed_by_sync: &mut Option<u64>,
        store: Store,
    ) -> Result<(), SyncError> {
        if self.cancel_token.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        // Take picture of the current sync mode, we will update the original value when we need to
        if self.snap_enabled.load(Ordering::Relaxed) {
            // Probe the sync head's block number before committing to snap sync (skipping this
            // FullSync shortcut whenever missing-state recovery is active).
            if !self.state_recovery {
                let probed = tokio::select! {
                    biased;
                    _ = self.cancel_token.cancelled() => return Err(SyncError::Cancelled),
                    res = probe_sync_head_number(&mut self.peers, sync_head) => res,
                };
                if let Some(sync_head_number) = probed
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
                    let result = full::sync_cycle_full(
                        &mut self.peers,
                        self.blockchain.clone(),
                        self.cancel_token.clone(),
                        sync_head,
                        expected_canonical_epoch,
                        committed_by_sync,
                        store.clone(),
                        &self.diagnostics,
                    )
                    .await;
                    if !matches!(result, Err(SyncError::StateUnrecoverable)) {
                        return result;
                    }
                    if !self.snap_permitted {
                        return result;
                    }
                    warn!(
                        %sync_head,
                        "Short-chain full sync has no reachable state to resume from; escalating to snap sync"
                    );
                    self.state_recovery = true;
                    self.snap_enabled.store(true, Ordering::Relaxed);
                }
            }
            self.run_snap_cycle(
                sync_head,
                expected_canonical_epoch,
                committed_by_sync,
                store,
            )
            .await
        } else {
            let result = full::sync_cycle_full(
                &mut self.peers,
                self.blockchain.clone(),
                self.cancel_token.clone(),
                sync_head,
                expected_canonical_epoch,
                committed_by_sync,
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
            self.state_recovery = true;
            self.snap_enabled.store(true, Ordering::Relaxed);
            self.run_snap_cycle(
                sync_head,
                expected_canonical_epoch,
                committed_by_sync,
                store,
            )
            .await
        }
    }

    /// Runs one snap-sync cycle, enabling snap metrics for its duration.
    async fn run_snap_cycle(
        &mut self,
        sync_head: H256,
        expected_canonical_epoch: Option<u64>,
        committed_by_sync: &mut Option<u64>,
        store: Store,
    ) -> Result<(), SyncError> {
        METRICS.enable().await;
        // We validate that we have the folders that are being used empty, as we currently assume
        // they are. If they are not empty we empty the folder
        delete_leaves_folder(&self.datadir);
        let mut sync_cycle_result = snap_sync::sync_cycle_snap(
            &mut self.peers,
            self.blockchain.clone(),
            &self.snap_enabled,
            self.cancel_token.clone(),
            sync_head,
            expected_canonical_epoch,
            self.state_recovery,
            committed_by_sync,
            store.clone(),
            &self.datadir,
            &self.diagnostics,
        )
        .await;
        // If the snap header loop handed off to FullSync (e.g. inconclusive short-chain probe)
        // and FullSync hit `StateUnrecoverable`, arm `state_recovery` and immediately run a
        // recovery snap cycle rather than dropping back to idle with a cleared checkpoint.
        if matches!(sync_cycle_result, Err(SyncError::StateUnrecoverable)) && self.snap_permitted {
            warn!(
                %sync_head,
                "FullSync handoff from snap sync hit unrecoverable state; retrying in snap state-recovery mode"
            );
            self.state_recovery = true;
            self.snap_enabled.store(true, Ordering::Relaxed);
            delete_leaves_folder(&self.datadir);
            sync_cycle_result = snap_sync::sync_cycle_snap(
                &mut self.peers,
                self.blockchain.clone(),
                &self.snap_enabled,
                self.cancel_token.clone(),
                sync_head,
                expected_canonical_epoch,
                self.state_recovery,
                committed_by_sync,
                store,
                &self.datadir,
                &self.diagnostics,
            )
            .await;
        }
        METRICS.disable().await;
        if sync_cycle_result.is_ok() && !self.snap_enabled.load(Ordering::Relaxed) {
            self.state_recovery = false;
        }
        sync_cycle_result
    }
}

/// Number of attempts to fetch the sync head's header for the snap-vs-full pre-check.
const PROBE_SYNC_HEAD_ATTEMPTS: u32 = 3;
/// Delay between probe attempts.
const PROBE_SYNC_HEAD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// Tries to fetch the block header for `sync_head` and return its number.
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
async fn probe_sync_head_number(peers: &mut PeerHandler, sync_head: H256) -> Option<u64> {
    for attempt in 1..=PROBE_SYNC_HEAD_ATTEMPTS {
        match peers
            .request_block_headers_from_hash(sync_head, BlockRequestOrder::NewToOld)
            .await
        {
            Ok(HeaderFetchOutcome::Headers(headers)) => {
                if let Some(header) = headers.iter().find(|h| h.hash() == sync_head) {
                    return Some(header.number);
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
    #[error("Sync cancelled")]
    Cancelled,
    #[error("Exhausted header retries for current sync head; waiting for a newer head")]
    WaitingForNewerHead,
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
            | SyncError::NoBlockHeaders
            | SyncError::Cancelled
            | SyncError::WaitingForNewerHead => true,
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
