use ethrex_common::{
    H256,
    types::{BlockHash, BlockHeader, BlockNumber},
};
use ethrex_metrics::metrics;
use ethrex_storage::{Store, error::StoreError, reorg_marker::DeepReorgMarker};
use std::collections::HashMap;
use tracing::{error, info, warn};

use crate::{
    Blockchain,
    error::{ChainError, ForkChoiceElement, InvalidForkChoice},
};

/// Whether `block_hash` is the canonical block at `block_number`, read on the calling
/// thread: the head and the recent heights the store keeps in memory answer without
/// reading the database.
fn is_canonical(
    store: &Store,
    block_number: BlockNumber,
    block_hash: BlockHash,
) -> Result<bool, StoreError> {
    Ok(store.get_canonical_block_hash_sync(block_number)? == Some(block_hash))
}

/// Computes the maximum reorg depth ethrex will accept for a given fork-choice update.
///
/// `-38006 TooDeepReorg` reflects what the node can PHYSICALLY reconstruct, not a
/// finality barrier. Finality is deliberately NOT an input: geth, nethermind and reth
/// do not reject reorgs by finality (they trust the CL's fork choice), and the engine
/// API tests reorg across the CL's `finalized` on purpose. Rejecting those was an
/// over-strict reading of `-38006`.
///
/// The node can serve a reorg down to whichever is deeper:
/// - the oldest in-memory diff-layer it retains (`Store::reorg_retention`), or
/// - the oldest journal entry, whose reverse-diff overlay reconstructs deeper state.
///   Entry at block N unwinds N -> N-1, so the deepest reachable pivot is `lowest - 1`,
///   giving a journal reach of `latest - (lowest - 1)`.
///
/// The ceiling is the deeper of the two, capped at `latest` (cannot reorg below genesis)
/// and by the operator override `max_reorg_depth` when set (`Some(0)` disables reorgs).
///
/// Reference values across ELs (devnet branches, 2026-04-30):
/// - besu (main): 90_000 — effectively unlimited
/// - erigon (glamsterdam-devnet-0): 96, env-configurable via `MAX_REORG_DEPTH`
/// - geth / nethermind / reth: no engine-API rejection; trust the CL's fork choice
async fn compute_reorg_ceiling(
    store: &Store,
    latest: u64,
    max_reorg_depth: Option<u64>,
) -> Result<u64, InvalidForkChoice> {
    // Layer-cache reach: every retained in-memory diff-layer can be unwound directly.
    let retention = store.reorg_retention()?;

    // Journal reach: the reverse-diff overlay reconstructs state back to `lowest - 1`.
    // `lowest.saturating_sub(1)` is safe: entries are written by commit and genesis is
    // never committed, so `lowest >= 1` whenever an entry exists; saturating is defensive.
    let journal_reach = match store.lowest_state_history_block_number()? {
        Some(lowest) => latest.saturating_sub(lowest.saturating_sub(1)),
        None => 0,
    };

    // Deeper of the two physical reaches, never past genesis.
    let physical = latest.min(retention.max(journal_reach));

    // Operator override is an explicit cap (e.g. `Some(0)` disables reorgs entirely).
    Ok(match max_reorg_depth {
        Some(d) => physical.min(d),
        None => physical,
    })
}

/// Applies new fork choice data to the current blockchain. It performs validity checks:
/// - The finalized, safe and head hashes must correspond to already saved blocks.
/// - The saved blocks should be in the correct order (finalized <= safe <= head).
/// - They must be connected.
///
/// After the validity checks, the canonical chain is updated so that all head's ancestors
/// and itself are made canonical.
///
/// If the fork choice state is applied correctly, the head block header is returned.
///
/// `max_reorg_depth` is the operator-configured cap (`BlockchainOptions::max_reorg_depth`).
/// Pass `None` for the physical default (layer-cache + journal reach). See
/// [`compute_reorg_ceiling`].
pub async fn apply_fork_choice(
    store: &Store,
    head_hash: H256,
    safe_hash: H256,
    finalized_hash: H256,
    max_reorg_depth: Option<u64>,
) -> Result<BlockHeader, InvalidForkChoice> {
    apply_fork_choice_with_hook(
        store,
        head_hash,
        None,
        safe_hash,
        finalized_hash,
        max_reorg_depth,
        None,
    )
    .await
}

