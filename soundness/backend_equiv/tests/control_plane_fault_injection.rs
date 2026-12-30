#![forbid(unsafe_code)]

//! `P1.G2` Deterministic Control-Plane Fault-Injection Suite:
//!
//! 1. **`MC-1` `KzgVerifyLimiter` `newPayload`-active priority fence (`ethrex-blockchain`):**
//!    - Zero-race pinned-future polling proving priority yield while `enter_new_payload_kzg_fence()`
//!      is held & immediate wake upon guard drop.
//!    - Unwind-safe RAII release under `std::panic::catch_unwind` and panicking Tokio tasks
//!      waking a genuinely parked waiter well below the `200 ms` safety cap.
//!    - Fairness under the `200 ms` anti-starvation cap (`KZG_NEW_PAYLOAD_FENCE_MAX_WAIT`) across
//!      continuously overlapping / handoff `newPayload` guards (asserting `>= 3` overlapping
//!      handoffs and tight breakthrough latency `160 ms..450 ms`).
//!    - Deterministic zero-race saturation of all `16` `queued` slots + immediate `17th`
//!      `KzgVerifyAcquireError::Overloaded`, explicit mid-fence cancellation verification,
//!      128-task concurrent burst with verified overlapping `newPayload` fence pulses, and
//!      post-burst zero-leak proofs for BOTH all `16` `queued` slots AND all `active` CPU slots.
//! 2. **Snap Sync Phase 4 pivot-update & `Inconclusive` retention invariants (`ethrex-p2p`):**
//!    - Live localhost RLPx pivot advance (`update_pivot`) verifying contiguous header ingestion,
//!      durable `HeaderDownloadCheckpoint` persistence, diagnostics tracking, and full cold
//!      `SnapBlockSyncState::resume_from_checkpoint()` reconstruction.
//!    - Unavailable / unpropagated FCU target (`0xee..ee`) fault injection proving the real
//!      localhost peer query executed (`peer_score` decremented by `record_failure`) and timed
//!      out cleanly during retry backoff while preserving `HeaderDownloadCheckpoint`,
//!      `block_hashes`, diagnostics, and canonical head (`0`).
//!    - Genuine `PivotAppendOutcome::InconclusiveAncestry` (`snap_sync.rs:626 -> 655 -> 7583`)
//!      fault injection via `HeaderLookupProbeBackend`: provider serves a full contiguous
//!      31-header Fork B chain (`3..=33`) whose `B3.parent_hash = H2_b != H2_a` is missing;
//!      proves `fetch_pivot_update_candidate` succeeded (`B33` & `B8` fetched),
//!      `validate_and_append_pivot_headers` entered the backward bridge walk and queried `H2_b`
//!      on the provider, returned `InconclusiveAncestry` WITHOUT penalizing `peer_score`, and
//!      preserved `HeaderDownloadCheckpoint`, `block_hashes`, diagnostics, and canonical head.
//!    - Dangling `HeaderDownloadCheckpoint` recovery proving fail-safe fallback to canonical head.

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use ethrex_blockchain::{
    Blockchain, KzgVerifyAcquireError, KzgVerifyRunError, enter_new_payload_kzg_fence,
    kzg_verify_limiter,
};
use ethrex_common::H256;
use ethrex_common::utils::effective_fast_cpus;
use ethrex_p2p::network::P2PContext;
use ethrex_p2p::peer_handler::PeerHandler;
use ethrex_p2p::peer_table::{PeerTableServer, PeerTableServerProtocol as _};
use ethrex_p2p::rlpx::connection::server::PeerConnection;
use ethrex_p2p::rlpx::initiator::{RLPxInitiator, RlpxInitiatorProtocol as _};
use ethrex_p2p::snap::constants::PIVOT_DISTANCE;
use ethrex_p2p::sync::{SnapBlockSyncState, SyncDiagnostics, update_pivot};
use ethrex_p2p::types::{NetworkConfig, Node};
use ethrex_p2p::utils::{current_unix_time, public_key_from_signing_key};
use ethrex_soundness_parallel_equiv::build_test_genesis;
use ethrex_storage::api::tables::HEADERS;
use ethrex_storage::api::{
    PrefixResult, StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
};
use ethrex_storage::backend::in_memory::InMemoryBackend;
use ethrex_storage::error::StoreError;
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;
use tokio::sync::{Mutex, RwLock, oneshot};
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

const EXPECTED_MAX_PENDING: usize = 16;

/// Serializes access to the process-wide `kzg_verify_limiter()` singleton even if the test
/// binary is executed without `--test-threads=1`.
fn kzg_singleton_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn expected_singleton_active_permits() -> usize {
    let fast_cpus = effective_fast_cpus();
    if fast_cpus <= 8 {
        (fast_cpus / 4).max(1)
    } else {
        (fast_cpus / 2).clamp(1, 4)
    }
}

/// Polls a pinned `limiter.acquire()` future ONCE synchronously and asserts it returns
/// `Poll::Pending` (meaning `queued.try_acquire_owned()` succeeded synchronously and the
/// future has registered on the active `newPayload` fence or `active` semaphore).
async fn assert_acquire_parks_on_first_poll<F>(fut: &mut std::pin::Pin<Box<F>>, context: &str)
where
    F: std::future::Future<
            Output = Result<ethrex_blockchain::KzgVerifyPermit, KzgVerifyAcquireError>,
        >,
{
    tokio::select! {
        biased;
        res = fut.as_mut() => {
            panic!("{context}: expected acquire() to park (Poll::Pending), but resolved immediately with {:?}", res.map(|_| "Permit"));
        }
        _ = std::future::ready(()) => {}
    }
}

