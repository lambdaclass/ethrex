use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use arc_swap::ArcSwap;
use ethrex_blockchain::Blockchain;
use ethrex_common::{H256, types::ChainConfig};
use ethrex_storage::Store;
use tokio::{
    sync::Mutex,
    time::{Duration, sleep},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{error, info, warn};

use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    peer_handler::{MAX_BLOCK_BODIES_TO_REQUEST, PeerHandler},
    peer_table::{PeerTableServerProtocol, SnapSlotReserveCheck},
    sync::{
        BackfillConfig, HistoryChain, SnapVersion, SyncDiagnostics, SyncMode, Syncer,
        reconcile_history_bounds_when_synced, run_history_backfill, sync_head_executed_verified,
    },
    utils::current_unix_time,
};

/// How long to wait for a forkchoice head to arrive via `engine_newPayload` before
/// starting a peer-download sync cycle, when the node was recently at the chain tip.
/// Post-ePBS consensus clients move their forkchoice head to a payload hash learned
/// from a bid before the payload itself is delivered to the EL; measured on
/// glamsterdam-devnet-7 the payload consistently follows within 10-13s (about one
/// slot), and peers cannot serve the block earlier either — it has not propagated
/// anywhere yet. Waiting is strictly cheaper than cycling against peers.
const NEWPAYLOAD_HEAL_WAIT: Duration = Duration::from_secs(15);

/// Poll interval while waiting for the forkchoice head to become locally executed.
const NEWPAYLOAD_HEAL_POLL: Duration = Duration::from_millis(500);

/// A node whose latest executed block is at most this old was following the chain tip
/// moments ago; only then is the pre-cycle heal wait applied. Nodes that are cold,
/// restarting, or genuinely behind (older executed tip) start their sync cycle
/// immediately, so initial sync and catch-up latency are unaffected.
const RECENT_TIP_MAX_AGE_SECS: u64 = 30;

/// Current sync target published by `SyncManager`, distinguishing explicit Engine API
/// `forkchoiceUpdated` targets from `engine_newPayload` missing-parent download hints so an
/// unrelated payload hint can never cancel or supersede an explicit forkchoice target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SyncTargetState {
    pub(crate) rev: u64,
    pub(crate) epoch: u64,
    pub(crate) head: H256,
    pub(crate) is_explicit_fcu: bool,
}

pub(crate) type SharedSyncTarget = Arc<ArcSwap<SyncTargetState>>;

/// Abstraction to interact with the active sync process without disturbing it
#[derive(Debug)]
pub struct SyncManager {
    /// This is also held by the Syncer and allows tracking it's latest syncmode
    /// It is a READ_ONLY value, as modifications will disrupt the current active sync progress
    snap_enabled: Arc<AtomicBool>,
    /// True when reading `SNAP_RECOVERY_IN_PROGRESS_KEY` failed during startup; keeps both
    /// Engine API FCU publication and sync cycles gated fail-closed until a subsequent DB read
    /// succeeds and establishes whether an interrupted Snap recovery is present.
    recovery_status_unknown: Arc<AtomicBool>,
    /// Configured operator Snap permission (`matches!(sync_mode, SyncMode::Snap | SyncMode::Witness)`).
    snap_permitted: bool,
    /// True when operator configured `--syncmode witness` (stateless witness validation paired
    /// with background Snap Sync until atomic handoff to full local storage).
    witness_mode_configured: bool,
    /// Configured snap protocol version for state sync (`--snap-version`).
    snap_version: SnapVersion,
    blockchain: Arc<Blockchain>,
    syncer: Arc<Mutex<Syncer>>,
    /// Active sync target, readable without a lock:
    /// `eth_syncing`, snap pivot selection, and the sync cycle read it here; `rev` ensures a
    /// replacement sync target arriving mid-cycle is never stranded, `epoch` lets full sync
    /// discard targets superseded by a newer authoritative FCU, and `is_explicit_fcu`
    /// prevents `newPayload` download hints from overwriting an explicit FCU target.
    fcu_head: SharedSyncTarget,
    /// Monotonic revision incremented when the active target actually changes (`set_head` /
    /// `clear_sync_target`). Identical repeated targets do not bump `rev` so an active cycle
    /// or unrecoverable-state check is never aborted as superseded.
    target_rev: Arc<AtomicU64>,
    /// Revision terminally rejected for exceeding `--max-reorg-depth` (`u64::MAX` when unset).
    /// Persists across sync tasks so repeated identical explicit FCUs do not restart rejected
    /// header reconstruction/depth checks until a new target or authoritative FCU epoch arrives.
    reorg_rejected_rev: Arc<AtomicU64>,
    /// Set when a late matching `newPayload` hint arrives for the currently registered target
    /// so an active cycle that just exhausted header retries (or is releasing the syncer lock)
    /// retries without bumping `target_rev` or superseding an in-flight cycle.
    retry_requested: Arc<AtomicBool>,
    /// True iff `fcu_head` currently holds a non-zero target hash. Updated under
    /// `target_write_lock` so `clear_sync_target()` short-circuits on a single Acquire load
    /// (true zero-RMW, zero-allocation fast path on steady-state FCUs).
    has_sync_target: Arc<AtomicBool>,
    /// Serializes writer transitions (`set_head` and slow-path `clear_sync_target`) so
    /// `has_sync_target` stays strictly consistent with `fcu_head`. Never acquired when
    /// `has_sync_target == false`.
    target_write_lock: std::sync::Mutex<()>,
    store: Store,
    diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    /// The runtime the manager was created on. Sync cycles are spawned there whatever
    /// runtime the forkchoice update that starts them is served on.
    runtime: tokio::runtime::Handle,
    /// Peers to fetch missing side-chain block bodies from ([`Self::fetch_block_bodies`]).
    peers: PeerHandler,
    /// Node-wide shutdown token so background body fetches stop immediately on SIGTERM instead
    /// of initiating late `store.add_block_body` writes after Auth-RPC teardown.
    cancel_token: CancellationToken,
    /// Set while a [`Self::fetch_block_bodies`] fetch runs, so at most one does.
    body_fetch_in_flight: Arc<AtomicBool>,
    /// How many [`Self::fetch_block_bodies`] fetches have started.
    body_fetches_started: Arc<AtomicU64>,
}

