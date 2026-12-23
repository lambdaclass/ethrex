//! Optional historical chain backfill (block bodies + receipts below the
//! snap-sync pivot), enabled via `--history.chain`.
//!
//! [`run_history_backfill`] is the background task: it reconciles the frontier
//! (`earliest_block_number`), resolves the floor for the configured mode, and
//! reverse-fills bodies + receipts from peers down to that floor, one bounded,
//! validated batch at a time, persisting progress so it resumes across restarts.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use ethrex_blockchain::{Blockchain, BlockchainType};
use ethrex_common::types::{BlockHeader, BlockNumber};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{BackfilledBlock, ChainHistoryRetention, Store};
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::peer_handler::{MAX_BLOCK_BODIES_TO_REQUEST, PeerHandler};

use super::{HistoryChain, SyncDiagnostics, SyncError};

/// Resolve the floor block for `--history.chain postmerge`: the merge (Paris)
/// activation block, i.e. the first proof-of-stake block.
///
/// ethrex has no per-network merge-block constant and mainnet merged by TTD
/// (`merge_netsplit_block == None`), so this is a hybrid:
/// 1. use `merge_netsplit_block` when the network configures it (netsplit
///    testnets, and PoS-from-genesis nets that set it to `0`);
/// 2. otherwise bisect the header chain for the first block with
///    `difficulty == 0` — the PoW→PoS boundary. EIP-3675 pins `difficulty` to the
///    constant `0` from `TRANSITION_BLOCK` onward and makes a non-zero value a
///    validity failure, so on any TTD-merged chain the predicate is monotonic *by
///    consensus* and the bisect precondition holds by rule, not by convention. It
///    also needs no maintained per-network constant table and works on custom
///    devnets. On mainnet it yields 15_537_394.
///
/// Returns `Ok(None)` when the chain has not merged (head is still PoW), meaning
/// there is no post-merge segment to backfill.
///
/// Precondition: the canonical header chain is present from genesis to head,
/// which holds once snap sync has completed.
async fn resolve_postmerge_floor(store: &Store) -> Result<Option<BlockNumber>, SyncError> {
    if let Some(merge_block) = store.get_chain_config().merge_netsplit_block {
        return Ok(Some(merge_block));
    }
    let head = store.get_latest_block_number()?;
    // A block is proof-of-stake iff its difficulty is zero. A missing header signals
    // a corrupt DB: this only ever walks the already-synced canonical chain.
    first_pos_block(head, |n| {
        let header = store.get_block_header(n)?.ok_or(SyncError::CorruptDB)?;
        Ok(header.difficulty.is_zero())
    })
}