/// Deterministic `MC-1` `KzgVerifyLimiter` priority-fence test covering:
/// 1. Priority yield while `enter_new_payload_kzg_fence()` is active & immediate resume on drop.
/// 2. Panic/unwind RAII release (`catch_unwind` + panicking Tokio task) waking a genuinely
///    parked waiter well before the `200 ms` fallback cap.
/// 3. Fairness under the `200 ms` anti-starvation cap across continuously overlapping / handoff
///    `newPayload` guards (proving `>= 3` overlapping handoffs and bounded `160..450 ms` wait).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mc1_kzg_priority_fence_fairness_anti_starvation_and_panic_unwind() {
    let _serial = kzg_singleton_lock().lock().await;
    let limiter = kzg_verify_limiter();

    // 1. Priority yield while `newPayload` is active & immediate wake upon guard drop.
    {
        let fence_guard = enter_new_payload_kzg_fence();
        let mut waiter = Box::pin(limiter.acquire());
        assert_acquire_parks_on_first_poll(&mut waiter, "priority yield while fence held").await;

        // Must remain parked for 40ms while `fence_guard` is held (well below 200ms safety cap).
        assert!(
            tokio::time::timeout(Duration::from_millis(40), &mut waiter)
                .await
                .is_err(),
            "KZG waiter must stay yielded while engine_newPayload fence is held"
        );

        let drop_at = Instant::now();
        drop(fence_guard);

        let permit = tokio::time::timeout(Duration::from_millis(100), waiter)
            .await
            .expect("waiter must resume promptly after fence drop")
            .expect("waiter acquire");
        assert!(
            drop_at.elapsed() < Duration::from_millis(100),
            "wake latency after fence drop was unexpectedly high: {:?}",
            drop_at.elapsed()
        );
        drop(permit);
    }

    // 2. Panic/unwind RAII release: both an async panicking Tokio task and synchronous
    //    `catch_unwind` MUST decrement `new_payload_active` cleanly and wake a genuinely
    //    parked KZG waiter immediately (well below the 200ms anti-starvation fallback).
    {
        let (panic_armed_tx, panic_armed_rx) = oneshot::channel();
        let (trigger_panic_tx, trigger_panic_rx) = oneshot::channel();

        let panicking_task = tokio::spawn(async move {
            let _guard = enter_new_payload_kzg_fence();
            let _ = panic_armed_tx.send(());
            let _ = trigger_panic_rx.await;
            panic!("simulated panic inside engine_newPayload while holding KZG fence");
        });
        panic_armed_rx.await.expect("panicking task armed fence");

        // Synchronously park a pinned waiter behind the panicking task's fence.
        let mut waiter = Box::pin(limiter.acquire());
        assert_acquire_parks_on_first_poll(&mut waiter, "parked behind panicking fence").await;
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut waiter)
                .await
                .is_err(),
            "waiter must remain parked before panic unwind"
        );

        let unwind_started = Instant::now();
        let _ = trigger_panic_tx.send(());
        let join_err = panicking_task
            .await
            .expect_err("panicking task must return JoinError");
        assert!(join_err.is_panic());

        // Waiter must wake immediately from `NewPayloadActiveGuard::drop`, well before 200ms!
        let permit = tokio::time::timeout(Duration::from_millis(100), waiter)
            .await
            .expect("waiter must wake immediately after panic unwind")
            .expect("waiter acquire");
        assert!(
            unwind_started.elapsed() < Duration::from_millis(100),
            "panic unwind wake took {:?} (expected immediate wake << 200ms)",
            unwind_started.elapsed()
        );
        drop(permit);

        // Also test synchronous `std::panic::catch_unwind` RAII cleanup.
        let sync_res = std::panic::catch_unwind(|| {
            let _guard = enter_new_payload_kzg_fence();
            panic!("sync unwind while holding KZG fence");
        });
        assert!(sync_res.is_err());

        let t0 = Instant::now();
        let permit = tokio::time::timeout(Duration::from_millis(50), limiter.acquire())
            .await
            .expect("immediate acquire after sync unwind")
            .expect("permit");
        assert!(t0.elapsed() < Duration::from_millis(50));
        drop(permit);
    }

    // 3. Fairness under the `200 ms` anti-starvation cap across continuously overlapping
    //    `newPayload` guard handoffs (new guard acquired BEFORE previous guard drops so
    //    `new_payload_active` never reaches 0 during the entire wait window!).
    {
        let handoffs = Arc::new(AtomicUsize::new(0));
        let handoffs_bg = Arc::clone(&handoffs);
        let (handoff_ready_tx, handoff_ready_rx) = oneshot::channel();
        let (stop_handoff_tx, mut stop_handoff_rx) = oneshot::channel::<()>();

        let handoff_task = tokio::spawn(async move {
            let mut active_guard = enter_new_payload_kzg_fence();
            let _ = handoff_ready_tx.send(());
            let mut ticker = tokio::time::interval(Duration::from_millis(40));
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = &mut stop_handoff_rx => break,
                    _ = ticker.tick() => {
                        // Acquire overlapping successor BEFORE dropping predecessor!
                        let next_guard = enter_new_payload_kzg_fence();
                        drop(active_guard);
                        active_guard = next_guard;
                        handoffs_bg.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            drop(active_guard);
        });
        handoff_ready_rx.await.expect("handoff active");

        let t0 = Instant::now();
        let permit = tokio::time::timeout(Duration::from_millis(450), limiter.acquire())
            .await
            .expect("KZG waiter must break through 200ms anti-starvation cap within 450ms")
            .expect("acquire under anti-starvation cap");
        let elapsed = t0.elapsed();
        let observed_handoffs = handoffs.load(Ordering::Relaxed);
        assert!(
            observed_handoffs >= 3,
            "expected >= 3 overlapping newPayload guard handoffs during 200ms fence window, observed {observed_handoffs}"
        );
        assert!(
            elapsed >= Duration::from_millis(160),
            "waiter bypassed the 200ms priority fence too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(450),
            "waiter starved beyond bounded 200ms anti-starvation cap: {elapsed:?}"
        );
        drop(permit);

        let _ = stop_handoff_tx.send(());
        handoff_task.await.expect("handoff task joined cleanly");
    }
}

