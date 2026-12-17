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
        BackfillConfig, HistoryChain, SnapVersion, SyncDiagnostics, SyncMode, Syncer,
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

/// Abstraction to interact with the active sync process without disturbing it
#[derive(Debug)]
pub struct SyncManager {
    /// Configured snap protocol version for state sync (`--snap-version`).
    snap_version: SnapVersion,
    /// This is also held by the Syncer and allows tracking it's latest syncmode
    /// It is a READ_ONLY value, as modifications will disrupt the current active sync progress
    snap_enabled: Arc<AtomicBool>,
    blockchain: Arc<Blockchain>,
    syncer: Arc<Mutex<Syncer>>,
    /// Latest forkchoice head shared lock-free with `PeerHandler`, so `eth_syncing`,
    /// the sync cycle, and snap pivot selection always observe the same head without
    /// lock contention or dropped updates.
    fcu_head: Arc<ArcSwap<H256>>,
    store: Store,
    diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    /// The runtime the manager was created on. Sync cycles are spawned there whatever
    /// runtime the forkchoice update that starts them is served on.
    runtime: tokio::runtime::Handle,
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
    #[allow(clippy::too_many_arguments)]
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
            snap_version,
            &store.get_chain_config(),
            current_unix_time(),
        );
        blockchain.set_state_sync_needs_trie_nodes(needs_trie_nodes);

        // Fetch checkpoint once to avoid duplicate DB reads, preserving read errors
        // so a transient failure never skips cleanup and disables snap with a live
        // checkpoint still on disk.
        let checkpoint_read = store.get_header_download_checkpoint().await;
        if let Err(ref e) = checkpoint_read {
            warn!("Failed to read header download checkpoint: {e}");
        }
        let has_checkpoint = matches!(checkpoint_read, Ok(Some(_)));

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
            if is_synced
                && try_startup_full_switch(checkpoint_read, || store.clear_snap_state()).await
            {
                info!("Node has synced state (block {latest_block}), switching to full sync");
                snap_enabled.store(false, Ordering::Relaxed);
                blockchain.set_state_sync_needs_trie_nodes(false);
            }
        }

        let diagnostics = Arc::new(tokio::sync::RwLock::new(SyncDiagnostics::default()));
        let blockchain_for_manager = blockchain.clone();
        // Shared lock-free with every clone of the peer handler so snap sync pivots
        // follow the exact same head as the manager without contention.
        let fcu_head = peer_handler.latest_fcu_head.clone();
        let syncer = Arc::new(Mutex::new(Syncer::new(
            peer_handler,
            snap_enabled.clone(),
            snap_permitted,
            snap_version,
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
        let sync_manager = Self {
            snap_version,
            snap_enabled,
            blockchain: blockchain_for_manager,
            syncer,
            fcu_head,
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
        self.set_head(fcu_head);
        self.store.notify_sync_status_changed();
        if !self.is_active() {
            self.start_sync();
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

    /// The snap protocol version state sync is configured to use.
    pub fn snap_version(&self) -> SnapVersion {
        self.snap_version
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

/// Whether startup auto-switch from snap to full sync may disable `snap_enabled`.
///
/// Only allows switching immediately when `checkpoint_read` confirmed `Ok(None)`.
/// On `Ok(Some(_))` or `Err(_)` (transient read failure), requires `clear_snap_state`
/// to succeed before disabling snap sync so a surviving checkpoint cannot leave the
/// manager looping in FullSync.
async fn try_startup_full_switch<F, Fut>(
    checkpoint_read: Result<Option<H256>, ethrex_storage::error::StoreError>,
    clear_snap_state: F,
) -> bool
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), ethrex_storage::error::StoreError>>,
{
    match checkpoint_read {
        Ok(None) => true,
        Ok(Some(_)) | Err(_) => match clear_snap_state().await {
            Ok(()) => true,
            Err(e) => {
                warn!(
                    "Failed to clear stale snap state on startup; deferring switch to full sync: {e}"
                );
                false
            }
        },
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

    #[test]
    fn a_full_sync_never_needs_trie_nodes() {
        assert!(!state_sync_needs_trie_nodes(
            false,
            SnapVersion::Auto,
            &config_with_amsterdam_at(None),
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
    async fn startup_full_switch_requires_checkpoint_cleanup_including_on_read_error() {
        use ethrex_storage::{EngineType, Store, error::StoreError};

        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let checkpoint = H256::repeat_byte(0x42);
        store
            .set_header_download_checkpoint(checkpoint)
            .await
            .expect("persist checkpoint");

        // Confirmed absent: switch proceeds without calling cleanup.
        assert!(
            try_startup_full_switch(Ok(None), || async {
                Err(StoreError::Custom("should not run".into()))
            })
            .await
        );

        // Present checkpoint with failed clear: defer switch.
        assert!(
            !try_startup_full_switch(Ok(Some(checkpoint)), || async {
                Err(StoreError::Custom("disk error".into()))
            })
            .await
        );

        // Initial read error followed by failed clear: defer switch even though a later
        // read succeeds and finds the persisted checkpoint.
        assert!(
            !try_startup_full_switch(
                Err(StoreError::Custom("transient read error".into())),
                || async { Err(StoreError::Custom("clear failed".into())) }
            )
            .await
        );
        assert_eq!(
            store
                .get_header_download_checkpoint()
                .await
                .expect("subsequent read succeeds"),
            Some(checkpoint)
        );

        // Initial read error followed by successful clear: checkpoint is removed and switch proceeds.
        assert!(
            try_startup_full_switch(
                Err(StoreError::Custom("transient read error".into())),
                || { store.clear_snap_state() }
            )
            .await
        );
        assert_eq!(
            store
                .get_header_download_checkpoint()
                .await
                .expect("read after clear"),
            None
        );
    }
}
