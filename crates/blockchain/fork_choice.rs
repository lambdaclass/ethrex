use ethrex_common::{
    H256,
    types::{BlockHash, BlockHeader, BlockNumber},
};
use ethrex_metrics::metrics;
use ethrex_storage::{
    Store,
    error::StoreError,
    reorg_marker::DeepReorgMarker,
    store::{ExecutionRecords, InstallOverlayError},
};
use ethrex_vm::EvmError;
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};
use tracing::{error, info, warn};

use crate::{
    Blockchain,
    error::{ChainError, ForkChoiceElement, InvalidBlockError, InvalidForkChoice},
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
    if store.is_inline_merkle_v2() {
        // Hybrid EthrexDB Format v6 does not write the legacy reverse-diff journal; physical
        // reorg capability is strictly bounded by EthrexDB's actual rollback floor
        // (`max(durable_head, in_flight_ckpt_floor)`).
        let floor = store.inline_merkle_v2_rollback_floor().unwrap_or(latest);
        let physical = latest.saturating_sub(floor);
        return Ok(match max_reorg_depth {
            Some(d) => physical.min(d),
            None => physical,
        });
    }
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
        None,
    )
    .await
}

/// Applies fork choice while notifying the provided [`Blockchain`] (mempool maintenance + optional
/// Ethrex Streams). Used by `debug_setHead` so manual head rewinds emit canonical stream events.
pub async fn apply_fork_choice_for_blockchain(
    blockchain: &Blockchain,
    head_hash: H256,
    safe_hash: H256,
    finalized_hash: H256,
    max_reorg_depth: Option<u64>,
) -> Result<BlockHeader, InvalidForkChoice> {
    apply_fork_choice_with_hook(
        &blockchain.storage,
        head_hash,
        None,
        safe_hash,
        finalized_hash,
        max_reorg_depth,
        Some(blockchain),
        false,
        None,
    )
    .await
}