/// Deterministic `MC-1` `KzgVerifyLimiter` burst stress test covering:
/// 1. Zero-race saturation of all `KZG_VERIFY_MAX_PENDING = 16` queued slots via pinned-future
///    polling + immediate `17th` `Overloaded` rejection + mid-fence cancellation of 8 waiters.
/// 2. High-concurrency burst (`128` concurrent `run_blocking` tasks + verified overlapping
///    `newPayload` fence pulses) completing with zero deadlock.
/// 3. Post-burst zero-leak accounting proving BOTH all `16` `queued` slots AND all `active`
///    CPU slots are completely free with zero stuck fence state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mc1_kzg_limiter_concurrent_burst_overload_cancel_and_zero_deadlock() {
    let _serial = kzg_singleton_lock().lock().await;
    let limiter = kzg_verify_limiter();

    // 1. Deterministically saturate all 16 `queued` slots behind a held `newPayload` fence
    //    (zero race: every pinned future synchronously reserves its `queued` permit on first
    //    poll!), verify 17th fails immediately with `Overloaded`, cancel 8 waiters by dropping
    //    their pinned futures, verify 8 slots immediately become re-reservable, then drop the
    //    fence and drive all surviving waiters to completion via `JoinSet`.
    {
        let fence_guard = enter_new_payload_kzg_fence();
        let mut parked = Vec::with_capacity(EXPECTED_MAX_PENDING);
        for idx in 0..EXPECTED_MAX_PENDING {
            let mut fut = Box::pin(limiter.acquire());
            assert_acquire_parks_on_first_poll(
                &mut fut,
                &format!("saturate queued slot {idx}/{EXPECTED_MAX_PENDING}"),
            )
            .await;
            parked.push(fut);
        }

        // 17th concurrent acquire MUST fail synchronously with `Overloaded`.
        let overload_res = limiter.acquire().await;
        assert!(
            matches!(overload_res, Err(KzgVerifyAcquireError::Overloaded)),
            "17th acquire must fail immediately with Overloaded, got {:?}",
            overload_res.map(|_| "Permit")
        );

        // Cancel the first 8 parked futures mid-fence; their queued permits MUST drop cleanly.
        drop(parked.drain(0..8));

        // Prove all 8 freed queued slots are immediately reusable under the still-held fence,
        // then drop those 8 probes before releasing the fence.
        let mut reuse_probes = Vec::with_capacity(8);
        for idx in 0..8 {
            let mut fut = Box::pin(limiter.acquire());
            assert_acquire_parks_on_first_poll(
                &mut fut,
                &format!("post-cancel reusable slot {idx}/8"),
            )
            .await;
            reuse_probes.push(fut);
        }
        assert!(
            matches!(
                limiter.acquire().await,
                Err(KzgVerifyAcquireError::Overloaded)
            ),
            "re-saturated 17th acquire must again fail with Overloaded"
        );
        drop(reuse_probes);

        // Release fence and drive the 8 surviving parked futures concurrently so no head-of-line
        // permit blocking occurs.
        drop(fence_guard);
        let mut join_set = JoinSet::new();
        for fut in parked {
            join_set.spawn(async move {
                let permit = fut.await?;
                drop(permit);
                Ok::<(), KzgVerifyAcquireError>(())
            });
        }
        tokio::time::timeout(Duration::from_millis(500), async {
            let mut done = 0usize;
            while let Some(res) = join_set.join_next().await {
                res.expect("surviving waiter join")
                    .expect("surviving waiter acquire");
                done += 1;
            }
            assert_eq!(done, 8);
        })
        .await
        .expect("all 8 surviving waiters must complete promptly after fence drop");
    }

    // 2. Concurrent burst arrival: 128 tasks racing `run_blocking` against verified
    //    overlapping `newPayload` fence pulses — every task MUST terminate cleanly as either
    //    `Ok` or `Err(KzgVerifyRunError::Acquire(KzgVerifyAcquireError::Overloaded))` with
    //    zero deadlock!
    {
        let completed = Arc::new(AtomicUsize::new(0));
        let overloaded = Arc::new(AtomicUsize::new(0));
        let pulses_fired = Arc::new(AtomicUsize::new(0));
        let pulses_bg = Arc::clone(&pulses_fired);

        let (pulse_armed_tx, pulse_armed_rx) = oneshot::channel();
        let (stop_pulses_tx, mut stop_pulses_rx) = oneshot::channel::<()>();
        let pulse_task = tokio::spawn(async move {
            // Fire an initial held pulse so wave 0 genuinely encounters an active fence.
            {
                let _g = enter_new_payload_kzg_fence();
                pulses_bg.fetch_add(1, Ordering::Relaxed);
                let _ = pulse_armed_tx.send(());
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
            let mut ticker = tokio::time::interval(Duration::from_millis(8));
            loop {
                tokio::select! {
                    _ = &mut stop_pulses_rx => break,
                    _ = ticker.tick() => {
                        let _g = enter_new_payload_kzg_fence();
                        pulses_bg.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(4)).await;
                    }
                }
            }
        });
        pulse_armed_rx.await.expect("initial pulse armed");

        let mut handles = Vec::with_capacity(128);
        for task_id in 0..128usize {
            let completed = Arc::clone(&completed);
            let overloaded = Arc::clone(&overloaded);
            handles.push(tokio::spawn(async move {
                if task_id >= 32 {
                    tokio::time::sleep(Duration::from_millis((task_id / 32) as u64 * 6)).await;
                }
                match limiter
                    .run_blocking(move || {
                        std::thread::sleep(Duration::from_millis(2));
                        task_id.wrapping_mul(31)
                    })
                    .await
                {
                    Ok(val) => {
                        assert_eq!(val, task_id.wrapping_mul(31));
                        completed.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(KzgVerifyRunError::Acquire(KzgVerifyAcquireError::Overloaded)) => {
                        overloaded.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(other) => {
                        panic!("unexpected KzgVerifyRunError during burst: {other}");
                    }
                }
            }));
        }

        tokio::time::timeout(Duration::from_secs(10), async {
            for handle in handles {
                handle.await.expect("burst task must not panic");
            }
        })
        .await
        .expect("128-task concurrent KZG burst must finish without deadlock");

        let _ = stop_pulses_tx.send(());
        pulse_task.await.expect("pulse task joined");

        let ok_count = completed.load(Ordering::Relaxed);
        let shed_count = overloaded.load(Ordering::Relaxed);
        let pulse_count = pulses_fired.load(Ordering::Relaxed);
        assert_eq!(ok_count + shed_count, 128);
        assert!(
            ok_count >= 16,
            "expected >= 16 completed KZG jobs, got {ok_count}"
        );
        assert!(
            shed_count >= 1,
            "expected >= 1 Overloaded backpressure rejection under 128-way burst, got 0"
        );
        assert!(
            pulse_count >= 2,
            "expected >= 2 overlapping newPayload fence pulses during burst, got {pulse_count}"
        );
    }

    // 3. Post-burst zero-leak accounting proof:
    //    (a) Verify ALL `16` `queued` slots are free (zero-race pinned polling + 17th Overloaded).
    //    (b) Verify ALL `expected_active` CPU slots are free (acquire `expected_active` permits
    //        simultaneously with zero fence held, verify `(expected_active + 1)`-th parks on
    //        `active.acquire_owned()` until one is dropped, then resolves immediately!).
    {
        // (a) Full 16-slot queued-capacity verification.
        let fence_guard = enter_new_payload_kzg_fence();
        let mut parked = Vec::with_capacity(EXPECTED_MAX_PENDING);
        for idx in 0..EXPECTED_MAX_PENDING {
            let mut fut = Box::pin(limiter.acquire());
            assert_acquire_parks_on_first_poll(
                &mut fut,
                &format!("post-burst queued slot {idx}/{EXPECTED_MAX_PENDING}"),
            )
            .await;
            parked.push(fut);
        }
        assert!(
            matches!(
                limiter.acquire().await,
                Err(KzgVerifyAcquireError::Overloaded)
            ),
            "17th post-burst acquire must return Overloaded"
        );
        drop(parked);
        drop(fence_guard);

        // (b) Full `active_permits` CPU-slot verification (proves ZERO active-permit leaks!).
        let expected_active = expected_singleton_active_permits();
        let mut held_active = Vec::with_capacity(expected_active);
        for idx in 0..expected_active {
            let permit = tokio::time::timeout(Duration::from_millis(50), limiter.acquire())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "active permit {idx}/{expected_active} unavailable post-burst (active permit leaked!)"
                    )
                })
                .expect("post-burst active permit");
            held_active.push(permit);
        }
        // `(expected_active + 1)`-th acquire must park on `active.acquire_owned()`.
        let mut extra = Box::pin(limiter.acquire());
        assert_acquire_parks_on_first_poll(
            &mut extra,
            "acquire beyond active_permits must park on active semaphore",
        )
        .await;
        // Releasing one held active permit must immediately wake `extra`.
        drop(held_active.pop());
        let extra_permit = tokio::time::timeout(Duration::from_millis(50), extra)
            .await
            .expect("extra acquire must resume immediately when one active permit drops")
            .expect("extra permit");
        drop(extra_permit);
        drop(held_active);

        let probe = tokio::time::timeout(
            Duration::from_millis(200),
            limiter.run_blocking(|| 0x51a7_u64),
        )
        .await
        .expect("post-burst run_blocking must succeed promptly")
        .expect("post-burst run_blocking result");
        assert_eq!(probe, 0x51a7_u64);
    }
}

