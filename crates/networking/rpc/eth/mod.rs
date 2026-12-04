pub(crate) mod account;
pub(crate) mod block;
pub(crate) mod block_access_list;
pub(crate) mod call_bundle;
pub(crate) mod capabilities;
pub(crate) mod client;
pub(crate) mod fee_market;
pub(crate) mod filter;
pub(crate) mod logs;
pub(crate) mod simulate;
pub(crate) mod transaction;

pub(crate) mod gas_price;
pub(crate) mod gas_tip_estimator;
pub(crate) mod max_priority_fee;

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::utils::RpcErr;

/// Maximum time a public RPC EVM request may wait in the bounded queue for an execution slot.
const RPC_EVM_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounded concurrency semaphore for CPU-heavy public RPC EVM/crypto operations
/// (`eth_call`, `eth_callBundle`, `eth_simulateV1`). Reserves at least half of the
/// host's fast CPUs for Engine API (`engine_newPayload` / `engine_forkchoiceUpdated`)
/// and keeps heavy RPC work off Tokio's async worker threads.
fn rpc_evm_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| {
        let permits = (ethrex_common::utils::effective_fast_cpus() / 2).clamp(1, 16);
        Arc::new(Semaphore::new(permits))
    })
}

/// Bounded admission queue cap (active + waiting public RPC EVM calls) so a flood of heavy
/// `eth_call` / `eth_callBundle` / `eth_simulateV1` requests cannot accumulate unbounded
/// queued request memory.
fn rpc_evm_queue_semaphore() -> &'static Arc<Semaphore> {
    static QUEUE_SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    QUEUE_SEM.get_or_init(|| {
        let active = (ethrex_common::utils::effective_fast_cpus() / 2).clamp(1, 16);
        let max_queued = active.saturating_mul(4).clamp(16, 64);
        Arc::new(Semaphore::new(max_queued))
    })
}

/// Admission permit for a public RPC EVM call, holding both a bounded queue slot and an
/// active execution slot. Acquired *before* cloning/materializing expensive call inputs.
pub(crate) struct RpcEvmPermit {
    _queue_permit: OwnedSemaphorePermit,
    _exec_permit: OwnedSemaphorePermit,
}

/// Acquires a bounded queue slot immediately (failing fast when saturated) and then awaits
/// an execution permit up to `timeout` (defaulting to [`RPC_EVM_ACQUIRE_TIMEOUT`]).
pub(crate) async fn acquire_rpc_evm_permit(
    timeout: Option<Duration>,
    timeout_msg: &'static str,
) -> Result<RpcEvmPermit, RpcErr> {
    let queue_permit = Arc::clone(rpc_evm_queue_semaphore())
        .try_acquire_owned()
        .map_err(|_| RpcErr::ServerError("RPC EVM execution queue full".to_string()))?;
    let wait_limit = timeout.unwrap_or(RPC_EVM_ACQUIRE_TIMEOUT);
    let exec_permit =
        spawned_rt::tasks::timeout(wait_limit, Arc::clone(rpc_evm_semaphore()).acquire_owned())
            .await
            .map_err(|_| RpcErr::Internal(timeout_msg.to_string()))?
            .map_err(|_| RpcErr::Internal("RPC EVM semaphore closed".to_string()))?;
    Ok(RpcEvmPermit {
        _queue_permit: queue_permit,
        _exec_permit: exec_permit,
    })
}

/// Runs a CPU-heavy public RPC operation on Tokio's blocking pool using an already-acquired
/// [`RpcEvmPermit`], keeping heavy EVM work off Tokio's async worker threads.
pub(crate) async fn spawn_rpc_evm_blocking<F, T>(permit: RpcEvmPermit, f: F) -> Result<T, RpcErr>
where
    F: FnOnce() -> Result<T, RpcErr> + Send + 'static,
    T: Send + 'static,
{
    spawned_rt::tasks::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|err| RpcErr::Internal(err.to_string()))?
}

/// Runs a CPU-heavy public RPC operation with a cooperative cancellation flag and bounded
/// remaining timeout using an already-acquired [`RpcEvmPermit`].
///
/// Sets the cancellation flag both on timeout AND if the awaiting RPC future is dropped
/// (e.g. client disconnect), so an in-flight blocking worker stops promptly and releases
/// its shared [`RpcEvmPermit`].
pub(crate) async fn spawn_rpc_evm_blocking_with_timeout<F, T>(
    permit: RpcEvmPermit,
    remaining: Duration,
    timeout_msg: &'static str,
    f: F,
) -> Result<T, RpcErr>
where
    F: FnOnce(Arc<AtomicBool>) -> Result<T, RpcErr> + Send + 'static,
    T: Send + 'static,
{
    struct CancelOnDrop(Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancelled));
    let worker_cancelled = Arc::clone(&cancelled);
    let fut = async move {
        spawned_rt::tasks::spawn_blocking(move || {
            let _permit = permit;
            f(worker_cancelled)
        })
        .await
        .map_err(|_| RpcErr::Internal("Unexpected runtime error".to_string()))?
    };
    match spawned_rt::tasks::timeout(remaining, fut).await {
        Ok(res) => res,
        Err(_) => {
            cancelled.store(true, Ordering::Release);
            Err(RpcErr::Internal(timeout_msg.to_string()))
        }
    }
}
