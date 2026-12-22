use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ethrex_common::{
    H256,
    types::{AccessList, FrameTransaction, P2PTransaction, Transaction},
};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

/// Maximum total queued + active regular transaction admission batches node-wide
/// (unsolicited `Transactions` + requested `PooledTransactions{,72}`).
pub const MAX_PENDING_ADMISSION_BATCHES: usize = 64;

/// Maximum queued + active unsolicited (`Message::Transactions`) batches node-wide,
/// reserving the remaining `MAX_PENDING_ADMISSION_BATCHES - MAX_DETACHED_ADMISSION_BATCHES`
/// (16) slots for requested `PooledTransactions{,72}` responses.
pub const MAX_DETACHED_ADMISSION_BATCHES: usize = 48;

/// Maximum total estimated bytes across all queued + active regular tx admission batches.
pub const MAX_PENDING_ADMISSION_BYTES: usize = 16 * 1024 * 1024;

/// Maximum estimated bytes across unsolicited (`Message::Transactions`) batches, reserving
/// 4 MiB of queue headroom for requested `PooledTransactions{,72}` responses.
pub const MAX_DETACHED_ADMISSION_BYTES: usize = 12 * 1024 * 1024;

/// Maximum unsolicited (`Message::Transactions`) batches a single peer may have queued or
/// active at once, preventing one noisy peer from starving the remaining peers.
pub const MAX_DETACHED_BATCHES_PER_PEER: usize = 2;

/// Maximum estimated unsolicited (`Message::Transactions`) bytes a single peer may hold in
/// the admission queue at once, preventing one peer from monopolizing the shared byte budget.
pub const MAX_DETACHED_BYTES_PER_PEER: usize = 512 * 1024;

/// Maximum transactions processed per FIFO active-permit acquisition inside a single
/// blocking quantum. Large batches release and re-acquire the active semaphore between
/// quanta so one peer's large message cannot monopolize CPU ahead of other waiting peers.
pub const MAX_TXS_PER_ADMISSION_QUANTUM: usize = 64;

/// Errors returned when reserving or executing a regular P2P transaction admission batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxAdmissionError {
    /// Queue count, queue bytes, or per-peer fairness budget is saturated.
    Overloaded,
    /// The limiter was closed for shutdown or the caller's cancellation token fired.
    Cancelled,
    /// The blocking admission worker panicked.
    TaskPanic(String),
}

const BASE_TX_OVERHEAD: usize = 256;

#[inline]
fn access_list_bytes(access_list: &AccessList) -> usize {
    access_list.iter().fold(0usize, |acc, (_, keys)| {
        acc.saturating_add(24usize.saturating_add(keys.len().saturating_mul(32)))
    })
}

#[inline]
fn frame_tx_extra_bytes(frame_tx: &FrameTransaction) -> usize {
    // A devnet frame transaction has no outer signature list: signatures and
    // PROOF-frame witnesses travel inside frame data.
    let frames_bytes = frame_tx.frames.iter().fold(0usize, |acc, f| {
        acc.saturating_add(64usize.saturating_add(f.data.len()))
    });
    // The reserved `nonce_keys` decode at any length, a byte on the wire becoming a
    // 32-byte key, and the payload hash merkleizes each. Static validation refuses the
    // transaction only at its admission, which this estimate is charged for.
    frames_bytes.saturating_add(frame_tx.nonce_keys.len().saturating_mul(32))
}

/// Fast, non-allocating estimate of a transaction's wire/memory footprint for admission
/// queue byte-budgeting (avoids allocating RLP encode buffers on the Tokio worker thread).
pub fn estimated_tx_bytes(tx: &Transaction) -> usize {
    let payload_bytes = tx.data().len();
    let access_list_bytes = access_list_bytes(tx.access_list());
    let auth_list_bytes = tx
        .authorization_list()
        .map(|list| list.len().saturating_mul(128))
        .unwrap_or(0);
    let blob_hashes_bytes = match tx {
        Transaction::EIP4844Transaction(t) => t.blob_versioned_hashes.len(),
        Transaction::FrameTransaction(t) => t.blob_versioned_hashes.len(),
        _ => 0,
    }
    .saturating_mul(32);
    let extra_bytes = match tx {
        Transaction::FrameTransaction(frame_tx) => frame_tx_extra_bytes(frame_tx),
        _ => 0,
    };
    BASE_TX_OVERHEAD
        .saturating_add(payload_bytes)
        .saturating_add(access_list_bytes)
        .saturating_add(auth_list_bytes)
        .saturating_add(blob_hashes_bytes)
        .saturating_add(extra_bytes)
}