/// Read-recording `StorageBackend` wrapper over `InMemoryBackend` used to prove that
/// localhost RLPx header requests genuinely hit the exact target and missing-bridge-ancestor
/// lookups in `HEADERS` (non-vacuous proof that `validate_and_append_pivot_headers` reached
/// `PivotAppendOutcome::InconclusiveAncestry` at `snap_sync.rs:626 -> 655`).
#[derive(Debug)]
struct HeaderLookupProbeBackend {
    inner: Arc<InMemoryBackend>,
    header_lookups: Arc<StdMutex<HashSet<Vec<u8>>>>,
}

impl HeaderLookupProbeBackend {
    fn new() -> Result<Arc<Self>, StoreError> {
        Ok(Arc::new(Self {
            inner: Arc::new(InMemoryBackend::open()?),
            header_lookups: Arc::new(StdMutex::new(HashSet::new())),
        }))
    }

    fn saw_header_lookup(&self, hash: H256) -> bool {
        let Ok(guard) = self.header_lookups.lock() else {
            return false;
        };
        let raw = hash.as_bytes();
        guard
            .iter()
            .any(|k| k.as_slice() == raw || (k.len() == 33 && k[0] == 0xa0 && &k[1..] == raw))
    }
}

struct HeaderProbeReadView {
    inner: Arc<dyn StorageReadView>,
    header_lookups: Arc<StdMutex<HashSet<Vec<u8>>>>,
}

