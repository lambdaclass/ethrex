use ethrex_common::{
    H256,
    types::{BlockHash, BlockHeader, BlockNumber},
};
use ethrex_metrics::metrics;
use ethrex_storage::{Store, error::StoreError, reorg_marker::DeepReorgMarker};
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tracing::{error, info, warn};

use crate::{
    Blockchain, FcuMaintenanceWork,
    error::{ChainError, ForkChoiceElement, InvalidForkChoice},
};

/// How post-commit mempool maintenance is scheduled for an engine fork-choice update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FcuPoolMaintenanceMode {
    /// No payload is being built on this head: assign the FCU generation and enqueue
    /// deferred hash-based maintenance atomically inside the successful commit hook while
    /// `Store::lock_fcu` is held.
    DeferredHash,
    /// A payload will be built on this head: assign the FCU generation inside the
    /// successful commit hook and return it with a [`PayloadBuildMaintenanceGuard`] so the
    /// caller can run generation-guarded inline transaction removal and enqueue block
    /// maintenance (falling back to deferred hash-based maintenance if dropped before handoff).
    CallerPayloadBuild,
}

/// Outcome of [`apply_fork_choice_with_deep_reorg_for_engine`].
pub struct EngineForkChoiceOutcome {
    pub head: BlockHeader,
    pub maintenance: EngineForkChoiceMaintenance,
}