/// `known_head`, when given, is the header of `head_hash`, read by the caller.
#[allow(clippy::too_many_arguments)]
async fn apply_fork_choice_with_hook(
    store: &Store,
    head_hash: H256,
    known_head: Option<BlockHeader>,
    safe_hash: H256,
    finalized_hash: H256,
    max_reorg_depth: Option<u64>,
    before_commit: Option<&Blockchain>,
) -> Result<BlockHeader, InvalidForkChoice> {
    if head_hash.is_zero() {
        return Err(InvalidForkChoice::InvalidHeadHash);
    }

    let finalized_res = if !finalized_hash.is_zero() {
        store.get_block_header_by_hash(finalized_hash)?
    } else {
        None
    };

    let safe_res = if !safe_hash.is_zero() {
        store.get_block_header_by_hash(safe_hash)?
    } else {
        None
    };

    let head_res = match known_head {
        Some(head) => Some(head),
        None => store.get_block_header_by_hash(head_hash)?,
    };

    if !safe_hash.is_zero() {
        check_order(&safe_res, &head_res, ForkChoiceElement::Safe)?;
    }

    if !finalized_hash.is_zero() && !safe_hash.is_zero() {
        check_order(&finalized_res, &safe_res, ForkChoiceElement::Finalized)?;
    }

    let Some(head) = head_res else {
        return Err(InvalidForkChoice::Syncing);
    };

    // Serialize the full canonical-chain read, ancestry/finalized/safe validation,
    // mempool-maintenance invalidation, and DB commit under `Store::lock_fcu_owned` so a
    // concurrent FCU cannot reorg canonical state between validation and commit, and the commit
    // phase can own the lock inside a cancellation-safe spawned task.
    let fcu_guard = store.lock_fcu_owned().await;

    let latest = store.get_latest_block_number()?;
    // Check the committed `CANONICAL_BLOCK_HASHES` mapping rather than `get_block_header(latest)`
    // (which can read an optimistic `latest_block_header` cache entry published before a concurrent
    // FCU's DB transaction commits).
    let direct_child_of_latest = head.number == latest.saturating_add(1)
        && store
            .get_canonical_block_hash_sync(latest)?
            .is_some_and(|latest_hash| latest_hash == head.parent_hash);

    let (head_is_canonical, new_canonical_blocks) = if direct_child_of_latest {
        // Common Engine API path (normal head extension): `head` is a direct child of the
        // current canonical head, so it is not yet canonical, cannot be below finalized,
        // links directly to `latest`, and has reorg_depth == 0.
        (false, vec![(head.number, head_hash)])
    } else {
        let head_is_canonical = is_canonical(store, head.number, head_hash)?;

        // execution-apis PR 786: the no-reorg skip is only allowed when there is a known
        // finalized block and the head is at or below it on the canonical chain. Skipping for
        // unfinalized canonical ancestors is no longer permitted - those must trigger a reorg.
        //
        // `head.number < latest` is the strict-ancestor check; equality (head IS the current
        // canonical head) falls through to normal FCU so the CL can still build a payload on
        // top, mirroring geth's `head == current_head` carve-out in `eth/catalyst/api.go`.
        //
        // Also require that head's state is actually reachable from disk. After enough
        // commits past head, the head's state root is no longer present in the trie
        // (the disk root has moved forward). Treating that FCU as a no-op would let the
        // CL move on and then fail downstream during `engine_getPayload` with a confusing
        // "state root missing" error. Falling through here lets the regular path detect
        // the missing state via the `has_state_root` check below and route the FCU into
        // the deep-reorg apply path, which installs the overlay that makes head's state
        // readable again.
        if let Some(stored_finalized) = store.get_finalized_block_number().await?
            && head.number < latest
            && head.number <= stored_finalized
            && head_is_canonical
            && store.has_state_root_memoized(head.state_root)?
        {
            return Err(InvalidForkChoice::NewHeadAlreadyCanonical);
        }

        // Find blocks that will be part of the new canonical chain.
        let new_canonical_blocks =
            match find_link_with_canonical_chain(store, &head, head_is_canonical).await? {
                CanonicalLinkOutcome::Linked(branch) => branch,
                CanonicalLinkOutcome::MissingAncestor(missing_hash) => {
                    return Err(InvalidForkChoice::MissingOrCorruptBody(missing_hash));
                }
                CanonicalLinkOutcome::Unlinked => {
                    return Err(InvalidForkChoice::UnlinkedHead);
                }
            };
        (head_is_canonical, new_canonical_blocks)
    };

    let (link_block_number, link_block_hash) = match new_canonical_blocks.last() {
        Some((number, hash)) => (*number, *hash),
        None => (head.number, head_hash),
    };

    // execution-apis PR 786 point 6: -38006 TooDeepReorg is returned when the reorg
    // depth exceeds the limitation specific to the client software. ethrex's limit is
    // physical: how far back it can reconstruct state (layer-cache retention plus the
    // reverse-diff journal), capped by the operator-configured `max_reorg_depth` if set.
    // Finality is NOT a limit here, matching geth/nethermind/reth. See
    // `compute_reorg_ceiling`.
    //
    // This check is intentionally placed before the finalized/safe connectivity
    // checks so that an over-depth reorg is rejected without those further reads. The CL is
    // authoritative on fork choice and the EL must honor what the CL sends if it
    // physically can.
    //
    // The shared canonical ancestor is `head` itself when head is canonical (the
    // FCU truncates the canonical chain), or one below the lowest sidechain block
    // in `new_canonical_blocks` otherwise.
    let canonical_link_height = if head_is_canonical {
        head.number
    } else {
        new_canonical_blocks
            .last()
            .map(|(n, _)| *n)
            .unwrap_or(head.number)
            .saturating_sub(1)
    };
    let reorg_depth = latest.saturating_sub(canonical_link_height);
    if reorg_depth > 0 {
        let ceiling = compute_reorg_ceiling(store, latest, max_reorg_depth).await?;
        if reorg_depth > ceiling {
            return Err(InvalidForkChoice::TooDeepReorg {
                reorg_depth,
                limit: ceiling,
            });
        }
    }

    // Check that finalized and safe blocks are part of the new canonical chain.
    // On a fork at shared canonical ancestor `canonical_link_height` (`N`), `link_block_number`
    // is the first promoted block (`N + 1`), which replaces the old canonical block at `N + 1`.
    // Therefore old-chain membership is valid ONLY up to `canonical_link_height` (`N`).
    if let Some(ref finalized) = finalized_res
        && !((is_canonical(store, finalized.number, finalized_hash)?
            && finalized.number <= canonical_link_height)
            || (finalized.number == head.number && finalized_hash == head_hash)
            || new_canonical_blocks.contains(&(finalized.number, finalized_hash)))
    {
        return Err(InvalidForkChoice::Disconnected(
            ForkChoiceElement::Head,
            ForkChoiceElement::Finalized,
        ));
    }

    if let Some(ref safe) = safe_res
        && !((is_canonical(store, safe.number, safe_hash)? && safe.number <= canonical_link_height)
            || (safe.number == head.number && safe_hash == head_hash)
            || new_canonical_blocks.contains(&(safe.number, safe_hash)))
    {
        return Err(InvalidForkChoice::Disconnected(
            ForkChoiceElement::Head,
            ForkChoiceElement::Safe,
        ));
    }

    // Pause ALL background trie commits (both safe-commit and depth-gated FullSync commits)
    // across validation + promotion on any reorg or non-canonical branch promotion (including
    // forward FCUs) so no queued or concurrent depth/safe commit can prune the pivot or promoted
    // branch between pinnability verification and `forkchoice_update`.
    let needs_persist_barrier = reorg_depth > 0 || !head_is_canonical;
    let safe_commit_pause = if needs_persist_barrier {
        Some(store.pause_safe_commit_root()?)
    } else {
        None
    };

    // Require `head` AND every non-canonical ancestor being promoted to be fully validated,
    // pinnable, and backed by a matching transition layer for its parent state root and height.
    // Offload the synchronous store probes (and bounded pending-root / persist-barrier waits)
    // onto a blocking thread so async runtime workers are never stalled.
    // TODO(#5564): handle arbitrary reorgs
    let all_validated_and_pinnable = verify_branch_validated_and_pinnable_async(
        store,
        head_hash,
        head.clone(),
        head_is_canonical,
        new_canonical_blocks.clone(),
        needs_persist_barrier,
    )
    .await?;
    if !all_validated_and_pinnable {
        warn!(
            link_block=%link_block_hash,
            link_number=%link_block_number,
            head_number=%head.number,
            "FCU head or branch not validated/reachable from DB state. Falling back to replay or sync."
        );
        return Err(InvalidForkChoice::StateNotReachable);
    }

    // Finished all validations. Run mempool-maintenance invalidation, durable canonical DB commit,
    // guard disarmament, and post-commit follow-up inside a single non-cancellable `spawn_blocking`
    // task owning all guards inside a single struct whose field declaration order guarantees
    // `maintenance_guard` ALWAYS drops BEFORE `safe_commit_pause` and `fcu_guard` — even if Tokio
    // drops a queued task before it starts running.
    struct FcuCommitGuards {
        maintenance_guard: Option<crate::FcuMaintenanceRestoreGuard>,
        safe_commit_pause: Option<ethrex_storage::SafeCommitPauseGuard>,
        fcu_guard: tokio::sync::OwnedMutexGuard<()>,
    }
    let maintenance_guard =
        before_commit.map(Blockchain::invalidate_fcu_pool_maintenance_with_restore_guard);
    let guards = FcuCommitGuards {
        maintenance_guard,
        safe_commit_pause,
        fcu_guard,
    };
    let commit_store = store.clone();
    let commit_head = head.clone();
    let safe_num = safe_res.map(|h| h.number);
    let finalized_num = finalized_res.map(|h| h.number);
    let commit_res = tokio::task::spawn_blocking(move || {
        // Force capture of the entire `guards` struct (disabling Rust 2021+ disjoint field
        // capture) so all fields drop strictly in struct declaration order even if Tokio drops
        // the queued task before it starts.
        let mut guards = guards;
        let head_number = commit_head.number;
        let outcome = commit_store.forkchoice_update_commit_durable_sync(
            &guards.fcu_guard,
            &new_canonical_blocks,
            head_number,
            head_hash,
            commit_head,
            safe_num,
            finalized_num,
            None,
        )?;
        // Durable commit boundary crossed: disarm maintenance restore on an actual head
        // transition (leaving no-op FCUs to restore any queued sweep for the unchanged head).
        if matches!(outcome, ethrex_storage::ForkchoiceCommitOutcome::Committed)
            && let Some(guard) = guards.maintenance_guard.as_mut()
        {
            guard.disarm();
        }
        if let Err(err) = commit_store.forkchoice_update_post_commit_sync(
            &guards.fcu_guard,
            head_number,
            false,
            outcome,
            &mut guards.safe_commit_pause,
        ) {
            error!(
                error = %err,
                head = %head_hash,
                "post-commit forkchoice follow-up failed after durable canonical commit; preserving committed head"
            );
            if matches!(outcome, ethrex_storage::ForkchoiceCommitOutcome::Committed)
                && let Some(guard) = guards.safe_commit_pause.as_mut()
            {
                guard.disarm();
            }
        }
        Ok::<(), ethrex_storage::error::StoreError>(())
    })
    .await
    .map_err(|_| InvalidForkChoice::Syncing)?;
    commit_res?;

    metrics!(
        use ethrex_metrics::blocks::METRICS_BLOCKS;

        METRICS_BLOCKS.set_head_height(head.number);
    );

    // Keep the journal-length gauge current in steady state (it shrinks as
    // finality pruning runs), not just after deep reorgs.
    metrics!(refresh_journal_length_metric(store););

    Ok(head)
}

