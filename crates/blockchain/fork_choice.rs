use ethrex_common::{
    H256,
    types::{BlockHash, BlockHeader, BlockNumber},
};
use ethrex_metrics::metrics;
use ethrex_storage::{
    Store, error::StoreError, reorg_marker::DeepReorgMarker, store::InstallOverlayError,
};
use ethrex_vm::EvmError;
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
        false,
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
    require_extendable_link: bool,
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
    // mempool-maintenance invalidation, and DB commit under `Store::lock_fcu` so a
    // concurrent FCU cannot reorg canonical state between validation and commit.
    let fcu_guard = store.lock_fcu().await;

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
        let Some(new_canonical_blocks) =
            find_link_with_canonical_chain(store, &head, head_is_canonical).await?
        else {
            return Err(InvalidForkChoice::UnlinkedHead);
        };
        (head_is_canonical, new_canonical_blocks)
    };

    let link_block_hash = match new_canonical_blocks.last() {
        Some((_, hash)) => *hash,
        None => head_hash,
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

    // Without a safe block, an unknown finalized hash is not dropped: it is answered like a
    // known finalized block off the head's chain, at the same point (`-38002`, paris.md,
    // engine_forkchoiceUpdatedV1). A head whose ancestry is missing or cannot link has
    // already been answered above. (With a safe block, `check_order` answered it.)
    if !finalized_hash.is_zero() && safe_hash.is_zero() && finalized_res.is_none() {
        return Err(InvalidForkChoice::ElementNotFound(
            ForkChoiceElement::Finalized,
        ));
    }

    // Check that finalized and safe blocks are part of the new canonical chain: a canonical
    // block counts only at or below the shared ancestor, since every height above it is
    // replaced by the new branch.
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

    // The link block is the head itself on the common paths (a head extending the
    // canonical chain, or an already canonical head), whose header is in hand.
    let read_link_header;
    let link_header = if link_block_hash == head_hash {
        &head
    } else {
        let Some(header) = store.get_block_header_by_hash(link_block_hash)? else {
            // Probably unreachable, but we return this error just in case.
            error!("Link block not found although it was just retrieved from the DB");
            return Err(InvalidForkChoice::UnlinkedHead);
        };
        read_link_header = header;
        &read_link_header
    };

    // Never canonicalize a block that was merely stashed via the ACCEPTED path without execution
    // (even if its declared state root matches an existing root or `EMPTY_TRIE_HASH`). On the
    // Engine API path (`require_extendable_link == true`), additionally require that the link
    // block's state root is extendable on the current disk root or active deep-reorg overlay.
    let any_stashed = store.is_block_stashed_accepted(head_hash)
        || store.is_block_stashed_accepted(link_block_hash)
        || new_canonical_blocks
            .iter()
            .any(|&(_, h)| store.is_block_stashed_accepted(h));
    // On the Engine API path a head that is not yet canonical must also have been executed
    // here: a stored block that was never executed (a header synced from peers, a body
    // stored without execution) can claim a state root that is reachable because some
    // other block produced it. Executing the head proves the head; it ran on its parent's
    // state, which is how the parent's own execution is established. The head is known
    // not canonical and, once `any_stashed` is false, not stashed, so only the record of
    // its execution is left to check.
    let unexecuted_head = !any_stashed
        && require_extendable_link
        && !head_is_canonical
        && !store.is_block_state_in_layer_cache(head.state_root, head_hash)?;
    let state_and_blocks_ready = if any_stashed || unexecuted_head {
        false
    } else if require_extendable_link {
        store.can_extend_state_root(link_header.state_root)?
    } else {
        store.has_state_root_memoized(link_header.state_root)?
    };
    // A head that only lacks the record of its execution, on a link whose state is
    // reachable, is one main accepted. It goes to the replay like any other, but if the
    // replay cannot execute it, it is not a reason to sync (see `UnexecutedHead`).
    if unexecuted_head && store.can_extend_state_root(link_header.state_root)? {
        info!(
            %head_hash,
            head_number = head.number,
            "FCU head not executed here; executing its branch"
        );
        return Err(InvalidForkChoice::UnexecutedHead);
    }
    if !state_and_blocks_ready {
        warn!(
            link_block=%link_block_hash,
            link_number=%link_header.number,
            head_number=%head.number,
            "FCU head state not reachable from DB state. Starting sync toward head. This is expected if the consensus client is currently syncing."
        );
        return Err(InvalidForkChoice::StateNotReachable);
    }

    // Finished all validations. Invalidate any in-flight mempool maintenance for the old
    // canonical head right before committing the new head (never on rejected FCUs), and
    // restore any queued sweep if the DB write fails and rolls back the head.
    let saved_maintenance =
        before_commit.map(Blockchain::invalidate_fcu_pool_maintenance_returning_pending);

    // The header in hand is the head's: the store need not read it again. An update that
    // changes nothing on disk (the committed head confirmed again with the same safe and
    // finalized blocks) skips the write there.
    if let Err(err) = store
        .forkchoice_update_locked_with_head(
            &fcu_guard,
            new_canonical_blocks,
            head.number,
            head_hash,
            head.clone(),
            safe_res.map(|h| h.number),
            finalized_res.map(|h| h.number),
            None,
        )
        .await
    {
        if let (Some(blockchain), Some((generation, Some(prev_work)))) =
            (before_commit, saved_maintenance)
        {
            blockchain.restore_fcu_pool_maintenance_if_unchanged(generation, prev_work);
        }
        return Err(err.into());
    }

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
// - Err(InvalidAncestor(parent)) / Err(InvalidHead): the stored ancestry cannot link: a
//   parent stored at a height other than one below its child. That is not missing data, so
//   not a reason to sync. The parent's hash is carried when this node validated it (it is
//   the latest valid ancestor); otherwise none is known.
// - Ok(None): an ancestor of the block is not stored, or the walk reached the earliest
//   block with a body, above genesis, without meeting the canonical chain (on a
//   snap-synced node the shared ancestor can sit below that frontier): missing data. A walk
//   that ends at a different genesis is InvalidHead.
// - Ok(Some([])): the block is already canonical.
// - Ok(Some(branch)): the "branch" is a sequence of blocks that connects the ancestor and the
//   descendant.
async fn find_link_with_canonical_chain(
    store: &Store,
    block_header: &BlockHeader,
    block_is_canonical: bool,
) -> Result<Option<Vec<(BlockNumber, BlockHash)>>, InvalidForkChoice> {
    let mut block_number = block_header.number;
    let mut branch = Vec::new();

    if block_is_canonical {
        return Ok(Some(branch));
    }

    let genesis_number = store.get_earliest_block_number().await?;
    let mut header = block_header.clone();

    while block_number > genesis_number {
        block_number -= 1;
        let parent_hash = header.parent_hash;

        // Check that the parent exists.
        let parent_header = match store.get_block_header_by_hash(parent_hash)? {
            Some(header) => header,
            None => return Ok(None),
        };
        if parent_header.number != block_number {
            // The child is invalid. Its parent is the latest valid ancestor if this node
            // validated it; otherwise none is known.
            if store
                .is_block_validated_async(
                    parent_header.number,
                    parent_hash,
                    parent_header.state_root,
                )
                .await?
            {
                // A proof-of-work latest valid ancestor is answered as the zero hash.
                let latest_valid = if parent_header.difficulty.is_zero() {
                    parent_hash
                } else {
                    H256::zero()
                };
                return Err(InvalidForkChoice::InvalidAncestor(latest_valid));
            }
            return Err(InvalidForkChoice::InvalidHead);
        }

        if is_canonical(store, block_number, parent_hash)? {
            return Ok(Some(branch));
        } else {
            branch.push((block_number, parent_hash));
        }

        header = parent_header;
    }

    // The walk reached the earliest stored block without meeting the canonical chain. If
    // that is genesis, every header down to height zero is stored and the branch ends at
    // a different genesis: it cannot link, which is not missing data. Above genesis (a
    // snap-synced node's body frontier) the shared ancestor can lie below: missing data.
    if genesis_number == 0 {
        return Err(InvalidForkChoice::InvalidHead);
    }
    Ok(None)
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
        true,
    )
    .await
    {
        Ok(header) => Ok(header),
        Err(InvalidForkChoice::StateNotReachable) => {
            info!(%head_hash, "head state not reachable from disk; attempting deep-reorg apply");
            reorg_apply_deep(
                blockchain,
                head_hash,
                safe_hash,
                finalized_hash,
                max_reorg_depth,
                false,
            )
            .await
        }
        // A head main would have accepted on its reachable root: execute its branch, and
        // if no state to execute it on can be recovered, answer that, not a reason to sync.
        // Only the direct replay is tried: the journal overlay path would drop the current
        // chain's in-memory layers if the branch turns out invalid, which main, never
        // executing it, did not do. Any outcome that would start a sync is answered as
        // `UnexecutedHead` instead.
        Err(InvalidForkChoice::UnexecutedHead) => match reorg_apply_deep(
            blockchain,
            head_hash,
            safe_hash,
            finalized_hash,
            max_reorg_depth,
            true,
        )
        .await
        {
            Err(InvalidForkChoice::StateNotReachable | InvalidForkChoice::Syncing) => {
                Err(InvalidForkChoice::UnexecutedHead)
            }
            other => other,
        },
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
    max_reorg_depth: Option<u64>,
    direct_only: bool,
) -> Result<BlockHeader, InvalidForkChoice> {
    // Atomically claim the reorg slot. If another FCU is already mid-apply, the
    // test-and-set fails and we short-circuit to SYNCING rather than racing on
    // the shared overlay/layer cache. The guard clears the flag on every exit
    // path (success, error, panic via unwinding). The pre-check in
    // `apply_fork_choice_with_deep_reorg` is only a cheap fast-path; this is the
    // authoritative gate.
    let Some(_reorg_guard) = blockchain.enter_reorg() else {
        return Err(InvalidForkChoice::Syncing);
    };

    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.deep_reorg_attempts_total.inc();
    );

    let store = blockchain.store();

    let head = store
        .get_block_header_by_hash(head_hash)?
        .ok_or(InvalidForkChoice::Syncing)?;

    // Hold `Store::lock_fcu` across canonical-chain inspection, overlay install,
    // replay, and commit so no concurrent FCU can mutate canonical hashes underneath.
    let fcu_guard = store.lock_fcu().await;

    // `find_link_with_canonical_chain` returns an empty branch in two distinct
    // cases that must NOT be conflated for replay purposes:
    //
    // 1. Head is already canonical (its state was just unreachable from disk
    //    after enough commits past it). Overlay install is the entire fix; no
    //    side-chain to replay.
    // 2. Head is NOT canonical but its direct parent IS. Branch is empty
    //    because no non-canonical ancestors were found before the canonical
    //    parent, but we still need to add head itself via the replay loop.
    //
    // Pre-compute head_is_canonical so the replay list below can disambiguate.
    let head_is_canonical = is_canonical(store, head.number, head_hash)?;

    // Branch is head's non-canonical ancestors, in descending order. The
    // deepest entry's `(number-1)` is the pivot. Head itself is NOT in the
    // branch and must be appended to the replay list below.
    let new_canonical_blocks = find_link_with_canonical_chain(store, &head, head_is_canonical)
        .await?
        .ok_or(InvalidForkChoice::UnlinkedHead)?;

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

    let latest = store.get_latest_block_number().unwrap_or(head.number);
    let reorg_depth = latest.saturating_sub(pivot_number);
    if reorg_depth > 0 {
        let ceiling = compute_reorg_ceiling(store, latest, max_reorg_depth).await?;
        if reorg_depth > ceiling {
            return Err(InvalidForkChoice::TooDeepReorg {
                reorg_depth,
                limit: ceiling,
            });
        }
    }

    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        // Reverted depth (old-chain blocks unwound), matching the TooDeepReorg
        // gate's definition. `head - pivot` would report ~0/1 for the
        // canonical-head case no matter how deep the unwind.
        METRICS_REORG.reorg_depth_hist.observe(reorg_depth as f64);
    );

    // Execute side-chain blocks in chain order (oldest first), including head.
    // `find_link_with_canonical_chain` returns the branch in descending order
    // and EXCLUDES head; we reverse the branch and append head so replay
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

    // Every side-chain body must be held before the branch is replayed, and before a
    // journal overlay goes in: once it is, a failure aborts the reorg by resetting the
    // layer cache, dropping the current chain's in-memory state with it. A body this
    // node lacks is missing data, not a reason to tear that state down: report the
    // missing bodies (the Engine API answers SYNCING and fetches them) and keep the
    // cache.
    let missing = missing_bodies(store, &replay_iter).await?;
    if !missing.is_empty() {
        warn!(
            %head_hash,
            missing = missing.len(),
            "deep-reorg: side-chain block bodies missing"
        );
        return Err(InvalidForkChoice::MissingBodies(missing));
    }

    // Keep execution-witness requests (work outside the Engine API that writes block
    // state) out from here on if none is running, without waiting for one that is. Then
    // let every commit already queued to the persist worker land, so the edge read below,
    // and the direct-replay decision taken from it, see them; with witness requests out,
    // no new one can move the disk under the replay before its head is published.
    let no_state_writers_now = blockchain.try_exclude_deep_reorg_holds();
    store.wait_for_persistence_idle().await?;

    // Overlay range is `[pivot+1, edge]` where `edge` is the highest committed
    // block (= highest journal entry).
    let edge_opt = store.highest_state_history_block_number()?;
    let to_block = pivot_number.saturating_add(1);
    if edge_opt.is_none_or(|edge| edge < to_block) {
        // No committed block sits above the pivot, so no journal overlay is needed.
        // The branch was rejected because some of its blocks were not executed here:
        // stashed `ACCEPTED` blocks, blocks whose bodies were stored without execution
        // (synced from peers, fetched), or blocks whose record of execution a restart
        // dropped. If the canonical pivot's state IS extendable (and every body is
        // present, checked above), execute the branch directly and advance forkchoice
        // instead of getting stuck in `SYNCING`. Every stored body was checked against its
        // header when it was stored (a payload's block hash, or a peer's body validated
        // against the header it was requested for).
        let pivot_extendable = if !head_is_canonical {
            match store.get_canonical_block_hash_sync(pivot_number)? {
                Some(pivot_hash) => match store.get_block_header_by_hash(pivot_hash)? {
                    Some(pivot_header) => store.can_extend_state_root(pivot_header.state_root)?,
                    None => false,
                },
                None => false,
            }
        } else {
            false
        };
        if pivot_extendable {
            // A witness request is executing a block: rather than wait for it (the
            // overlay path below does, as it must), put the replay off. Nothing changed;
            // SYNCING without a sync, and the consensus client retries.
            let Some(_no_state_writers) = no_state_writers_now else {
                info!(%head_hash, "deferring a direct branch replay: an execution-witness request is executing a block");
                return Err(InvalidForkChoice::ReorgDeferred);
            };
            info!(
                %head_hash,
                pivot_number,
                side_chain_len = replay_iter.len(),
                "replaying an unexecuted branch directly from an extendable pivot"
            );
            let handle = tokio::runtime::Handle::current();
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .name("side-branch-replay".to_string())
                    .stack_size(DEEP_REORG_REPLAY_STACK_SIZE)
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter, true)
                    })
                    .map_err(|e| {
                        error!(error = %e, "side-branch: failed to spawn replay thread");
                        InvalidForkChoice::StoreError(StoreError::Custom(format!(
                            "side-branch: failed to spawn replay thread: {e}"
                        )))
                    })?
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })?;

            // A payload already in flight when this pass claimed the reorg slot can still
            // commit while the replay runs and move the disk past the pivot. Publish the
            // head only if its state is still reachable. Otherwise nothing is published to
            // forkchoice (the replayed blocks and their state stay staged), and the update
            // is put off (SYNCING, no sync): the replay itself succeeded, which on
            // main published the head without a sync, and the retry takes the path that
            // now applies.
            if !store.can_extend_state_root(head.state_root)? {
                warn!(%head_hash, "side-branch: head state unreachable after direct replay");
                return Err(InvalidForkChoice::ReorgDeferred);
            }

            let safe_res = if !safe_hash.is_zero() {
                store.get_block_header_by_hash(safe_hash)?
            } else {
                None
            };
            let finalized_res = if !finalized_hash.is_zero() {
                store.get_block_header_by_hash(finalized_hash)?
            } else {
                None
            };
            let (saved_gen, saved_pending) =
                blockchain.invalidate_fcu_pool_maintenance_returning_pending();
            if let Err(err) = store
                .forkchoice_update_locked_with_marker(
                    &fcu_guard,
                    new_canonical_blocks,
                    head.number,
                    head_hash,
                    safe_res.map(|h| h.number),
                    finalized_res.map(|h| h.number),
                    None,
                )
                .await
            {
                if let Some(prev_work) = saved_pending {
                    blockchain.restore_fcu_pool_maintenance_if_unchanged(saved_gen, prev_work);
                }
                return Err(err.into());
            }
            metrics!(
                use ethrex_metrics::blocks::METRICS_BLOCKS;
                METRICS_BLOCKS.set_head_height(head.number);
            );
            return Ok(head);
        }

        // The overlay range [pivot+1, edge] is empty: no committed block sits above the
        // pivot, so no overlay can make the head's state readable again. We only reach here
        // after the shallow path already failed with an unreachable head state, so that
        // state is genuinely absent locally — never committed, and its in-memory layers
        // dropped — rather than merely shadowed by newer commits. Nothing local recovers
        // it, so report it and let the caller sync.
        warn!(
            edge = ?edge_opt,
            to_block, "deep-reorg path entered but pivot is above cache edge"
        );
        return Err(InvalidForkChoice::StateNotReachable);
    }
    // `direct_only`: the caller takes the branch only if it can be executed without a
    // journal overlay (see `apply_fork_choice_with_deep_reorg_given_head`).
    if direct_only {
        return Err(InvalidForkChoice::StateNotReachable);
    }
    debug_assert!(
        edge_opt.is_some(),
        "edge_opt is Some after is_none_or check"
    );

    // Work outside the Engine API that writes block state (an execution-witness request
    // executing a block) must not straddle the layer-cache swap below, nor run while the
    // journal edge the overlay is built from is read. (The direct replay above does not
    // wait: it defers instead.) Such work refuses to start while
    // a reorg pass is in flight, so only work that began before this pass can still be
    // running: wait for it, for a bounded time, and keep new work out until the pass
    // ends. If it does not finish in time, put the reorg off (answered SYNCING,
    // without starting a sync: no data is missing) and let the consensus client retry,
    // rather than hold the Engine API up.
    let _no_state_writers = match no_state_writers_now {
        Some(guard) => guard,
        None => {
            let Ok(guard) = tokio::time::timeout(
                DEEP_REORG_STATE_WRITER_WAIT,
                blockchain.exclude_deep_reorg_holds(),
            )
            .await
            else {
                info!(%head_hash, "deferring deep-reorg apply: an execution-witness request is executing a block");
                return Err(InvalidForkChoice::ReorgDeferred);
            };
            guard
        }
    };
    // A witness request that executed a block before the hold was taken handed its writes
    // to the persist worker, which advances the journal when it commits them: let every
    // write queued so far land, then read the edge again, so the edge the overlay is built
    // on is the settled one.
    store.wait_for_persistence_idle().await?;
    // Reconciliation can also have trimmed the journal while this pass waited, so the
    // settled edge is the one to use, not the larger of the two reads. If it no longer
    // reaches above the pivot, the overlay this pass planned no longer applies: put the
    // pass off (nothing changed) and let the retry take the path that now applies.
    let Some(edge) = store
        .highest_state_history_block_number()?
        .filter(|settled| *settled >= to_block)
    else {
        info!(%head_hash, "deferring deep-reorg apply: the journal edge moved below the pivot while it waited");
        return Err(InvalidForkChoice::ReorgDeferred);
    };

    // Defer journal-backed deep reorgs while the flat-KV generator is still running.
    // `commit_to_disk` skips journaling flat-KV leaves past the generator frontier, so
    // journal entries written during (re)generation are missing those pre-images and the
    // overlay would serve stale flat-KV values. Until generation completes we return SYNCING
    // and the CL retries once it finishes (checked after the direct side-branch replay
    // path above, which needs no journal overlay).
    if !store.flatkeyvalue_fully_generated()? {
        info!(%head_hash, "deferring deep-reorg apply: flat-KV generation still in progress");
        return Err(InvalidForkChoice::Syncing);
    }

    // Pre-build the OLD canonical chain's hash lookup for journal verification.
    // This must reflect the chain BEFORE we update CANONICAL_BLOCK_HASHES below.
    let mut canonical_hashes: HashMap<BlockNumber, H256> = HashMap::new();
    for n in to_block..=edge {
        if let Some(hash) = store.get_canonical_block_hash_sync(n)? {
            canonical_hashes.insert(n, hash);
        }
    }

    // Install the overlay. On failure the existing cache stays intact.
    store
        .install_overlay_for_reorg(edge, to_block, |n| canonical_hashes.get(&n).copied())
        .map_err(|e| {
            error!(error = %e, "deep-reorg: overlay install failed");
            map_overlay_install_error(e)
        })?;
    // The overlay rewinds the state below the flat state cache to the branch point, which
    // can sit deeper than the cache can unwind: start it over.
    blockchain.clear_flat_state_cache();

    // Emit overlay size metrics (O(N) over entries, but only once at install time).
    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        let (ov_entries, ov_bytes) = store.reorg_overlay_size_hint().unwrap_or((0, 0));
        METRICS_REORG.overlay_entries.set(ov_entries as i64);
        METRICS_REORG.overlay_bytes.set(ov_bytes as i64);
    );

    // From this point on, any error must reset the layer cache to a fresh
    // empty state; a half-installed overlay + partial new-chain layers would
    // leak into subsequent FCU evaluations. The guard fires `abort_reorg`
    // on drop unless `disarm()` is called below after success.
    let mut abort_guard = AbortReorgGuard::new(store, blockchain);

    // Run the replay on a dedicated large-stack thread: block execution (EVM +
    // trie merkleization) recurses deeply, and tokio worker threads have small
    // stacks — executing a long side chain inline overflows the worker stack
    // (marginal and layout-dependent in debug builds). The thread is scoped, so
    // borrows stay local; the FCU task blocks on it exactly as it did on the
    // inline loop.
    let handle = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("deep-reorg-replay".to_string())
            .stack_size(DEEP_REORG_REPLAY_STACK_SIZE)
            .spawn_scoped(scope, move || {
                run_reorg_replay(&handle, blockchain, store, replay_iter, false)
            })
            .map_err(|e| {
                error!(error = %e, "deep-reorg: failed to spawn replay thread");
                InvalidForkChoice::StoreError(StoreError::Custom(format!(
                    "deep-reorg: failed to spawn replay thread: {e}"
                )))
            })?
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })?;

    let safe_res = if !safe_hash.is_zero() {
        store.get_block_header_by_hash(safe_hash)?
    } else {
        None
    };
    let finalized_res = if !finalized_hash.is_zero() {
        store.get_block_header_by_hash(finalized_hash)?
    } else {
        None
    };

    // The new chain becomes canonical while the state on disk is still the old
    // chain's block `edge`, until the first new-chain layer commits (the
    // reconciliation). The marker, written with the forkchoice update, lets a restart
    // in between rebuild the pivot's state (see `ethrex_storage::reorg_marker`).
    let reorg_marker = match (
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
            return Err(InvalidForkChoice::StateNotReachable);
        }
    };

    // Invalidate any in-flight mempool maintenance right before committing the reorged head,
    // restoring any pending sweep if the DB commit fails.
    let (saved_gen, saved_pending) = blockchain.invalidate_fcu_pool_maintenance_returning_pending();

    if let Err(err) = store
        .forkchoice_update_locked_with_marker(
            &fcu_guard,
            new_canonical_blocks,
            head.number,
            head_hash,
            safe_res.map(|h| h.number),
            finalized_res.map(|h| h.number),
            Some(reorg_marker),
        )
        .await
    {
        if let Some(prev_work) = saved_pending {
            blockchain.restore_fcu_pool_maintenance_if_unchanged(saved_gen, prev_work);
        }
        return Err(err.into());
    }

    // forkchoice_update succeeded; new chain is canonical. Disarm the abort
    // guard so the cache (now correct) is preserved on return.
    abort_guard.disarm();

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