impl SyncManager {
    /// A sync manager whose snap syncs pick the snap protocol version on their own
    /// ([`SnapVersion::Auto`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        peer_handler: PeerHandler,
        sync_mode: &SyncMode,
        cancel_token: CancellationToken,
        blockchain: Arc<Blockchain>,
        store: Store,
        datadir: PathBuf,
        backfill_config: BackfillConfig,
        tracker: TaskTracker,
    ) -> Self {
        Self::new_with_snap_version(
            peer_handler,
            sync_mode,
            SnapVersion::Auto,
            cancel_token,
            blockchain,
            store,
            datadir,
            backfill_config,
            tracker,
        )
        .await
    }

    /// Like [`Self::new`], with the snap protocol version state syncs use fixed by the
    /// operator.
    #[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)]
    pub async fn new_with_snap_version(
        peer_handler: PeerHandler,
        sync_mode: &SyncMode,
        snap_version: SnapVersion,
        cancel_token: CancellationToken,
        blockchain: Arc<Blockchain>,
        store: Store,
        datadir: PathBuf,
        backfill_config: BackfillConfig,
        tracker: TaskTracker,
    ) -> Self {
        // Fail CLOSED if reading the durable recovery marker fails at startup: never default to
        // `false` (which could switch an interrupted recovery to Full mode and delete its
        // checkpoint). Instead, gate both FCU publication and sync cycles until a subsequent
        // read establishes ground truth.
        let (snap_recovery_in_progress, recovery_status_unknown) = match store
            .is_snap_recovery_in_progress()
        {
            Ok(active) => (active, false),
            Err(e) => {
                error!(
                    error = %e,
                    "Failed to read snap recovery marker on startup; failing closed until recovery status can be verified"
                );
                store.set_snap_recovery_latched(true);
                (true, true)
            }
        };
        // Whether snap sync is permitted at all, captured strictly from the configured mode
        // (`--syncmode snap`) before the auto-switch below can flip `snap_enabled` to full.
        // The unreachable-state recovery uses this to avoid escalating a `--syncmode full` node
        // into snap. If an interrupted Snap recovery marker is already on disk, initialize
        // `snap_enabled = true` so the interrupted recovery completes on restart without
        // permanently overriding `--syncmode full` for future unrelated failures.
        let witness_mode_configured = matches!(sync_mode, SyncMode::Witness);
        let snap_permitted = matches!(
            sync_mode,
            SyncMode::Snap | SyncMode::Auto | SyncMode::Witness
        );
        // Configured Snap mode (`snap_enabled`) is distinct from `store.is_snap_sync_active()`:
        // `store.is_snap_sync_active()` is only raised while an actual Snap sync or Full->Snap
        // recovery cycle is running (or fail-closed when startup recovery status is unknown), so
        // fresh L2 sequencers configured with `SyncMode::Snap` can canonicalize block #1 directly
        // via `apply_fork_choice`.
        let snap_enabled = Arc::new(AtomicBool::new(snap_permitted || snap_recovery_in_progress));

        // Clone the shared handles the optional backfill/recovery tasks need before
        // `peer_handler`/`cancel_token`/`blockchain` are moved into the Syncer below.
        let backfill_peers = peer_handler.clone();
        let body_peers = peer_handler.clone();
        let backfill_cancel = cancel_token.clone();
        let recovery_cancel = cancel_token.clone();
        let body_fetch_cancel = cancel_token.clone();
        let backfill_blockchain = blockchain.clone();

        let snap_active = snap_enabled.load(Ordering::Relaxed);
        let needs_trie_nodes = state_sync_needs_trie_nodes(
            snap_active,
            snap_version,
            &store.get_chain_config(),
            current_unix_time(),
        );
        blockchain.set_state_sync_active(snap_active);
        blockchain.set_state_sync_needs_trie_nodes(needs_trie_nodes);

        // Fetch checkpoint once to avoid duplicate DB reads. Treat read errors conservatively as
        // potentially having a checkpoint so startup still attempts cleanup rather than stranding
        // FullSync with an unreadable/persisted checkpoint.
        let has_checkpoint = match store.get_header_download_checkpoint().await {
            Ok(opt) => opt.is_some(),
            Err(e) => {
                warn!("Failed to read header download checkpoint: {e}");
                true
            }
        };

        // Auto-switch from snap to full sync if node already has synced state.
        // For post-merge networks (terminal_total_difficulty_passed), any stored
        // block > 0 means the node has previously synced. For pre-merge networks,
        // use merge_netsplit_block as threshold to avoid false positives in hive tests.
        let latest_block = store.get_latest_block_number().unwrap_or(0);
        let chain_config = store.get_chain_config();
        let is_synced = if chain_config.terminal_total_difficulty_passed {
            latest_block > 0
        } else if let Some(merge_block) = chain_config.merge_netsplit_block {
            latest_block > merge_block
        } else {
            false
        };
        let mut checkpoint_cleared_or_absent = !has_checkpoint;
        if snap_enabled.load(Ordering::Relaxed) && !snap_recovery_in_progress && is_synced {
            // Clear any stale snap checkpoint BEFORE disabling snap mode; if cleanup fails,
            // keep snap mode enabled so the sync loop never strands FullSync against a
            // persisted snap checkpoint.
            let cleanup_ok = if has_checkpoint {
                match store.clear_snap_state().await {
                    Ok(()) => true,
                    Err(e) => {
                        warn!(
                            "Failed to clear stale snap state on startup; keeping snap mode enabled until cleanup succeeds: {e}"
                        );
                        false
                    }
                }
            } else {
                true
            };
            if cleanup_ok {
                checkpoint_cleared_or_absent = true;
                info!("Node has synced state (block {latest_block}), switching to full sync");
                crate::sync::complete_snap_to_full_transition(
                    &snap_enabled,
                    None,
                    &store,
                    &blockchain,
                );
            }
        }
        // Bind the 25% snap-peer slot reserve directly to `blockchain.is_state_sync_active()` so
        // it tracks the exact same live predicate as RLPx `Hello` snap capability advertisement
        // with zero mode-transition drift on Full-mode EthrexDB nodes or Snap->Full handoffs.
        let bc_for_reserve = blockchain.clone();
        let _ = peer_handler
            .peer_table
            .bind_snap_slot_reserve_check(SnapSlotReserveCheck(Arc::new(move || {
                bc_for_reserve.is_state_sync_active()
            })));
        // P1-2 + P2-1: Startup GC of any superseded live `snap1_flat_staging` directory left
        // behind by a crash right after canonical pivot activation completed (before
        // `destroy_async` renamed it), independent of whether the operator restarted in
        // `--syncmode snap` or `--syncmode full`.
        if store.is_inline_merkle_v2()
            && !snap_recovery_in_progress
            && is_synced
            && checkpoint_cleared_or_absent
        {
            let flat_staging_dir = datadir.join(crate::sync::flat_staging::FLAT_STAGING_DIR_NAME);
            if let Err(e) = crate::sync::flat_staging::retire_and_delete_staging_dir_async(
                flat_staging_dir.clone(),
                cancel_token.clone(),
            )
            .await
            {
                warn!(
                    path = %flat_staging_dir.display(),
                    error = %e,
                    "Failed to retire superseded snap/1 flat staging directory on startup"
                );
            }
            crate::sync::flat_staging::discard_unfinished_state_file(&store).await;
        }
        // Unconditionally sweep any crash-leftover `snap1_flat_staging.deleting.<pid>.<nanos>.<seq>`
        // trash directories on startup for persistent datadirs in a bounded, shutdown-cancellable
        // background task so a mid-delete crash can never leak disk space even when restarting in
        // `--syncmode full`, while never sweeping in-memory test datadirs.
        if !store.uses_cow_snapshots() && !datadir.as_os_str().is_empty() {
            crate::sync::flat_staging::spawn_sweep_stale_deleting_staging_dirs(
                datadir.clone(),
                cancel_token.clone(),
            );
        }

        let diagnostics = Arc::new(tokio::sync::RwLock::new(SyncDiagnostics::default()));
        let blockchain_for_manager = blockchain.clone();
        let initial_epoch = store.fcu_epoch();
        let initial_head = *peer_handler.latest_fcu_head.lock().await;
        let fcu_head = Arc::new(ArcSwap::from_pointee(SyncTargetState {
            rev: 0,
            epoch: initial_epoch,
            head: initial_head,
            is_explicit_fcu: false,
        }));
        // Bind every clone of `peer_handler` directly to the authoritative `SyncTargetState`
        // so snap pivot selection reads it lock-free without a separate mutable mirror.
        let _ = peer_handler.shared_sync_target.set(fcu_head.clone());
        let syncer_inner = Syncer::new(
            peer_handler,
            snap_enabled.clone(),
            snap_permitted,
            snap_version,
            cancel_token,
            blockchain,
            datadir,
            diagnostics.clone(),
        );
        if snap_recovery_in_progress {
            syncer_inner.set_snap_recovery_in_progress(true);
        }
        let syncer = Arc::new(Mutex::new(syncer_inner));

        if witness_mode_configured {
            let watcher_store = store.clone();
            let watcher_blockchain = blockchain_for_manager.clone();
            let watcher_cancel = backfill_cancel.clone();
            tracker.spawn(async move {
                use ethrex_blockchain::witness_sync::WitnessSyncError;
                const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(250);
                const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);
                let mut commit_rx = watcher_store.canonical_commit_changes();
                let mut transient_backoff: Option<Duration> = None;
                while let Some(ws) = watcher_blockchain.active_witness_sync() {
                    let notified = ws.handoff_notify().notified();
                    tokio::pin!(notified);
                    // Register waiter BEFORE inspecting `is_handoff_pending()` so a concurrent
                    // `arm_handoff_pending()` wakeup between the check and `select!` is never lost.
                    notified.as_mut().enable();
                    if ws.is_handoff_pending() {
                        // Cancellation-aware wait on `store.lock_fcu().await` (P2-R4-04): if
                        // `watcher_cancel` fires while waiting for FCU lock, exit immediately;
                        // if `complete_handoff_to_local_store` has already spawned its blocking
                        // task with `fcu_guard`, dropping the JoinHandle detaches cleanly so the
                        // blocking task finishes holding `fcu_guard` and drops displaced witness
                        // state outside the lock.
                        let outcome = tokio::select! {
                            biased;
                            _ = watcher_cancel.cancelled() => break,
                            res = ws.complete_handoff_to_local_store(&watcher_store) => res,
                        };
                        if !ws.is_stateless_live() {
                            break;
                        }
                        match outcome {
                            Ok(_) => break,
                            Err(
                                WitnessSyncError::Store(_)
                                | WitnessSyncError::HandoffConcurrentChange,
                            ) => {
                                let next = transient_backoff.map_or(INITIAL_RETRY_BACKOFF, |d| {
                                    d.saturating_mul(2).min(MAX_RETRY_BACKOFF)
                                });
                                transient_backoff = Some(next);
                            }
                            Err(_) => {
                                transient_backoff = None;
                            }
                        }
                    } else {
                        transient_backoff = None;
                    }
                    if let Some(delay) = transient_backoff {
                        tokio::select! {
                            biased;
                            _ = watcher_cancel.cancelled() => break,
                            _ = &mut notified => {
                                transient_backoff = None;
                            }
                            changed = commit_rx.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                                transient_backoff = None;
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                    } else {
                        tokio::select! {
                            biased;
                            _ = watcher_cancel.cancelled() => break,
                            _ = &mut notified => {}
                            changed = commit_rx.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            });
        }

        // Spawn the optional historical-chain backfill task. It idles until
        // initial sync finishes, then fills bodies/receipts below the pivot down
        // to the configured floor, resuming across restarts via the persisted
        // frontier. With history off, only the history bounds are reconciled.
        if backfill_config.mode != HistoryChain::Off {
            // Tracked like every other long-lived task, so shutdown waits for it
            // rather than dropping it mid-batch.
            tracker.spawn(run_history_backfill(
                backfill_peers,
                store.clone(),
                backfill_blockchain,
                backfill_config,
                backfill_cancel,
                diagnostics.clone(),
            ));
        } else {
            tracker.spawn(reconcile_history_bounds_when_synced(
                store.clone(),
                backfill_blockchain,
                backfill_cancel,
            ));
        }
        let sync_manager = Self {
            snap_version,
            snap_enabled,
            recovery_status_unknown: Arc::new(AtomicBool::new(recovery_status_unknown)),
            snap_permitted,
            witness_mode_configured,
            blockchain: blockchain_for_manager,
            syncer,
            fcu_head,
            target_rev: Arc::new(AtomicU64::new(0)),
            reorg_rejected_rev: Arc::new(AtomicU64::new(u64::MAX)),
            retry_requested: Arc::new(AtomicBool::new(false)),
            has_sync_target: Arc::new(AtomicBool::new(!initial_head.is_zero())),
            target_write_lock: std::sync::Mutex::new(()),
            store: store.clone(),
            diagnostics,
            runtime: tokio::runtime::Handle::current(),
            peers: body_peers,
            cancel_token: body_fetch_cancel,
            body_fetch_in_flight: Arc::new(AtomicBool::new(false)),
            body_fetches_started: Arc::default(),
        };
        // If the node was in the middle of a sync and then re-started we must resume syncing
        // Otherwise we will incorreclty assume the node is already synced and work on invalid state
        // Skip if the auto-switch already transitioned to full sync (snap_enabled is now false)
        if recovery_status_unknown {
            // Startup could not read `SNAP_RECOVERY_IN_PROGRESS_KEY`, so `snap_recovery_latched`
            // is fail-closed. Retry in the background so direct `apply_fork_choice` callers
            // (e.g. P2P-enabled L2 sequencers that never call `start_sync`) unblock automatically
            // once storage recovers, and any interrupted Snap recovery resumes cleanly.
            let bg_store = sync_manager.store.clone();
            let bg_blockchain = sync_manager.blockchain.clone();
            let bg_syncer = sync_manager.syncer.clone();
            let bg_snap_enabled = sync_manager.snap_enabled.clone();
            let bg_recovery_unknown = sync_manager.recovery_status_unknown.clone();
            let bg_snap_permitted = sync_manager.snap_permitted;
            let bg_fcu_head = sync_manager.fcu_head.clone();
            let bg_reorg_rejected_rev = sync_manager.reorg_rejected_rev.clone();
            let bg_retry_requested = sync_manager.retry_requested.clone();
            let bg_diagnostics = sync_manager.diagnostics.clone();
            let bg_runtime = sync_manager.runtime.clone();
            tracker.spawn(async move {
                let mut backoff = Duration::from_millis(50);
                let max_backoff = Duration::from_secs(2);
                while bg_recovery_unknown.load(Ordering::Acquire) {
                    if recovery_cancel.is_cancelled() {
                        return;
                    }
                    let resolved = {
                        let mut guard = bg_syncer.lock().await;
                        if guard.is_cancelled() {
                            return;
                        }
                        resolve_unknown_recovery_status(
                            &bg_store,
                            &bg_blockchain,
                            &mut guard,
                            &bg_snap_enabled,
                            &bg_recovery_unknown,
                            bg_snap_permitted,
                        )
                        .await
                    };
                    if resolved {
                        let has_checkpoint = bg_store
                            .get_header_download_checkpoint()
                            .await
                            .ok()
                            .flatten()
                            .is_some();
                        let has_pending_target = !bg_fcu_head.load().head.is_zero();
                        if (has_checkpoint && bg_snap_enabled.load(Ordering::Acquire))
                            || has_pending_target
                        {
                            spawn_sync_loop(
                                &bg_runtime,
                                bg_syncer,
                                bg_store,
                                bg_blockchain,
                                bg_snap_enabled,
                                bg_recovery_unknown,
                                bg_snap_permitted,
                                bg_fcu_head,
                                bg_reorg_rejected_rev,
                                bg_retry_requested,
                                bg_diagnostics,
                                recovery_cancel,
                            );
                        }
                        return;
                    }
                    tokio::select! {
                        _ = recovery_cancel.cancelled() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(max_backoff);
                }
            });
        } else if has_checkpoint && sync_manager.snap_enabled.load(Ordering::Relaxed) {
            sync_manager.start_sync();
        }
        sync_manager
    }

    /// Sets a download-hint target (e.g. from missing-parent `engine_newPayload`) and starts
    /// the next sync cycle if the syncer is currently inactive.
    ///
    /// Never overwrites or supersedes an active explicit Engine API `forkchoiceUpdated` target
    /// at the current FCU epoch.
    pub fn sync_to_head(&self, fcu_head: H256) {
        if !self.set_head(fcu_head, false) {
            return;
        }
        self.store.notify_sync_status_changed();
        if !self.is_active() {
            self.start_sync();
        }
    }

    /// Fetches from peers, in the background, the bodies of `hashes` (blocks whose headers
    /// are stored) and stores them, so that a forkchoice update to `head` that needs them to
    /// replay a side branch succeeds when the consensus client retries it. A sync cycle
    /// cannot do this: it resumes only from a block whose state it can read, which a branch
    /// point reachable only through the state journal is not. At most one fetch runs at a
    /// time.
    ///
    /// A fetch that does not get every body never starts a sync: a sync cycle could not get
    /// these bodies, and by the time the fetch ends a later forkchoice update may have
    /// chosen another head. The next update that still needs them fetches them again.
    pub fn fetch_block_bodies(self: &Arc<Self>, hashes: Vec<H256>, head: H256) {
        self.fetch_block_bodies_with_guard(hashes, head, ());
    }

    /// Variant of [`Self::fetch_block_bodies`] holding a caller-supplied completion `guard`
    /// (such as an Auth-RPC shutdown drain token) until peer fetching and any in-flight
    /// `store.add_block_body` writes finish, and aborting promptly when `cancel_token` fires.
    pub fn fetch_block_bodies_with_guard<G: Send + 'static>(
        self: &Arc<Self>,
        hashes: Vec<H256>,
        head: H256,
        guard: G,
    ) {
        if self.cancel_token.is_cancelled() {
            return;
        }
        if self.body_fetch_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        self.body_fetches_started.fetch_add(1, Ordering::Relaxed);
        let manager = Arc::clone(self);
        self.runtime.spawn(async move {
            let _guard = guard;
            match fetch_and_store_bodies(
                &manager.peers,
                &manager.store,
                &hashes,
                &manager.cancel_token,
            )
            .await
            {
                Ok(true) => info!(
                    bodies = hashes.len(),
                    %head,
                    "Fetched the missing side-chain block bodies"
                ),
                Ok(false) => warn!(
                    %head,
                    "Peers did not serve every missing side-chain block body; the next forkchoice update fetches again"
                ),
                Err(error) => warn!(
                    %error,
                    %head,
                    "Fetching missing side-chain block bodies failed; the next forkchoice update fetches again"
                ),
            }
            manager.body_fetch_in_flight.store(false, Ordering::Release);
        });
    }

    /// How many [`Self::fetch_block_bodies`] fetches have started.
    pub fn body_fetches_started(&self) -> u64 {
        self.body_fetches_started.load(Ordering::Relaxed)
    }

    /// Whether a [`Self::fetch_block_bodies`] fetch is running.
    pub fn is_fetching_block_bodies(&self) -> bool {
        self.body_fetch_in_flight.load(Ordering::Acquire)
    }

    /// Sets an explicit Engine API `forkchoiceUpdated` sync target and starts the next sync
    /// cycle if the syncer is currently inactive. Callers at the Engine API boundary hold
    /// `Store::lock_fcu` so target updates serialize cleanly against sync publication.
    pub fn sync_to_fcu_head(&self, fcu_head: H256) {
        if !self.set_head(fcu_head, true) {
            return;
        }
        self.store.notify_sync_status_changed();
        if !self.is_active() {
            self.start_sync();
        }
    }

    /// Clears any outstanding sync target that was registered BEFORE the current authoritative
    /// FCU epoch (`cur.epoch < store.fcu_epoch()`), preventing a previously queued target from
    /// launching a stale cycle while preserving any newer download hint (e.g. a concurrent
    /// missing-parent `engine_newPayload`) registered AFTER the FCU commit bumped `fcu_epoch`.
    ///
    /// Steady-state fast path (no outstanding target): a single `AtomicBool::load(Acquire)`
    /// with zero atomic RMWs, zero heap allocation, and no duplicate sync-status notification.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn clear_superseded_sync_target(&self) {
        if !self.has_sync_target.load(Ordering::SeqCst) {
            return;
        }
        let _guard = self
            .target_write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.has_sync_target.load(Ordering::Relaxed) {
            return;
        }
        let epoch = self.store.fcu_epoch();
        let cur = **self.fcu_head.load();
        if cur.epoch >= epoch {
            return;
        }
        let rev = self.target_rev.fetch_add(1, Ordering::SeqCst) + 1;
        self.fcu_head.store(Arc::new(SyncTargetState {
            rev,
            epoch,
            head: H256::zero(),
            is_explicit_fcu: false,
        }));
        self.retry_requested.store(false, Ordering::Release);
        self.has_sync_target.store(false, Ordering::Release);
        drop(_guard);
        self.store.notify_sync_status_changed();
    }

    /// Unconditionally clears any outstanding sync target.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn clear_sync_target(&self) {
        if !self.has_sync_target.load(Ordering::Acquire) {
            return;
        }
        let _guard = self
            .target_write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.has_sync_target.load(Ordering::Relaxed) {
            return;
        }
        let rev = self.target_rev.fetch_add(1, Ordering::SeqCst) + 1;
        let epoch = self.store.fcu_epoch();
        self.fcu_head.store(Arc::new(SyncTargetState {
            rev,
            epoch,
            head: H256::zero(),
            is_explicit_fcu: false,
        }));
        self.retry_requested.store(false, Ordering::Release);
        self.has_sync_target.store(false, Ordering::Release);
        drop(_guard);
        self.store.notify_sync_status_changed();
    }

    /// Returns the syncer's current syncmode (either snap or full).
    ///
    /// Reports `SyncMode::Snap` while either configured/committed `snap_enabled` is set OR an
    /// active Snap / Full->Snap preflight cycle or recovery latch is in progress
    /// (`store.is_snap_sync_active()`), so `engine_newPayload` stops entering execution before
    /// destructive invalidation runs.
    pub fn sync_mode(&self) -> SyncMode {
        if self.snap_enabled.load(Ordering::Acquire) || self.store.is_snap_sync_active() {
            if self.witness_mode_configured {
                SyncMode::Witness
            } else {
                SyncMode::Snap
            }
        } else {
            SyncMode::Full
        }
    }

    /// The snap protocol version state sync is configured to use.
    pub fn snap_version(&self) -> SnapVersion {
        self.snap_version
    }

    /// Disables snapsync mode unless committed Snap state recovery is actively in progress
    /// (in which case Snap must remain enabled until pivot publication completes).
    pub fn disable_snap(&self) {
        if self.recovery_status_unknown.load(Ordering::Acquire)
            || self.store.is_snap_recovery_in_progress().unwrap_or(true)
        {
            warn!("Ignoring disable_snap() while committed Snap recovery is in progress");
            return;
        }
        crate::sync::complete_snap_to_full_transition(
            &self.snap_enabled,
            None,
            &self.store,
            &self.blockchain,
        );
    }

    /// Returns a snapshot of the current sync diagnostics with live values.
    pub async fn get_sync_diagnostics(&self) -> SyncDiagnostics {
        use crate::metrics::METRICS;
        use std::sync::atomic::Ordering::Relaxed;

        let mut diag = self.diagnostics.read().await.clone();

        // Compute live pivot age
        if let Some(ts) = diag.pivot_timestamp {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            diag.pivot_age_seconds = Some(now.saturating_sub(ts));
        }

        // Populate live progress from METRICS atomics
        let headers = METRICS.downloaded_headers.get();
        let accounts_downloaded = METRICS.downloaded_account_tries.load(Relaxed);
        let accounts_inserted = METRICS.account_tries_inserted.load(Relaxed);
        let storage_downloaded = METRICS.storage_leaves_downloaded.get();
        let storage_inserted = METRICS.storage_leaves_inserted.get();

        if headers > 0 {
            diag.phase_progress
                .insert("headers_downloaded".into(), headers);
        }
        if accounts_downloaded > 0 {
            diag.phase_progress
                .insert("accounts_downloaded".into(), accounts_downloaded);
        }
        if accounts_inserted > 0 {
            diag.phase_progress
                .insert("accounts_inserted".into(), accounts_inserted);
        }
        if storage_downloaded > 0 {
            diag.phase_progress
                .insert("storage_slots_downloaded".into(), storage_downloaded);
        }
        if storage_inserted > 0 {
            diag.phase_progress
                .insert("storage_slots_inserted".into(), storage_inserted);
        }

        diag
    }

    /// Returns a reference to the diagnostics RwLock for updating from the sync code.
    pub fn diagnostics(&self) -> &Arc<tokio::sync::RwLock<SyncDiagnostics>> {
        &self.diagnostics
    }

    /// Updates the active sync target. Returns `true` when the caller should wake an idle
    /// syncer, or `false` when an unrelated `newPayload` download hint is ignored because a
    /// different explicit Engine API `forkchoiceUpdated` target is already active at the
    /// current FCU epoch.
    ///
    /// Deduplicates identical `(head, epoch)` publications without bumping `target_rev` so
    /// repeated FCUs cannot starve an active reverse header walk or Snap escalation, while
    /// allowing late matching `newPayload` hints to wake or retry an idle/finishing syncer
    /// without relinquishing explicit FCU ownership.
    #[allow(clippy::arithmetic_side_effects)]
    fn set_head(&self, fcu_head: H256, is_explicit_fcu: bool) -> bool {
        {
            let _guard = self
                .target_write_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let epoch = self.store.fcu_epoch();
            let cur = **self.fcu_head.load();
            if !is_explicit_fcu && !fcu_head.is_zero() {
                if cur.is_explicit_fcu && !cur.head.is_zero() && cur.epoch == epoch {
                    if cur.head == fcu_head {
                        // Late matching `newPayload` for our explicit target: preserve
                        // explicit ownership and `rev`, and request a wake/retry so a
                        // newly stored pending chain is picked up immediately.
                        self.retry_requested.store(true, Ordering::Release);
                        return true;
                    }
                    return false;
                }
                if !cur.is_explicit_fcu && cur.head == fcu_head && cur.epoch == epoch {
                    self.retry_requested.store(true, Ordering::Release);
                    return true;
                }
            } else if is_explicit_fcu
                && !fcu_head.is_zero()
                && cur.is_explicit_fcu
                && cur.head == fcu_head
                && cur.epoch == epoch
            {
                // Repeated identical explicit FCU at the same `(head, epoch)`: keep `rev`
                // unchanged so an in-flight walk / recovery check is not discarded. If this
                // revision was terminally rejected for exceeding `--max-reorg-depth`, suppress
                // restarting work until a new target or authoritative FCU epoch arrives;
                // transient failures never set `reorg_rejected_rev` and still wake an idle syncer.
                let rejected = self.reorg_rejected_rev.load(Ordering::Acquire);
                if rejected != u64::MAX && rejected == cur.rev {
                    return false;
                }
                self.retry_requested.store(true, Ordering::Release);
                return true;
            }
            let rev = self.target_rev.fetch_add(1, Ordering::SeqCst) + 1;
            self.fcu_head.store(Arc::new(SyncTargetState {
                rev,
                epoch,
                head: fcu_head,
                is_explicit_fcu: is_explicit_fcu && !fcu_head.is_zero(),
            }));
            self.retry_requested.store(false, Ordering::Release);
            self.has_sync_target
                .store(!fcu_head.is_zero(), Ordering::SeqCst);
            // Revalidate `fcu_epoch` AFTER publishing `has_sync_target` (Dekker ordering):
            // if an authoritative FCU advanced `fcu_epoch` while we were registering a target
            // (and skipped `clear_superseded_sync_target` while `has_sync_target` was still
            // false), retire the obsolete entry immediately so it can never remain exposed.
            let post_epoch = self.store.fcu_epoch();
            if !fcu_head.is_zero() && post_epoch != epoch {
                let clear_rev = self.target_rev.fetch_add(1, Ordering::SeqCst) + 1;
                self.fcu_head.store(Arc::new(SyncTargetState {
                    rev: clear_rev,
                    epoch: post_epoch,
                    head: H256::zero(),
                    is_explicit_fcu: false,
                }));
                self.has_sync_target.store(false, Ordering::Release);
                return false;
            }
        }
        // `eth_syncing` compares the head with this target.
        self.store.forget_synced();
        true
    }

    /// Returns true is the syncer is active
    fn is_active(&self) -> bool {
        self.syncer.try_lock().is_err()
    }

    /// Keeps this manager from starting sync cycles for as long as the returned guard
    /// lives, for the fuzz harness, which has no peers to sync from: a cycle would only
    /// run through its retries and outlive the input that started it. `None` if a cycle
    /// is running already.
    #[cfg(feature = "fuzzing")]
    pub fn hold_sync_cycles(&self) -> Option<Box<dyn std::any::Any + Send + Sync>> {
        let guard = self.syncer.clone().try_lock_owned().ok()?;
        Some(Box::new(guard))
    }

    /// Attempts to sync to the last received fcu head
    /// Will do nothing if the syncer is already involved in a sync process
    /// If the sync process would require multiple sync cycles (such as snap sync), starts all required sync cycles until the sync is complete
    fn start_sync(&self) {
        spawn_sync_loop(
            &self.runtime,
            self.syncer.clone(),
            self.store.clone(),
            self.blockchain.clone(),
            self.snap_enabled.clone(),
            self.recovery_status_unknown.clone(),
            self.snap_permitted,
            self.fcu_head.clone(),
            self.reorg_rejected_rev.clone(),
            self.retry_requested.clone(),
            self.diagnostics.clone(),
            self.cancel_token.clone(),
        );
    }

    /// The head hash of the last forkchoice update at the current FCU epoch, or zero before
    /// the first one (or once superseded by a newer authoritative FCU).
    pub fn get_last_fcu_head(&self) -> H256 {
        let state = **self.fcu_head.load();
        if state.head.is_zero() || state.epoch != self.store.fcu_epoch() {
            return H256::zero();
        }
        state.head
    }
}

