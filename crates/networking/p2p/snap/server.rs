use bytes::Bytes;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, error::StoreError};
use tokio_util::sync::CancellationToken;

use crate::rlpx::serving_limiter::{BlockingRunError, BlockingServingLimiter};

use crate::rlpx::snap::{
    AccountRange, AccountRangeUnit, ByteCodes, GetAccountRange, GetByteCodes, GetStorageRanges,
    GetTrieNodes, StorageRanges, StorageSlot, TrieNodes,
};
use ethrex_common::{H256, types::AccountStateSlimCodec};

use super::constants::MAX_RESPONSE_BYTES;
use super::error::SnapError;
use super::proof_to_encodable;

/// Maximum number of item lookups served per snap serving request that walks a peer-supplied
/// list (`GetByteCodes` hashes, `GetStorageRanges` account hashes, `GetTrieNodes` paths).
///
/// Each item is a DB/trie probe (a trie-node lookup traverses several nodes). The response-byte
/// clamp only advances on a *hit*, so an all-miss/empty request returns almost nothing yet
/// still probes every item — O(N) disk/CPU work the message-rate limiter (which counts
/// messages, not items) doesn't catch. Capping the item *count* bounds that walk directly.
///
/// Sits comfortably above our own client's request batches (`NODE_BATCH_SIZE` = 500,
/// `STORAGE_BATCH_SIZE` = 300), and snap responses may be partial, so an honest peer whose
/// request exceeds the cap simply re-requests the remainder. 1024 is in line with geth's
/// per-request lookup caps, taken here as a reference point.
pub const MAX_SERVE_LOOKUPS: usize = 1024;

/// Nodes of one storage trie looked up together. They share the lookup of their account, and
/// cancellation and the byte budget are checked after each group.
const STORAGE_NODES_AT_ONCE: usize = 32;

/// Shared FIFO concurrency limiter and graceful-shutdown drainer for snap serving
/// across all inbound and outbound peer connections.
pub type SnapServingLimiter = BlockingServingLimiter;

/// Acquires a permit from the shared snap-serving limiter (FIFO) unless `cancel` fires
/// first or the limiter is closed, then runs `work` on Tokio's blocking pool with a
/// cooperative cancellation token.
pub async fn run_snap_blocking<T, F>(
    limiter: &SnapServingLimiter,
    cancel: &CancellationToken,
    work: F,
) -> Result<T, SnapError>
where
    T: Send + 'static,
    F: FnOnce(&CancellationToken) -> Result<T, SnapError> + Send + 'static,
{
    limiter
        .run_blocking(cancel, move |cancel| {
            // The node's own blocks go first. The wait is bounded, so peers are still answered
            // while payloads follow each other without a pause.
            ethrex_common::utils::new_payload_priority_fence()
                .wait_until_idle_or_cancelled(|| cancel.is_cancelled());
            work(cancel).map_err(|err| match err {
                SnapError::Cancelled => BlockingRunError::Cancelled,
                other => BlockingRunError::Work(other),
            })
        })
        .await
        .map_err(|err| match err {
            BlockingRunError::Cancelled => SnapError::Cancelled,
            BlockingRunError::TaskPanic(msg) => SnapError::TaskPanic(msg),
            BlockingRunError::Work(snap_err) => snap_err,
        })
}

// Request Processing

pub async fn process_account_range_request(
    request: GetAccountRange,
    store: Store,
) -> Result<AccountRange, SnapError> {
    let limiter = SnapServingLimiter::new(1);
    let cancel = CancellationToken::new();
    process_account_range_request_bounded(request, store, &limiter, &cancel).await
}

#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
pub async fn process_account_range_request_bounded(
    request: GetAccountRange,
    store: Store,
    limiter: &SnapServingLimiter,
    cancel: &CancellationToken,
) -> Result<AccountRange, SnapError> {
    run_snap_blocking(limiter, cancel, move |cancel| {
        // `responseBytes` is a soft limit chosen by the requester; clamp it to our server
        // maximum so a peer cannot request an unbounded walk of the whole state trie
        // (a single such request buffers every account into memory before replying — OOM).
        let byte_budget = request.response_bytes.min(MAX_RESPONSE_BYTES);
        let mut accounts = vec![];
        let mut bytes_used = 0;
        let trie_ctx = match store.open_snap_range_read_context(request.root_hash) {
            Ok(ctx) => ctx,
            // Per the Snap/1 specification, when the requested state root is unavailable
            // locally, reply with an empty account range and empty proof carrying the
            // original request ID rather than leaving the peer's request unanswered.
            Err(StoreError::StateUnavailable(_)) => {
                return Ok(AccountRange {
                    id: request.id,
                    accounts: vec![],
                    proof: vec![],
                });
            }
            Err(err) => return Err(err.into()),
        };
        trie_ctx.visit_accounts_from(request.starting_hash, &mut |hash, account| {
            debug_assert!(hash >= request.starting_hash);
            bytes_used += 32 + AccountStateSlimCodec(account).length() as u64;
            accounts.push(AccountRangeUnit { hash, account });
            !cancel.is_cancelled() && hash < request.limit_hash && bytes_used < byte_budget
        })?;
        if cancel.is_cancelled() {
            return Err(SnapError::Cancelled);
        }
        let proof =
            proof_to_encodable(trie_ctx.get_account_range_proof(
                request.starting_hash,
                accounts.last().map(|acc| acc.hash),
            )?);
        Ok(AccountRange {
            id: request.id,
            accounts,
            proof,
        })
    })
    .await
}

pub async fn process_storage_ranges_request(
    request: GetStorageRanges,
    store: Store,
) -> Result<StorageRanges, SnapError> {
    let limiter = SnapServingLimiter::new(1);
    let cancel = CancellationToken::new();
    process_storage_ranges_request_bounded(request, store, &limiter, &cancel).await
}

