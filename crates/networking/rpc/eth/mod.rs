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

#[cfg(test)]
mod block_hash_getters_tests;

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

/// How much a public RPC EVM request may cost, which decides the queue it waits in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RpcEvmClass {
    /// One transaction against one state: `eth_call`, `eth_estimateGas`,
    /// `eth_createAccessList`. Short and small, so many may wait at once.
    Light,
    /// Many transactions or whole blocks: `eth_callBundle`, `eth_simulateV1`,
    /// `debug_traceBlockByNumber`, `debug_traceBlockByHash`. Each holds much more memory
    /// while it waits and runs, so few may wait at once.
    Heavy,
}

/// Admission for CPU-heavy public RPC EVM work. Every request takes a slot in its class's
/// queue at once, failing fast when the queue is full, and then waits for one of the
/// execution slots both classes share. The execution slots leave at least half of the
/// host's fast CPUs to the Engine API (`engine_newPayload`, `engine_forkchoiceUpdated`);
/// the queues bound the requests held in memory while they wait.
pub(crate) struct RpcEvmLimiter {
    execution: Arc<Semaphore>,
    light_queue: Arc<Semaphore>,
    heavy_queue: Arc<Semaphore>,
}

impl RpcEvmLimiter {
    /// The limits for a host with `cpus` fast CPUs.
    pub(crate) fn new(cpus: usize) -> Self {
        let active = (cpus / 2).clamp(2, 16);
        Self::with_limits(
            active,
            active.saturating_mul(16).clamp(64, 256),
            active.saturating_mul(4).clamp(16, 64),
        )
    }

    fn with_limits(active: usize, light_queue: usize, heavy_queue: usize) -> Self {
        Self {
            execution: Arc::new(Semaphore::new(active)),
            light_queue: Arc::new(Semaphore::new(light_queue)),
            heavy_queue: Arc::new(Semaphore::new(heavy_queue)),
        }
    }

    /// Takes a slot in `class`'s queue at once, failing when the queue is full, and then
    /// waits up to `timeout` (by default [`RPC_EVM_ACQUIRE_TIMEOUT`]) for an execution slot.
    pub(crate) async fn acquire(
        &self,
        class: RpcEvmClass,
        timeout: Option<Duration>,
        timeout_msg: &'static str,
    ) -> Result<RpcEvmPermit, RpcErr> {
        let queue = match class {
            RpcEvmClass::Light => &self.light_queue,
            RpcEvmClass::Heavy => &self.heavy_queue,
        };
        let queue_permit = Arc::clone(queue)
            .try_acquire_owned()
            .map_err(|_| RpcErr::ServerError("RPC EVM execution queue full".to_string()))?;
        let wait_limit = timeout.unwrap_or(RPC_EVM_ACQUIRE_TIMEOUT);
        let exec_permit =
            tokio::time::timeout(wait_limit, Arc::clone(&self.execution).acquire_owned())
                .await
                .map_err(|_| RpcErr::Internal(timeout_msg.to_string()))?
                .map_err(|_| RpcErr::Internal("RPC EVM semaphore closed".to_string()))?;
        Ok(RpcEvmPermit {
            _queue_permit: queue_permit,
            _exec_permit: exec_permit,
        })
    }
}

/// The node's [`RpcEvmLimiter`].
fn rpc_evm_limiter() -> &'static RpcEvmLimiter {
    static LIMITER: OnceLock<RpcEvmLimiter> = OnceLock::new();
    LIMITER.get_or_init(|| RpcEvmLimiter::new(ethrex_common::utils::effective_fast_cpus()))
}

/// Admission permit for a public RPC EVM call, holding both a bounded queue slot and an
/// active execution slot. Acquired *before* cloning/materializing expensive call inputs.
pub(crate) struct RpcEvmPermit {
    _queue_permit: OwnedSemaphorePermit,
    _exec_permit: OwnedSemaphorePermit,
}

/// [`RpcEvmLimiter::acquire`] on the node's limiter.
pub(crate) async fn acquire_rpc_evm_permit(
    class: RpcEvmClass,
    timeout: Option<Duration>,
    timeout_msg: &'static str,
) -> Result<RpcEvmPermit, RpcErr> {
    rpc_evm_limiter().acquire(class, timeout, timeout_msg).await
}

/// Runs a CPU-heavy public RPC operation on Tokio's blocking pool using an already-acquired
/// [`RpcEvmPermit`], keeping heavy EVM work off Tokio's async worker threads.
pub(crate) async fn spawn_rpc_evm_blocking<F, T>(permit: RpcEvmPermit, f: F) -> Result<T, RpcErr>
where
    F: FnOnce() -> Result<T, RpcErr> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|err| RpcErr::Internal(err.to_string()))?
}