/// Re-verifies `SNAP_RECOVERY_IN_PROGRESS_KEY` after a transient startup read error while holding
/// the `syncer` mutex. Returns `true` once ground truth has been established (whether recovery is
/// active or absent), or `false` if the marker is still unreadable (keeping sync and FCU gated).
async fn resolve_unknown_recovery_status(
    store: &Store,
    blockchain: &Arc<Blockchain>,
    syncer: &mut Syncer,
    snap_enabled: &AtomicBool,
    recovery_status_unknown: &AtomicBool,
    snap_permitted: bool,
) -> bool {
    if !recovery_status_unknown.load(Ordering::Acquire) {
        return true;
    }
    match store.is_snap_recovery_in_progress() {
        Err(e) => {
            error!(
                error = %e,
                "Snap recovery marker still unreadable; keeping sync and FCU gated"
            );
            false
        }
        Ok(true) => {
            syncer.set_snap_recovery_in_progress(true);
            snap_enabled.store(true, Ordering::SeqCst);
            recovery_status_unknown.store(false, Ordering::Release);
            true
        }
        Ok(false) => {
            let _fcu_guard = store.lock_fcu().await;
            syncer.set_snap_recovery_in_progress(false);
            let latest_block = store.get_latest_block_number().unwrap_or(0);
            let chain_config = store.get_chain_config();
            let is_synced = if chain_config.terminal_total_difficulty_passed {
                latest_block > 0
            } else if let Some(merge_block) = chain_config.merge_netsplit_block {
                latest_block > merge_block
            } else {
                false
            };
            let use_snap = snap_permitted && !is_synced;
            if use_snap {
                snap_enabled.store(true, Ordering::SeqCst);
                blockchain.set_state_sync_active(true);
                blockchain.set_state_sync_needs_trie_nodes(state_sync_needs_trie_nodes(
                    true,
                    syncer.snap_version(),
                    &chain_config,
                    current_unix_time(),
                ));
                recovery_status_unknown.store(false, Ordering::Release);
                store.set_snap_recovery_latched(false);
            } else {
                if let Err(e) = store.clear_snap_state_locked(_fcu_guard).await {
                    warn!(
                        "Failed to clear stale snap state after recovery probe; preserving snap state: {e}"
                    );
                    return false;
                }
                recovery_status_unknown.store(false, Ordering::Release);
                store.set_snap_recovery_latched(false);
                crate::sync::complete_snap_to_full_transition(
                    snap_enabled,
                    None,
                    store,
                    blockchain,
                );
            }
            true
        }
    }
}