impl StorageReadView for HeaderProbeReadView {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if table == HEADERS
            && let Ok(mut guard) = self.header_lookups.lock()
        {
            guard.insert(key.to_vec());
        }
        self.inner.get(table, key)
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        self.inner.prefix_iterator(table, prefix)
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.first_key(table)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.last_key(table)
    }
}

struct HeaderProbeLockedView {
    inner: Box<dyn StorageLockedView>,
    table_name: &'static str,
    header_lookups: Arc<StdMutex<HashSet<Vec<u8>>>>,
}

impl StorageLockedView for HeaderProbeLockedView {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if self.table_name == HEADERS
            && let Ok(mut guard) = self.header_lookups.lock()
        {
            guard.insert(key.to_vec());
        }
        self.inner.get(key)
    }
}

impl StorageBackend for HeaderLookupProbeBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        self.inner.clear_table(table)
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(Arc::new(HeaderProbeReadView {
            inner: self.inner.begin_read()?,
            header_lookups: Arc::clone(&self.header_lookups),
        }))
    }

    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(Arc::new(HeaderProbeReadView {
            inner: self.inner.begin_snapshot_read()?,
            header_lookups: Arc::clone(&self.header_lookups),
        }))
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        self.inner.begin_write()
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError> {
        Ok(Box::new(HeaderProbeLockedView {
            inner: self.inner.begin_locked(table_name)?,
            table_name,
            header_lookups: Arc::clone(&self.header_lookups),
        }))
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        self.inner.create_checkpoint(path)
    }

    fn flush(&self) -> Result<(), StoreError> {
        self.inner.flush()
    }
}

fn make_localhost_p2p_context(key_byte: u8, port: u16, store: Store, name: &str) -> P2PContext {
    let signer = SecretKey::from_byte_array(&[key_byte; 32]).expect("deterministic signer");
    let node = Node::new(
        Ipv4Addr::LOCALHOST.into(),
        port,
        port,
        public_key_from_signing_key(&signer),
    );
    let table = PeerTableServer::spawn(node.node_id(), 16, store.clone());
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    P2PContext::new(
        node.clone(),
        NetworkConfig::from_node(&node),
        TaskTracker::new(),
        signer,
        table,
        store,
        blockchain,
        name.to_string(),
        None,
        1000,
        100.0,
    )
    .expect("P2PContext::new")
}

async fn serve_localhost_rlpx(context: P2PContext, listener: tokio::net::TcpListener) {
    let admission = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let Ok((stream, peer_addr)) = listener.accept().await else {
            break;
        };
        let Ok(permit) = admission.clone().try_acquire_owned() else {
            continue;
        };
        let _ = PeerConnection::spawn_as_receiver(context.clone(), peer_addr, stream, permit);
    }
}

