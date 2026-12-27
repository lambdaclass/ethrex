use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

/// Outcome error when dispatching a bounded blocking job through [`BlockingServingLimiter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockingRunError<E> {
    /// The caller's cancellation token fired or the limiter was closed for shutdown.
    Cancelled,
    /// The blocking worker panicked while executing.
    TaskPanic(String),
    /// The blocking closure returned an application error.
    Work(E),
}

/// Shared FIFO concurrency limiter and graceful-shutdown drainer for blocking P2P serving
/// work across all inbound and outbound peer connections.
///
/// Admission is serialized with [`Self::close`] under the internal mutex so `close()` +
/// `drain()` can never observe zero active jobs while a worker is still being registered.
/// Ownership of both the `OwnedSemaphorePermit` and the active-job guard is moved into the
/// `spawn_blocking` closure so they remain charged until the worker completes (or unwinds on
/// panic) and drops any storage/mempool views — even if cancellation causes the awaiting
/// actor to return early — and are released before control returns to the caller for
/// outbound network writes.
#[derive(Clone, Debug)]
pub struct BlockingServingLimiter {
    permits: Arc<Semaphore>,
    state: Arc<Mutex<LimiterState>>,
    drained: Arc<Notify>,
}

#[derive(Debug, Default)]
struct LimiterState {
    closed: bool,
    active: usize,
}

struct ActiveJobGuard {
    state: Arc<Mutex<LimiterState>>,
    drained: Arc<Notify>,
}

impl Drop for ActiveJobGuard {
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

impl BlockingServingLimiter {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(
                max_concurrent.clamp(1, Semaphore::MAX_PERMITS),
            )),
            state: Arc::new(Mutex::new(LimiterState::default())),
            drained: Arc::new(Notify::new()),
        }
    }

    /// Atomically closes admission (serialized against job registration) and closes the
    /// underlying permit semaphore so queued waiters wake immediately and no new blocking
    /// job can be registered after `close()` returns.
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

    /// Waits for all admitted blocking jobs to finish (including unwind on panic), bounded
    /// by `timeout`. Returns `true` if all jobs drained before `timeout`.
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

    /// Acquires a permit (FIFO) unless `cancel` fires first or the limiter is closed, then
    /// runs `work` on Tokio's blocking pool with a cooperative cancellation token.
    #[allow(clippy::arithmetic_side_effects)]
    pub async fn run_blocking<T, E, F>(
        &self,
        cancel: &CancellationToken,
        work: F,
    ) -> Result<T, BlockingRunError<E>>
    where
        T: Send + 'static,
        E: Send + 'static,
        F: FnOnce(&CancellationToken) -> Result<T, BlockingRunError<E>> + Send + 'static,
    {
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BlockingRunError::Cancelled),
            acquired = Arc::clone(&self.permits).acquire_owned() => {
                acquired.map_err(|_| BlockingRunError::Cancelled)?
            }
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || cancel.is_cancelled() {
                return Err(BlockingRunError::Cancelled);
            }
            state.active += 1;
        }
        let active_guard = ActiveJobGuard {
            state: Arc::clone(&self.state),
            drained: Arc::clone(&self.drained),
        };
        let job_slot = Arc::new(Mutex::new(Some((active_guard, permit, work))));
        let task_job = Arc::clone(&job_slot);
        let cancel_for_blocking = cancel.clone();
        let handle = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tokio::task::spawn_blocking(move || {
                let Some((_active_guard, _permit, work)) =
                    task_job.lock().unwrap_or_else(|e| e.into_inner()).take()
                else {
                    return Err(BlockingRunError::TaskPanic(
                        "blocking worker spawn failed".to_string(),
                    ));
                };
                if cancel_for_blocking.is_cancelled() {
                    return Err(BlockingRunError::Cancelled);
                }
                work(&cancel_for_blocking)
            })
        })) {
            Ok(handle) => handle,
            Err(_) => {
                // Drop active_guard, permit, and work immediately so neither permits nor
                // shutdown drain can leak if Tokio failed to spawn a blocking worker thread.
                drop(job_slot.lock().unwrap_or_else(|e| e.into_inner()).take());
                return Err(BlockingRunError::TaskPanic(
                    "failed to spawn blocking worker thread".to_string(),
                ));
            }
        };
        // Return promptly if `cancel` fires so connection teardown does not stall behind an
        // active blocking job; `_permit` and `_active_guard` remain owned inside the blocking
        // closure until it cooperatively exits and drops its local storage/mempool views.
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BlockingRunError::Cancelled),
            res = handle => res.map_err(|e| BlockingRunError::TaskPanic(e.to_string()))??,
        };
        if cancel.is_cancelled() {
            return Err(BlockingRunError::Cancelled);
        }
        Ok(result)
    }
}