#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)]
fn spawn_sync_loop(
    runtime: &tokio::runtime::Handle,
    syncer: Arc<Mutex<Syncer>>,
    store: Store,
    blockchain: Arc<Blockchain>,
    snap_enabled: Arc<AtomicBool>,
    recovery_status_unknown: Arc<AtomicBool>,
    snap_permitted: bool,
    fcu_head: Arc<ArcSwap<SyncTargetState>>,
    reorg_rejected_rev: Arc<AtomicU64>,
    retry_requested: Arc<AtomicBool>,
    diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    cancel_token: CancellationToken,
) {
    if cancel_token.is_cancelled() {
        return;
    }
    runtime.spawn(async move {
        // Wake-after-release loop: if a replacement target arrives just before we drop
        // the `syncer` guard, re-acquire it so no target is ever stranded.
        loop {
            if cancel_token.is_cancelled() {
                return;
            }
            // If we can't get hold of the syncer, then it means that there is an active sync in process
            let Ok(mut syncer) = syncer.try_lock() else {
                return;
            };
            let mut heal_wait_done = false;
            let mut committed_recovery_backoff = Duration::from_millis(500);
            let mut last_seen_rev;
            loop {
                if syncer.is_cancelled() {
                    return;
                }
                // If startup could not read `SNAP_RECOVERY_IN_PROGRESS_KEY`, re-verify
                // before allowing any sync cycle or dropping fail-closed FCU gating.
                if recovery_status_unknown.load(Ordering::Acquire)
                    && !resolve_unknown_recovery_status(
                        &store,
                        &blockchain,
                        &mut syncer,
                        &snap_enabled,
                        &recovery_status_unknown,
                        snap_permitted,
                    )
                    .await
                {
                    return;
                }
                // P1 #1 + P1 #2: Finalize any pending canonical pivot WAL sync BEFORE checking
                // sync-target eligibility (`sync_head.is_zero()` / `fcu_epoch` / `snap_enabled`)
                // so a zeroed or cleared target can never strand `is_snap_sync_active()` gating
                // fork-choice admission. Uses `Store::finalize_pending_canonical_wal` inside ONE
                // serialized, cancellation-safe blocking closure.
                if store.is_canonical_wal_sync_pending() {
                    let store_for_wal = store.clone();
                    let store_for_cb = store.clone();
                    let snap_recovery = syncer.snap_recovery_flag();
                    let snap_enabled_cb = snap_enabled.clone();
                    let blockchain_cb = blockchain.clone();
                    let blockchain_post_wal = blockchain_cb.clone();
                    let finalize_res = crate::sync::finalize_pending_canonical_wal_and_notify(
                        store_for_wal,
                        None,
                        Some(blockchain_post_wal),
                        move || {
                            crate::sync::complete_snap_to_full_transition(
                                &snap_enabled_cb,
                                Some(&snap_recovery),
                                &store_for_cb,
                                &blockchain_cb,
                            );
                        },
                    )
                    .await;
                    match finalize_res {
                        Ok(finalized) => {
                            committed_recovery_backoff = Duration::from_millis(500);
                            if finalized {
                                let datadir = syncer.datadir().to_path_buf();
                                let cancel = syncer.cancel_token().clone();
                                if store.is_inline_merkle_v2() {
                                    let staging_dir = datadir.join(
                                        crate::sync::flat_staging::FLAT_STAGING_DIR_NAME,
                                    );
                                    if let Err(err) =
                                        crate::sync::flat_staging::retire_and_delete_staging_dir_async(
                                            staging_dir,
                                            cancel.clone(),
                                        )
                                        .await
                                    {
                                        warn!(
                                            error = %err,
                                            "Failed to retire flat staging after deferred canonical WAL confirmation"
                                        );
                                    }
                                    crate::sync::flat_staging::discard_unfinished_state_file(
                                        &store,
                                    )
                                    .await;
                                }
                                let cleanup_guard =
                                    crate::sync::snap_cycle_barrier(&datadir).read_owned().await;
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _guard = cleanup_guard;
                                    crate::utils::delete_leaves_folder_cancellable(
                                        &datadir, &cancel,
                                    );
                                })
                                .await;
                            }
                        }
                        Err(err) => {
                            warn!(
                                error = %err,
                                "Deferred canonical WAL sync retry failed; backing off independently of sync target"
                            );
                            let delay = committed_recovery_backoff;
                            committed_recovery_backoff =
                                (committed_recovery_backoff * 2).min(Duration::from_secs(5));
                            tokio::select! {
                                _ = syncer.cancel_token().cancelled() => return,
                                _ = tokio::time::sleep(delay) => {}
                            }
                            continue;
                        }
                    }
                }
                let SyncTargetState {
                    rev: target_rev,
                    epoch: target_epoch,
                    head: sync_head,
                    is_explicit_fcu,
                } = **fcu_head.load();
                last_seen_rev = target_rev;
                // No forkchoice head yet (e.g. right after a node restart, before the
                // first forkchoiceUpdate, or cleared after an authoritative FCU settled).
                if sync_head.is_zero() {
                    info!(
                        "No forkchoice head yet (e.g. after a node restart); waiting for the next forkchoice update to start syncing"
                    );
                    break;
                }
                if store.fcu_epoch() != target_epoch {
                    info!(
                        ?sync_head,
                        target_epoch,
                        current_epoch = store.fcu_epoch(),
                        "Sync target superseded by newer authoritative FCU before cycle start; skipping"
                    );
                    break;
                }
                let rejected = reorg_rejected_rev.load(Ordering::Acquire);
                if rejected != u64::MAX && rejected == target_rev {
                    info!(
                        ?sync_head,
                        target_rev,
                        "Skipping sync target already terminally rejected by max_reorg_depth"
                    );
                    break;
                }
                // A node that was following the tip and is asked to sync to an unknown
                // head is almost always seeing the FCU/newPayload ordering race: the
                // payload behind that head simply has not reached us (or anyone) yet.
                // Give `engine_newPayload` a bounded window to deliver it before paying
                // for a peer-download sync cycle — EXCEPT during committed Snap recovery
                // (where FCU publication is gated on Snap completion, so returning early on
                // a locally reachable target would leave recovery stalled).
                let committed_recovery_active = store.is_canonical_wal_sync_pending()
                    || store
                        .is_snap_recovery_in_progress()
                        .unwrap_or_else(|_| store.is_snap_sync_active());
                if !heal_wait_done && !committed_recovery_active && was_recently_at_tip(&store).await
                {
                    heal_wait_done = true;
                    if wait_for_newpayload_heal(&store, &fcu_head, &cancel_token).await {
                        break;
                    }
                    // The wait expired: re-read the latest head (it may have advanced
                    // while we waited) and start a real cycle.
                    continue;
                }
                heal_wait_done = true;
                retry_requested.store(false, Ordering::Release);
                let prev_checkpoint = store
                    .get_header_download_checkpoint()
                    .await
                    .ok()
                    .flatten();
                // Start the sync cycle
                diagnostics.write().await.sync_cycles_started += 1;
                let target_guard = crate::sync::SyncTargetGuard::with_shared_target(
                    target_epoch,
                    target_rev,
                    sync_head,
                    is_explicit_fcu,
                    fcu_head.clone(),
                )
                .with_reorg_rejected_rev(reorg_rejected_rev.clone());
                syncer
                    .start_sync_with_target(sync_head, store.clone(), target_guard.clone())
                    .await;
                if syncer.is_cancelled() {
                    return;
                }
                // Continue if we have an ongoing snap sync checkpoint OR a replacement
                // sync target arrived while this cycle ran — UNLESS the current target
                // revision was terminally rejected for exceeding `max_reorg_depth` (wait
                // for a replacement target instead of busy-looping on the checkpoint).
                let SyncTargetState {
                    rev: latest_rev,
                    epoch: latest_epoch,
                    head: latest_head,
                    is_explicit_fcu: latest_is_explicit_fcu,
                } = **fcu_head.load();
                if target_guard.is_rev_reorg_rejected(latest_rev) {
                    break;
                }
                // Fail closed on transient recovery-marker read errors by consulting the
                // in-memory `snap_recovery_latched` latch (`store.is_snap_sync_active()`),
                // so checkpointless committed recovery keeps retrying with bounded backoff.
                let committed_recovery = store.is_canonical_wal_sync_pending()
                    || store
                        .is_snap_recovery_in_progress()
                        .unwrap_or_else(|_| store.is_snap_sync_active());
                let snap_mode_or_recovery =
                    snap_enabled.load(Ordering::Acquire) || committed_recovery;
                // Only retry Snap checkpoints / committed recovery automatically when the active
                // target is an explicit Engine API FCU (a non-explicit `newPayload` download hint
                // cannot authorize destructive Snap invalidation or pivot publication, so retrying
                // on an unchanged hint would spin indefinitely).
                let cur_checkpoint = if snap_mode_or_recovery && latest_is_explicit_fcu {
                    store.get_header_download_checkpoint().await.ok().flatten()
                } else {
                    None
                };
                let has_snap_checkpoint = cur_checkpoint.is_some();
                let has_replacement_target = latest_rev != target_rev
                    && !latest_head.is_zero()
                    && store.fcu_epoch() == latest_epoch;
                let retry_same_target = retry_requested.swap(false, Ordering::AcqRel)
                    && !latest_head.is_zero()
                    && store.fcu_epoch() == latest_epoch
                    && !crate::sync::sync_head_executed_verified(&store, latest_head)
                        .unwrap_or(false);
                let retry_committed_recovery = committed_recovery
                    && latest_is_explicit_fcu
                    && !latest_head.is_zero()
                    && store.fcu_epoch() == latest_epoch;
                let retry_pending_wal = store.is_canonical_wal_sync_pending();
                if !has_snap_checkpoint
                    && !has_replacement_target
                    && !retry_same_target
                    && !retry_committed_recovery
                    && !retry_pending_wal
                {
                    break;
                }
                let checkpoint_advanced = cur_checkpoint != prev_checkpoint;
                if has_replacement_target || checkpoint_advanced {
                    committed_recovery_backoff = Duration::from_millis(500);
                } else if (has_snap_checkpoint || retry_committed_recovery || retry_pending_wal)
                    && !retry_same_target
                {
                    // Target revision and checkpoint are both unchanged (no progress made, e.g.
                    // missing ancestor with no peer available or checkpointless committed
                    // recovery after transient peer failure). Back off while waking immediately
                    // on cancellation or a new sync target/status notification.
                    let mut sync_status_rx = store.sync_status_changes();
                    let delay = committed_recovery_backoff;
                    committed_recovery_backoff =
                        (committed_recovery_backoff * 2).min(Duration::from_secs(5));
                    if fcu_head.load().rev == latest_rev {
                        tokio::select! {
                            _ = syncer.cancel_token().cancelled() => return,
                            _ = sync_status_rx.changed() => {}
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                }
            }
            drop(syncer);
            if cancel_token.is_cancelled() {
                return;
            }
            // Re-check after releasing the lock so a replacement target or late matching
            // payload hint published just before `drop(syncer)` cannot be stranded.
            let SyncTargetState {
                rev: post_rev,
                epoch: post_epoch,
                head: post_head,
                ..
            } = **fcu_head.load();
            let post_rejected = {
                let r = reorg_rejected_rev.load(Ordering::Acquire);
                r != u64::MAX && r == post_rev
            };
            let post_retry = (retry_requested.load(Ordering::Acquire)
                || store.is_canonical_wal_sync_pending())
                && !post_rejected
                && !post_head.is_zero()
                && store.fcu_epoch() == post_epoch
                && !crate::sync::sync_head_executed_verified(&store, post_head)
                    .unwrap_or(false);
            if !store.is_canonical_wal_sync_pending()
                && (post_rejected
                    || (post_rev == last_seen_rev && !post_retry)
                    || post_head.is_zero()
                    || store.fcu_epoch() != post_epoch)
            {
                return;
            }
        }
    });
}