/// Sets the journal-length gauge on a blocking thread, off the forkchoice path: it reads
/// the journal's first and last keys, two iterator seeks. One refresh runs at a time; an
/// update that commits while one runs is reflected by a later update's refresh.
#[cfg(feature = "metrics")]
fn refresh_journal_length_metric(store: &Store) {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REFRESHING: AtomicBool = AtomicBool::new(false);

    /// Lets the next refresh run once this one ends, even by a panic.
    struct Refreshing;

    impl Drop for Refreshing {
        fn drop(&mut self) {
            REFRESHING.store(false, Ordering::Release);
        }
    }

    if REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    let refreshing = Refreshing;
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let store = store.clone();
    runtime.spawn_blocking(move || {
        let _refreshing = refreshing;
        use ethrex_metrics::reorg::METRICS_REORG;
        let journal_len = match (
            store.lowest_state_history_block_number(),
            store.highest_state_history_block_number(),
        ) {
            (Ok(Some(lo)), Ok(Some(hi))) => hi.saturating_sub(lo).saturating_add(1) as i64,
            _ => 0,
        };
        METRICS_REORG.journal_length.set(journal_len);
    });
}

// Checks that block 1 is prior to block 2 and that if the second is present, the first one is too.
// `missing` names the element `block_1` was looked up as, so an absent block is reported as the
// element the caller actually asked for. Hardcoding one element here mislabels every other call
// site, which sends whoever reads the log looking at the wrong forkchoice field.
fn check_order(
    block_1: &Option<BlockHeader>,
    block_2: &Option<BlockHeader>,
    missing: ForkChoiceElement,
) -> Result<(), InvalidForkChoice> {
    // We don't need to perform the check if the hashes are null
    match (block_1, block_2) {
        (None, Some(_)) => Err(InvalidForkChoice::ElementNotFound(missing)),
        (Some(b1), Some(b2)) => {
            if b1.number > b2.number {
                Err(InvalidForkChoice::Unordered)
            } else {
                Ok(())
            }
        }
        _ => Err(InvalidForkChoice::Syncing),
    }
}

// Find branch of the blockchain connecting a block with the canonical chain. Returns the
// number-hash pairs representing all blocks in that brunch. If genesis is reached and the link
// hasn't been found, an error is returned. `block_is_canonical` says whether the canonical
// chain holds the block, which every caller has already read.
//
// Return values:
// - Err(StoreError): a db-related error happened.
// - Ok(None): The block is not connected to the canonical chain.
// - Ok(Some([])): the block is already canonical.
// - Ok(Some(branch)): the "branch" is a sequence of blocks that connects the ancestor and the
//   descendant.
enum CanonicalLinkOutcome {
    Linked(Vec<(BlockNumber, BlockHash)>),
    MissingAncestor(BlockHash),
    Unlinked,
}

async fn find_link_with_canonical_chain(
    store: &Store,
    block_header: &BlockHeader,
    block_is_canonical: bool,
) -> Result<CanonicalLinkOutcome, StoreError> {
    let mut block_number = block_header.number;
    let mut branch = Vec::new();

    if block_is_canonical {
        return Ok(CanonicalLinkOutcome::Linked(branch));
    }

    let genesis_number = store.get_earliest_block_number().await?;
    let mut header = block_header.clone();

    while block_number > genesis_number {
        block_number -= 1;
        let parent_hash = header.parent_hash;

        // Check that the parent exists.
        let parent_header = match store.get_block_header_by_hash(parent_hash) {
            Ok(Some(header)) => header,
            Ok(None) => return Ok(CanonicalLinkOutcome::MissingAncestor(parent_hash)),
            Err(error) => return Err(error),
        };

        if is_canonical(store, block_number, parent_hash)? {
            return Ok(CanonicalLinkOutcome::Linked(branch));
        } else {
            branch.push((block_number, parent_hash));
        }

        header = parent_header;
    }

    Ok(CanonicalLinkOutcome::Unlinked)
}

// ===========================================================================
// Deep-reorg apply path.
// ===========================================================================

/// Entry point for engine-API fork-choice updates; handles both shallow and deep reorgs.
///
/// ## Deep-reorg apply flow
///
/// 1. **Operator / CL submits FCU.** `apply_fork_choice_with_deep_reorg` is the
///    single entry point. It first attempts a normal (shallow) `apply_fork_choice`.
/// 2. **`StateNotReachable` triggers the deep path.** If the pivot block's state was
///    flushed past the layer-cache edge `D`, `apply_fork_choice` returns
///    `StateNotReachable` and `reorg_apply_deep` takes over.
/// 3. **`ReorgGuard` flag set; concurrent FCUs short-circuit to `SYNCING`.**
///    `blockchain.enter_reorg()` sets the in-progress flag for the lifetime of this
///    call. Any concurrent FCU sees the flag and returns `InvalidForkChoice::Syncing`
///    immediately, preventing a second reorg from racing the first.
/// 4. **`install_overlay_for_reorg` builds the overlay and swaps the cache.**
///    Journal entries `[T, D]` (inclusive, where `T = pivot+1`) are replayed in
///    descending order to produce an `Overlay` that exposes the virtual state at
///    `pivot`. The layer cache is atomically replaced with a fresh empty cache
///    carrying the overlay. Reads now cascade: layer cache -> overlay -> disk.
/// 5. **Side-chain blocks `[T .. new_head]` are executed via the normal path.**
///    `Blockchain::add_block` is called for each block in ascending order. Reads
///    hit the layer cache (new-chain diffs) then the overlay (pivot baseline) then
///    disk (unchanged old-chain state).
/// 6. **First commit folds the overlay atomically.**
///    The first new-chain block that triggers a layer commit (via the reconciliation
///    path in `commit_to_disk`) writes the overlay entries plus the new layer together
///    in a single RocksDB write batch, then clears the overlay.
/// 7. **`AbortReorgGuard` resets cache on any failure.**
///    An `AbortReorgGuard` is armed immediately after overlay install. On any error
///    (side-chain execution failure, missing block body, fork-choice update error,
///    or panic via unwinding) the guard calls `Store::abort_reorg`, discarding the
///    overlay and any partial new-chain layers so the next FCU starts clean.
///
/// For shallow reorgs and no-op cases the call falls through to `apply_fork_choice`
/// and behaves identically.
///
/// The reorg depth ceiling is physical (layer-cache retention plus journal reach); see
/// [`compute_reorg_ceiling`]. The operator can further restrict depth via
/// `--max-reorg-depth` (`BlockchainOptions::max_reorg_depth`).
pub async fn apply_fork_choice_with_deep_reorg(
    blockchain: &Blockchain,
    head_hash: H256,
    safe_hash: H256,
    finalized_hash: H256,
) -> Result<BlockHeader, InvalidForkChoice> {
    apply_fork_choice_with_deep_reorg_given_head(
        blockchain,
        head_hash,
        None,
        safe_hash,
        finalized_hash,
    )
    .await
}