/// Post-commit mempool maintenance handoff for an applied engine FCU.
pub enum EngineForkChoiceMaintenance {
    /// Deferred hash-based maintenance was already scheduled atomically inside the
    /// successful FCU commit hook under `Store::lock_fcu`.
    ScheduledInCommitHook,
    /// Caller owns generation-guarded inline transaction removal and block maintenance
    /// enqueueing for `generation`, backed by a cancellation-safe fallback `guard`.
    CallerPayloadBuild {
        generation: u64,
        guard: PayloadBuildMaintenanceGuard,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadBuildCallerStatus {
    Active,
    Handled,
    Cancelled,
}

struct PayloadBuildHandoff {
    committed_generation: Option<u64>,
    caller: PayloadBuildCallerStatus,
}

/// RAII fallback guard for [`FcuPoolMaintenanceMode::CallerPayloadBuild`].
///
/// If the caller is cancelled or errors before handing maintenance off (or disarming when
/// the block body is absent), dropping this guard ensures deferred hash-based maintenance
/// is still scheduled for the committed generation (or immediately by the commit hook if
/// dropped mid-commit).
pub struct PayloadBuildMaintenanceGuard {
    blockchain: Arc<Blockchain>,
    head_hash: BlockHash,
    handoff: Arc<Mutex<PayloadBuildHandoff>>,
}

impl PayloadBuildMaintenanceGuard {
    /// Marks maintenance as handled by the caller so dropping this guard does not enqueue
    /// fallback deferred-hash maintenance.
    pub fn disarm(self) {
        let mut handoff = self
            .handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        handoff.caller = PayloadBuildCallerStatus::Handled;
    }
}

impl Drop for PayloadBuildMaintenanceGuard {
    fn drop(&mut self) {
        let fallback_gen = {
            let mut handoff = self
                .handoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if handoff.caller != PayloadBuildCallerStatus::Active {
                return;
            }
            handoff.caller = PayloadBuildCallerStatus::Cancelled;
            handoff.committed_generation
        };
        if let Some(generation) = fallback_gen {
            self.blockchain
                .enqueue_fcu_pool_maintenance_by_hash(generation, self.head_hash);
        }
    }
}

#[derive(Clone, Copy)]
enum CommitMaintenance<'a> {
    /// Non-engine caller (`&Blockchain`): fence commits and advance generation on success
    /// without scheduling background maintenance.
    InvalidateOnly(&'a Blockchain),
    /// Engine FCU without payload attributes.
    DeferredHash(&'a Arc<Blockchain>),
    /// Engine FCU with payload attributes.
    CallerPayloadBuild(&'a Arc<Blockchain>),
}

struct PreparedFcuCommit {
    commit_hook: Option<ethrex_storage::FcuCommitHook>,
    payload_build_handoff: Option<(
        Arc<Mutex<PayloadBuildHandoff>>,
        PayloadBuildMaintenanceGuard,
    )>,
}

/// Optional callback invoked strictly inside the successful FCU commit hook while
/// `Store::lock_fcu` is held, receiving the committed head header and the previous canonical
/// head hash read under that same lock.
pub type FcuOnCommittedCallback = Box<dyn FnOnce(&BlockHeader, Option<BlockHash>) + Send>;

fn publish_head_height_metric(
    #[cfg_attr(not(feature = "metrics"), allow(unused_variables))] head_number: BlockNumber,
) {
    metrics!(
        use ethrex_metrics::blocks::METRICS_BLOCKS;

        METRICS_BLOCKS.set_head_height(head_number);
    );
}

fn abort_reorg_and_release_fence(
    abort_guard: Option<AbortReorgGuard>,
    pool_maint: &crate::FcuPoolMaintenance,
) {
    // Release the FCU eviction fence in a drop guard so `abort_commit()` always runs AFTER
    // `abort_guard` finishes rolling back, even if rollback panics during unwinding.
    struct ReleaseFenceGuard<'a>(&'a crate::FcuPoolMaintenance);
    impl Drop for ReleaseFenceGuard<'_> {
        fn drop(&mut self) {
            self.0.abort_commit();
        }
    }
    let _release_fence = ReleaseFenceGuard(pool_maint);
    drop(abort_guard);
}

#[allow(clippy::too_many_arguments)]
fn prepare_fcu_commit(
    maintenance: Option<CommitMaintenance<'_>>,
    head: &BlockHeader,
    head_hash: BlockHash,
    previous_head_hash: Option<BlockHash>,
    on_committed: &mut Option<FcuOnCommittedCallback>,
    mut abort_guard: Option<AbortReorgGuard>,
    keep_alive: Option<Box<dyn Any + Send>>,
) -> PreparedFcuCommit {
    let head_number = head.number;
    let on_committed = on_committed.take().map(|cb| (cb, head.clone()));
    let run_committed_callbacks = move |cb: Option<(FcuOnCommittedCallback, BlockHeader)>| {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            publish_head_height_metric(head_number);
            if let Some((cb, committed_head)) = cb {
                cb(&committed_head, previous_head_hash);
            }
        }))
        .is_err()
        {
            warn!(head_number, %head_hash, "FCU post-commit notification callback panicked");
        }
    };
    match maintenance {
        None => {
            let commit_hook = if abort_guard.is_some()
                || keep_alive.is_some()
                || on_committed.is_some()
                || cfg!(feature = "metrics")
            {
                Some(ethrex_storage::FcuCommitHook::new(
                    move |committed| {
                        if committed {
                            if let Some(guard) = &mut abort_guard {
                                guard.disarm();
                            }
                            run_committed_callbacks(on_committed);
                        }
                    },
                    keep_alive,
                ))
            } else {
                None
            };
            PreparedFcuCommit {
                commit_hook,
                payload_build_handoff: None,
            }
        }
        Some(CommitMaintenance::InvalidateOnly(blockchain)) => {
            let pool_maint_start = blockchain.fcu_pool_maintenance_handle();
            let pool_maint = Arc::clone(&pool_maint_start);
            let head_changed = previous_head_hash != Some(head_hash);
            let commit_hook = ethrex_storage::FcuCommitHook::with_start(
                move || {
                    if head_changed {
                        pool_maint_start.begin_commit();
                    }
                },
                move |committed| {
                    if committed {
                        if let Some(guard) = &mut abort_guard {
                            guard.disarm();
                        }
                        if head_changed {
                            let _ = pool_maint.finish_commit(Some(head_hash), None);
                        }
                        run_committed_callbacks(on_committed);
                    } else if head_changed {
                        abort_reorg_and_release_fence(abort_guard.take(), &pool_maint);
                    } else {
                        drop(abort_guard.take());
                    }
                },
                keep_alive,
            );
            PreparedFcuCommit {
                commit_hook: Some(commit_hook),
                payload_build_handoff: None,
            }
        }
        Some(CommitMaintenance::DeferredHash(blockchain)) => {
            let pool_maint_start = blockchain.fcu_pool_maintenance_handle();
            let pool_maint = Arc::clone(&pool_maint_start);
            let hook_blockchain = Arc::clone(blockchain);
            let commit_hook = ethrex_storage::FcuCommitHook::with_start(
                move || pool_maint_start.begin_commit(),
                move |committed| {
                    if committed {
                        if let Some(guard) = &mut abort_guard {
                            guard.disarm();
                        }
                        let _ = pool_maint.finish_commit(
                            Some(head_hash),
                            Some((
                                &hook_blockchain,
                                FcuMaintenanceWork::DeferredHash(head_hash),
                            )),
                        );
                        run_committed_callbacks(on_committed);
                    } else {
                        abort_reorg_and_release_fence(abort_guard.take(), &pool_maint);
                    }
                },
                keep_alive,
            );
            PreparedFcuCommit {
                commit_hook: Some(commit_hook),
                payload_build_handoff: None,
            }
        }
        Some(CommitMaintenance::CallerPayloadBuild(blockchain)) => {
            let pool_maint_start = blockchain.fcu_pool_maintenance_handle();
            let pool_maint = Arc::clone(&pool_maint_start);
            let handoff = Arc::new(Mutex::new(PayloadBuildHandoff {
                committed_generation: None,
                caller: PayloadBuildCallerStatus::Active,
            }));
            let guard = PayloadBuildMaintenanceGuard {
                blockchain: Arc::clone(blockchain),
                head_hash,
                handoff: Arc::clone(&handoff),
            };
            let hook_blockchain = Arc::clone(blockchain);
            let hook_handoff = Arc::clone(&handoff);
            let commit_hook = ethrex_storage::FcuCommitHook::with_start(
                move || pool_maint_start.begin_commit(),
                move |committed| {
                    if committed {
                        if let Some(guard) = &mut abort_guard {
                            guard.disarm();
                        }
                        {
                            let mut state = hook_handoff
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let enqueue = (state.caller == PayloadBuildCallerStatus::Cancelled)
                                .then_some((
                                    &hook_blockchain,
                                    FcuMaintenanceWork::DeferredHash(head_hash),
                                ));
                            let generation = pool_maint.finish_commit(Some(head_hash), enqueue);
                            state.committed_generation = Some(generation);
                        }
                        run_committed_callbacks(on_committed);
                    } else {
                        abort_reorg_and_release_fence(abort_guard.take(), &pool_maint);
                    }
                },
                keep_alive,
            );
            PreparedFcuCommit {
                commit_hook: Some(commit_hook),
                payload_build_handoff: Some((handoff, guard)),
            }
        }
    }
}