#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
pub async fn process_storage_ranges_request_bounded(
    request: GetStorageRanges,
    store: Store,
    limiter: &SnapServingLimiter,
    cancel: &CancellationToken,
) -> Result<StorageRanges, SnapError> {
    run_snap_blocking(limiter, cancel, move |cancel| {
        // Same soft-limit clamp as the account-range handler: bound the attacker-supplied
        // budget so a peer cannot walk a contract's entire storage trie into memory.
        let byte_budget = request.response_bytes.min(MAX_RESPONSE_BYTES);
        let mut slots = vec![];
        let mut proof = vec![];
        let mut bytes_used = 0;
        if request.account_hashes.is_empty() {
            return Ok(StorageRanges {
                id: request.id,
                slots,
                proof,
            });
        }
        let trie_ctx = match store.open_snap_range_read_context(request.root_hash) {
            Ok(ctx) => ctx,
            // Per the Snap/1 specification, reply with an empty storage range and empty
            // proof when the requested state root is unavailable locally.
            Err(StoreError::StateUnavailable(_)) => {
                return Ok(StorageRanges {
                    id: request.id,
                    slots: vec![],
                    proof: vec![],
                });
            }
            Err(err) => return Err(err.into()),
        };

        // Per snap/1, non-default `starting_hash` or `limit_hash` bounds apply to a single
        // partial-account request: when either bound is set, serve at most one account so a
        // peer cannot repeat an account hash with a non-zero `starting_hash` past all slots
        // and force `MAX_SERVE_LOOKUPS` proofs.
        let is_partial_range =
            !request.starting_hash.is_zero() || request.limit_hash != H256([0xff; 32]);
        let max_accounts = if is_partial_range {
            1
        } else {
            MAX_SERVE_LOOKUPS
        };

        // Cap the number of accounts probed per request (`MAX_SERVE_LOOKUPS`): each opens a
        // storage trie, and an all-miss `account_hashes` list returns nothing, so the byte
        // budget alone wouldn't bound the walk. Partial responses are protocol-legal.
        for hashed_address in request.account_hashes.into_iter().take(max_accounts) {
            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }
            let mut account_slots = vec![];
            let mut res_capped = false;

            trie_ctx.visit_storage_from(
                hashed_address,
                request.starting_hash,
                &mut |hash, data| {
                    debug_assert!(hash >= request.starting_hash);
                    bytes_used += 64_u64; // slot size
                    account_slots.push(StorageSlot { hash, data });
                    res_capped = bytes_used >= byte_budget;
                    !cancel.is_cancelled() && hash < request.limit_hash && !res_capped
                },
            )?;

            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }

            // Generate proofs only if the response doesn't contain the full storage range for the account
            // (non-default starting/limit hash or capped due to byte limit) and charge proof bytes
            // against `bytes_used`.
            if is_partial_range || (res_capped && !account_slots.is_empty()) {
                let account_proof = proof_to_encodable(
                    trie_ctx
                        .get_storage_range_proof(
                            hashed_address,
                            request.starting_hash,
                            account_slots.last().map(|acc| acc.hash),
                        )?
                        .unwrap_or_default(),
                );
                let proof_bytes: u64 = account_proof.iter().map(|node| node.length() as u64).sum();
                bytes_used = bytes_used.saturating_add(proof_bytes);
                proof.extend(account_proof);
            }

            // Absent accounts / empty ranges return no slots and aren't included; the
            // lookup-count cap (not a byte charge) bounds an all-miss `account_hashes` walk.
            if !account_slots.is_empty() {
                slots.push(account_slots);
            }

            if is_partial_range || bytes_used >= byte_budget {
                break;
            }
        }
        Ok(StorageRanges {
            id: request.id,
            slots,
            proof,
        })
    })
    .await
}

pub async fn process_byte_codes_request(
    request: GetByteCodes,
    store: Store,
) -> Result<ByteCodes, SnapError> {
    let limiter = SnapServingLimiter::new(1);
    let cancel = CancellationToken::new();
    process_byte_codes_request_bounded(request, store, &limiter, &cancel).await
}

#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
pub async fn process_byte_codes_request_bounded(
    request: GetByteCodes,
    store: Store,
    limiter: &SnapServingLimiter,
    cancel: &CancellationToken,
) -> Result<ByteCodes, SnapError> {
    run_snap_blocking(limiter, cancel, move |cancel| {
        // Clamp the peer-supplied budget: `hashes` can be a large (or snappy-inflated,
        // repeated) list, so an unbounded `bytes` would let one request buffer many large
        // bytecodes into memory.
        let byte_budget = request.bytes.min(MAX_RESPONSE_BYTES);
        let mut codes = vec![];
        let mut bytes_used = 0;
        // Cap the number of bytecodes served per request (`MAX_SERVE_LOOKUPS`), bounding disk
        // lookups regardless of the byte budget — including an all-miss walk, which returns
        // almost nothing so the byte budget alone wouldn't stop it. Partial responses are
        // protocol-legal.
        for code_hash in request.hashes.into_iter().take(MAX_SERVE_LOOKUPS) {
            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }
            if let Some(code) = store.get_account_code_no_cache(code_hash)? {
                let code = code.code_bytes();
                bytes_used += code.len() as u64;
                codes.push(code);
            }
            if bytes_used >= byte_budget {
                break;
            }
        }
        Ok(ByteCodes {
            id: request.id,
            codes,
        })
    })
    .await
}

