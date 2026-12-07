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

use tokio::sync::Semaphore;

use crate::utils::RpcErr;

/// Bounded concurrency semaphore for CPU-heavy public RPC EVM/crypto operations
/// (`eth_call`, `eth_callBundle`, `eth_simulateV1`). Reserves at least half of the
/// host's fast CPUs for Engine API (`engine_newPayload` / `engine_forkchoiceUpdated`)
/// and keeps heavy RPC work off Tokio's async worker threads.
fn rpc_evm_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| {
        let permits =
            (std::thread::available_parallelism().map_or(4, |n| n.get()) / 2).clamp(1, 16);
        Arc::new(Semaphore::new(permits))
    })
}

/// Runs a CPU-heavy public RPC operation on Tokio's blocking pool under the bounded
/// [`rpc_evm_semaphore`], awaiting admission asynchronously without starving Engine RPC.
pub(crate) async fn run_rpc_evm_blocking<F, T>(f: F) -> Result<T, RpcErr>
where
    F: FnOnce() -> Result<T, RpcErr> + Send + 'static,
    T: Send + 'static,
{
    let permit = Arc::clone(rpc_evm_semaphore())
        .acquire_owned()
        .await
        .map_err(|_| RpcErr::Internal("RPC EVM semaphore closed".to_string()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|err| RpcErr::Internal(err.to_string()))?
}

/// Like [`run_rpc_evm_blocking`], but bounds total wait + execution time with `timeout`
/// and flips a shared cooperative cancellation flag if the timeout expires so the worker
/// stops promptly instead of burning CPU in the background.
pub(crate) async fn run_rpc_evm_blocking_with_timeout<F, T>(
    timeout: Duration,
    timeout_msg: &'static str,
    f: F,
) -> Result<T, RpcErr>
where
    F: FnOnce(Arc<AtomicBool>) -> Result<T, RpcErr> + Send + 'static,
    T: Send + 'static,
{
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let fut = async move {
        let permit = Arc::clone(rpc_evm_semaphore())
            .acquire_owned()
            .await
            .map_err(|_| RpcErr::Internal("RPC EVM semaphore closed".to_string()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(worker_cancelled)
        })
        .await
        .map_err(|_| RpcErr::Internal("Unexpected runtime error".to_string()))?
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => {
            cancelled.store(true, Ordering::Release);
            Err(RpcErr::Internal(timeout_msg.to_string()))
        }
    }
}