/// [`apply_fork_choice_with_deep_reorg`] for a caller that has read the header of
/// `head_hash` already, `head`, so it is not read again.
pub async fn apply_fork_choice_with_deep_reorg_given_head(
    blockchain: &Blockchain,
    head_hash: H256,
    head: Option<BlockHeader>,
    safe_hash: H256,
    finalized_hash: H256,
) -> Result<BlockHeader, InvalidForkChoice> {
    // Short-circuit when a previous deep-reorg apply is still in flight. The CL
    // retries on SYNCING; once the in-progress reorg completes, the next FCU
    // is processed normally.
    if blockchain.is_reorg_in_progress() {
        return Err(InvalidForkChoice::Syncing);
    }

    let store = blockchain.store();
    let max_reorg_depth = blockchain.options.max_reorg_depth;
    match apply_fork_choice_with_hook(
        store,
        head_hash,
        head.filter(|head| head.hash() == head_hash),
        safe_hash,
        finalized_hash,
        max_reorg_depth,
        Some(blockchain),
    )
    .await
    {
        Ok(header) => Ok(header),
        Err(InvalidForkChoice::StateNotReachable) => {
            info!(%head_hash, "head state not reachable from disk; attempting deep-reorg apply");
            reorg_apply_deep(blockchain, head_hash, safe_hash, finalized_hash).await
        }
        Err(e) => Err(e),
    }
}