/// Fast, non-allocating estimate of a `P2PTransaction`'s non-sidecar memory footprint for
/// upfront byte accounting on pooled responses.
pub fn estimated_p2p_tx_bytes(tx: &P2PTransaction) -> usize {
    match tx {
        P2PTransaction::LegacyTransaction(t) => BASE_TX_OVERHEAD.saturating_add(t.data.len()),
        P2PTransaction::EIP2930Transaction(t) => BASE_TX_OVERHEAD
            .saturating_add(t.data.len())
            .saturating_add(access_list_bytes(&t.access_list)),
        P2PTransaction::EIP1559Transaction(t) => BASE_TX_OVERHEAD
            .saturating_add(t.data.len())
            .saturating_add(access_list_bytes(&t.access_list)),
        P2PTransaction::EIP7702Transaction(t) => BASE_TX_OVERHEAD
            .saturating_add(t.data.len())
            .saturating_add(access_list_bytes(&t.access_list))
            .saturating_add(t.authorization_list.len().saturating_mul(128)),
        P2PTransaction::FeeTokenTransaction(t) => BASE_TX_OVERHEAD
            .saturating_add(t.data.len())
            .saturating_add(access_list_bytes(&t.access_list)),
        P2PTransaction::FrameTransaction(t) => BASE_TX_OVERHEAD
            .saturating_add(t.blob_versioned_hashes.len().saturating_mul(32))
            .saturating_add(frame_tx_extra_bytes(t)),
        P2PTransaction::EIP4844TransactionWithBlobs(w) => BASE_TX_OVERHEAD
            .saturating_add(w.tx.data.len())
            .saturating_add(access_list_bytes(&w.tx.access_list))
            .saturating_add(w.tx.blob_versioned_hashes.len().saturating_mul(32)),
        P2PTransaction::FrameTransactionWithBlobs(w) => BASE_TX_OVERHEAD
            .saturating_add(w.tx.blob_versioned_hashes.len().saturating_mul(32))
            .saturating_add(frame_tx_extra_bytes(&w.tx)),
    }
}

/// Estimates the combined queue byte weight of a slice of transactions without allocating.
pub fn estimated_batch_bytes(txs: &[Transaction]) -> usize {
    txs.iter()
        .fold(0usize, |acc, tx| acc.saturating_add(estimated_tx_bytes(tx)))
}

/// Configuration for [`TxAdmissionLimiter`].
#[derive(Debug, Clone, Copy)]
pub struct TxAdmissionConfig {
    pub active_permits: usize,
    pub max_pending_batches: usize,
    pub max_detached_batches: usize,
    pub max_pending_bytes: usize,
    pub max_detached_bytes: usize,
    pub max_detached_batches_per_peer: usize,
    pub max_detached_bytes_per_peer: usize,
}

impl TxAdmissionConfig {
    pub fn for_cpus(fast_cpus: usize) -> Self {
        Self {
            active_permits: tx_admission_permits_for_cpus(fast_cpus),
            max_pending_batches: MAX_PENDING_ADMISSION_BATCHES,
            max_detached_batches: MAX_DETACHED_ADMISSION_BATCHES,
            max_pending_bytes: MAX_PENDING_ADMISSION_BYTES,
            max_detached_bytes: MAX_DETACHED_ADMISSION_BYTES,
            max_detached_batches_per_peer: MAX_DETACHED_BATCHES_PER_PEER,
            max_detached_bytes_per_peer: MAX_DETACHED_BYTES_PER_PEER,
        }
    }
}