/// True when the latest executed block is recent enough that this node was following the
/// chain tip moments ago — as opposed to being cold, restarting, or mid-sync. Only then
/// is a missing forkchoice head likely to be a payload that has not reached us through
/// `engine_newPayload` yet rather than a real gap to download.
async fn was_recently_at_tip(store: &Store) -> bool {
    let latest = match store.get_latest_block_number() {
        Ok(number) if number > 0 => number,
        _ => return false,
    };
    let Ok(Some(header)) = store.get_block_header(latest) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    now.saturating_sub(header.timestamp) <= RECENT_TIP_MAX_AGE_SECS
}

/// Polls for up to `NEWPAYLOAD_HEAL_WAIT` for the latest forkchoice head to become locally
/// executed (delivered via `engine_newPayload`). Returns true if it did, in which case a
/// sync cycle would be wasted work. Re-reads the head on every poll so newer FCUs arriving
/// during the wait are accounted for.
#[allow(clippy::arithmetic_side_effects)]
async fn wait_for_newpayload_heal(
    store: &Store,
    fcu_head: &ArcSwap<SyncTargetState>,
    cancel_token: &CancellationToken,
) -> bool {
    let deadline = tokio::time::Instant::now() + NEWPAYLOAD_HEAL_WAIT;
    while tokio::time::Instant::now() < deadline {
        if cancel_token.is_cancelled() {
            return true;
        }
        let SyncTargetState {
            epoch: target_epoch,
            head,
            ..
        } = **fcu_head.load();
        if head.is_zero() || store.fcu_epoch() != target_epoch {
            return true;
        }
        match sync_head_executed_verified(store, head) {
            Ok(true) => {
                info!(
                    ?head,
                    "Forkchoice head arrived via engine_newPayload while waiting; skipping sync cycle"
                );
                return true;
            }
            Ok(false) => {}
            Err(error) => {
                warn!(
                    %error,
                    "Failed to check local state for forkchoice head; starting sync cycle"
                );
                return false;
            }
        }
        tokio::select! {
            biased;
            () = cancel_token.cancelled() => return true,
            () = sleep(NEWPAYLOAD_HEAL_POLL) => {}
        }
    }
    false
}