/// Drives the deep-reorg apply pass:
///
/// 1. Walk back through `HEADERS` to find the pivot ; the deepest block on
///    the OLD canonical chain that is also an ancestor of the new head.
/// 2. Look up the cache edge `D` from `STATE_HISTORY` (the highest journal
///    entry's block number).
/// 3. Build the OLD canonical chain's hash chain in `[pivot+1, D]` so the
///    overlay constructor can verify each journal entry's `block_hash`.
/// 4. Install the overlay; layer cache is reset and reads cascade through it.
/// 5. Execute the side-chain blocks `[pivot+1 .. head]` (inclusive of head)
///    in chain order via `Blockchain::add_block`. The first such block's
///    commit triggers the reconciliation that folds overlay +
///    layer_T into a single atomic disk write.
/// 6. Update `CANONICAL_BLOCK_HASHES` via `forkchoice_update`.
#[tracing::instrument(level = "info", skip_all, fields(namespace = "deep_reorg"))]
async fn reorg_apply_deep(
    blockchain: &Blockchain,
    head_hash: H256,
    safe_hash: H256,
    finalized_hash: H256,
) -> Result<BlockHeader, InvalidForkChoice> {
    // Atomically claim the reorg slot. If another FCU is already mid-apply, the
    // test-and-set fails and we short-circuit to SYNCING rather than racing on
    // the shared overlay/layer cache. The guard clears the flag on every exit
    // path (success, error, panic via unwinding). The pre-check in
    // `apply_fork_choice_with_deep_reorg` is only a cheap fast-path; this is the
    // authoritative gate.
    let Some(reorg_guard) = blockchain.enter_reorg() else {
        return Err(InvalidForkChoice::Syncing);
    };

    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.deep_reorg_attempts_total.inc();
    );

    let store = blockchain.store();

    let finalized_res = if !finalized_hash.is_zero() {
        store.get_block_header_by_hash(finalized_hash)?
    } else {
        None
    };
    let safe_res = if !safe_hash.is_zero() {
        store.get_block_header_by_hash(safe_hash)?
    } else {
        None
    };
    let head_res = store.get_block_header_by_hash(head_hash)?;
    if !safe_hash.is_zero() {
        check_order(&safe_res, &head_res, ForkChoiceElement::Safe)?;
    }
    if !finalized_hash.is_zero() && !safe_hash.is_zero() {
        check_order(&finalized_res, &safe_res, ForkChoiceElement::Finalized)?;
    }
    let Some(head) = head_res else {
        return Err(InvalidForkChoice::Syncing);
    };

    // Hold an owned `Store::lock_fcu_owned` across canonical-chain inspection, reorg-depth / safe /
    // finalized re-validation, overlay install, replay, and the cancellation-safe commit task so
    // no concurrent FCU can mutate canonical hashes underneath.
    let fcu_guard = store.lock_fcu_owned().await;

    let latest = store.get_latest_block_number()?;
    let head_is_canonical = is_canonical(store, head.number, head_hash)?;

    // Branch is head's non-canonical ancestors, in descending order. The
    // deepest entry's `(number-1)` is the pivot. Head itself is NOT in the
    // branch and must be appended to the replay list below.
    let new_canonical_blocks =
        match find_link_with_canonical_chain(store, &head, head_is_canonical).await? {
            CanonicalLinkOutcome::Linked(branch) => branch,
            CanonicalLinkOutcome::MissingAncestor(missing_hash) => {
                return Err(InvalidForkChoice::MissingOrCorruptBody(missing_hash));
            }
            CanonicalLinkOutcome::Unlinked => {
                return Err(InvalidForkChoice::UnlinkedHead);
            }
        };

    let pivot_number = match new_canonical_blocks.last() {
        Some((n, _)) => n.saturating_sub(1),
        // Case 1 (head already canonical): the fix is unwinding the blocks ABOVE
        // head, so the pivot is head itself — the overlay range [head+1, edge]
        // captures `serves_root = head.state_root`, making head's state readable
        // again. Using head - 1 here would serve head's PARENT root while head is
        // never re-executed, leaving head's state unreachable forever.
        None if head_is_canonical => head.number,
        // Case 2 (parent canonical, head not): serve the parent's root and replay head.
        None => head.number.saturating_sub(1),
    };

    // Re-check reorg depth and finalized/safe membership against the locked canonical chain in
    // case a concurrent FCU advanced canonical head between the shallow check and `lock_fcu`.
    let reorg_depth = latest.saturating_sub(pivot_number);
    if reorg_depth > 0 {
        let ceiling =
            compute_reorg_ceiling(store, latest, blockchain.options.max_reorg_depth).await?;
        if reorg_depth > ceiling {
            return Err(InvalidForkChoice::TooDeepReorg {
                reorg_depth,
                limit: ceiling,
            });
        }
    }
    if let Some(ref finalized) = finalized_res
        && !((is_canonical(store, finalized.number, finalized_hash)?
            && finalized.number <= pivot_number)
            || (finalized.number == head.number && finalized_hash == head_hash)
            || new_canonical_blocks.contains(&(finalized.number, finalized_hash)))
    {
        return Err(InvalidForkChoice::Disconnected(
            ForkChoiceElement::Head,
            ForkChoiceElement::Finalized,
        ));
    }
    if let Some(ref safe) = safe_res
        && !((is_canonical(store, safe.number, safe_hash)? && safe.number <= pivot_number)
            || (safe.number == head.number && safe_hash == head_hash)
            || new_canonical_blocks.contains(&(safe.number, safe_hash)))
    {
        return Err(InvalidForkChoice::Disconnected(
            ForkChoiceElement::Head,
            ForkChoiceElement::Safe,
        ));
    }

    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.reorg_depth_hist.observe(reorg_depth as f64);
    );

    // Pause ALL background trie commits (both safe-commit and depth-gated FullSync commits)
    // while checking pivot pinnability and replaying so an earlier commit cannot prune the pivot
    // underneath direct suffix replay.
    let safe_commit_pause = store.pause_safe_commit_root()?;

    // Check whether the canonical pivot itself is already validated and pinnable (e.g. a
    // stashed `ACCEPTED` block or unvalidated suffix whose parent/pivot is already in memory
    // or on disk above the journal edge). In that case we can replay only the unvalidated
    // suffix directly without installing a deep-reorg overlay or requiring flat-KV generation
    // completion / journal entries.
    // On an already-canonical deep rewind (`head_is_canonical == true`), still drain the persist
    // worker under the same bounded barrier before installing an overlay so the Tokio worker
    // never blocks indefinitely on a backed-up persist queue.
    let direct_suffix_plan = if !head_is_canonical {
        plan_direct_suffix_replay_async(
            store,
            pivot_number,
            head_hash,
            head.clone(),
            new_canonical_blocks.clone(),
        )
        .await?
    } else {
        wait_for_persist_barrier_async(store).await?;
        None
    };

    let mut direct_replay_succeeded = false;
    if let Some(replay_iter) = direct_suffix_plan {
        if !replay_iter.is_empty() {
            let handle = tokio::runtime::Handle::current();
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .name("deep-reorg-replay".to_string())
                    .stack_size(DEEP_REORG_REPLAY_STACK_SIZE)
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter)
                    })
                    .map_err(|e| {
                        error!(error = %e, "deep-reorg: failed to spawn replay thread");
                        InvalidForkChoice::Syncing
                    })?
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })?;
        }
        // Drain the persist worker and verify the replayed head and branch actually landed in
        // `trie_cache` and remain reachable (not detached by an earlier commit). If detached,
        // fall through to the journal/overlay path below.
        direct_replay_succeeded = verify_branch_validated_and_pinnable_async(
            store,
            head_hash,
            head.clone(),
            false,
            new_canonical_blocks.clone(),
            true,
        )
        .await?;
    }

    let (reorg_guard, fcu_guard, safe_commit_pause, abort_guard, reorg_marker) =
        if direct_replay_succeeded {
            (reorg_guard, fcu_guard, safe_commit_pause, None, None)
        } else {
            // Defer journal-backed deep reorgs while the flat-KV generator is still running.
            // `commit_to_disk` skips journaling flat-KV leaves past the generator frontier, so
            // journal entries written during (re)generation are missing those pre-images and the
            // overlay would serve stale flat-KV values. Until generation completes we return SYNCING
            // and the CL retries once it finishes.
            if !store.flatkeyvalue_fully_generated()? {
                info!(%head_hash, "deferring deep-reorg apply: flat-KV generation still in progress");
                return Err(InvalidForkChoice::Syncing);
            }

            // Overlay range is `[pivot+1, edge]` where `edge` is the highest committed
            // block (= highest journal entry).
            let edge = store
                .highest_state_history_block_number()?
                .ok_or(InvalidForkChoice::StateNotReachable)?;
            let to_block = pivot_number.saturating_add(1);
            if edge < to_block {
                // The overlay range [pivot+1, edge] is empty: no committed block sits above the
                // pivot, so no overlay can make the head's state readable again. We only reach here
                // after the shallow path already failed with an unreachable head state, so that
                // state is genuinely absent locally — never committed, and its in-memory layers
                // dropped — rather than merely shadowed by newer commits. Nothing local recovers
                // it, so report it and let the caller sync.
                warn!(
                    edge,
                    to_block, "deep-reorg path entered but pivot is above cache edge"
                );
                return Err(InvalidForkChoice::StateNotReachable);
            }

            // Pre-build the OLD canonical chain's hash lookup for journal verification.
            // This must reflect the chain BEFORE we update CANONICAL_BLOCK_HASHES below.
            let mut canonical_hashes: HashMap<BlockNumber, H256> = HashMap::new();
            for n in to_block..=edge {
                if let Some(hash) = store.get_canonical_block_hash_sync(n)? {
                    canonical_hashes.insert(n, hash);
                }
            }

            // Install the overlay directly inside a non-cancellable `spawn_blocking` task owning
            // `reorg_guard`, `fcu_guard`, and `safe_commit_pause` so neither future cancellation
            // nor Tokio runtime shutdown can drop locks mid-install. If the caller has already
            // cancelled when the blocking install returns `Ok(true)`, sending `InstalledOverlayGuards`
            // fails immediately and drops its fields in declaration order (`abort_guard` FIRST —
            // restoring the pre-install canonical trie cache — then `safe_commit_pause`,
            // `fcu_guard`, and `reorg_guard` LAST).
            struct InstalledOverlayGuards {
                abort_guard: AbortReorgGuard,
                safe_commit_pause: ethrex_storage::SafeCommitPauseGuard,
                fcu_guard: tokio::sync::OwnedMutexGuard<()>,
                reorg_guard: crate::ReorgGuard,
            }
            let install_store = store.clone();
            let install_cache = blockchain.flat_state_cache().clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let reorg_guard = reorg_guard;
                let fcu_guard = fcu_guard;
                let safe_commit_pause = safe_commit_pause;
                let outcome = match install_store.install_overlay_for_reorg_owned(
                    edge,
                    to_block,
                    canonical_hashes,
                    FCU_PIN_WAIT_BUDGET,
                ) {
                    Ok(true) => {
                        // The overlay rewinds the state below the flat state cache to the branch
                        // point, which can sit deeper than the cache can unwind: start it over.
                        install_cache.clear();
                        let abort_guard = AbortReorgGuard::new(install_store, install_cache);
                        Ok(InstalledOverlayGuards {
                            abort_guard,
                            safe_commit_pause,
                            fcu_guard,
                            reorg_guard,
                        })
                    }
                    Ok(false) => Err(InvalidForkChoice::Syncing),
                    Err(e) => {
                        error!(error = %e, "deep-reorg: overlay install failed");
                        Err(InvalidForkChoice::StateNotReachable)
                    }
                };
                // If the receiver was already dropped (caller cancelled / runtime shutting down),
                // `outcome` drops synchronously here with `abort_guard` FIRST.
                let _ = tx.send(outcome);
            });
            let install_res = rx.await.map_err(|_| InvalidForkChoice::Syncing)?;
            let InstalledOverlayGuards {
                reorg_guard,
                fcu_guard,
                safe_commit_pause,
                abort_guard,
            } = install_res?;

            // Emit overlay size metrics (O(N) over entries, but only once at install time).
            metrics!(
                use ethrex_metrics::reorg::METRICS_REORG;
                let (ov_entries, ov_bytes) = store.reorg_overlay_size_hint().unwrap_or((0, 0));
                METRICS_REORG.overlay_entries.set(ov_entries as i64);
                METRICS_REORG.overlay_bytes.set(ov_bytes as i64);
            );

            // Execute side-chain blocks in chain order (oldest first), including head.
            // `find_link_with_canonical_chain` returns the branch in descending order
            // and EXCLUDES head; we reverse the branch and append head so reorg replay
            // covers `[pivot+1 .. head]`.
            //
            // Skip the replay entirely only when head is already canonical (case 1
            // above). For case 2 (parent canonical, head not), branch is empty but we
            // still need to replay head.
            let replay_iter: Vec<(BlockNumber, H256)> = if head_is_canonical {
                Vec::new()
            } else {
                new_canonical_blocks
                    .iter()
                    .rev()
                    .copied()
                    .chain(std::iter::once((head.number, head_hash)))
                    .collect()
            };

            // The new chain becomes canonical while the state on disk is still the old
            // chain's block `edge`, until the first new-chain layer commits (the
            // reconciliation). The marker, written with the forkchoice update, lets a restart
            // in between rebuild the pivot's state (see `ethrex_storage::reorg_marker`).
            let marker = match (
                store.get_state_history_block_hash(edge)?,
                store.get_canonical_block_hash_sync(pivot_number)?,
            ) {
                (Some(old_tip_hash), Some(pivot_hash)) => DeepReorgMarker {
                    old_tip_number: edge,
                    old_tip_hash,
                    pivot_number,
                    pivot_hash,
                },
                _ => {
                    error!(
                        edge,
                        pivot_number, "deep-reorg: old tip or pivot hash missing"
                    );
                    drop(abort_guard);
                    return Err(InvalidForkChoice::StateNotReachable);
                }
            };

            if !replay_iter.is_empty() {
                let handle = tokio::runtime::Handle::current();
                if let Err(err) = std::thread::scope(|scope| {
                    std::thread::Builder::new()
                        .name("deep-reorg-replay".to_string())
                        .stack_size(DEEP_REORG_REPLAY_STACK_SIZE)
                        .spawn_scoped(scope, move || {
                            run_reorg_replay(&handle, blockchain, store, replay_iter)
                        })
                        .map_err(|e| {
                            error!(error = %e, "deep-reorg: failed to spawn replay thread");
                            InvalidForkChoice::Syncing
                        })?
                        .join()
                        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
                }) {
                    // Explicitly roll back the overlay BEFORE releasing `safe_commit_pause`,
                    // `fcu_guard`, and `reorg_guard`.
                    drop(abort_guard);
                    return Err(err);
                }
            }

            (
                reorg_guard,
                fcu_guard,
                safe_commit_pause,
                Some(abort_guard),
                Some(marker),
            )
        };

    // Run durable canonical commit, guard disarmament at the durable commit boundary,
    // reconciliation arming, and safe-commit resume inside a single non-cancellable
    // `spawn_blocking` task owning all guards inside a single struct whose field declaration order
    // guarantees `abort_guard` and `maintenance_guard` ALWAYS drop BEFORE `safe_commit_pause`,
    // `fcu_guard`, and `reorg_guard` — even if Tokio drops a queued task before it starts running.
    struct ReorgCommitGuards {
        abort_guard: Option<AbortReorgGuard>,
        maintenance_guard: crate::FcuMaintenanceRestoreGuard,
        safe_commit_pause: Option<ethrex_storage::SafeCommitPauseGuard>,
        fcu_guard: tokio::sync::OwnedMutexGuard<()>,
        _reorg_guard: crate::ReorgGuard,
    }
    let maintenance_guard = blockchain.invalidate_fcu_pool_maintenance_with_restore_guard();
    let guards = ReorgCommitGuards {
        abort_guard,
        maintenance_guard,
        safe_commit_pause: Some(safe_commit_pause),
        fcu_guard,
        _reorg_guard: reorg_guard,
    };
    let commit_store = store.clone();
    let commit_head = head.clone();
    let safe_num = safe_res.map(|h| h.number);
    let finalized_num = finalized_res.map(|h| h.number);
    let has_reorg_marker = reorg_marker.is_some();
    let commit_res = tokio::task::spawn_blocking(move || {
        // Force capture of the entire `guards` struct (disabling Rust 2021+ disjoint field
        // capture) so all fields drop strictly in struct declaration order even if Tokio drops
        // the queued task before it starts.
        let mut guards = guards;
        let head_number = commit_head.number;
        let outcome = commit_store.forkchoice_update_commit_durable_sync(
            &guards.fcu_guard,
            &new_canonical_blocks,
            head_number,
            head_hash,
            commit_head,
            safe_num,
            finalized_num,
            reorg_marker.as_ref(),
        )?;
        // Durable commit boundary crossed: disarm `abort_guard` IMMEDIATELY so no post-commit
        // failure (reconciliation arming or safe-root refresh) can discard the already-committed
        // canonical overlay/layers.
        if let Some(guard) = guards.abort_guard.as_mut() {
            guard.disarm();
        }
        if matches!(outcome, ethrex_storage::ForkchoiceCommitOutcome::Committed) {
            guards.maintenance_guard.disarm();
        }
        if let Err(err) = commit_store.forkchoice_update_post_commit_sync(
            &guards.fcu_guard,
            head_number,
            has_reorg_marker,
            outcome,
            &mut guards.safe_commit_pause,
        ) {
            error!(
                error = %err,
                head = %head_hash,
                "post-commit deep-reorg follow-up failed after durable canonical commit; preserving committed head"
            );
            if matches!(outcome, ethrex_storage::ForkchoiceCommitOutcome::Committed)
                && let Some(guard) = guards.safe_commit_pause.as_mut()
            {
                guard.disarm();
            }
        }
        Ok::<(), ethrex_storage::error::StoreError>(())
    })
    .await
    .map_err(|_| InvalidForkChoice::Syncing)?;
    commit_res?;

    metrics!(
        use ethrex_metrics::blocks::METRICS_BLOCKS;
        METRICS_BLOCKS.set_head_height(head.number);
    );
    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.deep_reorg_success_total.inc();
        // Overlay has been folded into disk by reconciliation; reset gauges.
        METRICS_REORG.overlay_entries.set(0);
        METRICS_REORG.overlay_bytes.set(0);
        // Emit updated journal length (O(1) via first_key / last_key).
        let journal_len = match (
            store.lowest_state_history_block_number(),
            store.highest_state_history_block_number(),
        ) {
            (Ok(Some(lo)), Ok(Some(hi))) => hi.saturating_sub(lo).saturating_add(1) as i64,
            _ => 0,
        };
        METRICS_REORG.journal_length.set(journal_len);
    );

    info!(
        head_number = head.number,
        pivot_number,
        side_chain_len = head.number.saturating_sub(pivot_number),
        "deep-reorg apply succeeded"
    );

    Ok(head)
}