/// Computes the node-wide active regular P2P tx admission concurrency cap from fast CPUs:
/// `(fast_cpus / 6).clamp(1, 2)` (`1` on 6-thread SIGMA, `2` on 16-thread UTILITY).
pub fn tx_admission_permits_for_cpus(fast_cpus: usize) -> usize {
    (fast_cpus / 6).clamp(1, 2)
}

#[derive(Debug, Default)]
struct PeerDetachedUsage {
    batches: usize,
    bytes: usize,
}

#[derive(Debug, Default)]
struct AdmissionState {
    closed: bool,
    active_jobs: usize,
    pending_batches: usize,
    pending_bytes: usize,
    detached_batches: usize,
    detached_bytes: usize,
    per_peer_detached: HashMap<H256, PeerDetachedUsage>,
}

/// Node-wide FIFO concurrency limiter, bounded pending queue, per-peer fairness gate, and
/// graceful-shutdown drainer for regular P2P transaction admission (`Message::Transactions`
/// and the regular branches of `PooledTransactions` / `PooledTransactions72`).
///
/// Kept completely independent from `ethrex_blockchain::kzg_verify_limiter()` so regular
/// admission jobs never hold capacity while waiting for C-KZG proof verification.
#[derive(Clone, Debug)]
pub struct TxAdmissionLimiter {
    config: TxAdmissionConfig,
    active_permits: Arc<Semaphore>,
    state: Arc<Mutex<AdmissionState>>,
    drained: Arc<Notify>,
    /// How many quanta acquired an active permit, so tests can see how a batch was split.
    #[cfg(test)]
    quanta_run: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Debug)]
struct ReservationGuard {
    state: Arc<Mutex<AdmissionState>>,
    detached_peer: Option<H256>,
    bytes: usize,
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending_batches = state.pending_batches.saturating_sub(1);
        state.pending_bytes = state.pending_bytes.saturating_sub(self.bytes);
        if let Some(peer_id) = self.detached_peer {
            state.detached_batches = state.detached_batches.saturating_sub(1);
            state.detached_bytes = state.detached_bytes.saturating_sub(self.bytes);
            let remove_entry = match state.per_peer_detached.get_mut(&peer_id) {
                Some(usage) => {
                    usage.batches = usage.batches.saturating_sub(1);
                    usage.bytes = usage.bytes.saturating_sub(self.bytes);
                    usage.batches == 0
                }
                None => false,
            };
            if remove_entry {
                state.per_peer_detached.remove(&peer_id);
            }
        }
    }
}

/// RAII reservation charging queue batches, bytes, and optional per-peer detached usage.
/// Automatically released once both the caller and any in-flight blocking quantum drop it
/// (normal completion, cancellation, early error, or panic).
#[derive(Debug)]
pub struct TxAdmissionReservation {
    guard: Arc<ReservationGuard>,
}

struct ActiveAdmissionJobGuard {
    state: Arc<Mutex<AdmissionState>>,
    drained: Arc<Notify>,
}

impl Drop for ActiveAdmissionJobGuard {
    fn drop(&mut self) {
        let became_zero = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active_jobs = state.active_jobs.saturating_sub(1);
            state.active_jobs == 0
        };
        if became_zero {
            self.drained.notify_waiters();
        }
    }
}

impl TxAdmissionLimiter {
    pub fn new(config: TxAdmissionConfig) -> Self {
        let active_permits = config.active_permits.clamp(1, Semaphore::MAX_PERMITS);
        Self {
            config: TxAdmissionConfig {
                active_permits,
                ..config
            },
            active_permits: Arc::new(Semaphore::new(active_permits)),
            state: Arc::new(Mutex::new(AdmissionState::default())),
            drained: Arc::new(Notify::new()),
            #[cfg(test)]
            quanta_run: Arc::default(),
        }
    }