/// Raises its flag when dropped: held by the future awaiting a blocking operation, it tells
/// the operation to stop once no one waits for it, as when its request is abandoned. Once
/// the operation has ended nothing reads the flag.
pub(crate) struct CancelOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Runs a CPU-heavy public RPC operation with a cooperative cancellation flag and bounded
/// remaining timeout using an already-acquired [`RpcEvmPermit`]. The flag is also raised
/// when the returned future is dropped before the operation ends, as when its request is
/// abandoned, so the operation stops instead of running on with its execution slot.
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
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancelled));
    let worker_cancelled = Arc::clone(&cancelled);
    let fut = async move {
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(worker_cancelled)
        })
        .await
        .map_err(|_| RpcErr::Internal("Unexpected runtime error".to_string()))?
    };
    match tokio::time::timeout(remaining, fut).await {
        Ok(res) => res,
        Err(_) => {
            cancelled.store(true, Ordering::Release);
            Err(RpcErr::Internal(timeout_msg.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// An operation whose future is dropped while it runs SHALL see its flag raised, and
    /// one that ends SHALL return what it gave.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_operation_is_told_to_stop() {
        let limiter = Arc::new(RpcEvmLimiter::with_limits(1, 4, 4));
        let permit = limiter
            .acquire(RpcEvmClass::Heavy, None, "timeout")
            .await
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let operation = spawn_rpc_evm_blocking_with_timeout(
            permit,
            Duration::from_secs(60),
            "timeout",
            move |cancelled| {
                started_tx.send(()).unwrap();
                let give_up = std::time::Instant::now() + Duration::from_secs(10);
                while !cancelled.load(Ordering::Acquire) && std::time::Instant::now() < give_up {
                    std::thread::sleep(Duration::from_millis(1));
                }
                stopped_tx.send(cancelled.load(Ordering::Acquire)).unwrap();
                Ok(())
            },
        );
        let abandoned = tokio::time::timeout(Duration::from_millis(50), operation).await;
        assert!(abandoned.is_err());
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            stopped_rx.recv_timeout(Duration::from_secs(20)).unwrap(),
            "the flag was not raised"
        );

        let permit = limiter
            .acquire(RpcEvmClass::Heavy, None, "timeout")
            .await
            .unwrap();
        let finished = spawn_rpc_evm_blocking_with_timeout(
            permit,
            Duration::from_secs(60),
            "timeout",
            |cancelled| Ok(cancelled.load(Ordering::Acquire)),
        )
        .await
        .unwrap();
        assert!(!finished);
    }

    fn queue_full(result: &Result<RpcEvmPermit, RpcErr>) -> bool {
        matches!(result, Err(RpcErr::ServerError(message)) if message == "RPC EVM execution queue full")
    }

    /// The default limits SHALL leave half the fast CPUs to the Engine API, never go below
    /// two execution slots, and queue many more light requests than heavy ones.
    #[test]
    fn default_limits_follow_the_cpu_count() {
        for (cpus, active, light, heavy) in [
            (1, 2, 64, 16),
            (6, 3, 64, 16),
            (16, 8, 128, 32),
            (64, 16, 256, 64),
        ] {
            let limiter = RpcEvmLimiter::new(cpus);
            assert_eq!(limiter.execution.available_permits(), active, "{cpus} cpus");
            assert_eq!(
                limiter.light_queue.available_permits(),
                light,
                "{cpus} cpus"
            );
            assert_eq!(
                limiter.heavy_queue.available_permits(),
                heavy,
                "{cpus} cpus"
            );
        }
    }

    /// A full queue SHALL reject at once, and only its own class: heavy requests filling
    /// theirs SHALL leave the light queue open, and the reverse.
    #[tokio::test]
    async fn each_class_fills_only_its_own_queue() {
        let limiter = Arc::new(RpcEvmLimiter::with_limits(1, 3, 2));
        let running = limiter
            .acquire(RpcEvmClass::Heavy, None, "timeout")
            .await
            .unwrap();
        // One heavy request runs; the next one waits for its execution slot.
        let waiting = {
            let limiter = limiter.clone();
            tokio::spawn(async move {
                limiter
                    .acquire(RpcEvmClass::Heavy, None, "timeout")
                    .await
                    .is_ok()
            })
        };
        while limiter.heavy_queue.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
        assert!(queue_full(
            &limiter.acquire(RpcEvmClass::Heavy, None, "timeout").await
        ));
        // Light requests still queue, up to their own cap, and time out waiting to run.
        let short = Some(Duration::from_millis(10));
        let light = limiter
            .acquire(RpcEvmClass::Light, short, "light timeout")
            .await;
        assert!(matches!(light, Err(RpcErr::Internal(message)) if message == "light timeout"));
        assert_eq!(limiter.light_queue.available_permits(), 3);
        drop(running);
        assert!(waiting.await.unwrap());
    }

    /// Fifty light requests arriving at once, as one batch of calls does under load,
    /// SHALL all be admitted, and never more of them SHALL run at once than there are
    /// execution slots.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_burst_of_light_requests_is_queued_not_rejected() {
        let limiter = Arc::new(RpcEvmLimiter::new(6));
        let active = limiter.execution.available_permits();
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let requests: Vec<_> = (0..50)
            .map(|_| {
                let (limiter, running, peak) = (limiter.clone(), running.clone(), peak.clone());
                tokio::spawn(async move {
                    let permit = limiter.acquire(RpcEvmClass::Light, None, "timeout").await?;
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    drop(permit);
                    Ok::<_, RpcErr>(())
                })
            })
            .collect();
        for request in requests {
            request.await.unwrap().unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) <= active);
        assert_eq!(limiter.light_queue.available_permits(), 64);
        assert_eq!(limiter.execution.available_permits(), active);
    }
}