/// Maximum wall-clock time fork-choice waits on pending trie roots or the persist worker barrier
/// before reporting `StateNotReachable`. Keeps FCU probes off async workers and bounded.
const FCU_PIN_WAIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

async fn verify_branch_validated_and_pinnable_async(
    store: &Store,
    head_hash: H256,
    head: BlockHeader,
    head_is_canonical: bool,
    new_canonical_blocks: Vec<(BlockNumber, H256)>,
    run_persist_barrier: bool,
) -> Result<bool, InvalidForkChoice> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || -> Result<bool, InvalidForkChoice> {
        let deadline = std::time::Instant::now() + FCU_PIN_WAIT_BUDGET;
        let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
        if run_persist_barrier {
            let rem = remaining();
            if rem.is_zero() || !store.wait_for_persist_barrier_timeout(rem)? {
                return Err(InvalidForkChoice::Syncing);
            }
        }
        let parent_root_for = |hdr: &BlockHeader| -> Result<Option<H256>, InvalidForkChoice> {
            if hdr.number == 0 {
                return Ok(None);
            }
            Ok(store
                .get_block_header_by_hash(hdr.parent_hash)?
                .map(|p| p.state_root))
        };
        let rem = remaining();
        if rem.is_zero() {
            return Ok(false);
        }
        let head_parent_root = parent_root_for(&head)?;
        if !store.is_block_validated_and_pinnable_for_transition(
            head_hash,
            head.number,
            head_parent_root,
            head.state_root,
            Some(rem),
        )? {
            return Ok(false);
        }
        if !head_is_canonical {
            for &(num, hash) in &new_canonical_blocks {
                if hash == head_hash {
                    continue;
                }
                let Some(header) = store.get_block_header_by_hash(hash)? else {
                    error!(
                        block_hash = %hash,
                        block_number = num,
                        "Branch block not found although it was just retrieved from the DB"
                    );
                    return Err(InvalidForkChoice::MissingOrCorruptBody(hash));
                };
                let rem = remaining();
                if rem.is_zero() {
                    return Ok(false);
                }
                let parent_root = parent_root_for(&header)?;
                if !store.is_block_validated_and_pinnable_for_transition(
                    hash,
                    header.number,
                    parent_root,
                    header.state_root,
                    Some(rem),
                )? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    })
    .await
    .map_err(|_| InvalidForkChoice::Syncing)?
}