async fn acquire_store_fcu_guard(
    store: &Store,
    deadline: Option<tokio::time::Instant>,
) -> Result<tokio::sync::OwnedMutexGuard<()>, InvalidForkChoice> {
    match deadline {
        Some(dl) => tokio::time::timeout_at(dl, store.lock_fcu())
            .await
            .map_err(|_| InvalidForkChoice::Syncing),
        None => Ok(store.lock_fcu().await),
    }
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
    store_lock_deadline: Option<tokio::time::Instant>,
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
    let fcu_guard = acquire_store_fcu_guard(store, store_lock_deadline).await?;
    if store.is_fcu_state_indeterminate() {
        return Err(InvalidForkChoice::StoreError(StoreError::Custom(
            "canonical forkchoice state is indeterminate after prior ambiguous commit; restart required"
                .to_string(),
        )));
    }
    // Revalidate Snap mode under `fcu_lock` so a concurrent Full->Snap escalation
    // (which enables Snap under `fcu_lock`) atomically blocks racing Engine FCUs
    // from committing and returning `VALID` while Snap recovery proceeds.
    if store.is_snap_sync_active() {
        return Err(InvalidForkChoice::Syncing);
    }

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
            && if store.is_inline_merkle_v2() {
                store.has_block_state(&head)?
            } else {
                store.has_state_root_memoized(head.state_root)?
            }
        {
            // Validate supplied finalized and safe pointers against the canonical ancestor
            // chain (0..=head.number) BEFORE taking the finalized-ancestor shortcut or
            // advancing `fcu_epoch`, so a disconnected safe/finalized block still returns
            // `-38002 InvalidForkChoice::Disconnected`.
            check_finalized_block_known(finalized_hash, &finalized_res)?;
            if let Some(ref finalized) = finalized_res
                && !(is_canonical(store, finalized.number, finalized_hash)?
                    && finalized.number <= head.number)
            {
                return Err(InvalidForkChoice::Disconnected(
                    ForkChoiceElement::Head,
                    ForkChoiceElement::Finalized,
                ));
            }
            if let Some(ref safe) = safe_res
                && !(is_canonical(store, safe.number, safe_hash)? && safe.number <= head.number)
            {
                return Err(InvalidForkChoice::Disconnected(
                    ForkChoiceElement::Head,
                    ForkChoiceElement::Safe,
                ));
            }
            // Authoritative reaffirmation of a finalized canonical ancestor: advance
            // `fcu_epoch` INSIDE `fcu_guard` before returning so no racing full-sync
            // publication can adopt this epoch or commit. Also under the branch-mutation lock,
            // like a committing update, so a checkpoint admitted with canonical updates locked
            // out never reserves its target on the epoch this reaffirmation ends.
            {
                let _v2_branch_guard = store.lock_v2_branch_mutation()?;
                store.bump_fcu_epoch();
            }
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

    // Check that finalized and safe blocks are part of the new canonical chain.
    // A block on the old canonical chain stays canonical in the new chain only at or below
    // `canonical_link_height` (the shared ancestor), NOT `link_block_number` (which is the
    // first divergent side-chain block's height when `head` is non-canonical).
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

    // When rewriting or rewinding canonical head (NOT steady-state forward extension and NOT
    // reaffirming the current tip), quiesce any queued/in-flight canonical `SafeCommit` BEFORE
    // testing `can_extend_state_root` so a concurrent backfill/prior-head commit cannot advance
    // disk state past the rewound head between reachability validation and publication.
    let head_is_current_canonical_tip = head.number == latest
        && store
            .get_canonical_block_hash_sync(latest)?
            .is_some_and(|h| h == head_hash);
    let safe_commit_quiesce = if !direct_child_of_latest && !head_is_current_canonical_tip {
        Some(store.quiesce_safe_commits_for_reorg(&fcu_guard).await?)
    } else {
        None
    };

    // Check for stashed ACCEPTED blocks upfront via fallible lookup.
    let mut any_stashed_early = store.try_is_block_stashed_accepted(head_hash)?
        || store.try_is_block_stashed_accepted(link_block_hash)?;
    if !any_stashed_early {
        for &(_, h) in &new_canonical_blocks {
            if store.try_is_block_stashed_accepted(h)? {
                any_stashed_early = true;
                break;
            }
        }
    }
    // On the Engine API path a head that is not yet canonical must also have been executed here.
    let unexecuted_head = !any_stashed_early
        && require_extendable_link
        && !head_is_canonical
        && if store.is_inline_merkle_v2() {
            !store.is_block_validated(head.number, head_hash, head.state_root)?
        } else {
            !store.is_block_state_in_layer_cache(head.state_root, head_hash)?
        };

    // 1. Verify post-state reachability for BOTH `link_header` AND `head` (and on Format v2
    //    inline-Merkle, serialize reconciliation and exact-block reachability checks under
    //    `v2_branch_lock`, recording any displacement so a failed persistence restores prior v2).
    let (state_ready, v2_reconcile_undo) = {
        let _v2_branch_guard = store.lock_v2_branch_mutation()?;
        let mut reconcile_undo: Option<(u64, (u64, H256, H256))> = None;
        if !any_stashed_early
            && !unexecuted_head
            && store.is_inline_merkle_v2()
            && let Some(blockchain) = before_commit
            && !store.inline_merkle_v2_can_extend_block(head.number, head_hash, head.state_root)
            && store.is_block_validated(head.number, head_hash, head.state_root)?
        {
            // This node executed the head, so it is VALID: an unknown finalized block is
            // rejected before the EthrexDB head moves to a head this update does not publish.
            check_finalized_block_known(finalized_hash, &finalized_res)?;
            let latest_num = store.get_latest_block_number()?;
            let canon_hdr = match store.get_canonical_block_hash_sync(latest_num)? {
                Some(h) => store.get_block_header_by_hash(h)?,
                None => None,
            };
            let can_safely_displace = match &canon_hdr {
                Some(canon) if canon.hash() != head_hash => {
                    store.can_restore_canonical_after_displacement(canon, &head)?
                }
                _ => true,
            };
            if can_safely_displace {
                let v2_gen_before = store.inline_merkle_v2_generation();
                let prev_v2_head = store.inline_merkle_v2_head_block();
                match blockchain.reconcile_v2_state_to_block(&head) {
                    Ok(()) => {
                        if let Some(prev) = prev_v2_head
                            && prev != (head.number, head_hash, head.state_root)
                        {
                            reconcile_undo = Some((v2_gen_before, prev));
                        }
                    }
                    Err(err) => {
                        warn!(
                            head_block = %head_hash,
                            head_number = head.number,
                            error = %err,
                            "Failed to reconcile EthrexDB v2 branch to forkchoice target head"
                        );
                        if let Some(canon) = canon_hdr.as_ref()
                            && !store.inline_merkle_v2_can_extend_block(
                                canon.number,
                                canon.hash(),
                                canon.state_root,
                            )
                            && let Err(restore_err) = blockchain.reconcile_v2_state_to_block(canon)
                        {
                            warn!(
                                canon_num = canon.number,
                                canon_hash = %canon.hash(),
                                error = %restore_err,
                                "Failed to restore canonical EthrexDB v2 head after failed forkchoice reconciliation"
                            );
                        }
                    }
                }
            } else {
                warn!(
                    head_block = %head_hash,
                    head_number = head.number,
                    "Refusing EthrexDB v2 FCU displacement because existing canonical head is not provably restorable on persistence failure"
                );
            }
        }
        let ready = if store.is_inline_merkle_v2() {
            if any_stashed_early || unexecuted_head {
                false
            } else if require_extendable_link {
                store.inline_merkle_v2_can_extend_block(head.number, head_hash, head.state_root)
            } else {
                store.inline_merkle_v2_has_block(head.number, head_hash, head.state_root)
            }
        } else if require_extendable_link {
            store.can_extend_state_root(link_header.state_root)?
                && (head.state_root == link_header.state_root
                    || store.can_extend_state_root(head.state_root)?)
        } else {
            store.has_state_root_memoized(link_header.state_root)?
                && (head.state_root == link_header.state_root
                    || store.has_state_root_memoized(head.state_root)?)
        };
        (ready, reconcile_undo)
    };
    if any_stashed_early {
        warn!(
            link_block=%link_block_hash,
            link_number=%link_header.number,
            head_number=%head.number,
            "FCU branch includes an unexecuted stashed ACCEPTED block; routing to replay/sync"
        );
        return Err(InvalidForkChoice::StateNotReachable);
    }
    // A head that only lacks the record of its execution, on a link whose state is reachable,
    // routes through direct replay (`UnexecutedHead`, see #7792) without starting a sync on both
    // RocksDB and EthrexDB v2.
    if unexecuted_head
        && store.can_extend_state_root(link_header.state_root)?
        && (head.state_root == link_header.state_root
            || store.can_extend_state_root(head.state_root)?)
    {
        info!(
            %head_hash,
            head_number = head.number,
            "FCU head not executed here; executing its branch"
        );
        return Err(InvalidForkChoice::UnexecutedHead);
    }
    if !state_ready {
        warn!(
            link_block=%link_block_hash,
            link_number=%link_header.number,
            head_number=%head.number,
            "FCU head state not reachable from DB state. Starting sync toward head. This is expected if the consensus client is currently syncing."
        );
        return Err(InvalidForkChoice::StateNotReachable);
    }

    // 3. On the Engine API path (`require_extendable_link && !head_is_canonical`), check body
    //    availability BEFORE the final `is_block_stashed_accepted` check: `stash_accepted_block`
    //    holds `stashed_accepted_blocks.write()` across BOTH committing `BODIES` + durable marker
    //    and inserting into the in-memory set, so checking `has_block_body_sync` first and then
    //    acquiring `stashed_accepted_blocks.read()` in `is_block_stashed_accepted` guarantees
    //    that any concurrently stashed payload whose body we just observed is also observed as
    //    stashed and can never be canonicalized as `VALID`.
    if require_extendable_link && !head_is_canonical {
        if !store.has_block_body_sync(head_hash)? {
            warn!(
                head = %head_hash,
                head_number = head.number,
                "FCU head has no stored block body (header-only download); returning Syncing"
            );
            return Err(InvalidForkChoice::Syncing);
        }
        for &(_, h) in &new_canonical_blocks {
            if h != head_hash && !store.has_block_body_sync(h)? {
                warn!(
                    block = %h,
                    head = %head_hash,
                    "FCU non-canonical ancestor has no stored block body; returning Syncing"
                );
                return Err(InvalidForkChoice::Syncing);
            }
        }
    }

    // 4. Final synchronized stash check: never canonicalize a block that was merely stashed via
    //    the ACCEPTED path without execution (even if its declared state root matches an existing
    //    root or `EMPTY_TRIE_HASH`).
    let mut any_stashed = store.try_is_block_stashed_accepted(head_hash)?
        || store.try_is_block_stashed_accepted(link_block_hash)?;
    if !any_stashed {
        for &(_, h) in &new_canonical_blocks {
            if store.try_is_block_stashed_accepted(h)? {
                any_stashed = true;
                break;
            }
        }
    }
    if any_stashed {
        warn!(
            link_block=%link_block_hash,
            link_number=%link_header.number,
            head_number=%head.number,
            "FCU branch includes an unexecuted stashed ACCEPTED block; routing to replay/sync"
        );
        return Err(InvalidForkChoice::StateNotReachable);
    }

    check_finalized_block_known(finalized_hash, &finalized_res)?;

    // Finished all validations. Prepare optional canonical stream callback BEFORE mutating
    // canonical mappings (zero work when `--stream.enabled` is off; infallible so stream errors
    // can never abort FCU or bypass v2 rollback), and invalidate any in-flight mempool maintenance
    // for the old canonical head right before committing.
    let (on_stream_committed, stream_notified) = make_stream_commit_callback(
        before_commit.and_then(Blockchain::stream_hub),
        store,
        Some(latest),
        canonical_link_height,
        (head.number, head_hash),
        &new_canonical_blocks,
    );
    let saved_maintenance =
        before_commit.map(Blockchain::invalidate_fcu_pool_maintenance_returning_pending);

    // Pass `safe_commit_quiesce` and `on_stream_committed` into the blocking commit task so
    // failure restoration and ordered stream enqueueing BOTH run inside `Store::lock_fcu` (both
    // serialized against subsequent reorgs and cancellation-safe if this future is dropped).
    if let Err(err) = store
        .forkchoice_update_locked_with_head_quiesce_and_stream(
            fcu_guard,
            new_canonical_blocks,
            head.number,
            head_hash,
            head.clone(),
            safe_res.map(|h| h.number),
            finalized_res.map(|h| h.number),
            None,
            safe_commit_quiesce,
            on_stream_committed,
            stream_notified,
        )
        .await
    {
        if let (Some(blockchain), Some((generation, Some(prev_work)))) =
            (before_commit, saved_maintenance)
        {
            blockchain.restore_fcu_pool_maintenance_if_unchanged(generation, prev_work);
        }
        if let (Some(blockchain), Some((v2_gen_before, (prev_num, prev_hash, _prev_root)))) =
            (before_commit, v2_reconcile_undo)
            && prev_hash != H256::zero()
        {
            // Only undo EthrexDB reconciliation when RocksDB positively proves it did NOT commit
            // `head_hash` as durable canonical head (post-commit errors or unreadable durable-head
            // status must NOT revert EthrexDB behind a potentially committed canonical head).
            let safe_to_undo = match store.durable_canonical_head_hash().await {
                Ok(committed) => committed != Some(head_hash),
                Err(read_err) => {
                    error!(
                        head_block = %head_hash,
                        prev_num,
                        prev_hash = %prev_hash,
                        error = %read_err,
                        "Storage error reading durable canonical head after failed FCU; skipping EthrexDB v2 undo to avoid reverting a committed head"
                    );
                    false
                }
            };
            if safe_to_undo
                && let Ok(_v2_branch_guard) = store.lock_v2_branch_mutation()
                && store.inline_merkle_v2_generation() == v2_gen_before
                && store.inline_merkle_v2_head_block()
                    == Some((head.number, head_hash, head.state_root))
            {
                // Try restoring `prev_v2_head` first; if that speculative descendant was evicted
                // from the bounded validation registry, fall back to the canonical head whose
                // restorability was proven by `can_restore_canonical_after_displacement`.
                let prev_restored = match store.get_block_header_by_hash(prev_hash) {
                    Ok(Some(prev_header)) => blockchain
                        .reconcile_v2_state_to_block(&prev_header)
                        .inspect_err(|err| {
                            warn!(
                                prev_num,
                                prev_hash = %prev_hash,
                                error = %err,
                                "Failed to restore previous EthrexDB v2 head after failed forkchoice persistence"
                            );
                        })
                        .is_ok(),
                    Ok(None) => false,
                    Err(lookup_err) => {
                        error!(
                            prev_num,
                            prev_hash = %prev_hash,
                            error = %lookup_err,
                            "Storage error reading previous EthrexDB v2 header during FCU rollback"
                        );
                        false
                    }
                };
                if !prev_restored {
                    let canon_fallback = match store.get_latest_block_number() {
                        Ok(n) => match store.get_canonical_block_hash_sync(n) {
                            Ok(Some(h)) => match store.get_block_header_by_hash(h) {
                                Ok(hdr) => hdr,
                                Err(lookup_err) => {
                                    error!(
                                        canon_num = n,
                                        canon_hash = %h,
                                        error = %lookup_err,
                                        "Storage error reading canonical header during FCU rollback"
                                    );
                                    None
                                }
                            },
                            Ok(None) => None,
                            Err(lookup_err) => {
                                error!(
                                    canon_num = n,
                                    error = %lookup_err,
                                    "Storage error reading canonical hash during FCU rollback"
                                );
                                None
                            }
                        },
                        Err(lookup_err) => {
                            error!(
                                error = %lookup_err,
                                "Storage error reading latest canonical height during FCU rollback"
                            );
                            None
                        }
                    };
                    if let Some(canon_hdr) = canon_fallback {
                        if let Err(restore_err) = blockchain.reconcile_v2_state_to_block(&canon_hdr)
                        {
                            warn!(
                                prev_num,
                                prev_hash = %prev_hash,
                                canon_num = canon_hdr.number,
                                canon_hash = %canon_hdr.hash(),
                                error = %restore_err,
                                "Failed to restore previous or canonical EthrexDB v2 head after failed forkchoice persistence"
                            );
                        }
                    } else {
                        warn!(
                            prev_num,
                            prev_hash = %prev_hash,
                            "Failed to restore previous EthrexDB v2 head after failed forkchoice persistence (no canonical fallback header)"
                        );
                    }
                }
            }
        }
        if matches!(
            &err,
            StoreError::Custom(msg) if msg.starts_with("ethrexdb v2 FCU state unreachable:")
        ) {
            return Err(InvalidForkChoice::StateNotReachable);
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

    if store.is_inline_merkle_v2() {
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.journal_length.set(0);
        return;
    }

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

/// Rejects an unknown finalized block: it cannot belong to the chain of a VALID head
/// (execution-apis paris.md, engine_forkchoiceUpdatedV1, point 5). Called only once the head
/// is known to be VALID, so a head that cannot be validated yet answers SYNCING instead
/// (point 9). With a non-zero safe hash, `check_order` has rejected it already.
fn check_finalized_block_known(
    finalized_hash: H256,
    finalized_res: &Option<BlockHeader>,
) -> Result<(), InvalidForkChoice> {
    if !finalized_hash.is_zero() && finalized_res.is_none() {
        return Err(InvalidForkChoice::ElementNotFound(
            ForkChoiceElement::Finalized,
        ));
    }
    Ok(())
}

/// Rejects a finalized or safe block that is not on the chain a reorg's replay makes
/// canonical: the canonical blocks up to `pivot_number`, then `branch` (the replayed blocks
/// below the head, as `find_link_with_canonical_chain` returns them) and the head. The
/// headers are read once the replay is done, and a header of another branch can be stored
/// while it runs, so a block is on that chain only if its hash is the chain's at its height.
fn check_finality_on_replayed_chain(
    store: &Store,
    pivot_number: BlockNumber,
    branch: &[(BlockNumber, H256)],
    head: (BlockNumber, H256),
    finalized: (H256, Option<&BlockHeader>),
    safe: (H256, Option<&BlockHeader>),
) -> Result<(), InvalidForkChoice> {
    for (element, (hash, header)) in [
        (ForkChoiceElement::Finalized, finalized),
        (ForkChoiceElement::Safe, safe),
    ] {
        let Some(header) = header else {
            continue;
        };
        let block = (header.number, hash);
        let on_chain = if header.number <= pivot_number {
            is_canonical(store, header.number, hash)?
        } else {
            block == head || branch.contains(&block)
        };
        if !on_chain {
            return Err(InvalidForkChoice::Disconnected(
                ForkChoiceElement::Head,
                element,
            ));
        }
    }
    Ok(())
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
/// 7. **`AbortReorgGuard` undoes the pass on any failure.**
///    An `AbortReorgGuard` is armed immediately after overlay install. On any error
///    (side-chain execution failure, missing block body, a finalized or safe block off
///    the replayed chain, fork-choice update error, or panic via unwinding) the guard
///    calls `Store::abort_reorg`, discarding the overlay and any partial new-chain layers
///    and putting back the layers of the current chain, which goes on from its head. The
///    replayed blocks lose their state, so they are recorded as they were before the
///    replay: receipts and `ACCEPTED` markers go back too.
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
    let res = match apply_fork_choice_with_hook(
        store,
        head_hash,
        head.filter(|head| head.hash() == head_hash),
        safe_hash,
        finalized_hash,
        max_reorg_depth,
        Some(blockchain),
        true,
        None,
    )
    .await
    {
        Ok(header) => Ok(header),
        Err(InvalidForkChoice::StateNotReachable) => {
            info!(%head_hash, "head state not reachable from disk; attempting deep-reorg apply");
            deep_reorg(
                blockchain,
                head_hash,
                safe_hash,
                finalized_hash,
                max_reorg_depth,
                false,
                None,
            )
            .await
        }
        // A head main would have accepted on its reachable root: execute its branch, and
        // if no state to execute it on can be recovered, answer that, not a reason to sync.
        // Only the direct replay is tried: the journal overlay path would take the current
        // chain's in-memory layers out of use while the branch is replayed, which main,
        // never executing it, did not do. Any outcome that would start a sync is answered as
        // `UnexecutedHead` instead.
        Err(InvalidForkChoice::UnexecutedHead) => match deep_reorg(
            blockchain,
            head_hash,
            safe_hash,
            finalized_hash,
            max_reorg_depth,
            true,
            None,
        )
        .await
        {
            Err(InvalidForkChoice::StateNotReachable | InvalidForkChoice::Syncing) => {
                Err(InvalidForkChoice::UnexecutedHead)
            }
            other => other,
        },
        Err(e) => Err(e),
    };
    if res.is_ok() {
        blockchain.retry_pending_witness_handoff_async(store).await;
    }
    res
}

/// Cancellation-safe `Arc<Blockchain>` variant of [`apply_fork_choice_with_deep_reorg_given_head`]
/// for Auth-RPC callers: runs the fast shallow FCU path directly with zero spawn overhead, and
/// only when a deep reorg is required acquires `store.lock_fcu()` BEFORE spawning and transfers
/// BOTH `rpc_fcu_guard` and `store_fcu_guard` into the owned `tokio::spawn` task. Dropping or
/// cancelling the awaiting RPC future even before the child task's first poll therefore keeps
/// both RPC serialization and store FCU serialization held until `reorg_apply_deep` finishes
/// (including `ReorgGuard` release and failure cleanup), preventing any newer FCU from
/// reordering ahead of the detached deep reorg.
/// Returns `Ok((fcu_result, rpc_fcu_guard))` for BOTH shallow and deep outcomes (success or
/// error) so the caller keeps `rpc_fcu_guard` held through error classification and
/// `sync_to_fcu_head` target registration. Only returns outer `Err` if the spawned deep-reorg
/// task itself panicked.
pub async fn apply_fork_choice_with_deep_reorg_given_head_arc(
    blockchain: Arc<Blockchain>,
    rpc_fcu_guard: tokio::sync::OwnedMutexGuard<()>,
    head_hash: H256,
    head: Option<BlockHeader>,
    safe_hash: H256,
    finalized_hash: H256,
) -> Result<
    (
        Result<BlockHeader, InvalidForkChoice>,
        tokio::sync::OwnedMutexGuard<()>,
    ),
    InvalidForkChoice,
> {
    apply_fork_choice_with_deep_reorg_given_head_arc_with_deadline(
        blockchain,
        rpc_fcu_guard,
        head_hash,
        head,
        safe_hash,
        finalized_hash,
        None,
    )
    .await
}

/// Like [`apply_fork_choice_with_deep_reorg_given_head_arc`], bounding every `Store::lock_fcu()`
/// acquisition by `store_lock_deadline` so Auth-RPC callers stay within their wait budget even
/// when a previously cancelled shallow FCU's detached commit still holds the store FCU lock.
pub async fn apply_fork_choice_with_deep_reorg_given_head_arc_with_deadline(
    blockchain: Arc<Blockchain>,
    rpc_fcu_guard: tokio::sync::OwnedMutexGuard<()>,
    head_hash: H256,
    head: Option<BlockHeader>,
    safe_hash: H256,
    finalized_hash: H256,
    store_lock_deadline: Option<tokio::time::Instant>,
) -> Result<
    (
        Result<BlockHeader, InvalidForkChoice>,
        tokio::sync::OwnedMutexGuard<()>,
    ),
    InvalidForkChoice,
> {
    if blockchain.is_reorg_in_progress() {
        return Ok((Err(InvalidForkChoice::Syncing), rpc_fcu_guard));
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
        Some(blockchain.as_ref()),
        true,
        store_lock_deadline,
    )
    .await
    {
        Ok(header) => {
            // Non-blocking wakeup so deadline-sensitive RPC FCUs never wait on an extra
            // `store.lock_fcu().await` while holding `rpc_fcu_guard` (P2-R3-01).
            blockchain.notify_witness_handoff_if_pending();
            Ok((Ok(header), rpc_fcu_guard))
        }
        Err(err @ (InvalidForkChoice::StateNotReachable | InvalidForkChoice::UnexecutedHead)) => {
            let direct_only = matches!(err, InvalidForkChoice::UnexecutedHead);
            if !direct_only {
                info!(%head_hash, "head state not reachable from disk; attempting deep-reorg apply");
            }
            // Acquire `store.lock_fcu()` BEFORE spawning and transfer BOTH owned guards into the
            // child task so cancellation between `tokio::spawn` and the child's first poll can
            // neither release RPC FCU ordering nor allow a newer FCU to commit ahead of us.
            let store_fcu_guard = match acquire_store_fcu_guard(store, store_lock_deadline).await {
                Ok(guard) => guard,
                Err(e) => return Ok((Err(e), rpc_fcu_guard)),
            };
            if store.is_fcu_state_indeterminate() {
                return Ok((
                    Err(InvalidForkChoice::StoreError(StoreError::Custom(
                        "canonical forkchoice state is indeterminate after prior ambiguous commit; restart required"
                            .to_string(),
                    ))),
                    rpc_fcu_guard,
                ));
            }
            if blockchain.is_reorg_in_progress() {
                let busy = if direct_only {
                    InvalidForkChoice::UnexecutedHead
                } else {
                    InvalidForkChoice::Syncing
                };
                return Ok((Err(busy), rpc_fcu_guard));
            }
            tokio::spawn(async move {
                let res = deep_reorg(
                    blockchain.as_ref(),
                    head_hash,
                    safe_hash,
                    finalized_hash,
                    max_reorg_depth,
                    direct_only,
                    Some(store_fcu_guard),
                )
                .await;
                let res = if direct_only {
                    match res {
                        Err(InvalidForkChoice::StateNotReachable | InvalidForkChoice::Syncing) => {
                            Err(InvalidForkChoice::UnexecutedHead)
                        }
                        other => other,
                    }
                } else {
                    res
                };
                if res.is_ok() {
                    blockchain.notify_witness_handoff_if_pending();
                }
                (res, rpc_fcu_guard)
            })
            .await
            .map_err(|err| {
                InvalidForkChoice::StoreError(StoreError::Custom(format!(
                    "deep-reorg task join error: {err}"
                )))
            })
        }
        Err(e) => Ok((Err(e), rpc_fcu_guard)),
    }
}

/// Runs [`reorg_apply_deep`]. A pass that rejects its head after replaying the branch undoes
/// the replay; if that fails, the store may not be as it was before the update, so the answer
/// is the storage error, not the reason the head was rejected for.
async fn deep_reorg(
    blockchain: &Blockchain,
    head_hash: H256,
    safe_hash: H256,
    finalized_hash: H256,
    max_reorg_depth: Option<u64>,
    direct_only: bool,
    preacquired_fcu_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<BlockHeader, InvalidForkChoice> {
    let undo_error = OnceLock::new();
    let result = reorg_apply_deep(
        blockchain,
        head_hash,
        safe_hash,
        finalized_hash,
        max_reorg_depth,
        direct_only,
        preacquired_fcu_guard,
        &undo_error,
    )
    .await;
    match undo_error.into_inner() {
        Some(error) => {
            error!(%head_hash, ?result, "deep-reorg: the rejected head's replay was not undone");
            Err(InvalidForkChoice::StoreError(error))
        }
        None => result,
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
///
/// `undo_error` is set if the pass fails after the overlay is installed and undoing it fails
/// too: see [`deep_reorg`], which calls this.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "info", skip_all, fields(namespace = "deep_reorg"))]
async fn reorg_apply_deep(
    blockchain: &Blockchain,
    head_hash: H256,
    safe_hash: H256,
    finalized_hash: H256,
    max_reorg_depth: Option<u64>,
    direct_only: bool,
    preacquired_fcu_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    undo_error: &OnceLock<StoreError>,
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
    let fcu_guard = match preacquired_fcu_guard {
        Some(guard) => guard,
        None => store.lock_fcu().await,
    };
    if store.is_fcu_state_indeterminate() {
        return Err(InvalidForkChoice::StoreError(StoreError::Custom(
            "canonical forkchoice state is indeterminate after prior ambiguous commit; restart required"
                .to_string(),
        )));
    }
    // Revalidate Snap mode under `fcu_lock` before entering deep-reorg replay so a
    // racing Full->Snap escalation cannot collide with deep-reorg overlay mutation.
    if store.is_snap_sync_active() {
        return Err(InvalidForkChoice::Syncing);
    }
    // Keep EthrexDB durable checkpoints from sealing blocks this pass unwinds or replays onto.
    // Taken before any EthrexDB branch lock, which the checkpoint in progress may wait for.
    let _checkpoint_pause = store.pause_inline_merkle_v2_checkpoints().await?;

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
    // journal overlay goes in: once it is, the state of the current chain's head cannot be
    // read until the reorg ends. A body this node lacks is missing data, found without
    // replaying anything: report the missing bodies (the Engine API answers SYNCING and
    // fetches them) and leave the state as it is.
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
    // drain any queued persistence commits BEFORE sampling the journal edge `D` so `edge`,
    // `canonical_hashes`, the constructed overlay, and `reorg_marker` all refer to the same
    // post-drain disk edge (and with witness requests out, no new one can move the disk
    // under the replay before its head is published).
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
                    Some(pivot_header) => {
                        let extendable = store.can_extend_block_state(&pivot_header)?;
                        if extendable && store.is_inline_merkle_v2() {
                            let latest_num = store.get_latest_block_number()?;
                            let canon_hdr = match store.get_canonical_block_hash_sync(latest_num)? {
                                Some(h) => store.get_block_header_by_hash(h)?,
                                None => None,
                            };
                            match canon_hdr {
                                Some(canon_hdr) => store.can_restore_canonical_after_displacement(
                                    &canon_hdr,
                                    &pivot_header,
                                )?,
                                None => true,
                            }
                        } else {
                            extendable
                        }
                    }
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
            let persist_err_epoch = store.persistence_error_epoch();
            let v2_stashed_undo = if store.is_inline_merkle_v2() {
                let _v2_guard = store.lock_v2_branch_mutation()?;
                let v2_gen_before = store.inline_merkle_v2_generation();
                store
                    .inline_merkle_v2_head_block()
                    .map(|prev| (v2_gen_before, prev))
            } else {
                None
            };
            let stashed_branch_hashes: Vec<H256> = store
                .get_canonical_block_hash_sync(pivot_number)?
                .into_iter()
                .chain(replay_iter.iter().map(|&(_, h)| h))
                .collect();
            let restore_v2_stashed_branch = |undo: Option<(u64, (u64, H256, H256))>| {
                if let Some((v2_gen_before, (prev_num, prev_hash, prev_root))) = undo
                    && prev_hash != H256::zero()
                    && let Ok(_v2_guard) = store.lock_v2_branch_mutation()
                    && store.inline_merkle_v2_generation() == v2_gen_before
                    && let Some(cur_head) = store.inline_merkle_v2_head_block()
                    && cur_head != (prev_num, prev_hash, prev_root)
                    && stashed_branch_hashes.contains(&cur_head.1)
                {
                    let prev_restored = match store.get_block_header_by_hash(prev_hash) {
                        Ok(Some(prev_header)) => blockchain
                            .reconcile_v2_state_to_block(&prev_header)
                            .inspect_err(|err| {
                                warn!(
                                    prev_num,
                                    prev_hash = %prev_hash,
                                    error = %err,
                                    "Failed to restore previous EthrexDB v2 head after failed stashed-branch replay"
                                );
                            })
                            .is_ok(),
                        Ok(None) => false,
                        Err(lookup_err) => {
                            error!(
                                prev_num,
                                prev_hash = %prev_hash,
                                error = %lookup_err,
                                "Storage error reading previous EthrexDB v2 header during stashed-branch rollback"
                            );
                            false
                        }
                    };
                    if !prev_restored {
                        let canon_fallback = match store.get_latest_block_number() {
                            Ok(n) => match store.get_canonical_block_hash_sync(n) {
                                Ok(Some(h)) => match store.get_block_header_by_hash(h) {
                                    Ok(hdr) => hdr,
                                    Err(lookup_err) => {
                                        error!(
                                            canon_num = n,
                                            canon_hash = %h,
                                            error = %lookup_err,
                                            "Storage error reading canonical header during stashed-branch rollback"
                                        );
                                        None
                                    }
                                },
                                Ok(None) => None,
                                Err(lookup_err) => {
                                    error!(
                                        canon_num = n,
                                        error = %lookup_err,
                                        "Storage error reading canonical hash during stashed-branch rollback"
                                    );
                                    None
                                }
                            },
                            Err(lookup_err) => {
                                error!(
                                    error = %lookup_err,
                                    "Storage error reading latest canonical height during stashed-branch rollback"
                                );
                                None
                            }
                        };
                        if let Some(canon_hdr) = canon_fallback {
                            if let Err(restore_err) =
                                blockchain.reconcile_v2_state_to_block(&canon_hdr)
                            {
                                warn!(
                                    prev_num,
                                    prev_hash = %prev_hash,
                                    canon_num = canon_hdr.number,
                                    canon_hash = %canon_hdr.hash(),
                                    error = %restore_err,
                                    "Failed to restore previous or canonical EthrexDB v2 head after failed stashed-branch replay"
                                );
                            }
                        } else {
                            warn!(
                                prev_num,
                                prev_hash = %prev_hash,
                                "Failed to restore previous EthrexDB v2 head after failed stashed-branch replay (no canonical fallback header)"
                            );
                        }
                    }
                }
            };
            let handle = tokio::runtime::Handle::current();
            if let Err(err) = std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .name("side-branch-replay".to_string())
                    .stack_size(DEEP_REORG_REPLAY_STACK_SIZE)
                    .spawn_scoped(scope, move || {
                        run_reorg_replay(&handle, blockchain, store, replay_iter)
                    })
                    .map_err(|e| {
                        error!(error = %e, "side-branch: failed to spawn replay thread");
                        InvalidForkChoice::StoreError(StoreError::Custom(format!(
                            "side-branch: failed to spawn replay thread: {e}"
                        )))
                    })?
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            }) {
                restore_v2_stashed_branch(v2_stashed_undo);
                return Err(err);
            }
            // Drain replay-submitted asynchronous persistence (and verify no deferred error
            // occurred since `persist_err_epoch`) BEFORE committing canonical mappings.
            if let Err(err) = store
                .wait_for_persistence_idle_since(persist_err_epoch)
                .await
            {
                restore_v2_stashed_branch(v2_stashed_undo);
                return Err(err.into());
            }

            if store.is_inline_merkle_v2() {
                // Single-block competing sibling replay validates via non-publishing `begin_branch`
                // preview without displacing the active EthrexDB head; materialize exact `head`
                // before publishing canonical metadata.
                let reconcile_res = {
                    let _v2_guard = store.lock_v2_branch_mutation()?;
                    if !store.inline_merkle_v2_can_extend_block(
                        head.number,
                        head_hash,
                        head.state_root,
                    ) {
                        blockchain.reconcile_v2_state_to_block(&head)
                    } else {
                        Ok(())
                    }
                };
                if let Err(err) = reconcile_res {
                    warn!(
                        head_block = %head_hash,
                        head_number = head.number,
                        error = %err,
                        "Failed to materialize EthrexDB v2 head after stashed-branch replay"
                    );
                    restore_v2_stashed_branch(v2_stashed_undo);
                    return Err(InvalidForkChoice::StateNotReachable);
                }
            }

            // A payload already in flight when this pass claimed the reorg slot can still
            // commit while the replay runs and move the disk past the pivot. Publish the
            // head only if its state is still reachable. Otherwise nothing is published to
            // forkchoice (the replayed blocks and their state stay staged), and the update
            // is put off (SYNCING, no sync): the replay itself succeeded, which on
            // main published the head without a sync, and the retry takes the path that
            // now applies.
            if !store.can_extend_block_state(&head)? {
                warn!(%head_hash, "side-branch: head state unreachable after direct replay");
                restore_v2_stashed_branch(v2_stashed_undo);
                return Err(InvalidForkChoice::ReorgDeferred);
            }

            #[cfg(any(test, feature = "testing"))]
            run_after_reorg_replay_hook(store);
            let safe_res = if !safe_hash.is_zero() {
                match store.get_block_header_by_hash(safe_hash) {
                    Ok(h) => h,
                    Err(err) => {
                        restore_v2_stashed_branch(v2_stashed_undo);
                        return Err(err.into());
                    }
                }
            } else {
                None
            };
            let finalized_res = if !finalized_hash.is_zero() {
                match store.get_block_header_by_hash(finalized_hash) {
                    Ok(h) => h,
                    Err(err) => {
                        restore_v2_stashed_branch(v2_stashed_undo);
                        return Err(err.into());
                    }
                }
            } else {
                None
            };
            // The head is VALID now that it has been executed.
            if let Err(err) =
                check_finalized_block_known(finalized_hash, &finalized_res).and_then(|()| {
                    check_finality_on_replayed_chain(
                        store,
                        pivot_number,
                        &new_canonical_blocks,
                        (head.number, head_hash),
                        (finalized_hash, finalized_res.as_ref()),
                        (safe_hash, safe_res.as_ref()),
                    )
                })
            {
                restore_v2_stashed_branch(v2_stashed_undo);
                return Err(err);
            }
            let (on_stream_committed, stream_notified) = make_stream_commit_callback(
                blockchain.stream_hub(),
                store,
                None,
                pivot_number,
                (head.number, head_hash),
                &new_canonical_blocks,
            );
            let (saved_gen, saved_pending) =
                blockchain.invalidate_fcu_pool_maintenance_returning_pending();
            if let Err(err) = store
                .forkchoice_update_locked_with_marker_callback_and_stream(
                    fcu_guard,
                    new_canonical_blocks,
                    head.number,
                    head_hash,
                    safe_res.map(|h| h.number),
                    finalized_res.map(|h| h.number),
                    None,
                    None,
                    None,
                    on_stream_committed,
                    stream_notified,
                )
                .await
            {
                if let Some(prev_work) = saved_pending {
                    blockchain.restore_fcu_pool_maintenance_if_unchanged(saved_gen, prev_work);
                }
                let safe_to_undo = match store.durable_canonical_head_hash().await {
                    Ok(committed) => committed != Some(head_hash),
                    Err(read_err) => {
                        error!(
                            head_block = %head_hash,
                            error = %read_err,
                            "Storage error reading durable canonical head after failed stashed-branch FCU; skipping EthrexDB v2 undo"
                        );
                        false
                    }
                };
                if safe_to_undo {
                    restore_v2_stashed_branch(v2_stashed_undo);
                }
                if matches!(
                    &err,
                    StoreError::Custom(msg) if msg.starts_with("ethrexdb v2 FCU state unreachable:")
                ) {
                    return Err(InvalidForkChoice::StateNotReachable);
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

    // Keep disk commits quiesced across overlay installation, deep replay, and canonical
    // publication so a replacement block reproducing the old `safe_commit_root` can never
    // trigger premature disk reconciliation (wiping old `STATE_HISTORY` entries needed to build
    // `DeepReorgMarker` or surviving a replay abort). Declared BEFORE `abort_guard` so on any
    // failure/abort, `abort_guard` aborts the overlay first and `quiesce_guard` restores
    // `prev_root` second.
    let quiesce_guard = store.quiesce_safe_commits_for_reorg(&fcu_guard).await?;

    // What the replay's blocks had recorded of their execution before it, for a pass that
    // does not publish them.
    let replayed: Arc<ExecutionRecords> = store
        .execution_records(replay_iter.iter().map(|&(_, hash)| hash))?
        .into();

    // Install the overlay while re-verifying under `persist_gate` that `STATE_HISTORY`'s
    // highest edge is still `edge`. On failure the existing cache stays intact; only explicit
    // journal/state unavailability maps to `StateNotReachable`, while storage I/O, lock, and
    // journal decode/corruption failures propagate as `InvalidForkChoice::StoreError`.
    store
        .install_overlay_for_reorg_at_current_edge(edge, to_block, &canonical_hashes)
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

    // From this point on, any error must put back the current chain's layers and the
    // replayed blocks' records; a half-installed overlay + partial new-chain layers would
    // leak into subsequent FCU evaluations, and the current head's state would stay
    // unreadable. The guard calls `abort_deep_reorg` on drop unless `disarm()` is called
    // below after success.
    let mut abort_guard = AbortReorgGuard::new(store, blockchain, replayed.clone(), undo_error);

    // Run the replay on a dedicated large-stack thread: block execution (EVM +
    // trie merkleization) recurses deeply, and tokio worker threads have small
    // stacks — executing a long side chain inline overflows the worker stack
    // (marginal and layout-dependent in debug builds). The thread is scoped, so
    // borrows stay local; the FCU task blocks on it exactly as it did on the
    // inline loop.
    let persist_err_epoch = store.persistence_error_epoch();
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
                InvalidForkChoice::StoreError(StoreError::Custom(format!(
                    "deep-reorg: failed to spawn replay thread: {e}"
                )))
            })?
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })?;
    // Drain replay-submitted asynchronous persistence while `abort_guard` is still armed so
    // any trie phase-1 / flush failure aborts the overlay and surfaces as an internal error
    // instead of publishing canonical mappings and answering VALID.
    store
        .wait_for_persistence_idle_since(persist_err_epoch)
        .await?;

    #[cfg(any(test, feature = "testing"))]
    run_after_reorg_replay_hook(store);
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

    // Final soundness guard before committing the deep reorg: verify that the requested head's
    // post-state root is actually extendable (never publish `VALID` for an unavailable state root,
    // even if a historical aggregate journal entry skipped an intermediate state root).
    if !store.can_extend_state_root(head.state_root)? {
        warn!(
            head_number = head.number,
            head_hash = %format!("{head_hash:#x}"),
            state_root = %format!("{:#x}", head.state_root),
            "deep-reorg: target head state root is not extendable after overlay/replay; aborting to SYNCING"
        );
        return Err(InvalidForkChoice::Syncing);
    }

    // The head is VALID now that it has been executed. Rejecting it drops `abort_guard`,
    // which undoes the replay.
    check_finalized_block_known(finalized_hash, &finalized_res)?;
    check_finality_on_replayed_chain(
        store,
        pivot_number,
        &new_canonical_blocks,
        (head.number, head_hash),
        (finalized_hash, finalized_res.as_ref()),
        (safe_hash, safe_res.as_ref()),
    )?;
    let (on_stream_committed, stream_notified) = make_stream_commit_callback(
        blockchain.stream_hub(),
        store,
        None,
        pivot_number,
        (head.number, head_hash),
        &new_canonical_blocks,
    );

    // Invalidate any in-flight mempool maintenance right before committing the reorged head,
    // restoring any pending sweep if the DB commit fails.
    let (saved_gen, saved_pending) = blockchain.invalidate_fcu_pool_maintenance_returning_pending();

    // Transfer overlay abort responsibility into the cancellation-safe blocking commit task
    // (which keeps `fcu_guard` held until DB completion + abort/preserve resolution) so
    // dropping this FCU future mid-commit can neither abort an already-committed overlay nor
    // release `fcu_lock` before `abort_reorg` finishes on a failed commit.
    abort_guard.disarm();
    let store_for_abort = store.clone();
    let rollback_error = Arc::new(OnceLock::new());
    let rollback_error_slot = rollback_error.clone();
    let on_commit_finished: Box<dyn FnOnce(bool) + Send + 'static> = Box::new(move |succeeded| {
        if succeeded {
            store_for_abort.release_displaced_layers();
        } else if let Err(error) = abort_deep_reorg(&store_for_abort, &replayed) {
            let _ = rollback_error_slot.set(error);
        }
    });

    let _stream_arm_guard = (on_stream_committed.is_some() || stream_notified).then(|| {
        store.arm_locked_fcu_stream_notification(&fcu_guard, on_stream_committed, stream_notified)
    });

    if let Err(err) = store
        .forkchoice_update_locked_with_marker_and_callback(
            fcu_guard,
            new_canonical_blocks,
            head.number,
            head_hash,
            safe_res.map(|h| h.number),
            finalized_res.map(|h| h.number),
            Some(reorg_marker),
            Some(on_commit_finished),
            Some(quiesce_guard),
        )
        .await
    {
        blockchain.clear_flat_state_cache();
        if let Some(prev_work) = saved_pending {
            blockchain.restore_fcu_pool_maintenance_if_unchanged(saved_gen, prev_work);
        }
        // If the replay was not undone either, the store is not as it was before the update:
        // the answer says so.
        let err = match rollback_error.get() {
            Some(rollback_err) => StoreError::Custom(format!(
                "canonical commit failed ({err}); deep-reorg rollback also failed ({rollback_err})"
            )),
            None => err,
        };
        return Err(err.into());
    }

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

#[cfg(any(test, feature = "testing"))]
tokio::task_local! {
    static AFTER_REORG_REPLAY: Box<dyn Fn(&Store) + Send + Sync>;
}

/// Runs the forkchoice update `update` with `hook` called on the store once the update has
/// replayed a reorg's blocks, right before it reads the safe and finalized blocks it
/// publishes, so a test can write to the store there as a request served during the replay
/// would. Only an update whose reorg runs on the calling task, as
/// [`apply_fork_choice_with_deep_reorg`]'s does, calls it. Not compiled into production
/// builds.
#[cfg(any(test, feature = "testing"))]
pub async fn with_after_reorg_replay_hook<T>(
    hook: impl Fn(&Store) + Send + Sync + 'static,
    update: impl std::future::Future<Output = T>,
) -> T {
    AFTER_REORG_REPLAY.scope(Box::new(hook), update).await
}

#[cfg(any(test, feature = "testing"))]
fn run_after_reorg_replay_hook(store: &Store) {
    // Outside `with_after_reorg_replay_hook` there is no hook to run.
    let _ = AFTER_REORG_REPLAY.try_with(|hook| hook(store));
}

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

/// Verifies that a locally stored side-chain block body still matches its stored header's
/// commitments (`transactions_root`, `withdrawals_root`, `ommers`) BEFORE executing the block.
///
/// Side-chain bodies in local storage had their commitments derived or validated at ingest, so
/// a mismatch here proves local database corruption rather than consensus invalidity of the
/// header — returning `InvalidForkChoice::StoreError` (Engine `-32603`) instead of letting
/// downstream execution/pre-execution checks (e.g. `BlobGasUsedMismatch` when a blob tx was
/// dropped from a corrupted stored body) misclassify it as `InvalidAncestor` (Engine `INVALID`).
fn validate_stored_replay_body(
    number: BlockNumber,
    block_hash: BlockHash,
    block: &ethrex_common::types::Block,
) -> Result<(), InvalidForkChoice> {
    check_stored_header(number, block_hash, &block.header)?;
    if let Err(body_err) = ethrex_common::types::validate_block_body(
        &block.header,
        &block.body,
        &ethrex_crypto::NativeCrypto,
    ) {
        error!(
            %number,
            %block_hash,
            error = %body_err,
            "deep-reorg: stored side-chain block body failed commitment check"
        );
        return Err(InvalidForkChoice::StoreError(StoreError::Custom(format!(
            "corrupted stored side-chain block body #{number} ({block_hash:#x}): {body_err}"
        ))));
    }
    Ok(())
}

/// Checks that a stored header is the one its key says. The store takes the hash from the key, so
/// `header.hash()` does not tell.
fn check_stored_header(
    number: BlockNumber,
    block_hash: BlockHash,
    header: &BlockHeader,
) -> Result<(), InvalidForkChoice> {
    let computed = header.compute_block_hash(&ethrex_crypto::NativeCrypto);
    if computed == block_hash && header.number == number {
        return Ok(());
    }
    error!(%number, %block_hash, %computed, found = header.number, "deep-reorg: a stored header is damaged");
    Err(InvalidForkChoice::StoreError(StoreError::Custom(format!(
        "corrupted stored header #{number} ({block_hash:#x}): it is #{} ({computed:#x})",
        header.number
    ))))
}

/// Checks the stored headers that the execution of a block reads: its parent, and as many before
/// that as `BLOCKHASH` reaches. If one is damaged, a block that fails can be valid.
fn check_stored_ancestors(
    store: &Store,
    number: BlockNumber,
    mut parent_hash: BlockHash,
) -> Result<(), InvalidForkChoice> {
    for ancestor in (number.saturating_sub(256)..number).rev() {
        // Not all are there after a snap sync. The execution fails in another way without them.
        let Some(header) = store.get_block_header_by_hash(parent_hash)? else {
            break;
        };
        check_stored_header(ancestor, parent_hash, &header)?;
        parent_hash = header.parent_hash;
    }
    Ok(())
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
) -> Result<(), InvalidForkChoice> {
    #[cfg(feature = "metrics")]
    let mut first_block = true;
    let mut replay = replay_iter.into_iter();
    while let Some((number, block_hash)) = replay.next() {
        let mut block = match handle.block_on(store.get_block_by_hash(block_hash))? {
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
        ethrex_common::types::normalize_legacy_withdrawals(&block.header, &mut block.body);
        validate_stored_replay_body(number, block_hash, &block)?;
        let parent_hash = block.header.parent_hash;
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
            // on the new chain; normalize PoW ancestors to zero per Engine API.
            let error = map_chain_error_for_fcu(e, engine_latest_valid_hash(store, parent_hash));
            if matches!(error, InvalidForkChoice::InvalidAncestor(_)) {
                check_stored_ancestors(store, number, parent_hash)?;
                let descendants = replay.collect();
                handle.block_on(record_invalid_branch(
                    store,
                    block_hash,
                    descendants,
                    parent_hash,
                ));
            }
            return Err(error);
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

/// Records a side-chain block whose replay proved it invalid, and the blocks replayed after it,
/// as `engine_newPayload` does: the next payload on that branch is answered `INVALID` instead of
/// being stashed, and the next update to it does not replay it all again.
///
/// Such a record outlives the request and rejects the branch for good. So it is only made for a
/// block that this node never executed: one that it did validate and that fails now, as when the
/// node returns to a chain that it left, tells of a wrongly rebuilt state, not of a bad block.
async fn record_invalid_branch(
    store: &Store,
    bad_block: BlockHash,
    descendants: Vec<(BlockNumber, BlockHash)>,
    latest_valid: BlockHash,
) {
    let recorded = async {
        if !store.try_is_block_stashed_accepted(bad_block)? {
            warn!(%bad_block, "deep-reorg: a block that was not stashed unexecuted failed its replay; not recording it as invalid");
            return Ok(());
        }
        let mut invalid = vec![bad_block];
        for (number, hash) in descendants {
            // The links were read from the stored headers. After a damaged one they prove nothing.
            let linked = store.get_block_header_by_hash(hash)?.is_some_and(|header| {
                check_stored_header(number, hash, &header).is_ok()
                    && invalid.last() == Some(&header.parent_hash)
            });
            if !linked {
                break;
            }
            invalid.push(hash);
        }
        store
            .set_latest_valid_ancestors(invalid, latest_valid)
            .await?;
        if let Some(block) = store.get_block_by_hash(bad_block).await? {
            store.add_bad_block(block).await?;
        }
        Ok::<_, StoreError>(())
    };
    // The answer is INVALID either way. Without the record the branch is replayed again.
    if let Err(error) = recorded.await {
        error!(%bad_block, %error, "deep-reorg: failed to record an invalid branch");
    }
}

/// Undoes a deep-reorg pass that does not publish its head: puts back the current chain's
/// layers ([`Store::abort_reorg`]), then the execution records its blocks had before the
/// pass replayed them (`replayed`), as the state it gave them is gone. Does both even if the
/// first fails, and returns the first error.
fn abort_deep_reorg(store: &Store, replayed: &ExecutionRecords) -> Result<(), StoreError> {
    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.deep_reorg_aborts_total.inc();
        METRICS_REORG.overlay_entries.set(0);
        METRICS_REORG.overlay_bytes.set(0);
    );
    let layers = store
        .abort_reorg()
        .inspect_err(|e| error!(error = %e, "deep-reorg: abort_reorg failed"));
    let records = store.restore_execution_records(replayed).inspect_err(
        |e| error!(error = %e, "deep-reorg: restoring the replayed blocks' records failed"),
    );
    layers.and(records)
}

/// RAII guard that calls [`abort_deep_reorg`] on drop, unless [`disarm`](Self::disarm) is
/// called first.
///
/// Armed by [`reorg_apply_deep`] immediately after `install_overlay_for_reorg`
/// succeeds, so any subsequent failure (side-chain execution error, missing
/// block body, fork-choice update error, panic via unwinding) leaves the
/// store as it was for the next FCU.
struct AbortReorgGuard<'a> {
    store: &'a Store,
    /// Its flat state cache followed the replayed branch, which the abort drops.
    blockchain: &'a Blockchain,
    replayed: Arc<ExecutionRecords>,
    /// Where the error is left if [`abort_deep_reorg`] fails.
    undo_error: &'a OnceLock<StoreError>,
    armed: bool,
}

impl<'a> AbortReorgGuard<'a> {
    fn new(
        store: &'a Store,
        blockchain: &'a Blockchain,
        replayed: Arc<ExecutionRecords>,
        undo_error: &'a OnceLock<StoreError>,
    ) -> Self {
        Self {
            store,
            blockchain,
            replayed,
            undo_error,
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
            if self.store.is_fcu_state_indeterminate() {
                error!(
                    "AbortReorgGuard: canonical commit outcome is indeterminate; skipping abort_reorg to avoid tearing down a possibly-committed deep-reorg overlay"
                );
                return;
            }
            if let Err(error) = abort_deep_reorg(self.store, &self.replayed) {
                let _ = self.undo_error.set(error);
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
        InstallOverlayError::Store(StoreError::StateUnavailable(_))
        | InstallOverlayError::Unreachable(_) => InvalidForkChoice::StateNotReachable,
        InstallOverlayError::Store(error) => InvalidForkChoice::StoreError(error),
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
/// - Stored-body commitment failures (`InvalidBlock(InvalidBody(_))`) -> `StoreError` because
///   `run_reorg_replay` reads bodies from local storage whose commitments were already derived
///   or validated at ingest; a mismatch on replay indicates local DB corruption, not consensus
///   invalidity of the header (so Engine API returns `-32603` internal error, never `INVALID`).
/// - Consensus invalidity (`InvalidBlock` other than `InvalidBody`, `InvalidTransaction`, or
///   non-local `EvmError`) -> `InvalidAncestor(last_valid_hash)` so the Engine API responds
///   `INVALID` with the normalized `latestValidHash`.
/// - Recoverable missing state (`ParentNotFound`, `ParentStateNotFound`, `UnknownPayload`,
///   `EvmError::MissingState`, `StoreError::StateUnavailable`) -> `StateNotReachable` so
///   the Engine API responds `SYNCING`.
/// - Local storage, trie, RLP/decoding, and internal execution failures (`StoreError`,
///   `EvmError::DB`/`Internal`/`InvalidEVM`, `TrieError`, `RLPDecodeError`,
///   `WitnessGeneration`, `Custom`) -> `StoreError` so the Engine API returns an internal
///   error rather than starting sync or reporting consensus `INVALID`.
fn map_chain_error_for_fcu(err: ChainError, last_valid_hash: H256) -> InvalidForkChoice {
    match err {
        ChainError::InvalidBlock(InvalidBlockError::InvalidBody(body_err)) => {
            InvalidForkChoice::StoreError(StoreError::Custom(format!(
                "corrupted stored side-chain block body: {body_err}"
            )))
        }
        ChainError::InvalidBlock(_) | ChainError::InvalidTransaction(_) => {
            InvalidForkChoice::InvalidAncestor(last_valid_hash)
        }
        ChainError::StoreError(StoreError::StateUnavailable(_)) => {
            InvalidForkChoice::StateNotReachable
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
        | ChainError::UnknownPayload
        | ChainError::EvmError(_) => InvalidForkChoice::StateNotReachable,
        ChainError::TrieError(trie_err) => {
            InvalidForkChoice::StoreError(StoreError::Trie(trie_err))
        }
        ChainError::RLPDecodeError(rlp_err) => {
            InvalidForkChoice::StoreError(StoreError::RLPDecode(rlp_err))
        }
        ChainError::WitnessGeneration(msg) | ChainError::Custom(msg) => {
            InvalidForkChoice::StoreError(StoreError::Custom(msg))
        }
    }
}

fn make_stream_commit_callback(
    hub: Option<&Arc<crate::streams::StreamHub>>,
    store: &Store,
    known_old_latest: Option<BlockNumber>,
    common_ancestor_number: BlockNumber,
    new_head: (BlockNumber, BlockHash),
    new_canonical_blocks: &[(BlockNumber, BlockHash)],
) -> (Option<Box<dyn FnOnce() + Send + 'static>>, bool) {
    let Some(hub) = hub else {
        return (None, false);
    };
    let old_latest = known_old_latest.or_else(|| store.get_latest_block_number().ok());
    let transition = prepare_stream_transition(
        store,
        old_latest,
        common_ancestor_number,
        new_head,
        new_canonical_blocks,
        hub.config().buffer_blocks,
    );
    match transition {
        Some(transition) => {
            let hub_clone = Arc::clone(hub);
            (
                Some(Box::new(move || {
                    hub_clone.enqueue_transition(transition);
                })),
                true,
            )
        }
        // Safe/finalized-only reaffirmation on unchanged canonical head: leave callback `None` so
        // `Store`'s unchanged-FCU fast path stays enabled, while marking `stream_notified = true`
        // so the external commit hook does not spuriously invalidate continuity.
        None => (None, true),
    }
}

/// Prepares a canonical stream transition descriptor infallibly: any missing canonical mapping,
/// storage read error, or transition whose reverted + committed block count exceeds
/// `max_transition_blocks` degrades immediately to `PendingStreamTransition::Invalidate` (fail-
/// closed for subscribers) in O(1) without copying/sorting large branches and NEVER alters FCU.
fn prepare_stream_transition(
    store: &Store,
    old_latest: Option<BlockNumber>,
    common_ancestor_number: BlockNumber,
    new_head: (BlockNumber, BlockHash),
    new_canonical_blocks: &[(BlockNumber, BlockHash)],
    max_transition_blocks: usize,
) -> Option<crate::streams::PendingStreamTransition> {
    use crate::streams::PendingStreamTransition;

    let Some(old_latest) = old_latest else {
        return Some(PendingStreamTransition::Invalidate {
            new_head: Some(new_head),
            reason: "failed to read prior canonical head height",
        });
    };

    // Bound BOTH reverted and committed branch lengths BEFORE cloning, sorting, or querying
    // canonical hashes so huge transitions degrade in O(1) on the FCU thread.
    let reorg_depth = old_latest.saturating_sub(common_ancestor_number);
    let committed_upper = new_head.0.saturating_sub(common_ancestor_number);
    if reorg_depth.saturating_add(committed_upper) > max_transition_blocks as u64
        || new_canonical_blocks.len() > max_transition_blocks.saturating_add(1)
    {
        return Some(PendingStreamTransition::Invalidate {
            new_head: Some(new_head),
            reason: "canonical transition exceeds stream buffer capacity",
        });
    }

    let expected_prev_head = match store.get_canonical_block_hash_sync(old_latest) {
        Ok(Some(hash)) => Some((old_latest, hash)),
        _ => {
            return Some(PendingStreamTransition::Invalidate {
                new_head: Some(new_head),
                reason: "missing prior canonical head hash",
            });
        }
    };

    let mut committed: Vec<(BlockNumber, BlockHash)> = new_canonical_blocks.to_vec();
    // `find_link_with_canonical_chain` returns non-canonical ancestors strictly below `new_head`,
    // whereas `forkchoice_update_locked_*` commits `new_head` alongside `new_canonical_blocks`.
    // Include `new_head` whenever it lies above the shared canonical ancestor.
    if new_head.0 > common_ancestor_number && !committed.contains(&new_head) {
        committed.push(new_head);
    }
    committed.sort_by_key(|(num, _)| *num);
    committed.dedup();
    if reorg_depth.saturating_add(committed.len() as u64) > max_transition_blocks as u64 {
        return Some(PendingStreamTransition::Invalidate {
            new_head: Some(new_head),
            reason: "canonical transition exceeds stream buffer capacity",
        });
    }

    if reorg_depth > 0 {
        let common_ancestor_hash = match store.get_canonical_block_hash_sync(common_ancestor_number)
        {
            Ok(Some(hash)) => hash,
            _ => {
                return Some(PendingStreamTransition::Invalidate {
                    new_head: Some(new_head),
                    reason: "missing common ancestor canonical hash",
                });
            }
        };
        let mut reverted = Vec::with_capacity(usize::try_from(reorg_depth).unwrap_or(0));
        for n in (common_ancestor_number.saturating_add(1)..=old_latest).rev() {
            match store.get_canonical_block_hash_sync(n) {
                Ok(Some(hash)) => reverted.push((n, hash)),
                _ => {
                    return Some(PendingStreamTransition::Invalidate {
                        new_head: Some(new_head),
                        reason: "missing reverted canonical hash during reorg",
                    });
                }
            }
        }
        return Some(PendingStreamTransition::Reorg {
            expected_prev_head,
            common_ancestor_number,
            common_ancestor_hash,
            reverted,
            committed,
        });
    }
    if committed.is_empty() {
        return None;
    }
    Some(PendingStreamTransition::Commit {
        expected_prev_head,
        committed,
    })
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
        // Stored-body commitment failures during local reorg replay indicate local DB
        // corruption, never consensus invalidity of the already-ingested header ->
        // local `StoreError` (Engine -32603), NOT `InvalidAncestor` (Engine `INVALID`).
        for body_err in [
            ethrex_common::types::InvalidBlockBodyError::WithdrawalsRootNotMatch,
            ethrex_common::types::InvalidBlockBodyError::TransactionsRootNotMatch,
            ethrex_common::types::InvalidBlockBodyError::OmmersIsNotEmpty,
            ethrex_common::types::InvalidBlockBodyError::OmmersHashNotMatch,
        ] {
            let mapped = map_chain_error_for_fcu(
                ChainError::InvalidBlock(InvalidBlockError::InvalidBody(body_err)),
                parent,
            );
            assert!(
                matches!(mapped, InvalidForkChoice::StoreError(_)),
                "stored body corruption must map to StoreError, got {mapped:?}"
            );
        }
        // Genuine post-execution or header consensus invalidity still maps to InvalidAncestor.
        for consensus_err in [
            InvalidBlockError::StateRootMismatch,
            InvalidBlockError::InvalidHeader(
                ethrex_common::types::InvalidBlockHeaderError::BaseFeePerGasIncorrect,
            ),
            InvalidBlockError::InvalidTransaction("nonce too low".to_string()),
        ] {
            let mapped = map_chain_error_for_fcu(ChainError::InvalidBlock(consensus_err), parent);
            assert!(
                matches!(mapped, InvalidForkChoice::InvalidAncestor(hash) if hash == parent),
                "consensus error must map to InvalidAncestor(parent), got {mapped:?}"
            );
        }
    }

    /// A locally stored side-chain body missing a blob transaction (simultaneous
    /// `transactions_root` AND `blob_gas_used` mismatch) MUST be caught by
    /// `validate_stored_replay_body` BEFORE pre-execution blob-gas validation runs,
    /// returning `StoreError` (Engine -32603) instead of `InvalidAncestor` (Engine `INVALID`).
    #[test]
    fn stored_body_missing_blob_tx_is_classified_as_local_store_error_before_execution() {
        let mut hdr = header(42);
        hdr.transactions_root = H256::repeat_byte(0x99); // header commits to a non-empty blob tx list
        hdr.blob_gas_used = Some(131_072); // header reports 1 blob used
        hdr.withdrawals_root = Some(*ethrex_common::constants::EMPTY_TRIE_HASH);
        let block_hash = hdr.hash();
        let corrupted_stored_block = ethrex_common::types::Block::new(
            hdr.clone(),
            ethrex_common::types::BlockBody {
                transactions: vec![], // locally corrupted body dropped the blob tx!
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
        );
        let err = validate_stored_replay_body(42, block_hash, &corrupted_stored_block)
            .expect_err("corrupted stored body must fail pre-replay commitment check");
        assert!(
            matches!(err, InvalidForkChoice::StoreError(_)),
            "corrupted stored body must map to StoreError (-32603), got {err:?}"
        );

        // Positive control: intact header + normalized legacy empty withdrawals passes cleanly.
        let mut valid_hdr = hdr;
        // It remembers the hash that it had with the other transactions.
        valid_hdr.hash = Default::default();
        valid_hdr.transactions_root = *ethrex_common::constants::EMPTY_TRIE_HASH;
        let mut valid_body = ethrex_common::types::BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: None,
        };
        ethrex_common::types::normalize_legacy_withdrawals(&valid_hdr, &mut valid_body);
        let valid_block = ethrex_common::types::Block::new(valid_hdr, valid_body);
        assert!(validate_stored_replay_body(42, valid_block.hash(), &valid_block).is_ok());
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

#[cfg(test)]
#[path = "fork_choice_soundness_tests.rs"]
mod fork_choice_soundness_tests;
