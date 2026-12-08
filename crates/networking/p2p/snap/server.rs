use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::Store;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::rlpx::snap::{
    AccountRange, AccountRangeUnit, ByteCodes, GetAccountRange, GetByteCodes, GetStorageRanges,
    GetTrieNodes, StorageRanges, StorageSlot, TrieNodes,
};
use ethrex_common::{
    H256,
    types::{AccountState, AccountStateSlimCodec},
};

use super::constants::{HASH_MAX, MAX_RESPONSE_BYTES};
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

/// Shared FIFO concurrency limiter and graceful-shutdown drainer for snap serving
/// across all inbound and outbound peer connections.
#[derive(Clone, Debug)]
pub struct SnapServingLimiter {
    permits: Arc<Semaphore>,
    state: Arc<Mutex<SnapLimiterState>>,
    drained: Arc<Notify>,
}

#[derive(Debug, Default)]
struct SnapLimiterState {
    closed: bool,
    active: usize,
}

struct ActiveSnapJobGuard {
    state: Arc<Mutex<SnapLimiterState>>,
    drained: Arc<Notify>,
}

impl Drop for ActiveSnapJobGuard {
    fn drop(&mut self) {
        let became_zero = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active = state.active.saturating_sub(1);
            state.active == 0
        };
        if became_zero {
            self.drained.notify_waiters();
        }
    }
}