pub async fn process_trie_nodes_request(
    request: GetTrieNodes,
    store: Store,
) -> Result<TrieNodes, SnapError> {
    let limiter = SnapServingLimiter::new(1);
    let cancel = CancellationToken::new();
    process_trie_nodes_request_bounded(request, store, &limiter, &cancel).await
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
pub async fn process_trie_nodes_request_bounded(
    request: GetTrieNodes,
    store: Store,
    limiter: &SnapServingLimiter,
    cancel: &CancellationToken,
) -> Result<TrieNodes, SnapError> {
    // Validate malformed requests before waiting for or consuming a serving permit.
    if request.paths.iter().any(|paths| paths.is_empty()) {
        return Err(SnapError::BadRequest(
            "zero-item pathset requested".to_string(),
        ));
    }
    run_snap_blocking(limiter, cancel, move |cancel| {
        let mut nodes = vec![];
        // Clamp the peer-supplied budget so a single request cannot pull an unbounded
        // number of trie nodes into memory.
        let mut byte_budget = request.bytes.min(MAX_RESPONSE_BYTES);
        // Hard cap on the number of trie-node lookups per request. Each lookup traverses the
        // trie, so this bounds disk/CPU work directly; the byte budget only caps response size.
        // Tracked across pathsets and applied *before* the lookup so an oversized pathset can't
        // blow past it in a single call.
        let mut remaining_lookups = MAX_SERVE_LOOKUPS;
        if request.paths.is_empty() {
            return Ok(TrieNodes {
                id: request.id,
                nodes,
            });
        }
        // Pin ONE `TrieReadContext` for the entire request so both the state trie and
        // every storage pathset read from the exact same pinned snapshot and layer cache
        // (immune to concurrent commits between opens) while checking `cancel` on every
        // storage path and charging exactly one account lookup per pathset.
        let trie_ctx = store.open_trie_read_context_no_cache(request.root_hash)?;
        for paths in request.paths {
            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }
            // Empty pathsets were refused above.
            let Some((account_path, storage_paths)) = paths.split_first() else {
                continue;
            };
            // The path of a trie node is compact-encoded, whatever its length. Only the account
            // that a pathset takes storage nodes from is named by its hashed address. The first
            // path is one or the other by the pathset as it was sent, not by how much of it the
            // lookups left cover.
            if storage_paths.is_empty() {
                remaining_lookups -= 1;
                let node = trie_ctx.get_state_trie_node(account_path)?;
                byte_budget = byte_budget.saturating_sub(node.len() as u64);
                nodes.push(Bytes::from(node));
            } else {
                // The account takes a lookup too, so a single one left reaches no storage node.
                if remaining_lookups < 2 {
                    break;
                }
                remaining_lookups -= 1;
                // Every entry in a pathset is a separate trie lookup. Truncate the pathset to the
                // remaining lookup budget (partial responses are protocol-legal) so the count cap
                // bounds the work actually done — otherwise a peer could pack many all-miss paths
                // into a single pathset and probe them all in one call.
                let storage_paths = &storage_paths[..storage_paths.len().min(remaining_lookups)];
                remaining_lookups -= storage_paths.len();
                if let Ok(hashed_address) = <[u8; 32]>::try_from(account_path.as_ref()).map(H256) {
                    for some_paths in storage_paths.chunks(STORAGE_NODES_AT_ONCE) {
                        if cancel.is_cancelled() {
                            return Err(SnapError::Cancelled);
                        }
                        if byte_budget == 0 {
                            break;
                        }
                        let Some(found) =
                            trie_ctx.get_storage_trie_nodes(hashed_address, some_paths)?
                        else {
                            break;
                        };
                        for node in found {
                            if byte_budget == 0 {
                                break;
                            }
                            byte_budget = byte_budget.saturating_sub(node.len() as u64);
                            nodes.push(Bytes::from(node));
                        }
                    }
                }
            }
            if byte_budget == 0 || remaining_lookups == 0 {
                break;
            }
        }

        Ok(TrieNodes {
            id: request.id,
            nodes,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::connection::server::build_snap2_bal_response_cancellable;
    use crate::rlpx::snap::Snap2GetBlockAccessLists;
    use crate::snap::encodable_to_proof;
    use ethrex_common::types::{
        AccountUpdate, Code, Genesis, GenesisAccount, block_access_list::BlockAccessList,
    };
    use ethrex_common::{Address, H256, U256};
    use ethrex_crypto::NativeCrypto;
    use ethrex_crypto::keccak::keccak_hash;
    use ethrex_storage::{EngineType, StoreConfig};
    use std::collections::BTreeMap;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn saturating_shared_cap_enforces_worker_high_water_mark_across_all_five_handlers() {
        let cap = 2usize;
        let limiter = SnapServingLimiter::new(cap);
        let cancel = CancellationToken::new();
        let active = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let entered_two = Arc::new(Barrier::new(cap));

        let mut tasks = Vec::new();
        // Mix all 5 snap request categories (AccountRange, StorageRanges, ByteCodes,
        // TrieNodes, Snap2BlockAccessLists) through the shared limiter.
        for job_id in 0..10u64 {
            let limiter = limiter.clone();
            let cancel = cancel.clone();
            let active = Arc::clone(&active);
            let high_water = Arc::clone(&high_water);
            let entered_two = Arc::clone(&entered_two);
            tasks.push(tokio::spawn(async move {
                let kind = job_id % 5;
                run_snap_blocking(&limiter, &cancel, move |_cancel| {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    high_water.fetch_max(cur, Ordering::SeqCst);
                    if job_id < cap as u64 {
                        // Force the first `cap` jobs to overlap so we prove the cap is
                        // actually reached and not serialized accidentally.
                        entered_two.wait();
                    }
                    std::thread::sleep(Duration::from_millis(15));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok((job_id, kind))
                })
                .await
            }));
        }

        for (expected_id, task) in tasks.into_iter().enumerate() {
            let (id, _kind) = task.await.expect("join").expect("snap job");
            assert_eq!(id, expected_id as u64);
        }

        assert_eq!(
            high_water.load(Ordering::SeqCst),
            cap,
            "high-water mark must reach and never exceed the shared cap"
        );
        assert_eq!(limiter.available_permits(), cap);
        assert_eq!(limiter.active_jobs(), 0);
    }

    #[tokio::test]
    async fn cancelling_queued_waiter_returns_cancelled_without_running_or_leaking_permit() {
        let limiter = SnapServingLimiter::new(1);
        let held = Arc::clone(limiter.permits())
            .acquire_owned()
            .await
            .expect("acquire");

        let cancel = CancellationToken::new();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_clone = Arc::clone(&ran);
        let limiter_clone = limiter.clone();
        let cancel_clone = cancel.clone();

        let waiter = tokio::spawn(async move {
            run_snap_blocking(&limiter_clone, &cancel_clone, move |_cancel| {
                ran_clone.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
        });

        tokio::task::yield_now().await;
        cancel.cancel();

        let res = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter should cancel promptly")
            .expect("join");
        assert!(matches!(res, Err(SnapError::Cancelled)));
        assert!(!ran.load(Ordering::SeqCst));

        drop(held);
        assert_eq!(limiter.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_caller_future_mid_execution_keeps_permit_charged_until_worker_exits() {
        struct DropTracker(Arc<AtomicBool>);
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let limiter = SnapServingLimiter::new(1);
        let cancel = CancellationToken::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(Barrier::new(2));
        let view_dropped = Arc::new(AtomicBool::new(false));

        let limiter_clone = limiter.clone();
        let cancel_clone = cancel.clone();
        let started_clone = Arc::clone(&started);
        let release_clone = Arc::clone(&release);
        let view_dropped_clone = Arc::clone(&view_dropped);

        let handle = tokio::spawn(async move {
            run_snap_blocking(&limiter_clone, &cancel_clone, move |_cancel| {
                let _local_db_view = DropTracker(view_dropped_clone);
                started_clone.notify_one();
                release_clone.wait();
                Ok(())
            })
            .await
        });

        started.notified().await;
        // Abort/drop the awaiting async future (simulating peer disconnect mid-work).
        handle.abort();
        let _ = handle.await;

        // Permit and active-job count must remain charged while the blocking closure still holds its local view.
        assert_eq!(limiter.available_permits(), 0);
        assert_eq!(limiter.active_jobs(), 1);
        assert!(!view_dropped.load(Ordering::SeqCst));

        // Let the blocking closure finish and unwind its local view + owned permit + active guard.
        release.wait();

        assert!(
            limiter.drain(Duration::from_secs(2)).await,
            "drain should observe worker exit promptly"
        );
        assert!(view_dropped.load(Ordering::SeqCst));
        assert_eq!(limiter.available_permits(), 1);
        assert_eq!(limiter.active_jobs(), 0);
    }

    #[tokio::test]
    async fn panic_inside_worker_releases_permit_and_returns_task_panic() {
        let limiter = SnapServingLimiter::new(1);
        let cancel = CancellationToken::new();

        let err = run_snap_blocking(&limiter, &cancel, |_cancel| -> Result<(), SnapError> {
            panic!("simulated storage panic")
        })
        .await
        .expect_err("panic must surface as TaskPanic");

        assert!(matches!(err, SnapError::TaskPanic(_)));
        assert_eq!(limiter.available_permits(), 1);
        assert_eq!(limiter.active_jobs(), 0);
    }

    #[tokio::test]
    async fn closing_limiter_cancels_queued_jobs_and_drains_admitted_jobs_on_shutdown() {
        let limiter = SnapServingLimiter::new(1);
        let cancel = CancellationToken::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let exited = Arc::new(AtomicBool::new(false));

        let l_active = limiter.clone();
        let c_active = cancel.clone();
        let started_clone = Arc::clone(&started);
        let exited_clone = Arc::clone(&exited);
        let active_job = tokio::spawn(async move {
            run_snap_blocking(&l_active, &c_active, move |cancel| {
                started_clone.notify_one();
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                std::thread::sleep(Duration::from_millis(20));
                exited_clone.store(true, Ordering::SeqCst);
                Err::<(), SnapError>(SnapError::Cancelled)
            })
            .await
        });

        started.notified().await;

        let mut waiters = Vec::new();
        for _ in 0..2 {
            let l = limiter.clone();
            let c = cancel.clone();
            waiters.push(tokio::spawn(async move {
                run_snap_blocking(&l, &c, |_| Ok(())).await
            }));
        }

        tokio::task::yield_now().await;
        // Simulate node shutdown: cancel token, close limiter, and drain admitted blocking work.
        cancel.cancel();
        limiter.close();
        assert!(
            limiter.drain(Duration::from_secs(2)).await,
            "shutdown drain must wait for admitted blocking work to finish"
        );
        assert!(exited.load(Ordering::SeqCst));
        assert_eq!(limiter.active_jobs(), 0);

        for waiter in waiters {
            let res = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("shutdown should wake queued waiters")
                .expect("join");
            assert!(matches!(res, Err(SnapError::Cancelled)));
        }
        let res = active_job.await.expect("join active");
        assert!(matches!(res, Err(SnapError::Cancelled)));
    }

    #[tokio::test]
    async fn trie_nodes_rejects_empty_pathset_before_acquiring_permit() {
        let limiter = SnapServingLimiter::new(1);
        let _held = Arc::clone(limiter.permits())
            .acquire_owned()
            .await
            .expect("acquire");
        let cancel = CancellationToken::new();
        let store = Store::new("store.db", EngineType::InMemory).expect("store");

        let req = GetTrieNodes {
            id: 42,
            root_hash: H256::zero(),
            paths: vec![vec![]],
            bytes: 1024,
        };
        let res = tokio::time::timeout(
            Duration::from_millis(200),
            process_trie_nodes_request_bounded(req, store, &limiter, &cancel),
        )
        .await
        .expect("bad request must fail immediately without waiting on permits");
        assert!(matches!(res, Err(SnapError::BadRequest(_))));
    }

    #[tokio::test]
    async fn all_five_snap_handlers_preserve_ids_data_proofs_and_bal_ordering() {
        assert_snap_responses(EngineType::InMemory).await;
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn all_five_snap_handlers_serve_a_reopened_ethrexdb() {
        assert_snap_responses(EngineType::EthrexDbPureRust).await;
    }

    async fn assert_snap_responses(engine: EngineType) {
        // Only an on-disk engine needs a directory; the in-memory store never touches its path.
        let dir = (engine != EngineType::InMemory).then(|| tempfile::tempdir().expect("tempdir"));
        let path = dir
            .as_ref()
            .map_or(std::path::Path::new("store.db"), |dir| dir.path());
        let open_store = || {
            Store::new_with_config(
                path,
                engine,
                StoreConfig::with_history_cache_size(16 * 1024 * 1024),
            )
            .expect("store")
        };
        let mut store = open_store();
        let addr = Address::from_low_u64_be(0x1234);
        let mut code = vec![0x60, 0x00, 0x60, 0x00, 0xf3];
        code.resize(128, 0);
        let code_bytes = Bytes::from(code);
        let code = Code::from_bytecode(code_bytes.clone(), &NativeCrypto);
        let code_hash = code.hash;
        let slot_key = U256::from(1);
        let slot_val = U256::from(0xdeadbeefu64);

        let mut storage = BTreeMap::new();
        storage.insert(slot_key, slot_val);
        let mut alloc = BTreeMap::new();
        alloc.insert(
            addr,
            GenesisAccount {
                code: code_bytes.clone(),
                storage,
                balance: U256::from(1_000_000u64),
                nonce: 3,
            },
        );
        let genesis = Genesis {
            alloc,
            ..Default::default()
        };
        store.add_initial_state(genesis).await.expect("genesis");
        let header0 = store.get_block_header(0).expect("hdr").expect("genesis");
        let hashed_addr = H256(keccak_hash(addr.as_bytes()));

        // Advance state with a committed block 1 to test serving across a head advance.
        let update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(ethrex_common::types::AccountInfo {
                code_hash,
                balance: U256::from(2_000_000u64),
                nonce: 4,
            }),
            code: None,
            added_storage: Default::default(),
            removed_storage: false,
        };
        let inline = engine != EngineType::InMemory;
        assert_eq!(store.is_inline_merkle_v2(), inline);
        let updates = std::slice::from_ref(&update);
        let applied = if inline {
            ethrex_storage::store::AccountUpdatesList {
                state_trie_hash: store
                    .preview_account_updates_state_root(header0.hash(), updates)
                    .expect("preview")
                    .expect("root"),
                state_updates: vec![],
                storage_updates: vec![],
                wiped_storages: vec![],
                code_updates: vec![],
            }
        } else {
            store
                .apply_account_updates_batch(header0.hash(), updates)
                .expect("apply")
                .expect("root")
        };
        let root1 = applied.state_trie_hash;
        let b1 = ethrex_common::types::Block {
            header: ethrex_common::types::BlockHeader {
                parent_hash: header0.hash(),
                number: 1,
                state_root: root1,
                ..Default::default()
            },
            body: Default::default(),
        };
        let b1_hash = b1.hash();
        if inline {
            store
                .commit_flat_v2_block(
                    0,
                    header0.hash(),
                    header0.state_root,
                    1,
                    b1_hash,
                    None,
                    &[update],
                )
                .expect("commit native block");
        }
        store
            .store_block_updates(ethrex_storage::UpdateBatch {
                account_updates: applied.state_updates,
                storage_updates: applied.storage_updates,
                wiped_storages: applied.wiped_storages,
                receipts: vec![(b1_hash, vec![])],
                blocks: vec![b1],
                code_updates: applied.code_updates,
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .expect("store block updates");
        store
            .forkchoice_update(vec![(1, b1_hash)], 1, b1_hash, None, None)
            .await
            .expect("forkchoice update");

        // Store one BAL and leave another hash absent to test positional ordering + None.
        let bal_hash_present = H256::from_low_u64_be(100);
        let bal_hash_missing = H256::from_low_u64_be(200);
        store
            .store_block_access_list(bal_hash_present, &BlockAccessList::default())
            .expect("store bal");

        if inline {
            store
                .checkpoint_inline_merkle_v2_through(b1_hash)
                .expect("seal head");
            store.shutdown().await.expect("flush store");
            drop(store);
            store = open_store();
            assert_eq!(
                store.get_block_header(1).unwrap().unwrap().state_root,
                root1
            );
        }
        let limiter = SnapServingLimiter::new(2);
        let cancel = CancellationToken::new();

        // 1. GetAccountRange on advanced root
        let acc_res = process_account_range_request_bounded(
            GetAccountRange {
                id: 11,
                root_hash: root1,
                starting_hash: H256::zero(),
                limit_hash: H256::repeat_byte(0xff),
                response_bytes: 1024 * 1024,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("account range");
        assert_eq!(acc_res.id, 11);
        assert_eq!(acc_res.accounts.len(), 1);
        assert_eq!(acc_res.accounts[0].hash, hashed_addr);
        assert_eq!(acc_res.accounts[0].account.nonce, 4);
        let storage_root = acc_res.accounts[0].account.storage_root;
        let more = ethrex_trie::verify_range(
            root1,
            &H256::zero(),
            &[hashed_addr],
            &[acc_res.accounts[0].account.encode_to_vec()],
            &encodable_to_proof(&acc_res.proof),
        );
        assert!(!more.expect("the proof leads to the state root"));

        // 2. GetStorageRanges
        let hashed_slot = H256(keccak_hash(slot_key.to_big_endian()));
        let stor_res = process_storage_ranges_request_bounded(
            GetStorageRanges {
                id: 22,
                root_hash: root1,
                account_hashes: vec![hashed_addr],
                starting_hash: H256::zero(),
                limit_hash: H256::repeat_byte(0xff),
                response_bytes: 64,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("storage ranges");
        assert_eq!(stor_res.id, 22);
        assert_eq!(stor_res.slots.len(), 1);
        assert_eq!(stor_res.slots[0].len(), 1);
        assert_eq!(stor_res.slots[0][0].hash, hashed_slot);
        assert_eq!(stor_res.slots[0][0].data, slot_val);
        let more = ethrex_trie::verify_range(
            storage_root,
            &H256::zero(),
            &[hashed_slot],
            &[slot_val.encode_to_vec()],
            &encodable_to_proof(&stor_res.proof),
        );
        assert!(!more.expect("the proof leads to the storage root"));

        // 3. GetByteCodes (hit + genuine miss)
        let code_res = process_byte_codes_request_bounded(
            GetByteCodes {
                id: 33,
                hashes: vec![code_hash, H256::from_low_u64_be(999)],
                bytes: 1024 * 1024,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("bytecodes");
        assert_eq!(code_res.id, 33);
        assert_eq!(code_res.codes, vec![code_bytes]);

        // 4. GetTrieNodes (state and storage roots)
        let trie_res = process_trie_nodes_request_bounded(
            GetTrieNodes {
                id: 44,
                root_hash: root1,
                paths: vec![
                    vec![Bytes::new()],
                    vec![Bytes::copy_from_slice(hashed_addr.as_bytes()), Bytes::new()],
                ],
                bytes: 1024 * 1024,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("trie nodes");
        assert_eq!(trie_res.id, 44);
        let hashes = trie_res.nodes.iter().map(|node| H256(keccak_hash(node)));
        assert_eq!(hashes.collect::<Vec<_>>(), [root1, storage_root]);

        // 5. Snap2GetBlockAccessLists through run_snap_blocking (preserves order & None)
        let bal_store = store.clone();
        let bal_res = run_snap_blocking(&limiter, &cancel, move |cancel| {
            build_snap2_bal_response_cancellable(
                Snap2GetBlockAccessLists {
                    id: 55,
                    block_hashes: vec![bal_hash_missing, bal_hash_present],
                    response_bytes: 0,
                },
                &bal_store,
                cancel,
            )
        })
        .await
        .expect("snap2 bal");
        assert_eq!(bal_res.id, 55);
        assert_eq!(bal_res.bals.len(), 2);
        assert!(bal_res.bals[0].is_none());
        assert!(bal_res.bals[1].is_some());
        assert_eq!(
            bal_res.bals[1],
            store
                .get_block_access_list(bal_hash_present)
                .expect("canonical bal")
        );
        assert_eq!(limiter.available_permits(), 2);
        assert_eq!(limiter.active_jobs(), 0);
    }

    /// 1,500 accounts. Some have storage, one of them 3,000 slots.
    fn state_with_many_accounts() -> Genesis {
        let account = |i: u64| {
            let slots = match i {
                7 => 3_000,
                i if i % 50 == 0 => i / 10,
                _ => 0,
            };
            GenesisAccount {
                code: Bytes::new(),
                storage: (0..slots)
                    .map(|slot| (U256::from(slot), U256::from(slot % 200 + 1)))
                    .collect(),
                balance: U256::from(i + 1),
                nonce: i,
            }
        };
        Genesis {
            alloc: (0..1_500)
                .map(|i| (Address::from_low_u64_be(i + 1), account(i)))
                .collect(),
            ..Default::default()
        }
    }

    /// The messages have no equality, and their debug form shows every field.
    #[cfg(feature = "ethrexdb")]
    fn assert_same(got: impl std::fmt::Debug, expected: impl std::fmt::Debug) {
        assert_eq!(format!("{got:?}"), format!("{expected:?}"));
    }

    /// EthrexDB keeps no trie nodes: it builds its answers from flat rows and proofs. They SHALL be
    /// byte for byte those of a store that walks its tries.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn ethrexdb_answers_state_requests_like_a_store_with_tries() {
        use ethrex_common::types::AccountState;
        use ethrex_trie::Nibbles;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut with_tries = Store::new("", EngineType::InMemory).expect("store");
        let mut ethrexdb =
            Store::new(dir.path(), EngineType::EthrexDbPureRust).expect("EthrexDB store");
        for store in [&mut with_tries, &mut ethrexdb] {
            store
                .add_initial_state(state_with_many_accounts())
                .await
                .expect("genesis");
        }
        let root = with_tries.get_block_header(0).unwrap().unwrap().state_root;
        assert!(ethrexdb.is_inline_merkle_v2() && !with_tries.is_inline_merkle_v2());
        assert_eq!(
            ethrexdb.get_block_header(0).unwrap().unwrap().state_root,
            root
        );
        let accounts: Vec<(H256, AccountState)> = with_tries.iter_accounts(root).unwrap().collect();
        assert_eq!(accounts.len(), 1_500);
        let max = H256::repeat_byte(0xff);
        let past = |hash: H256| {
            H256(
                U256::from_big_endian(&hash.0)
                    .saturating_add(1.into())
                    .to_big_endian(),
            )
        };

        let known = [0, 1, 700, 1_499].map(|i: usize| accounts[i].0);
        let starts = known
            .iter()
            .flat_map(|&hash| [hash, past(hash)])
            .chain([H256::zero(), max]);
        for starting_hash in starts {
            for limit_hash in [H256::zero(), known[2], past(known[2]), max] {
                for response_bytes in [0, 1, 4_000, u64::MAX] {
                    let request = GetAccountRange {
                        id: 1,
                        root_hash: root,
                        starting_hash,
                        limit_hash,
                        response_bytes,
                    };
                    let expected =
                        process_account_range_request(request.clone(), with_tries.clone()).await;
                    let got = process_account_range_request(request, ethrexdb.clone()).await;
                    assert_same(got.unwrap(), expected.unwrap());
                }
            }
        }

        let with_storage: Vec<H256> = (accounts.iter())
            .filter(|(_, account)| {
                account.storage_root != *ethrex_common::constants::EMPTY_TRIE_HASH
            })
            .map(|(hash, _)| *hash)
            .collect();
        assert_eq!(with_storage.len(), 30);
        let large = H256(keccak_hash(Address::from_low_u64_be(8)));
        let slots: Vec<H256> = (with_tries.iter_storage(root, large).unwrap().unwrap())
            .map(|(hash, _)| hash)
            .collect();
        assert_eq!(slots.len(), 3_000);
        let some_accounts = [
            vec![large],
            vec![known[0], H256::zero()],
            with_storage.clone(),
        ];
        for account_hashes in some_accounts {
            for starting_hash in [H256::zero(), slots[0], past(slots[0]), slots[1_700], max] {
                for limit_hash in [slots[1_800], max] {
                    for response_bytes in [0, 5_000, u64::MAX] {
                        let request = GetStorageRanges {
                            id: 1,
                            root_hash: root,
                            account_hashes: account_hashes.clone(),
                            starting_hash,
                            limit_hash,
                            response_bytes,
                        };
                        let expected =
                            process_storage_ranges_request(request.clone(), with_tries.clone())
                                .await;
                        let got = process_storage_ranges_request(request, ethrexdb.clone()).await;
                        assert_same(got.unwrap(), expected.unwrap());
                    }
                }
            }
        }

        // Every prefix of some keys, which passes nodes, the inside of extensions and paths that
        // lead nowhere, and paths that no node can have.
        let paths_to = |key: H256| {
            let nibbles = Nibbles::from_raw(key.as_bytes(), false);
            (0..=64).map(move |depth| Bytes::from(nibbles.slice(0, depth).encode_compact()))
        };
        let impossible = || {
            [
                vec![0x11; 33],
                vec![0; 34],
                vec![0x15; 200],
                vec![0xff],
                vec![0x01, 0x02],
            ]
            .map(Bytes::from)
        };
        let mut pathsets: Vec<Vec<Bytes>> = Vec::new();
        for key in [
            accounts[0].0,
            accounts[900].0,
            H256::zero(),
            past(accounts[4].0),
        ] {
            pathsets.extend(paths_to(key).chain(impossible()).map(|path| vec![path]));
        }
        for owner in [large, with_storage[3], known[0], H256::zero()] {
            let owner = Bytes::copy_from_slice(owner.as_bytes());
            let paths = [slots[0], slots[2_000], H256::zero()]
                .into_iter()
                .flat_map(paths_to);
            pathsets.push(
                std::iter::once(owner)
                    .chain(paths)
                    .chain(impossible())
                    .collect(),
            );
        }
        let mut found = 0;
        for pathset in pathsets {
            let request = GetTrieNodes {
                id: 1,
                root_hash: root,
                paths: vec![pathset],
                bytes: u64::MAX,
            };
            let expected = process_trie_nodes_request(request.clone(), with_tries.clone())
                .await
                .unwrap();
            let got = process_trie_nodes_request(request, ethrexdb.clone())
                .await
                .unwrap();
            found += expected
                .nodes
                .iter()
                .filter(|node| !node.is_empty())
                .count();
            assert_eq!(got.nodes, expected.nodes);
        }
        assert!(found > 20, "{found} nodes compared");
    }

    /// A peer sends the paths, so one that no node can have SHALL not cost it the other nodes.
    #[tokio::test]
    async fn an_impossible_path_gives_an_empty_node_and_the_rest_is_served() {
        let mut store = Store::new("", EngineType::InMemory).expect("store");
        store
            .add_initial_state(state_with_many_accounts())
            .await
            .expect("genesis");
        let root = store.get_block_header(0).unwrap().unwrap().state_root;
        let request = GetTrieNodes {
            id: 1,
            root_hash: root,
            paths: vec![vec![vec![1; 57].into()], vec![Bytes::new()]],
            bytes: u64::MAX,
        };
        let nodes = process_trie_nodes_request(request, store)
            .await
            .unwrap()
            .nodes;
        assert_eq!(nodes.len(), 2);
        assert!(nodes[0].is_empty());
        assert_eq!(H256(keccak_hash(&nodes[1])), root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_mid_blocking_work_cooperatively_aborts_and_suppresses_reply() {
        let limiter = SnapServingLimiter::new(1);
        let cancel = CancellationToken::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let saw_cancel = Arc::new(AtomicBool::new(false));

        let l = limiter.clone();
        let c = cancel.clone();
        let started_clone = Arc::clone(&started);
        let saw_cancel_clone = Arc::clone(&saw_cancel);
        let handle = tokio::spawn(async move {
            run_snap_blocking(&l, &c, move |cancel| {
                started_clone.notify_one();
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                saw_cancel_clone.store(true, Ordering::SeqCst);
                Err::<u64, SnapError>(SnapError::Cancelled)
            })
            .await
        });

        started.notified().await;
        cancel.cancel();

        let res = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("should finish promptly via cooperative cancellation")
            .expect("join");
        assert!(matches!(res, Err(SnapError::Cancelled)));
        assert!(
            limiter.drain(Duration::from_secs(2)).await,
            "blocking closure must observe cancellation and release active job guard"
        );
        assert!(saw_cancel.load(Ordering::SeqCst));
        assert_eq!(limiter.available_permits(), 1);
        assert_eq!(limiter.active_jobs(), 0);
    }

    #[tokio::test]
    async fn unavailable_root_returns_empty_snap_range_responses() {
        let mut store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        store
            .add_initial_state(ethrex_common::types::Genesis::default())
            .await
            .unwrap();
        let missing_root = H256::repeat_byte(0xde);

        let acct_resp = process_account_range_request(
            GetAccountRange {
                id: 77,
                root_hash: missing_root,
                starting_hash: H256::zero(),
                limit_hash: H256::repeat_byte(0xff),
                response_bytes: 1024,
            },
            store.clone(),
        )
        .await
        .expect("unavailable root must return empty AccountRange per Snap/1 spec");
        assert_eq!(acct_resp.id, 77);
        assert!(acct_resp.accounts.is_empty());
        assert!(acct_resp.proof.is_empty());

        let stor_resp = process_storage_ranges_request(
            GetStorageRanges {
                id: 88,
                root_hash: missing_root,
                account_hashes: vec![H256::repeat_byte(0x11)],
                starting_hash: H256::zero(),
                limit_hash: H256::repeat_byte(0xff),
                response_bytes: 1024,
            },
            store,
        )
        .await
        .expect("unavailable root must return empty StorageRanges per Snap/1 spec");
        assert_eq!(stor_resp.id, 88);
        assert!(stor_resp.slots.is_empty());
        assert!(stor_resp.proof.is_empty());
    }

    #[tokio::test]
    async fn storage_ranges_partial_bounds_serve_at_most_one_account_and_charge_proof_bytes() {
        let mut store = Store::new("store.db", EngineType::InMemory).expect("store");
        let addr = Address::from_low_u64_be(0x5555);
        let mut storage = BTreeMap::new();
        for i in 1..=16u64 {
            storage.insert(U256::from(i), U256::from(i * 100));
        }
        let mut alloc = BTreeMap::new();
        alloc.insert(
            addr,
            GenesisAccount {
                code: Bytes::new(),
                storage,
                balance: U256::from(1u64),
                nonce: 1,
            },
        );
        store
            .add_initial_state(Genesis {
                alloc,
                ..Default::default()
            })
            .await
            .expect("genesis");
        let root = store
            .get_block_header(0)
            .expect("hdr")
            .expect("genesis")
            .state_root;
        let hashed_addr = H256(keccak_hash(addr.as_bytes()));
        let limiter = SnapServingLimiter::new(1);
        let cancel = CancellationToken::new();

        // 1,024 duplicate account hashes with non-zero starting_hash past all slots must
        // process at most 1 account (single proof, not 1,024x proof amplification).
        let past_all_slots = H256([0xff; 32]);
        let expected_single_proof = proof_to_encodable(
            store
                .get_storage_range_proof(root, hashed_addr, past_all_slots, None)
                .expect("proof")
                .expect("account"),
        );
        assert!(!expected_single_proof.is_empty());

        let res = process_storage_ranges_request_bounded(
            GetStorageRanges {
                id: 1,
                root_hash: root,
                account_hashes: vec![hashed_addr; 1024],
                starting_hash: past_all_slots,
                limit_hash: H256([0xff; 32]),
                response_bytes: 1024 * 1024,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("storage ranges");
        assert!(res.slots.is_empty());
        assert_eq!(res.proof, expected_single_proof);

        // Non-zero starting_hash before slots also stops after the first account.
        let res = process_storage_ranges_request_bounded(
            GetStorageRanges {
                id: 2,
                root_hash: root,
                account_hashes: vec![hashed_addr; 1024],
                starting_hash: H256::from_low_u64_be(1),
                limit_hash: H256([0xff; 32]),
                response_bytes: 1024 * 1024,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("storage ranges");
        assert_eq!(res.slots.len(), 1);
        let expected_proof = proof_to_encodable(
            store
                .get_storage_range_proof(
                    root,
                    hashed_addr,
                    H256::from_low_u64_be(1),
                    res.slots[0].last().map(|s| s.hash),
                )
                .expect("proof")
                .expect("account"),
        );
        assert_eq!(res.proof, expected_proof);

        // Non-max limit_hash (specifically targeting the smallest hashed slot) also stops
        // after the first account and returns a non-empty slot range + proof.
        let min_slot_hash = (1..=16u64)
            .map(|i| H256(keccak_hash(U256::from(i).to_big_endian())))
            .min()
            .expect("min slot hash");
        let res = process_storage_ranges_request_bounded(
            GetStorageRanges {
                id: 3,
                root_hash: root,
                account_hashes: vec![hashed_addr; 1024],
                starting_hash: H256::zero(),
                limit_hash: min_slot_hash,
                response_bytes: 1024 * 1024,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("storage ranges");
        assert_eq!(res.slots.len(), 1);
        assert_eq!(res.slots[0].len(), 1);
        assert_eq!(res.slots[0][0].hash, min_slot_hash);
        assert!(!res.proof.is_empty());

        // Proof-byte charging: with two accounts and a response budget that leaves room for
        // slots but is exhausted once the capped first account's proof bytes are charged,
        // the second account must not be served.
        let res = process_storage_ranges_request_bounded(
            GetStorageRanges {
                id: 4,
                root_hash: root,
                account_hashes: vec![hashed_addr, hashed_addr],
                starting_hash: H256::zero(),
                limit_hash: H256([0xff; 32]),
                response_bytes: 64,
            },
            store,
            &limiter,
            &cancel,
        )
        .await
        .expect("storage ranges");
        assert_eq!(res.slots.len(), 1);
        assert_eq!(res.slots[0].len(), 1);
        assert!(!res.proof.is_empty());
    }
}