async fn plan_direct_suffix_replay_async(
    store: &Store,
    pivot_number: BlockNumber,
    head_hash: H256,
    head: BlockHeader,
    new_canonical_blocks: Vec<(BlockNumber, H256)>,
) -> Result<Option<Vec<(BlockNumber, H256)>>, InvalidForkChoice> {
    let store = store.clone();
    tokio::task::spawn_blocking(
        move || -> Result<Option<Vec<(BlockNumber, H256)>>, InvalidForkChoice> {
            let deadline = std::time::Instant::now() + FCU_PIN_WAIT_BUDGET;
            let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
            if !store.wait_for_persist_barrier_timeout(remaining())? {
                return Err(InvalidForkChoice::Syncing);
            }
            let Some(pivot_hash) = store.get_canonical_block_hash_sync(pivot_number)? else {
                return Ok(None);
            };
            let Some(pivot_header) = store.get_block_header_by_hash(pivot_hash)? else {
                return Ok(None);
            };
            let rem = remaining();
            if rem.is_zero()
                || !store.is_block_validated_and_pinnable_for_transition(
                    pivot_hash,
                    pivot_header.number,
                    None,
                    pivot_header.state_root,
                    Some(rem),
                )?
            {
                return Ok(None);
            }
            // Build the candidate side-chain oldest-first, then skip any prefix that is already
            // validated, pinnable, and backed by a matching transition layer so we execute only the
            // unvalidated/divergent suffix.
            let full_branch: Vec<(BlockNumber, H256)> = new_canonical_blocks
                .iter()
                .rev()
                .copied()
                .chain(std::iter::once((head.number, head_hash)))
                .collect();
            let mut first_unvalidated = 0usize;
            let mut prev_state_root = pivot_header.state_root;
            for (idx, &(_num, hash)) in full_branch.iter().enumerate() {
                let header_opt = if hash == head_hash {
                    Some(head.clone())
                } else {
                    store.get_block_header_by_hash(hash)?
                };
                let rem = remaining();
                let is_ready = match header_opt {
                    Some(ref hdr) if !rem.is_zero() => store
                        .is_block_validated_and_pinnable_for_transition(
                            hash,
                            hdr.number,
                            Some(prev_state_root),
                            hdr.state_root,
                            Some(rem),
                        )?,
                    _ => false,
                };
                if is_ready {
                    if let Some(hdr) = header_opt {
                        prev_state_root = hdr.state_root;
                    }
                    first_unvalidated = idx + 1;
                } else {
                    break;
                }
            }
            Ok(Some(full_branch[first_unvalidated..].to_vec()))
        },
    )
    .await
    .map_err(|_| InvalidForkChoice::Syncing)?
}

async fn wait_for_persist_barrier_async(store: &Store) -> Result<(), InvalidForkChoice> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        if !store.wait_for_persist_barrier_timeout(FCU_PIN_WAIT_BUDGET)? {
            return Err(InvalidForkChoice::Syncing);
        }
        Ok(())
    })
    .await
    .map_err(|_| InvalidForkChoice::Syncing)?
}

/// Stack size for the dedicated deep-reorg replay thread. Block execution (EVM +
/// recursive trie merkleization) recurses deeply, and tokio worker threads have
/// small stacks — a long side-chain replay executed inline overflows the worker
/// stack (marginal and layout-dependent in debug builds).
const DEEP_REORG_REPLAY_STACK_SIZE: usize = 16 * 1024 * 1024;