/// Whether a snap sync starting at `now` depends on `GetTrieNodes`, which decides whether
/// snap/2 is withheld from peers until the sync commits to the snap/2 path.
///
/// Only a snap/1 state sync asks for trie nodes, and that is the sync this node runs
/// exactly when Amsterdam is not active yet: snap/2 reconciles with access lists, which a
/// pivot before the fork does not have, so a sync that starts before the fork runs snap/1,
/// and one that crosses the fork finishes on snap/1, which peers keep serving.
///
/// Keying this on "a snap sync is running" instead would be circular and would strand the
/// snap/2 path permanently: withholding snap/2 means never negotiating it, which means never
/// finding a snap/2 peer, which means always falling back to snap/1 and never clearing the
/// flag.
///
/// An operator pin overrides the fork check: [`SnapVersion::V1`] always syncs with snap/1,
/// so it needs trie nodes after the fork too, and [`SnapVersion::V2`] never does.
pub(crate) fn state_sync_needs_trie_nodes(
    snap_enabled: bool,
    snap_version: SnapVersion,
    chain_config: &ChainConfig,
    now: u64,
) -> bool {
    if !snap_enabled {
        return false;
    }
    match snap_version {
        SnapVersion::Auto => !chain_config.is_amsterdam_activated(now),
        SnapVersion::V1 => true,
        SnapVersion::V2 => false,
    }
}