impl SnapServingLimiter {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_concurrent)),
            state: Arc::new(Mutex::new(SnapLimiterState::default())),
            drained: Arc::new(Notify::new()),
        }
    }

    /// Atomically closes admission (serialized against job registration) and closes the
    /// underlying permit semaphore so queued waiters wake immediately and no new blocking
    /// snap job can be registered after `close()` returns.
    pub fn close(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
        }
        self.permits.close();
    }

    pub fn available_permits(&self) -> usize {
        self.permits.available_permits()
    }

    pub fn active_jobs(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    #[cfg(test)]
    pub(crate) fn permits(&self) -> &Arc<Semaphore> {
        &self.permits
    }

    /// Waits for all admitted blocking snap serving jobs to finish (including unwind on
    /// panic), bounded by `timeout`. Returns `true` if all jobs drained before `timeout`.
    pub async fn drain(&self, timeout: Duration) -> bool {
        let wait_zero = async {
            loop {
                let mut notified = std::pin::pin!(self.drained.notified());
                notified.as_mut().enable();
                if self.state.lock().unwrap_or_else(|e| e.into_inner()).active == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait_zero).await.is_ok()
    }
}

/// Acquires a permit from the shared snap-serving limiter (FIFO) unless `cancel` fires
/// first or the limiter is closed, then runs `work` on Tokio's blocking pool with a
/// cooperative cancellation token.
///
/// Admission is serialized with [`SnapServingLimiter::close`] under the limiter mutex so
/// `close()` + `drain()` can never observe zero before an admitted job is counted.
/// Ownership of both the `OwnedSemaphorePermit` and the active-job shutdown guard is moved
/// into the blocking closure so they stay charged until `work` finishes (or unwinds on
/// panic) and drops any DB iterators/views — even if `cancel` fires and the calling actor
/// returns immediately — and are released before control returns to the caller for
/// outbound network writes.
pub async fn run_snap_blocking<T, F>(
    limiter: &SnapServingLimiter,
    cancel: &CancellationToken,
    work: F,
) -> Result<T, SnapError>
where
    T: Send + 'static,
    F: FnOnce(&CancellationToken) -> Result<T, SnapError> + Send + 'static,
{
    let permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SnapError::Cancelled),
        acquired = Arc::clone(&limiter.permits).acquire_owned() => {
            acquired.map_err(|_| SnapError::Cancelled)?
        }
    };
    {
        let mut state = limiter.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || cancel.is_cancelled() {
            return Err(SnapError::Cancelled);
        }
        state.active += 1;
    }
    let active_guard = ActiveSnapJobGuard {
        state: Arc::clone(&limiter.state),
        drained: Arc::clone(&limiter.drained),
    };
    let cancel_for_blocking = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let _active_guard = active_guard;
        let _permit = permit;
        if cancel_for_blocking.is_cancelled() {
            return Err(SnapError::Cancelled);
        }
        work(&cancel_for_blocking)
    });
    // Return promptly if `cancel` fires so connection teardown does not stall behind an
    // active blocking job; `_permit` and `_active_guard` remain owned inside the blocking
    // closure until it cooperatively exits and drops its DB iterators/views.
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SnapError::Cancelled),
        res = handle => res.map_err(|e| SnapError::TaskPanic(e.to_string()))??,
    };
    if cancel.is_cancelled() {
        return Err(SnapError::Cancelled);
    }
    Ok(result)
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
        for (hash, account) in store.iter_accounts_from(request.root_hash, request.starting_hash)? {
            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }
            debug_assert!(hash >= request.starting_hash);
            bytes_used += 32 + AccountStateSlimCodec(account).length() as u64;
            accounts.push(AccountRangeUnit { hash, account });
            if hash >= request.limit_hash || bytes_used >= byte_budget {
                break;
            }
        }
        if cancel.is_cancelled() {
            return Err(SnapError::Cancelled);
        }
        let proof = proof_to_encodable(store.get_account_range_proof(
            request.root_hash,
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

        // Cap the number of accounts probed per request (`MAX_SERVE_LOOKUPS`): each opens a
        // storage trie, and an all-miss `account_hashes` list returns nothing, so the byte
        // budget alone wouldn't bound the walk. Partial responses are protocol-legal.
        for (index, hashed_address) in request
            .account_hashes
            .into_iter()
            .take(MAX_SERVE_LOOKUPS)
            .enumerate()
        {
            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }
            let mut account_slots = vec![];
            let mut res_capped = false;

            // The starting and limit hashes bound the first account only; every later
            // account is served from its first slot.
            let (starting_hash, limit_hash) = if index == 0 {
                (request.starting_hash, request.limit_hash)
            } else {
                (H256::zero(), HASH_MAX)
            };

            if let Some(storage_iter) =
                store.iter_storage_from(request.root_hash, hashed_address, starting_hash)?
            {
                let mut storage_iter = storage_iter.peekable();
                while let Some((hash, data)) = storage_iter.next() {
                    if cancel.is_cancelled() {
                        return Err(SnapError::Cancelled);
                    }
                    debug_assert!(hash >= starting_hash);
                    bytes_used += 64_u64; // slot size
                    account_slots.push(StorageSlot { hash, data });
                    if hash >= limit_hash || bytes_used >= byte_budget {
                        // A range that the limit hash cuts before the last slot of the account
                        // is partial too, so it is proved like one cut by the byte budget.
                        if bytes_used >= byte_budget || storage_iter.peek().is_some() {
                            res_capped = true;
                        }
                        break;
                    }
                }
            }

            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }

            // Generate proofs only if the response doesn't contain the full storage range for the account
            // Aka if the starting hash is not zero or if the range was cut by the byte budget or the limit hash
            let proved = !starting_hash.is_zero() || res_capped && !account_slots.is_empty();
            if proved {
                proof.extend(proof_to_encodable(
                    store
                        .get_storage_range_proof(
                            request.root_hash,
                            hashed_address,
                            starting_hash,
                            account_slots.last().map(|acc| acc.hash),
                        )?
                        .unwrap_or_default(),
                ));
            }

            // Absent accounts / empty ranges return no slots and aren't included; the
            // lookup-count cap (not a byte charge) bounds an all-miss `account_hashes` walk.
            if !account_slots.is_empty() {
                slots.push(account_slots);
            }

            // Only the last range of a reply may carry a proof.
            if proved || bytes_used >= byte_budget {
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
            if let Some(code) = store.get_account_code(code_hash)? {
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
        let trie_ctx = store.open_trie_read_context(request.root_hash)?;
        let state_trie = trie_ctx.open_state_trie()?;
        for paths in request.paths {
            if cancel.is_cancelled() {
                return Err(SnapError::Cancelled);
            }
            // Every entry in a pathset is a separate trie lookup. Truncate the pathset to the
            // remaining lookup budget (partial responses are protocol-legal) so the count cap
            // bounds the work actually done — otherwise a peer could pack many all-miss paths
            // into a single pathset and probe them all in one call.
            let paths: Vec<_> = paths
                .into_iter()
                .take(remaining_lookups)
                .map(|bytes| bytes.to_vec())
                .collect();
            remaining_lookups -= paths.len();
            if paths.is_empty() {
                break;
            }
            let account_path = &paths[0];
            if paths.len() == 1 {
                let node = state_trie.get_node(account_path)?;
                byte_budget = byte_budget.saturating_sub(node.len() as u64);
                nodes.push(Bytes::from(node));
            } else if let Some(account_state) = state_trie
                .get(account_path)?
                .map(|ref rlp| AccountState::decode(rlp))
                .transpose()?
                && let Ok(hashed_address) = account_path.clone().try_into().map(H256)
            {
                let storage_trie =
                    trie_ctx.open_storage_trie(hashed_address, account_state.storage_root)?;
                for path in paths.iter().skip(1) {
                    if cancel.is_cancelled() {
                        return Err(SnapError::Cancelled);
                    }
                    if byte_budget == 0 {
                        break;
                    }
                    let node = storage_trie.get_node(path)?;
                    byte_budget = byte_budget.saturating_sub(node.len() as u64);
                    nodes.push(Bytes::from(node));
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
    use ethrex_common::types::{
        AccountUpdate, Code, Genesis, GenesisAccount, block_access_list::BlockAccessList,
    };
    use ethrex_common::{Address, H256, U256};
    use ethrex_crypto::NativeCrypto;
    use ethrex_crypto::keccak::keccak_hash;
    use ethrex_storage::EngineType;
    use std::collections::BTreeMap;
    use std::sync::{
        Barrier,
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
        let held = Arc::clone(&limiter.permits)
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
        let _held = Arc::clone(&limiter.permits)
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
        let mut store = Store::new("store.db", EngineType::InMemory).expect("store");
        let addr = Address::from_low_u64_be(0x1234);
        let code_bytes = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]);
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
        let applied = store
            .apply_account_updates_batch(header0.hash(), &[update])
            .expect("apply")
            .expect("root");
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

        // 2. GetStorageRanges
        let stor_res = process_storage_ranges_request_bounded(
            GetStorageRanges {
                id: 22,
                root_hash: root1,
                account_hashes: vec![hashed_addr],
                starting_hash: H256::zero(),
                limit_hash: H256::repeat_byte(0xff),
                response_bytes: 1024 * 1024,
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
        assert_eq!(stor_res.slots[0][0].data, slot_val);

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

        // 4. GetTrieNodes (root node)
        let trie_res = process_trie_nodes_request_bounded(
            GetTrieNodes {
                id: 44,
                root_hash: root1,
                paths: vec![vec![Bytes::new()]],
                bytes: 1024 * 1024,
            },
            store.clone(),
            &limiter,
            &cancel,
        )
        .await
        .expect("trie nodes");
        assert_eq!(trie_res.id, 44);
        assert!(!trie_res.nodes.is_empty());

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
        assert_eq!(limiter.available_permits(), 2);
        assert_eq!(limiter.active_jobs(), 0);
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
}