fn finalize_maintenance_handoff(
    payload_build_handoff: Option<(
        Arc<Mutex<PayloadBuildHandoff>>,
        PayloadBuildMaintenanceGuard,
    )>,
) -> Result<EngineForkChoiceMaintenance, InvalidForkChoice> {
    match payload_build_handoff {
        None => Ok(EngineForkChoiceMaintenance::ScheduledInCommitHook),
        Some((handoff, guard)) => {
            let committed_generation = handoff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .committed_generation
                .ok_or_else(|| {
                    StoreError::Custom(
                        "FCU commit hook did not record a committed generation".to_string(),
                    )
                })?;
            Ok(EngineForkChoiceMaintenance::CallerPayloadBuild {
                generation: committed_generation,
                guard,
            })
        }
    }
}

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
    let mut on_committed = None;
    let outcome = apply_fork_choice_with_hook(
        store,
        head_hash,
        None,
        safe_hash,
        finalized_hash,
        max_reorg_depth,
        None,
        &mut on_committed,
    )
    .await?;
    Ok(outcome.head)
}

/// Like [`apply_fork_choice`], synchronized with `blockchain`'s FCU mempool-eviction fence
/// (`CommitMaintenance::InvalidateOnly`) so callers such as `debug_setHead` cannot race active
/// payload builders or stale background mempool-maintenance passes across a canonical head change.
pub async fn apply_fork_choice_for_blockchain(
    blockchain: &Blockchain,
    head_hash: H256,
    safe_hash: H256,
    finalized_hash: H256,
    max_reorg_depth: Option<u64>,
) -> Result<BlockHeader, InvalidForkChoice> {
    let mut on_committed = None;
    let outcome = apply_fork_choice_with_hook(
        &blockchain.storage,
        head_hash,
        None,
        safe_hash,
        finalized_hash,
        max_reorg_depth,
        Some(CommitMaintenance::InvalidateOnly(blockchain)),
        &mut on_committed,
    )
    .await?;
    Ok(outcome.head)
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
    maintenance: Option<CommitMaintenance<'_>>,
    on_committed: &mut Option<FcuOnCommittedCallback>,
) -> Result<EngineForkChoiceOutcome, InvalidForkChoice> {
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
    let previous_head_hash = store.get_canonical_block_hash_sync(latest)?;
    let direct_child_of_latest = head.number == latest.saturating_add(1)
        && previous_head_hash.is_some_and(|latest_hash| latest_hash == head.parent_hash);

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
    if let Some(ref finalized) = finalized_res
        && !((is_canonical(store, finalized.number, finalized_hash)?
            && finalized.number <= link_block_number)
            || (finalized.number == head.number && finalized_hash == head_hash)
            || new_canonical_blocks.contains(&(finalized.number, finalized_hash)))
    {
        return Err(InvalidForkChoice::Disconnected(
            ForkChoiceElement::Head,
            ForkChoiceElement::Finalized,
        ));
    }

    if let Some(ref safe) = safe_res
        && !((is_canonical(store, safe.number, safe_hash)? && safe.number <= link_block_number)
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

    // On any reorg (`reorg_depth > 0`), pause the store's safe-commit root under its write lock
    // BEFORE checking `has_state_root_memoized`, moving `fcu_guard` into the blocking task so
    // cancellation cannot release `fcu_lock` before the pause finishes. On forward FCUs
    // (`reorg_depth == 0`), pause ONLY depth-based (`commit_depth: Some(_)`) flushes via
    // `pause_depth_flushes_locked` BEFORE checking reachability so a competing full-sync depth
    // flush cannot advance disk and prune the Engine candidate's layer between validation and
    // commit (zero contention with routine FCU safe-commit flushes). Bind `fcu_guard` BEFORE the
    // pause/rollback guards so on any early return (e.g. `StateNotReachable`) or cancellation,
    // the pause/rollback guard drops FIRST while `fcu_guard` still holds `fcu_lock`.
    let (fcu_guard, safe_commit_rollback, depth_flush_pause) = if reorg_depth > 0 {
        let (rollback, guard) = store
            .pause_safe_commit_root_for_reorg_locked(fcu_guard)
            .await?;
        (guard, Some(rollback), None)
    } else {
        let (depth_pause, guard) = store.pause_depth_flushes_locked(fcu_guard).await?;
        (guard, None, Some(depth_pause))
    };
    let safe_commit_rollback = safe_commit_rollback;
    let depth_flush_pause = depth_flush_pause;

    // If the state can't be constructed from the DB, the caller starts a sync
    // toward the head instead of ignoring the FCU.
    //
    // Special case for returning to the old on-disk tip while a deep-reorg overlay is active:
    // if `head.state_root` matches the actual state root already persisted on disk (outside the
    // overlay branch), `forkchoice_update_inner_with` retires the overlay + `DeepReorgMarker` and
    // adopts disk directly — we do NOT need pruned intermediate ancestor states between the pivot
    // and the old disk tip. Otherwise, verify BOTH the link block's state AND the requested
    // `head`'s own state root when `link_block_hash != head_hash` so a descendant whose
    // header/body were stashed as `ACCEPTED` or whose superseded depth-based trie layer was
    // skipped is never published without state.
    // TODO(#5564): handle arbitrary reorgs
    // Require positive execution evidence for `head` (matching `sync_head_executed` so fork choice
    // and full sync never disagree when an older non-canonical ancestor ages out of the bounded
    // `verified_executed_blocks` FIFO). Any block executed via `newPayload` or `full.rs` can only
    // receive positive execution evidence after its entire ancestor chain was executed, so an
    // unexecuted `ACCEPTED` payload (including a legacy stashed block from an upgraded DB) always
    // routes through `StateNotReachable` even if its claimed `state_root` matches an existing root.
    let head_verified = store.is_block_verified_executed(head_hash, head.number)?;
    let returning_to_disk_tip =
        head_verified && store.is_on_disk_state_outside_active_overlay(head.state_root)?;
    let head_state_missing =
        link_block_hash != head_hash && !store.has_state_root_memoized(head.state_root)?;
    if !head_verified
        || (!returning_to_disk_tip
            && (!store.has_state_root_memoized(link_header.state_root)? || head_state_missing))
    {
        warn!(
            link_block=%link_block_hash,
            link_number=%link_header.number,
            head_number=%head.number,
            "FCU head state not reachable from DB state. Starting sync toward head. This is expected if the consensus client is currently syncing."
        );
        return Err(InvalidForkChoice::StateNotReachable);
    }

    // Finished all validations. Fence any in-flight mempool evictions right before
    // committing the new head (never on rejected FCUs); the commit hook advances the
    // generation and schedules deferred maintenance only if the canonical DB write
    // succeeds, or clears the commit fence without disturbing the previous head's
    // maintenance if the write fails.
    let PreparedFcuCommit {
        commit_hook,
        payload_build_handoff,
    } = prepare_fcu_commit(
        maintenance,
        &head,
        head_hash,
        previous_head_hash,
        on_committed,
        None,
        None,
    );

    #[cfg(feature = "metrics")]
    let had_overlay = store.has_reorg_overlay();

    // The header in hand is the head's: the store need not read it again. An update that
    // changes nothing on disk (the committed head confirmed again with the same safe and
    // finalized blocks) skips the write there.
    store
        .forkchoice_update_locked_with_head_and_hook_with_depth_pause(
            fcu_guard,
            new_canonical_blocks,
            head.number,
            head_hash,
            head.clone(),
            safe_res.map(|h| h.number),
            finalized_res.map(|h| h.number),
            None,
            commit_hook,
            safe_commit_rollback,
            depth_flush_pause,
        )
        .await?;

    let maintenance = finalize_maintenance_handoff(payload_build_handoff)?;

    // Keep the journal-length and overlay gauges current in steady state (retiring an active
    // overlay on a switch back to the old disk tip clears the overlay gauges immediately).
    metrics!(
        if had_overlay && !store.has_reorg_overlay() {
            publish_reorg_overlay_metrics(|| store.reorg_overlay_size_hint());
        }
        refresh_journal_length_metric(store);
    );

    Ok(EngineForkChoiceOutcome { head, maintenance })
}

/// Sets the journal-length gauge on a blocking thread, off the forkchoice path: it reads
/// the journal's first and last keys, two iterator seeks. One refresh runs at a time; an
/// update that commits while one runs is reflected by a later update's refresh.
/// Serializes reading `reorg_overlay_size_hint()` and updating `METRICS_REORG`'s overlay gauges
/// so a concurrent background FCU refresh can never sample a pre-reconciliation overlay and
/// overwrite the post-reconciliation `(0, 0)` published by the persist worker's commit listener.
#[cfg(feature = "metrics")]
pub(crate) fn publish_reorg_overlay_metrics(
    size_hint: impl FnOnce() -> Result<(usize, usize), ethrex_storage::error::StoreError>,
) {
    static OVERLAY_METRICS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = OVERLAY_METRICS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok((ov_entries, ov_bytes)) = size_hint() {
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.overlay_entries.set(ov_entries as i64);
        METRICS_REORG.overlay_bytes.set(ov_bytes as i64);
    }
}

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
        publish_reorg_overlay_metrics(|| store.reorg_overlay_size_hint());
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
async fn find_link_with_canonical_chain(
    store: &Store,
    block_header: &BlockHeader,
    block_is_canonical: bool,
) -> Result<Option<Vec<(BlockNumber, BlockHash)>>, StoreError> {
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
        let parent_header = match store.get_block_header_by_hash(parent_hash) {
            Ok(Some(header)) => header,
            Ok(None) => return Ok(None),
            Err(error) => return Err(error),
        };

        if is_canonical(store, block_number, parent_hash)? {
            return Ok(Some(branch));
        } else {
            branch.push((block_number, parent_hash));
        }

        header = parent_header;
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
    let outcome = apply_fork_choice_with_deep_reorg_inner(
        blockchain,
        head_hash,
        head,
        safe_hash,
        finalized_hash,
        CommitMaintenance::InvalidateOnly(blockchain),
        None,
    )
    .await?;
    Ok(outcome.head)
}

/// Engine API entry point for [`apply_fork_choice_with_deep_reorg_given_head`] that assigns
/// the FCU mempool-maintenance generation, runs `on_committed` (e.g. `set_synced` + `newHeads`
/// publication), and (for [`FcuPoolMaintenanceMode::DeferredHash`]) enqueues deferred
/// maintenance atomically inside the successful commit hook while `Store::lock_fcu` is held.
pub async fn apply_fork_choice_with_deep_reorg_for_engine(
    blockchain: &Arc<Blockchain>,
    head_hash: H256,
    head: Option<BlockHeader>,
    safe_hash: H256,
    finalized_hash: H256,
    maintenance_mode: FcuPoolMaintenanceMode,
    on_committed: Option<FcuOnCommittedCallback>,
) -> Result<EngineForkChoiceOutcome, InvalidForkChoice> {
    let maintenance = match maintenance_mode {
        FcuPoolMaintenanceMode::DeferredHash => CommitMaintenance::DeferredHash(blockchain),
        FcuPoolMaintenanceMode::CallerPayloadBuild => {
            CommitMaintenance::CallerPayloadBuild(blockchain)
        }
    };
    apply_fork_choice_with_deep_reorg_inner(
        blockchain,
        head_hash,
        head,
        safe_hash,
        finalized_hash,
        maintenance,
        on_committed,
    )
    .await
}

async fn apply_fork_choice_with_deep_reorg_inner(
    blockchain: &Blockchain,
    head_hash: H256,
    head: Option<BlockHeader>,
    safe_hash: H256,
    finalized_hash: H256,
    maintenance: CommitMaintenance<'_>,
    mut on_committed: Option<FcuOnCommittedCallback>,
) -> Result<EngineForkChoiceOutcome, InvalidForkChoice> {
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
        Some(maintenance),
        &mut on_committed,
    )
    .await
    {
        Ok(outcome) => Ok(outcome),
        Err(InvalidForkChoice::StateNotReachable) => {
            info!(%head_hash, "head state not reachable from disk; attempting deep-reorg apply");
            reorg_apply_deep(
                blockchain,
                head_hash,
                safe_hash,
                finalized_hash,
                maintenance,
                &mut on_committed,
            )
            .await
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
    maintenance: CommitMaintenance<'_>,
    on_committed: &mut Option<FcuOnCommittedCallback>,
) -> Result<EngineForkChoiceOutcome, InvalidForkChoice> {
    // Atomically claim the reorg slot. If another FCU is already mid-apply, the
    // test-and-set fails and we short-circuit to SYNCING rather than racing on
    // the shared overlay/layer cache. The guard clears the flag on every exit
    // path (success, error, panic via unwinding). The pre-check in
    // `apply_fork_choice_with_deep_reorg` is only a cheap fast-path; this is the
    // authoritative gate.
    let Some(reorg_guard) = blockchain.enter_reorg_owned() else {
        return Err(InvalidForkChoice::Syncing);
    };

    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.deep_reorg_attempts_total.inc();
    );

    let store = blockchain.store();

    // Defer journal-backed deep reorgs while the flat-KV generator is still running.
    // `commit_to_disk` skips journaling flat-KV leaves past the generator frontier, so
    // journal entries written during (re)generation are missing those pre-images and the
    // overlay would serve stale flat-KV values. Until generation completes we return SYNCING
    // and the CL retries once it finishes.
    // NOTE: this only closes the common case (reorg *during* generation). Entries written
    // during generation remain permanently incomplete, but reads while an overlay is
    // installed fall back to the (always journaled) trie nodes, so a later reorg that
    // unwinds into them is still served correct state.
    if !store.flatkeyvalue_fully_generated()? {
        info!(%head_hash, "deferring deep-reorg apply: flat-KV generation still in progress");
        return Err(InvalidForkChoice::Syncing);
    }

    let head = store
        .get_block_header_by_hash(head_hash)?
        .ok_or(InvalidForkChoice::Syncing)?;

    // Hold `Store::lock_fcu` across canonical-chain inspection, overlay install,
    // replay, and commit so no concurrent FCU can mutate canonical hashes underneath.
    let fcu_guard = store.lock_fcu().await;
    let previous_latest = store.get_latest_block_number()?;
    let previous_head_hash = store.get_canonical_block_hash_sync(previous_latest)?;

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

    // Re-check the reorg depth ceiling under `fcu_guard`: a concurrent FCU could have advanced
    // `latest` between the shallow attempt releasing `fcu_lock` and this deep attempt reacquiring
    // it, pushing the rewind past `--max-reorg-depth` or physical journal reach.
    let reorg_depth = previous_latest.saturating_sub(pivot_number);
    if reorg_depth > 0 {
        let ceiling =
            compute_reorg_ceiling(store, previous_latest, blockchain.options.max_reorg_depth)
                .await?;
        if reorg_depth > ceiling {
            return Err(InvalidForkChoice::TooDeepReorg {
                reorg_depth,
                limit: ceiling,
            });
        }
    }

    metrics!(
        use ethrex_metrics::reorg::METRICS_REORG;
        METRICS_REORG.reorg_depth_hist.observe(reorg_depth as f64);
    );

    // Pause `safe_commit_root` under `fcu_guard` BEFORE reading `edge` from `STATE_HISTORY`
    // and installing the overlay: any in-flight `commit_to_disk_gated` finishes writing its
    // journal entry before we read `edge`, and no queued old-branch flush can advance disk
    // between reading `edge` and installing the overlay. Bind `fcu_guard` BEFORE
    // `safe_commit_rollback` (and `abort_guard` below) so on any error or cancellation,
    // `abort_guard` runs first, then `safe_commit_rollback` restores the old safe root while
    // `fcu_guard` is still held, and only then does `fcu_guard` release `fcu_lock`.
    let (safe_commit_rollback, fcu_guard) = store
        .pause_safe_commit_root_for_reorg_locked(fcu_guard)
        .await?;
    let (fcu_guard, safe_commit_rollback) = (fcu_guard, Some(safe_commit_rollback));
    let safe_commit_rollback = safe_commit_rollback;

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

    // Install the overlay. On failure the existing cache stays intact.
    store
        .install_overlay_for_reorg(edge, to_block, |n| canonical_hashes.get(&n).copied())
        .map_err(|e| {
            error!(error = %e, "deep-reorg: overlay install failed");
            InvalidForkChoice::StateNotReachable
        })?;
    // The overlay rewinds the state below the flat state cache to the branch point, which
    // can sit deeper than the cache can unwind: start it over.
    blockchain.clear_flat_state_cache();

    // Emit overlay size metrics (O(N) over entries, but only once at install time).
    metrics!(
        publish_reorg_overlay_metrics(|| store.reorg_overlay_size_hint());
    );

    // From this point on, any error must reset the layer cache to a fresh
    // empty state; a half-installed overlay + partial new-chain layers would
    // leak into subsequent FCU evaluations. The guard fires `abort_reorg`
    // on drop unless `disarm()` is called below after success.
    let abort_guard = AbortReorgGuard::new(store.clone(), blockchain.flat_state_cache().clone());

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
                run_reorg_replay(&handle, blockchain, store, replay_iter)
            })
            .map_err(|e| {
                error!(error = %e, "deep-reorg: failed to spawn replay thread");
                InvalidForkChoice::Syncing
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

    // Publish deep-reorg success metrics and reset overlay gauges from the commit hook under
    // `Store::lock_fcu` so cancelling the RPC future mid-commit cannot leave gauges stale after
    // the blocking worker completes the canonical write.
    #[cfg(feature = "metrics")]
    let mut on_committed_with_metrics: Option<FcuOnCommittedCallback> = {
        let caller_on_committed = on_committed.take();
        let store_for_metrics = store.clone();
        Some(Box::new(
            move |committed_head: &BlockHeader, previous_head: Option<BlockHash>| {
                use ethrex_metrics::reorg::METRICS_REORG;
                METRICS_REORG.deep_reorg_success_total.inc();
                // Reflect the actual installed overlay state rather than prematurely zeroing
                // before reconciliation commits and clears the overlay.
                publish_reorg_overlay_metrics(|| store_for_metrics.reorg_overlay_size_hint());
                // Emit updated journal length (O(1) via first_key / last_key).
                let journal_len = match (
                    store_for_metrics.lowest_state_history_block_number(),
                    store_for_metrics.highest_state_history_block_number(),
                ) {
                    (Ok(Some(lo)), Ok(Some(hi))) => hi.saturating_sub(lo).saturating_add(1) as i64,
                    _ => 0,
                };
                METRICS_REORG.journal_length.set(journal_len);
                if let Some(cb) = caller_on_committed {
                    cb(committed_head, previous_head);
                }
            },
        ))
    };
    #[cfg(not(feature = "metrics"))]
    let mut on_committed_with_metrics = on_committed.take();

    // Move `fcu_guard`, `abort_guard`, `reorg_guard`, and mempool-maintenance commit
    // completion together into the store's blocking commit worker so cancelling this
    // future while the write is pending can neither run `abort_reorg()` against a
    // committing head nor release `fcu_lock` / `reorg_in_progress` before commit or
    // rollback completes.
    let PreparedFcuCommit {
        commit_hook,
        payload_build_handoff,
    } = prepare_fcu_commit(
        Some(maintenance),
        &head,
        head_hash,
        previous_head_hash,
        &mut on_committed_with_metrics,
        Some(abort_guard),
        Some(Box::new(reorg_guard)),
    );

    store
        .forkchoice_update_locked_with_head_and_hook(
            fcu_guard,
            new_canonical_blocks,
            head.number,
            head_hash,
            head.clone(),
            safe_res.map(|h| h.number),
            finalized_res.map(|h| h.number),
            Some(reorg_marker),
            commit_hook,
            safe_commit_rollback,
        )
        .await?;

    let maintenance = finalize_maintenance_handoff(payload_build_handoff)?;

    info!(
        head_number = head.number,
        pivot_number,
        side_chain_len = head.number.saturating_sub(pivot_number),
        "deep-reorg apply succeeded"
    );

    Ok(EngineForkChoiceOutcome { head, maintenance })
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
        let block = match handle.block_on(store.get_block_by_hash(block_hash))? {
            Some(b) => b,
            None => {
                warn!(%number, %block_hash, "deep-reorg: side-chain block body missing");
                return Err(InvalidForkChoice::UnlinkedHead);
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
/// store recoverable for the next FCU. Owned (`'static + Send`) so it moves into
/// [`ethrex_storage::FcuCommitHook`] for the cancellation-resistant DB commit.
struct AbortReorgGuard {
    store: Store,
    /// Its flat state cache followed the replayed branch, which the abort drops.
    flat_state: std::sync::Arc<crate::flat_state_cache::FlatStateCache>,
    armed: bool,
}

impl AbortReorgGuard {
    fn new(
        store: Store,
        flat_state: std::sync::Arc<crate::flat_state_cache::FlatStateCache>,
    ) -> Self {
        Self {
            store,
            flat_state,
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
            if let Err(e) = self.store.abort_reorg() {
                error!(error = %e, "AbortReorgGuard: abort_reorg failed during cleanup");
            }
            metrics!(
                use ethrex_metrics::reorg::METRICS_REORG;
                METRICS_REORG.deep_reorg_aborts_total.inc();
                publish_reorg_overlay_metrics(|| self.store.reorg_overlay_size_hint());
            );
            self.flat_state.clear();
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

    #[test]
    fn abort_reorg_and_release_fence_unblocks_committing_even_on_panic() {
        struct PanicRollback;
        impl Drop for PanicRollback {
            fn drop(&mut self) {
                panic!("simulated rollback panic");
            }
        }
        let pool_maint = crate::FcuPoolMaintenance::default();
        pool_maint.begin_commit();
        assert!(pool_maint.is_committing());

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            struct ReleaseFenceGuard<'a>(&'a crate::FcuPoolMaintenance);
            impl Drop for ReleaseFenceGuard<'_> {
                fn drop(&mut self) {
                    self.0.abort_commit();
                }
            }
            let _release_fence = ReleaseFenceGuard(&pool_maint);
            let _rollback = PanicRollback;
        }));
        assert!(result.is_err());
        assert!(
            !pool_maint.is_committing(),
            "FCU maintenance eviction fence must be released even when rollback panics"
        );
    }
}
