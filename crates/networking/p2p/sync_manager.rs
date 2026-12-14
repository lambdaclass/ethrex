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
    peer_handler::{MAX_BLOCK_BODIES_TO_REQUEST, PeerHandler},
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

/// How many blocks whose bodies a fetch did not get [`SyncManager`] remembers.
const MAX_FAILED_BODY_FETCHES: usize = 4096;

/// Abstraction to interact with the active sync process without disturbing it
#[derive(Debug)]
pub struct SyncManager {
    /// This is also held by the Syncer and allows tracking it's latest syncmode
    /// It is a READ_ONLY value, as modifications will disrupt the current active sync progress
    snap_enabled: Arc<AtomicBool>,
    blockchain: Arc<Blockchain>,
    syncer: Arc<Mutex<Syncer>>,
    /// Shared with the peer handler, where snap sync reads it to place its pivot.
    last_fcu_head: Arc<Mutex<H256>>,
    /// The same head, readable without a lock: `eth_syncing` and the sync cycle read it
    /// here, so a concurrent reader can never make them fail or skip a cycle.
    fcu_head: Arc<ArcSwap<H256>>,
    store: Store,
    diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    /// The runtime the manager was created on. Sync cycles are spawned there whatever
    /// runtime the forkchoice update that starts them is served on.
    runtime: tokio::runtime::Handle,
    /// Peers to fetch missing side-chain block bodies from ([`Self::fetch_block_bodies`]).
    peers: PeerHandler,
    /// Set while a [`Self::fetch_block_bodies`] fetch runs, so at most one does.
    body_fetch_in_flight: Arc<AtomicBool>,
    /// Blocks whose bodies a [`Self::fetch_block_bodies`] fetch did not get from peers.
    /// The next forkchoice update that still needs one of them starts a sync instead.
    failed_body_fetch: Arc<std::sync::Mutex<std::collections::HashSet<H256>>>,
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
        let body_peers = peer_handler.clone();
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
        let fcu_head = Arc::new(ArcSwap::from_pointee(*last_fcu_head.lock().await));
        let sync_manager = Self {
            snap_enabled,
            blockchain: blockchain_for_manager,
            syncer,
            last_fcu_head,
            fcu_head,
            store: store.clone(),
            diagnostics,
            runtime: tokio::runtime::Handle::current(),
            peers: body_peers,
            body_fetch_in_flight: Arc::new(AtomicBool::new(false)),
            failed_body_fetch: Arc::default(),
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
        self.set_head(fcu_head);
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
    /// Called from the forkchoice handler, which forkchoice updates go through one at a
    /// time. If an earlier fetch did not get one of these bodies from peers, this update
    /// starts a sync cycle toward `head` instead, as for any state this node cannot reach,
    /// whichever head the earlier fetch was for (a later head on the same branch needs the
    /// same body). The fetch never starts a sync itself: by the time it ends, a later
    /// update may have chosen another head.
    pub fn fetch_block_bodies(self: &Arc<Self>, hashes: Vec<H256>, head: H256) {
        let failed_before = {
            let mut failed = self
                .failed_body_fetch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let any = hashes.iter().any(|hash| failed.contains(hash));
            if any {
                for hash in &hashes {
                    failed.remove(hash);
                }
            }
            any
        };
        if failed_before {
            self.sync_to_head(head);
            return;
        }
        if self.body_fetch_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let manager = Arc::clone(self);
        self.runtime.spawn(async move {
            let fetched = fetch_and_store_bodies(&manager.peers, &manager.store, &hashes).await;
            let complete = match fetched {
                Ok(true) => {
                    info!(
                        bodies = hashes.len(),
                        "Fetched the missing side-chain block bodies"
                    );
                    true
                }
                Ok(false) => {
                    warn!("Peers did not serve every missing side-chain block body");
                    false
                }
                Err(error) => {
                    warn!(%error, "Fetching missing side-chain block bodies failed");
                    false
                }
            };
            if !complete {
                let mut still_missing = Vec::new();
                for hash in &hashes {
                    if !matches!(
                        manager.store.get_block_body_by_hash(*hash).await,
                        Ok(Some(_))
                    ) {
                        still_missing.push(*hash);
                    }
                }
                let mut failed = manager
                    .failed_body_fetch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Entries for branches the consensus layer abandoned are never consumed:
                // bound the set (forgetting one only costs a refetch before the sync).
                if failed.len() + still_missing.len() > MAX_FAILED_BODY_FETCHES {
                    failed.clear();
                }
                // One of a fetch's missing bodies is enough for the next update to sync.
                failed.extend(still_missing.into_iter().take(MAX_FAILED_BODY_FETCHES));
            }
            manager.body_fetch_in_flight.store(false, Ordering::Release);
        });
    }

    /// Whether a [`Self::fetch_block_bodies`] fetch is running.
    pub fn is_fetching_block_bodies(&self) -> bool {
        self.body_fetch_in_flight.load(Ordering::Acquire)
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

    /// Updates the last fcu head. This may be used on the next sync cycle if needed
    fn set_head(&self, fcu_head: H256) {
        self.fcu_head.store(Arc::new(fcu_head));
        // `eth_syncing` compares the head with this target.
        self.store.forget_synced();
        if let Ok(mut latest_fcu_head) = self.last_fcu_head.try_lock() {
            *latest_fcu_head = fcu_head;
        } else {
            warn!("Failed to update the forkchoice head the snap sync pivot follows")
        }
    }

    /// Returns true is the syncer is active
    fn is_active(&self) -> bool {
        self.syncer.try_lock().is_err()
    }

    /// Attempts to sync to the last received fcu head
    /// Will do nothing if the syncer is already involved in a sync process
    /// If the sync process would require multiple sync cycles (such as snap sync), starts all required sync cycles until the sync is complete
    fn start_sync(&self) {
        let syncer = self.syncer.clone();
        let store = self.store.clone();
        let fcu_head = self.fcu_head.clone();
        let diagnostics = self.diagnostics.clone();

        self.runtime.spawn(async move {
            // If we can't get hold of the syncer, then it means that there is an active sync in process
            let Ok(mut syncer) = syncer.try_lock() else {
                return;
            };
            let mut heal_wait_done = false;
            loop {
                let sync_head = **fcu_head.load();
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
                    return;
                }
                // A node that was following the tip and is asked to sync to an unknown
                // head is almost always seeing the FCU/newPayload ordering race: the
                // payload behind that head simply has not reached us (or anyone) yet.
                // Give `engine_newPayload` a bounded window to deliver it before paying
                // for a peer-download sync cycle.
                if !heal_wait_done && was_recently_at_tip(&store).await {
                    heal_wait_done = true;
                    if wait_for_newpayload_heal(&store, &fcu_head).await {
                        return;
                    }
                    // The wait expired: re-read the latest head (it may have advanced
                    // while we waited) and start a real cycle.
                    continue;
                }
                heal_wait_done = true;
                // Start the sync cycle
                diagnostics.write().await.sync_cycles_started += 1;
                syncer.start_sync(sync_head, store.clone()).await;
                // Continue to the next sync cycle if we have an ongoing snap sync (aka if we still have snap sync checkpoints stored)
                if store
                    .get_header_download_checkpoint()
                    .await
                    .ok()
                    .flatten()
                    .is_none()
                {
                    break;
                }
            }
        });
    }

    /// The head hash of the last forkchoice update, or zero before the first one.
    pub fn get_last_fcu_head(&self) -> H256 {
        **self.fcu_head.load()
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
async fn wait_for_newpayload_heal(store: &Store, fcu_head: &ArcSwap<H256>) -> bool {
    let deadline = tokio::time::Instant::now() + NEWPAYLOAD_HEAL_WAIT;
    while tokio::time::Instant::now() < deadline {
        let head = **fcu_head.load();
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

/// Fetches the bodies of `hashes` from peers, each checked against its stored header,
/// and stores them. `Ok(false)` when a header is not stored or peers did not serve
/// every body.
async fn fetch_and_store_bodies(
    peers: &PeerHandler,
    store: &Store,
    hashes: &[H256],
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let mut headers = Vec::with_capacity(hashes.len());
    for hash in hashes {
        match store.get_block_header_by_hash(*hash)? {
            Some(header) => headers.push(header),
            None => return Ok(false),
        }
    }
    let mut peers = peers.clone();
    let mut remaining = headers.as_slice();
    while !remaining.is_empty() {
        let chunk = &remaining[..remaining.len().min(MAX_BLOCK_BODIES_TO_REQUEST)];
        // Bodies come back validated against their headers, as a leading run.
        let Some(bodies) = peers.request_block_bodies(chunk).await? else {
            return Ok(false);
        };
        if bodies.is_empty() {
            return Ok(false);
        }
        let served = bodies.len();
        for (header, body) in chunk.iter().zip(bodies) {
            store.add_block_body(header.hash(), body).await?;
        }
        remaining = &remaining[served..];
    }
    Ok(true)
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