/// Fetches the bodies of `hashes` from peers, each checked against its stored header,
/// and stores them. `Ok(false)` when a header is not stored or peers did not serve
/// every body.
#[allow(clippy::indexing_slicing)]
async fn fetch_and_store_bodies(
    peers: &PeerHandler,
    store: &Store,
    hashes: &[H256],
    cancel_token: &CancellationToken,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    if cancel_token.is_cancelled() {
        return Ok(false);
    }
    let mut headers = Vec::with_capacity(hashes.len());
    for hash in hashes {
        if cancel_token.is_cancelled() {
            return Ok(false);
        }
        match store.get_block_header_by_hash(*hash)? {
            Some(header) => headers.push(header),
            None => return Ok(false),
        }
    }
    let mut peers = peers.clone();
    let mut remaining = headers.as_slice();
    while !remaining.is_empty() {
        if cancel_token.is_cancelled() {
            return Ok(false);
        }
        let chunk = &remaining[..remaining.len().min(MAX_BLOCK_BODIES_TO_REQUEST)];
        // Bodies come back validated against their headers, as a leading run.
        let bodies_opt = tokio::select! {
            biased;
            () = cancel_token.cancelled() => return Ok(false),
            res = peers.request_block_bodies(chunk) => res?,
        };
        let Some(bodies) = bodies_opt else {
            return Ok(false);
        };
        if bodies.is_empty() {
            return Ok(false);
        }
        let served = bodies.len();
        for (header, body) in chunk.iter().zip(bodies) {
            if cancel_token.is_cancelled() {
                return Ok(false);
            }
            store.add_block_body(header.hash(), body).await?;
        }
        remaining = &remaining[served..];
    }
    Ok(true)
}