/// Executes the side-chain replay loop for [`reorg_apply_deep`] on the calling
/// (dedicated, large-stack) thread. The loop body is synchronous except for the
/// per-block fetch, which is driven via `handle.block_on` — legal here because
/// this runs outside the async runtime's worker threads.
fn run_reorg_replay(
    handle: &tokio::runtime::Handle,
    blockchain: &Blockchain,
    store: &Store,
    replay_iter: Vec<(BlockNumber, H256)>,
) -> Result<(), InvalidForkChoice> {
    #[cfg(feature = "metrics")]
    let mut first_block = true;
    for (number, block_hash) in replay_iter {
        // Read header and body separately so a missing or RLP-corrupted stored body routes to
        // `MissingOrCorruptBody(block_hash)` for targeted peer refetch while other DB I/O errors
        // still propagate as `InvalidForkChoice::StoreError`.
        let Some(header) = store.get_block_header_by_hash(block_hash)? else {
            warn!(%number, %block_hash, "deep-reorg: side-chain block header missing; requesting header+body refetch");
            return Err(InvalidForkChoice::MissingOrCorruptBody(block_hash));
        };
        let body = match handle.block_on(store.get_block_body_by_hash(block_hash)) {
            Ok(Some(body)) => body,
            Ok(None) => {
                warn!(%number, %block_hash, "deep-reorg: side-chain block body missing; requesting body refetch");
                return Err(InvalidForkChoice::MissingOrCorruptBody(block_hash));
            }
            Err(ethrex_storage::error::StoreError::RLPDecode(e)) => {
                warn!(%number, %block_hash, error = %e, "deep-reorg: stored side-chain block body RLP corrupt; requesting body refetch");
                return Err(InvalidForkChoice::MissingOrCorruptBody(block_hash));
            }
            Err(err) => return Err(err.into()),
        };
        let mut block = ethrex_common::types::Block::new(header, body);
        // Normalize legacy stored bodies that omit an empty withdrawals list when the header
        // commits to the empty withdrawals trie root.
        crate::normalize_legacy_withdrawals(&mut block);
        let parent_hash = block.header.parent_hash;
        // Verify locally retrieved body commitments against the header before execution. A
        // mismatch here reflects a missing/corrupted local body retrieval rather than a newly
        // received invalid Engine payload, so carry the failing block hash into body refetch.
        if let Err(e) = ethrex_common::types::validate_block_body(
            &block.header,
            &block.body,
            &ethrex_crypto::NativeCrypto,
        ) {
            warn!(%number, %block_hash, error = %e, "deep-reorg: stored side-chain block body disagrees with header; requesting body refetch");
            return Err(InvalidForkChoice::MissingOrCorruptBody(block_hash));
        }
        // The first add_block triggers the reconciliation that folds the
        // overlay into the first new-chain disk commit. Time just the add_block
        // window so the histogram isolates the reconcile path (overlay-fold +
        // commit) rather than the bulk side-chain replay.
        #[cfg(feature = "metrics")]
        let reconcile_start = first_block.then(std::time::Instant::now);
        if let Err(e) = blockchain.add_block(block) {
            error!(%number, %block_hash, error = %e, "deep-reorg: side-chain block execution failed");
            // `parent_hash` is the last block we replayed successfully (or the
            // pivot for the first iteration), i.e. the deepest still-valid head
            // on the new chain ; the correct `latestValidHash` for an INVALID
            // response.
            return Err(map_chain_error_for_fcu(e, parent_hash));
        }
        #[cfg(feature = "metrics")]
        if let Some(start) = reconcile_start {
            first_block = false;
            metrics!(
                use ethrex_metrics::reorg::METRICS_REORG;
                METRICS_REORG
                    .reconcile_duration_hist
                    .observe(start.elapsed().as_secs_f64());
            );
        }
    }
    Ok(())
}

/// RAII guard that calls [`Store::abort_reorg`] on drop, resetting the layer
/// cache to a fresh empty state, unless [`disarm`](Self::disarm) is called
/// first.
///
/// Armed by [`reorg_apply_deep`] immediately after `install_overlay_for_reorg`
/// succeeds, so any subsequent failure (side-chain execution error, missing
/// block body, fork-choice update error, panic via unwinding) leaves the
/// store recoverable for the next FCU.
struct AbortReorgGuard {
    store: Store,
    /// Its flat state cache followed the replayed branch, which the abort drops.
    flat_state_cache: std::sync::Arc<crate::flat_state_cache::FlatStateCache>,
    armed: bool,
}

impl AbortReorgGuard {
    fn new(
        store: Store,
        flat_state_cache: std::sync::Arc<crate::flat_state_cache::FlatStateCache>,
    ) -> Self {
        Self {
            store,
            flat_state_cache,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AbortReorgGuard {
    fn drop(&mut self) {
        if self.armed {
            metrics!(
                use ethrex_metrics::reorg::METRICS_REORG;
                METRICS_REORG.deep_reorg_aborts_total.inc();
                METRICS_REORG.overlay_entries.set(0);
                METRICS_REORG.overlay_bytes.set(0);
            );
            if let Err(e) = self.store.abort_reorg() {
                error!(error = %e, "AbortReorgGuard: abort_reorg failed during cleanup");
            }
            self.flat_state_cache.clear();
        }
    }
}

/// Maps a [`ChainError`] from a side-chain block execution to the closest
/// [`InvalidForkChoice`] variant.
///
/// A block that fails validation or execution is genuinely invalid, so we emit
/// `InvalidAncestor(last_valid_hash)` ; the engine API then responds `INVALID`
/// with a `latestValidHash`, telling the CL to abandon this branch. Collapsing
/// these to `StateNotReachable` (which responds `SYNCING`) would hide the
/// verdict and let the CL retry the same invalid branch indefinitely.
///
/// Infrastructure errors (missing parent block/state, DB/trie/RLP faults) are
/// NOT a statement about block validity ; they stay `StateNotReachable` so the
/// FCU is retried rather than the branch wrongly rejected. `EvmError` is treated
/// as infrastructure here: genuine transaction-level EVM faults are already
/// reclassified into `ChainError::InvalidBlock` by `From<EvmError>`, so a bare
/// `EvmError` at this layer is a state/db problem, not an invalid block.
///
/// `last_valid_hash` is the failing block's parent ; the deepest block on the
/// new chain that replayed successfully.
fn map_chain_error_for_fcu(err: ChainError, last_valid_hash: H256) -> InvalidForkChoice {
    match err {
        ChainError::InvalidBlock(_) | ChainError::InvalidTransaction(_) => {
            InvalidForkChoice::InvalidAncestor(last_valid_hash)
        }
        ChainError::ParentNotFound
        | ChainError::ParentStateNotFound
        | ChainError::StoreError(_)
        | ChainError::TrieError(_)
        | ChainError::RLPDecodeError(_)
        | ChainError::EvmError(_)
        | ChainError::WitnessGeneration(_)
        | ChainError::Custom(_)
        | ChainError::UnknownPayload => InvalidForkChoice::StateNotReachable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(number: u64) -> BlockHeader {
        BlockHeader {
            number,
            ..Default::default()
        }
    }

    #[test]
    fn missing_element_is_reported_as_the_element_looked_up() {
        let present = Some(header(10));

        let err = check_order(&None, &present, ForkChoiceElement::Safe).unwrap_err();
        assert!(matches!(
            err,
            InvalidForkChoice::ElementNotFound(ForkChoiceElement::Safe)
        ));

        let err = check_order(&None, &present, ForkChoiceElement::Finalized).unwrap_err();
        assert!(matches!(
            err,
            InvalidForkChoice::ElementNotFound(ForkChoiceElement::Finalized)
        ));
    }

    #[test]
    fn known_blocks_in_the_wrong_order_are_unordered_not_missing() {
        let err = check_order(
            &Some(header(20)),
            &Some(header(10)),
            ForkChoiceElement::Safe,
        )
        .unwrap_err();
        assert!(matches!(err, InvalidForkChoice::Unordered));
    }

    #[test]
    fn known_blocks_in_order_pass() {
        for (lower, upper) in [(10, 20), (10, 10)] {
            assert!(
                check_order(
                    &Some(header(lower)),
                    &Some(header(upper)),
                    ForkChoiceElement::Safe,
                )
                .is_ok()
            );
        }
    }
}