/// First index in `[0, head]` where `is_pos` holds, assuming `is_pos` is
/// monotonic (false for PoW blocks, then true from the merge block onward).
/// Returns `Ok(None)` when even `head` is still PoW (the chain has not merged).
///
/// Runs in O(log head) evaluations of `is_pos`.
#[allow(clippy::arithmetic_side_effects)]
pub(super) fn first_pos_block<F, E>(
    head: BlockNumber,
    mut is_pos: F,
) -> Result<Option<BlockNumber>, E>
where
    F: FnMut(BlockNumber) -> Result<bool, E>,
{
    if !is_pos(head)? {
        return Ok(None);
    }
    let (mut lo, mut hi) = (0u64, head);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if is_pos(mid)? {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(Some(lo))
}

/// Resolve the lowest block backfill should fill down to for `mode`.
///
/// The result is clamped at the Byzantium fork block. Before Byzantium
/// (EIP-658), a receipt's first field is a 32-byte post-state root rather than a
/// status flag, which [`ethrex_common::types::Receipt`] has no representation for
/// and cannot decode — so pre-Byzantium receipts can never be fetched, and
/// descending below that block would only fail every request and penalize peers
/// that answered correctly.
///
/// `Ok(None)` means there is nothing to backfill right now: the feature is off,
/// or `PostMerge` was requested on a chain that has not merged yet.
async fn resolve_floor(
    store: &Store,
    mode: &HistoryChain,
) -> Result<Option<BlockNumber>, SyncError> {
    // A chain with no Byzantium block configured is post-Byzantium from genesis
    // (e.g. PoS-from-genesis devnets), so genesis is a valid floor there.
    let byzantium = store.get_chain_config().byzantium_block.unwrap_or(0);
    let requested = match mode {
        HistoryChain::Off => return Ok(None),
        HistoryChain::All => byzantium,
        HistoryChain::Block(floor) => *floor,
        HistoryChain::PostMerge => match resolve_postmerge_floor(store).await? {
            Some(floor) => floor,
            None => return Ok(None),
        },
    };
    let floor = if requested < byzantium {
        warn!(
            requested,
            byzantium,
            "Requested P2P history backfill floor is below the Byzantium fork; clamping to it. \
             Network receipt backfill starts at Byzantium (EIP-658); use full/era1 archive sync \
             or offline archive backfill-join for pre-Byzantium history."
        );
        byzantium
    } else {
        requested
    };
    Ok(Some(match store.chain_history_retention()? {
        // From block 1 on, every payload is kept.
        ChainHistoryRetention::PostMerge { first_pos_block } if first_pos_block > 1 => {
            floor.max(first_pos_block)
        }
        ChainHistoryRetention::PostMerge { .. } | ChainHistoryRetention::All => floor,
    }))
}

/// The block that shows that history is missing at `number`, or `None` when it is stored there.
/// An empty block does not tell whether receipts are kept where it is, as it has none either way,
/// so the blocks above it are asked, up to `complete`, whose history is known to be stored.
async fn missing_history(
    store: &Store,
    number: BlockNumber,
    complete: BlockNumber,
    require_receipts: bool,
) -> Result<Option<BlockNumber>, SyncError> {
    for block in number..complete {
        let Some(body) = store.get_block_body(block).await? else {
            return Ok(Some(block));
        };
        if !require_receipts {
            return Ok(None);
        }
        if !body.transactions.is_empty() {
            let kept = store.get_receipt(block, 0).await?.is_some();
            return Ok((!kept).then_some(block));
        }
    }
    Ok(None)
}

/// Recompute the true backfill frontier: the lowest block in the head-contiguous
/// run of stored bodies. That is the snap pivot on a snap-synced node (everything
/// below it is headers-only), or genesis on a full-synced node.
///
/// Nodes that snap-synced before this feature left `earliest_block_number` at
/// genesis, which would make backfill think it is already complete. Bodies are
/// present exactly on `[pivot, head]` (plus, possibly, genesis in isolation), so
/// over `[1, head]` the "has a body" predicate is monotonic and we bisect for the
/// pivot. So are the receipts, but for the empty blocks, which have none to miss.
///
/// Also used by snap sync to record the true frontier at the end of each cycle.
#[allow(clippy::arithmetic_side_effects)]
pub(crate) async fn reconcile_frontier(store: &Store) -> Result<BlockNumber, SyncError> {
    if let Some((pivot_number, pivot_hash, _)) = store.pending_backfill_join()? {
        return Err(SyncError::Store(ethrex_storage::error::StoreError::Custom(
            format!(
                "refusing history frontier reconciliation while archive backfill-join targeting \
                 pivot {pivot_number} ({pivot_hash:#x}) is incomplete"
            ),
        )));
    }
    let head = store.get_latest_block_number()?;
    if head == 0 {
        return Ok(0);
    }
    // No body at head ⇒ not yet synced to the tip; nothing to reconcile against.
    let Some(head_body) = store.get_block_body(head).await? else {
        return Ok(head);
    };
    // Require receipt presence whenever the head itself holds receipts (every executed
    // node), so receipt-less tail bodies (e.g. snapshot bootstrap tails or unexecuted
    // pivots below live head) are never treated as complete history.
    let require_receipts =
        head_body.transactions.is_empty() || store.get_receipt(head, 0).await?.is_some();
    let (mut lo, mut hi) = (1u64, head);
    // A node that has it all, the common case, is told by its first block.
    let mut mid = 1;
    while lo < hi {
        match missing_history(store, mid, hi, require_receipts).await? {
            None => hi = mid,
            Some(missing) => lo = missing + 1,
        }
        mid = lo + (hi - lo) / 2;
    }
    // Complete history at block 1 ⇒ full history is present from genesis.
    Ok(if lo == 1 { 0 } else { lo })
}

/// One-time correction of the stored history bounds for nodes that synced or
/// backfilled before they were tracked: `earliest_block_number` left at genesis
/// by snap sync, and a missing transaction index floor below a
/// `--history.transactions` horizon, which may no longer be configured.
///
/// `search_tx_index` is false on a kind of node that never backfills. Every block
/// it stores is indexed, so there is no floor to look for.
async fn reconcile_history_bounds(
    store: &Store,
    search_tx_index: bool,
    cancel_token: &CancellationToken,
) -> Result<bool, SyncError> {
    if cancel_token.is_cancelled() {
        return Ok(false);
    }
    // A database that keeps payloads only from the first proof-of-stake block on executed its
    // history from genesis, with the bounds tracked from the start, and moves them itself in
    // the writes that delete payloads: there is nothing to correct, and a search reading
    // bodies while one such write lands could undo its move.
    if store.recorded_chain_history()?.is_some() {
        if !store.history_bounds_reconciled().await? {
            store.mark_history_bounds_reconciled(None).await?;
        }
        return Ok(true);
    }
    let recorded = store.get_earliest_block_number().await?;
    if cancel_token.is_cancelled() {
        return Ok(false);
    }
    let actual = reconcile_frontier(store).await?;
    if cancel_token.is_cancelled() {
        return Ok(false);
    }
    if recorded != actual {
        info!(
            recorded,
            actual, "Reconciled backfill frontier to the lowest block with full chain data"
        );
        // Once admitted, await the storage transaction to completion without dropping its
        // `spawn_blocking` future so shutdown drain never overlaps an in-flight DB commit.
        store.update_earliest_block_number(actual).await?;
    }
    if cancel_token.is_cancelled() {
        return Ok(false);
    }
    // Marked done even when nothing is recorded, so a fully indexed history is
    // not searched again on every start. Marked last, once `earliest` is correct
    // too: `eth_capabilities` reports no history from an unmarked database, and a
    // stop between the two writes leaves it unmarked, so the next start runs this again.
    if !store.history_bounds_reconciled().await? {
        let mut found = None;
        if search_tx_index && store.get_tx_index_floor().await?.is_none() {
            info!("Searching the stored history for blocks an earlier backfill left unindexed");
            let Some(floor) = find_tx_index_floor(store, cancel_token).await? else {
                return Ok(false);
            };
            if floor > actual {
                info!(
                    floor,
                    "Recorded the transaction index floor of an earlier backfill"
                );
                found = Some(floor);
            } else {
                info!("Every stored block is in the transaction index");
            }
        }
        if cancel_token.is_cancelled() {
            return Ok(false);
        }
        store.mark_history_bounds_reconciled(found).await?;
    }
    Ok(true)
}

/// Blocks between two progress lines of [`find_tx_index_floor`].
const TX_INDEX_SEARCH_LOG_INTERVAL: u64 = 1_000_000;

/// Lowest block from which every stored block's transactions are indexed.
///
/// Backfill leaves out blocks more than the horizon below the head of its run,
/// and each run starts below the last with a later head. A horizon raised or
/// removed between runs indexes blocks below ones an earlier run left out, so the
/// unindexed blocks can lie in several stretches of any length, and the floor is
/// right above the highest of them.
///
/// Nothing in the database says where those stretches are, so every stored block
/// is checked, from the head down, until one is found unindexed. That reads the
/// body of every stored block above the floor, once, so it takes as long as the
/// stored history is. It completes at most once per database, and never runs on a
/// new one, which is created already marked as reconciled.
///
/// The reads are awaited one at a time, so the search holds a single thread of the
/// blocking pool at any moment. It keeps no checkpoint, and a restart starts it
/// again from the head. A retry after [`SyncError::CanonicalChainMoved`] repeats
/// little: a height loses its canonical block only to a forkchoice update that
/// moves the head below it, which happens near the head, among the first blocks
/// checked.
#[allow(clippy::arithmetic_side_effects)]
async fn find_tx_index_floor(
    store: &Store,
    cancel_token: &CancellationToken,
) -> Result<Option<BlockNumber>, SyncError> {
    if cancel_token.is_cancelled() {
        return Ok(None);
    }
    let earliest = store.get_earliest_block_number().await?;
    let head = store.get_latest_block_number()?;
    // `earliest` never passes the head. It reads as above it when a forkchoice update
    // lowered the head while the two were being read.
    if earliest > head {
        return Err(SyncError::CanonicalChainMoved(head));
    }
    for number in (earliest..=head).rev() {
        if cancel_token.is_cancelled() {
            return Ok(None);
        }
        if is_unindexed(store, number).await? == Some(true) {
            return Ok(Some(number + 1));
        }
        if number != head && number.is_multiple_of(TX_INDEX_SEARCH_LOG_INTERVAL) {
            info!(
                checked_down_to = number,
                earliest, "Searching the stored history for unindexed blocks"
            );
        }
    }
    Ok(Some(earliest))
}

/// Whether the transactions of the canonical block `number` are missing from the
/// transaction index. `None` for an empty block, which says nothing about the index.
/// A block without a body counts as unindexed, which keeps the floor conservative.
/// The first transaction stands for the block: the index entries of a block are
/// written in one transaction, all of them or none.
///
/// A recorded floor is never lowered, so a forkchoice update running alongside must
/// not be able to produce one. The index is therefore asked about the block by its
/// hash: a block's body and index entries are stored together, before a forkchoice
/// update makes it canonical, so whether it is canonical yet, or still, does not
/// change the answer, and a block that replaces it in a reorg is indexed as well.
/// A height with no canonical block is one such an update is rewriting, and is an
/// error to retry, not an unindexed block. If the hole stays, the database is
/// damaged: every attempt fails at it again, so it goes on reporting no history
/// and backfill does not start.
async fn is_unindexed(store: &Store, number: BlockNumber) -> Result<Option<bool>, SyncError> {
    let Some(hash) = store.get_canonical_block_hash(number).await? else {
        return Err(SyncError::CanonicalChainMoved(number));
    };
    let Some(body) = store.get_block_body_by_hash(hash).await? else {
        return Ok(Some(true));
    };
    let Some(tx) = body.transactions.first() else {
        return Ok(None);
    };
    let indexed = store
        .is_transaction_indexed_in(tx.hash(&NativeCrypto), hash)
        .await?;
    Ok(Some(!indexed))
}

/// With `--history.chain off` no backfill runs, but `eth_capabilities` still
/// reports from the history bounds, so reconcile them once the node is synced.
///
/// A node that is never synced, such as an L1 node with no consensus client, is
/// not following the chain, and a database that needs the reconciliation keeps
/// reporting no history from it.
pub async fn reconcile_history_bounds_when_synced(
    store: Store,
    blockchain: Arc<Blockchain>,
    cancel_token: CancellationToken,
) {
    // An L2 node never backfills, so every block it stores is indexed and there is
    // no floor to search for.
    let search_tx_index = !matches!(blockchain.options.r#type, BlockchainType::L2(_));
    reconcile_history_bounds_when(store, cancel_token, search_tx_index, move || {
        blockchain.is_synced()
    })
    .await
}

/// For an L2 node that starts no sync manager, which would otherwise never
/// reconcile the history bounds of a database created before they were tracked.
/// It does not wait for the node to be synced: without a sync manager nothing is
/// syncing that could still move the bounds. It does not search the transaction
/// index either: an L2 node never backfills, so every block it stores is indexed.
pub async fn reconcile_history_bounds_at_startup(store: Store, cancel_token: CancellationToken) {
    reconcile_history_bounds_when(store, cancel_token, false, || true).await
}

/// Reconciles the history bounds as soon as `ready` holds, retrying until it
/// succeeds or the token is cancelled.
async fn reconcile_history_bounds_when(
    store: Store,
    cancel_token: CancellationToken,
    search_tx_index: bool,
    ready: impl Fn() -> bool,
) {
    loop {
        if cancel_token.is_cancelled() {
            return;
        }
        if ready() {
            // Check cancellation cooperatively inside `reconcile_history_bounds` rather than
            // cancelling with an outer `select!`, so an already-started blocking storage write is
            // always awaited to completion instead of being detached mid-commit on shutdown.
            match reconcile_history_bounds(&store, search_tx_index, &cancel_token).await {
                Ok(true) => return,
                Ok(false) => return,
                Err(e) => warn!("Reconciling the history bounds failed (will retry): {e}"),
            }
            if cancel_token.is_cancelled() {
                return;
            }
        }
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return,
            _ = sleep(BACKFILL_IDLE_INTERVAL) => {}
        }
    }
}

/// Blocks fetched per backfill batch.
///
/// Receipts, not bodies, are the binding constraint: a block's receipts are much
/// larger on the wire than its body (each receipt carries a 256-byte bloom before
/// eth/69), so a full `MAX_BLOCK_BODIES_TO_REQUEST` batch of mainnet receipts runs
/// past EIP-7975's 10 MiB soft response limit and comes back truncated — paying a
/// large request to receive a handful of blocks. This is sized to stay under that
/// limit for recent mainnet blocks.
/// Maximum blocks requested per individual peer RPC inside a backfill wave.
///
/// Sized at 24 blocks so even 60-Mgas Osaka receipt responses stay under EIP-7975's
/// 10 MiB soft response cap instead of coming back truncated.
const BACKFILL_CHUNK_SIZE: u64 = 24;
#[allow(clippy::as_conversions)]
const _: () = assert!(
    BACKFILL_CHUNK_SIZE <= MAX_BLOCK_BODIES_TO_REQUEST as u64,
    "chunk must not exceed the eth GetBlockBodies limit"
);
/// Default number of disjoint chunks fetched concurrently per backfill wave.
const DEFAULT_BACKFILL_CONCURRENCY: usize = 8;
/// Hard ceiling on concurrent backfill chunk fetches so head-following sync always
/// keeps plenty of free peer slots.
const MAX_BACKFILL_CONCURRENCY: usize = 32;
/// Hard ceiling on buffered out-of-order blocks waiting for the commit frontier
/// so memory stays strictly bounded even under slow straggler peers.
const MAX_REORDER_WINDOW_BLOCKS: usize = 2048;
/// Minimum contiguous blocks accumulated before issuing a RocksDB commit batch
/// (unless the frontier reaches `floor` or the pipeline drains).
const MIN_COMMIT_BATCH_BLOCKS: usize = 128;
/// Default pause between successful waves so backfill yields gently to head sync.
const DEFAULT_BACKFILL_BATCH_INTERVAL_MS: u64 = 50;
/// Consecutive non-advancing steps before backfill reports itself stalled.
const BACKFILL_STALL_STEPS: u32 = 12;
/// Backoff when a wave makes no progress (no peers, incomplete response) or
/// while initial sync is still running.
const BACKFILL_IDLE_INTERVAL: Duration = Duration::from_secs(3);

fn backfill_concurrency() -> usize {
    std::env::var("ETHREX_BACKFILL_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|n| n.clamp(1, MAX_BACKFILL_CONCURRENCY))
        .unwrap_or(DEFAULT_BACKFILL_CONCURRENCY)
}

fn backfill_batch_interval() -> Duration {
    let ms = std::env::var("ETHREX_BACKFILL_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_BACKFILL_BATCH_INTERVAL_MS);
    Duration::from_millis(ms.min(5_000))
}

/// Drains the longest strictly contiguous top-down prefix from `reorder_buf`
/// starting at `*next_commit_hi` (down to `floor`), updating `*next_commit_hi`
/// only for blocks actually extracted so `earliest_block_number` can never
/// advance past a hole.
#[allow(clippy::arithmetic_side_effects)]
fn drain_contiguous_prefix<T>(
    reorder_buf: &mut BTreeMap<BlockNumber, T>,
    next_commit_hi: &mut Option<BlockNumber>,
    floor: BlockNumber,
) -> Vec<T> {
    let mut out = Vec::new();
    while let Some(hi) = *next_commit_hi {
        if hi < floor {
            *next_commit_hi = None;
            break;
        }
        let Some(item) = reorder_buf.remove(&hi) else {
            break;
        };
        out.push(item);
        *next_commit_hi = hi.checked_sub(1).filter(|&next| next >= floor);
    }
    out
}

/// Configuration for the historical-chain backfill task.
#[derive(Debug, Clone)]
pub struct BackfillConfig {
    pub mode: HistoryChain,
    /// `--history.transactions`: maintain the transaction-lookup index for the
    /// most recent `N` backfilled blocks (`0` = the entire backfilled range).
    pub tx_index_horizon: u64,
}

/// Outcome of a single backfill step, used to pace the loop.
enum BackfillProgress {
    /// A batch was written; the frontier advanced.
    Advanced,
    /// The frontier reached the floor. Nothing will ever be left to fill, so the
    /// task can stop rather than idle.
    Complete,
    /// Cannot make progress right now, but the situation can change: initial sync
    /// is running, no peer answered, or `postmerge` was requested on a chain that
    /// has not merged yet.
    Waiting,
}

/// Values resolved once per run, after initial sync has finished, rather than on
/// every batch.
struct BackfillPlan {
    /// Lowest block to fill down to. Fixed for the run: the merge and Byzantium
    /// blocks don't move, and re-deriving the merge block costs a header bisect.
    floor: BlockNumber,
    /// Chain head when the run started, used as the fixed reference for the
    /// `--history.transactions` window. Re-reading the live head each batch would
    /// let the cutoff drift by tens of thousands of blocks over a run that takes
    /// weeks, so the indexed range would not correspond to any single head.
    head: BlockNumber,
    /// `Debug` rendering of the mode for diagnostics; never changes.
    mode_label: String,
    /// Whether the next batch is the first of this run. The first batch includes
    /// the frontier block itself, to repair a snap pivot that has a body but no
    /// receipts; later batches stop below the frontier.
    first_batch: bool,
}

/// Background task that backfills historical block bodies and receipts below the
/// snap-sync pivot, down to the floor implied by `config.mode`.
///
/// It fills in reverse (pivot → floor), one bounded batch at a time, driving the
/// frontier (`earliest_block_number`) downward and persisting it after each
/// batch so the work resumes across restarts. It is best-effort and lower
/// priority than head-following sync: it waits while initial sync runs, sleeps
/// between batches, and never advances the frontier past a hole.
///
/// Runs until the token is cancelled; errors are logged and retried rather than
/// propagated, since this is a non-critical background process.
pub async fn run_history_backfill(
    mut peers: PeerHandler,
    store: Store,
    blockchain: Arc<Blockchain>,
    config: BackfillConfig,
    cancel_token: CancellationToken,
    diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
) {
    if config.mode == HistoryChain::Off {
        return;
    }
    info!(mode = ?config.mode, horizon = config.tx_index_horizon, "Historical chain backfill enabled");

    // One-time frontier reconciliation guard (see `backfill_step`).
    let mut reconciled = false;
    // Resolved on the first step that runs after initial sync (see `BackfillPlan`).
    let mut plan: Option<BackfillPlan> = None;
    // Consecutive steps that made no progress, used to tell a genuine stall (no peer
    // serves the range we need) from a healthy idle. Without this a stall is silent:
    // the task just sleeps forever and only a flatlining frontier gauge shows it.
    let mut idle_steps: u32 = 0;
    loop {
        if cancel_token.is_cancelled() {
            return;
        }
        // Cancel peer requests and long history scans cooperatively inside `backfill_step` rather
        // than dropping the step future via an outer `select!`, so an admitted `spawn_blocking`
        // storage transaction (`add_backfilled_blocks` / history-bounds writes) always finishes
        // instead of being detached mid-commit on shutdown.
        let step = backfill_step(
            &mut peers,
            &store,
            &blockchain,
            &config,
            &diagnostics,
            &mut reconciled,
            &mut plan,
            &cancel_token,
        )
        .await;
        if cancel_token.is_cancelled() {
            return;
        }
        let delay = match step {
            Ok(BackfillProgress::Advanced) => {
                if idle_steps >= BACKFILL_STALL_STEPS {
                    info!("History backfill resumed");
                }
                idle_steps = 0;
                diagnostics.write().await.backfill_stalled = false;
                backfill_batch_interval()
            }
            // Nothing left to fill, ever: stop instead of waking every 10s to
            // re-check a frontier and floor that cannot change.
            Ok(BackfillProgress::Complete) => return,
            Ok(BackfillProgress::Waiting) => {
                idle_steps = idle_steps.saturating_add(1);
                if idle_steps == BACKFILL_STALL_STEPS {
                    // Report once on entering the stall rather than every tick.
                    warn!(
                        attempts = idle_steps,
                        "History backfill is not advancing: no peer is serving the range it needs. \
                         It keeps retrying; the frontier stays where it is."
                    );
                    diagnostics.write().await.backfill_stalled = true;
                }
                BACKFILL_IDLE_INTERVAL
            }
            Err(e) => {
                idle_steps = idle_steps.saturating_add(1);
                warn!("History backfill step failed (will retry): {e}");
                BACKFILL_IDLE_INTERVAL
            }
        };
        tokio::select! {
            _ = sleep(delay) => {}
            _ = cancel_token.cancelled() => return,
        }
    }
}

/// Performs one backfill step: resolve the floor, read the next batch of
/// (already-canonical) headers just below the frontier, fetch and validate their
/// bodies and receipts, persist them, and lower the frontier.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]
async fn backfill_step(
    peers: &mut PeerHandler,
    store: &Store,
    blockchain: &Blockchain,
    config: &BackfillConfig,
    diagnostics: &Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    reconciled: &mut bool,
    plan: &mut Option<BackfillPlan>,
    cancel_token: &CancellationToken,
) -> Result<BackfillProgress, SyncError> {
    if cancel_token.is_cancelled() {
        return Ok(BackfillProgress::Waiting);
    }
    // Only fill while the node is at the head. Gating on the snap flag alone was
    // not enough: it is clear on every restart of an already-synced node (the
    // auto-switch in `sync_manager`) and under `--syncmode full`, so backfill would
    // compete with a full-sync catch-up for the same peers, and would pin
    // `plan.head` to a stale head.
    if !blockchain.is_synced() {
        return Ok(BackfillProgress::Waiting);
    }

    // Without this, backfill would see `frontier == 0` on a node that snap-synced
    // before the frontier was tracked and conclude there is nothing to do.
    if !*reconciled {
        if !reconcile_history_bounds(store, true, cancel_token).await? {
            return Ok(BackfillProgress::Waiting);
        }
        *reconciled = true;
    }

    // Resolve the floor and the tx-index reference head once per run.
    let plan = match plan {
        Some(plan) => plan,
        None => {
            let Some(floor) = resolve_floor(store, &config.mode).await? else {
                // `postmerge` on a chain that has not merged yet — keep idling,
                // since that can change.
                return Ok(BackfillProgress::Waiting);
            };
            plan.insert(BackfillPlan {
                floor,
                head: store.get_latest_block_number()?,
                mode_label: format!("{:?}", config.mode),
                first_batch: true,
            })
        }
    };
    let floor = plan.floor;

    let frontier = store.get_earliest_block_number().await?;
    {
        let mut diag = diagnostics.write().await;
        diag.backfill_mode = Some(plan.mode_label.clone());
        diag.backfill_floor = Some(floor);
        diag.backfill_frontier = Some(frontier);
        diag.backfill_complete = frontier <= floor;
    }
    // The first batch still has work to do at `frontier == floor`: that block is
    // the snap pivot, which has a body but no receipts (see below), so completing
    // here would leave the floor block permanently short of its receipts.
    if frontier <= floor && !plan.first_batch {
        info!(floor, "Historical chain backfill complete");
        return Ok(BackfillProgress::Complete);
    }
    if frontier < floor {
        // Already below the floor: nothing to repair even on the first batch.
        info!(floor, "Historical chain backfill complete");
        return Ok(BackfillProgress::Complete);
    }

    // Read headers top-down (highest first): the peer returns bodies/receipts in
    // request order, so a truncated response still yields a contiguous run adjacent
    // to the frontier, letting us lower the frontier without leaving a hole.
    //
    // The first batch includes the frontier block itself, every later batch stops
    // just below it. On a snap-synced node the frontier is the pivot, and snap only
    // stored the pivot's *body* (`add_block` writes no receipts and the block is
    // never executed), so its receipts would otherwise never be filled and
    // `eth_getBlockReceipts`/`eth_getTransactionReceipt` would stay wrong for that
    // one block while the frontier advertised it as complete. Re-fetching one body
    // is the cost of repairing it.
    let batch_hi = if plan.first_batch {
        frontier
    } else {
        frontier - 1
    };
    let concurrency = backfill_concurrency();
    let max_window = (concurrency * BACKFILL_CHUNK_SIZE as usize * 4)
        .clamp(MIN_COMMIT_BATCH_BLOCKS * 2, MAX_REORDER_WINDOW_BLOCKS);
    let head = plan.head;
    let horizon = config.tx_index_horizon;

    // Continuous sliding-window pipeline: never wait for the slowest straggler peer,
    // never discard verified blocks from out-of-order chunks, and re-queue only the
    // missing suffix of any partial peer response at highest priority.
    let mut next_commit_hi: Option<BlockNumber> = Some(batch_hi);
    let mut next_dispatch_hi: Option<BlockNumber> = Some(batch_hi);
    let mut retry_queue: VecDeque<Vec<BlockHeader>> = VecDeque::new();
    let mut reorder_buf: BTreeMap<BlockNumber, BackfilledBlock> = BTreeMap::new();
    let mut inflight_blocks: usize = 0;
    let mut consecutive_empty_chunks: u32 = 0;
    let mut total_committed_this_step: u64 = 0;
    let mut last_log_earliest = batch_hi;
    let mut join_set: tokio::task::JoinSet<(Vec<BlockHeader>, Vec<BackfilledBlock>)> =
        tokio::task::JoinSet::new();

    loop {
        if cancel_token.is_cancelled() || !blockchain.is_synced() {
            join_set.abort_all();
            return Ok(if total_committed_this_step > 0 {
                BackfillProgress::Advanced
            } else {
                BackfillProgress::Waiting
            });
        }

        while join_set.len() < concurrency {
            let chunk_headers = if let Some(retry) = retry_queue.pop_front() {
                retry
            } else if reorder_buf.len() + inflight_blocks < max_window {
                let Some(cur_hi) = next_dispatch_hi else {
                    break;
                };
                if cur_hi < floor {
                    next_dispatch_hi = None;
                    break;
                }
                let chunk_lo = cur_hi.saturating_sub(BACKFILL_CHUNK_SIZE - 1).max(floor);
                let mut chunk = Vec::with_capacity((cur_hi - chunk_lo + 1) as usize);
                for number in (chunk_lo..=cur_hi).rev() {
                    let header = store
                        .get_block_header(number)?
                        .ok_or(SyncError::CorruptDB)?;
                    chunk.push(header);
                }
                next_dispatch_hi = chunk_lo.checked_sub(1).filter(|&n| n >= floor);
                chunk
            } else {
                break;
            };

            inflight_blocks += chunk_headers.len();
            let mut peers_r = peers.clone();
            let mut peers_b = peers.clone();
            join_set.spawn(async move {
                let (receipts_res, bodies_res) = tokio::join!(
                    peers_r.request_receipts(&chunk_headers),
                    peers_b.request_block_bodies(&chunk_headers),
                );
                let (Ok(Some(receipts)), Ok(Some(bodies))) = (receipts_res, bodies_res) else {
                    return (chunk_headers, Vec::new());
                };
                let filled = bodies.len().min(receipts.len()).min(chunk_headers.len());
                let remaining = chunk_headers.get(filled..).unwrap_or_default().to_vec();
                let items: Vec<BackfilledBlock> = chunk_headers
                    .into_iter()
                    .zip(bodies)
                    .zip(receipts)
                    .take(filled)
                    .map(|((header, body), block_receipts)| {
                        let index_transactions =
                            horizon == 0 || head.saturating_sub(header.number) < horizon;
                        BackfilledBlock {
                            header,
                            body,
                            receipts: block_receipts,
                            index_transactions,
                        }
                    })
                    .collect();
                (remaining, items)
            });
        }

        if join_set.is_empty() {
            break;
        }

        let joined = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                join_set.abort_all();
                return Ok(if total_committed_this_step > 0 {
                    BackfillProgress::Advanced
                } else {
                    BackfillProgress::Waiting
                });
            }
            res = join_set.join_next() => res,
        };

        let Some(task_res) = joined else {
            break;
        };
        let (remaining, items) = match task_res {
            Ok(pair) => pair,
            Err(_) => continue,
        };
        inflight_blocks = inflight_blocks.saturating_sub(remaining.len() + items.len());

        if items.is_empty() {
            consecutive_empty_chunks = consecutive_empty_chunks.saturating_add(1);
        } else {
            consecutive_empty_chunks = 0;
            for block in items {
                reorder_buf.insert(block.header.number, block);
            }
        }
        if !remaining.is_empty() {
            retry_queue.push_front(remaining);
        }

        // Drain contiguous prefix ready at the commit frontier; commit once we have
        // at least `MIN_COMMIT_BATCH_BLOCKS` or reached `floor` (or pipeline draining).
        let can_commit_now = next_commit_hi.is_some_and(|hi| reorder_buf.contains_key(&hi))
            && (reorder_buf.len() >= MIN_COMMIT_BATCH_BLOCKS
                || next_dispatch_hi.is_none()
                || join_set.is_empty());
        if can_commit_now {
            let ready = drain_contiguous_prefix(&mut reorder_buf, &mut next_commit_hi, floor);
            if !ready.is_empty() {
                let new_earliest = ready.last().map(|b| b.header.number).unwrap_or(floor);
                let committed_n = ready.len() as u64;
                store.add_backfilled_blocks(ready, new_earliest).await?;
                plan.first_batch = false;
                total_committed_this_step += committed_n;
                {
                    let mut diag = diagnostics.write().await;
                    diag.backfill_frontier = Some(new_earliest);
                    diag.backfill_complete = new_earliest <= floor;
                }
                if last_log_earliest.saturating_sub(new_earliest) >= 2_000 || new_earliest <= floor
                {
                    info!(
                        new_earliest,
                        floor,
                        remaining = new_earliest.saturating_sub(floor),
                        buffered = reorder_buf.len(),
                        inflight = join_set.len(),
                        "History backfill progress"
                    );
                    last_log_earliest = new_earliest;
                } else {
                    debug!(new_earliest, floor, "History backfill advanced");
                }
                if new_earliest <= floor {
                    join_set.abort_all();
                    return Ok(BackfillProgress::Complete);
                }
            }
        }

        if consecutive_empty_chunks >= (concurrency as u32).saturating_mul(2).max(8) {
            join_set.abort_all();
            return Ok(if total_committed_this_step > 0 {
                BackfillProgress::Advanced
            } else {
                BackfillProgress::Waiting
            });
        }
    }

    // Flush any trailing contiguous prefix when exiting naturally.
    let trailing = drain_contiguous_prefix(&mut reorder_buf, &mut next_commit_hi, floor);
    if !trailing.is_empty() {
        let new_earliest = trailing.last().map(|b| b.header.number).unwrap_or(floor);
        let committed_n = trailing.len() as u64;
        store.add_backfilled_blocks(trailing, new_earliest).await?;
        plan.first_batch = false;
        total_committed_this_step += committed_n;
        let mut diag = diagnostics.write().await;
        diag.backfill_frontier = Some(new_earliest);
        diag.backfill_complete = new_earliest <= floor;
        if new_earliest <= floor {
            return Ok(BackfillProgress::Complete);
        }
    }

    if total_committed_this_step > 0 {
        Ok(BackfillProgress::Advanced)
    } else {
        Ok(BackfillProgress::Waiting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mainnet-shaped: the merge sits deep inside a long chain. Bisect must land
    // on the exact boundary (mainnet Paris block = 15_537_394).
    #[test]
    fn finds_merge_block_mid_chain() {
        let merge = 15_537_394u64;
        let found = first_pos_block::<_, ()>(25_000_000, |n| Ok(n >= merge)).unwrap();
        assert_eq!(found, Some(merge));
    }

    // PoS from genesis (difficulty 0 throughout): floor is genesis, so
    // `postmerge` collapses to `all`.
    #[test]
    fn pos_from_genesis_returns_zero() {
        let found = first_pos_block::<_, ()>(1_000, |_| Ok(true)).unwrap();
        assert_eq!(found, Some(0));
    }

    // Merge exactly at head.
    #[test]
    fn merge_at_head_is_found() {
        let head = 1_000u64;
        let found = first_pos_block::<_, ()>(head, |n| Ok(n >= head)).unwrap();
        assert_eq!(found, Some(head));
    }

    // Never-merged PoW chain: no post-merge segment exists.
    #[test]
    fn never_merged_chain_returns_none() {
        let found = first_pos_block::<_, ()>(1_000, |_| Ok(false)).unwrap();
        assert_eq!(found, None);
    }

    // The whole point of A over a constant table is that this stays cheap: a
    // handful of header reads at backfill start, not a linear scan.
    #[test]
    fn bisect_is_logarithmic() {
        let merge = 15_537_394u64;
        let mut reads = 0u32;
        let found = first_pos_block::<_, ()>(25_000_000, |n| {
            reads += 1;
            Ok(n >= merge)
        })
        .unwrap();
        assert_eq!(found, Some(merge));
        // log2(25e6) ≈ 24.6; allow headroom incl. the initial head probe.
        assert!(
            reads <= 30,
            "bisect made {reads} reads, expected ~log2(head)"
        );
    }

    // Errors from the predicate propagate (e.g. a missing header → corrupt DB).
    #[test]
    fn predicate_error_propagates() {
        let result = first_pos_block::<_, &str>(1_000, |_| Err("boom"));
        assert_eq!(result, Err("boom"));
    }

    // --- reconcile_frontier: recompute the true frontier on a real store ---

    use ethrex_blockchain::{BlockchainOptions, L2Config};
    use ethrex_common::types::{Block, BlockBody, LegacyTransaction, Transaction};
    use ethrex_storage::EngineType;

    /// Build an in-memory store with canonical headers `0..=head` and block
    /// bodies present only for `[pivot, head]` — the shape of a snap-synced node
    /// (headers-only below the pivot).
    async fn store_with_bodies_from(pivot: u64, head: u64) -> Store {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let headers: Vec<BlockHeader> = (0..=head)
            .map(|number| BlockHeader {
                number,
                ..Default::default()
            })
            .collect();
        store.add_block_headers(headers.clone()).await.unwrap();
        let canonical: Vec<_> = headers.iter().map(|h| (h.number, h.hash())).collect();
        store
            .forkchoice_update(canonical, head, headers[head as usize].hash(), None, None)
            .await
            .unwrap();
        for number in pivot..=head {
            store
                .add_block_body(
                    headers[number as usize].hash(),
                    BlockBody {
                        transactions: vec![],
                        ommers: vec![],
                        withdrawals: Some(vec![]),
                    },
                )
                .await
                .unwrap();
        }
        store
    }

    /// On a snap-synced node (bodies only from the pivot up), the frontier is the
    /// pivot — even though `earliest_block_number` was left at genesis.
    #[tokio::test]
    async fn reconcile_frontier_finds_the_pivot_on_a_snap_node() {
        let store = store_with_bodies_from(50, 100).await;
        assert_eq!(reconcile_frontier(&store).await.unwrap(), 50);
    }

    /// Bodies are stored from block 10 on and receipts from block 15 on, as a restored snapshot
    /// has them. The frontier is where both start. The blocks picked by `empty` have no
    /// transactions, so no receipts either way: whether they count as complete is up to the
    /// blocks above them, wherever the search happens to land.
    #[tokio::test]
    async fn reconcile_frontier_treats_non_empty_body_without_receipts_as_incomplete() {
        let transaction = ethrex_common::types::Transaction::LegacyTransaction(
            ethrex_common::types::LegacyTransaction::default(),
        );
        let receipt = ethrex_common::types::Receipt::new(
            ethrex_common::types::TxType::Legacy,
            true,
            21_000,
            vec![],
        );
        let empty_blocks = (0u32..1 << 5)
            .map(|picked| {
                (10..15u64)
                    .filter(|n| picked & (1 << (n - 10)) != 0)
                    .collect()
            })
            .chain([vec![15], vec![14, 15, 16], vec![20], (15..=20).collect()]);
        for empty in empty_blocks {
            let empty: Vec<u64> = empty;
            let store = Store::new("", EngineType::InMemory).expect("in-memory store");
            let headers: Vec<BlockHeader> = (0..=20)
                .map(|number| BlockHeader {
                    number,
                    ..Default::default()
                })
                .collect();
            store.add_block_headers(headers.clone()).await.unwrap();
            let canonical: Vec<_> = headers.iter().map(|h| (h.number, h.hash())).collect();
            store
                .forkchoice_update(canonical, 20, headers[20].hash(), None, None)
                .await
                .unwrap();
            for header in &headers[10..] {
                let transactions = if empty.contains(&header.number) {
                    vec![]
                } else {
                    vec![transaction.clone()]
                };
                if header.number >= 15 && !transactions.is_empty() {
                    store
                        .add_receipts(header.hash(), vec![receipt.clone()])
                        .await
                        .unwrap();
                }
                let body = BlockBody {
                    transactions,
                    ommers: vec![],
                    withdrawals: Some(vec![]),
                };
                store.add_block_body(header.hash(), body).await.unwrap();
            }
            // Right above the highest block that misses its receipts.
            let expected = (10..15)
                .rev()
                .find(|number| !empty.contains(number))
                .map_or(10, |missing| missing + 1);
            assert_eq!(
                reconcile_frontier(&store).await.unwrap(),
                expected,
                "empty blocks {empty:?}"
            );
        }
    }

    /// On a full-synced node (bodies from block 1), the frontier is genesis.
    #[tokio::test]
    async fn reconcile_frontier_is_genesis_on_a_full_node() {
        let store = store_with_bodies_from(1, 100).await;
        assert_eq!(reconcile_frontier(&store).await.unwrap(), 0);
    }

    /// A store still at genesis has nothing to reconcile against, and must not
    /// bisect an empty range.
    #[tokio::test]
    async fn reconcile_frontier_at_genesis_head_is_zero() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        assert_eq!(reconcile_frontier(&store).await.unwrap(), 0);
    }

    /// If the head itself has no body the node isn't synced to the tip, so there is
    /// no contiguous run to measure; the frontier stays at the head rather than
    /// reporting a bogus lower value.
    #[tokio::test]
    async fn reconcile_frontier_without_a_body_at_head_returns_head() {
        // Headers 0..=100 canonical, but no bodies stored above genesis.
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let headers: Vec<BlockHeader> = (0..=100)
            .map(|number| BlockHeader {
                number,
                ..Default::default()
            })
            .collect();
        store.add_block_headers(headers.clone()).await.unwrap();
        let canonical: Vec<_> = headers.iter().map(|h| (h.number, h.hash())).collect();
        store
            .forkchoice_update(canonical, 100, headers[100].hash(), None, None)
            .await
            .unwrap();
        assert_eq!(reconcile_frontier(&store).await.unwrap(), 100);
    }

    /// A node snap-synced before the frontier was tracked has it at genesis.
    #[tokio::test]
    async fn reconcile_history_bounds_corrects_a_frontier_left_at_genesis() {
        let store = store_with_bodies_from(50, 100).await;
        store.update_earliest_block_number(0).await.unwrap();
        assert!(
            reconcile_history_bounds(&store, true, &CancellationToken::new())
                .await
                .unwrap()
        );
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 50);
        assert_eq!(store.get_tx_index_floor().await.unwrap(), None);
    }

    /// Bodies on `[earliest, head]`, indexed from `indexed_from`, with no floor
    /// recorded: a backfill that ran before the floor was tracked.
    async fn store_with_unindexed_backfill(
        earliest: u64,
        indexed_from: u64,
        head: u64,
        empty: &[u64],
    ) -> Store {
        store_with_tx_index(earliest, head, empty, |number| number >= indexed_from).await
    }

    /// Bodies on `[earliest, head]`, with the blocks `indexed` picks in the
    /// transaction index and no floor recorded.
    async fn store_with_tx_index(
        earliest: u64,
        head: u64,
        empty: &[u64],
        indexed: impl Fn(u64) -> bool,
    ) -> Store {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let headers: Vec<BlockHeader> = (0..=head)
            .map(|number| BlockHeader {
                number,
                ..Default::default()
            })
            .collect();
        store.add_block_headers(headers.clone()).await.unwrap();
        let canonical: Vec<_> = headers.iter().map(|h| (h.number, h.hash())).collect();
        store
            .forkchoice_update(canonical, head, headers[head as usize].hash(), None, None)
            .await
            .unwrap();
        for number in earliest..=head {
            let transactions = if empty.contains(&number) {
                vec![]
            } else {
                vec![Transaction::LegacyTransaction(LegacyTransaction {
                    nonce: number,
                    ..Default::default()
                })]
            };
            let body = BlockBody {
                transactions,
                ommers: vec![],
                withdrawals: Some(vec![]),
            };
            let header = headers[number as usize].clone();
            if indexed(number) {
                store.add_block(Block::new(header, body)).await.unwrap();
            } else {
                store.add_block_body(header.hash(), body).await.unwrap();
            }
        }
        store.update_earliest_block_number(earliest).await.unwrap();
        store
    }

    /// A restored snapshot has the receipts of fewer blocks than bodies, each with a floor of its
    /// own. Whatever backfill does to the floors, every block they advertise SHALL be there.
    #[tokio::test]
    async fn floors_that_start_apart_never_advertise_a_missing_receipt() {
        let (bodies_from, receipts_from, head) = (10, 60, 100);
        let store = store_with_tx_index(bodies_from, head, &[], |_| true).await;
        let receipt = ethrex_common::types::Receipt::new(
            ethrex_common::types::TxType::Legacy,
            true,
            21_000,
            vec![],
        );
        for number in receipts_from..=head {
            let hash = store.get_block_header(number).unwrap().unwrap().hash();
            store
                .add_receipts(hash, vec![receipt.clone()])
                .await
                .unwrap();
        }
        store
            .publish_mounted_history_bounds(bodies_from, receipts_from, None, 0, 1)
            .await
            .unwrap();
        let assert_floors_hold = async |step: &str| {
            let body_floor = store.get_body_floor().await.unwrap().unwrap();
            let receipt_floor = store.get_receipt_floor().await.unwrap().unwrap();
            for number in body_floor..=head {
                let body = store.get_block_body(number).await.unwrap();
                assert!(body.is_some(), "{step}: body of {number}");
            }
            for number in receipt_floor..=head {
                let receipt = store.get_receipt(number, 0).await.unwrap();
                assert!(receipt.is_some(), "{step}: receipt of {number}");
            }
            (body_floor, receipt_floor)
        };
        assert_eq!(
            assert_floors_hold("restored").await,
            (bodies_from, receipts_from)
        );

        assert!(
            reconcile_history_bounds(&store, true, &CancellationToken::new())
                .await
                .unwrap()
        );
        assert_floors_hold("reconciled").await;

        // The first batch goes down from the frontier, as `backfill_step` has it.
        let frontier = store.get_earliest_block_number().await.unwrap();
        let mut batch = Vec::new();
        for number in (frontier - 5..=frontier).rev() {
            batch.push(BackfilledBlock {
                header: store.get_block_header(number).unwrap().unwrap(),
                body: store.get_block_body(number).await.unwrap().unwrap(),
                receipts: vec![receipt.clone()],
                index_transactions: true,
            });
        }
        store
            .add_backfilled_blocks(batch, frontier - 5)
            .await
            .unwrap();
        assert_eq!(assert_floors_hold("backfilled").await, (55, 55));
    }

    /// Independent of the current horizon: a node restarted without
    /// `--history.transactions` still has the unindexed blocks.
    #[tokio::test]
    async fn reconcile_history_bounds_records_a_missing_tx_index_floor() {
        // 44 and 45 are empty, so the highest unindexed block with transactions is 43.
        let store = store_with_unindexed_backfill(40, 45, 100, &[44, 45]).await;
        assert!(
            reconcile_history_bounds(&store, true, &CancellationToken::new())
                .await
                .unwrap()
        );
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 40);
        assert_eq!(store.get_tx_index_floor().await.unwrap(), Some(44));
    }

    #[tokio::test]
    async fn reconcile_history_bounds_leaves_a_fully_indexed_history_alone() {
        let store = store_with_unindexed_backfill(40, 40, 100, &[41]).await;
        assert!(
            reconcile_history_bounds(&store, true, &CancellationToken::new())
                .await
                .unwrap()
        );
        assert_eq!(store.get_tx_index_floor().await.unwrap(), None);
        assert!(store.history_bounds_reconciled().await.unwrap());
    }

    /// The search runs once per database: a later start trusts the recorded result.
    #[tokio::test]
    async fn reconcile_history_bounds_searches_the_tx_index_once() {
        let store = store_with_unindexed_backfill(40, 61, 100, &[41]).await;
        store.mark_history_bounds_reconciled(None).await.unwrap();
        assert!(
            reconcile_history_bounds(&store, true, &CancellationToken::new())
                .await
                .unwrap()
        );
        assert_eq!(store.get_tx_index_floor().await.unwrap(), None);
    }

    /// One run of unindexed blocks below the indexed ones, as a horizon that never
    /// grew leaves them.
    #[tokio::test]
    async fn tx_index_floor_is_found_at_every_boundary() {
        for indexed_from in 40..=60 {
            let store = store_with_unindexed_backfill(40, indexed_from, 60, &[50, 51]).await;
            let found = find_tx_index_floor(&store, &CancellationToken::new())
                .await
                .unwrap()
                .unwrap();
            let expected = match indexed_from {
                51 | 52 => 50,
                other => other,
            };
            assert_eq!(found, expected, "indexed from {indexed_from}");
        }
    }

    /// A horizon raised between two runs: the later run indexed blocks below the
    /// ones the earlier run left out. However few those are and wherever they
    /// lie, the floor is right above the highest of them that has transactions.
    #[tokio::test]
    async fn tx_index_floor_is_found_above_blocks_indexed_by_a_later_run() {
        let (earliest, head) = (10, 40);
        let empty_runs: [&[u64]; 2] = [&[], &[22, 23, 24, 25, 26]];
        for empty in empty_runs {
            for length in [1, 3] {
                for unindexed_from in earliest..=head + 1 - length {
                    let unindexed = unindexed_from..unindexed_from + length;
                    let store = store_with_tx_index(earliest, head, empty, |number| {
                        !unindexed.contains(&number)
                    })
                    .await;
                    let expected = unindexed
                        .clone()
                        .rev()
                        .find(|number| !empty.contains(number))
                        .map_or(earliest, |number| number + 1);
                    let found = find_tx_index_floor(&store, &CancellationToken::new())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(found, expected, "unindexed {unindexed:?}, empty {empty:?}");
                }
            }
        }
    }

    /// The floor is above every unindexed stretch, not only the lowest.
    #[tokio::test]
    async fn tx_index_floor_is_above_the_highest_unindexed_stretch() {
        let store = store_with_tx_index(10, 60, &[], |number| {
            !(12..20).contains(&number) && !(40..48).contains(&number)
        })
        .await;
        assert_eq!(
            find_tx_index_floor(&store, &CancellationToken::new())
                .await
                .unwrap(),
            Some(48)
        );
    }

    /// A height without a canonical block is one a forkchoice update is rewriting.
    /// It is not read as unindexed: the search fails and the database stays
    /// unmarked, so the reconciliation runs again.
    #[tokio::test]
    async fn tx_index_floor_is_not_taken_from_a_canonical_chain_being_rewritten() {
        let store = store_with_tx_index(10, 60, &[], |_| true).await;
        store.remove_block(55).await.unwrap();
        let found = find_tx_index_floor(&store, &CancellationToken::new()).await;
        assert!(
            matches!(found, Err(SyncError::CanonicalChainMoved(55))),
            "{found:?}"
        );

        assert!(
            reconcile_history_bounds(&store, true, &CancellationToken::new())
                .await
                .is_err()
        );
        assert_eq!(store.get_tx_index_floor().await.unwrap(), None);
        assert!(!store.history_bounds_reconciled().await.unwrap());

        // A head lowered below `earliest` between the two reads.
        let store = store_with_tx_index(10, 60, &[], |_| true).await;
        store.update_earliest_block_number(61).await.unwrap();
        let found = find_tx_index_floor(&store, &CancellationToken::new()).await;
        assert!(
            matches!(found, Err(SyncError::CanonicalChainMoved(60))),
            "{found:?}"
        );
    }

    #[tokio::test]
    async fn find_tx_index_floor_and_reconcile_honor_cancellation_cooperatively() {
        let store = store_with_stale_history_bounds().await;
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(find_tx_index_floor(&store, &cancelled).await.unwrap(), None);
        assert!(
            !reconcile_history_bounds(&store, true, &cancelled)
                .await
                .unwrap()
        );
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 0);
        assert!(!store.history_bounds_reconciled().await.unwrap());
    }

    /// Bodies from 40 with the transaction index starting at 45, and `earliest`
    /// left at genesis: both bounds are stale.
    async fn store_with_stale_history_bounds() -> Store {
        let store = store_with_unindexed_backfill(40, 45, 100, &[]).await;
        store.update_earliest_block_number(0).await.unwrap();
        store
    }

    /// An L2 node without a sync manager reconciles from startup: the frontier is
    /// corrected and the database marked, with no search of the transaction index,
    /// which would have recorded a floor here. A token cancelled beforehand keeps
    /// it from starting.
    #[tokio::test]
    async fn reconcile_history_bounds_at_startup_marks_the_database() {
        let store = store_with_stale_history_bounds().await;
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        reconcile_history_bounds_at_startup(store.clone(), cancelled).await;
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 0);
        assert!(!store.history_bounds_reconciled().await.unwrap());

        reconcile_history_bounds_at_startup(store.clone(), CancellationToken::new()).await;
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 40);
        assert!(store.history_bounds_reconciled().await.unwrap());
        assert_eq!(store.get_tx_index_floor().await.unwrap(), None);
    }

    /// With a sync manager the reconciliation waits for the node to be synced. An
    /// L1 node then searches the transaction index, and an L2 node, which never
    /// backfills, does not.
    #[tokio::test]
    async fn reconcile_history_bounds_when_synced_searches_the_tx_index_on_l1_only() {
        for (r#type, floor) in [
            (BlockchainType::L1, Some(45)),
            (BlockchainType::L2(L2Config::default()), None),
        ] {
            let store = store_with_stale_history_bounds().await;
            let options = BlockchainOptions {
                r#type,
                mempool_prewarm_enabled: false,
                ..Default::default()
            };
            let blockchain = Arc::new(Blockchain::new(store.clone(), options));
            blockchain.set_synced();
            reconcile_history_bounds_when_synced(
                store.clone(),
                blockchain,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(store.get_earliest_block_number().await.unwrap(), 40);
            assert!(store.history_bounds_reconciled().await.unwrap());
            assert_eq!(store.get_tx_index_floor().await.unwrap(), floor);
        }
    }

    // --- resolve_floor: how each mode picks the block to stop at ---

    /// An explicit block number is used verbatim, so an operator can keep just a
    /// recent slice of history instead of the whole post-merge range.
    #[tokio::test]
    async fn resolve_floor_honours_an_explicit_block() {
        let store = store_with_bodies_from(90, 100).await;
        let floor = resolve_floor(&store, &HistoryChain::Block(22_000_000))
            .await
            .unwrap();
        assert_eq!(floor, Some(22_000_000));
    }

    /// An explicit floor below the merge block is still honoured (best-effort),
    /// not silently clamped up to the merge block.
    #[tokio::test]
    async fn resolve_floor_honours_a_pre_merge_block() {
        let store = store_with_bodies_from(90, 100).await;
        let floor = resolve_floor(&store, &HistoryChain::Block(5))
            .await
            .unwrap();
        assert_eq!(floor, Some(5));
    }

    #[tokio::test]
    async fn resolve_floor_is_genesis_for_all_and_none_for_off() {
        let store = store_with_bodies_from(90, 100).await;
        assert_eq!(
            resolve_floor(&store, &HistoryChain::All).await.unwrap(),
            Some(0)
        );
        assert_eq!(
            resolve_floor(&store, &HistoryChain::Off).await.unwrap(),
            None
        );
    }

    /// Builds an in-memory store whose chain config comes from `genesis`, so
    /// config-driven paths (`merge_netsplit_block`, `byzantium_block`) can be
    /// exercised.
    async fn store_with_config(
        configure: impl FnOnce(&mut ethrex_common::types::Genesis),
    ) -> Store {
        let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let mut genesis = ethrex_common::types::Genesis::default();
        configure(&mut genesis);
        store
            .add_initial_state(genesis)
            .await
            .expect("load genesis");
        store
    }

    /// The `merge_netsplit_block` short-circuit, not the bisect: this is the branch
    /// networks that configure a merge block (e.g. Sepolia, Hoodi) actually take,
    /// and it must be used verbatim without touching headers.
    #[tokio::test]
    async fn resolve_postmerge_floor_uses_configured_merge_block() {
        let store = store_with_config(|g| {
            g.config.merge_netsplit_block = Some(1_735_371);
            g.config.byzantium_block = Some(0);
        })
        .await;
        assert_eq!(
            resolve_postmerge_floor(&store).await.unwrap(),
            Some(1_735_371),
            "a configured merge block must short-circuit the bisect"
        );
    }

    /// Pre-Byzantium receipts carry a post-state root instead of a status flag and
    /// cannot be decoded, so a floor below Byzantium is clamped up to it rather
    /// than driving requests that can only fail.
    #[tokio::test]
    async fn resolve_floor_clamps_below_byzantium() {
        let store = store_with_config(|g| g.config.byzantium_block = Some(4_370_000)).await;
        assert_eq!(
            resolve_floor(&store, &HistoryChain::Block(1_000_000))
                .await
                .unwrap(),
            Some(4_370_000),
            "an explicit pre-Byzantium floor must be clamped"
        );
        assert_eq!(
            resolve_floor(&store, &HistoryChain::All).await.unwrap(),
            Some(4_370_000),
            "`all` must stop at Byzantium, not genesis"
        );
        // A floor above Byzantium is untouched.
        assert_eq!(
            resolve_floor(&store, &HistoryChain::Block(22_000_000))
                .await
                .unwrap(),
            Some(22_000_000)
        );
    }

    /// A chain with no Byzantium block configured is post-Byzantium from genesis,
    /// so `all` may legitimately reach block 0.
    #[tokio::test]
    async fn resolve_floor_allows_genesis_without_byzantium_config() {
        let store = store_with_config(|_| {}).await;
        assert_eq!(
            resolve_floor(&store, &HistoryChain::All).await.unwrap(),
            Some(0)
        );
    }

    /// `postmerge` on a chain that never merged (all headers carry PoW
    /// difficulty) has no post-merge segment, so there is nothing to fill.
    #[tokio::test]
    async fn resolve_floor_is_none_for_postmerge_on_an_unmerged_chain() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let headers: Vec<BlockHeader> = (0..=10)
            .map(|number| BlockHeader {
                number,
                difficulty: ethrex_common::U256::from(1_000_000u64),
                ..Default::default()
            })
            .collect();
        store.add_block_headers(headers.clone()).await.unwrap();
        let canonical: Vec<_> = headers.iter().map(|h| (h.number, h.hash())).collect();
        store
            .forkchoice_update(canonical, 10, headers[10].hash(), None, None)
            .await
            .unwrap();
        assert_eq!(
            resolve_floor(&store, &HistoryChain::PostMerge)
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn drain_contiguous_prefix_handles_out_of_order_and_partial_retries_with_zero_holes() {
        let mut buf: BTreeMap<BlockNumber, u64> = BTreeMap::new();
        let mut next_hi = Some(10u64);
        let floor = 5u64;

        // Out-of-order chunk arrives for 7..=5 while 10..=8 are still in flight -> zero committed!
        for n in [7u64, 6, 5] {
            buf.insert(n, n * 10);
        }
        assert!(drain_contiguous_prefix(&mut buf, &mut next_hi, floor).is_empty());
        assert_eq!(next_hi, Some(10));
        assert_eq!(buf.len(), 3);

        // Partial chunk arrives for 10, 9 (block 8 still missing) -> commits 10, 9 only.
        buf.insert(10, 100);
        buf.insert(9, 90);
        assert_eq!(
            drain_contiguous_prefix(&mut buf, &mut next_hi, floor),
            vec![100, 90]
        );
        assert_eq!(next_hi, Some(8));
        assert_eq!(buf.len(), 3);

        // Missing retry block 8 arrives -> immediately bridges into buffered 7, 6, 5 down to floor!
        buf.insert(8, 80);
        assert_eq!(
            drain_contiguous_prefix(&mut buf, &mut next_hi, floor),
            vec![80, 70, 60, 50]
        );
        assert_eq!(next_hi, None);
        assert!(buf.is_empty());
    }
}