#[cfg(test)]
mod trie_node_dependency_tests {
    use super::*;

    pub(super) fn config_with_amsterdam_at(amsterdam_time: Option<u64>) -> ChainConfig {
        ChainConfig {
            amsterdam_time,
            ..Default::default()
        }
    }

    #[test]
    fn a_snap_sync_before_the_fork_needs_trie_nodes() {
        for amsterdam_time in [None, Some(2_000)] {
            assert!(state_sync_needs_trie_nodes(
                true,
                SnapVersion::Auto,
                &config_with_amsterdam_at(amsterdam_time),
                1_000
            ));
        }
    }

    #[test]
    fn a_snap_sync_after_the_fork_does_not_need_trie_nodes() {
        assert!(!state_sync_needs_trie_nodes(
            true,
            SnapVersion::Auto,
            &config_with_amsterdam_at(Some(1_000)),
            1_000
        ));
    }

    /// Pinning the snap version decides the answer on both sides of the fork, and a
    /// node that is not snap syncing never needs trie nodes, whatever the pin.
    #[test]
    fn the_snap_version_pin_overrides_the_fork_check() {
        let before_fork = config_with_amsterdam_at(Some(2_000));
        let after_fork = config_with_amsterdam_at(Some(1_000));
        for (snap_version, before, after) in [
            (SnapVersion::Auto, true, false),
            (SnapVersion::V1, true, true),
            (SnapVersion::V2, false, false),
        ] {
            assert_eq!(
                state_sync_needs_trie_nodes(true, snap_version, &before_fork, 1_000),
                before,
                "{snap_version} before the fork"
            );
            assert_eq!(
                state_sync_needs_trie_nodes(true, snap_version, &after_fork, 1_000),
                after,
                "{snap_version} after the fork"
            );
            for config in [&before_fork, &after_fork] {
                assert!(
                    !state_sync_needs_trie_nodes(false, snap_version, config, 1_000),
                    "{snap_version} without snap sync"
                );
            }
        }
    }
    #[tokio::test]
    async fn wait_for_newpayload_heal_exits_immediately_on_cancel() {
        let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        let fcu_head = ArcSwap::from_pointee(SyncTargetState {
            rev: 1,
            epoch: store.fcu_epoch(),
            head: H256::repeat_byte(0x42),
            is_explicit_fcu: true,
        });
        let cancel = CancellationToken::new();
        cancel.cancel();
        let started = tokio::time::Instant::now();
        assert!(wait_for_newpayload_heal(&store, &fcu_head, &cancel).await);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancelled heal wait must exit promptly instead of sleeping NEWPAYLOAD_HEAL_WAIT"
        );
    }
}

#[cfg(test)]
#[path = "sync_manager_soundness_tests.rs"]
mod sync_manager_soundness_tests;