/// Deterministic Snap Sync Phase 4 pivot-update & `InconclusiveAncestry` retention test:
/// 1. Live localhost RLPx peer pivot advance via production `update_pivot`, verifying
///    contiguous header persistence, `HeaderDownloadCheckpoint` update, diagnostics tracking,
///    and cold `SnapBlockSyncState::resume_from_checkpoint()` reconstruction.
/// 2. Fault Injection A (unavailable FCU target `0xee..ee`): proves the real localhost peer
///    lookup executed (`peer_score` decremented by `record_failure`) and hit retry backoff
///    without modifying `HeaderDownloadCheckpoint`, `block_hashes`, diagnostics, or canonical
///    head (`0`).
/// 3. Fault Injection B (genuine `PivotAppendOutcome::InconclusiveAncestry` at
///    `snap_sync.rs:626 -> 655 -> 7583`): provider serves a complete 31-header contiguous Fork B
///    chain (`3..=33`) whose `B3.parent_hash = H2_b != H2_a` is absent; proves via
///    `HeaderLookupProbeBackend` that `fetch_pivot_update_candidate` succeeded (`B33` and `B8`
///    served), `validate_and_append_pivot_headers` entered the backward bridge walk and queried
///    missing `H2_b` over RLPx, returned `InconclusiveAncestry` WITHOUT penalizing `peer_score`,
///    and preserved `HeaderDownloadCheckpoint`, `block_hashes`, diagnostics, and canonical head.
/// 4. Dangling `HeaderDownloadCheckpoint` recovery proving fail-safe fallback to canonical head.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snap_phase4_pivot_update_fault_injection_and_inconclusive_retention() {
    let mut genesis = build_test_genesis("fixtures/genesis/execution-api.json", &[]);
    genesis.alloc.clear();
    let genesis_hash = genesis.get_block().hash();

    let total_blocks = PIVOT_DISTANCE + 8;
    let now = current_unix_time();
    // 48h old guarantees initial pivot is stale under default SNAP_LIMIT / SECONDS_PER_BLOCK.
    let stale_ts = now.saturating_sub(48 * 3600);

    // Build Fork A (`1..=total_blocks`) on healthy provider.
    let mut provider = Store::new("", EngineType::InMemory).expect("provider store");
    provider
        .add_initial_state(genesis.clone())
        .await
        .expect("provider genesis");

    let mut parent = genesis_hash;
    let mut fork_a_headers = Vec::with_capacity(total_blocks as usize);
    let mut fork_a_canonical = Vec::with_capacity(total_blocks as usize);
    for num in 1..=total_blocks {
        let mut blk = genesis.get_block();
        blk.header.parent_hash = parent;
        blk.header.number = num;
        blk.header.timestamp = if num <= 2 { stale_ts } else { now };
        blk.header.hash = Default::default();
        let h = blk.hash();
        provider.add_block(blk.clone()).await.expect("add block");
        fork_a_headers.push(blk.header);
        fork_a_canonical.push((num, h));
        parent = h;
    }
    let fork_a_head = parent;
    provider
        .forkchoice_update(fork_a_canonical, total_blocks, fork_a_head, None, None)
        .await
        .expect("provider fcu");

    // 1. Live localhost RLPx peer pivot advance from stale block 1 -> fresh pivot.
    let mut client_store = Store::new("", EngineType::InMemory).expect("client store");
    client_store
        .add_initial_state(genesis.clone())
        .await
        .expect("client genesis");
    let mut sync_state = SnapBlockSyncState::new(client_store.clone());
    sync_state
        .process_incoming_headers(std::iter::once(fork_a_headers[0].clone()))
        .await
        .expect("seed initial stale pivot header");
    assert_eq!(
        client_store
            .get_header_download_checkpoint()
            .await
            .expect("checkpoint"),
        Some(fork_a_headers[0].hash())
    );

    let server_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind provider listener");
    let server_port = server_listener.local_addr().expect("server addr").port();
    let server_ctx =
        make_localhost_p2p_context(41, server_port, provider.clone(), "ethrex/p1g2-snap-server");
    server_ctx.blockchain.set_synced();
    let server_node = server_ctx.local_node.clone();
    let server_peer_id = server_node.node_id();
    let server_handle = tokio::spawn(serve_localhost_rlpx(server_ctx, server_listener));

    let client_ctx =
        make_localhost_p2p_context(42, 0, client_store.clone(), "ethrex/p1g2-snap-client");
    let initiator = RLPxInitiator::spawn(client_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator.initiate(server_node).expect("dial provider");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client_ctx.table.peer_count().await.expect("peer_count") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect localhost peer");

    let mut peers = PeerHandler::new(client_ctx.table.clone(), initiator);
    *peers.latest_fcu_head.lock().await = fork_a_head;
    let diagnostics = Arc::new(RwLock::new(SyncDiagnostics::default()));

    let updated = tokio::time::timeout(
        Duration::from_secs(10),
        update_pivot(
            fork_a_headers[0].number,
            fork_a_headers[0].timestamp,
            &mut peers,
            &mut sync_state,
            &diagnostics,
        ),
    )
    .await
    .expect("update_pivot must complete promptly with healthy peer")
    .expect("update_pivot must succeed");

    assert_eq!(updated.number, total_blocks - PIVOT_DISTANCE);
    assert_eq!(
        sync_state.block_hashes.last().copied(),
        Some(updated.hash())
    );
    assert_eq!(
        client_store
            .get_header_download_checkpoint()
            .await
            .expect("checkpoint after update"),
        Some(updated.hash())
    );
    assert_eq!(
        diagnostics.read().await.pivot_block_number,
        Some(updated.number)
    );
    assert_eq!(diagnostics.read().await.recent_pivot_changes.len(), 1);
    assert_eq!(
        client_store
            .get_latest_block_number()
            .expect("canonical head unchanged"),
        0,
        "pivot header refresh must not prematurely advance canonical head before state sync"
    );

    // Cold `SnapBlockSyncState::resume_from_checkpoint()` must reconstruct the full contiguous
    // header chain `1..=updated.number`.
    let mut cold_resumed = SnapBlockSyncState::new(client_store.clone());
    let resumed_head = cold_resumed
        .resume_from_checkpoint()
        .await
        .expect("resume_from_checkpoint");
    assert_eq!(resumed_head, updated.hash());
    assert_eq!(cold_resumed.block_hashes.len(), updated.number as usize);
    assert_eq!(cold_resumed.block_hashes, sync_state.block_hashes);

    // 2. Fault Injection A — Unavailable / unpropagated FCU target (`0xee..ee`):
    //    `get_block_header_behind(0xee..ee)` hits the real localhost peer, receives `Ok(None)`,
    //    decrements `peer_score` via `record_failure`, and enters retry backoff. Assert bounded
    //    timeout (`Err`), strictly decreased peer score (proving network round-trip executed!),
    //    and 100% unchanged checkpoint, `block_hashes`, diagnostics, and canonical head.
    let score_before_unavailable = client_ctx
        .table
        .get_score(server_peer_id)
        .await
        .expect("score before unavailable");
    let pre_fault_hashes = sync_state.block_hashes.clone();
    *peers.latest_fcu_head.lock().await = H256::repeat_byte(0xee);
    let unavailable_res = tokio::time::timeout(
        Duration::from_millis(600),
        update_pivot(
            updated.number,
            stale_ts,
            &mut peers,
            &mut sync_state,
            &diagnostics,
        ),
    )
    .await;
    assert!(
        unavailable_res.is_err(),
        "unavailable FCU target must remain in retry backoff rather than succeeding or failing fatally: {unavailable_res:?}"
    );
    let score_after_unavailable = client_ctx
        .table
        .get_score(server_peer_id)
        .await
        .expect("score after unavailable");
    assert!(
        score_after_unavailable < score_before_unavailable,
        "unavailable FCU lookup must actually reach peer and record_failure (before={score_before_unavailable}, after={score_after_unavailable})"
    );
    assert_eq!(
        client_store
            .get_header_download_checkpoint()
            .await
            .expect("checkpoint retained after unavailable target"),
        Some(updated.hash())
    );
    assert_eq!(sync_state.block_hashes, pre_fault_hashes);
    assert_eq!(
        diagnostics.read().await.pivot_block_number,
        Some(updated.number)
    );
    assert_eq!(diagnostics.read().await.recent_pivot_changes.len(), 1);
    assert_eq!(
        client_store
            .get_latest_block_number()
            .expect("canonical head after unavailable"),
        0
    );

    server_handle.abort();

    // 3. Fault Injection B — Genuine `PivotAppendOutcome::InconclusiveAncestry`
    //    (`snap_sync.rs:626 -> 655 -> 7583`):
    //    Construct Fork B blocks `3..=total_blocks` (31 contiguous headers >= 26!) where
    //    `B3.parent_hash = missing_b2_hash != fork_a_headers[1].hash()`, and `missing_b2_hash`
    //    is ABSENT from both provider and client. `client2_store` is seeded with Fork A
    //    `[H1_a, H2_a]` (`block_number = 2`).
    //    - `fetch_pivot_update_candidate` fetches `B33..=B8` (26 contiguous headers) -> pivot `B8`
    //      AND fetches forward range `B3..=B8` (6 contiguous headers) -> SUCCEEDS!
    //    - `commit_pivot_update` -> `validate_and_append_pivot_headers` checks `B3.parent_hash`
    //      against `H2_a` (mismatch!), enters backward bridge walk, queries `missing_b2_hash`
    //      over RLPx (observed by `probe_backend`!), gets `None`, returns `InconclusiveAncestry`
    //      WITHOUT penalizing `peer_score`!
    let missing_b2_hash = H256::repeat_byte(0xb2);
    assert_ne!(missing_b2_hash, fork_a_headers[1].hash());

    let probe_backend = HeaderLookupProbeBackend::new().expect("probe backend");
    let mut gapped_provider =
        Store::from_backend_for_test(probe_backend.clone(), "").expect("gapped store");
    gapped_provider
        .add_initial_state(genesis.clone())
        .await
        .expect("gapped genesis");

    let mut b_parent = missing_b2_hash;
    let mut fork_b_headers = Vec::with_capacity((total_blocks - 2) as usize);
    let mut fork_b_canonical = Vec::with_capacity((total_blocks - 2) as usize);
    for num in 3..=total_blocks {
        let mut blk = genesis.get_block();
        blk.header.parent_hash = b_parent;
        blk.header.number = num;
        blk.header.timestamp = now;
        blk.header.extra_data = bytes::Bytes::from_static(b"fork-b-unbridged");
        blk.header.hash = Default::default();
        let h = blk.hash();
        gapped_provider
            .add_block(blk.clone())
            .await
            .expect("add fork b block");
        fork_b_headers.push(blk.header);
        fork_b_canonical.push((num, h));
        b_parent = h;
    }
    let fork_b_head = b_parent;
    let fork_b_pivot = fork_b_headers[(total_blocks - PIVOT_DISTANCE - 3) as usize].clone();
    assert_eq!(fork_b_pivot.number, total_blocks - PIVOT_DISTANCE);
    gapped_provider
        .forkchoice_update(fork_b_canonical, total_blocks, fork_b_head, None, None)
        .await
        .expect("gapped provider fcu");

    let mut client2_store = Store::new("", EngineType::InMemory).expect("client2 store");
    client2_store
        .add_initial_state(genesis)
        .await
        .expect("client2 genesis");
    let mut sync_state2 = SnapBlockSyncState::new(client2_store.clone());
    sync_state2
        .process_incoming_headers(fork_a_headers[0..2].iter().cloned())
        .await
        .expect("seed client2 fork A checkpoint [H1_a, H2_a]");
    let initial_c2_hashes = sync_state2.block_hashes.clone();
    assert_eq!(initial_c2_hashes.len(), 2);

    let bad_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind gapped listener");
    let bad_port = bad_listener.local_addr().expect("bad addr").port();
    let bad_server_ctx =
        make_localhost_p2p_context(43, bad_port, gapped_provider, "ethrex/p1g2-gapped-server");
    bad_server_ctx.blockchain.set_synced();
    let bad_server_node = bad_server_ctx.local_node.clone();
    let bad_peer_id = bad_server_node.node_id();
    let bad_server_handle = tokio::spawn(serve_localhost_rlpx(bad_server_ctx, bad_listener));

    let client2_ctx =
        make_localhost_p2p_context(44, 0, client2_store.clone(), "ethrex/p1g2-gapped-client");
    let initiator2 = RLPxInitiator::spawn(client2_ctx.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    initiator2.initiate(bad_server_node).expect("dial gapped");
    tokio::time::timeout(Duration::from_secs(10), async {
        while client2_ctx.table.peer_count().await.expect("peer_count2") < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connect gapped peer");

    let score_before_bridge = client2_ctx
        .table
        .get_score(bad_peer_id)
        .await
        .expect("bad peer initial score");
    let mut peers2 = PeerHandler::new(client2_ctx.table.clone(), initiator2);
    *peers2.latest_fcu_head.lock().await = fork_b_head;
    let diag2 = Arc::new(RwLock::new(SyncDiagnostics::default()));

    let gapped_res = tokio::time::timeout(
        Duration::from_millis(600),
        update_pivot(
            fork_a_headers[1].number,
            fork_a_headers[1].timestamp,
            &mut peers2,
            &mut sync_state2,
            &diag2,
        ),
    )
    .await;
    assert!(
        gapped_res.is_err(),
        "InconclusiveAncestry bridge failure must enter peer-rotation backoff rather than succeeding or failing fatally: {gapped_res:?}"
    );
    // Non-vacuous proof that `fetch_pivot_update_candidate` SUCCEEDED AND
    // `validate_and_append_pivot_headers` reached `snap_sync.rs:626 -> 655`:
    assert!(
        probe_backend.saw_header_lookup(fork_b_head),
        "provider must have served candidate lookup starting at fork_b_head"
    );
    assert!(
        probe_backend.saw_header_lookup(fork_b_pivot.hash()),
        "provider must have served forward range reaching fork_b_pivot"
    );
    assert!(
        probe_backend.saw_header_lookup(missing_b2_hash),
        "validate_and_append_pivot_headers MUST have entered the backward bridge walk and queried missing_b2_hash over RLPx!"
    );
    // `commit_pivot_update` on `PivotAppendOutcome::InconclusiveAncestry` MUST NOT penalize the peer!
    let score_after_bridge = client2_ctx
        .table
        .get_score(bad_peer_id)
        .await
        .expect("bad peer score after inconclusive bridge");
    assert_eq!(
        score_after_bridge, score_before_bridge,
        "InconclusiveAncestry must NOT penalize pivot peer score (before={score_before_bridge}, after={score_after_bridge})"
    );
    // Valid checkpoint, `block_hashes`, diagnostics, and canonical head MUST remain intact!
    assert_eq!(
        client2_store
            .get_header_download_checkpoint()
            .await
            .expect("client2 checkpoint retained"),
        Some(fork_a_headers[1].hash()),
        "InconclusiveAncestry must preserve existing valid HeaderDownloadCheckpoint"
    );
    assert_eq!(
        sync_state2.block_hashes, initial_c2_hashes,
        "InconclusiveAncestry must leave sync_state2.block_hashes unmodified"
    );
    assert!(diag2.read().await.pivot_block_number.is_none());
    assert!(diag2.read().await.recent_pivot_changes.is_empty());
    assert_eq!(
        client2_store
            .get_latest_block_number()
            .expect("client2 canonical head"),
        0
    );

    bad_server_handle.abort();

    // 4. Dangling `HeaderDownloadCheckpoint` fault injection:
    //    Pointing the persisted checkpoint to a nonexistent header hash must safely fall back
    //    to canonical head (`genesis_hash`) with zero panic or corrupt `block_hashes`.
    client2_store
        .set_header_download_checkpoint(H256::repeat_byte(0xdd))
        .await
        .expect("write dangling checkpoint");
    let mut dangling_resume = SnapBlockSyncState::new(client2_store);
    let fallback_head = dangling_resume
        .resume_from_checkpoint()
        .await
        .expect("dangling checkpoint must fall back cleanly");
    assert_eq!(fallback_head, genesis_hash);
    assert!(dangling_resume.block_hashes.is_empty());
}