/// Stack size for the dedicated deep-reorg replay thread. Block execution (EVM +
/// recursive trie merkleization) recurses deeply, and tokio worker threads have
/// small stacks — a long side-chain replay executed inline overflows the worker
/// stack (marginal and layout-dependent in debug builds).
const DEEP_REORG_REPLAY_STACK_SIZE: usize = 16 * 1024 * 1024;

/// How long a deep-reorg pass waits for an execution-witness request that is executing a
/// block before it answers SYNCING instead.
const DEEP_REORG_STATE_WRITER_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// The blocks of `replay` whose bodies this node does not hold, oldest first. Bodies are
/// read one at a time and not kept, so a long branch is never held in memory at once.
async fn missing_bodies(
    store: &Store,
    replay: &[(BlockNumber, H256)],
) -> Result<Vec<H256>, InvalidForkChoice> {
    let mut missing = Vec::new();
    for &(_, block_hash) in replay {
        if store.get_block_body_by_hash(block_hash).await?.is_none() {
            missing.push(block_hash);
        }
    }
    Ok(missing)
}

/// Executes the side-chain replay loop for [`reorg_apply_deep`] on the calling
/// (dedicated, large-stack) thread. The loop body is synchronous except for the
/// per-block fetch, which is driven via `handle.block_on` — legal here because
/// this runs outside the async runtime's worker threads.
fn run_reorg_replay(
    handle: &tokio::runtime::Handle,
    blockchain: &Blockchain,
    store: &Store,
    replay_iter: Vec<(BlockNumber, H256)>,
    propagate_storage_errors: bool,
) -> Result<(), InvalidForkChoice> {
    #[cfg(feature = "metrics")]
    let mut first_block = true;
    for (number, block_hash) in replay_iter {
        let block = match handle.block_on(store.get_block_by_hash(block_hash))? {
            Some(b) => b,
            // A body this node does not hold is missing data, not proof that the branch
            // is invalid: like a missing state, it is SYNCING (paris.md,
            // `engine_forkchoiceUpdatedV1`). `reorg_apply_deep` checks every body before
            // it installs the overlay, so this is reached only if one went missing since.
            None => {
                warn!(%number, %block_hash, "deep-reorg: side-chain block body missing");
                return Err(InvalidForkChoice::StateNotReachable);
            }
        };
        let parent_hash = block.header.parent_hash;
        // The first add_block triggers the reconciliation that folds the
        // overlay into the first new-chain disk commit. Time just the add_block
        // window so the histogram isolates the reconcile path (overlay-fold +
        // commit) rather than the bulk side-chain replay.
        #[cfg(feature = "metrics")]
        let reconcile_start = first_block.then(std::time::Instant::now);
        if let Err(e) = blockchain.add_block(block) {
            error!(%number, %block_hash, error = %e, "deep-reorg: side-chain block execution failed");
            if propagate_storage_errors {
                match e {
                    ChainError::StoreError(err) => return Err(InvalidForkChoice::StoreError(err)),
                    ChainError::RLPDecodeError(err) => {
                        return Err(InvalidForkChoice::StoreError(StoreError::RLPDecode(err)));
                    }
                    other => {
                        return Err(map_chain_error_for_fcu(
                            other,
                            engine_latest_valid_hash(store, parent_hash),
                        ));
                    }
                }
            }
            // `parent_hash` is the last block we replayed successfully (or the
            // pivot for the first iteration), i.e. the deepest still-valid head
            // on the new chain ; the correct `latestValidHash` for an INVALID
            // response.
            return Err(map_chain_error_for_fcu(
                e,
                engine_latest_valid_hash(store, parent_hash),
            ));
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
struct AbortReorgGuard<'a> {
    store: &'a Store,
    /// Its flat state cache followed the replayed branch, which the abort drops.
    blockchain: &'a Blockchain,
    armed: bool,
}

impl<'a> AbortReorgGuard<'a> {
    fn new(store: &'a Store, blockchain: &'a Blockchain) -> Self {
        Self {
            store,
            blockchain,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AbortReorgGuard<'_> {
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
            self.blockchain.clear_flat_state_cache();
        }
    }
}

/// Maps a failed deep-reorg overlay install to the fork choice answer. A failed read is
/// answered as a storage error, not taken for missing state: that would start a sync
/// over a fault of this node. Only a journal that does not lead to the pivot makes the
/// head's state unreachable.
fn map_overlay_install_error(error: InstallOverlayError) -> InvalidForkChoice {
    match error {
        InstallOverlayError::Store(error) => InvalidForkChoice::StoreError(error),
        InstallOverlayError::Unreachable(_) => InvalidForkChoice::StateNotReachable,
    }
}

/// The `latestValidHash` the engine API answers for `hash`, the latest valid ancestor of
/// a rejected block: the zero hash when that ancestor is a proof-of-work block (nonzero
/// difficulty; paris.md, payload validation), `hash` otherwise.
fn engine_latest_valid_hash(store: &Store, hash: H256) -> H256 {
    match store.get_block_header_by_hash(hash) {
        Ok(Some(header)) if !header.difficulty.is_zero() => H256::zero(),
        _ => hash,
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
/// Infrastructure errors (missing parent block/state, trie/RLP faults) are
/// NOT a statement about block validity ; they stay `StateNotReachable` so the
/// FCU is retried rather than the branch wrongly rejected. A failed database read
/// (`ChainError::StoreError` or `EvmError::DB`) is not missing state either: it
/// stays `InvalidForkChoice::StoreError`, which the engine API answers with an
/// internal error instead of starting a sync.
///
/// An `EvmError` that is not a failure of this node ([`EvmError::is_local_failure`],
/// the same split [`ChainError::is_invalid_block`] makes for `engine_newPayload`)
/// proves the block invalid, `EvmError::SystemContractCallFailed` for instance. The
/// branch replayed here need not have been executed before: `engine_newPayload`
/// stores a payload whose parent state is missing without executing it (ACCEPTED),
/// so this replay can be its first execution, and answering SYNCING would have the
/// consensus client retry an invalid branch forever. Of the local failures, a fault of
/// this node's own machinery (`Internal`, `InvalidEVM`) is a `StoreError` too, answered
/// with an internal error; only `MissingState` is missing data and stays
/// `StateNotReachable`.
///
/// `last_valid_hash` is the failing block's parent ; the deepest block on the
/// new chain that replayed successfully.
fn map_chain_error_for_fcu(err: ChainError, last_valid_hash: H256) -> InvalidForkChoice {
    match err {
        ChainError::InvalidBlock(_) | ChainError::InvalidTransaction(_) => {
            InvalidForkChoice::InvalidAncestor(last_valid_hash)
        }
        ChainError::StoreError(error) => InvalidForkChoice::StoreError(error),
        ChainError::EvmError(EvmError::DB(message)) => {
            InvalidForkChoice::StoreError(StoreError::Custom(message))
        }
        ChainError::EvmError(error) if !error.is_local_failure() => {
            InvalidForkChoice::InvalidAncestor(last_valid_hash)
        }
        // A fault of this node's own machinery (a poisoned lock, a dead worker, a
        // misconfigured EVM) says nothing about the block and is not missing data: an
        // error object (paris.md, `engine_forkchoiceUpdatedV1`), not SYNCING.
        ChainError::EvmError(error @ (EvmError::Internal(_) | EvmError::InvalidEVM(_))) => {
            InvalidForkChoice::StoreError(StoreError::Custom(error.to_string()))
        }
        ChainError::ParentNotFound
        | ChainError::ParentStateNotFound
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

    /// A side-chain block whose replay fails on a database read is not invalid and its
    /// state is not missing: the failure must reach the engine API as a storage error
    /// (answered -32603), not as `StateNotReachable` (answered SYNCING, starting a sync)
    /// nor as `InvalidAncestor` (answered INVALID).
    #[test]
    fn replay_failure_classification() {
        let parent = H256::repeat_byte(7);
        for error in [
            ChainError::StoreError(StoreError::Custom("read failed".to_string())),
            ChainError::from(EvmError::DB("read failed".to_string())),
        ] {
            let mapped = map_chain_error_for_fcu(error, parent);
            assert!(
                matches!(&mapped, InvalidForkChoice::StoreError(_)),
                "{mapped:?}"
            );
        }
        // A parent whose state the node does not hold, however it is reported, is
        // missing state: the node syncs it.
        for error in [
            ChainError::ParentStateNotFound,
            ChainError::from(EvmError::MissingState("state root missing".to_string())),
        ] {
            let mapped = map_chain_error_for_fcu(error, parent);
            assert!(
                matches!(mapped, InvalidForkChoice::StateNotReachable),
                "{mapped:?}"
            );
        }
        assert!(matches!(
            map_chain_error_for_fcu(
                ChainError::from(EvmError::Transaction("nonce too low".to_string())),
                parent
            ),
            InvalidForkChoice::InvalidAncestor(hash) if hash == parent
        ));
        // A replayed block may be executing for the first time (a payload stashed as
        // ACCEPTED), so an EVM error that proves it invalid is answered INVALID, not
        // SYNCING: the consensus client would otherwise retry the branch forever.
        for error in [
            EvmError::SystemContractCallFailed("withdrawal request predeploy has no code".into()),
            EvmError::Custom("BAL validation failed for tx 0".to_string()),
            EvmError::Header("bad header".to_string()),
            EvmError::Precompile("bad precompile".to_string()),
            EvmError::InvalidDepositRequest,
        ] {
            assert!(!error.is_local_failure(), "{error:?}");
            let mapped = map_chain_error_for_fcu(ChainError::EvmError(error), parent);
            assert!(
                matches!(mapped, InvalidForkChoice::InvalidAncestor(hash) if hash == parent),
                "{mapped:?}"
            );
        }
        // A failure of this node's own machinery says nothing about the block, and is
        // no missing data either: an internal error, not SYNCING.
        for error in [
            EvmError::Internal("merkleizer send failed".to_string()),
            EvmError::InvalidEVM("evm misconfigured".to_string()),
        ] {
            let mapped = map_chain_error_for_fcu(ChainError::EvmError(error), parent);
            assert!(
                matches!(mapped, InvalidForkChoice::StoreError(_)),
                "{mapped:?}"
            );
        }
    }

    /// A failed journal read while building the deep-reorg overlay is answered as a
    /// storage error (-32603); only a journal that does not reach the pivot starts a
    /// sync.
    #[test]
    fn overlay_install_failure_classification() {
        let read_failed = map_overlay_install_error(InstallOverlayError::Store(
            StoreError::Custom("read failed".to_string()),
        ));
        assert!(
            matches!(read_failed, InvalidForkChoice::StoreError(_)),
            "{read_failed:?}"
        );
        let unreachable = map_overlay_install_error(InstallOverlayError::Unreachable(
            ethrex_storage::store::OverlayError::MissingEntry(7),
        ));
        assert!(
            matches!(unreachable, InvalidForkChoice::StateNotReachable),
            "{unreachable:?}"
        );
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