    /// How many quanta have acquired an active permit.
    #[cfg(test)]
    pub(crate) fn quanta_run(&self) -> usize {
        self.quanta_run.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn for_cpus(fast_cpus: usize) -> Self {
        Self::new(TxAdmissionConfig::for_cpus(fast_cpus))
    }

    /// Atomically closes admission (serialized against job registration) and closes the
    /// active permit semaphore so queued waiters wake promptly.
    pub fn close(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
        }
        self.active_permits.close();
    }

    pub fn available_active_permits(&self) -> usize {
        self.active_permits.available_permits()
    }

    pub fn active_jobs(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_jobs
    }

    pub fn pending_batches(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_batches
    }

    pub fn pending_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_bytes
    }

    /// Waits until all admitted blocking admission jobs finish (including unwind on panic),
    /// bounded by `timeout`.
    pub async fn drain(&self, timeout: Duration) -> bool {
        let wait_zero = async {
            loop {
                let mut notified = std::pin::pin!(self.drained.notified());
                notified.as_mut().enable();
                if self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .active_jobs
                    == 0
                {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait_zero).await.is_ok()
    }

    /// Synchronously attempts to reserve queue capacity for an unsolicited detached batch from
    /// `peer_id`: a `Message::Transactions` one BEFORE spawning any async task, or a
    /// `PooledTransactions{,72}` response to no request BEFORE any of it is hashed.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn try_reserve_detached(
        &self,
        peer_id: H256,
        batch_bytes: usize,
    ) -> Result<TxAdmissionReservation, TxAdmissionError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(TxAdmissionError::Cancelled);
        }
        if state.pending_batches >= self.config.max_pending_batches
            || state.detached_batches >= self.config.max_detached_batches
        {
            return Err(TxAdmissionError::Overloaded);
        }
        let peer_usage = state.per_peer_detached.get(&peer_id);
        let peer_batches = peer_usage.map_or(0, |u| u.batches);
        let peer_bytes = peer_usage.map_or(0, |u| u.bytes);
        if peer_batches >= self.config.max_detached_batches_per_peer {
            return Err(TxAdmissionError::Overloaded);
        }
        // Enforce per-peer, global detached, and shared byte budgets even when the queue is
        // empty so a single oversized unsolicited batch can never consume the headroom
        // reserved for requested `PooledTransactions{,72}` responses.
        let bytes_fit_peer =
            peer_bytes.saturating_add(batch_bytes) <= self.config.max_detached_bytes_per_peer;
        let bytes_fit_global = state.detached_bytes.saturating_add(batch_bytes)
            <= self.config.max_detached_bytes
            && state.pending_bytes.saturating_add(batch_bytes) <= self.config.max_pending_bytes;
        if !bytes_fit_peer || !bytes_fit_global {
            return Err(TxAdmissionError::Overloaded);
        }

        state.pending_batches += 1;
        state.pending_bytes = state.pending_bytes.saturating_add(batch_bytes);
        state.detached_batches += 1;
        state.detached_bytes = state.detached_bytes.saturating_add(batch_bytes);
        let entry = state.per_peer_detached.entry(peer_id).or_default();
        entry.batches += 1;
        entry.bytes = entry.bytes.saturating_add(batch_bytes);

        Ok(TxAdmissionReservation {
            guard: Arc::new(ReservationGuard {
                state: Arc::clone(&self.state),
                detached_peer: Some(peer_id),
                bytes: batch_bytes,
            }),
        })
    }

    /// Synchronously attempts to reserve queue capacity for a requested
    /// `PooledTransactions{,72}` response, BEFORE any of it is hashed (see `reserve_answer`).
    /// Uses the full queue budget (including the headroom reserved away from unsolicited
    /// detached broadcasts).
    #[allow(clippy::arithmetic_side_effects)]
    pub fn try_reserve_pooled(
        &self,
        batch_bytes: usize,
    ) -> Result<TxAdmissionReservation, TxAdmissionError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(TxAdmissionError::Cancelled);
        }
        if state.pending_batches >= self.config.max_pending_batches {
            return Err(TxAdmissionError::Overloaded);
        }
        let bytes_fit =
            state.pending_bytes.saturating_add(batch_bytes) <= self.config.max_pending_bytes;
        if !bytes_fit {
            return Err(TxAdmissionError::Overloaded);
        }
        state.pending_batches += 1;
        state.pending_bytes = state.pending_bytes.saturating_add(batch_bytes);
        Ok(TxAdmissionReservation {
            guard: Arc::new(ReservationGuard {
                state: Arc::clone(&self.state),
                detached_peer: None,
                bytes: batch_bytes,
            }),
        })
    }

    /// Runs a single bounded blocking quantum while the caller holds a [`TxAdmissionReservation`].
    ///
    /// Acquires one FIFO active permit (unless `cancel` fires or the limiter closes), moves
    /// the active permit, active-job shutdown guard, and a clone of the reservation guard into
    /// `spawn_blocking` via a recoverable job slot so they stay charged until `work` exits (or
    /// unwinds on panic) and are released immediately if Tokio fails to spawn a blocking worker.
    /// Once spawned, awaits worker exit so callers observe terminal progress and never race with
    /// an in-flight transaction admission.
    #[allow(clippy::arithmetic_side_effects)]
    pub async fn run_quantum<T, F>(
        &self,
        reservation: &TxAdmissionReservation,
        cancel: &CancellationToken,
        work: F,
    ) -> Result<T, TxAdmissionError>
    where
        T: Send + 'static,
        F: FnOnce(&CancellationToken) -> T + Send + 'static,
    {
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TxAdmissionError::Cancelled),
            acquired = Arc::clone(&self.active_permits).acquire_owned() => {
                acquired.map_err(|_| TxAdmissionError::Cancelled)?
            }
        };
        #[cfg(test)]
        self.quanta_run
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || cancel.is_cancelled() {
                return Err(TxAdmissionError::Cancelled);
            }
            state.active_jobs += 1;
        }
        let active_guard = ActiveAdmissionJobGuard {
            state: Arc::clone(&self.state),
            drained: Arc::clone(&self.drained),
        };
        let reservation_guard = Arc::clone(&reservation.guard);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        // Tuple field order is significant: local destructured bindings drop in reverse order
        // (work -> reservation_guard -> permit -> active_guard -> done_tx), so `done_rx` only
        // wakes after the worker has finished/unwound and released every resource.
        let job_slot = Arc::new(Mutex::new(Some((
            done_tx,
            active_guard,
            permit,
            reservation_guard,
            work,
        ))));
        let task_job = Arc::clone(&job_slot);
        let quantum_cancel = cancel.child_token();
        let cancel_for_blocking = quantum_cancel.clone();
        let handle = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tokio::task::spawn_blocking(move || {
                let Some((_done_tx, _active_guard, _permit, _reservation_guard, work)) =
                    task_job.lock().unwrap_or_else(|e| e.into_inner()).take()
                else {
                    return Err(TxAdmissionError::TaskPanic(
                        "blocking worker spawn failed".to_string(),
                    ));
                };
                if cancel_for_blocking.is_cancelled() {
                    return Err(TxAdmissionError::Cancelled);
                }
                Ok(work(&cancel_for_blocking))
            })
        })) {
            Ok(handle) => handle,
            Err(_) => {
                let unclaimed = job_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                if unclaimed.is_some() {
                    drop(unclaimed);
                } else {
                    // Tokio queued the task before unwinding on worker-thread spawn failure,
                    // and another blocking worker already claimed the slot. Cancel this
                    // quantum's child token and await worker exit so callers never race with
                    // in-flight admission or read non-terminal progress.
                    quantum_cancel.cancel();
                    let _ = done_rx.await;
                }
                return Err(TxAdmissionError::TaskPanic(
                    "failed to spawn blocking worker thread".to_string(),
                ));
            }
        };
        drop(done_rx);
        let result = handle
            .await
            .map_err(|e| TxAdmissionError::TaskPanic(e.to_string()))??;
        if cancel.is_cancelled() {
            return Err(TxAdmissionError::Cancelled);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[test]
    fn permits_for_cpus_match_sigma_and_utility() {
        assert_eq!(tx_admission_permits_for_cpus(1), 1);
        assert_eq!(tx_admission_permits_for_cpus(6), 1);
        assert_eq!(tx_admission_permits_for_cpus(11), 1);
        assert_eq!(tx_admission_permits_for_cpus(12), 2);
        assert_eq!(tx_admission_permits_for_cpus(16), 2);
        assert_eq!(tx_admission_permits_for_cpus(64), 2);
    }

    /// The byte estimate of a frame transaction counts its nonce keys, bare or in the pooled
    /// response that carries its blobs: a list of them that no valid transaction has weighs
    /// in the queue what it holds in memory.
    #[test]
    fn frame_transaction_nonce_keys_count_in_the_byte_estimate() {
        use ethrex_common::U256;
        use ethrex_common::types::WrappedFrameTransaction;
        let estimates = |keys: usize| {
            let tx = FrameTransaction {
                nonce_keys: vec![U256::MAX; keys],
                ..Default::default()
            };
            let wrapped = WrappedFrameTransaction {
                tx: tx.clone(),
                wrapper_version: None,
                blobs_bundle: Default::default(),
            };
            [
                estimated_tx_bytes(&Transaction::FrameTransaction(tx.clone())),
                estimated_p2p_tx_bytes(&P2PTransaction::FrameTransaction(tx)),
                estimated_p2p_tx_bytes(&P2PTransaction::FrameTransactionWithBlobs(wrapped)),
            ]
        };
        let without = estimates(0);
        for keys in [1, 10_000] {
            assert_eq!(estimates(keys), without.map(|bytes| bytes + 32 * keys));
        }
    }

    #[test]
    fn per_peer_and_reserved_pooled_headroom_are_enforced() {
        let cfg = TxAdmissionConfig {
            active_permits: 1,
            max_pending_batches: 4,
            max_detached_batches: 3,
            max_pending_bytes: 2048,
            max_detached_bytes: 1536,
            max_detached_batches_per_peer: 2,
            max_detached_bytes_per_peer: 1024,
        };
        let limiter = TxAdmissionLimiter::new(cfg);
        let peer_a = H256::from_low_u64_be(1);
        let peer_b = H256::from_low_u64_be(2);

        // Peer A can reserve 2 batches up to 1024 bytes.
        let r1 = limiter.try_reserve_detached(peer_a, 512).expect("r1");
        let r2 = limiter.try_reserve_detached(peer_a, 512).expect("r2");
        assert_eq!(
            limiter.try_reserve_detached(peer_a, 64).unwrap_err(),
            TxAdmissionError::Overloaded
        );

        // Peer B can still reserve 1 detached batch (reaching max_detached_batches=3 / 1536B).
        let r3 = limiter.try_reserve_detached(peer_b, 512).expect("r3");
        let peer_c = H256::from_low_u64_be(3);
        assert_eq!(
            limiter.try_reserve_detached(peer_c, 64).unwrap_err(),
            TxAdmissionError::Overloaded
        );

        // Requested PooledTransactions still has reserved headroom (slot 4 / 512B remaining).
        let r4 = limiter
            .try_reserve_pooled(512)
            .expect("reserved pooled slot");
        assert_eq!(limiter.pending_batches(), 4);
        assert_eq!(limiter.pending_bytes(), 2048);

        drop((r1, r2, r3, r4));
        assert_eq!(limiter.pending_batches(), 0);
        assert_eq!(limiter.pending_bytes(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn active_concurrency_cap_and_panic_release_and_drain() {
        let limiter = TxAdmissionLimiter::new(TxAdmissionConfig {
            active_permits: 2,
            ..TxAdmissionConfig::for_cpus(16)
        });
        let cancel = CancellationToken::new();
        let active = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::new();
        for idx in 0..8usize {
            let limiter = limiter.clone();
            let cancel = cancel.clone();
            let active = Arc::clone(&active);
            let high_water = Arc::clone(&high_water);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let res = limiter.try_reserve_pooled(256).expect("reserve");
                limiter
                    .run_quantum(&res, &cancel, move |_| {
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        high_water.fetch_max(cur, Ordering::SeqCst);
                        if idx < 2 {
                            barrier.wait();
                        }
                        std::thread::sleep(Duration::from_millis(10));
                        active.fetch_sub(1, Ordering::SeqCst);
                        idx
                    })
                    .await
            }));
        }
        for (expected, h) in handles.into_iter().enumerate() {
            assert_eq!(h.await.expect("join").expect("ok"), expected);
        }
        assert_eq!(high_water.load(Ordering::SeqCst), 2);
        assert_eq!(limiter.available_active_permits(), 2);
        assert_eq!(limiter.pending_batches(), 0);
        assert_eq!(limiter.active_jobs(), 0);

        // Panic inside worker releases active permit, active_jobs, and reservation cleanly.
        let panic_res = limiter.try_reserve_pooled(128).expect("reserve");
        let err = limiter
            .run_quantum(&panic_res, &cancel, |_| -> () {
                panic!("simulated admission panic")
            })
            .await
            .expect_err("panic surfaces as TaskPanic");
        drop(panic_res);
        assert!(matches!(err, TxAdmissionError::TaskPanic(_)));
        assert_eq!(limiter.available_active_permits(), 2);
        assert_eq!(limiter.active_jobs(), 0);
        assert_eq!(limiter.pending_batches(), 0);

        // Shutdown close + drain waits for in-flight blocking work.
        let started = Arc::new(tokio::sync::Notify::new());
        let exited = Arc::new(AtomicBool::new(false));
        let s_clone = Arc::clone(&started);
        let e_clone = Arc::clone(&exited);
        let l_clone = limiter.clone();
        let c_clone = cancel.clone();
        let inflight = tokio::spawn(async move {
            let res = l_clone.try_reserve_pooled(128).expect("reserve");
            l_clone
                .run_quantum(&res, &c_clone, move |c| {
                    s_clone.notify_one();
                    while !c.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    e_clone.store(true, Ordering::SeqCst);
                })
                .await
        });
        started.notified().await;
        cancel.cancel();
        limiter.close();
        assert!(limiter.drain(Duration::from_secs(2)).await);
        assert!(exited.load(Ordering::SeqCst));
        assert!(matches!(
            inflight.await.expect("join"),
            Err(TxAdmissionError::Cancelled)
        ));
        assert_eq!(limiter.active_jobs(), 0);
        assert_eq!(limiter.pending_batches(), 0);
    }

    #[test]
    fn first_detached_batch_enforces_byte_limits_and_preserves_pooled_headroom() {
        let cfg = TxAdmissionConfig {
            active_permits: 1,
            max_pending_batches: 4,
            max_detached_batches: 3,
            max_pending_bytes: 2048,
            max_detached_bytes: 1536,
            max_detached_batches_per_peer: 2,
            max_detached_bytes_per_peer: 1024,
        };
        let limiter = TxAdmissionLimiter::new(cfg);
        let peer_a = H256::from_low_u64_be(1);

        // Even when the queue is completely empty, a single detached batch exceeding the
        // per-peer limit (1024B) or detached/shared limit (1536B / 2048B) must be rejected
        // so it cannot consume pooled-response headroom.
        assert_eq!(
            limiter.try_reserve_detached(peer_a, 1025).unwrap_err(),
            TxAdmissionError::Overloaded
        );
        assert_eq!(
            limiter.try_reserve_detached(peer_a, 2048).unwrap_err(),
            TxAdmissionError::Overloaded
        );
        assert_eq!(limiter.pending_batches(), 0);
        assert_eq!(limiter.pending_bytes(), 0);

        // Pooled reservation still succeeds on the full shared budget.
        let pooled = limiter.try_reserve_pooled(2048).expect("pooled fits");
        assert_eq!(limiter.pending_bytes(), 2048);
        drop(pooled);
    }

    #[test]
    fn frame_data_payloads_are_included_in_estimated_tx_bytes() {
        use ethrex_common::types::{Frame, FrameTransaction};

        // Signatures and proofs travel inside frame data (e.g. PROOF frames).
        let tx = Transaction::FrameTransaction(FrameTransaction {
            frames: vec![
                Frame {
                    data: bytes::Bytes::from(vec![0xaa; 64 * 1024]),
                    ..Default::default()
                },
                Frame {
                    data: bytes::Bytes::from(vec![0xbb; 128 * 1024]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let est = estimated_tx_bytes(&tx);
        assert!(
            est >= 192 * 1024,
            "frame data bytes must be accounted for (got {est})"
        );
    }

    /// Each reserved nonce key of a frame transaction is charged the 32 bytes it holds in
    /// memory, however few it took on the wire, in every form the transaction is
    /// delivered in, so a transaction of keys alone runs out of room like any other.
    #[test]
    fn nonce_keys_are_charged_in_proportion_to_their_number() {
        use ethrex_common::{
            U256,
            types::{BlobsBundle, FrameTransaction, WrappedFrameTransaction},
        };

        let keyed = |keys: usize| FrameTransaction {
            nonce_keys: vec![U256::one(); keys],
            ..Default::default()
        };
        let estimates = |keys: usize| {
            [
                estimated_tx_bytes(&Transaction::FrameTransaction(keyed(keys))),
                estimated_p2p_tx_bytes(&P2PTransaction::FrameTransaction(keyed(keys))),
                estimated_p2p_tx_bytes(&P2PTransaction::FrameTransactionWithBlobs(
                    WrappedFrameTransaction {
                        tx: keyed(keys),
                        wrapper_version: None,
                        blobs_bundle: BlobsBundle::default(),
                    },
                )),
                estimated_batch_bytes(&[Transaction::FrameTransaction(keyed(keys))]),
            ]
        };
        let unkeyed = estimates(0);
        for keys in [1usize, 2, 1_000] {
            assert_eq!(
                estimates(keys),
                unkeyed.map(|bytes| bytes + 32 * keys),
                "{keys} keys"
            );
        }

        // 32 KiB of one-byte keys on the wire are over a peer's 512 KiB share once decoded.
        let limiter = TxAdmissionLimiter::for_cpus(6);
        let batch = [Transaction::FrameTransaction(keyed(32 * 1024))];
        assert_eq!(
            limiter
                .try_reserve_detached(H256::from_low_u64_be(1), estimated_batch_bytes(&batch))
                .unwrap_err(),
            TxAdmissionError::Overloaded
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reservation_stays_charged_until_worker_exits_when_future_is_dropped() {
        let limiter = TxAdmissionLimiter::new(TxAdmissionConfig {
            active_permits: 1,
            ..TxAdmissionConfig::for_cpus(6)
        });
        let cancel = CancellationToken::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release_worker = Arc::new(AtomicBool::new(false));

        let entered_w = Arc::clone(&entered);
        let release_w = Arc::clone(&release_worker);
        let limiter_t = limiter.clone();
        let cancel_t = cancel.clone();
        let handle = tokio::spawn(async move {
            let res = limiter_t.try_reserve_pooled(4096).expect("reserve");
            let _ = limiter_t
                .run_quantum(&res, &cancel_t, move |_| {
                    entered_w.notify_one();
                    while !release_w.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                })
                .await;
        });

        entered.notified().await;
        // Abort the awaiting task so `res` in the caller is dropped while the blocking
        // worker is still running.
        handle.abort();
        let _ = handle.await;

        assert_eq!(limiter.active_jobs(), 1);
        assert_eq!(limiter.pending_batches(), 1);
        assert_eq!(limiter.pending_bytes(), 4096);

        release_worker.store(true, Ordering::Release);
        assert!(limiter.drain(Duration::from_secs(2)).await);
        assert_eq!(limiter.active_jobs(), 0);
        assert_eq!(limiter.pending_batches(), 0);
        assert_eq!(limiter.pending_bytes(), 0);
    }
}
