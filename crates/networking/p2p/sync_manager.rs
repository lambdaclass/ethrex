use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
use tracing::{info, warn};

use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    peer_handler::PeerHandler,
    sync::{
        BackfillConfig, HistoryChain, SyncDiagnostics, SyncMode, Syncer,
        reconcile_history_bounds_when_synced, run_history_backfill, sync_head_executed,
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

/// Maximum concurrent single-block body refetches triggered by FCU replay recovery.
const MAX_IN_FLIGHT_BODY_REFETCHES: usize = 16;

/// State protected by `SyncManager::fcu_head_write_lock`.
#[derive(Debug, Default)]
struct FcuHeadWriteState {
    seq: u64,
    /// `(head, canonical_epoch)` whose sync cycle returned
    /// [`crate::sync::SyncCycleOutcome::WaitForNewerHead`] while it was still the latest
    /// forkchoice target. Repeated `sync_to_head` calls for the same hash at the same canonical
    /// epoch are suppressed until a different head arrives or local canonical state advances.
    exhausted_head: Option<(H256, u64)>,
}

/// Abstraction to interact with the active sync process without disturbing it
#[derive(Debug)]
pub struct SyncManager {
    /// This is also held by the Syncer and allows tracking it's latest syncmode
    /// It is a READ_ONLY value, as modifications will disrupt the current active sync progress
    snap_enabled: Arc<AtomicBool>,
    blockchain: Arc<Blockchain>,
    peer_handler: PeerHandler,
    body_refetch_in_flight: Arc<std::sync::Mutex<std::collections::HashSet<H256>>>,
    syncer: Arc<Mutex<Syncer>>,
    /// Shared with the peer handler, where snap sync reads it to place its pivot.
    last_fcu_head: Arc<Mutex<H256>>,
    /// Lock-free mirror on `PeerHandler` updated synchronously under `fcu_head_write_lock` so
    /// `update_pivot` immediately observes new forkchoice heads without racing deferred writes.
    synced_fcu_head: Arc<arc_swap::ArcSwapOption<H256>>,
    /// The same head together with a monotonic target sequence number and the store's settled
    /// canonical epoch when it was set, readable without a lock: `eth_syncing` and the sync
    /// cycle read it here, so a concurrent reader can never make them fail or skip a cycle.
    fcu_head: Arc<ArcSwap<(H256, u64, u64)>>,
    /// Serializes `set_head` sequence allocation, exhausted-head suppression, and `fcu_head`
    /// publication so concurrent publishers can never overwrite a newer sequence with an older one.
    fcu_head_write_lock: Arc<std::sync::Mutex<FcuHeadWriteState>>,
    store: Store,
    diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    /// The runtime the manager was created on. Sync cycles are spawned there whatever
    /// runtime the forkchoice update that starts them is served on.
    runtime: tokio::runtime::Handle,
}

impl SyncManager {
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
        // Whether snap sync is permitted at all, captured from the configured mode before
        // the auto-switch below can flip `snap_enabled` to full. The unreachable-state
        // recovery uses this to avoid escalating a `--syncmode full` node into snap.
        let snap_permitted = matches!(sync_mode, SyncMode::Snap);
        let snap_enabled = Arc::new(AtomicBool::new(snap_permitted));

        // Clone the shared handles the optional backfill task needs before
        // `peer_handler`/`cancel_token`/`blockchain` are moved into the Syncer below.
        let backfill_peers = peer_handler.clone();
        let backfill_cancel = cancel_token.clone();
        let backfill_blockchain = blockchain.clone();

        let needs_trie_nodes = state_sync_needs_trie_nodes(
            snap_enabled.load(Ordering::Relaxed),
            &store.get_chain_config(),
            current_unix_time(),
        );
        blockchain.set_state_sync_needs_trie_nodes(needs_trie_nodes);

        // Fetch checkpoint once to avoid duplicate DB reads
        let has_checkpoint = store
            .get_header_download_checkpoint()
            .await
            .unwrap_or_else(|e| {
                warn!("Failed to read header download checkpoint: {e}");
                None
            })
            .is_some();

        // Auto-switch from snap to full sync if node already has synced state.
        // For post-merge networks (terminal_total_difficulty_passed), any stored
        // block > 0 means the node has previously synced. For pre-merge networks,
        // use merge_netsplit_block as threshold to avoid false positives in hive tests.
        if snap_enabled.load(Ordering::Relaxed) {
            let latest_block = store.get_latest_block_number().unwrap_or(0);
            let chain_config = store.get_chain_config();
            let is_synced = if chain_config.terminal_total_difficulty_passed {
                latest_block > 0
            } else if let Some(merge_block) = chain_config.merge_netsplit_block {
                latest_block > merge_block
            } else {
                false
            };
            if is_synced {
                info!("Node has synced state (block {latest_block}), switching to full sync");
                snap_enabled.store(false, Ordering::Relaxed);
                blockchain.set_state_sync_needs_trie_nodes(false);
                if has_checkpoint && let Err(e) = store.clear_snap_state().await {
                    warn!("Failed to clear stale snap state: {e}");
                }
            }
        }

        let diagnostics = Arc::new(tokio::sync::RwLock::new(SyncDiagnostics::default()));
        let blockchain_for_manager = blockchain.clone();
        // Shared with every clone of the peer handler so snap sync can pivot onto it.
        let last_fcu_head = peer_handler.latest_fcu_head.clone();
        let synced_fcu_head = peer_handler.synced_fcu_head.clone();
        let manager_peers = peer_handler.clone();
        let syncer = Arc::new(Mutex::new(Syncer::new(
            peer_handler,
            snap_enabled.clone(),
            snap_permitted,
            cancel_token,
            blockchain,
            datadir,
            diagnostics.clone(),
        )));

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
        let initial_fcu_head = *last_fcu_head.lock().await;
        let initial_epoch = store.canonical_epoch();
        let fcu_head = Arc::new(ArcSwap::from_pointee((initial_fcu_head, 0, initial_epoch)));
        let fcu_head_write_lock = Arc::new(std::sync::Mutex::new(FcuHeadWriteState::default()));
        let sync_manager = Self {
            snap_enabled,
            blockchain: blockchain_for_manager,
            peer_handler: manager_peers,
            body_refetch_in_flight: Arc::new(std::sync::Mutex::new(
                std::collections::HashSet::new(),
            )),
            syncer,
            last_fcu_head,
            synced_fcu_head,
            fcu_head,
            fcu_head_write_lock,
            store: store.clone(),
            diagnostics,
            runtime: tokio::runtime::Handle::current(),
        };
        // If the node was in the middle of a sync and then re-started we must resume syncing
        // Otherwise we will incorreclty assume the node is already synced and work on invalid state
        // Skip if the auto-switch already transitioned to full sync (snap_enabled is now false)
        if has_checkpoint && sync_manager.snap_enabled.load(Ordering::Relaxed) {
            sync_manager.start_sync();
        }
        sync_manager
    }

    /// Sets the latest fcu head and starts the next sync cycle if the syncer is currently inactive
    pub fn sync_to_head(&self, fcu_head: H256) {
        let should_start_sync = self.set_head(fcu_head);
        self.store.notify_sync_status_changed();
        if should_start_sync && !self.is_active() {
            self.start_sync();
        }
    }

    /// Refetches a single missing or corrupted stored block (header if missing, plus body)
    /// for `block_hash` from peers, verifies the body commitments against the header
    /// (`validate_block_body`), and stores the verified block on success. Also triggers
    /// [`Self::sync_to_head`] if `fcu_head` is not yet locally executed.
    pub fn refetch_block_body(&self, block_hash: H256, fcu_head: H256) {
        let should_spawn = {
            let mut in_flight = self
                .body_refetch_in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if in_flight.contains(&block_hash) || in_flight.len() >= MAX_IN_FLIGHT_BODY_REFETCHES {
                false
            } else {
                in_flight.insert(block_hash);
                true
            }
        };
        if should_spawn {
            struct ClearInFlight(Arc<std::sync::Mutex<std::collections::HashSet<H256>>>, H256);
            impl Drop for ClearInFlight {
                fn drop(&mut self) {
                    let mut guard = self
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.remove(&self.1);
                }
            }
            // Construct the release guard BEFORE spawning so even if the runtime drops the
            // queued future before its first poll (e.g. during shutdown), the hash is still
            // removed from `body_refetch_in_flight`.
            let clear_guard = ClearInFlight(self.body_refetch_in_flight.clone(), block_hash);
            let mut peers = self.peer_handler.clone();
            let store = self.store.clone();
            self.runtime.spawn(async move {
                let _clear = clear_guard;
                let (header, fetched_header) = match store.get_block_header_by_hash(block_hash) {
                    Ok(Some(header)) => (header, false),
                    Ok(None) => {
                        match peers
                            .request_block_headers_from_hash(
                                block_hash,
                                crate::peer_handler::BlockRequestOrder::NewToOld,
                            )
                            .await
                        {
                            Ok(crate::peer_handler::HeaderFetchOutcome::Headers(headers)) => {
                                match headers.into_iter().find(|h| h.hash() == block_hash) {
                                    Some(header) => (header, true),
                                    None => {
                                        warn!(%block_hash, "body refetch: peer response did not include requested header");
                                        return;
                                    }
                                }
                            }
                            Ok(outcome) => {
                                warn!(%block_hash, reason = outcome.failure_reason(), "body refetch: failed to fetch missing header from peer");
                                return;
                            }
                            Err(err) => {
                                warn!(%block_hash, error = %err, "body refetch: peer header request failed");
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        warn!(%block_hash, error = %err, "body refetch: failed to read local header");
                        return;
                    }
                };
                if fetched_header {
                    // Always persist the hash-verified header immediately so FCU ancestry walks
                    // can proceed past this link even if peers cannot serve its body (or the
                    // body is already stored locally).
                    if let Err(err) = store.add_block_headers(vec![header.clone()]).await {
                        warn!(%block_hash, error = %err, "body refetch: failed to persist verified header");
                    } else {
                        info!(%block_hash, "body refetch: persisted missing verified header from peer");
                    }
                    if let Ok(Some(existing_body)) = store.get_block_body_by_hash(block_hash).await {
                        let mut existing_block =
                            ethrex_common::types::Block::new(header.clone(), existing_body);
                        ethrex_blockchain::normalize_legacy_withdrawals(&mut existing_block);
                        if ethrex_common::types::validate_block_body(
                            &existing_block.header,
                            &existing_block.body,
                            &ethrex_crypto::NativeCrypto,
                        )
                        .is_ok()
                        {
                            return;
                        }
                    }
                }
                match peers
                    .request_block_bodies(std::slice::from_ref(&header))
                    .await
                {
                    Ok(Some(mut bodies)) if bodies.len() == 1 => {
                        let body = bodies.remove(0);
                        let mut block = ethrex_common::types::Block::new(header, body);
                        ethrex_blockchain::normalize_legacy_withdrawals(&mut block);
                        if let Err(err) = ethrex_common::types::validate_block_body(
                            &block.header,
                            &block.body,
                            &ethrex_crypto::NativeCrypto,
                        ) {
                            warn!(
                                %block_hash,
                                error = %err,
                                "body refetch: peer returned body disagreeing with header; discarding"
                            );
                            return;
                        }
                        if let Err(err) = store.add_block(block).await {
                            warn!(%block_hash, error = %err, "body refetch: failed to persist verified block");
                        } else {
                            info!(%block_hash, "body refetch: replaced missing/corrupted block from peer");
                        }
                    }
                    Ok(_) => {
                        warn!(%block_hash, "body refetch: no peer served the requested block body");
                    }
                    Err(err) => {
                        warn!(%block_hash, error = %err, "body refetch: peer request failed");
                    }
                }
            });
        }
        if !sync_head_executed(&self.store, fcu_head).unwrap_or(false) {
            self.sync_to_head(fcu_head);
        }
    }

    /// Returns the syncer's current syncmode (either snap or full)
    pub fn sync_mode(&self) -> SyncMode {
        if self.snap_enabled.load(Ordering::Relaxed) {
            SyncMode::Snap
        } else {
            SyncMode::Full
        }
    }

    /// Disables snapsync mode
    pub fn disable_snap(&self) {
        self.snap_enabled.store(false, Ordering::Relaxed);
        self.blockchain.set_state_sync_needs_trie_nodes(false);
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

    /// Updates the last fcu head. Returns `false` when `fcu_head` is a duplicate of a head whose
    /// sync cycle already returned `WaitForNewerHead` so callers do not restart the worker with a
    /// fresh retry budget for the same target.
    fn set_head(&self, fcu_head: H256) -> bool {
        let should_start_sync = {
            let mut state = self
                .fcu_head_write_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (current_head, _, _) = **self.fcu_head.load();
            let canonical_epoch = self.store.canonical_epoch();
            if state.exhausted_head == Some((fcu_head, canonical_epoch)) && current_head == fcu_head
            {
                false
            } else {
                state.exhausted_head = None;
                state.seq = state.seq.saturating_add(1);
                self.fcu_head
                    .store(Arc::new((fcu_head, state.seq, canonical_epoch)));
                self.synced_fcu_head.store(Some(Arc::new(fcu_head)));
                // Update the snap-pivot head under the same lock so an older publisher cannot
                // resume later and overwrite `last_fcu_head` with a stale head. If a reader
                // momentarily holds `last_fcu_head`, spawn an ordered follow-up that copies the
                // latest `fcu_head` under `fcu_head_write_lock` so no update is ever dropped.
                if let Ok(mut latest_fcu_head) = self.last_fcu_head.try_lock() {
                    *latest_fcu_head = fcu_head;
                } else {
                    let last_fcu_head = self.last_fcu_head.clone();
                    let fcu_head_cell = self.fcu_head.clone();
                    let write_lock = self.fcu_head_write_lock.clone();
                    self.runtime.spawn(async move {
                        let mut guard = last_fcu_head.lock().await;
                        let _state = write_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard = fcu_head_cell.load().0;
                    });
                }
                true
            }
        };
        // `eth_syncing` compares the head with this target.
        self.store.forget_synced();
        should_start_sync
    }

    /// Returns true is the syncer is active
    fn is_active(&self) -> bool {
        self.syncer.try_lock().is_err()
    }

    /// Attempts to sync to the last received fcu head
    /// Will do nothing if the syncer is already involved in a sync process
    /// If the sync process would require multiple sync cycles (such as snap sync), starts all required sync cycles until the sync is complete
    fn start_sync(&self) {
        let syncer_mutex = self.syncer.clone();
        let store = self.store.clone();
        let fcu_head = self.fcu_head.clone();
        let fcu_head_write_lock = self.fcu_head_write_lock.clone();
        let snap_enabled = self.snap_enabled.clone();
        let diagnostics = self.diagnostics.clone();

        self.runtime.spawn(async move {
            let mut heal_wait_done = false;
            'outer: loop {
                // If we can't get hold of the syncer, then it means that there is an active sync in process
                let Ok(mut syncer) = syncer_mutex.try_lock() else {
                    return;
                };
                let mut last_seen_seq;
                loop {
                    let (sync_head, sync_seq, set_epoch, cycle_start_epoch, is_exhausted) = {
                        let state = fcu_head_write_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let current_epoch = store.canonical_epoch();
                        let (h, s, e) = **fcu_head.load();
                        let exhausted = state.exhausted_head == Some((h, current_epoch));
                        (h, s, e, current_epoch, exhausted)
                    };
                    last_seen_seq = sync_seq;
                    if is_exhausted {
                        break;
                    }
                    // No forkchoice head yet (e.g. right after a node restart, before the
                    // first forkchoiceUpdate). Return and release the syncer lock instead
                    // of spinning here while holding it: while this task is alive `is_active()`
                    // stays true, so every `sync_to_head()` becomes a silent no-op and the
                    // node never re-arms once a head finally arrives (a single dropped fcu-head
                    // update in `set_head` would then wedge it indefinitely). The next
                    // forkchoiceUpdate calls `sync_to_head()`, which finds the syncer idle and
                    // re-spawns this task with the head populated.
                    if sync_head.is_zero() {
                        info!(
                            "No forkchoice head yet (e.g. after a node restart); waiting for the next forkchoice update to start syncing"
                        );
                        break;
                    }
                    // A node that was following the tip and is asked to sync to an unknown
                    // head is almost always seeing the FCU/newPayload ordering race: the
                    // payload behind that head simply has not reached us (or anyone) yet.
                    // Give `engine_newPayload` a bounded window to deliver it before paying
                    // for a peer-download sync cycle.
                    if !heal_wait_done && was_recently_at_tip(&store).await {
                        heal_wait_done = true;
                        if wait_for_newpayload_heal(&store, &fcu_head).await {
                            break;
                        }
                        // The wait expired: re-read the latest head (it may have advanced
                        // while we waited) and start a real cycle.
                        continue;
                    }
                    heal_wait_done = true;
                    // Start the sync cycle (`Syncer` tracks its own durable epoch window across
                    // cycles and worker handoffs).
                    diagnostics.write().await.sync_cycles_started += 1;
                    let outcome = syncer
                        .start_sync_for_epoch(sync_head, Some(set_epoch), store.clone())
                        .await;
                    if outcome == crate::sync::SyncCycleOutcome::Cancelled {
                        // Cancellation requested (e.g. node shutdown): stop immediately instead of
                        // retrying on any persisted snap header checkpoint while holding `syncer`.
                        break 'outer;
                    }
                    if outcome == crate::sync::SyncCycleOutcome::WaitForNewerHead {
                        // Atomically check under `fcu_head_write_lock` whether a *different* head
                        // arrived or local canonical state advanced while this cycle ran. Never
                        // mark a newer canonical epoch exhausted: record exhaustion only for
                        // `cycle_start_epoch`, and immediately retry if a newer FCU arrived
                        // alongside an epoch advance or with a different head.
                        let retry_candidate = {
                            let mut state = fcu_head_write_lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let current_epoch = store.canonical_epoch();
                            let (latest_head, latest_seq, _) = **fcu_head.load();
                            last_seen_seq = latest_seq;
                            if latest_head == sync_head && current_epoch == cycle_start_epoch {
                                state.exhausted_head = Some((sync_head, cycle_start_epoch));
                                None
                            } else if !latest_head.is_zero() && latest_seq > sync_seq {
                                Some(latest_head)
                            } else {
                                if latest_head == sync_head {
                                    state.exhausted_head = Some((sync_head, cycle_start_epoch));
                                }
                                None
                            }
                        };
                        if let Some(latest_head) = retry_candidate
                            && !sync_head_executed(&store, latest_head).unwrap_or(false)
                        {
                            continue;
                        }
                        break;
                    }
                    // If a newer FCU target arrived while the sync cycle ran (for instance, a
                    // concurrent FCU updated canonical state and aborted a full-sync cycle early),
                    // immediately start another cycle for the latest unexecuted head rather than
                    // exiting idle until the next FCU arrives.
                    let (latest_head, latest_seq, _) = **fcu_head.load();
                    last_seen_seq = latest_seq;
                    if !latest_head.is_zero()
                        && latest_seq > sync_seq
                        && !sync_head_executed(&store, latest_head).unwrap_or(false)
                    {
                        continue;
                    }
                    // Continue to the next sync cycle if we have an ongoing snap sync (aka if snap
                    // sync is still enabled and snap sync checkpoints are still stored).
                    if !snap_enabled.load(Ordering::Relaxed)
                        || store
                            .get_header_download_checkpoint()
                            .await
                            .ok()
                            .flatten()
                            .is_none()
                    {
                        break;
                    }
                }
                // Release `syncer` BEFORE re-checking `fcu_head`: if `sync_to_head` published a
                // newer target right before `drop(syncer)` and saw `is_active() == true`, looping
                // back to `try_lock()` guarantees either we pick it up or a newly spawned worker
                // already holds `syncer`.
                drop(syncer);
                let (after_head, after_seq, _) = **fcu_head.load();
                if !after_head.is_zero()
                    && after_seq > last_seen_seq
                    && !sync_head_executed(&store, after_head).unwrap_or(false)
                {
                    continue 'outer;
                }
                return;
            }
        });
    }

    /// The head hash of the last forkchoice update, or zero before the first one.
    pub fn get_last_fcu_head(&self) -> H256 {
        self.fcu_head.load().0
    }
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
async fn wait_for_newpayload_heal(store: &Store, fcu_head: &ArcSwap<(H256, u64, u64)>) -> bool {
    let deadline = tokio::time::Instant::now() + NEWPAYLOAD_HEAL_WAIT;
    while tokio::time::Instant::now() < deadline {
        let (head, _, _) = **fcu_head.load();
        if !head.is_zero() {
            match sync_head_executed(store, head) {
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
        }
        sleep(NEWPAYLOAD_HEAL_POLL).await;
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
pub(crate) fn state_sync_needs_trie_nodes(
    snap_enabled: bool,
    chain_config: &ChainConfig,
    now: u64,
) -> bool {
    snap_enabled && !chain_config.is_amsterdam_activated(now)
}

#[cfg(test)]
mod trie_node_dependency_tests {
    use super::*;

    fn config_with_amsterdam_at(amsterdam_time: Option<u64>) -> ChainConfig {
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
                &config_with_amsterdam_at(amsterdam_time),
                1_000
            ));
        }
    }

    #[test]
    fn a_snap_sync_after_the_fork_does_not_need_trie_nodes() {
        assert!(!state_sync_needs_trie_nodes(
            true,
            &config_with_amsterdam_at(Some(1_000)),
            1_000
        ));
    }

    #[test]
    fn a_full_sync_never_needs_trie_nodes() {
        assert!(!state_sync_needs_trie_nodes(
            false,
            &config_with_amsterdam_at(None),
            1_000
        ));
    }
}
